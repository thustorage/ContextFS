//! gate31/gate32: real-process evidence for the resident repository authority
//! (Pando M1). Every scenario drives the fixed external interface —
//!
//!   authority sidecar:  `agentvfs-repo serve --store S --socket X`
//!   client:             `agentvfs-repo --socket X <op> ...`
//!
//! — across separate OS processes: the authority is a real spawned sidecar
//! (`env!("CARGO_BIN_EXE_agentvfs-repo")`), and every client call below is a
//! fresh `agentvfs-repo` process talking one-line JSON over the Unix socket
//! (success `{"ok":true,"result":...}`, failure `{"ok":false,"error":
//! {"kind":...,"message":...}}` with a nonzero exit; would_block/not_found/
//! invalid_input kinds). The integration store is never opened by the test
//! process, for reads or writes: the only writer is the authority, and the
//! only handles the test touches directly are the host directories (the
//! materialized editing surface) and the socket.
//!
//! Evidence class: at least two independent client OS processes per scenario,
//! including a cross-process merge resolution, a concurrent merge-commit race
//! where exactly one client wins and the loser gets would_block with its
//! durable plan still evaluable and abortable, a dirty-workspace GC refusal
//! that a later commit+checkpoint clears, and a kill -9 crash whose locks the
//! kernel releases for a restart on the same store. VM/virtiofs sandbox cells
//! are NOT this file's evidence (see scripts/gate31-repository-process.sh).
//! P142 adds a two-authority HTTP remote cell: immutable AVPA Range fetch,
//! clone/push/pull, authentication, non-fast-forward refusal, conflict-plan
//! preservation, remote restart, and GC. Its direct-HTTP evidence does not
//! claim an actual Dragonfly P2P fabric, TLS, or multi-tenant authorization.
//!
//! Process hygiene: every authority is killed by its tracked pid only (no
//! global kill), sockets live under the test's own unique temp directory (no
//! fixed names), and `Drop` reaps the child and cleans the directory even on
//! assertion failure.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REPO_BIN: &str = env!("CARGO_BIN_EXE_agentvfs-repo");
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const OP_TIMEOUT: Duration = Duration::from_secs(120);
const REMOTE_TOKEN: &str = "agentvfs-p142-test-token";

// ---------------------------------------------------------------------------
// authority sidecar process
// ---------------------------------------------------------------------------

struct Authority {
    dir: PathBuf,
    socket: PathBuf,
    store: PathBuf,
    remote_url: Option<String>,
    child: Child,
    /// True only for the creator of `dir`; restarts share the predecessor's
    /// directory and must not delete it out from under the running sidecar.
    owns_dir: bool,
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "agentvfs-gate31-{}-{tag}-{nanos}",
        std::process::id()
    ))
}

fn socket_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if candidate.as_os_str().len() <= 96 {
        return candidate;
    }
    let mut hasher = DefaultHasher::new();
    candidate.hash(&mut hasher);
    std::env::temp_dir().join(format!("agentvfs-{:016x}.sock", hasher.finish()))
}

impl Authority {
    /// Spawn `agentvfs-repo serve` on a fresh store and wait until `ping`
    /// succeeds over the socket.
    fn launch(tag: &str) -> Authority {
        let dir = unique_dir(tag);
        std::fs::create_dir_all(&dir).expect("create authority dir");
        let mut authority = Authority::spawn_at(&dir, &socket_path(&dir, "repo.sock"), &dir.join("store"));
        authority.owns_dir = true;
        authority
    }

    fn spawn_at(dir: &Path, socket: &Path, store: &Path) -> Authority {
        Authority::spawn_at_with_remote(dir, socket, store, None)
    }

    fn spawn_at_with_remote(
        dir: &Path,
        socket: &Path,
        store: &Path,
        listen: Option<SocketAddr>,
    ) -> Authority {
        // Sidecar output goes to files, not pipes: an unread pipe fills at
        // 64 KiB and would silently block the authority mid-test.
        let out = std::fs::File::create(dir.join("serve.out")).expect("create serve.out");
        let err = std::fs::File::create(dir.join("serve.err")).expect("create serve.err");
        let mut command = Command::new(REPO_BIN);
        command
            .args(["serve", "--store"])
            .arg(store)
            .args(["--socket"])
            .arg(socket)
            .env("AGENTVFS_REMOTE_TOKEN", REMOTE_TOKEN)
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err));
        if let Some(listen) = listen {
            command.arg("--listen").arg(listen.to_string());
        }
        let child = command.spawn().expect("spawn agentvfs-repo serve");
        let mut authority = Authority {
            dir: dir.to_path_buf(),
            socket: socket.to_path_buf(),
            store: store.to_path_buf(),
            remote_url: listen.map(|address| format!("http://{address}")),
            child,
            owns_dir: false,
        };
        authority.wait_ready();
        authority
    }

    fn launch_remote(tag: &str) -> Authority {
        let dir = unique_dir(tag);
        std::fs::create_dir_all(&dir).expect("create remote authority dir");
        let listen = TcpListener::bind("127.0.0.1:0")
            .expect("bind remote test port")
            .local_addr()
            .unwrap();
        let mut authority = Authority::spawn_at_with_remote(
            &dir,
            &socket_path(&dir, "repo.sock"),
            &dir.join("store"),
            Some(listen),
        );
        authority.owns_dir = true;
        authority
    }

    fn remote_url(&self) -> &str {
        self.remote_url.as_deref().expect("remote HTTP URL")
    }

    /// Restart on the SAME store after a crash: fresh socket path, same
    /// store directory. Reaching ready at all proves the crashed writer's
    /// locks died with the process (kernel-released flocks).
    fn restart_same_store(&mut self, tag: &str) {
        let socket = socket_path(&self.dir, &format!("repo-restart-{tag}.sock"));
        let listen = self.remote_url.as_ref().map(|_| {
            TcpListener::bind("127.0.0.1:0")
                .expect("bind restarted remote test port")
                .local_addr()
                .unwrap()
        });
        let mut replacement =
            Authority::spawn_at_with_remote(&self.dir, &socket, &self.store, listen);
        std::mem::swap(self, &mut replacement);
        // After the swap `replacement` holds the dead pre-crash child AND the
        // old dir-ownership flag: keep ownership with the restarted authority
        // (self) so nothing deletes the live socket/store out from under it.
        self.owns_dir = true;
        replacement.owns_dir = false;
        // `replacement` drops here; its Drop reaps only the dead child.
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut last = String::new();
        while Instant::now() < deadline {
            if !self.socket.exists() {
                if self.child_try_wait().is_some() {
                    break; // sidecar died during startup
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            last = self.ping_probe();
            if let Some(value) = Authority::parse_reply(&last) {
                if value["ok"] == serde_json::Value::Bool(true) {
                    return;
                }
            }
            if self.child_try_wait().is_some() {
                break; // sidecar died during startup
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let serve_err = std::fs::read_to_string(self.dir.join("serve.err")).unwrap_or_default();
        let serve_out = std::fs::read_to_string(self.dir.join("serve.out")).unwrap_or_default();
        panic!(
            "authority did not become ready (last ping reply: {last:?}); \
             serve.out: {serve_out:?}; serve.err: {serve_err:?}"
        );
    }

    fn child_try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().expect("try_wait authority")
    }

    /// One throwaway ping client process; returns its raw stdout (best effort).
    fn ping_probe(&self) -> String {
        Command::new(REPO_BIN)
            .args(["--socket"])
            .arg(&self.socket)
            .arg("ping")
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).to_string())
            .unwrap_or_default()
    }

    /// Run one client op as its OWN OS process and require the fixed
    /// success contract: zero exit plus `{"ok":true,...}`. Returns `result`.
    fn ok(&self, args: &[&str]) -> serde_json::Value {
        match self.try_op(args) {
            Ok((value, output)) if value["ok"] == serde_json::Value::Bool(true) => {
                assert!(
                    output.status.success(),
                    "op {args:?} replied ok:true but exited nonzero ({:?})",
                    output.status
                );
                value["result"].clone()
            }
            Ok((value, output)) => panic!(
                "op {args:?} failed (status {:?}): {}",
                output.status,
                serde_json::to_string(&value).unwrap_or_default()
            ),
            Err(raw) => panic!("op {args:?} produced no line-JSON reply: {raw}"),
        }
    }

    /// Run one client op expecting the fixed failure contract: nonzero exit
    /// plus `{"ok":false,"error":{"kind":...,"message":...}}`. Returns the
    /// whole reply value.
    fn err(&self, args: &[&str]) -> serde_json::Value {
        match self.try_op(args) {
            Ok((value, output))
                if value["ok"] == serde_json::Value::Bool(false) && !output.status.success() =>
            {
                assert!(
                    value["error"]["kind"].is_string() && value["error"]["message"].is_string(),
                    "op {args:?} error reply missing kind/message: {value}"
                );
                value
            }
            Ok((value, output)) => panic!(
                "op {args:?} was expected to fail but gave ok={} status {:?}: {}",
                value["ok"],
                output.status,
                serde_json::to_string(&value).unwrap_or_default()
            ),
            Err(raw) => panic!("op {args:?} produced no line-JSON reply: {raw}"),
        }
    }

    /// Spawn one client process, capture its output, parse the last
    /// line-JSON reply. Does not judge ok/exit — the callers do.
    fn try_op(&self, args: &[&str]) -> Result<(serde_json::Value, Output), String> {
        let mut child = Command::new(REPO_BIN)
            .args(["--socket"])
            .arg(&self.socket)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn client: {e}"))?;
        let deadline = Instant::now() + OP_TIMEOUT;
        loop {
            match child.try_wait().expect("try_wait client") {
                Some(_status) => {
                    let output = child
                        .wait_with_output()
                        .expect("client wait_with_output after exit");
                    let raw = String::from_utf8_lossy(&output.stdout).to_string();
                    match Authority::parse_reply(&raw) {
                        Some(value) => return Ok((value, output)),
                        None => {
                            return Err(format!(
                                "status {:?}; stdout: {raw:?}; stderr: {:?}",
                                output.status,
                                String::from_utf8_lossy(&output.stderr)
                            ))
                        }
                    }
                }
                None if Instant::now() > deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("client timed out after {OP_TIMEOUT:?}: {args:?}"));
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// Last parseable `{"ok":...}` line of a client's stdout (the fixed
    /// wire is one-line JSON; nothing else may precede it).
    fn parse_reply(raw: &str) -> Option<serde_json::Value> {
        raw.lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value.get("ok").is_some())
    }

    /// Graceful shutdown via the fixed op, then require the sidecar process
    /// to exit on its own.
    fn shutdown(&mut self) {
        self.ok(&["shutdown"]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.child_try_wait().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("authority ignored shutdown op");
    }

    fn kill9(&mut self, why: &str) {
        // std's kill is SIGKILL: the literal kill -9 crash point.
        self.child.kill().expect("kill -9 authority");
        let status = self.child.wait().expect("reap kill -9 authority");
        assert!(!status.success(), "authority survived kill -9 ({why})");
    }

    // -- fixed-op wrappers ---------------------------------------------------

    /// `workspace-create --workspace W --branch B [--from HEX] [--root DIR]`.
    fn workspace_create(
        &self,
        id: &str,
        branch: &str,
        from: Option<&str>,
        root: Option<&Path>,
    ) -> serde_json::Value {
        let mut args: Vec<String> = vec![
            "workspace-create".into(),
            "--workspace".into(),
            id.into(),
            "--branch".into(),
            branch.into(),
        ];
        if let Some(from) = from {
            args.extend(["--from".into(), from.into()]);
        }
        if let Some(root) = root {
            args.extend(["--root".into(), root.to_string_lossy().into_owned()]);
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.ok(&refs)
    }

    /// `workspace-attach --workspace W --branch B` (API-only slot).
    fn workspace_attach_branch(&self, id: &str, branch: &str) {
        self.ok(&["workspace-attach", "--workspace", id, "--branch", branch]);
    }

    /// `workspace-attach --workspace W --root DIR` (dir carries metadata).
    fn workspace_attach_root(&self, id: &str, root: &Path) {
        self.ok(&[
            "workspace-attach",
            "--workspace",
            id,
            "--root",
            root.to_str().expect("utf-8 root"),
        ]);
    }

    /// `commit --workspace W` with provenance flags. Returns the commit id.
    fn commit(&self, id: &str, agent: &str, task: &str) -> String {
        let result = self.ok(&[
            "commit",
            "--workspace",
            id,
            "--agent",
            agent,
            "--task",
            task,
            "--turn",
            "1",
            "--tool-call",
            "authority-process-test",
        ]);
        result["commit"]
            .as_str()
            .expect("commit result carries commit hex")
            .to_string()
    }

    fn head_of(&self, id: &str) -> Option<String> {
        let result = self.ok(&["status", "--workspace", id]);
        result
            .get("head")
            .and_then(|head| head.as_str())
            .map(str::to_string)
    }

    /// `diff --workspace W` (no harvest): current overlay delta paths.
    fn dirty_paths(&self, id: &str) -> Vec<String> {
        let result = self.ok(&["diff", "--workspace", id]);
        delta_paths(&result["dirty"])
    }

    /// Explicit harvest without commit, via `status --harvest` (host slots
    /// only) — the CLI's separate harvest verb.
    fn harvest(&self, id: &str) {
        self.ok(&["status", "--workspace", id, "--harvest"]);
    }

    /// `merge-plan --workspace W --source B` into W's branch.
    fn merge_plan(&self, id: &str, source: &str) -> serde_json::Value {
        self.ok(&["merge-plan", "--workspace", id, "--source", source])
    }

    fn merge_replan(&self, plan: &str) -> serde_json::Value {
        self.ok(&["merge-replan", "--plan", plan])
    }

    /// `merge-resolve --plan H --path P --resolution theirs`. Returns the
    /// updated plan DTO (the fixed interface's plan-inspection read).
    fn merge_resolve_theirs(&self, plan: &str, path: &str) -> serde_json::Value {
        self.ok(&[
            "merge-resolve",
            "--plan",
            plan,
            "--path",
            path,
            "--resolution",
            "theirs",
        ])
    }

    /// `merge-resolve --plan H --path P --resolution workspace --workspace W`.
    fn merge_resolve_workspace(
        &self,
        plan: &str,
        path: &str,
        workspace: &str,
    ) -> serde_json::Value {
        self.ok(&[
            "merge-resolve",
            "--plan",
            plan,
            "--path",
            path,
            "--resolution",
            "workspace",
            "--workspace",
            workspace,
        ])
    }

    fn merge_abort(&self, plan: &str) -> bool {
        let result = self.ok(&["merge-abort", "--plan", plan]);
        result["aborted"].as_bool().expect("aborted flag")
    }

    /// `merge-commit --plan H` as its own process; Ok(commit id) or the full
    /// failure reply (kind/message preserved for WouldBlock assertions).
    fn merge_commit(&self, plan: &str) -> Result<String, serde_json::Value> {
        match self.try_op(&["merge-commit", "--plan", plan]) {
            Ok((value, output)) if value["ok"] == serde_json::Value::Bool(true) => {
                assert!(
                    output.status.success(),
                    "merge-commit replied ok:true but exited {:?}",
                    output.status
                );
                Ok(value["result"]["commit"]
                    .as_str()
                    .expect("merge-commit result carries commit hex")
                    .to_string())
            }
            Ok((value, output))
                if value["ok"] == serde_json::Value::Bool(false) && !output.status.success() =>
            {
                Err(value)
            }
            Ok((value, output)) => panic!(
                "merge-commit broke the fixed envelope contract: ok={} status {:?}: {}",
                value["ok"],
                output.status,
                serde_json::to_string(&value).unwrap_or_default()
            ),
            Err(raw) => panic!("merge-commit produced no line-JSON reply: {raw}"),
        }
    }

    fn checkpoint(&self) {
        self.ok(&["checkpoint"]);
    }

    fn gc(&self) -> Result<(), serde_json::Value> {
        match self.try_op(&["gc"]) {
            Ok((value, output)) if value["ok"] == serde_json::Value::Bool(true) => {
                assert!(
                    output.status.success(),
                    "gc replied ok:true but exited {:?}",
                    output.status
                );
                Ok(())
            }
            Ok((value, output))
                if value["ok"] == serde_json::Value::Bool(false) && !output.status.success() =>
            {
                Err(value)
            }
            Ok((value, output)) => panic!(
                "gc broke the fixed envelope contract: ok={} status {:?}: {}",
                value["ok"],
                output.status,
                serde_json::to_string(&value).unwrap_or_default()
            ),
            Err(raw) => panic!("gc produced no line-JSON reply: {raw}"),
        }
    }
}

impl Drop for Authority {
    fn drop(&mut self) {
        // Tracked pid only — never a global sweep.
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.owns_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

// ---------------------------------------------------------------------------
// client-side helpers over the host editing surface
// ---------------------------------------------------------------------------

/// Host-directory path for a vpath ("/a/b" → root/a/b). The vpath is UTF-8
/// on the wire (fixed JSON client contract); the directory is plain std::fs.
fn host_path(root: &Path, vpath: &str) -> PathBuf {
    assert!(
        vpath.starts_with('/'),
        "vpaths carry a leading slash: {vpath}"
    );
    assert!(!vpath.contains('\0'));
    let mut path = root.to_path_buf();
    for component in vpath[1..].split('/') {
        assert!(
            !component.is_empty() && component != "." && component != "..",
            "bad vpath {vpath}"
        );
        path.push(component);
    }
    path
}

fn write_host_file(root: &Path, vpath: &str, content: &str) {
    let path = host_path(root, vpath);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create host parent dir");
    }
    let mut file = std::fs::File::create(&path).expect("create host file");
    file.write_all(content.as_bytes()).expect("write host file");
}

fn read_host_file(root: &Path, vpath: &str) -> String {
    std::fs::read_to_string(host_path(root, vpath)).expect("read host file")
}

/// Path strings out of a delta/conflict list (objects carrying a "path"
/// field per the authority DTOs).
fn delta_paths(list: &serde_json::Value) -> Vec<String> {
    list.as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|entry| match entry {
                    serde_json::Value::String(path) => path.clone(),
                    other => other["path"]
                        .as_str()
                        .expect("delta entry carries a path")
                        .to_string(),
                })
                .collect()
        })
        .expect("delta list is a JSON array")
}

fn err_kind(reply: &serde_json::Value) -> &str {
    reply["error"]["kind"].as_str().expect("error kind")
}

/// One throwaway merge-commit client OS process (the race arm).
fn run_merge_commit_client(socket: &Path, plan: &str) -> Output {
    Command::new(REPO_BIN)
        .args(["--socket"])
        .arg(socket)
        .args(["merge-commit", "--plan", plan])
        .output()
        .expect("spawn racing merge-commit client")
}

/// Does this failure reply identify WouldBlock? The envelope is fixed and
/// the authority maps io::ErrorKind::WouldBlock to kind "would_block"; the
/// message match is a defensive fallback for the same semantics.
fn is_would_block(reply: &serde_json::Value) -> bool {
    let normalized = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .flat_map(|c| c.to_lowercase())
            .collect::<String>()
    };
    let kind = normalized(reply["error"]["kind"].as_str().unwrap_or_default());
    let message = normalized(reply["error"]["message"].as_str().unwrap_or_default());
    kind.contains("wouldblock")
        || message.contains("wouldblock")
        || message.contains("advancedduringmerge")
        || message.contains("unresolvedconflicts")
}

/// Sorted parent list of a commit, via `show --target H`.
fn parents_of(authority: &Authority, commit: &str) -> Vec<String> {
    let shown = authority.ok(&["show", "--target", commit]);
    shown["commit"]["commit"]["parents"]
        .as_array()
        .expect("show carries commit.parents")
        .iter()
        .map(|parent| {
            parent
                .as_str()
                .expect("parent is a hash string")
                .to_string()
        })
        .collect()
}

/// Materialize `branch` at `head` into a fresh directory through a new
/// dir-backed workspace slot (the CLI's materialization path).
fn materialize_for_verify(
    authority: &mut Authority,
    slot: &str,
    branch: &str,
    head: &str,
) -> PathBuf {
    let dir = authority.dir.join(format!("host-verify-{slot}"));
    authority.workspace_create(slot, branch, Some(head), Some(&dir));
    dir
}

// ---------------------------------------------------------------------------
// scenario building blocks
// ---------------------------------------------------------------------------

/// Seed `branch` with one host commit: a fresh host dir, one file, commit
/// (which harvests the directory first). Returns the new head.
fn seed_branch(
    authority: &mut Authority,
    slot: &str,
    branch: &str,
    vpath: &str,
    content: &str,
) -> String {
    let dir = authority.dir.join(format!("host-{slot}"));
    authority.workspace_create(slot, branch, None, Some(&dir));
    write_host_file(&dir, vpath, content);
    authority.commit(slot, "seeder", "seed-task")
}

/// Fork `branch` from `from_branch`'s current head into a fresh host
/// directory; returns (slot id, directory).
fn fork_branch(authority: &mut Authority, from_slot: &str, slot: &str, branch: &str) -> PathBuf {
    let from = authority
        .head_of(from_slot)
        .unwrap_or_else(|| panic!("{from_slot} has no head to fork from"));
    let dir = authority.dir.join(format!("host-{slot}"));
    authority.workspace_create(slot, branch, Some(&from), Some(&dir));
    dir
}

// ---------------------------------------------------------------------------
// 1. disjoint host edits by two clients merge clean: two parents, files right
// ---------------------------------------------------------------------------

#[test]
fn disjoint_host_edits_merge_two_parents_and_files() {
    let mut authority = Authority::launch("disjoint");
    let base = seed_branch(&mut authority, "main", "main", "/base.txt", "seed-v0");

    // Two agents fork the same base into disjoint host directories and edit
    // disjoint paths — B's path is non-ASCII, exercising UTF-8 JSON paths on
    // the wire end to end.
    let dir_a = fork_branch(&mut authority, "main", "ws-a", "agents/a/main");
    let dir_b = fork_branch(&mut authority, "main", "ws-b", "agents/b/main");
    assert_ne!(dir_a, dir_b);
    let listed = authority.ok(&["workspace-list"]).to_string();
    assert!(
        listed.contains("agents/a/main") && listed.contains("agents/b/main"),
        "workspace-list shows both workspaces: {listed}"
    );

    write_host_file(&dir_a, "/a-only.txt", "edit-from-a");
    let head_a = authority.commit("ws-a", "agent-a", "task-a");

    write_host_file(&dir_b, "/b-唯一.txt", "edit-from-b");
    let head_b = authority.commit("ws-b", "agent-b", "task-b");

    assert_ne!(head_a, head_b);
    assert_ne!(head_a, base);
    assert_eq!(authority.dirty_paths("ws-a"), Vec::<String>::new());

    // A third process plans and publishes B into A: a real three-way merge
    // (base == main, disjoint adds), so the publication must be a two-parent
    // merge commit, not a fast-forward.
    let plan = authority.merge_plan("ws-a", "agents/b/main");
    let plan_id = plan["id"]
        .as_str()
        .expect("merge-plan carries id")
        .to_string();
    assert_eq!(plan["kind"], "merge", "disjoint forks produce a real merge");
    assert_eq!(plan["status"], "ready");
    let merge = authority
        .merge_commit(&plan_id)
        .expect("clean merge commit");

    let mut parents = parents_of(&authority, &merge);
    parents.sort();
    let mut expected = vec![head_a.clone(), head_b.clone()];
    expected.sort();
    assert_eq!(parents, expected, "merge commit parents are ours+theirs");
    assert_eq!(
        authority.head_of("ws-a"),
        Some(merge.clone()),
        "merged branch advanced to the merge commit"
    );
    assert_eq!(
        authority.head_of("ws-b"),
        Some(head_b.clone()),
        "source branch untouched by the merge"
    );
    assert_eq!(
        authority.head_of("main"),
        Some(base),
        "base branch untouched by the merge"
    );

    // Materialize the merged branch into a fresh host directory and verify
    // the file level: base + both disjoint edits, B's file byte-identical.
    let dir_verify =
        materialize_for_verify(&mut authority, "verify-disjoint", "agents/a/main", &merge);
    assert_eq!(read_host_file(&dir_verify, "/base.txt"), "seed-v0");
    assert_eq!(read_host_file(&dir_verify, "/a-only.txt"), "edit-from-a");
    assert_eq!(read_host_file(&dir_verify, "/b-唯一.txt"), "edit-from-b");

    // A second, independent client process still sees the same history.
    let log = authority.ok(&["log", "--workspace", "ws-a", "--limit", "10"]);
    let ids: Vec<String> = log["commits"]
        .as_array()
        .expect("log carries commits")
        .iter()
        .map(|entry| entry["id"].as_str().expect("log entry id").to_string())
        .collect();
    for expected_id in [&merge, &head_a, &head_b] {
        assert!(
            ids.iter().any(|id| id == expected_id),
            "log shows {expected_id}: {ids:?}"
        );
    }

    authority.shutdown();
}

// ---------------------------------------------------------------------------
// 2. same-file edit/edit: a second process resolves theirs, a third publishes
// ---------------------------------------------------------------------------

#[test]
fn same_file_conflict_resolved_theirs_by_second_process() {
    let mut authority = Authority::launch("conflict");
    seed_branch(
        &mut authority,
        "main",
        "main",
        "/shared.txt",
        "base-content",
    );

    let dir_a = fork_branch(&mut authority, "main", "ws-a", "agents/a/conflict");
    let dir_b = fork_branch(&mut authority, "main", "ws-b", "agents/b/conflict");

    write_host_file(&dir_a, "/shared.txt", "a-side-edit");
    let head_a = authority.commit("ws-a", "agent-a", "task-a");

    write_host_file(&dir_b, "/shared.txt", "b-side-edit");
    let head_b = authority.commit("ws-b", "agent-b", "task-b");

    // Planner process: same-file edit/edit is an open plan, not a silent pick.
    let plan = authority.merge_plan("ws-a", "agents/b/conflict");
    let plan_id = plan["id"].as_str().expect("plan id").to_string();
    assert_eq!(plan["status"], "open", "conflicted plan is open");
    let conflicts = delta_paths(&plan["conflicts"]);
    assert_eq!(
        conflicts,
        vec!["/shared.txt".to_string()],
        "exactly the same-file conflict"
    );
    assert_eq!(plan["conflicts"][0]["kind"], "both_modified");

    // Resolver process: an independent OS process resolves theirs and the
    // returned plan turns ready. Planner and resolver share no state beyond
    // the durable plan object in the store.
    let resolved = authority.merge_resolve_theirs(&plan_id, "/shared.txt");
    assert_eq!(resolved["id"], plan["id"], "same durable plan");
    assert_eq!(resolved["status"], "ready", "plan ready after resolution");
    assert_eq!(
        resolved["conflicts"][0]["resolution"], "theirs",
        "resolution recorded on the conflict"
    );

    // Publisher process: yet another process publishes the resolved plan.
    let merge = authority
        .merge_commit(&plan_id)
        .expect("resolved plan publishes");

    let mut parents = parents_of(&authority, &merge);
    parents.sort();
    let mut expected = vec![head_a, head_b];
    expected.sort();
    assert_eq!(
        parents, expected,
        "resolved merge keeps two-parent ancestry"
    );

    let dir_verify = materialize_for_verify(
        &mut authority,
        "verify-conflict",
        "agents/a/conflict",
        &merge,
    );
    assert_eq!(
        read_host_file(&dir_verify, "/shared.txt"),
        "b-side-edit",
        "theirs resolution won the content"
    );

    authority.shutdown();
}

// ---------------------------------------------------------------------------
// 3. two plans off the same ours race merge-commit: one winner, one would_block
// ---------------------------------------------------------------------------

#[test]
fn concurrent_merge_commit_single_winner_loser_would_block() {
    let mut authority = Authority::launch("race");
    seed_branch(
        &mut authority,
        "main",
        "main",
        "/race-base.txt",
        "race-base",
    );

    // Two children fork the same base; then main itself advances, so BOTH
    // merges into main are real three-way plans over the SAME ours.
    let dir_c1 = fork_branch(&mut authority, "main", "ws-c1", "agents/c1/race");
    let dir_c2 = fork_branch(&mut authority, "main", "ws-c2", "agents/c2/race");
    write_host_file(&dir_c1, "/c1.txt", "c1-wins-maybe");
    let head_c1 = authority.commit("ws-c1", "agent-c1", "task-c1");
    write_host_file(&dir_c2, "/c2.txt", "c2-wins-maybe");
    let head_c2 = authority.commit("ws-c2", "agent-c2", "task-c2");
    let main_dir = authority.dir.join("host-main");
    write_host_file(&main_dir, "/main-extra.txt", "main-advanced");
    let main_advance = authority.commit("main", "main-agent", "task-main");

    let plan1 = authority.merge_plan("main", "agents/c1/race");
    let plan2 = authority.merge_plan("main", "agents/c2/race");
    let plan1_id = plan1["id"].as_str().expect("plan1 id").to_string();
    let plan2_id = plan2["id"].as_str().expect("plan2 id").to_string();
    assert_ne!(plan1_id, plan2_id);
    for plan in [&plan1, &plan2] {
        assert_eq!(plan["kind"], "merge", "plans are real three-way merges");
        assert_eq!(plan["status"], "ready", "plans are publishable");
        assert_eq!(
            plan["ours"], plan1["ours"],
            "both plans share the same ours"
        );
    }

    // Two independent client OS processes race merge-commit concurrently.
    let socket = authority.socket.clone();
    let socket_t = socket.clone();
    let plan2_t = plan2_id.clone();
    let handle = std::thread::spawn(move || run_merge_commit_client(&socket_t, &plan2_t));
    let out1 = run_merge_commit_client(&socket, &plan1_id);
    let out2 = handle.join().expect("race thread");
    let decode = |name: &str, output: Output| -> (bool, String, serde_json::Value) {
        let raw = String::from_utf8_lossy(&output.stdout).to_string();
        let value = Authority::parse_reply(&raw)
            .unwrap_or_else(|| panic!("{name} produced no line-JSON reply: {raw:?}"));
        let ok = value["ok"] == serde_json::Value::Bool(true) && output.status.success();
        (ok, raw, value)
    };
    let (ok1, raw1, value1) = decode("plan1", out1);
    let (ok2, raw2, value2) = decode("plan2", out2);
    assert!(
        ok1 ^ ok2,
        "exactly one racing merge-commit succeeds (plan1 ok={ok1} raw={raw1:?}; \
         plan2 ok={ok2} raw={raw2:?})"
    );

    let (winner_plan, loser_plan, loser_value, loser_raw) = if ok1 {
        (plan1_id.clone(), plan2_id.clone(), value2, raw2)
    } else {
        (plan2_id.clone(), plan1_id.clone(), value1, raw1)
    };
    assert!(
        is_would_block(&loser_value),
        "loser reports would_block, got {} ({loser_raw:?})",
        loser_value
    );

    // The branch shows exactly one winner's advance — a fresh merge commit,
    // never either child head directly.
    let winner_head = if winner_plan == plan1_id {
        head_c1.clone()
    } else {
        head_c2.clone()
    };
    let main_head = authority.head_of("main").expect("main head after the race");
    assert_ne!(
        main_head, winner_head,
        "the winner published a merge commit"
    );
    let raced_parents = parents_of(&authority, &main_head);
    assert_eq!(
        raced_parents,
        vec![main_advance, winner_head],
        "main carries the two-parent merge of the winning plan"
    );

    // The loser's plan is still a durable, evaluable store object for a
    // fresh process. Replanning pins its original source commit and targets
    // the winner's head; the stale object remains independently abortable.
    let again = authority
        .merge_commit(&loser_plan)
        .expect_err("loser still loses");
    assert!(
        is_would_block(&again),
        "second attempt stays would_block (plan persisted): {again}"
    );
    let loser_head = if winner_plan == plan1_id {
        head_c2.clone()
    } else {
        head_c1.clone()
    };
    let retry = authority.merge_replan(&loser_plan);
    let retry_id = retry["id"].as_str().expect("retry plan id").to_string();
    assert_ne!(retry_id, loser_plan);
    assert_eq!(retry["status"], "ready", "retry plan is clean");
    assert_eq!(retry["ours"], main_head);
    assert_eq!(retry["theirs"], loser_head);
    assert!(authority.merge_abort(&loser_plan), "loser plan aborts");
    let gone = authority.err(&["merge-commit", "--plan", &loser_plan]);
    assert_eq!(err_kind(&gone), "not_found", "aborted plan is gone: {gone}");

    let retry_commit = authority
        .merge_commit(&retry_id)
        .expect("loser content lands");
    assert_eq!(
        authority.head_of("main"),
        Some(retry_commit.clone()),
        "main advanced to the retry merge commit"
    );

    let dir_verify = materialize_for_verify(&mut authority, "verify-race", "main", &retry_commit);
    assert_eq!(read_host_file(&dir_verify, "/race-base.txt"), "race-base");
    assert_eq!(
        read_host_file(&dir_verify, "/main-extra.txt"),
        "main-advanced"
    );
    assert_eq!(read_host_file(&dir_verify, "/c1.txt"), "c1-wins-maybe");
    assert_eq!(read_host_file(&dir_verify, "/c2.txt"), "c2-wins-maybe");

    authority.shutdown();
}

#[test]
fn conflicted_replan_preserves_compatible_resolutions_across_restart_and_gc() {
    let mut authority = Authority::launch("replan-conflict");
    seed_branch(&mut authority, "main", "main", "/base.txt", "base");
    let main_dir = authority.dir.join("host-main");
    write_host_file(&main_dir, "/reuse.txt", "base");
    write_host_file(&main_dir, "/changed.txt", "base");
    authority.commit("main", "main-agent", "base");

    let dir_b = fork_branch(&mut authority, "main", "ws-b", "agents/b/replan");
    write_host_file(&main_dir, "/reuse.txt", "main-reuse");
    write_host_file(&main_dir, "/changed.txt", "main-changed");
    authority.commit("main", "main-agent", "diverge");
    write_host_file(&dir_b, "/reuse.txt", "source-reuse");
    write_host_file(&dir_b, "/changed.txt", "source-changed");
    let theirs = authority.commit("ws-b", "agent-b", "diverge");

    let plan = authority.merge_plan("main", "agents/b/replan");
    let plan_id = plan["id"].as_str().expect("plan id").to_string();
    assert_eq!(plan["status"], "open");
    assert_eq!(delta_paths(&plan["conflicts"]).len(), 2);
    authority.merge_resolve_theirs(&plan_id, "/reuse.txt");
    let ready = authority.merge_resolve_theirs(&plan_id, "/changed.txt");
    assert_eq!(ready["status"], "ready");

    write_host_file(&main_dir, "/changed.txt", "main-current");
    write_host_file(&main_dir, "/concurrent.txt", "concurrent");
    let current = authority.commit("main", "main-agent", "advance");
    let stale = authority
        .merge_commit(&plan_id)
        .expect_err("stale resolved plan cannot publish");
    assert!(is_would_block(&stale), "stale plan failure: {stale}");
    authority.checkpoint();
    authority.gc().expect("GC retains the stale plan");

    authority.kill9("resolved stale plan");
    authority.restart_same_store("replan-conflict");
    let replanned = authority.merge_replan(&plan_id);
    let replanned_id = replanned["id"].as_str().expect("replan id").to_string();
    assert_ne!(replanned_id, plan_id);
    assert_eq!(replanned["status"], "open");
    assert_eq!(replanned["base"], plan["base"]);
    assert_eq!(replanned["ours"], current);
    assert_eq!(replanned["theirs"], theirs);
    let conflict = |value: &serde_json::Value, path: &str| {
        value["conflicts"]
            .as_array()
            .expect("conflicts")
            .iter()
            .find(|conflict| conflict["path"] == path)
            .unwrap_or_else(|| panic!("missing conflict {path}: {value}"))
            .clone()
    };
    assert_eq!(conflict(&replanned, "/reuse.txt")["resolution"], "theirs");
    assert_eq!(
        conflict(&replanned, "/changed.txt")["resolution"],
        serde_json::Value::Null
    );
    authority.gc().expect("GC retains the replanned inputs");

    let ready = authority.merge_resolve_theirs(&replanned_id, "/changed.txt");
    assert_eq!(ready["status"], "ready");
    assert_eq!(conflict(&ready, "/reuse.txt")["resolution"], "theirs");
    let merged = authority
        .merge_commit(&replanned_id)
        .expect("resolved replan publishes");
    assert_eq!(parents_of(&authority, &merged), vec![current, theirs]);
    let stale = authority
        .merge_commit(&plan_id)
        .expect_err("the old plan remains stale after the replan publishes");
    assert!(is_would_block(&stale), "old plan failure: {stale}");
    assert!(authority.merge_abort(&plan_id));
    authority.checkpoint();
    authority.gc().expect("GC after replan publication");

    let verify = materialize_for_verify(&mut authority, "verify-replan", "main", &merged);
    assert_eq!(read_host_file(&verify, "/reuse.txt"), "source-reuse");
    assert_eq!(read_host_file(&verify, "/changed.txt"), "source-changed");
    assert_eq!(read_host_file(&verify, "/concurrent.txt"), "concurrent");
    authority.shutdown();
}

// ---------------------------------------------------------------------------
// 3b. workspace resolution: a custom-entry plan rides checkpoint + GC +
// kill -9 + restart, and the resolution harvest keeps GC's dirty gate intact
// ---------------------------------------------------------------------------

#[test]
fn workspace_resolution_custom_plan_survives_restart_and_gc() {
    let mut authority = Authority::launch("wsr");
    seed_branch(
        &mut authority,
        "main",
        "main",
        "/shared.txt",
        "base-content",
    );

    let dir_a = fork_branch(&mut authority, "main", "ws-a", "agents/a/wsr");
    let dir_b = fork_branch(&mut authority, "main", "ws-b", "agents/b/wsr");
    write_host_file(&dir_a, "/shared.txt", "a-side-edit");
    let head_a = authority.commit("ws-a", "agent-a", "task-a");
    write_host_file(&dir_b, "/shared.txt", "b-side-edit");
    let head_b = authority.commit("ws-b", "agent-b", "task-b");

    let plan = authority.merge_plan("ws-a", "agents/b/wsr");
    let plan_id = plan["id"].as_str().expect("plan id").to_string();
    assert_eq!(plan["status"], "open");
    assert_eq!(
        delta_paths(&plan["conflicts"]),
        vec!["/shared.txt".to_string()]
    );

    // CLI pairing validation is client-side: neither malformed request
    // reaches the authority, and both are usage errors.
    let missing = authority.err(&[
        "merge-resolve",
        "--plan",
        &plan_id,
        "--path",
        "/shared.txt",
        "--resolution",
        "workspace",
    ]);
    assert_eq!(err_kind(&missing), "invalid_input");
    let paired = authority.err(&[
        "merge-resolve",
        "--plan",
        &plan_id,
        "--path",
        "/shared.txt",
        "--resolution",
        "theirs",
        "--workspace",
        "ws-a",
    ]);
    assert_eq!(err_kind(&paired), "invalid_input");

    // the resolver workspace holds a THIRD content — neither committed side.
    // The workspace resolution harvests it into a custom entry and the plan
    // turns ready.
    write_host_file(&dir_a, "/shared.txt", "workspace-third-content");
    let resolved = authority.merge_resolve_workspace(&plan_id, "/shared.txt", "ws-a");
    assert_eq!(resolved["status"], "ready");
    assert_eq!(resolved["conflicts"][0]["resolution"], "custom");

    // the harvest left ws-a dirty: the dirty-workspace GC gate is intact
    authority.checkpoint();
    let refused = authority
        .gc()
        .expect_err("gc refuses the harvested workspace");
    assert_eq!(err_kind(&refused), "invalid_input");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("uncommitted delta"),
        "gc refusal names the uncommitted delta: {refused}"
    );

    // discarding ws-a's delta (the third content now lives only in the plan)
    // lets GC compact — the plan body must keep the custom entry's objects
    authority.ok(&["refresh", "--workspace", "ws-a"]);
    assert_eq!(read_host_file(&dir_a, "/shared.txt"), "a-side-edit");
    authority.checkpoint();
    authority.gc().expect("gc retains the plan's custom entry");

    // crash point: kill -9 with the resolved custom plan durable
    authority.kill9("custom plan crash");
    authority.restart_same_store("wsr");

    // a fresh process still sees the custom resolution on the durable plan
    let replanned = authority.merge_replan(&plan_id);
    assert_eq!(
        replanned["id"], plan["id"],
        "unchanged head replans to the same durable plan"
    );
    assert_eq!(replanned["conflicts"][0]["resolution"], "custom");

    // and publishes it: the materialized content is the third content the
    // directory itself has since discarded — proof the custom entry's blobs
    // survived checkpoint, GC, and the crash
    let merge = authority
        .merge_commit(&plan_id)
        .expect("custom plan publishes after restart");
    let mut parents = parents_of(&authority, &merge);
    parents.sort();
    let mut expected = vec![head_a, head_b];
    expected.sort();
    assert_eq!(parents, expected, "custom merge keeps two-parent ancestry");
    let dir_verify = materialize_for_verify(&mut authority, "verify-wsr", "agents/a/wsr", &merge);
    assert_eq!(
        read_host_file(&dir_verify, "/shared.txt"),
        "workspace-third-content"
    );

    authority.shutdown();
}

// ---------------------------------------------------------------------------
// 4. dirty host workspace blocks gc until commit, then checkpoint + gc pass
// ---------------------------------------------------------------------------

#[test]
fn dirty_workspace_blocks_gc_until_commit_checkpoint() {
    let mut authority = Authority::launch("gcgate");
    seed_branch(&mut authority, "main", "main", "/gc-base.txt", "gc-base-v0");

    let dir_d = fork_branch(&mut authority, "main", "ws-d", "agents/d/gc");
    write_host_file(&dir_d, "/gc-dirty.txt", "dirty-but-not-committed");
    // Explicit harvest WITHOUT commit (the CLI's separate harvest verb).
    authority.harvest("ws-d");
    assert_eq!(
        authority.dirty_paths("ws-d"),
        vec!["/gc-dirty.txt".to_string()],
        "harvest made the workspace dirty"
    );

    // Durable (checkpointed) store, dirty workspace: GC must refuse — the
    // workspace's uncommitted delta is exactly what GC must not sweep.
    authority.checkpoint();
    let refused = authority.gc().expect_err("gc refuses a dirty workspace");
    assert_eq!(
        err_kind(&refused),
        "invalid_input",
        "gc refusal kind: {refused}"
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("uncommitted delta"),
        "gc refusal names the uncommitted delta: {refused}"
    );

    // Commit clears the delta (commit harvests first); checkpoint + gc then
    // both succeed.
    authority.commit("ws-d", "agent-d", "task-d");
    assert_eq!(authority.dirty_paths("ws-d"), Vec::<String>::new());
    authority.checkpoint();
    authority.gc().expect("gc passes after commit + checkpoint");

    // And the committed content survives the sweep byte-identical.
    let head = authority.head_of("ws-d").expect("head after commit");
    let dir_verify = materialize_for_verify(&mut authority, "verify-gc", "agents/d/gc", &head);
    assert_eq!(
        read_host_file(&dir_verify, "/gc-dirty.txt"),
        "dirty-but-not-committed"
    );
    assert_eq!(read_host_file(&dir_verify, "/gc-base.txt"), "gc-base-v0");

    authority.shutdown();
}

// ---------------------------------------------------------------------------
// 5. kill -9 the authority: locks release, restart reattaches, plan durable
// ---------------------------------------------------------------------------

#[test]
fn kill9_restart_reattaches_durable_plan_and_gc_semantics() {
    let mut authority = Authority::launch("kill9");
    let seed_head = seed_branch(
        &mut authority,
        "main",
        "main",
        "/restart-base.txt",
        "restart-v0",
    );

    // Leave a DURABLE OPEN merge plan behind for the restart to find: a
    // same-file conflict between two forks of main.
    let dir_a = fork_branch(&mut authority, "main", "ws-a", "agents/a/kill9");
    let dir_b = fork_branch(&mut authority, "main", "ws-b", "agents/b/kill9");
    write_host_file(&dir_a, "/shared.txt", "a-before-crash");
    let head_a_pre = authority.commit("ws-a", "agent-a", "task-a");
    write_host_file(&dir_b, "/shared.txt", "b-before-crash");
    authority.commit("ws-b", "agent-b", "task-b");
    let plan = authority.merge_plan("ws-a", "agents/b/kill9");
    let plan_id = plan["id"].as_str().expect("plan id").to_string();
    assert_eq!(plan["status"], "open", "pre-crash plan is open");

    // Crash point: kill -9 while a plan is open and a second workspace is
    // mid-edit (never resolved, never checkpointed).
    let dir_dirty = authority.dir.join("host-agents-d-kill9");
    authority.workspace_create(
        "ws-d",
        "agents/d/kill9",
        Some(seed_head.as_str()),
        Some(&dir_dirty),
    );
    write_host_file(&dir_dirty, "/after-crash.txt", "written before the crash");
    authority.harvest("ws-d");
    assert!(!authority.dirty_paths("ws-d").is_empty());
    authority.kill9("mid-plan crash");
    // The socket file may survive the crash; a restart must not need it.

    // Restart on the SAME store: same store directory, fresh socket.
    authority.restart_same_store("kill9");

    // History intact through a fresh client process.
    let ws_main = "main-ro";
    authority.workspace_attach_branch(ws_main, "main");
    assert_eq!(
        authority.head_of(ws_main),
        Some(seed_head),
        "main head survived the crash"
    );
    let log = authority.ok(&["log", "--workspace", ws_main, "--limit", "10"]);
    assert!(
        !log["commits"].as_array().expect("log commits").is_empty(),
        "history readable after restart"
    );

    // A dir-backed re-attach of the pre-crash host directory works (its
    // metadata records the pre-crash head, which still is the branch head).
    authority.workspace_attach_root("ws-a2", &dir_a);
    assert_eq!(
        authority.head_of("ws-a2"),
        Some(head_a_pre),
        "pre-crash branch head intact through the re-attach"
    );

    // The durable plan survived; a fresh process evaluates it (would_block:
    // still conflicted), resolves theirs, and publishes it.
    let again = authority
        .merge_commit(&plan_id)
        .expect_err("durable plan still open after restart");
    assert!(
        is_would_block(&again),
        "post-restart evaluation reports would_block (plan persisted): {again}"
    );
    let resolved = authority.merge_resolve_theirs(&plan_id, "/shared.txt");
    assert_eq!(resolved["status"], "ready", "plan ready after resolution");
    let merge = authority
        .merge_commit(&plan_id)
        .expect("plan publishes after restart");
    assert_eq!(
        authority.head_of("ws-a2"),
        Some(merge.clone()),
        "restart completes the pre-crash merge"
    );
    authority.ok(&["refresh", "--workspace", "ws-a2"]);

    // Materialize the merged branch into a fresh dir and check content.
    let dir_verify =
        materialize_for_verify(&mut authority, "verify-kill9", "agents/a/kill9", &merge);
    assert_eq!(read_host_file(&dir_verify, "/shared.txt"), "b-before-crash");
    assert_eq!(
        read_host_file(&dir_verify, "/restart-base.txt"),
        "restart-v0"
    );

    // Directory modifications flow again on the re-attached host slot:
    // harvest → gc refuses (dirty), commit → checkpoint → gc passes. Same
    // semantics as before the crash.
    write_host_file(&dir_a, "/after-restart.txt", "written after the restart");
    authority.harvest("ws-a2");
    authority
        .gc()
        .expect_err("gc still refuses a dirty workspace after restart");
    authority.commit("ws-a2", "agent-a", "task-after-restart");
    authority.checkpoint();
    authority
        .gc()
        .expect("gc passes after restart commit + checkpoint");
    let head_final = authority.head_of("ws-a2").expect("final head");
    let dir_final = materialize_for_verify(
        &mut authority,
        "verify-kill9-final",
        "agents/a/kill9",
        &head_final,
    );
    assert_eq!(
        read_host_file(&dir_final, "/after-restart.txt"),
        "written after the restart",
        "post-restart directory edit committed and materialized"
    );

    authority.shutdown();
}

#[test]
fn stale_restart_requires_allow_stale_and_explicit_refresh() {
    let mut authority = Authority::launch("stale-restart");
    let dir_a = authority.dir.join("host-stale-a");
    authority.workspace_create("ws-a", "main", None, Some(&dir_a));
    write_host_file(&dir_a, "/base.txt", "base");
    authority.commit("ws-a", "agent-a", "stale-base");

    let dir_b = authority.dir.join("host-stale-b");
    authority.workspace_create("ws-b", "main", None, Some(&dir_b));
    write_host_file(&dir_b, "/advanced.txt", "advanced");
    authority.commit("ws-b", "agent-b", "stale-advanced");
    write_host_file(&dir_a, "/unharvested.txt", "preserve until refresh");
    authority.kill9("restart with a stale host directory");
    authority.restart_same_store("stale-restart");

    let root = dir_a.to_string_lossy().to_string();
    let strict = authority.err(&[
        "workspace-attach",
        "--workspace",
        "strict-stale",
        "--root",
        &root,
    ]);
    assert_eq!(err_kind(&strict), "would_block");
    assert_eq!(
        read_host_file(&dir_a, "/unharvested.txt"),
        "preserve until refresh"
    );
    authority.ok(&[
        "workspace-attach",
        "--workspace",
        "allowed-stale",
        "--root",
        &root,
        "--allow-stale",
    ]);
    assert_eq!(
        read_host_file(&dir_a, "/unharvested.txt"),
        "preserve until refresh"
    );
    authority.ok(&["refresh", "--workspace", "allowed-stale"]);
    assert!(!dir_a.join("unharvested.txt").exists());
    assert_eq!(read_host_file(&dir_a, "/advanced.txt"), "advanced");

    authority.shutdown();
}

#[test]
fn fan_in_partial_success_remote_lifecycle_and_restart() {
    let mut authority = Authority::launch("fanin");
    seed_branch(&mut authority, "main", "main", "/shared.txt", "base");
    let dir_a = fork_branch(&mut authority, "main", "ws-a", "remotes/a/main");
    let dir_b = fork_branch(&mut authority, "main", "ws-b", "remotes/b/main");
    let dir_c = fork_branch(&mut authority, "main", "ws-c", "remotes/c/main");
    write_host_file(&dir_a, "/a.txt", "a");
    let head_a = authority.commit("ws-a", "agent-a", "task-a");
    write_host_file(&dir_b, "/shared.txt", "b");
    authority.commit("ws-b", "agent-b", "task-b");
    write_host_file(&dir_c, "/c.txt", "c");
    let head_c = authority.commit("ws-c", "agent-c", "task-c");
    let dir_main = authority.dir.join("host-main");
    write_host_file(&dir_main, "/shared.txt", "main");
    write_host_file(&dir_main, "/parent.txt", "parent");
    let parent = authority.commit("main", "agent-main", "task-main");

    let fan_in_args = [
        "fan-in",
        "--workspace",
        "main",
        "--operation-id",
        "gate32-fanin",
        "--source",
        "remotes/a/main",
        "--source",
        "remotes/b/main",
        "--source",
        "remotes/c/main",
        "--continue-on-conflict",
        "--agent",
        "integrator",
        "--task",
        "gate32",
    ];
    let result = authority.ok(&fan_in_args);
    let report = &result["report"];
    assert_eq!(report["status"], "CompletedWithIssues");
    assert!(!dir_main.join("a.txt").exists());
    assert!(!dir_main.join("c.txt").exists());
    let merge_a = report["steps"][0]["status"]["Integrated"]["commit"]
        .as_str()
        .expect("A integrated")
        .to_string();
    assert_eq!(
        parents_of(&authority, &merge_a),
        vec![parent.clone(), head_a.clone()]
    );
    let plan_b = report["steps"][1]["status"]["Conflicted"]["plan"]["id"]
        .as_str()
        .expect("B conflict plan")
        .to_string();
    let merge_c = report["steps"][2]["status"]["Integrated"]["commit"]
        .as_str()
        .expect("C integrated despite B conflict")
        .to_string();
    assert_eq!(
        parents_of(&authority, &merge_c),
        vec![merge_a.clone(), head_c.clone()]
    );
    assert_eq!(report["final_head"], merge_c);

    let status = authority.ok(&["fan-in-status", "--operation-id", "gate32-fanin"]);
    assert_eq!(status["report"]["final_head"], merge_c);
    let listed = authority.ok(&["fan-in-list"]);
    assert_eq!(
        listed["reports"].as_array().expect("fan-in reports").len(),
        1
    );
    let again = authority.ok(&fan_in_args);
    assert_eq!(again["report"]["final_head"], merge_c);
    assert_eq!(authority.head_of("main"), Some(merge_c.clone()));
    authority.ok(&["refresh", "--workspace", "main"]);
    assert_eq!(read_host_file(&dir_main, "/shared.txt"), "main");
    assert_eq!(read_host_file(&dir_main, "/a.txt"), "a");
    assert_eq!(read_host_file(&dir_main, "/c.txt"), "c");

    let refs = authority.ok(&["remote-list", "--prefix", "remotes/"]);
    assert_eq!(refs["refs"].as_array().expect("remote refs").len(), 3);
    let active = authority.err(&[
        "remote-prune",
        "--remote-ref",
        "remotes/a/main",
        "--expected-old",
        &head_a,
    ]);
    assert_eq!(err_kind(&active), "would_block");
    authority.ok(&["workspace-detach", "--workspace", "ws-a"]);
    let wrong = authority.err(&[
        "remote-prune",
        "--remote-ref",
        "remotes/a/main",
        "--expected-old",
        &head_c,
    ]);
    assert_eq!(err_kind(&wrong), "would_block");
    let pruned = authority.ok(&[
        "remote-prune",
        "--remote-ref",
        "remotes/a/main",
        "--expected-old",
        &head_a,
    ]);
    assert_eq!(pruned["pruned"], true);
    let forgotten_remote = authority.ok(&[
        "remote-forget",
        "--remote-ref",
        "remotes/a/main",
        "--head",
        &head_a,
    ]);
    assert_eq!(forgotten_remote["forgotten"], true);
    let forgotten_remote = authority.ok(&[
        "remote-forget",
        "--remote-ref",
        "remotes/a/main",
        "--head",
        &head_a,
    ]);
    assert_eq!(forgotten_remote["forgotten"], false);
    let refs = authority.ok(&["remote-list"]);
    assert_eq!(refs["refs"].as_array().expect("remote refs").len(), 2);

    write_host_file(&dir_main, "/dirty.txt", "must block a new operation");
    let dirty = authority.err(&[
        "fan-in",
        "--workspace",
        "main",
        "--operation-id",
        "gate32-dirty",
        "--source",
        "remotes/c/main",
    ]);
    assert_eq!(err_kind(&dirty), "would_block");
    let missing = authority.err(&["fan-in-status", "--operation-id", "gate32-dirty"]);
    assert_eq!(err_kind(&missing), "not_found");
    authority.ok(&["refresh", "--workspace", "main"]);

    authority.kill9("fan-in report and conflict plan must survive");
    authority.restart_same_store("fanin");
    let recovered = authority.ok(&["fan-in-status", "--operation-id", "gate32-fanin"]);
    assert_eq!(recovered["report"]["final_head"], merge_c);
    assert_eq!(
        recovered["report"]["steps"][1]["status"]["Conflicted"]["plan"]["id"],
        plan_b
    );
    let resolved = authority.merge_resolve_theirs(&plan_b, "/shared.txt");
    assert_eq!(resolved["status"], "ready");
    let stale = authority
        .merge_commit(&plan_b)
        .expect_err("C advanced the target after B's conflict plan");
    assert!(
        is_would_block(&stale),
        "stale conflict plan fails closed: {stale}"
    );
    let aborted = authority.ok(&["fan-in-abort", "--operation-id", "gate32-fanin"]);
    assert_eq!(aborted["report"]["status"], "Aborted");
    let forgotten = authority.ok(&["fan-in-forget", "--operation-id", "gate32-fanin"]);
    assert_eq!(forgotten["forgotten"], true);
    authority.checkpoint();
    authority
        .gc()
        .expect("aborted fan-in and clean workspaces permit GC");
    authority.shutdown();
}

#[test]
fn p142_remote_clone_push_pull_and_recovery() {
    let mut source = Authority::launch_remote("p142-source");
    let mut destination = Authority::launch("p142-destination");
    let source_root = source.dir.join("root");
    let destination_root = destination.dir.join("root");

    let unauthenticated = Command::new("curl")
        .args(["-s", "-o", "/dev/null", "-w", "%{http_code}"])
        .arg(format!("{}/v1/refs/main", source.remote_url()))
        .output()
        .expect("probe unauthenticated remote ref");
    assert_eq!(String::from_utf8_lossy(&unauthenticated.stdout), "403");

    source.workspace_create("main", "main", None, Some(&source_root));
    write_host_file(&source_root, "/base.txt", "base");
    write_host_file(&source_root, "/shared.txt", "base");
    let c1 = source.commit("main", "agent-source", "p142");

    let cloned = destination.ok(&[
        "clone",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
    ]);
    assert_eq!(cloned["commit"], c1);
    assert!(cloned["bytes_fetched"].as_u64().unwrap() > 0);
    assert!(cloned["ranges_fetched"].as_u64().unwrap() > 0);
    destination.workspace_create("main", "main", Some(&c1), Some(&destination_root));
    assert_eq!(read_host_file(&destination_root, "/base.txt"), "base");

    write_host_file(&destination_root, "/from-destination.txt", "destination");
    let c2 = destination.commit("main", "agent-destination", "p142");
    let pushed = destination.ok(&[
        "push",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
        "--target-ref",
        "main",
        "--expected-old",
        &c1,
        "--operation-id",
        "p142-c2",
    ]);
    assert_eq!(pushed["commit"], c2);
    assert_eq!(source.head_of("main"), Some(c2.clone()));
    source.ok(&["refresh", "--workspace", "main"]);
    assert_eq!(
        read_host_file(&source_root, "/from-destination.txt"),
        "destination"
    );

    let retried = destination.ok(&[
        "push",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
        "--target-ref",
        "main",
        "--expected-old",
        &c1,
        "--operation-id",
        "p142-c2",
    ]);
    assert_eq!(retried["remote"]["idempotent"], true);
    assert_eq!(source.head_of("main"), Some(c2.clone()));

    write_host_file(&source_root, "/source-only.txt", "source");
    let c3 = source.commit("main", "agent-source", "p142");
    write_host_file(&destination_root, "/destination-only.txt", "destination");
    let c4 = destination.commit("main", "agent-destination", "p142");
    let rejected = destination.err(&[
        "push",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
        "--target-ref",
        "main",
        "--expected-old",
        &c2,
        "--operation-id",
        "p142-c4-rejected",
    ]);
    assert_eq!(err_kind(&rejected), "would_block");
    assert_eq!(source.head_of("main"), Some(c3.clone()));

    let pulled = destination.ok(&[
        "pull",
        "--workspace",
        "main",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
        "--agent",
        "agent-destination",
        "--task",
        "p142-pull",
    ]);
    assert_eq!(pulled["merged"], true);
    let merge = pulled["merge"]["commit"].as_str().unwrap().to_string();
    assert_eq!(
        parents_of(&destination, &merge),
        vec![c4.clone(), c3.clone()]
    );
    destination.ok(&["refresh", "--workspace", "main"]);
    assert_eq!(
        read_host_file(&destination_root, "/source-only.txt"),
        "source"
    );
    assert_eq!(
        read_host_file(&destination_root, "/destination-only.txt"),
        "destination"
    );

    let merged_push = destination.ok(&[
        "push",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
        "--target-ref",
        "main",
        "--expected-old",
        &c3,
        "--operation-id",
        "p142-merge",
    ]);
    assert_eq!(merged_push["commit"], merge);
    assert_eq!(source.head_of("main"), Some(merge.clone()));
    source.ok(&["refresh", "--workspace", "main"]);

    write_host_file(&source_root, "/shared.txt", "source-wins");
    let c5 = source.commit("main", "agent-source", "p142-conflict");
    write_host_file(&destination_root, "/shared.txt", "destination-keeps");
    let c6 = destination.commit("main", "agent-destination", "p142-conflict");
    let conflicted = destination.ok(&[
        "pull",
        "--workspace",
        "main",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
    ]);
    assert_eq!(conflicted["merged"], false);
    assert_eq!(conflicted["plan"]["status"], "open");
    assert_eq!(destination.head_of("main"), Some(c6.clone()));
    assert_eq!(
        read_host_file(&destination_root, "/shared.txt"),
        "destination-keeps"
    );
    let plan = conflicted["plan"]["id"].as_str().unwrap();
    let resolved = destination.merge_resolve_theirs(plan, "/shared.txt");
    assert_eq!(resolved["status"], "ready");
    let resolved_commit = destination.merge_commit(plan).unwrap();
    assert_eq!(
        parents_of(&destination, &resolved_commit),
        vec![c6, c5.clone()]
    );

    source.kill9("remote authority restart with cached artifacts");
    source.restart_same_store("p142");
    source.workspace_attach_root("main", &source_root);
    let fetched = destination.ok(&[
        "fetch-remote",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
    ]);
    assert_eq!(fetched["commit"], c5);
    destination.checkpoint();
    destination
        .gc()
        .expect("resolved history survives destination GC");
    source.checkpoint();
    source.gc().expect("pushed history survives source GC");
    assert_eq!(source.head_of("main"), Some(c5));
    destination.shutdown();
    source.shutdown();
}

#[test]
fn workspace_session_kill9_after_prepare_recovers_before_cas() {
    let mut authority = Authority::launch("workspace-prepare-crash");
    let root = authority.dir.join("host");
    authority.workspace_create("main", "main", None, Some(&root));
    write_host_file(&root, "/f.txt", "prepared-before-crash");
    let prepared = authority.ok(&["workspace-prepare", "--workspace", "main"]);
    let prepared_commit = prepared["prepared_commit"].as_str().unwrap().to_string();
    assert_eq!(authority.head_of("main"), None);

    authority.kill9("crash after durable prepare before CAS");
    authority.restart_same_store("prepare-crash");
    authority.workspace_attach_root("main", &root);
    let recovered = authority.ok(&["workspace-recover", "--workspace", "main"]);
    assert_eq!(recovered["settled"].as_array().unwrap().len(), 1);
    assert_eq!(recovered["settled"][0]["status"], "completed");
    assert_eq!(recovered["settled"][0]["head"], prepared_commit);
    assert_eq!(authority.head_of("main"), Some(prepared_commit));
    assert_eq!(read_host_file(&root, "/f.txt"), "prepared-before-crash");

    let repeated = authority.ok(&["workspace-recover", "--workspace", "main"]);
    assert_eq!(repeated["settled"].as_array().unwrap().len(), 0);
    authority.checkpoint();
    authority.gc().expect("recovered session history survives GC");
    authority.shutdown();
}

#[test]
fn workspace_session_prepare_publish_adopt_and_recover_end_to_end() {
    let mut authority = Authority::launch("workspace-session");
    let root = authority.dir.join("host");
    authority.workspace_create("main", "main", None, Some(&root));
    write_host_file(&root, "/f.txt", "one");

    let first = authority.ok(&[
        "workspace-prepare",
        "--workspace",
        "main",
        "--agent",
        "session-agent",
        "--turn",
        "1",
    ]);
    let first_id = first["id"].as_str().unwrap();
    let first_commit = first["prepared_commit"].as_str().unwrap().to_string();
    let repeated = authority.ok(&[
        "workspace-prepare",
        "--workspace",
        "main",
        "--agent",
        "session-agent",
        "--turn",
        "1",
    ]);
    assert_eq!(repeated["id"], first_id);
    assert_eq!(repeated["prepared_commit"], first_commit);
    assert_eq!(authority.head_of("main"), None);

    let published = authority.ok(&["workspace-publish", "--workspace", "main"]);
    assert_eq!(published["status"], "published");
    assert_eq!(published["commit"], first_commit);
    let adopted = authority.ok(&["workspace-adopt", "--workspace", "main"]);
    assert_eq!(adopted["adopt"]["status"], "adopted");
    assert_eq!(authority.head_of("main"), Some(first_commit.clone()));
    assert_eq!(read_host_file(&root, "/f.txt"), "one");

    write_host_file(&root, "/f.txt", "two");
    let second = authority.ok(&["workspace-prepare", "--workspace", "main"]);
    let second_commit = second["prepared_commit"].as_str().unwrap().to_string();
    authority.ok(&["workspace-publish", "--workspace", "main"]);
    authority.kill9("crash after session CAS before adopt");
    authority.restart_same_store("session");
    authority.ok(&[
        "workspace-attach",
        "--workspace",
        "main",
        "--root",
        root.to_str().unwrap(),
        "--allow-stale",
    ]);
    let recovered = authority.ok(&["workspace-recover", "--workspace", "main"]);
    assert_eq!(recovered["settled"][0]["status"], "completed");
    assert_eq!(recovered["settled"][0]["head"], second_commit);
    assert_eq!(authority.head_of("main"), Some(second_commit.clone()));
    assert_eq!(read_host_file(&root, "/f.txt"), "two");

    let third = authority.ok(&["workspace-prepare", "--workspace", "main"]);
    assert!(authority.ok(&[
        "workspace-abort",
        "--workspace",
        "main",
        "--intent",
        third["id"].as_str().unwrap(),
    ])["aborted"]
        .as_bool()
        .unwrap());
    assert_eq!(authority.head_of("main"), Some(second_commit));
    authority.checkpoint();
    authority.gc().expect("session records settled before GC");
    authority.shutdown();
}

#[test]
fn runtime_bundle_fetch_pull_push_and_gc_preserve_exact_pairing() {
    use agentvfs::commit::{Commit, RuntimeCompat};
    use agentvfs::hash::{hash_to_hex, object_hash};
    use agentvfs::memsnap::{
        encode_manifest, load_manifest, verify_memory_closure, BlockManifest, Manifest, CHUNK_TAG,
        MANIFEST_VERSION_FC, MMAN_TAG, MTAIL_TAG, PAGE_SIZE,
    };
    use agentvfs::pack_store::MemStore;
    use agentvfs::tree_serialize::serialize_working_tree_v2;
    use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};
    use agentvfs::ObjectStore;

    let dir = unique_dir("runtime-bundle-source");
    std::fs::create_dir_all(&dir).unwrap();
    let store_root = dir.join("store");
    let store = ObjectStore::new_pack(&store_root);
    store.init_layout().unwrap();
    let wt = WorkingTree::new();
    let (uid, gid) = (unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let base_blob = store.write_blob(b"base").unwrap();
    wt.upsert(
        b"/base.txt",
        Entry {
            kind: EntryKind::Blob,
            hash: base_blob,
            mode: 0o100644,
            uid,
            gid,
            attrs: None,
        },
    );
    let base_tree = serialize_working_tree_v2(&wt, &store, &mut Vec::new(), None).unwrap();
    let base = store.write_commit(&Commit::new(base_tree, Vec::new(), 1)).unwrap();
    wt.upsert(
        b"/runtime.txt",
        Entry {
            kind: EntryKind::Blob,
            hash: store.write_blob(b"runtime").unwrap(),
            mode: 0o100644,
            uid,
            gid,
            attrs: None,
        },
    );
    let runtime_tree = serialize_working_tree_v2(&wt, &store, &mut Vec::new(), None).unwrap();

    let mut mem = MemStore::open(&store_root).unwrap();
    let mut zero_body = PAGE_SIZE.to_le_bytes().to_vec();
    zero_body.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
    mem.write_record(CHUNK_TAG, &zero_body).unwrap();
    let mut page_body = PAGE_SIZE.to_le_bytes().to_vec();
    page_body.extend_from_slice(&[7u8; PAGE_SIZE as usize]);
    let page = mem.write_record(CHUNK_TAG, &page_body).unwrap();
    let tail = mem
        .write_record(MTAIL_TAG, &4u64.to_le_bytes().into_iter().chain(*b"tail").collect::<Vec<_>>())
        .unwrap();
    let manifest = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 1,
        instance_id: 2,
        version_id: 3,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: PAGE_SIZE,
            page_hashes: vec![page],
        }],
        tail_hash: tail,
        branch: "main".into(),
        fs_root: runtime_tree,
    };
    let manifest_body = encode_manifest(&manifest).unwrap();
    let mman = object_hash(MMAN_TAG, &manifest_body);
    mem.note_mem_anchor(&runtime_tree, &mman).unwrap();
    mem.write_record(MMAN_TAG, &manifest_body).unwrap();
    mem.commit().unwrap();

    let mut runtime_commit = Commit::new(runtime_tree, vec![base], 2);
    runtime_commit.runtime_snapshot_ref = Some(mman);
    runtime_commit.runtime_compat = Some(RuntimeCompat::new(
        "firecracker",
        "1.8.0",
        4096,
        1,
        "test-machine",
    ));
    let runtime_head = store.write_commit(&runtime_commit).unwrap();
    store.write_ref("main", &runtime_head).unwrap();
    let base_hex = hash_to_hex(&base);
    let runtime_hex = hash_to_hex(&runtime_head);
    drop(mem);
    drop(store);

    let listen = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut source = Authority::spawn_at_with_remote(
        &dir,
        &dir.join("repo.sock"),
        &store_root,
        Some(listen),
    );
    source.owns_dir = true;
    let mut destination = Authority::launch("runtime-bundle-destination");
    let probe = std::process::Command::new("curl")
        .args(["-sS", "--noproxy", "*", "-H"])
        .arg(format!("X-AgentVFS-Token: {REMOTE_TOKEN}"))
        .arg(format!("{}/v1/artifacts/{runtime_hex}", source.remote_url()))
        .output()
        .unwrap();
    let probe_body: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(probe_body["ok"], false);
    assert_eq!(probe_body["error"]["kind"], "invalid_input");
    let _refused = destination.err(&[
        "fetch-remote",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
    ]);

    let fetched = destination.ok(&[
        "fetch-remote",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
        "--bundle",
    ]);
    assert_eq!(fetched["commit"], runtime_hex);
    assert_eq!(fetched["runtime_refs"][0], hash_to_hex(&mman));
    let shown = destination.ok(&["show", "--target", &runtime_hex]);
    assert_eq!(shown["commit"]["commit"]["runtime_snapshot_ref"], hash_to_hex(&mman));
    assert_eq!(shown["commit"]["commit"]["runtime_compat"]["vmm"], "firecracker");

    let host_root = destination.dir.join("host");
    destination.workspace_create("main", "main", Some(&base_hex), Some(&host_root));
    write_host_file(&host_root, "/local.txt", "local");
    let local = destination.commit("main", "agent-local", "runtime-merge");
    let pulled = destination.ok(&[
        "pull",
        "--workspace",
        "main",
        "--url",
        source.remote_url(),
        "--source-ref",
        "main",
        "--bundle",
    ]);
    assert_eq!(pulled["merged"], true);
    let merged = pulled["merge"]["commit"].as_str().unwrap().to_string();
    assert_eq!(parents_of(&destination, &merged), vec![local, runtime_hex.clone()]);
    let merged_show = destination.ok(&["show", "--target", &merged]);
    assert!(merged_show["commit"]["commit"]["runtime_snapshot_ref"].is_null());

    let mut third = Authority::launch_remote("runtime-bundle-third");
    let pushed = destination.ok(&[
        "push",
        "--url",
        third.remote_url(),
        "--source-ref",
        "main",
        "--target-ref",
        "main",
        "--operation-id",
        "runtime-bundle-push",
        "--bundle",
    ]);
    assert_eq!(pushed["commit"], merged);
    let third_show = third.ok(&["show", "--target", &runtime_hex]);
    assert_eq!(third_show["commit"]["commit"]["runtime_snapshot_ref"], hash_to_hex(&mman));

    destination.shutdown();
    third.shutdown();
    source.shutdown();
    let reopened = ObjectStore::new_pack(&third.store);
    reopened.init_layout().unwrap();
    let reopened_mem = MemStore::open(&third.store).unwrap();
    reopened.gc(true).unwrap();
    assert_eq!(hash_to_hex(&reopened.read_ref("main").unwrap().unwrap()), merged);
    let resolved = load_manifest(&reopened_mem, &mman).unwrap();
    assert_eq!(resolved.fs_root, runtime_tree);
    assert_eq!(resolved.blocks[0].page_hashes, vec![page]);
    verify_memory_closure(&reopened_mem, &[mman]).unwrap();
}

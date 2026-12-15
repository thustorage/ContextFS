//! Authority protocol + DTO tests (Pando M1): every request/response shape,
//! stable error kinds, the host-workspace commit/merge lifecycle, layered
//! read-only fetch, GC/checkpoint contracts, and a REAL-process serve socket
//! roundtrip (stale-socket recovery, 0600 permissions, 1 MiB limit, clean
//! shutdown exit).

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use agentvfs::authority::{Authority, MAX_REQUEST_BYTES, PROTOCOL_VERSION};
use agentvfs::hash::{hash_to_hex, hex_to_hash_strict};
use agentvfs::merge_state::{MergePlanStatus, MergeResolution};
use agentvfs::object_store::ObjectStore;
use agentvfs::repository::{CommitProvenance, Repository};
use agentvfs::resource::ResourceLimits;
use agentvfs::working_tree::WorkingTree;
use agentvfs::workspace::Deployment;
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn open_authority() -> (TempDir, Authority) {
    let tmp = tempfile::tempdir().unwrap();
    let authority = Authority::open(&tmp.path().join("store")).unwrap();
    (tmp, authority)
}

fn call(authority: &Authority, request: Value) -> Value {
    let line = authority.handle_line(&serde_json::to_string(&request).unwrap());
    serde_json::from_str(&line).expect("authority response is one JSON line")
}

fn ok(authority: &Authority, request: Value) -> Value {
    let response = call(authority, request.clone());
    assert_eq!(
        response["ok"],
        json!(true),
        "expected success for {request}: {response}"
    );
    response["result"].clone()
}

fn expect_error(authority: &Authority, request: Value, kind: &str) -> String {
    let response = call(authority, request);
    assert_eq!(response["ok"], json!(false), "expected failure: {response}");
    assert_eq!(
        response["error"]["kind"],
        json!(kind),
        "wrong kind: {response}"
    );
    response["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn host(authority: &Authority, id: &str, branch: &str, root: &Path) -> Value {
    ok(
        authority,
        json!({
            "op": "workspace-create",
            "workspace": id,
            "branch": branch,
            "root": root.to_string_lossy(),
        }),
    )
}

fn write_file(root: &Path, name: &str, content: &str) {
    std::fs::write(root.join(name), content).unwrap();
}

fn provenanced_commit(authority: &Authority, id: &str) -> Value {
    ok(
        authority,
        json!({
            "op": "commit",
            "workspace": id,
            "agent": "agent-a",
            "task": "task-1",
            "turn": 7,
            "tool_call": "tc-9",
        }),
    )
}

// ---------------------------------------------------------------------------
// protocol basics
// ---------------------------------------------------------------------------

#[test]
fn dirty_byte_limit_counts_chunked_content_not_manifest_size() {
    let tmp = tempfile::tempdir().unwrap();
    let authority = Authority::open_with_limits(
        &tmp.path().join("store"),
        ResourceLimits {
            max_dirty_bytes: Some(1024),
            ..ResourceLimits::default()
        },
    )
    .unwrap();
    let root = tmp.path().join("main");
    host(&authority, "main", "main", &root);
    std::fs::write(root.join("large.bin"), vec![7u8; 1024 * 1024 + 17]).unwrap();
    expect_error(
        &authority,
        json!({"op": "commit", "workspace": "main"}),
        "would_block",
    );
    std::fs::remove_file(root.join("large.bin")).unwrap();
    write_file(&root, "small.txt", "small");
    ok(&authority, json!({"op": "commit", "workspace": "main"}));
}

#[test]
fn ping_and_shutdown_set_the_flag() {
    let (_tmp, authority) = open_authority();
    let pong = ok(&authority, json!({"op": "ping"}));
    assert_eq!(pong["pong"], json!(true));
    assert_eq!(pong["protocol"], json!(PROTOCOL_VERSION));
    assert_eq!(pong["service"], json!("agentvfs-repo"));
    assert_eq!(pong["resource_limits"]["max_watchers"], json!(256));
    assert_eq!(pong["resource_limits"]["fan_in_max_sources"], json!(128));
    let unlimited_tmp = tempfile::tempdir().unwrap();
    let unlimited = Authority::open_with_limits(
        &unlimited_tmp.path().join("store"),
        ResourceLimits {
            max_watchers: usize::MAX,
            fan_in_max_sources: usize::MAX,
            ..ResourceLimits::default()
        },
    )
    .unwrap();
    let pong = ok(&unlimited, json!({"op": "ping"}));
    assert_eq!(pong["resource_limits"]["max_workspaces"], Value::Null);
    assert_eq!(pong["resource_limits"]["max_watchers"], Value::Null);
    assert_eq!(pong["resource_limits"]["fan_in_max_sources"], Value::Null);
    assert_eq!(pong["resource_limits"]["max_dirty_entries"], Value::Null);
    assert_eq!(pong["resource_limits"]["max_dirty_bytes"], Value::Null);
    for capability in [
        "fan-in",
        "remote-lifecycle",
        "watch-v1",
        "commit-metadata-v2",
        "artifact-fetch-v1",
        "remote-push-v1",
        "merge-replan-v1",
        "edit-ops-v1",
        "merge-resolve-entry-v1",
        "merge-file-kind-v1",
        "rebase-linear-v1",
        "resource-limits-v1",
    ] {
        assert!(pong["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!(capability)));
    }
    assert!(!authority.should_shutdown());
    assert_eq!(
        ok(&authority, json!({"op": "shutdown"}))["shutdown"],
        json!(true)
    );
    assert!(authority.should_shutdown());
}

#[test]
fn malformed_requests_answer_invalid_input() {
    let (_tmp, authority) = open_authority();
    for line in [
        "",
        "not json",
        "[]",
        "{\"op\":\"nope\"}",
        "{\"op\":\"workspace-create\"}",
        "{\"op\":\"commit\"}",
    ] {
        let response: Value =
            serde_json::from_str(&authority.handle_line(line)).expect("response is JSON");
        assert_eq!(response["ok"], json!(false), "line: {line}");
        assert_eq!(
            response["error"]["kind"],
            json!("invalid_input"),
            "line: {line}"
        );
    }
}

#[test]
fn authority_holds_the_store_writer_lock() {
    let (tmp, _authority) = open_authority();
    let second = ObjectStore::new_pack(&tmp.path().join("store"));
    let err = second.init_layout().unwrap_err();
    assert!(err.to_string().contains("writer.lock"), "got: {err}");
}

// ---------------------------------------------------------------------------
// workspace lifecycle
// ---------------------------------------------------------------------------

#[test]
fn api_workspace_create_attach_list_shapes() {
    let (_tmp, authority) = open_authority();
    let info = ok(
        &authority,
        json!({"op": "workspace-create", "workspace": "w1", "branch": "main"}),
    );
    assert_eq!(info["id"], json!("w1"));
    assert_eq!(info["branch"], json!("main"));
    assert_eq!(info["deployment"], json!("host"));
    assert!(info["root"].is_null());
    assert!(info["head"].is_null());

    // duplicate workspace id is a conflict
    expect_error(
        &authority,
        json!({"op": "workspace-create", "workspace": "w1", "branch": "other"}),
        "conflict",
    );

    // API-only workspaces can commit their (empty) overlay: main gets a head
    let published = ok(&authority, json!({"op": "commit", "workspace": "w1"}));
    let head = published["commit"].as_str().unwrap().to_string();

    // a second workspace on the now-born branch loses the create race
    expect_error(
        &authority,
        json!({"op": "workspace-create", "workspace": "w2", "branch": "main"}),
        "would_block",
    );

    // attach by branch sees the head
    let attached = ok(
        &authority,
        json!({"op": "workspace-attach", "workspace": "w3", "branch": "main"}),
    );
    assert_eq!(attached["head"], json!(head));

    // attach ambiguity and absence
    expect_error(
        &authority,
        json!({"op": "workspace-attach", "workspace": "w4", "branch": "main", "root": "/tmp/x"}),
        "invalid_input",
    );
    expect_error(
        &authority,
        json!({"op": "workspace-attach", "workspace": "w4"}),
        "invalid_input",
    );
    expect_error(
        &authority,
        json!({"op": "workspace-attach", "workspace": "w4", "branch": "ghost"}),
        "not_found",
    );

    let list = ok(&authority, json!({"op": "workspace-list"}));
    let ids: Vec<&str> = list["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ws| ws["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["w1", "w3"]);

    // API-only status/diff read the overlay (no harvest)
    let status = ok(&authority, json!({"op": "status", "workspace": "w1"}));
    assert_eq!(status["deployment"], json!("host"));
    assert_eq!(status["branch"], json!("main"));
    assert_eq!(status["head"], json!(head));
    assert_eq!(status["dirty"], json!([]));
    assert!(status.get("stale").is_none());
    expect_error(
        &authority,
        json!({"op": "status", "workspace": "w1", "harvest": true}),
        "invalid_input",
    );
    let diff = ok(&authority, json!({"op": "diff", "workspace": "w1"}));
    assert_eq!(diff["dirty"], json!([]));
    expect_error(
        &authority,
        json!({"op": "status", "workspace": "ghost"}),
        "not_found",
    );
}

// ---------------------------------------------------------------------------
// host workspace: harvest / commit / status / diff / show / log
// ---------------------------------------------------------------------------

#[test]
fn host_workspace_harvest_commit_show_log() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("dir1");
    let info = host(&authority, "w1", "main", &dir);
    assert_eq!(info["root"], json!(dir.to_string_lossy()));
    assert!(info["head"].is_null());

    // default status reads the overlay only: the on-disk file is invisible
    write_file(&dir, "hello.txt", "hi");
    let status = ok(&authority, json!({"op": "status", "workspace": "w1"}));
    assert_eq!(status["tree"]["dirty"], json!([]));
    assert_eq!(status["stale"], json!(false));
    assert!(status["materialized_head"].is_null());
    assert!(status["committed_head"].is_null());
    assert!(status["tree"]["branch"].is_string());

    let status = ok(
        &authority,
        json!({"op": "status", "workspace": "w1", "harvest": true}),
    );
    let dirty = status["tree"]["dirty"].as_array().unwrap();
    assert_eq!(dirty.len(), 1);
    assert_eq!(dirty[0]["op"], json!("file"));
    assert_eq!(dirty[0]["path"], json!("/hello.txt"));

    let diff = ok(
        &authority,
        json!({"op": "diff", "workspace": "w1", "harvest": true}),
    );
    assert_eq!(diff["dirty"].as_array().unwrap().len(), 1);

    let published = provenanced_commit(&authority, "w1");
    assert!(!published["root"].as_str().unwrap().is_empty());
    let commit_hex = published["commit"].as_str().unwrap().to_string();

    let status = ok(&authority, json!({"op": "status", "workspace": "w1"}));
    assert_eq!(status["tree"]["dirty"], json!([]));
    assert_eq!(status["stale"], json!(false));
    assert_eq!(status["head"], json!(commit_hex));

    // show DTO: entries carry lossless path_hex; commit DTO carries provenance
    let shown = ok(&authority, json!({"op": "show", "target": commit_hex}));
    let entries = shown["entries"].as_array().unwrap();
    let hello = entries
        .iter()
        .find(|entry| entry["path"] == json!("/hello.txt"))
        .expect("hello.txt entry");
    assert_eq!(hello["path_hex"], json!("2f68656c6c6f2e747874"));
    assert_eq!(hello["kind"], json!("blob"));
    assert_eq!(shown["commit"]["commit"]["agent_id"], json!("agent-a"));
    assert_eq!(shown["commit"]["commit"]["task_id"], json!("task-1"));
    assert_eq!(shown["commit"]["commit"]["session_id"], json!(7));
    assert_eq!(shown["commit"]["commit"]["turn_id"], json!(7));
    assert_eq!(shown["commit"]["commit"]["tool_call_id"], json!("tc-9"));
    assert_eq!(
        shown["commit"]["commit"]["label"],
        json!("turn=7 tool_call=tc-9")
    );

    let log = ok(&authority, json!({"op": "log", "workspace": "w1"}));
    let commits = log["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["id"], json!(commit_hex));
    assert_eq!(log["branch"], json!("main"));
}

#[test]
fn show_exposes_edit_operations_for_read_only_inspection() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("dir");
    host(&authority, "w1", "main", &dir);
    write_file(&dir, "f", "aOOdef");
    let published = ok(
        &authority,
        json!({
            "op": "commit",
            "workspace": "w1",
            "agent": "agent-a",
            "task": "task-1",
            "turn": 7,
            "tool_call": "tc-9",
            "edit_ops": [{
                "path_hex": "2f66",
                "start": 1,
                "end": 3,
                "replacement_hex": "4f4f",
            }],
        }),
    );
    let shown = ok(&authority, json!({"op": "show", "target": published["commit"]}));
    assert_eq!(
        shown["commit"]["commit"]["edit_ops"],
        json!([{"path_hex": "2f66", "start": 1, "end": 3, "replacement_hex": "4f4f"}])
    );
}

#[test]
fn raw_byte_paths_survive_via_path_hex_and_lossy() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    // The library's inspection surface (live_diff / show's diff) is
    // UTF-8-strict by design (the tree_delta wire rule), but the MERGE
    // surface keeps raw-byte vpaths: a conflict on a non-UTF-8 path crosses
    // the protocol with a lossless `path_hex` beside the lossy rendering,
    // and the resolved content materializes under the exact raw name.
    let (tmp, authority) = open_authority();
    let dir1 = tmp.path().join("dir1");
    let dir2 = tmp.path().join("dir2");
    host(&authority, "w1", "main", &dir1);
    write_file(&dir1, "base.txt", "base");
    let c1 = provenanced_commit(&authority, "w1")["commit"]
        .as_str()
        .unwrap()
        .to_string();

    ok(
        &authority,
        json!({
            "op": "workspace-create",
            "workspace": "w2",
            "branch": "feat",
            "from": c1,
            "root": dir2.to_string_lossy(),
        }),
    );
    let weird = OsStr::from_bytes(b"we\xffird.txt");
    std::fs::write(dir1.join(weird), b"main content").unwrap();
    std::fs::write(dir2.join(weird), b"feat content").unwrap();
    let _ = provenanced_commit(&authority, "w1");
    let _ = provenanced_commit(&authority, "w2");

    let plan = ok(
        &authority,
        json!({"op": "merge-plan", "workspace": "w1", "source": "feat"}),
    );
    let conflicts = plan["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0]["path_hex"], json!("2f7765ff6972642e747874"));
    let lossy = conflicts[0]["path"].as_str().unwrap();
    assert!(lossy.contains('\u{FFFD}'), "lossy rendering: {lossy}");

    let plan_id = plan["id"].as_str().unwrap().to_string();
    // the raw-byte conflict path resolves through its lossless hex form (the
    // lossy UTF-8 rendering is display-only)
    let conflict_hex = conflicts[0]["path_hex"].as_str().unwrap().to_string();
    ok(
        &authority,
        json!({
            "op": "merge-resolve",
            "plan": plan_id,
            "path_hex": conflict_hex,
            "resolution": "theirs",
        }),
    );
    ok(&authority, json!({"op": "merge-commit", "plan": plan_id}));
    assert_eq!(
        std::fs::read(dir1.join(weird)).unwrap(),
        b"main content".to_vec(),
        "merge must not implicitly overwrite a host directory"
    );
    ok(&authority, json!({"op": "refresh", "workspace": "w1"}));
    assert_eq!(
        std::fs::read(dir1.join(weird)).unwrap(),
        b"feat content".to_vec()
    );

    // the UTF-8-strict inspection contract stays loud, never silent
    std::fs::write(dir1.join(weird), b"dirty again").unwrap();
    expect_error(
        &authority,
        json!({"op": "diff", "workspace": "w1", "harvest": true}),
        "invalid_input",
    );
}

// ---------------------------------------------------------------------------
// merge lifecycle
// ---------------------------------------------------------------------------

#[test]
fn merge_lifecycle_conflict_and_cross_client_resolution() {
    let (tmp, authority) = open_authority();
    let dir1 = tmp.path().join("dir1");
    let dir2 = tmp.path().join("dir2");
    host(&authority, "w1", "main", &dir1);
    write_file(&dir1, "hello.txt", "hi");
    let c1 = provenanced_commit(&authority, "w1")["commit"]
        .as_str()
        .unwrap()
        .to_string();

    ok(
        &authority,
        json!({
            "op": "workspace-create",
            "workspace": "w2",
            "branch": "feat",
            "from": c1,
            "root": dir2.to_string_lossy(),
        }),
    );
    write_file(&dir2, "feat.txt", "feature");
    let c2 = provenanced_commit(&authority, "w2")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(c1, c2);

    // disjoint change: fast-forward plan, published, host dir materialized
    let plan = ok(
        &authority,
        json!({"op": "merge-plan", "workspace": "w1", "source": "feat"}),
    );
    assert_eq!(plan["status"], json!("ready"));
    assert_eq!(plan["kind"], json!("fast_forward"));
    assert_eq!(plan["conflicts"], json!([]));
    assert_eq!(plan["target_branch"], json!("main"));
    let plan_id = plan["id"].as_str().unwrap().to_string();
    let published = ok(&authority, json!({"op": "merge-commit", "plan": plan_id}));
    assert_eq!(published["branch"], json!("main"));
    assert!(!dir1.join("feat.txt").exists());
    ok(&authority, json!({"op": "refresh", "workspace": "w1"}));
    assert_eq!(
        std::fs::read_to_string(dir1.join("feat.txt")).unwrap(),
        "feature"
    );

    // same path edited on both sides: durable conflict, resolved with only
    // the plan id — as another client process would
    write_file(&dir1, "shared.txt", "main version");
    write_file(&dir2, "shared.txt", "feat version");
    let c3 = provenanced_commit(&authority, "w1")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    let c4 = provenanced_commit(&authority, "w2")["commit"]
        .as_str()
        .unwrap()
        .to_string();

    let plan = ok(
        &authority,
        json!({"op": "merge-plan", "workspace": "w1", "source": "feat"}),
    );
    assert_eq!(plan["status"], json!("open"));
    assert_eq!(plan["kind"], json!("merge"));
    let conflicts = plan["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0]["path"], json!("/shared.txt"));
    assert_eq!(conflicts[0]["path_hex"], json!("2f7368617265642e747874"));
    // shared.txt does not exist in the merge base (both sides added it after
    // the common ancestor), so the deterministic kind is add_add
    assert_eq!(conflicts[0]["kind"], json!("add_add"));
    assert_eq!(conflicts[0]["file_kind"], json!("text"));
    assert!(conflicts[0]["resolution_hints"]
        .as_array()
        .unwrap()
        .contains(&json!("workspace")));
    let plan_id = plan["id"].as_str().unwrap().to_string();

    // an unresolved plan cannot publish and the heads stay put
    let message = expect_error(
        &authority,
        json!({"op": "merge-commit", "plan": plan_id}),
        "would_block",
    );
    assert!(message.contains("unresolved"), "message: {message}");
    let log = ok(
        &authority,
        json!({"op": "log", "workspace": "w1", "limit": 1}),
    );
    assert_eq!(log["commits"][0]["id"], json!(c3));

    let resolved = ok(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/shared.txt", "resolution": "theirs"}),
    );
    assert_eq!(resolved["status"], json!("ready"));
    assert_eq!(resolved["conflicts"][0]["resolution"], json!("theirs"));

    ok(&authority, json!({"op": "merge-commit", "plan": plan_id}));
    assert_eq!(
        std::fs::read_to_string(dir1.join("shared.txt")).unwrap(),
        "main version",
        "the resolved tree waits for an explicit host refresh"
    );
    ok(&authority, json!({"op": "refresh", "workspace": "w1"}));
    assert_eq!(
        std::fs::read_to_string(dir1.join("shared.txt")).unwrap(),
        "feat version"
    );
    let log = ok(
        &authority,
        json!({"op": "log", "workspace": "w1", "limit": 1}),
    );
    let parents = log["commits"][0]["commit"]["parents"].as_array().unwrap();
    assert_eq!(parents.len(), 2);
    assert!(parents.contains(&json!(c3)) && parents.contains(&json!(c4)));

    // a fresh conflict aborts cleanly; a second abort reports false
    write_file(&dir1, "shared.txt", "main again");
    write_file(&dir2, "shared.txt", "feat again");
    let _ = provenanced_commit(&authority, "w1");
    let _ = provenanced_commit(&authority, "w2");
    let plan = ok(
        &authority,
        json!({"op": "merge-plan", "workspace": "w1", "source": "feat"}),
    );
    let plan_id = plan["id"].as_str().unwrap().to_string();
    assert_eq!(
        ok(&authority, json!({"op": "merge-abort", "plan": plan_id}))["aborted"],
        json!(true)
    );
    assert_eq!(
        ok(&authority, json!({"op": "merge-abort", "plan": plan_id}))["aborted"],
        json!(false)
    );
}

#[test]
fn authority_rebase_resolves_and_publishes_linear_history() {
    let (tmp, authority) = open_authority();
    let main_dir = tmp.path().join("main");
    let feature_dir = tmp.path().join("feature");
    host(&authority, "main", "main", &main_dir);
    write_file(&main_dir, "shared.txt", "base");
    let base = provenanced_commit(&authority, "main")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    ok(
        &authority,
        json!({
            "op": "workspace-create", "workspace": "feature", "branch": "feature",
            "from": base, "root": feature_dir.to_string_lossy(),
        }),
    );
    write_file(&feature_dir, "shared.txt", "feature");
    let original = provenanced_commit(&authority, "feature")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    write_file(&main_dir, "shared.txt", "main");
    let onto = provenanced_commit(&authority, "main")["commit"]
        .as_str()
        .unwrap()
        .to_string();

    let denied = expect_error(
        &authority,
        json!({
            "op": "rebase-start", "workspace": "feature", "onto": "main",
            "expected_head": original, "allow_rewrite": false,
        }),
        "invalid_input",
    );
    assert!(denied.contains("allow_rewrite"));
    write_file(&feature_dir, "dirty.txt", "uncommitted");
    expect_error(
        &authority,
        json!({
            "op": "rebase-start", "workspace": "feature", "onto": "main",
            "expected_head": original, "allow_rewrite": true,
        }),
        "would_block",
    );
    std::fs::remove_file(feature_dir.join("dirty.txt")).unwrap();
    let started = ok(
        &authority,
        json!({
            "op": "rebase-start", "workspace": "feature", "onto": "main",
            "expected_head": original, "allow_rewrite": true,
        }),
    );
    let outcome = &started["outcome"];
    assert_eq!(outcome["status"], json!("open"));
    let plan_id = outcome["rebase"]["id"].as_str().unwrap().to_string();
    assert_eq!(outcome["rebase"]["original_head"], json!(original));
    assert_eq!(outcome["rebase"]["plan"]["base"], json!(base));
    assert_eq!(outcome["rebase"]["plan"]["ours"], json!(onto));
    assert_eq!(outcome["rebase"]["plan"]["theirs"], json!(original));
    assert_eq!(outcome["rebase"]["plan"]["conflicts"][0]["file_kind"], json!("text"));

    write_file(&feature_dir, "shared.txt", "combined");
    let resolved = ok(
        &authority,
        json!({
            "op": "merge-resolve", "plan": plan_id, "path": "/shared.txt",
            "resolution": "workspace", "workspace": "feature",
        }),
    );
    assert_eq!(resolved["status"], json!("ready"));
    let continued = ok(&authority, json!({"op": "rebase-continue", "plan": plan_id}));
    assert_eq!(continued["outcome"]["status"], json!("completed"));
    assert_eq!(continued["outcome"]["replayed"], json!(1));
    assert_eq!(
        std::fs::read_to_string(feature_dir.join("shared.txt")).unwrap(),
        "combined"
    );
    let log = ok(&authority, json!({"op": "log", "workspace": "feature", "limit": 1}));
    let parents = log["commits"][0]["commit"]["parents"].as_array().unwrap();
    assert_eq!(parents, &vec![json!(onto)]);
    assert_eq!(log["commits"][0]["commit"]["edit_ops"].as_array().unwrap().len(), 0);
    assert_eq!(
        ok(&authority, json!({"op": "show", "target": original}))["commit"]["id"],
        json!(original)
    );
    expect_error(&authority, json!({"op": "rebase-status", "plan": plan_id}), "not_found");
}

#[test]
fn merge_plan_rejects_self_and_unknown_sources() {
    let (_tmp, authority) = open_authority();
    ok(
        &authority,
        json!({"op": "workspace-create", "workspace": "w1", "branch": "main"}),
    );
    let message = expect_error(
        &authority,
        json!({"op": "merge-plan", "workspace": "w1", "source": "main"}),
        "invalid_input",
    );
    assert!(message.contains("itself"), "message: {message}");
    expect_error(
        &authority,
        json!({"op": "merge-plan", "workspace": "w1", "source": "ghost"}),
        "not_found",
    );
    expect_error(
        &authority,
        json!({"op": "merge-resolve", "plan": &"0".repeat(64), "path": "/p", "resolution": "both"}),
        "invalid_input",
    );
}

/// P145: `resolution: "workspace"` harvests a host slot and turns the
/// conflict path's live directory state into a custom `MergeResolution::Entry`.
/// Files carry the unharvested third content; directories are re-serialized
/// from the live descendants (the overlay's tree hash must not be trusted —
/// it is stale after an in-place file edit and ZERO after metadata changes).
/// A missing path refuses without touching the plan, an advanced head refuses
/// publication, and identical-input replans migrate the custom entries.
#[test]
fn workspace_resolution_materializes_custom_entries_from_host_directory() {
    let (tmp, authority) = open_authority();
    let dir1 = tmp.path().join("dir1");
    let dir2 = tmp.path().join("dir2");
    host(&authority, "w1", "main", &dir1);
    write_file(&dir1, "hello.txt", "hi");
    let c1 = provenanced_commit(&authority, "w1")["commit"]
        .as_str()
        .unwrap()
        .to_string();

    ok(
        &authority,
        json!({
            "op": "workspace-create",
            "workspace": "w2",
            "branch": "feat",
            "from": c1,
            "root": dir2.to_string_lossy(),
        }),
    );
    // theirs: plain files where ours has directories
    write_file(&dir2, "q1", "theirs-q1");
    write_file(&dir2, "q2", "theirs-q2");
    write_file(&dir2, "q3", "theirs-q3");
    write_file(&dir2, "shared.txt", "theirs-shared");
    let _c2 = provenanced_commit(&authority, "w2");

    // ours: file/dir swaps at q1/q2/q3 (q2 carries a descendant destined to
    // disappear from the custom subtree; q3 is emptied before resolution)
    std::fs::create_dir_all(dir1.join("q1")).unwrap();
    write_file(&dir1, "q1/x", "ours-q1");
    std::fs::create_dir_all(dir1.join("q2")).unwrap();
    write_file(&dir1, "q2/y", "ours-q2");
    write_file(&dir1, "q2/stale.txt", "doomed");
    std::fs::create_dir_all(dir1.join("q3")).unwrap();
    write_file(&dir1, "q3/z", "ours-q3");
    write_file(&dir1, "shared.txt", "ours-shared");
    let _c3 = provenanced_commit(&authority, "w1");

    let plan = ok(
        &authority,
        json!({"op": "merge-plan", "workspace": "w1", "source": "feat"}),
    );
    assert_eq!(plan["status"], json!("open"));
    let conflicts = plan["conflicts"].as_array().unwrap();
    let paths: Vec<&str> = conflicts
        .iter()
        .map(|conflict| conflict["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["/q1", "/q2", "/q3", "/shared.txt"]);
    assert_eq!(conflicts[0]["kind"], json!("structural"));
    assert_eq!(conflicts[1]["kind"], json!("structural"));
    assert_eq!(conflicts[2]["kind"], json!("structural"));
    assert_eq!(conflicts[3]["kind"], json!("add_add"));
    let plan_id = plan["id"].as_str().unwrap().to_string();
    let plan_hash = hex_to_hash_strict(&plan_id).unwrap();

    // --workspace pairs only with resolution "workspace" (both directions)
    let message = expect_error(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/q1", "resolution": "workspace"}),
        "invalid_input",
    );
    assert!(message.contains("--workspace"), "message: {message}");
    let message = expect_error(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/q1", "resolution": "theirs", "workspace": "w1"}),
        "invalid_input",
    );
    assert!(message.contains("combined"), "message: {message}");

    // API-only slots cannot back a workspace resolution
    ok(
        &authority,
        json!({"op": "workspace-create", "workspace": "api", "branch": "api-only"}),
    );
    let message = expect_error(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/q1", "resolution": "workspace", "workspace": "api"}),
        "invalid_input",
    );
    assert!(message.contains("host directory"), "message: {message}");

    // a path the directory no longer has: not_found with the delete hint,
    // and the durable plan is not modified
    std::fs::remove_file(dir1.join("shared.txt")).unwrap();
    let message = expect_error(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/shared.txt", "resolution": "workspace", "workspace": "w1"}),
        "not_found",
    );
    assert!(message.contains("delete"), "message: {message}");
    let stored = authority.repository().merge_status(&plan_hash).unwrap();
    assert_eq!(stored.id, plan_hash);
    assert_eq!(stored.status, MergePlanStatus::Open);
    assert!(stored
        .conflicts
        .iter()
        .all(|conflict| conflict.resolution.is_none()));

    // the file resolution harvests the unharvested THIRD content — neither
    // ours' nor theirs' committed blob
    write_file(&dir1, "shared.txt", "workspace-shared");
    let resolved = ok(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/shared.txt", "resolution": "workspace", "workspace": "w1"}),
    );
    assert_eq!(resolved["conflicts"][3]["resolution"], json!("custom"));
    assert_eq!(
        resolved["status"],
        json!("open"),
        "q1/q2/q3 still unresolved"
    );
    let stored = authority.repository().merge_status(&plan_hash).unwrap();
    let MergeResolution::Entry(file_entry) =
        stored.conflicts[3].resolution.as_ref().expect("resolved")
    else {
        panic!("file resolution must be a custom entry");
    };
    assert_eq!(file_entry.kind, agentvfs::working_tree::EntryKind::Blob);
    assert_eq!(
        authority
            .repository()
            .store()
            .read_blob(&file_entry.hash)
            .unwrap(),
        b"workspace-shared"
    );

    // dir mtime/hash trap (stale face): q1's own metadata is untouched, only
    // the file below it changed in place, so the overlay still carries q1's
    // committed subtree hash. The resolver must re-serialize anyway.
    write_file(&dir1, "q1/x", "workspace-q1");
    let resolved = ok(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/q1", "resolution": "workspace", "workspace": "w1"}),
    );
    assert_eq!(resolved["conflicts"][0]["resolution"], json!("custom"));
    assert_eq!(resolved["status"], json!("open"));

    // dir mtime/hash trap (ZERO face) plus descendant disappearance: removing
    // stale.txt changes q2's metadata, and the old descendant must not leak
    // into the custom subtree even though ours' commit still has it.
    std::fs::remove_file(dir1.join("q2/stale.txt")).unwrap();
    write_file(&dir1, "q2/y", "workspace-q2");
    let resolved = ok(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path_hex": "2f7132", "resolution": "workspace", "workspace": "w1"}),
    );
    assert_eq!(resolved["conflicts"][1]["resolution"], json!("custom"));
    assert_eq!(resolved["status"], json!("open"));

    // empty directory support: q3 is emptied in the workspace (the harvest
    // leaves a ZERO-hash Tree), and the custom entry must serialize to the
    // explicit empty root tree, not to ours' committed {z}
    std::fs::remove_file(dir1.join("q3/z")).unwrap();
    let resolved = ok(
        &authority,
        json!({"op": "merge-resolve", "plan": plan_id, "path": "/q3", "resolution": "workspace", "workspace": "w1"}),
    );
    assert_eq!(resolved["conflicts"][2]["resolution"], json!("custom"));
    assert_eq!(resolved["status"], json!("ready"), "all conflicts resolved");

    // the custom tree entries carry exactly the live workspace subtrees:
    // one child each, and q2's old descendant is gone
    let stored = authority.repository().merge_status(&plan_hash).unwrap();
    let custom_subtree = |conflict: &agentvfs::merge::MergeConflict, name: &str, content: &str| {
        let MergeResolution::Entry(entry) = conflict.resolution.as_ref().expect("resolved") else {
            panic!("tree resolution must be a custom entry");
        };
        assert_eq!(entry.kind, agentvfs::working_tree::EntryKind::Tree);
        let subtree = WorkingTree::new();
        agentvfs::tree_serialize::rebuild_working_tree(
            &entry.hash,
            authority.repository().store(),
            &subtree,
        )
        .expect("custom tree rebuilds");
        let child = subtree
            .lookup(format!("/{name}").as_bytes())
            .unwrap_or_else(|| panic!("custom subtree must carry /{name}"));
        assert_eq!(
            authority
                .repository()
                .store()
                .read_blob(&child.hash)
                .unwrap(),
            content.as_bytes()
        );
        let mut descendants: Vec<Vec<u8>> = Vec::new();
        subtree.for_each(&mut |path, _| descendants.push(path.to_vec()));
        assert_eq!(
            descendants,
            vec![format!("/{name}").into_bytes()],
            "the custom subtree is exactly the live workspace state"
        );
    };
    custom_subtree(&stored.conflicts[0], "x", "workspace-q1");
    custom_subtree(&stored.conflicts[1], "y", "workspace-q2");
    {
        let MergeResolution::Entry(entry) =
            stored.conflicts[2].resolution.as_ref().expect("resolved")
        else {
            panic!("q3 resolution must be a custom entry");
        };
        assert_eq!(entry.kind, agentvfs::working_tree::EntryKind::Tree);
        let subtree = WorkingTree::new();
        agentvfs::tree_serialize::rebuild_working_tree(
            &entry.hash,
            authority.repository().store(),
            &subtree,
        )
        .expect("custom tree rebuilds");
        let mut descendants: Vec<Vec<u8>> = Vec::new();
        subtree.for_each(&mut |path, _| descendants.push(path.to_vec()));
        assert_eq!(
            descendants,
            Vec::<Vec<u8>>::new(),
            "the emptied directory resolves to an empty custom subtree"
        );
        assert_ne!(
            entry.hash,
            agentvfs::hash::ZERO_HASH,
            "empty tree is explicit"
        );
    }

    // advancing main makes the fully-resolved plan stale: publication refuses.
    // The advance goes through a second host slot on main (an empty-delta
    // commit is a no-op that returns the current head), adding an
    // out-of-conflict file so ours' tree moves without touching q1/q2.
    let dir3 = tmp.path().join("dir3");
    host(&authority, "w3", "main", &dir3);
    write_file(&dir3, "main-extra.txt", "advanced");
    let advanced = provenanced_commit(&authority, "w3");
    let advanced_id = advanced["commit"].as_str().unwrap().to_string();
    let stale = call(&authority, json!({"op": "merge-commit", "plan": plan_id}));
    assert_eq!(stale["ok"], json!(false));
    assert_eq!(stale["error"]["kind"], json!("would_block"));

    // replanning against the advanced head: the conflict inputs are unchanged
    // (same tree content), so the custom entries migrate and the plan is
    // ready again; publication then lands the workspace content
    let replanned = ok(&authority, json!({"op": "merge-replan", "plan": plan_id}));
    let replanned_id = replanned["id"].as_str().unwrap().to_string();
    assert_ne!(replanned_id, plan_id);
    assert_eq!(replanned["status"], json!("ready"));
    assert_eq!(replanned["ours"], json!(advanced_id));
    assert_eq!(replanned["conflicts"][0]["resolution"], json!("custom"));
    assert_eq!(replanned["conflicts"][1]["resolution"], json!("custom"));
    assert_eq!(replanned["conflicts"][2]["resolution"], json!("custom"));
    assert_eq!(replanned["conflicts"][3]["resolution"], json!("custom"));
    ok(
        &authority,
        json!({"op": "merge-commit", "plan": replanned_id}),
    );
    ok(&authority, json!({"op": "refresh", "workspace": "w1"}));
    assert_eq!(
        std::fs::read_to_string(dir1.join("q1/x")).unwrap(),
        "workspace-q1",
        "the re-serialized directory won, not ours' stale subtree"
    );
    assert_eq!(
        std::fs::read_to_string(dir1.join("q2/y")).unwrap(),
        "workspace-q2"
    );
    assert!(
        !dir1.join("q2/stale.txt").exists(),
        "the old descendant disappeared with the subtree replacement"
    );
    assert!(
        dir1.join("q3").is_dir() && std::fs::read_dir(dir1.join("q3")).unwrap().count() == 0,
        "the emptied directory materializes as an empty directory"
    );
    assert_eq!(
        std::fs::read_to_string(dir1.join("shared.txt")).unwrap(),
        "workspace-shared",
        "the third content won over both sides"
    );
    assert_eq!(
        std::fs::read_to_string(dir1.join("main-extra.txt")).unwrap(),
        "advanced",
        "the concurrent main advance merged in alongside the custom entries"
    );
}

// ---------------------------------------------------------------------------
// reset / revert / restore
// ---------------------------------------------------------------------------

#[test]
fn reset_and_revert_materialize_host_directory() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("dir");
    host(&authority, "w", "main", &dir);
    write_file(&dir, "f.txt", "one");
    let c1 = provenanced_commit(&authority, "w")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    write_file(&dir, "f.txt", "two");
    let c2 = provenanced_commit(&authority, "w")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "two");

    let reset = ok(
        &authority,
        json!({"op": "reset", "workspace": "w", "target": c1}),
    );
    assert_eq!(reset["head"], json!(c1));
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "one");

    write_file(&dir, "f.txt", "three");
    let c3 = provenanced_commit(&authority, "w")["commit"]
        .as_str()
        .unwrap()
        .to_string();

    write_file(&dir, "unharvested-revert.txt", "do not discard");
    expect_error(
        &authority,
        json!({"op": "revert", "workspace": "w", "target": c1}),
        "would_block",
    );
    assert!(dir.join("unharvested-revert.txt").exists());
    let before = ok(
        &authority,
        json!({"op": "log", "workspace": "w", "limit": 1}),
    );
    assert_eq!(before["commits"][0]["id"], json!(c3));
    ok(&authority, json!({"op": "refresh", "workspace": "w"}));

    // revert publishes the old tree forward: head parent is c3, content is c1's
    let revert = ok(
        &authority,
        json!({"op": "revert", "workspace": "w", "target": c1, "agent": "agent-r", "task": "task-r"}),
    );
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "one");
    let log = ok(
        &authority,
        json!({"op": "log", "workspace": "w", "limit": 1}),
    );
    assert_eq!(log["commits"][0]["id"], json!(revert["commit"]));
    assert_eq!(log["commits"][0]["commit"]["parents"], json!([c3]));
    assert_eq!(log["commits"][0]["commit"]["agent_id"], json!("agent-r"));
    assert_eq!(log["commits"][0]["commit"]["task_id"], json!("task-r"));
    assert_ne!(log["commits"][0]["id"], json!(c1));
    assert_ne!(log["commits"][0]["id"], json!(c2));
}

#[test]
fn restore_paths_materialize_and_dirty_report() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("dir");
    host(&authority, "w", "main", &dir);
    write_file(&dir, "keep.txt", "keep");
    write_file(&dir, "gone.txt", "gone");
    let c1 = provenanced_commit(&authority, "w")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    write_file(&dir, "new.txt", "new");
    let _c2 = provenanced_commit(&authority, "w");
    write_file(&dir, "unrelated-unharvested.txt", "must survive");

    // restore /gone.txt from c1 and drop /new.txt (absent in c1) in one call
    let restored = ok(
        &authority,
        json!({
            "op": "restore",
            "workspace": "w",
            "source": c1,
            "paths": ["/gone.txt", "/new.txt"],
        }),
    );
    let dirty = restored["dirty"].as_array().unwrap();
    assert_eq!(dirty.len(), 3, "post-restore dirty: {restored}");
    assert_eq!(
        std::fs::read_to_string(dir.join("gone.txt")).unwrap(),
        "gone"
    );
    assert!(!dir.join("new.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("unrelated-unharvested.txt")).unwrap(),
        "must survive"
    );

    // the restored paths are uncommitted overlay state until a commit
    let diff = ok(&authority, json!({"op": "diff", "workspace": "w"}));
    let paths: Vec<&str> = diff["dirty"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| op["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"/gone.txt"), "dirty: {diff}");
    let _ = provenanced_commit(&authority, "w");
    let diff = ok(&authority, json!({"op": "diff", "workspace": "w"}));
    assert_eq!(diff["dirty"], json!([]));

    // path validation is loud
    expect_error(
        &authority,
        json!({"op": "restore", "workspace": "w", "source": c1, "paths": ["../escape"]}),
        "invalid_input",
    );
}

// ---------------------------------------------------------------------------
// sibling slots: clean followers refresh losslessly, dirty ones stay loud
// ---------------------------------------------------------------------------

#[test]
fn host_siblings_require_explicit_refresh_without_losing_unharvested_edits() {
    let (tmp, authority) = open_authority();
    let dir1 = tmp.path().join("dir1");
    let dir2 = tmp.path().join("dir2");
    host(&authority, "w1", "main", &dir1);
    let _c1 = provenanced_commit(&authority, "w1");
    host(&authority, "w2", "main", &dir2);

    write_file(&dir1, "unharvested.txt", "keep until explicit discard");
    write_file(&dir2, "feature.txt", "w2 work");
    provenanced_commit(&authority, "w2");

    let status = ok(&authority, json!({"op": "status", "workspace": "w1"}));
    assert_eq!(status["stale"], json!(true));
    assert_eq!(
        std::fs::read_to_string(dir1.join("unharvested.txt")).unwrap(),
        "keep until explicit discard",
        "another workspace's commit must not erase unharvested edits"
    );
    expect_error(
        &authority,
        json!({"op": "restore", "workspace": "w1", "source": _c1["commit"], "paths": ["/feature.txt"]}),
        "would_block",
    );
    ok(&authority, json!({"op": "checkpoint"}));
    ok(&authority, json!({"op": "gc"}));
    assert!(dir1.join("unharvested.txt").exists());
    expect_error(
        &authority,
        json!({"op": "commit", "workspace": "w1"}),
        "would_block",
    );
    assert!(dir1.join("unharvested.txt").exists());

    let refreshed = ok(&authority, json!({"op": "refresh", "workspace": "w1"}));
    assert_eq!(refreshed["branch"], json!("main"));
    assert!(!dir1.join("unharvested.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir1.join("feature.txt")).unwrap(),
        "w2 work"
    );
    let status = ok(&authority, json!({"op": "status", "workspace": "w1"}));
    assert_eq!(status["stale"], json!(false));
}

// ---------------------------------------------------------------------------
// detach releases repository GC registrations
// ---------------------------------------------------------------------------

#[test]
fn detach_releases_gc_and_host_directories_reharvest_after_reattach() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("dir");
    host(&authority, "host", "main", &dir);
    write_file(&dir, "f.txt", "one");
    let c1 = provenanced_commit(&authority, "host")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    write_file(&dir, "f.txt", "two");
    let _c2 = provenanced_commit(&authority, "host");
    ok(
        &authority,
        json!({"op": "workspace-attach", "workspace": "api", "branch": "main"}),
    );
    ok(
        &authority,
        json!({"op": "restore", "workspace": "api", "source": c1, "paths": ["/f.txt"]}),
    );
    expect_error(
        &authority,
        json!({"op": "workspace-detach", "workspace": "api"}),
        "would_block",
    );
    let detached = ok(
        &authority,
        json!({"op": "workspace-detach", "workspace": "api", "discard": true}),
    );
    assert_eq!(detached["had_delta"], json!(true));
    ok(&authority, json!({"op": "checkpoint"}));
    ok(&authority, json!({"op": "gc"}));

    write_file(&dir, "f.txt", "three");
    ok(
        &authority,
        json!({"op": "status", "workspace": "host", "harvest": true}),
    );
    let detached = ok(
        &authority,
        json!({"op": "workspace-detach", "workspace": "host"}),
    );
    assert_eq!(detached["had_delta"], json!(true));
    ok(
        &authority,
        json!({"op": "workspace-attach", "workspace": "host-again", "root": dir.to_string_lossy()}),
    );
    let republished = provenanced_commit(&authority, "host-again");
    let shown = ok(
        &authority,
        json!({"op": "show", "target": republished["commit"]}),
    );
    assert!(shown["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["path"] == json!("/f.txt")));
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "three");
    ok(&authority, json!({"op": "checkpoint"}));
    ok(&authority, json!({"op": "gc"}));
}

// ---------------------------------------------------------------------------
// fetch
// ---------------------------------------------------------------------------

#[test]
fn fetch_layered_read_only_source_and_remote_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let parent_root = tmp.path().join("parent");
    let parent_store = Arc::new(ObjectStore::new_pack(&parent_root));
    parent_store.init_layout().unwrap();
    let parent_repo = Arc::new(Repository::from_arc(Arc::clone(&parent_store)));
    let ws = parent_repo
        .workspace_create("main", None, Deployment::Host)
        .unwrap();
    ws.write_blob(b"/parent-file.txt", b"from parent layer")
        .unwrap();
    let published = ws.commit(&CommitProvenance::default()).unwrap();
    let commit_hex = hash_to_hex(&published.commit);
    drop(ws);
    drop(parent_repo);

    // child store carries ONLY a ref; every object lives in the parent layer
    let child_root = tmp.path().join("child");
    let parent_owned = Arc::try_unwrap(parent_store)
        .ok()
        .expect("sole store owner");
    let child_store = ObjectStore::new_pack_layered(&child_root, parent_owned);
    child_store.init_layout().unwrap();
    assert!(child_store
        .compare_and_swap_ref("main", None, &published.commit)
        .unwrap());
    drop(child_store);

    let parent_bytes = std::fs::metadata(parent_root.join("data.pack"))
        .unwrap()
        .len();
    let child_bytes = std::fs::metadata(child_root.join("data.pack"))
        .unwrap()
        .len();

    let (_atmp, authority) = open_authority();

    // remote_ref must live under remotes/
    expect_error(
        &authority,
        json!({
            "op": "fetch",
            "source_store": child_root.to_string_lossy(),
            "source_ref": "main",
            "remote_ref": "origin/main",
        }),
        "invalid_input",
    );

    let fetched = ok(
        &authority,
        json!({
            "op": "fetch",
            "source_store": child_root.to_string_lossy(),
            "source_ref": "main",
            "remote_ref": "remotes/origin/main",
            "source_parents": [parent_root.to_string_lossy()],
        }),
    );
    assert_eq!(fetched["remote_ref"], json!("remotes/origin/main"));
    assert_eq!(fetched["commit"], json!(commit_hex));
    assert!(fetched["objects"].as_u64().unwrap() >= 3);
    expect_error(
        &authority,
        json!({
            "op": "fetch",
            "source_store": child_root.to_string_lossy(),
            "source_ref": "main",
            "remote_ref": "remotes/origin/main",
            "source_parents": [parent_root.to_string_lossy()],
        }),
        "would_block",
    );
    let refetched = ok(
        &authority,
        json!({
            "op": "fetch",
            "source_store": child_root.to_string_lossy(),
            "source_ref": "main",
            "remote_ref": "remotes/origin/main",
            "source_parents": [parent_root.to_string_lossy()],
            "expected_old": commit_hex,
        }),
    );
    assert_eq!(refetched["commit"], json!(commit_hex));
    assert!(refetched["objects_present"].as_u64().unwrap() >= 3);
    expect_error(
        &authority,
        json!({
            "op": "fetch",
            "source_store": child_root.to_string_lossy(),
            "source_ref": "main",
            "remote_ref": "remotes/origin/main",
            "source_parents": [parent_root.to_string_lossy()],
            "expected_old": "0".repeat(64),
        }),
        "would_block",
    );

    // the fetched closure is present in the authority's own store
    let shown = ok(&authority, json!({"op": "show", "target": commit_hex}));
    assert!(shown["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["path"] == json!("/parent-file.txt")));

    // the fetch never wrote to the source stores
    assert_eq!(
        std::fs::metadata(parent_root.join("data.pack"))
            .unwrap()
            .len(),
        parent_bytes
    );
    assert_eq!(
        std::fs::metadata(child_root.join("data.pack"))
            .unwrap()
            .len(),
        child_bytes
    );
}

// ---------------------------------------------------------------------------
// gc / checkpoint / prune
// ---------------------------------------------------------------------------

#[test]
fn gc_refuses_dirty_workspace_then_passes_and_prunes() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("dir");
    host(&authority, "w", "main", &dir);
    write_file(&dir, "pending.txt", "pending");
    ok(
        &authority,
        json!({"op": "status", "workspace": "w", "harvest": true}),
    );

    // a harvested-but-uncommitted delta refuses GC loudly
    let message = expect_error(&authority, json!({"op": "gc"}), "invalid_input");
    assert!(message.contains("gc refused"), "message: {message}");

    provenanced_commit(&authority, "w");
    // the store refuses compaction over a non-empty pending set — the
    // documented flow is commit + checkpoint + gc (the authority never
    // drains pending objects behind the caller's back)
    ok(&authority, json!({"op": "checkpoint"}));
    assert_eq!(ok(&authority, json!({"op": "gc"}))["gc"], json!(true));

    // reset twice leaves two retention refs; both are contained in the head's
    // closure afterwards, so prune removes exactly them
    write_file(&dir, "pending.txt", "one");
    let c1 = provenanced_commit(&authority, "w")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    write_file(&dir, "pending.txt", "two");
    let c2 = provenanced_commit(&authority, "w")["commit"]
        .as_str()
        .unwrap()
        .to_string();
    ok(
        &authority,
        json!({"op": "reset", "workspace": "w", "target": c1}),
    );
    ok(
        &authority,
        json!({"op": "reset", "workspace": "w", "target": c2}),
    );
    let pruned = ok(&authority, json!({"op": "prune", "branch": "main"}));
    assert_eq!(pruned["pruned"], json!(2));
    let pruned = ok(&authority, json!({"op": "prune", "branch": "main"}));
    assert_eq!(pruned["pruned"], json!(0));
}

#[test]
fn checkpoint_drains_and_fsyncs_pending_objects() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("dir");
    host(&authority, "w", "main", &dir);
    write_file(&dir, "durable.txt", "bytes");
    ok(
        &authority,
        json!({"op": "status", "workspace": "w", "harvest": true}),
    );
    let first = ok(&authority, json!({"op": "checkpoint"}));
    assert!(first["fsynced"].as_u64().unwrap() >= 1, "first: {first}");
    let second = ok(&authority, json!({"op": "checkpoint"}));
    assert_eq!(second["fsynced"], json!(0));
}

// ---------------------------------------------------------------------------
// stable error kinds across library failures
// ---------------------------------------------------------------------------

#[test]
fn library_failures_map_to_stable_kinds() {
    let (tmp, authority) = open_authority();
    expect_error(
        &authority,
        json!({"op": "workspace-attach", "workspace": "w", "branch": "ghost"}),
        "not_found",
    );
    host(&authority, "w", "main", &tmp.path().join("d1"));
    // unknown but well-formed target hash: the store answers not_found
    expect_error(
        &authority,
        json!({"op": "show", "target": "0".repeat(64)}),
        "not_found",
    );
    expect_error(
        &authority,
        json!({"op": "workspace-create", "workspace": "x", "branch": "b", "from": "zz", "root": tmp.path().join("d2").to_string_lossy()}),
        "invalid_input",
    );
    expect_error(
        &authority,
        json!({"op": "reset", "workspace": "w", "target": "zz"}),
        "invalid_input",
    );
}

// ---------------------------------------------------------------------------
// concurrency
// ---------------------------------------------------------------------------

#[test]
fn concurrent_clients_serialize_through_the_authority() {
    let (_tmp, authority) = open_authority();
    let authority = Arc::new(authority);
    let handles: Vec<_> = (0..8)
        .map(|worker| {
            let authority = Arc::clone(&authority);
            thread::spawn(move || {
                for _ in 0..5 {
                    let pong = call(&authority, json!({"op": "ping"}));
                    assert_eq!(pong["result"]["pong"], json!(true));
                }
                let id = format!("w{worker}");
                ok(
                    &authority,
                    json!({"op": "workspace-create", "workspace": id, "branch": format!("b{worker}")}),
                );
                let published = ok(&authority, json!({"op": "commit", "workspace": id}));
                assert!(!published["commit"].as_str().unwrap().is_empty());
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    let list = ok(&authority, json!({"op": "workspace-list"}));
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 8);
}

// ---------------------------------------------------------------------------
// real serve process (socket lifecycle)
// ---------------------------------------------------------------------------

fn wait_for_socket(path: &Path, child: &mut std::process::Child) {
    for _ in 0..250 {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("serve exited early with {status}");
        }
        if let Ok(mut stream) = UnixStream::connect(path) {
            let mut response = Vec::new();
            if stream.write_all(b"{\"op\":\"ping\"}\n").is_ok()
                && stream.read_to_end(&mut response).is_ok()
                && serde_json::from_slice::<Value>(&response)
                    .is_ok_and(|value| value["ok"] == json!(true))
            {
                return;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("authority socket never became ready at {}", path.display());
}

fn roundtrip(socket: &Path, request: &str) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    serde_json::from_slice(&response).expect("response is JSON")
}

fn read_json_line(stream: &mut UnixStream) -> std::io::Result<Value> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = stream.read(&mut byte)?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    serde_json::from_slice(&line)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn spawn_serve(store: &Path, socket: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentvfs-repo"));
    command
        .arg("serve")
        .arg("--store")
        .arg(store)
        .arg("--socket")
        .arg(socket)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn real_process_serve_socket_lifecycle() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("auth.sock");
    let mut child = spawn_serve(&tmp.path().join("store"), &sock)
        .spawn()
        .unwrap();
    wait_for_socket(&sock, &mut child);

    // the socket file is 0600
    let mode = std::fs::metadata(&sock).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let pong = roundtrip(&sock, r#"{"op":"ping"}"#);
    assert_eq!(pong["ok"], json!(true));
    assert_eq!(pong["result"]["protocol"], json!(PROTOCOL_VERSION));

    // an oversized request is rejected with a stable kind
    let mut stream = UnixStream::connect(&sock).unwrap();
    stream
        .write_all(&vec![b'x'; MAX_REQUEST_BYTES + 2])
        .unwrap();
    stream.write_all(b"\n").unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let response: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(response["ok"], json!(false));
    assert_eq!(response["error"]["kind"], json!("invalid_input"));
    assert!(response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("byte limit"));

    // a second serve on the LIVE socket exits non-zero with a JSON error
    let second = spawn_serve(&tmp.path().join("store2"), &sock)
        .spawn()
        .unwrap();
    let output = second.wait_with_output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already serving"), "stderr: {stderr}");
    assert!(stderr.contains("\"ok\":false"), "stderr: {stderr}");

    // shutdown: the response lands, serve exits 0, the socket file is removed
    let done = roundtrip(&sock, r#"{"op":"shutdown"}"#);
    assert_eq!(done["ok"], json!(true));
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    assert!(!sock.exists(), "socket file must be removed on shutdown");
}

#[test]
fn serve_recovers_a_stale_socket_file() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("stale.sock");
    // a dead listener leaves its socket file behind
    let dead = UnixListener::bind(&sock).unwrap();
    drop(dead);
    assert!(sock.exists());

    let mut child = spawn_serve(&tmp.path().join("store"), &sock)
        .spawn()
        .unwrap();
    wait_for_socket(&sock, &mut child);
    let pong = roundtrip(&sock, r#"{"op":"ping"}"#);
    assert_eq!(pong["ok"], json!(true));
    roundtrip(&sock, r#"{"op":"shutdown"}"#);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn fan_in_and_remote_wire_validation() {
    let (tmp, authority) = open_authority();
    let main_dir = tmp.path().join("main");
    host(&authority, "main", "main", &main_dir);
    write_file(&main_dir, "base.txt", "base");
    let base = provenanced_commit(&authority, "main");
    let source_dir = tmp.path().join("source");
    ok(
        &authority,
        json!({
            "op": "workspace-create",
            "workspace": "source",
            "branch": "remotes/source/main",
            "from": base["commit"],
            "root": source_dir.to_string_lossy(),
        }),
    );
    write_file(&source_dir, "source.txt", "source");
    let source = provenanced_commit(&authority, "source");

    let empty = expect_error(
        &authority,
        json!({
            "op": "fan-in",
            "workspace": "main",
            "operation_id": "wire-empty",
            "sources": [],
        }),
        "invalid_input",
    );
    assert!(empty.contains("at least one source"), "message: {empty}");
    let invalid_id = expect_error(
        &authority,
        json!({
            "op": "fan-in",
            "workspace": "main",
            "operation_id": "../escape",
            "sources": ["remotes/source/main"],
        }),
        "invalid_input",
    );
    assert!(!invalid_id.is_empty());
    expect_error(
        &authority,
        json!({"op": "remote-list", "prefix": "agents/"}),
        "invalid_input",
    );
    expect_error(
        &authority,
        json!({
            "op": "remote-prune",
            "remote_ref": "remotes/source/main",
            "expected_old": "zz",
        }),
        "invalid_input",
    );
    expect_error(
        &authority,
        json!({
            "op": "remote-forget",
            "remote_ref": "agents/source/main",
            "head": "0".repeat(64),
        }),
        "invalid_input",
    );

    let report = ok(
        &authority,
        json!({
            "op": "fan-in",
            "workspace": "main",
            "operation_id": "wire-running",
            "sources": ["remotes/source/main"],
            "agent": "wire-test",
        }),
    );
    assert_eq!(report["report"]["status"], json!("Complete"));
    assert_eq!(
        report["report"]["steps"][0]["source_commit"],
        source["commit"]
    );
    let listed = ok(&authority, json!({"op": "fan-in-list"}));
    assert_eq!(listed["reports"].as_array().unwrap().len(), 1);

    let mut running = authority
        .repository()
        .fan_in_status("wire-running")
        .unwrap();
    running.status = agentvfs::fan_in::FanInReportStatus::Running;
    authority
        .repository()
        .store()
        .write_fan_in_report(&running)
        .unwrap();
    expect_error(
        &authority,
        json!({"op": "fan-in-forget", "operation_id": "wire-running"}),
        "would_block",
    );
    ok(
        &authority,
        json!({"op": "workspace-create", "workspace": "other", "branch": "other"}),
    );
    expect_error(
        &authority,
        json!({
            "op": "fan-in-continue",
            "workspace": "other",
            "operation_id": "wire-running",
        }),
        "invalid_input",
    );
    expect_error(
        &authority,
        json!({
            "op": "fan-in-continue",
            "workspace": "main",
            "operation_id": "missing-operation",
        }),
        "not_found",
    );
    expect_error(
        &authority,
        json!({
            "op": "fan-in-continue",
            "workspace": "main",
            "operation_id": "wire-running",
        }),
        "would_block",
    );
    ok(&authority, json!({"op": "refresh", "workspace": "main"}));
    write_file(&main_dir, "dirty.txt", "unharvested");
    let dirty = expect_error(
        &authority,
        json!({
            "op": "fan-in-continue",
            "workspace": "main",
            "operation_id": "wire-running",
        }),
        "would_block",
    );
    assert!(dirty.contains("clean target"), "message: {dirty}");
    ok(
        &authority,
        json!({"op": "workspace-detach", "workspace": "main"}),
    );
    ok(
        &authority,
        json!({"op": "workspace-attach", "workspace": "main-api", "branch": "main"}),
    );
    let continued = ok(
        &authority,
        json!({
            "op": "fan-in-continue",
            "workspace": "main-api",
            "operation_id": "wire-running",
        }),
    );
    assert_eq!(continued["report"]["status"], json!("Complete"));
    let noop = ok(
        &authority,
        json!({
            "op": "fan-in-continue",
            "workspace": "other",
            "operation_id": "wire-running",
        }),
    );
    assert_eq!(noop["report"], continued["report"]);
    let missing = ok(
        &authority,
        json!({
            "op": "remote-prune",
            "remote_ref": "remotes/missing/main",
            "expected_old": "0".repeat(64),
        }),
    );
    assert_eq!(missing["pruned"], json!(false));
}

#[test]
fn long_harvest_allows_ping_progress() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("host");
    host(&authority, "main", "main", &dir);
    for index in 0..2048 {
        write_file(&dir, &format!("file-{index}.txt"), &"x".repeat(65_536));
    }
    let authority = Arc::new(authority);
    let worker = {
        let authority = Arc::clone(&authority);
        thread::spawn(move || {
            ok(
                &authority,
                json!({"op": "status", "workspace": "main", "harvest": true}),
            )
        })
    };
    let started = std::time::Instant::now();
    let mut pings = 0;
    while !worker.is_finished() {
        ok(&authority, json!({"op": "ping"}));
        pings += 1;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "harvest did not let ping make progress"
        );
    }
    assert!(pings > 0, "harvest blocked every ping until completion");
    worker.join().unwrap();
}

#[test]
fn watch_wakes_for_commit_reset_and_shutdown_without_blocking_clients() {
    let (tmp, authority) = open_authority();
    let authority = Arc::new(authority);
    let dir = tmp.path().join("main");
    host(&authority, "main", "main", &dir);
    expect_error(
        &authority,
        json!({"op": "watch", "workspace": "main", "timeout_ms": 30_001}),
        "invalid_input",
    );
    let timeout = ok(
        &authority,
        json!({"op": "watch", "workspace": "main", "timeout_ms": 1}),
    );
    assert_eq!(timeout["changed"], json!(false));
    assert_eq!(timeout["head"], json!(null));

    let watcher = {
        let authority = Arc::clone(&authority);
        thread::spawn(move || {
            ok(
                &authority,
                json!({"op": "watch", "workspace": "main", "timeout_ms": 1_000}),
            )
        })
    };
    thread::sleep(Duration::from_millis(50));
    write_file(&dir, "one.txt", "one");
    let first = provenanced_commit(&authority, "main");
    let changed = watcher.join().unwrap();
    assert_eq!(changed["changed"], json!(true));
    assert_eq!(changed["head"], first["commit"]);
    assert_eq!(changed["branch"], json!("main"));

    write_file(&dir, "two.txt", "two");
    let second = provenanced_commit(&authority, "main");
    let watcher = {
        let authority = Arc::clone(&authority);
        let expected = second["commit"].clone();
        thread::spawn(move || {
            ok(
                &authority,
                json!({
                    "op": "watch",
                    "workspace": "main",
                    "known_head": expected,
                    "timeout_ms": 1_000,
                }),
            )
        })
    };
    thread::sleep(Duration::from_millis(50));
    ok(
        &authority,
        json!({"op": "reset", "workspace": "main", "target": first["commit"]}),
    );
    let reset = watcher.join().unwrap();
    assert_eq!(reset["changed"], json!(true));
    assert_eq!(reset["head"], first["commit"]);

    let watcher = {
        let authority = Arc::clone(&authority);
        let expected = first["commit"].clone();
        thread::spawn(move || {
            ok(
                &authority,
                json!({
                    "op": "watch",
                    "workspace": "main",
                    "known_head": expected,
                    "timeout_ms": 30_000,
                }),
            )
        })
    };
    thread::sleep(Duration::from_millis(50));
    ok(&authority, json!({"op": "shutdown"}));
    let stopped = watcher.join().unwrap();
    assert_eq!(stopped["changed"], json!(false));
    assert_eq!(stopped["head"], first["commit"]);
}

#[test]
fn watch_still_wakes_when_reset_fails_after_moving_the_ref() {
    let (tmp, authority) = open_authority();
    let authority = Arc::new(authority);
    let dir = tmp.path().join("main");
    host(&authority, "main", "main", &dir);
    write_file(&dir, "base.txt", "base");
    let base = provenanced_commit(&authority, "main");

    let source_root = tmp.path().join("source");
    let target = {
        let store = ObjectStore::new_pack(&source_root);
        store.init_layout().unwrap();
        let repo = Arc::new(Repository::new(store));
        let workspace = repo
            .workspace_create("main", None, Deployment::Host)
            .unwrap();
        workspace.write_blob(b"/root-owned.txt", b"root").unwrap();
        workspace
            .commit(&CommitProvenance::default())
            .unwrap()
            .commit
    };
    ok(
        &authority,
        json!({
            "op": "fetch",
            "source_store": source_root.to_string_lossy(),
            "source_ref": "main",
            "remote_ref": "remotes/root/main",
        }),
    );
    ok(
        &authority,
        json!({"op": "reset", "workspace": "main", "target": base["commit"]}),
    );

    let watcher = {
        let authority = Arc::clone(&authority);
        let expected = base["commit"].clone();
        thread::spawn(move || {
            ok(
                &authority,
                json!({
                    "op": "watch",
                    "workspace": "main",
                    "known_head": expected,
                    "timeout_ms": 1_000,
                }),
            )
        })
    };
    thread::sleep(Duration::from_millis(50));
    let failed = call(
        &authority,
        json!({"op": "reset", "workspace": "main", "target": hash_to_hex(&target)}),
    );
    assert_eq!(
        failed["ok"],
        json!(false),
        "root-owned materialization must fail"
    );
    let changed = watcher.join().unwrap();
    assert_eq!(changed["changed"], json!(true));
    assert_eq!(changed["head"], json!(hash_to_hex(&target)));
}

#[test]
fn custom_label_and_tool_call_are_rejected_together() {
    let (tmp, authority) = open_authority();
    let dir = tmp.path().join("main");
    host(&authority, "main", "main", &dir);
    let error = expect_error(
        &authority,
        json!({
            "op": "commit",
            "workspace": "main",
            "turn": 7,
            "tool_call": "tc-9",
            "label": "custom",
        }),
        "invalid_input",
    );
    assert!(error.contains("cannot be combined"), "message: {error}");
}

#[test]
fn merge_report_and_rename_conflicts_cross_the_authority_wire() {
    let (tmp, authority) = open_authority();
    let base_root = tmp.path().join("base");
    host(&authority, "base", "base", &base_root);
    write_file(&base_root, "old", "payload");
    let base = provenanced_commit(&authority, "base");
    let base = base["commit"].as_str().unwrap().to_string();
    let ours_root = tmp.path().join("ours");
    let theirs_root = tmp.path().join("theirs");
    ok(
        &authority,
        json!({
            "op": "workspace-create",
            "workspace": "ours",
            "branch": "agents/ours",
            "from": base.clone(),
            "root": ours_root.to_string_lossy(),
        }),
    );
    ok(
        &authority,
        json!({
            "op": "workspace-create",
            "workspace": "theirs",
            "branch": "agents/theirs",
            "from": base,
            "root": theirs_root.to_string_lossy(),
        }),
    );
    std::fs::rename(ours_root.join("old"), ours_root.join("na")).unwrap();
    std::fs::rename(theirs_root.join("old"), theirs_root.join("nb")).unwrap();
    provenanced_commit(&authority, "ours");
    provenanced_commit(&authority, "theirs");

    let plan = ok(
        &authority,
        json!({"op": "merge-plan", "workspace": "ours", "source": "agents/theirs"}),
    );
    assert_eq!(plan["conflicts"].as_array().unwrap().len(), 2);
    assert!(plan["options_digest"].is_string());
    let first_rename = &plan["conflicts"][0]["rename"];
    let old_path: Vec<u8> = serde_json::from_value(first_rename["old_path"].clone()).unwrap();
    assert_eq!(old_path, b"/old");
    let report = ok(
        &authority,
        json!({"op": "merge-report", "plan": plan["id"]}),
    );
    assert_eq!(report["engine"], "RenameAware");
    assert_eq!(report["renames"].as_array().unwrap().len(), 2);

    let na = ok(
        &authority,
        json!({
            "op": "merge-resolve",
            "plan": plan["id"],
            "path": "/na",
            "resolution": "ours",
        }),
    );
    assert_eq!(na["conflicts"][0]["resolution"], "ours");
    ok(
        &authority,
        json!({
            "op": "merge-resolve",
            "plan": plan["id"],
            "path": "/nb",
            "resolution": "delete",
        }),
    );
    ok(
        &authority,
        json!({"op": "merge-commit", "plan": plan["id"]}),
    );
    ok(&authority, json!({"op": "refresh", "workspace": "ours"}));
    assert!(ours_root.join("na").exists());
    assert!(!ours_root.join("nb").exists());
    assert!(!ours_root.join("old").exists());
}

#[test]
fn authority_connection_cap_waits_for_a_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("capped.sock");
    let mut child = spawn_serve(&tmp.path().join("store"), &sock)
        .env("AGENTVFS_AUTHORITY_MAX_CONNECTIONS", "1")
        .spawn()
        .unwrap();
    wait_for_socket(&sock, &mut child);

    let mut first = UnixStream::connect(&sock).unwrap();
    first
        .write_all(b"{\"op\":\"ping\",\"keepalive\":true}\n")
        .unwrap();
    assert_eq!(read_json_line(&mut first).unwrap()["ok"], json!(true));
    let mut second = UnixStream::connect(&sock).unwrap();
    second
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    second.write_all(b"{\"op\":\"ping\"}\n").unwrap();
    let early = read_json_line(&mut second);
    let timed_out = early.is_err();

    drop(first);
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let response = if timed_out {
        read_json_line(&mut second)
    } else {
        early
    };
    let done = roundtrip(&sock, r#"{"op":"shutdown"}"#);
    assert_eq!(done["ok"], json!(true));
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(
        response.is_ok(),
        "the queued connection must run after a slot opens"
    );
    assert!(
        timed_out,
        "the second connection was served while the only slot was occupied"
    );
}

#[test]
fn authority_reclaims_idle_keepalive_connections() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("idle.sock");
    let mut child = spawn_serve(&tmp.path().join("store"), &sock)
        .env("AGENTVFS_AUTHORITY_MAX_CONNECTIONS", "1")
        .env("AGENTVFS_AUTHORITY_IDLE_TIMEOUT_MS", "50")
        .spawn()
        .unwrap();
    wait_for_socket(&sock, &mut child);

    let mut first = UnixStream::connect(&sock).unwrap();
    first
        .write_all(b"{\"op\":\"ping\",\"keepalive\":true}\n")
        .unwrap();
    assert_eq!(read_json_line(&mut first).unwrap()["ok"], json!(true));
    std::thread::sleep(Duration::from_millis(250));

    let mut second = UnixStream::connect(&sock).unwrap();
    second
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    second.write_all(b"{\"op\":\"ping\"}\n").unwrap();
    let early = read_json_line(&mut second);
    let served_without_close = early.is_ok();
    if !served_without_close {
        drop(first);
        second
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        read_json_line(&mut second).unwrap();
    }
    let done = roundtrip(&sock, r#"{"op":"shutdown"}"#);
    assert_eq!(done["ok"], json!(true));
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(
        served_without_close,
        "an idle keepalive connection must release its slot"
    );
}

/// A request that carries a keepalive flag keeps the connection open:
/// many requests ride one connection and each gets its own one-line reply.
/// A request without the flag is still answered once and then closed, so an
/// older client that reads to EOF keeps working.
#[test]
fn keepalive_connections_carry_many_requests_and_plain_ones_close() {
    fn read_line(stream: &mut UnixStream) -> Value {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let read = stream.read(&mut byte).unwrap();
            assert_eq!(read, 1, "the connection stays open between requests");
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        serde_json::from_slice(&line).expect("one JSON line")
    }

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("keepalive.sock");
    let mut child = spawn_serve(&tmp.path().join("store"), &sock)
        .spawn()
        .unwrap();
    wait_for_socket(&sock, &mut child);

    let mut stream = UnixStream::connect(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    for _ in 0..3 {
        stream
            .write_all(b"{\"op\":\"ping\",\"keepalive\":true}\n")
            .unwrap();
        let response = read_line(&mut stream);
        assert_eq!(response["ok"], json!(true));
        assert_eq!(response["result"]["protocol"], json!(PROTOCOL_VERSION));
    }

    // Without the flag the server answers and closes.
    stream.write_all(b"{\"op\":\"ping\"}\n").unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let response: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(response["ok"], json!(true));

    // Two keepalive connections at once, interleaved.
    let mut a = UnixStream::connect(&sock).unwrap();
    let mut b = UnixStream::connect(&sock).unwrap();
    a.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    for stream in [&mut a, &mut b] {
        stream
            .write_all(b"{\"op\":\"ping\",\"keepalive\":true}\n")
            .unwrap();
    }
    for stream in [&mut a, &mut b] {
        assert_eq!(read_line(stream)["ok"], json!(true));
    }

    let done = roundtrip(&sock, r#"{"op":"shutdown"}"#);
    assert_eq!(done["ok"], json!(true));
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
}

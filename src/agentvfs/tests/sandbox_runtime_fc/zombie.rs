use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentvfs::commit::Commit;
use agentvfs::hash::Hash;
use agentvfs::object_store::ObjectStore;
use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    ensure_fifo, sandbox_media_paths, FirecrackerBackend, SandboxMediaPaths,
};
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    BackendCall, RuntimeService, RuntimeServiceConfig, SandboxBackend, SandboxPaths,
};
use agentvfs::sandbox_runtime::{
    OperationBody, OperationId, RuntimeConfigV1, SandboxState, TruthAuthority,
};
use agentvfs::sandbox_runtime_process::{
    observe_process, process_identity, ProcessIdentity, ProcessObservation, ProcessRecord,
    ProcessStateRecord, ProcessStateStatus, ProcessStateStore,
};
use serde_json::json;

use crate::common::{
    expect_lifecycle, expect_ok, expect_recovery, handle, is_fifo, is_socket, kill_pid, paths_for,
    prepare_mock_sandbox, request, serial_guard, wait_process_gone, wait_until, TestDir, Timeouts,
};

struct ZombieChild {
    child: Child,
    identity: ProcessIdentity,
    descendant: Option<(u32, ProcessIdentity)>,
}

impl ZombieChild {
    fn spawn(with_descendant: bool) -> Self {
        if !with_descendant {
            let child = Command::new("/bin/sleep")
                .arg("300")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let identity = process_identity(child.id()).expect("sleep identity");
            kill_pid(child.id(), libc::SIGKILL);
            assert!(
                wait_until(Duration::from_secs(3), || matches!(
                    observe_process(&identity).expect("observe sleep"),
                    ProcessObservation::Zombie { .. }
                )),
                "child did not become a zombie"
            );
            return Self {
                child,
                identity,
                descendant: None,
            };
        }
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 300 >/dev/null 2>&1 & echo $!; wait")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command.process_group(0);
        let mut child = command.spawn().expect("spawn shell leader");
        let stdout = child.stdout.take().expect("shell stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read descendant pid");
        let descendant_pid: u32 = line.trim().parse().expect("descendant pid");
        let descendant_id = wait_for_identity(descendant_pid);
        assert!(
            matches!(
                observe_process(&descendant_id).expect("observe descendant"),
                ProcessObservation::Running { .. }
            ),
            "descendant did not start"
        );
        let leader_pid = child.id();
        assert_eq!(
            proc_pgrp(descendant_pid),
            Some(leader_pid),
            "descendant must share the leader's process group"
        );
        let identity = process_identity(leader_pid).expect("leader identity");
        kill_pid(leader_pid, libc::SIGKILL);
        assert!(
            wait_until(Duration::from_secs(3), || matches!(
                observe_process(&identity).expect("observe leader"),
                ProcessObservation::Zombie { .. }
            )),
            "leader did not become a zombie"
        );
        assert!(
            matches!(
                observe_process(&descendant_id).expect("observe descendant"),
                ProcessObservation::Running { .. }
            ),
            "descendant exited before cleanup"
        );
        Self {
            child,
            identity,
            descendant: Some((descendant_pid, descendant_id)),
        }
    }

    fn assert_still_zombie(&self) {
        assert!(
            matches!(
                observe_process(&self.identity).expect("observe zombie"),
                ProcessObservation::Zombie { .. }
            ),
            "recorded zombie leader must not be reaped or otherwise lost by cleanup"
        );
    }

    fn descendant_identity(&self) -> Option<ProcessIdentity> {
        self.descendant.map(|(_, identity)| identity)
    }
}

impl Drop for ZombieChild {
    fn drop(&mut self) {
        // The zombie leader pins its pgid while unreaped; clean any
        // remaining group descendants before reaping the leader.
        let _ = unsafe { libc::kill(-(self.identity.pid as libc::pid_t), libc::SIGKILL) };
        if let Some((_, identity)) = self.descendant {
            let _ = wait_process_gone(&identity, Duration::from_secs(2));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_identity(pid: u32) -> ProcessIdentity {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match process_identity(pid) {
            Ok(identity) => return identity,
            Err(error) => {
                assert!(Instant::now() < deadline, "identity for {pid}: {error}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn proc_pgrp(pid: u32) -> Option<u32> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let close = bytes.iter().rposition(|&byte| byte == b')')?;
    let rest = std::str::from_utf8(&bytes[close + 1..]).ok()?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    fields.next()?.parse::<u32>().ok()
}

fn bind_stale_socket(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create socket parent");
    }
    let listener = UnixListener::bind(path).expect("bind stale socket");
    drop(listener);
}

fn seed_cas_store(store_path: &Path, branch: &str) -> (Hash, Hash) {
    fs::create_dir_all(store_path).expect("create store dir");
    let store = ObjectStore::new_pack(store_path);
    store.init_layout().expect("init pack store");
    let tree = Hash([0x5a; 32]);
    let commit = store
        .write_commit(&Commit::new(tree, Vec::new(), 1))
        .expect("write commit");
    store.write_ref(branch, &commit).expect("write ref");
    drop(store);
    (commit, tree)
}

fn prepare_zombie_backend(
    dir: &TestDir,
    sandbox_id: &str,
    timeouts: &Timeouts,
    role: &str,
    identity: ProcessIdentity,
) -> (RuntimeConfigV1, SandboxPaths, SandboxMediaPaths, PathBuf) {
    let fixture = prepare_mock_sandbox(dir, timeouts);
    let config = fixture.config;
    fs::create_dir_all(&config.sandbox_dir).expect("create sandbox dir");
    fs::create_dir_all(&config.socket_dir).expect("create socket dir");
    let media = sandbox_media_paths(&config);
    ensure_fifo(&media.fifo).expect("create fifo");
    let sockets = config.derived_sockets().expect("derived sockets");
    bind_stale_socket(&sockets.vhost);
    bind_stale_socket(&sockets.nydusd_api);
    bind_stale_socket(&sockets.firecracker_api);
    let slot_dir = dir.join("state").join(format!("{sandbox_id}-slot"));
    fs::create_dir_all(&slot_dir).expect("create slot dir");
    let paths = paths_for(&config, &slot_dir);
    let socket = if role == "firecracker" {
        paths.firecracker_api_socket.clone()
    } else {
        paths.vhost_socket.clone()
    };
    let record = ProcessStateRecord::new(sandbox_id)
        .with_generation(1)
        .with_process(
            ProcessRecord::new(role, role, ProcessStateStatus::Running)
                .with_identity(identity)
                .with_socket(socket),
        );
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write zombie state");
    (config, paths, media, slot_dir)
}

struct TermIgnoringLeader {
    identity: ProcessIdentity,
    descendant: ProcessIdentity,
    leader: Option<Child>,
}

fn spawn_term_ignoring_leader() -> TermIgnoringLeader {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("trap 'exit 0' TERM; (trap '' TERM; exec sleep 300) >/dev/null 2>&1 & echo $!; while :; do sleep 0.05; done")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command.process_group(0);
    let mut leader = command.spawn().expect("spawn term-ignoring leader");
    let stdout = leader.stdout.take().expect("leader stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read descendant pid");
    let descendant_pid: u32 = line.trim().parse().expect("descendant pid");
    let descendant = wait_for_identity(descendant_pid);
    let leader_pid = leader.id();
    let identity = process_identity(leader_pid).expect("leader identity");
    assert_eq!(
        proc_pgrp(descendant_pid),
        Some(leader_pid),
        "descendant must share the leader's process group"
    );
    kill_pid(descendant_pid, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(30));
    assert!(
        matches!(
            observe_process(&descendant).expect("observe descendant"),
            ProcessObservation::Running { .. }
        ),
        "descendant must ignore TERM"
    );
    TermIgnoringLeader {
        identity,
        descendant,
        leader: Some(leader),
    }
}

struct LiveGroupLeader {
    child: Option<Child>,
    leader: ProcessIdentity,
    descendant: ProcessIdentity,
}

impl LiveGroupLeader {
    fn spawn() -> Self {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 300 >/dev/null 2>&1 & echo $!; while :; do sleep 0.05; done")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command.process_group(0);
        let mut child = command.spawn().expect("spawn live leader");
        let stdout = child.stdout.take().expect("live leader stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read live descendant pid");
        let descendant_pid: u32 = line.trim().parse().expect("live descendant pid");
        let descendant = wait_for_identity(descendant_pid);
        let leader_pid = child.id();
        let leader = process_identity(leader_pid).expect("live leader identity");
        assert_eq!(
            proc_pgrp(descendant_pid),
            Some(leader_pid),
            "live descendant must share the leader's process group"
        );
        std::thread::sleep(Duration::from_millis(30));
        assert!(matches!(
            observe_process(&leader).expect("observe live leader"),
            ProcessObservation::Running { .. }
        ));
        assert!(matches!(
            observe_process(&descendant).expect("observe live descendant"),
            ProcessObservation::Running { .. }
        ));
        Self {
            child: Some(child),
            leader,
            descendant,
        }
    }

    fn assert_both_running(&self) {
        assert!(
            matches!(
                observe_process(&self.leader).expect("observe leader"),
                ProcessObservation::Running { .. }
            ),
            "unrelated leader pid {} was signalled",
            self.leader.pid
        );
        assert!(
            matches!(
                observe_process(&self.descendant).expect("observe descendant"),
                ProcessObservation::Running { .. }
            ),
            "unrelated descendant pid {} was signalled",
            self.descendant.pid
        );
    }
}

impl Drop for LiveGroupLeader {
    fn drop(&mut self) {
        let _ = unsafe { libc::kill(-(self.leader.pid as libc::pid_t), libc::SIGKILL) };
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = wait_process_gone(&self.descendant, Duration::from_secs(2));
    }
}

#[test]
fn real_zombie_leader_stop_kill_recover_cleanup() {
    let _guard = serial_guard();

    // 1) Stop: verified zombie leader + live group descendant. TERM reaches
    // the group descendant, the leader is not signalled or waited for.
    let dir = TestDir::new("zstop");
    let zombie = ZombieChild::spawn(true);
    let descendant = zombie.descendant_identity().expect("descendant");
    let mut timeouts = Timeouts::mock();
    timeouts.term_grace_ms = 1_500;
    timeouts.kill_grace_ms = 1_500;
    let (config, paths, media, _slot) =
        prepare_zombie_backend(&dir, "sb-zstop", &timeouts, "nydusd", zombie.identity);
    let backend = FirecrackerBackend::new();
    let op_id = OperationId::new("zombie-stop").unwrap();
    let sb = handle("sb-zstop", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
        parent_store_layers: &[],
    };
    let started = Instant::now();
    let outcome = backend.stop(&call).expect("stop recorded zombie");
    assert_eq!(outcome.processes.len(), 1);
    assert_eq!(outcome.processes[0].status, ProcessStateStatus::Stopped);
    assert!(
        started.elapsed() < Duration::from_millis(1_000),
        "zombie stop waited on the unreaped leader: {:?}",
        started.elapsed()
    );
    assert!(wait_process_gone(&descendant, Duration::from_secs(3)));
    zombie.assert_still_zombie();
    assert!(!paths.vhost_socket.exists());
    assert!(!paths.nydusd_api_socket.exists());
    assert!(!paths.firecracker_api_socket.exists());
    assert!(!is_fifo(&media.fifo) && !media.fifo.exists());
    drop(zombie);

    // 2) Kill: verified zombie leader + group descendant; SIGKILL group,
    // skip signalling/waiting for the zombie leader.
    let dir = TestDir::new("zkill");
    let zombie = ZombieChild::spawn(true);
    let descendant = zombie.descendant_identity().expect("descendant");
    let timeouts = Timeouts::mock();
    let (config, paths, media, _slot) =
        prepare_zombie_backend(&dir, "sb-zkill", &timeouts, "firecracker", zombie.identity);
    let op_id = OperationId::new("zombie-kill").unwrap();
    let sb = handle("sb-zkill", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
        parent_store_layers: &[],
    };
    let started = Instant::now();
    let outcome = backend.kill(&call).expect("kill recorded zombie");
    assert_eq!(outcome.processes.len(), 1);
    assert!(
        started.elapsed() < Duration::from_millis(1_000),
        "zombie kill waited on the unreaped leader: {:?}",
        started.elapsed()
    );
    assert!(wait_process_gone(&descendant, Duration::from_secs(3)));
    zombie.assert_still_zombie();
    assert!(!paths.firecracker_api_socket.exists());
    assert!(!media.fifo.exists());
    drop(zombie);

    // 3) Recover: a plain verified zombie with a short kill grace (50 ms,
    // mirroring the review repro) must complete immediately and rebuild CAS.
    let dir = TestDir::new("zrecover");
    let zombie = ZombieChild::spawn(false);
    let mut timeouts = Timeouts::mock();
    timeouts.term_grace_ms = 50;
    timeouts.kill_grace_ms = 50;
    let (config, paths, media, _slot) =
        prepare_zombie_backend(&dir, "sb-zrecover", &timeouts, "nydusd", zombie.identity);
    let (commit, tree) = seed_cas_store(&config.store, "main");
    let op_id = OperationId::new("zombie-recover").unwrap();
    let sb = handle("sb-zrecover", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
        parent_store_layers: &[],
    };
    let started = Instant::now();
    let outcome = backend.recover(&call, None).expect("recover recorded zombie");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "zombie recover timed out on the unreaped leader: {:?}",
        started.elapsed()
    );
    assert_eq!(outcome.cas.head, Some(commit));
    assert_eq!(outcome.cas.published.len(), 1);
    assert_eq!(outcome.cas.published[0].tree, tree);
    assert_eq!(outcome.processes.len(), 1);
    assert_eq!(outcome.processes[0].status, ProcessStateStatus::Stopped);
    zombie.assert_still_zombie();
    assert!(!paths.vhost_socket.exists());
    assert!(!media.fifo.exists());
    let writer = ObjectStore::new_pack(&config.store);
    writer
        .init_layout()
        .expect("writer.lock free after zombie recover");
    drop(writer);
    drop(zombie);

    // 4) Running leader that becomes a zombie during TERM is treated as
    // terminated immediately (no full grace wait for its parent to reap it).
    let dir = TestDir::new("zdyn");
    let mut live_child = Command::new("/bin/sleep")
        .arg("300")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn live sleep");
    let live_pid = live_child.id();
    let live_identity = process_identity(live_pid).expect("live identity");
    let mut livetimeouts = Timeouts::mock();
    livetimeouts.term_grace_ms = 1_500;
    livetimeouts.kill_grace_ms = 1_500;
    let (config, paths, media, _slot) =
        prepare_zombie_backend(&dir, "sb-zdyn", &livetimeouts, "nydusd", live_identity);
    let op_id = OperationId::new("zombie-dynamic").unwrap();
    let sb = handle("sb-zdyn", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
        parent_store_layers: &[],
    };
    let started = Instant::now();
    let outcome = backend
        .stop(&call)
        .expect("stop running leader that becomes a zombie");
    assert_eq!(outcome.processes.len(), 1);
    assert!(
        started.elapsed() < Duration::from_millis(1_000),
        "graceful stop waited out the full grace for a zombie child: {:?}",
        started.elapsed()
    );
    assert!(matches!(
        observe_process(&live_identity).expect("observe dynamic zombie"),
        ProcessObservation::Zombie { .. }
    ));
    assert!(!paths.vhost_socket.exists());
    assert!(!media.fifo.exists());
    live_child.wait().expect("reap dynamic zombie");
}

#[test]
fn real_zombie_service_stop_kill_recover() {
    let _guard = serial_guard();
    let dir = TestDir::new("zsvc");
    let mut timeouts = Timeouts::mock();
    timeouts.term_grace_ms = 800;
    timeouts.kill_grace_ms = 800;
    let fixture = prepare_mock_sandbox(&dir, &timeouts);
    let base_config = fixture.config;
    let state_dir = fixture.state_dir;

    struct Spec {
        id: &'static str,
        prefix: &'static str,
        operation: OperationBody,
    }
    let specs = [
        Spec {
            id: "sb-zsvc-stop",
            prefix: "s1",
            operation: OperationBody::Stop,
        },
        Spec {
            id: "sb-zsvc-kill",
            prefix: "s2",
            operation: OperationBody::Kill,
        },
        Spec {
            id: "sb-zsvc-recover",
            prefix: "s3",
            operation: OperationBody::Recover,
        },
    ];
    let mut zombies: Vec<(ZombieChild, Option<ProcessIdentity>)> = Vec::new();
    let mut configs: Vec<(RuntimeConfigV1, SandboxMediaPaths, PathBuf)> = Vec::new();
    let mut seeded_commit = None;
    for spec in &specs {
        let zombie = ZombieChild::spawn(spec.id != "sb-zsvc-recover");
        let descendant = zombie.descendant_identity();
        let mut config = base_config.clone();
        config.sandbox_dir = dir.path().join(format!("{}sb", spec.prefix));
        config.socket_dir = dir.path().join(format!("{}s", spec.prefix));
        config.store = dir.path().join(format!("{}st", spec.prefix));
        config.nydusd.cache_dir = Some(dir.path().join(format!("{}cache", spec.prefix)));
        assert!(config.validate().is_ok());
        fs::create_dir_all(&config.sandbox_dir).unwrap();
        fs::create_dir_all(&config.socket_dir).unwrap();
        let media = sandbox_media_paths(&config);
        ensure_fifo(&media.fifo).unwrap();
        let sockets = config.derived_sockets().unwrap();
        bind_stale_socket(&sockets.vhost);
        bind_stale_socket(&sockets.nydusd_api);
        bind_stale_socket(&sockets.firecracker_api);
        if spec.id == "sb-zsvc-recover" {
            let (commit, _tree) = seed_cas_store(&config.store, "main");
            seeded_commit = Some(commit);
        }
        let digest = blake3::hash(spec.id.as_bytes()).to_hex();
        let slot_dir = state_dir.join(format!("sb-{}-1", &digest.as_str()[..24]));
        fs::create_dir_all(&slot_dir).unwrap();
        let cache = json!({
            "format": 1,
            "handle": {"sandbox_id": spec.id, "generation": 1},
            "state": "failed",
            "config": serde_json::to_value(&config).unwrap(),
            "last_published": null,
            "cached_head": null,
            "cached_receipt": null,
        });
        let record = ProcessStateRecord::new(spec.id)
            .with_generation(1)
            .with_process(
                ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Running)
                    .with_identity(zombie.identity)
                    .with_socket(sockets.vhost.clone()),
            )
            .with_socket(sockets.firecracker_api.clone())
            .with_cache(cache);
        ProcessStateStore::in_dir(&slot_dir)
            .write(&record)
            .expect("write zombie service state");
        configs.push((config, media, slot_dir));
        zombies.push((zombie, descendant));
    }

    let backend = Arc::new(FirecrackerBackend::new());
    let service_backend: Arc<dyn SandboxBackend> = backend.clone();
    let service = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: service_backend,
    })
    .expect("open service with zombie states");
    let mut zombie_iter = zombies.into_iter();
    for (index, spec) in specs.iter().enumerate() {
        let (zombie, descendant) = zombie_iter.next().unwrap();
        let (config, media, _slot) = &configs[index];
        let sb = handle(spec.id, 1);
        let started = Instant::now();
        let response = service.handle_request(request(
            &format!("zsvc-{}", index),
            &sb,
            spec.operation.clone(),
        ));
        assert!(
            started.elapsed() < Duration::from_millis(700),
            "{} on zombie waited on the unreaped leader: {:?}",
            spec.id,
            started.elapsed()
        );
        match &spec.operation {
            OperationBody::Stop | OperationBody::Kill => {
                let receipt = expect_lifecycle(expect_ok(response));
                assert_eq!(receipt.state, SandboxState::Stopped);
            }
            OperationBody::Recover => {
                let report = expect_recovery(expect_ok(response));
                assert_eq!(report.committed_truth, TruthAuthority::Cas);
                assert_eq!(report.head, seeded_commit);
                assert_eq!(report.checkpoints.len(), 1);
                assert!(!report.fabricated_publication);
            }
            _ => unreachable!("unexpected zombie operation"),
        }
        if let Some(descendant) = descendant {
            assert!(
                wait_process_gone(&descendant, Duration::from_secs(3)),
                "group descendant leaked for {}",
                spec.id
            );
        }
        zombie.assert_still_zombie();
        let derived = config.derived_sockets().unwrap();
        assert!(!is_socket(&derived.vhost) && !derived.vhost.exists());
        assert!(!is_socket(&derived.nydusd_api) && !derived.nydusd_api.exists());
        assert!(!is_socket(&derived.firecracker_api) && !derived.firecracker_api.exists());
        assert!(!is_fifo(&media.fifo) && !media.fifo.exists());
        let persisted = ProcessStateStore::in_dir(_slot).read().unwrap().unwrap();
        let cache = persisted.cache.clone().unwrap();
        assert_eq!(cache["state"], json!("stopped"));
        assert_eq!(persisted.processes.len(), 1);
        assert_eq!(persisted.processes[0].status, ProcessStateStatus::Stopped);
        if spec.id == "sb-zsvc-recover" {
            let writer = ObjectStore::new_pack(&config.store);
            writer
                .init_layout()
                .expect("writer.lock free after zombie service recover");
            drop(writer);
        }
        drop(zombie);
    }
    drop(service);
}

#[test]
fn real_reaped_leader_still_cleans_term_ignoring_group_descendant() {
    let _guard = serial_guard();
    let dir = TestDir::new("zgone");
    let mut fixture = spawn_term_ignoring_leader();
    let leader_pid = fixture.identity.pid;
    kill_pid(leader_pid, libc::SIGKILL);
    let mut leader = fixture.leader.take().expect("leader child");
    leader.wait().expect("reap leader immediately");
    assert!(matches!(
        observe_process(&fixture.identity).expect("observe reaped leader"),
        ProcessObservation::Gone | ProcessObservation::PidReused { .. }
    ));
    assert!(matches!(
        observe_process(&fixture.descendant).expect("observe descendant"),
        ProcessObservation::Running { .. }
    ));
    assert_eq!(proc_pgrp(fixture.descendant.pid), Some(leader_pid));

    let mut timeouts = Timeouts::mock();
    timeouts.term_grace_ms = 200;
    timeouts.kill_grace_ms = 1_000;
    let (config, paths, media, _slot) =
        prepare_zombie_backend(&dir, "sb-zgone", &timeouts, "nydusd", fixture.identity);
    let backend = FirecrackerBackend::new();
    let op_id = OperationId::new("zgone-stop").unwrap();
    let sb = handle("sb-zgone", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
        parent_store_layers: &[],
    };
    let started = Instant::now();
    let outcome = backend
        .stop(&call)
        .expect("reaped leader stop must still clean the group descendant");
    assert_eq!(outcome.processes.len(), 1);
    assert_eq!(outcome.processes[0].status, ProcessStateStatus::Stopped);
    assert!(
        started.elapsed() < Duration::from_millis(1_400),
        "reaped leader stop exceeded term+kill grace: {:?}",
        started.elapsed()
    );
    assert!(
        matches!(
            observe_process(&fixture.descendant).expect("observe descendant after stop"),
            ProcessObservation::Gone | ProcessObservation::PidReused { .. }
        ),
        "TERM-ignoring descendant survived reaped-leader stop"
    );
    assert!(!paths.vhost_socket.exists());
    assert!(!media.fifo.exists());
}

#[test]
fn real_service_stop_fast_reaped_leader_with_term_ignoring_descendant() {
    let _guard = serial_guard();
    let dir = TestDir::new("zfast");
    let mut timeouts = Timeouts::mock();
    timeouts.term_grace_ms = 200;
    timeouts.kill_grace_ms = 1_000;
    let fixture = spawn_term_ignoring_leader();
    let leader_identity = fixture.identity;
    let descendant = fixture.descendant;
    let leader = fixture.leader.expect("leader child");
    // Reap the leader immediately once it exits on TERM, so the service sees
    // Running -> Gone while the TERM-ignoring descendant is still alive.
    let reaper = std::thread::spawn(move || {
        let mut leader = leader;
        leader.wait().expect("reaper waits leader")
    });

    let mock = prepare_mock_sandbox(&dir, &timeouts);
    let base_config = mock.config;
    let state_dir = mock.state_dir;
    let id = "sb-zfast";
    let mut config = base_config;
    config.sandbox_dir = dir.join("ksb");
    config.socket_dir = dir.join("ks");
    config.store = dir.join("kst");
    config.nydusd.cache_dir = Some(dir.join("kcache"));
    assert!(config.validate().is_ok());
    fs::create_dir_all(&config.sandbox_dir).unwrap();
    fs::create_dir_all(&config.socket_dir).unwrap();
    let media = sandbox_media_paths(&config);
    ensure_fifo(&media.fifo).unwrap();
    let sockets = config.derived_sockets().unwrap();
    bind_stale_socket(&sockets.vhost);
    bind_stale_socket(&sockets.nydusd_api);
    bind_stale_socket(&sockets.firecracker_api);
    let digest = blake3::hash(id.as_bytes()).to_hex();
    let slot_dir = state_dir.join(format!("sb-{}-1", &digest.as_str()[..24]));
    fs::create_dir_all(&slot_dir).unwrap();
    let cache = json!({
        "format": 1,
        "handle": {"sandbox_id": id, "generation": 1},
        "state": "failed",
        "config": serde_json::to_value(&config).unwrap(),
        "last_published": null,
        "cached_head": null,
        "cached_receipt": null,
    });
    let record = ProcessStateRecord::new(id)
        .with_generation(1)
        .with_process(
            ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Running)
                .with_identity(leader_identity)
                .with_socket(sockets.vhost.clone()),
        )
        .with_socket(sockets.firecracker_api.clone())
        .with_cache(cache);
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write running leader state");

    let backend = Arc::new(FirecrackerBackend::new());
    let service_backend: Arc<dyn SandboxBackend> = backend.clone();
    let service = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: service_backend,
    })
    .expect("open service for fast-reap stop");
    let sb = handle(id, 1);
    let started = Instant::now();
    let receipt = expect_lifecycle(expect_ok(service.handle_request(request(
        "zfast-stop",
        &sb,
        OperationBody::Stop,
    ))));
    assert_eq!(receipt.state, SandboxState::Stopped);
    assert!(
        started.elapsed() < Duration::from_millis(1_500),
        "fast-reap stop exceeded grace windows: {:?}",
        started.elapsed()
    );
    // Stop may only report Stopped after the group is empty: the
    // TERM-ignoring descendant must already be gone at response time.
    assert!(
        matches!(
            observe_process(&descendant).expect("observe descendant"),
            ProcessObservation::Gone | ProcessObservation::PidReused { .. }
        ),
        "service committed Stopped while the TERM-ignoring descendant survived: {:?}",
        observe_process(&descendant).expect("observe descendant")
    );
    let status = reaper.join().expect("reaper thread joins");
    assert!(
        status.success(),
        "leader did not exit cleanly on TERM: {status:?}"
    );
    assert!(matches!(
        observe_process(&leader_identity).expect("observe leader"),
        ProcessObservation::Gone | ProcessObservation::PidReused { .. }
    ));
    assert!(!is_socket(&sockets.vhost) && !sockets.vhost.exists());
    assert!(!is_socket(&sockets.nydusd_api) && !sockets.nydusd_api.exists());
    assert!(!is_socket(&sockets.firecracker_api) && !sockets.firecracker_api.exists());
    assert!(!media.fifo.exists());
    let persisted = ProcessStateStore::in_dir(&slot_dir)
        .read()
        .unwrap()
        .unwrap();
    assert_eq!(persisted.cache.unwrap()["state"], json!("stopped"));
    assert_eq!(persisted.processes.len(), 1);
    assert_eq!(persisted.processes[0].status, ProcessStateStatus::Stopped);
    drop(service);
}

#[test]
fn real_service_pid_reused_leader_with_group_descendants_not_signalled() {
    let _guard = serial_guard();
    let dir = TestDir::new("zreuse");
    let mock = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let base_config = mock.config;
    let state_dir = mock.state_dir;
    let specs = [
        ("sb-zreuse-stop", "r1", OperationBody::Stop),
        ("sb-zreuse-kill", "r2", OperationBody::Kill),
        ("sb-zreuse-recover", "r3", OperationBody::Recover),
    ];
    let mut leaders = Vec::new();
    let mut sandboxes = Vec::new();
    for (id, prefix, operation) in &specs {
        let leader = LiveGroupLeader::spawn();
        let mut config = base_config.clone();
        config.sandbox_dir = dir.path().join(format!("{prefix}sb"));
        config.socket_dir = dir.path().join(format!("{prefix}s"));
        config.store = dir.path().join(format!("{prefix}st"));
        config.nydusd.cache_dir = Some(dir.path().join(format!("{prefix}cache")));
        assert!(config.validate().is_ok());
        fs::create_dir_all(&config.sandbox_dir).unwrap();
        fs::create_dir_all(&config.socket_dir).unwrap();
        let media = sandbox_media_paths(&config);
        ensure_fifo(&media.fifo).unwrap();
        let sockets = config.derived_sockets().unwrap();
        bind_stale_socket(&sockets.vhost);
        bind_stale_socket(&sockets.nydusd_api);
        bind_stale_socket(&sockets.firecracker_api);
        let fake_reused = ProcessIdentity {
            pid: leader.leader.pid,
            start_time_ticks: leader.leader.start_time_ticks.wrapping_add(1_000_000),
        };
        let digest = blake3::hash(id.as_bytes()).to_hex();
        let slot_dir = state_dir.join(format!("sb-{}-1", &digest.as_str()[..24]));
        fs::create_dir_all(&slot_dir).unwrap();
        let cache = json!({
            "format": 1,
            "handle": {"sandbox_id": id, "generation": 1},
            "state": "failed",
            "config": serde_json::to_value(&config).unwrap(),
            "last_published": null,
            "cached_head": null,
            "cached_receipt": null,
        });
        let record = ProcessStateRecord::new(*id)
            .with_generation(1)
            .with_process(
                ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Running)
                    .with_identity(fake_reused)
                    .with_socket(sockets.vhost.clone()),
            )
            .with_socket(sockets.firecracker_api.clone())
            .with_cache(cache);
        ProcessStateStore::in_dir(&slot_dir)
            .write(&record)
            .expect("write PID-reused state");
        sandboxes.push((id.to_string(), slot_dir, fake_reused, operation.clone()));
        leaders.push(leader);
        let _ = sockets;
    }
    let backend = Arc::new(FirecrackerBackend::new());
    let service_backend: Arc<dyn SandboxBackend> = backend.clone();
    let service = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: service_backend,
    })
    .expect("open service for PID-reuse safety");
    for (index, (id, slot_dir, fake_reused, operation)) in sandboxes.iter().enumerate() {
        let sb = handle(id, 1);
        let response =
            service.handle_request(request(&format!("zreuse-{index}"), &sb, operation.clone()));
        let error = match response {
            agentvfs::sandbox_runtime::RuntimeResponse::Error { error, .. } => error,
            agentvfs::sandbox_runtime::RuntimeResponse::Ok { receipt, .. } => {
                panic!("PID-reused {operation:?} must not succeed: {receipt:?}")
            }
        };
        assert!(
            matches!(&error, agentvfs::sandbox_runtime::RuntimeError::InvalidRequest { reason } if reason.contains("reused")),
            "expected PID-reuse cleanup error for {operation:?}, got {error:?}"
        );
        leaders[index].assert_both_running();
        let persisted = ProcessStateStore::in_dir(slot_dir)
            .read()
            .expect("read persisted state")
            .expect("state present");
        let cache = persisted.cache.clone().expect("cache preserved");
        assert_eq!(
            cache["state"],
            json!("failed"),
            "PID-reused {operation:?} must keep Failed, not Stopped"
        );
        assert!(cache["config"].is_object());
        assert_eq!(persisted.processes.len(), 1);
        assert_eq!(persisted.processes[0].identity, Some(*fake_reused));
    }
    drop(service);
    drop(leaders);
}

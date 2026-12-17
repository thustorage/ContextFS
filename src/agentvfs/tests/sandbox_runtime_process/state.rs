use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::time::Duration;

use agentvfs::sandbox_runtime::FcProcessIdentity;
use agentvfs::sandbox_runtime_process::{
    clear_stale_socket, ensure_socket_dir, observe_process, probe_unix_socket, recover_process,
    recover_process_with_socket, short_socket_path, ProcessError, ProcessObservation,
    ProcessRecord, ProcessRecovery, ProcessStateRecord, ProcessStateRecovery, ProcessStateStatus,
    ProcessStateStore, ProcessSupervisor, ReadyPolicy, RuntimeLease, SocketProbe,
    MAX_PROCESS_STATE_BYTES,
};
use serde_json::json;

use crate::common::{
    assert_leak_free, assert_socket_absent, output_spec, proc_state_char, serial_guard, shell_spec,
    snapshot_process, test_root, wait_until, TestDir,
};

fn spawn_ready_dummy(
    supervisor: &mut ProcessSupervisor,
    dir: &TestDir,
    script: &std::path::Path,
    tag: &str,
) -> (
    agentvfs::sandbox_runtime_process::ProcessHandle,
    std::path::PathBuf,
) {
    let ready_file = dir.join(&format!("ready-{tag}"));
    let log_file = dir.join(&format!("log-{tag}"));
    let spec = shell_spec(script)
        .env("READY_FILE", ready_file.as_os_str())
        .stdout(output_spec(&log_file));
    let handle = supervisor.spawn(&spec).expect("spawn ready dummy");
    let probe = ready_file.clone();
    supervisor
        .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
            probe.exists()
        })
        .expect("ready");
    (handle, ready_file)
}

#[test]
fn state_record_multi_process_atomic_roundtrip_and_validation() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("state");
    let store = ProcessStateStore::in_dir(dir.path());
    assert_eq!(store.path(), dir.join("process-state.json"));
    let socket = short_socket_path(dir.path(), "api.sock").expect("short socket path");

    let fc_identity = FcProcessIdentity {
        pid: 4242,
        start_time_ticks: 99,
    };
    let nydusd_identity = FcProcessIdentity {
        pid: 4243,
        start_time_ticks: 100,
    };
    let cache = json!({
        "cached_head": "00ff",
        "recorded_operations": [{"op_id": "op-1", "kind": "start"}],
        "receipts": [{"status": "running"}],
    });
    let record = ProcessStateRecord::new("sandbox-a")
        .with_generation(3)
        .with_socket(socket.clone())
        .with_cache(cache.clone())
        .with_process(
            ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Running)
                .with_identity(fc_identity)
                .with_socket(socket.clone())
                .with_extra(json!({"program": "/usr/bin/firecracker"})),
        )
        .with_process(
            ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Running)
                .with_identity(nydusd_identity)
                .with_extra(json!({"target": "fs_only"})),
        );
    store.write(&record).expect("atomic write");
    let read = store.read().expect("read").expect("present");
    assert_eq!(read, record);
    assert_eq!(
        read.process("firecracker").unwrap().identity,
        Some(fc_identity)
    );
    assert_eq!(
        read.process("nydusd").unwrap().identity,
        Some(nydusd_identity)
    );
    assert_eq!(read.cache, Some(cache));
    assert_eq!(
        read.process("firecracker").unwrap().extra,
        Some(json!({"program": "/usr/bin/firecracker"}))
    );
    assert_eq!(
        std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Replace atomically; a leftover temp file from a crashed writer is
    // ignored because the canonical path is replaced by rename.
    let mut replaced = ProcessStateRecord::new("sandbox-a").with_generation(4);
    replaced.push_process(ProcessRecord::new(
        "firecracker",
        "firecracker",
        ProcessStateStatus::Stopped,
    ));
    store.write(&replaced).expect("replace");
    std::fs::write(dir.join(".process-state.json.tmp.999.1"), b"garbage").expect("leftover tmp");
    assert_eq!(
        store.read().expect("read after replace"),
        Some(replaced.clone())
    );
    let tmp_leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| {
            name.starts_with(".process-state.json.tmp.") && name != ".process-state.json.tmp.999.1"
        })
        .collect();
    assert!(
        tmp_leftovers.is_empty(),
        "atomic writer left temp files: {tmp_leftovers:?}"
    );

    // Validation failures are structured, not partial writes.
    let duplicate = ProcessStateRecord::new("sb")
        .with_process(ProcessRecord::new(
            "fc",
            "firecracker",
            ProcessStateStatus::Exited,
        ))
        .with_process(ProcessRecord::new(
            "fc",
            "firecracker",
            ProcessStateStatus::Exited,
        ));
    assert!(matches!(
        store.write(&duplicate),
        Err(ProcessError::InvalidStateRecord { .. })
    ));
    let missing_identity = ProcessStateRecord::new("sb").with_process(ProcessRecord::new(
        "fc",
        "firecracker",
        ProcessStateStatus::Running,
    ));
    assert!(matches!(
        store.write(&missing_identity),
        Err(ProcessError::InvalidStateRecord { .. })
    ));
    let invalid_identity = ProcessStateRecord::new("sb").with_process(
        ProcessRecord::new("fc", "firecracker", ProcessStateStatus::Running).with_identity(
            FcProcessIdentity {
                pid: 0,
                start_time_ticks: 0,
            },
        ),
    );
    assert!(matches!(
        store.write(&invalid_identity),
        Err(ProcessError::InvalidStateRecord { .. })
    ));
    let zero_generation = ProcessStateRecord::new("sb").with_generation(0);
    assert!(matches!(
        store.write(&zero_generation),
        Err(ProcessError::InvalidStateRecord { .. })
    ));
    let relative_socket = ProcessStateRecord::new("sb").with_socket("relative.sock");
    assert!(matches!(
        store.write(&relative_socket),
        Err(ProcessError::InvalidStateRecord { .. })
    ));
    let mut empty_id = ProcessStateRecord::new("");
    empty_id.push_process(ProcessRecord::new("k", "r", ProcessStateStatus::Exited));
    assert!(matches!(
        store.write(&empty_id),
        Err(ProcessError::InvalidStateRecord { .. })
    ));
    let mut bad_format = replaced.clone();
    bad_format.format = 2;
    assert!(matches!(
        store.write(&bad_format),
        Err(ProcessError::InvalidStateRecord { .. })
    ));
    // Failed writes leave the last good record untouched.
    assert_eq!(store.read().expect("read after failures"), Some(replaced));

    assert!(store.remove().expect("remove"));
    assert_eq!(store.read().expect("read removed"), None);
    assert!(!store.remove().expect("remove absent"));
    assert_leak_free(&baseline, test_root().as_path(), &[], &[]);
}

#[test]
fn state_corrupt_unknown_format_and_size_bound_recover_and_rebuild() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("corrupt");
    let store = ProcessStateStore::in_dir(dir.path());

    std::fs::write(store.path(), b"not valid json").expect("write corrupt state");
    assert!(matches!(
        store.read(),
        Err(ProcessError::StateCorrupt { .. })
    ));
    let report = recover_process(&store).expect("recover corrupt");
    match &report.state {
        ProcessStateRecovery::CorruptState { path, reason } => {
            assert_eq!(path, store.path());
            assert!(reason.contains("malformed JSON"), "reason: {reason}");
        }
        other => panic!("expected CorruptState, got {other:?}"),
    }
    assert!(report.processes.is_empty());
    assert!(report.needs_rebuild());
    assert!(!report.any_alive());
    assert!(report.record().is_none());

    std::fs::write(
        store.path(),
        br#"{"format":99,"sandbox_id":"sb","updated_unix_ms":1}"#,
    )
    .expect("write unknown version");
    assert!(matches!(
        store.read(),
        Err(ProcessError::StateUnsupportedVersion { version: 99, .. })
    ));
    let report = recover_process(&store).expect("recover version");
    match &report.state {
        ProcessStateRecovery::CorruptState { reason, .. } => {
            assert!(reason.contains("99"), "reason: {reason}");
        }
        other => panic!("expected CorruptState, got {other:?}"),
    }

    let file = std::fs::File::create(store.path()).expect("create oversized");
    file.set_len(MAX_PROCESS_STATE_BYTES + 1)
        .expect("set_len oversized");
    drop(file);
    assert!(matches!(
        store.read(),
        Err(ProcessError::StateCorrupt { .. })
    ));
    assert!(recover_process(&store)
        .expect("recover oversized")
        .needs_rebuild());

    // The cache is rebuildable: a fresh atomic write recovers cleanly.
    let rebuilt = ProcessStateRecord::new("sb")
        .with_generation(1)
        .with_process(ProcessRecord::new(
            "fc",
            "firecracker",
            ProcessStateStatus::Stopped,
        ));
    store.write(&rebuilt).expect("rebuild state");
    let report = recover_process(&store).expect("recover rebuilt");
    assert_eq!(
        report.state,
        ProcessStateRecovery::Present {
            record: rebuilt.clone()
        }
    );
    assert_eq!(report.processes.len(), 1);
    assert!(matches!(
        report.processes[0],
        ProcessRecovery::Stopped { .. }
    ));
    assert!(!report.needs_rebuild());
    assert_leak_free(&baseline, test_root().as_path(), &[], &[]);
}

#[test]
fn recovery_classifies_stopped_exited_zombie_alive_and_pid_reuse() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("recover");
    let store = ProcessStateStore::in_dir(dir.path());
    let ready_script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");
    let exit_script = dir.write_script("exit.sh", "exit 0");

    let no_state = recover_process(&store).expect("no state");
    assert!(matches!(no_state.state, ProcessStateRecovery::NoState));
    assert!(no_state.processes.is_empty());
    assert!(!no_state.needs_rebuild());
    assert_eq!(
        recover_process_with_socket(&store, Some(&dir.join("absent.sock")))
            .expect("no state socket")
            .socket,
        Some(SocketProbe::Absent)
    );

    let mut supervisor = ProcessSupervisor::new();
    let mut identities = Vec::new();
    let mut groups = Vec::new();

    // Alive
    let (alive, _) = spawn_ready_dummy(&mut supervisor, &dir, &ready_script, "alive");
    identities.push(alive.identity);
    groups.push(alive.identity.pid);
    let alive_record = ProcessStateRecord::new("sb").with_process(
        ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Running)
            .with_identity(alive.identity),
    );
    store.write(&alive_record).expect("write alive state");
    let report = recover_process(&store).expect("recover alive");
    assert_eq!(report.processes.len(), 1);
    match &report.processes[0] {
        ProcessRecovery::Alive { record, identity } => {
            assert_eq!(record.key, "firecracker");
            assert_eq!(*identity, alive.identity);
        }
        other => panic!("expected Alive, got {other:?}"),
    }
    assert!(report.any_alive());
    assert!(!report.needs_rebuild());

    // Exited: process was stopped/reaped, state still says Running.
    supervisor
        .stop(
            alive,
            &agentvfs::sandbox_runtime_process::StopPolicy::default()
                .with_term_grace_ms(1_000)
                .with_kill_grace_ms(1_000),
        )
        .expect("stop alive dummy");
    let report = recover_process(&store).expect("recover exited");
    assert!(matches!(
        report.processes[0],
        ProcessRecovery::Exited { .. }
    ));
    assert!(!report.any_alive());
    assert!(report.needs_rebuild());

    // Zombie: child exited but has not been reaped yet.
    let zombie = supervisor
        .spawn(&shell_spec(&exit_script))
        .expect("spawn zombie");
    identities.push(zombie.identity);
    groups.push(zombie.identity.pid);
    assert!(wait_until(Duration::from_secs(3), || {
        proc_state_char(zombie.identity.pid) == Some('Z')
    }));
    let zombie_record = ProcessStateRecord::new("sb").with_process(
        ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Running)
            .with_identity(zombie.identity),
    );
    store.write(&zombie_record).expect("write zombie state");
    let report = recover_process(&store).expect("recover zombie");
    match &report.processes[0] {
        ProcessRecovery::Zombie { identity, .. } => assert_eq!(*identity, zombie.identity),
        other => panic!("expected Zombie, got {other:?}"),
    }
    assert!(report.needs_rebuild());
    // A terminal cached status must not hide a real zombie either.
    let terminal_zombie_record = ProcessStateRecord::new("sb").with_process(
        ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Exited)
            .with_identity(zombie.identity),
    );
    store
        .write(&terminal_zombie_record)
        .expect("write terminal zombie state");
    let report = recover_process(&store).expect("recover terminal zombie");
    match &report.processes[0] {
        ProcessRecovery::Zombie { identity, .. } => assert_eq!(*identity, zombie.identity),
        other => panic!("expected Zombie for terminal cache, got {other:?}"),
    }
    assert!(report.needs_rebuild());
    assert_eq!(supervisor.reap_exited().expect("reap zombie").len(), 1);

    // Terminal cached statuses must still be checked against /proc: a live
    // identity is exposed as Alive, keeps any_alive() true, and marks the
    // cache inconsistent (needs_rebuild).
    let (terminal, _) = spawn_ready_dummy(&mut supervisor, &dir, &ready_script, "term");
    identities.push(terminal.identity);
    groups.push(terminal.identity.pid);
    for status in [
        ProcessStateStatus::Exited,
        ProcessStateStatus::Failed,
        ProcessStateStatus::Stopped,
    ] {
        let terminal_record = ProcessStateRecord::new("sb").with_process(
            ProcessRecord::new("fc", "firecracker", status).with_identity(terminal.identity),
        );
        store
            .write(&terminal_record)
            .expect("write terminal live state");
        let report = recover_process(&store).expect("recover terminal live");
        match &report.processes[0] {
            ProcessRecovery::Alive { record, identity } => {
                assert_eq!(record.status, status);
                assert_eq!(*identity, terminal.identity);
            }
            other => panic!("expected Alive for terminal cached {status:?}, got {other:?}"),
        }
        assert!(
            report.any_alive(),
            "terminal cached {status:?} with live identity must report alive"
        );
        assert!(
            report.needs_rebuild(),
            "terminal cached {status:?} with live identity must need rebuild"
        );
        assert!(matches!(
            observe_process(&terminal.identity).expect("observe terminal"),
            ProcessObservation::Running { .. }
        ));
    }
    // Terminal cached status without an identity legitimately maps to
    // Stopped and needs no rebuild.
    let no_identity_terminal = ProcessStateRecord::new("sb")
        .with_process(ProcessRecord::new(
            "fc",
            "firecracker",
            ProcessStateStatus::Exited,
        ))
        .with_process(ProcessRecord::new(
            "nydusd",
            "nydusd",
            ProcessStateStatus::Stopped,
        ));
    store
        .write(&no_identity_terminal)
        .expect("write no-identity terminal state");
    let report = recover_process(&store).expect("recover no-identity terminal");
    assert!(report
        .processes
        .iter()
        .all(|recovery| matches!(recovery, ProcessRecovery::Stopped { .. })));
    assert!(!report.any_alive());
    assert!(!report.needs_rebuild());
    supervisor
        .stop(
            terminal,
            &agentvfs::sandbox_runtime_process::StopPolicy::default()
                .with_term_grace_ms(1_000)
                .with_kill_grace_ms(1_000),
        )
        .expect("stop terminal dummy");
    // Terminal cached status + actually Gone maps to Stopped, no rebuild.
    let terminal_gone_record = ProcessStateRecord::new("sb").with_process(
        ProcessRecord::new("fc", "firecracker", ProcessStateStatus::Exited)
            .with_identity(terminal.identity),
    );
    store
        .write(&terminal_gone_record)
        .expect("write terminal gone state");
    let report = recover_process(&store).expect("recover terminal gone");
    assert!(matches!(
        report.processes[0],
        ProcessRecovery::Stopped { .. }
    ));
    assert!(!report.any_alive());
    assert!(!report.needs_rebuild());

    // PID reuse: same pid, different start_time_ticks (plus a live entry in
    // the same multi-process record). The unrelated process must survive
    // untouched and the stale process must never be signalled.
    let (live, _) = spawn_ready_dummy(&mut supervisor, &dir, &ready_script, "reuse");
    identities.push(live.identity);
    groups.push(live.identity.pid);
    let stale_identity = FcProcessIdentity {
        pid: live.identity.pid,
        start_time_ticks: live.identity.start_time_ticks.wrapping_add(1234),
    };
    assert_ne!(
        stale_identity.start_time_ticks,
        live.identity.start_time_ticks
    );
    let reuse_record = ProcessStateRecord::new("sb")
        .with_process(
            ProcessRecord::new("live", "firecracker", ProcessStateStatus::Running)
                .with_identity(live.identity),
        )
        .with_process(
            ProcessRecord::new("stale", "nydusd", ProcessStateStatus::Running)
                .with_identity(stale_identity),
        )
        .with_process(
            ProcessRecord::new("live_terminal", "firecracker", ProcessStateStatus::Exited)
                .with_identity(live.identity),
        )
        .with_process(
            ProcessRecord::new("stale_terminal", "nydusd", ProcessStateStatus::Failed)
                .with_identity(stale_identity),
        );
    store.write(&reuse_record).expect("write reuse state");
    let report = recover_process(&store).expect("recover pid reuse");
    assert_eq!(report.processes.len(), 4);
    assert!(matches!(
        report.process("live"),
        Some(ProcessRecovery::Alive { .. })
    ));
    assert!(matches!(
        report.process("live_terminal"),
        Some(ProcessRecovery::Alive { .. })
    ));
    match report.process("stale").expect("stale entry") {
        ProcessRecovery::PidReused {
            record,
            recorded,
            observed_start_time_ticks,
        } => {
            assert_eq!(record.key, "stale");
            assert_eq!(*recorded, stale_identity);
            assert_eq!(*observed_start_time_ticks, live.identity.start_time_ticks);
        }
        other => panic!("expected PidReused, got {other:?}"),
    }
    match report
        .process("stale_terminal")
        .expect("stale terminal entry")
    {
        ProcessRecovery::PidReused {
            record,
            recorded,
            observed_start_time_ticks,
        } => {
            assert_eq!(record.key, "stale_terminal");
            assert_eq!(*recorded, stale_identity);
            assert_eq!(*observed_start_time_ticks, live.identity.start_time_ticks);
        }
        other => panic!("expected PidReused for terminal cache, got {other:?}"),
    }
    assert!(report.any_alive());
    assert!(report.needs_rebuild());
    // The live process behind the reused pid was not signalled or altered.
    assert_eq!(
        observe_process(&live.identity).expect("observe reused pid target"),
        ProcessObservation::Running {
            identity: live.identity
        }
    );
    supervisor
        .stop(
            live,
            &agentvfs::sandbox_runtime_process::StopPolicy::default()
                .with_term_grace_ms(1_000)
                .with_kill_grace_ms(1_000),
        )
        .expect("stop live dummy");

    assert_leak_free(&baseline, test_root().as_path(), &identities, &groups);
}

#[test]
fn terminal_cached_status_with_live_identity_is_inconsistent_and_needs_rebuild() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("termlive");
    let store = ProcessStateStore::in_dir(dir.path());
    let ready_script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");
    let mut supervisor = ProcessSupervisor::new();
    let (handle, _) = spawn_ready_dummy(&mut supervisor, &dir, &ready_script, "tl");

    for status in [
        ProcessStateStatus::Exited,
        ProcessStateStatus::Failed,
        ProcessStateStatus::Stopped,
    ] {
        let record = ProcessStateRecord::new("sb").with_process(
            ProcessRecord::new("firecracker", "firecracker", status).with_identity(handle.identity),
        );
        store.write(&record).expect("write terminal cached status");
        let report = recover_process(&store).expect("recover terminal cached status");
        match &report.processes[0] {
            ProcessRecovery::Alive { record, identity } => {
                assert_eq!(record.status, status);
                assert_eq!(*identity, handle.identity);
            }
            other => panic!("terminal {status:?} + live identity must expose Alive, got {other:?}"),
        }
        assert!(!matches!(
            report.processes[0],
            ProcessRecovery::Stopped { .. }
        ));
        assert!(report.any_alive());
        assert!(report.needs_rebuild());
        // Classification is read-only: the live process is untouched.
        assert_eq!(
            observe_process(&handle.identity).expect("observe"),
            ProcessObservation::Running {
                identity: handle.identity
            }
        );
    }

    supervisor
        .stop(
            handle,
            &agentvfs::sandbox_runtime_process::StopPolicy::default()
                .with_term_grace_ms(1_000)
                .with_kill_grace_ms(1_000),
        )
        .expect("stop dummy");
    let record = ProcessStateRecord::new("sb").with_process(
        ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Exited)
            .with_identity(handle.identity),
    );
    store.write(&record).expect("write terminal gone status");
    let report = recover_process(&store).expect("recover terminal gone");
    assert!(matches!(
        report.processes[0],
        ProcessRecovery::Stopped { .. }
    ));
    assert!(!report.any_alive());
    assert!(!report.needs_rebuild());
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn restart_recovery_rebuilds_state_cleans_stale_socket_and_reuses_lease() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("restart");
    let socket_dir = dir.join("s");
    ensure_socket_dir(&socket_dir).expect("ensure socket dir");
    assert_eq!(
        std::fs::metadata(&socket_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let socket_path = short_socket_path(&socket_dir, "api.sock").expect("socket path");
    let store = ProcessStateStore::in_dir(dir.path());
    let lease_path = dir.join("runtime.lease");
    let ready_script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");

    let lease1 = RuntimeLease::acquire(&lease_path, "runtime-1").expect("lease 1");
    assert!(matches!(
        RuntimeLease::acquire(&lease_path, "intruder"),
        Err(ProcessError::WriterLeaseHeld { .. })
    ));

    let mut supervisor = ProcessSupervisor::new();
    let (d1, _) = spawn_ready_dummy(&mut supervisor, &dir, &ready_script, "d1");
    let generation1 = ProcessStateRecord::new("sandbox-r")
        .with_generation(1)
        .with_socket(socket_path.clone())
        .with_cache(json!({"cached_head": "aa", "receipts": []}))
        .with_process(
            ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Running)
                .with_identity(d1.identity)
                .with_socket(socket_path.clone()),
        );
    store.write(&generation1).expect("write generation 1");

    // Create a stale Unix socket file (bind, then drop the listener).
    let listener = UnixListener::bind(&socket_path).expect("bind socket fixture");
    assert_eq!(
        probe_unix_socket(&socket_path).expect("probe"),
        SocketProbe::Live
    );
    drop(listener);
    assert_eq!(
        probe_unix_socket(&socket_path).expect("probe stale"),
        SocketProbe::Stale
    );

    // Simulate crash: lease disappears (process close), old process killed
    // and reaped, state record and socket file left behind stale.
    drop(lease1);
    let kill = supervisor.kill(d1, 3_000).expect("kill old process");
    assert_eq!(kill.exit.signal, Some(libc::SIGKILL));
    assert_eq!(probe_unix_socket(&socket_path).unwrap(), SocketProbe::Stale);

    let report = recover_process_with_socket(&store, None).expect("recover");
    assert!(matches!(report.state, ProcessStateRecovery::Present { .. }));
    assert_eq!(report.processes.len(), 1);
    match &report.processes[0] {
        ProcessRecovery::Exited { record } => {
            assert_eq!(record.key, "firecracker");
            assert_eq!(record.identity, Some(d1.identity));
        }
        other => panic!("expected Exited, got {other:?}"),
    }
    assert!(report.needs_rebuild());
    assert_eq!(report.socket_path, Some(socket_path.clone()));
    assert_eq!(report.socket, Some(SocketProbe::Stale));
    // Recovery classification is read-only; cleanup is explicit.
    assert!(socket_path.exists());

    let lease2 = RuntimeLease::acquire(&lease_path, "runtime-2").expect("restart lease");
    assert_eq!(lease2.holder().holder, "runtime-2");
    assert!(clear_stale_socket(&socket_path).expect("remove stale socket"));
    assert_socket_absent(&socket_path);

    // The cleaned path can be rebound; a live socket is never removed.
    let listener2 = UnixListener::bind(&socket_path).expect("rebind cleaned path");
    assert_eq!(probe_unix_socket(&socket_path).unwrap(), SocketProbe::Live);
    assert!(matches!(
        clear_stale_socket(&socket_path),
        Err(ProcessError::SocketLive { .. })
    ));
    assert!(probe_unix_socket(&socket_path).unwrap() == SocketProbe::Live);
    drop(listener2);
    assert_eq!(probe_unix_socket(&socket_path).unwrap(), SocketProbe::Stale);
    assert!(clear_stale_socket(&socket_path).expect("clean second stale socket"));
    assert_socket_absent(&socket_path);

    let (d2, _) = spawn_ready_dummy(&mut supervisor, &dir, &ready_script, "d2");
    let generation2 = ProcessStateRecord::new("sandbox-r")
        .with_generation(2)
        .with_socket(socket_path.clone())
        .with_cache(json!({"cached_head": "bb", "receipts": [{"op": "recover"}]}))
        .with_process(
            ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Running)
                .with_identity(d2.identity),
        );
    store.write(&generation2).expect("write generation 2");
    let report = recover_process_with_socket(&store, None).expect("recover restarted");
    let record = report.record().expect("present record");
    assert_eq!(record.generation, Some(2));
    assert_eq!(
        record.processes.len(),
        1,
        "stale entry replaced, not merged"
    );
    assert!(matches!(report.processes[0], ProcessRecovery::Alive { .. }));
    assert!(report.any_alive());
    assert!(!report.needs_rebuild());
    assert_eq!(report.socket, Some(SocketProbe::Absent));

    supervisor
        .stop(
            d2,
            &agentvfs::sandbox_runtime_process::StopPolicy::default()
                .with_term_grace_ms(1_000)
                .with_kill_grace_ms(1_000),
        )
        .expect("stop d2");
    let exit_record = ProcessStateRecord::new("sandbox-r")
        .with_generation(2)
        .with_process(
            ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Exited)
                .with_identity(d2.identity),
        );
    store.write(&exit_record).expect("write stopped state");
    let report = recover_process(&store).expect("recover stopped");
    assert!(matches!(
        report.processes[0],
        ProcessRecovery::Stopped { .. }
    ));
    assert!(!report.any_alive());
    assert!(!report.needs_rebuild());
    drop(lease2);
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[d1.identity, d2.identity],
        &[d1.identity.pid, d2.identity.pid],
    );
}

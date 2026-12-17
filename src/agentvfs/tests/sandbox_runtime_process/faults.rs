use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use agentvfs::sandbox_runtime::{FcProcessIdentity, RuntimeError};
use agentvfs::sandbox_runtime_process::{
    observe_process, ProcessError, ProcessObservation, ProcessRecord, ProcessSpec,
    ProcessStateRecord, ProcessStateStatus, ProcessStateStore, ProcessSupervisor, ReadyPolicy,
    StdioSpec,
};

use crate::common::{
    assert_leak_free, output_spec, serial_guard, shell_spec, snapshot_process, test_root,
    wait_until, TestDir,
};

#[test]
fn ready_timeout_kills_and_reaps_child() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("rtimeout");
    let script = dir.write_script("never.sh", "while :; do sleep 1; done");
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor
        .spawn(&shell_spec(&script))
        .expect("spawn never-ready");
    let started = Instant::now();
    let error = supervisor
        .wait_ready(handle, &ReadyPolicy::new(150, "ready"), || false)
        .expect_err("ready deadline expires");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(130),
        "timeout returned early: {elapsed:?}"
    );
    match error {
        ProcessError::ReadyTimeout { phase, timeout_ms } => {
            assert_eq!(phase, "ready");
            assert_eq!(timeout_ms, 150);
        }
        other => panic!("expected ReadyTimeout, got {other:?}"),
    }
    assert_eq!(supervisor.live_count(), 0, "timeout must not leak a child");
    let exit = supervisor
        .exit_status(handle)
        .expect("timeout cleanup recorded exit");
    assert_eq!(exit.signal, Some(libc::SIGKILL));
    assert!(matches!(
        observe_process(&handle.identity).expect("observe"),
        ProcessObservation::Gone | ProcessObservation::PidReused { .. }
    ));
    assert!(
        wait_until(Duration::from_secs(2), || {
            (unsafe { libc::kill(-(handle.identity.pid as libc::pid_t), 0) }) != 0
        }),
        "timed-out process group leaked"
    );
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn spawn_failures_and_invalid_specs_are_structured() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("spawnfault");
    let script = dir.write_script("exit0.sh", "exit 0");
    let mut supervisor = ProcessSupervisor::new();

    match supervisor.spawn(&ProcessSpec::new("/nonexistent/agentvfs-dummy")) {
        Err(ProcessError::SpawnFailed { program, .. }) => {
            assert_eq!(program, "/nonexistent/agentvfs-dummy");
        }
        other => panic!("expected SpawnFailed, got {other:?}"),
    }
    assert_eq!(supervisor.live_count(), 0);

    assert!(matches!(
        supervisor.spawn(&ProcessSpec::new("")),
        Err(ProcessError::InvalidSpec { .. })
    ));
    let nul_arg = OsString::from_vec(b"bad\0arg".to_vec());
    assert!(matches!(
        supervisor.spawn(&ProcessSpec::new("/bin/sh").arg(nul_arg)),
        Err(ProcessError::InvalidSpec { .. })
    ));
    assert!(matches!(
        supervisor.spawn(&ProcessSpec::new("/bin/sh").env("A=B", "v")),
        Err(ProcessError::InvalidSpec { .. })
    ));
    assert!(matches!(
        supervisor.spawn(&ProcessSpec::new("/bin/sh").current_dir("")),
        Err(ProcessError::InvalidSpec { .. })
    ));

    let append_stdin = shell_spec(&script).stdin(StdioSpec::Append(dir.join("stdin.log")));
    match supervisor.spawn(&append_stdin) {
        Err(ProcessError::SpawnFailed { reason, .. }) => {
            assert!(reason.contains("stdin"), "reason: {reason}");
        }
        other => panic!("expected SpawnFailed for Append stdin, got {other:?}"),
    }
    assert!(!dir.join("stdin.log").exists());

    let missing_log_parent =
        shell_spec(&script).stdout(output_spec(&dir.join("missing").join("out.log")));
    assert!(matches!(
        supervisor.spawn(&missing_log_parent),
        Err(ProcessError::SpawnFailed { .. })
    ));
    let bad_cwd = shell_spec(&script).current_dir(dir.join("does-not-exist"));
    assert!(matches!(
        supervisor.spawn(&bad_cwd),
        Err(ProcessError::SpawnFailed { .. })
    ));
    assert_eq!(supervisor.live_count(), 0, "failed spawns leave no child");

    assert_leak_free(&baseline, test_root().as_path(), &[], &[]);
}

#[test]
fn state_write_failure_is_atomic_and_leaves_no_temp_file() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("statefail");
    let readonly = dir.join("ro");
    std::fs::create_dir(&readonly).expect("create ro dir");
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o500)).expect("chmod ro");
    let store = ProcessStateStore::new(readonly.join("process-state.json"));
    let record = ProcessStateRecord::new("sb").with_process(ProcessRecord::new(
        "fc",
        "firecracker",
        ProcessStateStatus::Stopped,
    ));
    let error = store
        .write(&record)
        .expect_err("write into read-only dir fails");
    assert!(
        matches!(error, ProcessError::StateIo { .. }),
        "error: {error:?}"
    );
    assert_eq!(store.read().expect("read absent"), None);
    let entries: Vec<_> = std::fs::read_dir(&readonly)
        .expect("read ro dir")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        entries.is_empty(),
        "failed atomic write left files: {entries:?}"
    );
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700)).expect("restore");
    store.write(&record).expect("write after chmod restore");
    assert_eq!(store.read().expect("read rebuilt"), Some(record));
    assert_leak_free(&baseline, test_root().as_path(), &[], &[]);
}

#[test]
fn error_variants_map_to_phase0_runtime_errors_and_serialize_structurally() {
    let child_exited = ProcessError::ChildExited {
        child: 42,
        status: 23,
    };
    assert_eq!(
        child_exited.to_runtime_error(),
        RuntimeError::ChildExited {
            child: 42,
            status: 23
        }
    );
    assert_eq!(
        RuntimeError::from(child_exited.clone()),
        RuntimeError::ChildExited {
            child: 42,
            status: 23
        }
    );
    let ready_timeout = ProcessError::ReadyTimeout {
        phase: "ready".into(),
        timeout_ms: 150,
    };
    assert_eq!(
        ready_timeout.to_runtime_error(),
        RuntimeError::Timeout {
            phase: "ready".into(),
            timeout_ms: 150
        }
    );
    let stop_timeout = ProcessError::StopTimeout {
        child: 7,
        timeout_ms: 500,
    };
    assert_eq!(
        stop_timeout.to_runtime_error(),
        RuntimeError::Timeout {
            phase: "stop".into(),
            timeout_ms: 500
        }
    );
    let lease_held = ProcessError::WriterLeaseHeld {
        path: "/tmp/runtime.lease".into(),
        holder: None,
    };
    match lease_held.to_runtime_error() {
        RuntimeError::WriterLeaseHeld { detail } => {
            assert!(detail.contains("/tmp/runtime.lease"), "detail: {detail}");
        }
        other => panic!("expected WriterLeaseHeld, got {other:?}"),
    }
    let pid_reused = ProcessError::PidReused {
        recorded: FcProcessIdentity {
            pid: 10,
            start_time_ticks: 20,
        },
        observed_start_time_ticks: 21,
    };
    assert!(matches!(
        pid_reused.to_runtime_error(),
        RuntimeError::InvalidRequest { .. }
    ));
    for error in [
        child_exited.clone(),
        ready_timeout.clone(),
        pid_reused.clone(),
        ProcessError::StateCorrupt {
            path: "/tmp/state.json".into(),
            reason: "bad".into(),
        },
    ] {
        let value = serde_json::to_value(&error).expect("serialize error");
        assert!(value.get("kind").and_then(|kind| kind.as_str()).is_some());
        let roundtrip: ProcessError = serde_json::from_value(value).expect("deserialize error");
        assert_eq!(roundtrip, error);
    }
}

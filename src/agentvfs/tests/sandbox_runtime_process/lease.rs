use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use agentvfs::sandbox_runtime_process::{
    read_lease_holder, ProcessError, ProcessSupervisor, ReadyPolicy, RuntimeLease,
    RUNTIME_LEASE_FILE,
};

use crate::common::{assert_leak_free, serial_guard, snapshot_process, test_root, TestDir};
use crate::helper_process_spec;

#[test]
fn runtime_lease_is_nonblocking_and_double_writer_refused() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("lease");

    let lease = RuntimeLease::acquire_in_dir(dir.path(), "writer-1").expect("acquire lease");
    assert_eq!(lease.path(), dir.join(RUNTIME_LEASE_FILE));
    assert!(lease.is_held());
    assert_eq!(lease.holder().holder, "writer-1");
    assert_eq!(lease.holder().pid, std::process::id());
    assert_ne!(lease.holder().start_time_ticks, 0);
    let mode = std::fs::metadata(lease.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "lease file mode");
    assert_eq!(
        read_lease_holder(lease.path()).expect("read metadata"),
        Some(lease.holder().clone())
    );

    let started = Instant::now();
    let error = RuntimeLease::acquire(lease.path(), "writer-2").expect_err("double writer refused");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "lease acquisition must be non-blocking, took {elapsed:?}"
    );
    match error {
        ProcessError::WriterLeaseHeld { path, holder } => {
            assert_eq!(path, lease.path().display().to_string());
            let holder = holder.expect("holder metadata reported");
            assert_eq!(holder.holder, "writer-1");
            assert_eq!(holder.pid, std::process::id());
        }
        other => panic!("expected WriterLeaseHeld, got {other:?}"),
    }
    // A refused second writer must not have altered the holder metadata.
    assert_eq!(
        read_lease_holder(lease.path()).expect("metadata after refusal"),
        Some(lease.holder().clone())
    );

    lease.release().expect("release lease");
    let lease2 = RuntimeLease::acquire_in_dir(dir.path(), "writer-2").expect("reacquire");
    assert_eq!(
        read_lease_holder(lease2.path())
            .expect("metadata")
            .unwrap()
            .holder,
        "writer-2"
    );
    drop(lease2);
    let lease3 =
        RuntimeLease::acquire_in_dir(dir.path(), "writer-3").expect("reacquire after drop");
    assert_eq!(lease3.holder().holder, "writer-3");
    drop(lease3);
    assert!(
        dir.join(RUNTIME_LEASE_FILE).exists(),
        "lease file stays as lock inode"
    );

    assert_leak_free(&baseline, test_root().as_path(), &[], &[]);
}

#[test]
fn runtime_lease_is_released_by_kernel_after_kill9_and_restart() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("lease9");
    let lease_path = dir.join(RUNTIME_LEASE_FILE);
    let marker = dir.join("helper.ready");
    let helper_log = dir.join("helper.out");

    let mut supervisor = ProcessSupervisor::new();
    let spec = helper_process_spec(&lease_path, &marker, &helper_log);
    let handle = supervisor.spawn(&spec).expect("spawn lease helper");
    let marker_probe = marker.clone();
    supervisor
        .wait_ready(
            handle,
            &ReadyPolicy::new(10_000, "helper-ready"),
            move || marker_probe.exists(),
        )
        .expect("helper acquired lease and wrote marker");
    let marker_pid: u32 = std::fs::read_to_string(&marker)
        .expect("marker")
        .trim()
        .parse()
        .expect("helper pid");
    assert_eq!(marker_pid, handle.identity.pid);
    let helper_holder = read_lease_holder(&lease_path)
        .expect("read helper holder")
        .expect("helper wrote holder metadata");
    assert_eq!(helper_holder.holder, "helper-process");
    assert_eq!(helper_holder.pid, handle.identity.pid);

    let started = Instant::now();
    let error = RuntimeLease::acquire(&lease_path, "parent").expect_err("helper holds lease");
    assert!(started.elapsed() < Duration::from_millis(200));
    match error {
        ProcessError::WriterLeaseHeld { holder, .. } => {
            assert_eq!(holder.expect("holder").holder, "helper-process");
        }
        other => panic!("expected WriterLeaseHeld, got {other:?}"),
    }

    let outcome = supervisor
        .kill(handle, 5_000)
        .expect("kill -9 lease helper");
    assert_eq!(outcome.exit.signal, Some(libc::SIGKILL));
    assert_eq!(supervisor.live_count(), 0);

    // The kernel closed the helper's lease fd on SIGKILL: restart acquires
    // immediately without any stale-lease cleanup step.
    let restarted = RuntimeLease::acquire(&lease_path, "restarted-runtime")
        .expect("lease released by kernel after kill -9");
    assert_eq!(restarted.holder().holder, "restarted-runtime");
    assert_eq!(
        read_lease_holder(&lease_path)
            .expect("metadata")
            .unwrap()
            .holder,
        "restarted-runtime"
    );
    drop(restarted);

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

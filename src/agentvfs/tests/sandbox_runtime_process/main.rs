mod common;
mod faults;
mod lease;
mod sockets;
mod state;
mod supervisor;

use std::path::Path;
use std::time::Duration;

use agentvfs::sandbox_runtime_process::{
    ProcessSpec, ProcessSupervisor, ReadyPolicy, RuntimeLease, StopPolicy,
};

/// Helper process used by the lease tests: acquires `runtime.lease` in a
/// separate OS process, writes a ready marker, then sleeps until killed with
/// SIGKILL. Ignored in normal test runs; spawned via `--exact`/`--ignored`.
#[test]
#[ignore]
fn lease_holder_helper() {
    let Ok(path) = std::env::var("AGENTVFS_PROCESS_TEST_LEASE_PATH") else {
        return;
    };
    let marker = std::env::var("AGENTVFS_PROCESS_TEST_LEASE_MARKER").expect("helper marker env");
    let lease = RuntimeLease::acquire(Path::new(&path), "helper-process")
        .expect("helper acquires runtime lease");
    std::fs::write(&marker, lease.holder().pid.to_string()).expect("helper writes marker");
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Helper process proving supervision operations create no threads. Run in
/// its own filtered test-binary process so libtest's own worker threads
/// cannot perturb the thread-count comparison.
#[test]
#[ignore]
fn thread_invariance_helper() {
    let baseline = common::snapshot_process();
    let dir = common::TestDir::new("th");
    let script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");
    let mut supervisor = ProcessSupervisor::new();
    let mut handles = Vec::new();
    for index in 0..4 {
        let ready_file = dir.join(&format!("ready-{index}"));
        let log_file = dir.join(&format!("log-{index}"));
        let spec = common::shell_spec(&script)
            .env("READY_FILE", ready_file.as_os_str())
            .stdout(common::output_spec(&log_file));
        let handle = supervisor.spawn(&spec).expect("spawn helper dummy");
        let probe = ready_file.clone();
        supervisor
            .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
                probe.exists()
            })
            .expect("ready");
        handles.push(handle);
    }
    let live = common::snapshot_process();
    assert_eq!(
        live.threads, baseline.threads,
        "spawning and supervising 4 sandboxes spawned threads"
    );
    for handle in &handles {
        supervisor
            .stop(
                *handle,
                &StopPolicy::default()
                    .with_term_grace_ms(1_000)
                    .with_kill_grace_ms(2_000),
            )
            .expect("stop helper dummy");
    }
    let after = common::snapshot_process();
    assert_eq!(
        after.threads, baseline.threads,
        "stopping/reaping sandboxes spawned threads"
    );
    let identities: Vec<_> = handles.iter().map(|handle| handle.identity).collect();
    let groups: Vec<_> = handles.iter().map(|handle| handle.identity.pid).collect();
    common::assert_leak_free(
        &baseline,
        common::test_root().as_path(),
        &identities,
        &groups,
    );
}

/// Spawn the current test binary as the lease holder helper.
pub fn helper_process_spec(lease_path: &Path, marker: &Path, out: &Path) -> ProcessSpec {
    let exe = std::env::current_exe().expect("current test executable");
    ProcessSpec::new(exe)
        .args(["--exact", "lease_holder_helper", "--ignored", "--nocapture"])
        .env("AGENTVFS_PROCESS_TEST_LEASE_PATH", lease_path)
        .env("AGENTVFS_PROCESS_TEST_LEASE_MARKER", marker)
        .stdout(agentvfs::sandbox_runtime_process::StdioSpec::File(
            out.to_path_buf(),
        ))
}

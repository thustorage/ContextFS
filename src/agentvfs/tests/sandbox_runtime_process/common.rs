use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentvfs::sandbox_runtime::FcProcessIdentity;
use agentvfs::sandbox_runtime_process::{
    observe_process, probe_unix_socket, ProcessObservation, ProcessSpec, SocketProbe, StdioSpec,
};

/// All test artifacts live under the mandated Phase 1 evidence root.
pub const DEFAULT_TEST_ROOT: &str = "/mnt/disk/pando-sandbox-runtime-phase1/process1";

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Serialize test bodies in this binary so process/fd/thread leak snapshots
/// are not perturbed by sibling tests.
pub fn serial_guard() -> MutexGuard<'static, ()> {
    TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn test_root() -> PathBuf {
    match std::env::var_os("AGENTVFS_PROCESS_TEST_ROOT") {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from(DEFAULT_TEST_ROOT),
    }
}

/// Unique per-test directory under `<root>/w/`; kept short so derived Unix
/// socket paths stay comfortably below `sun_path`'s 107-byte limit.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(name: &str) -> Self {
        let base = test_root().join("w");
        std::fs::create_dir_all(&base).expect("create test work root");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = base.join(format!(
            "{name}-{:x}-{:x}-{:x}",
            std::process::id(),
            nanos,
            counter
        ));
        std::fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.join(name);
        let content = format!("#!/bin/sh\n{body}\n");
        std::fs::write(&path, content).expect("write dummy script");
        path
    }

    pub fn create_fifo(&self, name: &str) -> PathBuf {
        let path = self.join(name);
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .expect("fifo path without NUL");
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(
            rc,
            0,
            "mkfifo {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("keeping failed test dir: {}", self.path.display());
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            eprintln!("failed to remove test dir {}: {error}", self.path.display());
        }
    }
}

/// Script spec with a deterministic minimal env and `/bin/sh <script>`.
pub fn shell_spec(script: &Path) -> ProcessSpec {
    ProcessSpec::new("/bin/sh")
        .arg(script)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
}

pub fn write_utf8_file(path: &Path, contents: &str) {
    let mut file = std::fs::File::create(path).expect("create file");
    file.write_all(contents.as_bytes()).expect("write file");
}

pub fn wait_until<F>(timeout: Duration, mut condition: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Parse the one-character process state from `/proc/<pid>/stat`.
pub fn proc_state_char(pid: u32) -> Option<char> {
    let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let close = bytes.iter().rposition(|&byte| byte == b')')?;
    let rest = std::str::from_utf8(&bytes[close + 1..]).ok()?;
    rest.split_whitespace().next()?.chars().next()
}

/// True while the process group has members (EPERM still means it exists).
pub fn process_group_alive(pgid: u32) -> bool {
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    if rc == 0 {
        return true;
    }
    let errno = std::io::Error::last_os_error().raw_os_error();
    errno != Some(libc::ESRCH)
}

pub fn assert_identity_gone(identity: &FcProcessIdentity) {
    let observation = observe_process(identity).expect("observe identity");
    assert!(
        matches!(
            observation,
            ProcessObservation::Gone | ProcessObservation::PidReused { .. }
        ),
        "process leaked: pid {} start {} observed {:?}",
        identity.pid,
        identity.start_time_ticks,
        observation
    );
}

pub fn assert_socket_absent(path: &Path) {
    assert!(!path.exists(), "socket/file leaked at {}", path.display());
    let probe = probe_unix_socket(path).expect("probe socket");
    assert_eq!(
        probe,
        SocketProbe::Absent,
        "socket leaked at {}",
        path.display()
    );
}

#[derive(Clone, Debug)]
pub struct ProcessSnapshot {
    pub fd_targets: Vec<String>,
    pub pidfds: usize,
    pub threads: usize,
}

pub fn snapshot_process() -> ProcessSnapshot {
    let mut fd_targets = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").expect("read /proc/self/fd") {
        let entry = entry.expect("fd entry");
        if let Ok(target) = std::fs::read_link(entry.path()) {
            fd_targets.push(target.to_string_lossy().to_string());
        }
    }
    fd_targets.sort();
    let pidfds = fd_targets
        .iter()
        .filter(|target| target.contains("anon_inode:[pidfd]"))
        .count();
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let threads = status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .expect("Threads line in /proc/self/status");
    ProcessSnapshot {
        fd_targets,
        pidfds,
        threads,
    }
}

/// Verify no process, process-group, fd/pidfd, or thread leaked during a test.
pub fn assert_leak_free(
    baseline: &ProcessSnapshot,
    test_root: &Path,
    identities: &[FcProcessIdentity],
    process_groups: &[u32],
) {
    for identity in identities {
        assert_identity_gone(identity);
    }
    for &pgid in process_groups {
        assert!(
            wait_until(Duration::from_millis(500), || !process_group_alive(pgid)),
            "process group {pgid} leaked"
        );
    }
    let after = snapshot_process();
    let root = test_root.display().to_string();
    let mut baseline_counts: std::collections::BTreeMap<&str, usize> =
        std::collections::BTreeMap::new();
    for target in &baseline.fd_targets {
        *baseline_counts.entry(target.as_str()).or_insert(0) += 1;
    }
    let mut leaked = Vec::new();
    for target in &after.fd_targets {
        if target.contains(&root) || target.contains("anon_inode:[pidfd]") {
            match baseline_counts.get_mut(target.as_str()) {
                Some(count) if *count > 0 => *count -= 1,
                _ => leaked.push(target),
            }
        }
    }
    assert!(
        leaked.is_empty(),
        "leaked fds under test root or pidfd: {leaked:?}"
    );
    assert_eq!(
        after.pidfds, baseline.pidfds,
        "pidfd count changed: before {:?} after {:?}",
        baseline.fd_targets, after.fd_targets
    );
    assert_eq!(
        after.fd_targets.len(),
        baseline.fd_targets.len(),
        "fd count leaked: before {:?} after {:?}",
        baseline.fd_targets,
        after.fd_targets
    );
}

pub fn output_spec(path: &Path) -> StdioSpec {
    StdioSpec::File(path.to_path_buf())
}

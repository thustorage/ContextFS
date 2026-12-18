//! Phase 3 pure-FC warm pool tests: real Firecracker pre-boot slots,
//! one-shot ownership transfer, exact shape matching, concurrent claims,
//! slot death pruning, restart/orphan recovery and bounded failure cleanup.
//!
//! All artifacts live under `/mnt/disk/pando-sandbox-runtime-phase3/pool3`
//! with short SUN_LEN-safe socket directories under `/mnt/disk/p3t/<hash>`
//! (overridable via `AGENTVFS_POOL3_ROOT` / `AGENTVFS_POOL_SHORT_ROOT`).

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Barrier, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    ensure_fifo, open_fifo_nonblocking, unix_http_request,
};
use agentvfs::sandbox_runtime::{FirecrackerSettings, MAX_UNIX_SOCKET_PATH_BYTES};
use agentvfs::sandbox_runtime_pool::{
    FcWarmPool, WarmPoolConfig, WarmPoolError, WarmPoolShape, MAX_WARM_POOL_CAPACITY,
};
use agentvfs::sandbox_runtime_process::{
    observe_process, process_identity, short_socket_path, ProcessError, ProcessIdentity,
    ProcessObservation, ProcessRecord, ProcessStateRecord, ProcessStateStatus, ProcessStateStore,
    StopPolicy,
};
use serde_json::{json, Value};

const DEFAULT_POOL3_ROOT: &str = "/mnt/disk/pando-sandbox-runtime-phase3/pool3";
const DEFAULT_SHORT_ROOT: &str = "/mnt/disk/p3t";
const DEFAULT_FC_BIN: &str =
    "/home/zzh/agentvfs-public/thirdparty/firecracker/build/cargo_target/release/firecracker";
const FORBIDDEN_STATE_KEYS: &[&str] = &[
    "store",
    "branch",
    "nydusd",
    "memserve",
    "memsnap",
    "serve",
    "writer_lock",
    "manifest",
    "refs",
    "kernel_image",
    "initrd",
    "boot_args",
    "vcpu_count",
    "mem_size_mib",
    "boot_source",
    "machine_config",
];

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn serial_guard() -> MutexGuard<'static, ()> {
    TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn pool3_root() -> PathBuf {
    std::env::var_os("AGENTVFS_POOL3_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_POOL3_ROOT))
}

fn short_root() -> PathBuf {
    std::env::var_os("AGENTVFS_POOL_SHORT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SHORT_ROOT))
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct TestArea {
    dir: PathBuf,
    socket_dir: PathBuf,
    transcript: File,
}

impl TestArea {
    fn new(name: &str) -> Self {
        let dir = pool3_root().join(name);
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir).expect("create test area");
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst) as u32;
        let hash =
            std::process::id().wrapping_mul(0x9e37_79b9) ^ counter.wrapping_mul(0x85eb_ca6b);
        let socket_dir = short_root().join(format!("{hash:08x}"));
        if socket_dir.exists() {
            let _ = fs::remove_dir_all(&socket_dir);
        }
        fs::create_dir_all(&socket_dir).expect("create short socket dir");
        fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod short socket dir");
        let transcript = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("transcript.log"))
            .expect("open transcript");
        Self {
            dir,
            socket_dir,
            transcript,
        }
    }

    fn log(&mut self, line: impl AsRef<str>) {
        writeln!(self.transcript, "{}", line.as_ref()).expect("write transcript");
        self.transcript.flush().expect("flush transcript");
    }

    fn write_evidence(&mut self, name: &str, value: &Value) {
        fs::write(
            self.dir.join(name),
            serde_json::to_vec_pretty(value).expect("serialize evidence"),
        )
        .expect("write evidence");
    }

    fn kernel(&self) -> PathBuf {
        let path = self.dir.join("kernel.img");
        if !path.exists() {
            fs::write(&path, b"shape-metadata-only-kernel").expect("write dummy kernel");
        }
        path
    }

    fn shape(
        &self,
        env: &RealEnv,
        vcpu: u8,
        mem_mib: u64,
        boot_args: &str,
    ) -> WarmPoolShape {
        shape_for_binary(&env.firecracker, &self.kernel(), vcpu, mem_mib, boot_args)
    }

    fn pool_config(&self, pool_id: &str, capacity: usize) -> WarmPoolConfig {
        WarmPoolConfig::new(
            pool_id,
            self.dir.join("pool"),
            self.socket_dir.clone(),
            capacity,
        )
        .with_timeouts(15_000, 10, 500, 2_000)
    }
}

impl Drop for TestArea {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.socket_dir);
    }
}

struct RealEnv {
    firecracker: PathBuf,
}

fn real_env(area: &mut TestArea) -> Option<RealEnv> {
    let require = std::env::var("AGENTVFS_FC_REQUIRE_REAL").as_deref() == Ok("1");
    let mut missing = Vec::new();
    let firecracker = std::env::var_os("AGENTVFS_FC_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_FC_BIN));
    if !firecracker.is_file() {
        missing.push(format!(
            "firecracker binary missing: {}",
            firecracker.display()
        ));
    }
    if OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        missing.push("/dev/kvm missing or not read/write".to_string());
    }
    if !missing.is_empty() {
        let message = format!("SKIP_REAL_FC: {}", missing.join("; "));
        area.log(&message);
        if require {
            panic!("{message}");
        }
        eprintln!("{message}");
        return None;
    }
    area.log(format!("firecracker={}", firecracker.display()));
    Some(RealEnv { firecracker })
}

fn shape_for_binary(
    binary: &Path,
    kernel: &Path,
    vcpu: u8,
    mem_mib: u64,
    boot_args: &str,
) -> WarmPoolShape {
    let settings = FirecrackerSettings {
        binary: binary.to_path_buf(),
        kernel_image: kernel.to_path_buf(),
        initrd: None,
        vcpu_count: vcpu,
        mem_size_mib: mem_mib,
        boot_args: Some(boot_args.to_string()),
    };
    WarmPoolShape::from_firecracker(&settings)
}

fn fake_fc_script(area: &TestArea, name: &str, body: &str) -> PathBuf {
    let path = area.dir.join(name);
    fs::write(&path, body).expect("write fake firecracker script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

fn is_socket_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

fn socket_live(path: &Path) -> bool {
    match unix_http_request(path, "GET", "/version", None, 1_000) {
        Ok(response) => {
            response.status == 200 && response.body.contains("firecracker_version")
        }
        Err(_) => false,
    }
}

fn fd_count() -> usize {
    fs::read_dir("/proc/self/fd")
        .map(|entries| entries.count())
        .unwrap_or(0)
}

fn fd_targets_under(prefixes: &[&Path]) -> Vec<String> {
    let mut leaked = Vec::new();
    let Ok(entries) = fs::read_dir("/proc/self/fd") else {
        return leaked;
    };
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if prefixes.iter().any(|prefix| target.starts_with(prefix)) {
            leaked.push(target.to_string_lossy().into_owned());
        }
    }
    leaked
}

fn processes_mentioning(prefix: &Path) -> Vec<u32> {
    let self_pid = std::process::id();
    let needle = prefix.as_os_str().as_encoded_bytes().to_vec();
    let mut pids = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if !needle.is_empty() && cmdline.windows(needle.len()).any(|window| window == needle) {
            pids.push(pid);
        }
    }
    pids
}

fn processes_with_cwd_under(prefix: &Path) -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(cwd) = fs::read_link(format!("/proc/{pid}/cwd")) else {
            continue;
        };
        if cwd.starts_with(prefix) {
            pids.push(pid);
        }
    }
    pids
}

fn child_pids_of_self() -> Vec<u32> {
    let self_pid = std::process::id();
    let mut pids = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        if fields.len() >= 2 && fields[1].parse::<u32>().ok() == Some(self_pid) {
            pids.push(pid);
        }
    }
    pids
}

fn sockets_under(dir: &Path) -> Vec<PathBuf> {
    let mut sockets = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return sockets;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_socket() {
            sockets.push(path);
        } else if metadata.is_dir() {
            sockets.extend(sockets_under(&path));
        }
    }
    sockets
}

fn dir_entry_names(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .expect("read dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn state_snapshot(root_dir: &Path) -> Value {
    let path = root_dir.join("process-state.json");
    serde_json::from_slice(&fs::read(path).expect("read process-state.json"))
        .expect("parse process-state.json")
}

fn state_processes(state: &Value) -> &[Value] {
    state
        .get("processes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn collect_keys(value: &Value, keys: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                keys.insert(key.clone());
                collect_keys(child, keys);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_keys(item, keys);
            }
        }
        _ => {}
    }
}

fn cleanup_claimed(mut slot: agentvfs::sandbox_runtime_pool::ClaimedFcSlot) {
    let slot_dir = slot.slot_dir().to_path_buf();
    let identity = slot.identity();
    let outcome = slot
        .stop(
            &StopPolicy::default()
                .with_term_grace_ms(300)
                .with_kill_grace_ms(2_000),
        )
        .expect("stop claimed slot");
    assert!(!outcome.already_exited || outcome.exit.exited || outcome.exit.signal.is_some());
    slot.cleanup_runtime_files().expect("cleanup slot files");
    assert!(
        matches!(
            observe_process(&identity).expect("observe claimed identity"),
            ProcessObservation::Gone
        ),
        "claimed slot process should be gone after stop"
    );
    if slot_dir.exists() {
        fs::remove_dir_all(&slot_dir).expect("remove claimed slot dir");
    }
}

fn complete_and_cleanup(
    pool: &FcWarmPool,
    slot: agentvfs::sandbox_runtime_pool::ClaimedFcSlot,
) {
    slot.complete_handoff(pool).expect("complete claim handoff");
    cleanup_claimed(slot);
}

fn assert_no_leaks(area: &TestArea, baseline_fds: usize, root_dir: &Path, pool_id: &str) {
    let mentioning_root = processes_mentioning(root_dir);
    let mentioning_sockets = processes_mentioning(&area.socket_dir);
    let cwd_under_root = processes_with_cwd_under(root_dir);
    let children = child_pids_of_self();
    assert!(
        mentioning_root.is_empty(),
        "processes mention {root_dir:?}: {mentioning_root:?}"
    );
    assert!(
        mentioning_sockets.is_empty(),
        "processes mention {:?}: {mentioning_sockets:?}",
        area.socket_dir
    );
    assert!(
        cwd_under_root.is_empty(),
        "processes have cwd under {root_dir:?}: {cwd_under_root:?}"
    );
    assert!(children.is_empty(), "child processes leaked: {children:?}");
    let leaked_fds = fd_targets_under(&[root_dir, &area.socket_dir]);
    assert!(leaked_fds.is_empty(), "fds leaked under test dirs: {leaked_fds:?}");
    let sockets = sockets_under(&area.socket_dir);
    assert!(sockets.is_empty(), "sockets leaked: {sockets:?}");
    if let Ok(entries) = fs::read_dir(root_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("slot-"),
                "slot directory leaked: {name} (pool {pool_id})"
            );
        }
    }
    if let Ok(Some(record)) = ProcessStateStore::in_dir(root_dir).read() {
        assert!(
            record.processes.is_empty(),
            "process-state leaked slots: {:?}",
            record.processes
        );
    }
    assert_eq!(
        fd_count(),
        baseline_fds,
        "file descriptor count changed after cleanup"
    );
}

fn pool_state_extra(slot_id: u64, slot_dir: &Path) -> Value {
    json!({
        "format": 1,
        "slot_id": slot_id,
        "slot_dir": slot_dir,
        "fifo": slot_dir.join("fifo"),
        "guest_log": slot_dir.join("guest.log"),
        "fc_log": slot_dir.join("fc.log"),
    })
}

fn spawn_raw_firecracker(
    env: &RealEnv,
    slot_dir: &Path,
    api_socket: &Path,
    fc_id: &str,
) -> Child {
    fs::create_dir_all(slot_dir).expect("create raw slot dir");
    fs::set_permissions(slot_dir, fs::Permissions::from_mode(0o700)).expect("chmod raw slot dir");
    let fifo_path = slot_dir.join("fifo");
    ensure_fifo(&fifo_path).expect("ensure raw fifo");
    let fifo = open_fifo_nonblocking(&fifo_path).expect("open raw fifo");
    let guest_log = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(slot_dir.join("guest.log"))
        .expect("open raw guest log");
    let fc_log = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(slot_dir.join("fc.log"))
        .expect("open raw fc log");
    let mut command = Command::new(&env.firecracker);
    command
        .arg("--api-sock")
        .arg(api_socket)
        .arg("--id")
        .arg(fc_id)
        .current_dir(slot_dir)
        .stdin(Stdio::from(fifo))
        .stdout(Stdio::from(guest_log))
        .stderr(Stdio::from(fc_log))
        .env_remove("AGENTVFS_MEMSERVE_SOCK");
    command.process_group(0);
    command.spawn().expect("spawn raw firecracker")
}

fn find_live_descendant(pgid: u32) -> Option<ProcessIdentity> {
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == pgid {
            continue;
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        if fields.len() < 20 {
            continue;
        }
        let state = fields[0].chars().next().unwrap_or('X');
        let Ok(pgrp) = fields[2].parse::<u32>() else {
            continue;
        };
        let Ok(start_time_ticks) = fields[19].parse::<u64>() else {
            continue;
        };
        if pgrp == pgid && !matches!(state, 'Z' | 'X' | 'x') && start_time_ticks > 0 {
            return Some(ProcessIdentity {
                pid,
                start_time_ticks,
            });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn config_shape_validation_and_short_socket_paths() {
    let _guard = serial_guard();
    let area = TestArea::new("validation");
    let kernel = area.kernel();

    let settings = FirecrackerSettings {
        binary: PathBuf::from(DEFAULT_FC_BIN),
        kernel_image: kernel.clone(),
        initrd: None,
        vcpu_count: 2,
        mem_size_mib: 512,
        boot_args: None,
    };
    let shape = WarmPoolShape::from_firecracker(&settings);
    shape.validate().expect("default shape validates");
    assert_eq!(shape.boot_args, "console=ttyS0 reboot=k panic=1 pci=off");
    for (label, mutated) in [
        ("binary", {
            let mut s = shape.clone();
            s.firecracker_binary = PathBuf::from("relative/firecracker");
            s
        }),
        ("kernel", {
            let mut s = shape.clone();
            s.kernel_image = PathBuf::from("");
            s
        }),
        ("initrd", {
            let mut s = shape.clone();
            s.initrd = Some(PathBuf::from("relative-initrd"));
            s
        }),
        ("vcpu", {
            let mut s = shape.clone();
            s.vcpu_count = 0;
            s
        }),
        ("mem", {
            let mut s = shape.clone();
            s.mem_size_mib = 0;
            s
        }),
        ("boot_args_empty", {
            let mut s = shape.clone();
            s.boot_args = String::new();
            s
        }),
        ("boot_args_nul", {
            let mut s = shape.clone();
            s.boot_args = "a\0b".into();
            s
        }),
    ] {
        assert!(
            matches!(mutated.validate(), Err(WarmPoolError::InvalidShape { .. })),
            "{label} should be rejected"
        );
        assert_ne!(mutated, shape, "{label} shape must differ from base");
    }

    let valid = area.pool_config("pool3", 2);
    valid.validate().expect("valid config");
    let mut cases = Vec::new();
    for (label, mutate) in [
        (
            "empty_pool_id",
            Box::new(|c: &mut WarmPoolConfig| c.pool_id = String::new())
                as Box<dyn Fn(&mut WarmPoolConfig)>,
        ),
        (
            "bad_pool_id_underscore",
            Box::new(|c: &mut WarmPoolConfig| c.pool_id = "bad_id".into()),
        ),
        (
            "bad_pool_id_slash",
            Box::new(|c: &mut WarmPoolConfig| c.pool_id = "bad/id".into()),
        ),
        (
            "long_pool_id",
            Box::new(|c: &mut WarmPoolConfig| c.pool_id = "a".repeat(33)),
        ),
        (
            "capacity_zero",
            Box::new(|c: &mut WarmPoolConfig| c.capacity = 0),
        ),
        (
            "capacity_over_max",
            Box::new(|c: &mut WarmPoolConfig| c.capacity = MAX_WARM_POOL_CAPACITY + 1),
        ),
        (
            "relative_root",
            Box::new(|c: &mut WarmPoolConfig| c.root_dir = PathBuf::from("relative/pool")),
        ),
        (
            "relative_socket_dir",
            Box::new(|c: &mut WarmPoolConfig| c.socket_dir = PathBuf::from("relative/sock")),
        ),
        (
            "too_long_socket_dir",
            Box::new(|c: &mut WarmPoolConfig| {
                c.socket_dir = PathBuf::from(format!(
                    "/{}",
                    "s".repeat(MAX_UNIX_SOCKET_PATH_BYTES + 1)
                ))
            }),
        ),
        (
            "zero_ready_timeout",
            Box::new(|c: &mut WarmPoolConfig| c.ready_timeout_ms = 0),
        ),
        (
            "zero_poll_interval",
            Box::new(|c: &mut WarmPoolConfig| c.poll_interval_ms = 0),
        ),
        (
            "zero_term_grace",
            Box::new(|c: &mut WarmPoolConfig| c.term_grace_ms = 0),
        ),
        (
            "zero_kill_grace",
            Box::new(|c: &mut WarmPoolConfig| c.kill_grace_ms = 0),
        ),
    ] {
        let mut config = valid.clone();
        mutate(&mut config);
        cases.push((label, config));
    }
    for (label, config) in cases {
        assert!(
            matches!(
                config.validate(),
                Err(WarmPoolError::InvalidConfig { .. })
            ),
            "{label} should be invalid: {config:?}"
        );
    }

    let long_name = "wf-pool3-18446744073709551615.sock";
    let derived = short_socket_path(&area.socket_dir, long_name).expect("short socket leaf");
    assert!(
        derived.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES,
        "derived socket path must be SUN_LEN-safe"
    );

    let pool = FcWarmPool::open(valid.clone()).expect("open empty pool");
    assert_eq!(pool.status().next_slot_seq, 1);
    assert_eq!(pool.initial_recovery().records_recovered, 0);
    let report = pool.close().expect("close empty pool");
    assert!(!report.already_closed);
    assert_eq!(report.slots_closed, 0);
    assert!(pool.status().closed);
    assert!(matches!(pool.claim(&shape), Err(WarmPoolError::Closed)));
    assert!(matches!(
        pool.replenish(&shape, 1),
        Err(WarmPoolError::Closed)
    ));
    assert!(state_processes(&state_snapshot(&valid.root_dir)).is_empty());
}

#[test]
fn real_warm_ready_claim_ownership_and_one_shot_ids() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-ready-claim");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=01");
    let config = area.pool_config("pool3", 2);
    let root_dir = config.root_dir.clone();

    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    let started = Instant::now();
    let replenished = pool.replenish(&shape, 1).expect("replenish warm slot");
    let replenish_ms = started.elapsed().as_millis();
    assert_eq!(replenished.spawned, 1);
    assert_eq!(replenished.live, 1);
    assert_eq!(replenished.total_live, 1);
    assert_eq!(replenished.capacity, 2);
    let idempotent = pool.replenish(&shape, 1).expect("idempotent replenish");
    assert_eq!(idempotent.spawned, 0);
    assert_eq!(idempotent.live, 1);
    area.log(format!(
        "replenished slot ready in {replenish_ms}ms"
    ));

    let status = pool.status();
    assert_eq!(status.slots.len(), 1);
    assert_eq!(status.warming, 0);
    assert_eq!(status.next_slot_seq, 2);
    let slot = status.slots[0].clone();
    assert_eq!(slot.slot_id, 1);
    assert_eq!(slot.shape, shape);
    assert!(slot.identity.is_valid());
    assert_eq!(slot.api_socket, short_socket_path(&area.socket_dir, "wf-pool3-1.sock").unwrap());
    assert!(slot.api_socket.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES);
    assert!(is_socket_file(&slot.api_socket));
    assert!(socket_live(&slot.api_socket));
    assert_eq!(
        observe_process(&slot.identity).expect("observe warm slot"),
        ProcessObservation::Running {
            identity: slot.identity
        }
    );

    // Pre-boot slot: only fifo + logs in the slot dir, no boot/device config
    // files and no store/nydusd/serve state.
    assert_eq!(
        dir_entry_names(&slot.slot_dir),
        vec!["fc.log", "fifo", "guest.log"]
    );
    let guest_log_text = fs::read_to_string(&slot.guest_log).expect("read guest log");
    assert!(
        !guest_log_text.contains("FC1_GUEST_READY")
            && !guest_log_text.contains("Linux version")
            && !guest_log_text.contains("ASRUN_BOOT"),
        "pre-boot slot must not have booted a guest: {guest_log_text:?}"
    );
    assert!(fs::metadata(&slot.fifo_path)
        .expect("fifo")
        .file_type()
        .is_fifo());
    let cmdline = fs::read(format!("/proc/{}/cmdline", slot.identity.pid)).expect("read cmdline");
    let args: Vec<String> = cmdline
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            env.firecracker.to_string_lossy().into_owned(),
            "--api-sock".to_string(),
            slot.api_socket.to_string_lossy().into_owned(),
            "--id".to_string(),
            "avfs-pool3-1".to_string(),
        ],
        "pre-boot FC must receive only --api-sock/--id (no boot config argv)"
    );
    let cwd = fs::read_link(format!("/proc/{}/cwd", slot.identity.pid)).expect("read cwd");
    assert_eq!(cwd, slot.slot_dir);
    let environ = fs::read(format!("/proc/{}/environ", slot.identity.pid)).expect("read environ");
    assert!(
        !environ
            .windows("AGENTVFS_MEMSERVE_SOCK".len())
            .any(|window| window == b"AGENTVFS_MEMSERVE_SOCK"),
        "warm slot must not inherit memserve env"
    );

    let state = state_snapshot(&root_dir);
    let processes = state_processes(&state);
    assert_eq!(processes.len(), 1);
    assert_eq!(processes[0]["key"], "slot-1");
    assert_eq!(processes[0]["role"], "firecracker-warm");
    assert_eq!(processes[0]["status"], "running");
    assert_eq!(processes[0]["socket"], slot.api_socket.to_string_lossy().as_ref());
    assert_eq!(state["cache"]["pool_id"], "pool3");
    assert_eq!(state["cache"]["next_slot_seq"], 2);
    let mut state_keys = BTreeSet::new();
    collect_keys(&state, &mut state_keys);
    for forbidden in FORBIDDEN_STATE_KEYS {
        assert!(
            !state_keys.contains(*forbidden),
            "pool state must not contain {forbidden:?}: {state_keys:?}"
        );
    }

    let claimed = pool.claim(&shape).expect("claim warm slot");
    assert_eq!(claimed.slot_id(), 1);
    assert_eq!(claimed.identity(), slot.identity);
    assert_eq!(claimed.shape(), &shape);
    assert_eq!(claimed.api_socket(), slot.api_socket.as_path());
    assert_eq!(claimed.slot_dir(), slot.slot_dir.as_path());
    assert!(claimed.fifo_file().is_some());
    assert_eq!(pool.status().slots.len(), 0);
    assert_eq!(pool.pending_claims(), 1);
    let retained = state_snapshot(&root_dir);
    let retained_processes = state_processes(&retained);
    assert_eq!(
        retained_processes.len(),
        1,
        "claimed slot record must stay retained until explicit handoff completion"
    );
    assert_eq!(retained_processes[0]["key"], "slot-1");
    assert_eq!(retained_processes[0]["role"], "firecracker-warm");
    assert_eq!(
        retained_processes[0]["identity"]["pid"],
        slot.identity.pid
    );

    let mut claimed = claimed;
    claimed
        .complete_handoff(&pool)
        .expect("complete claim handoff after active record");
    assert_eq!(pool.pending_claims(), 0);
    assert!(
        state_processes(&state_snapshot(&root_dir)).is_empty(),
        "completed handoff must remove the retained pool record"
    );
    let closed = pool.close().expect("close pool with claimed slot");
    assert_eq!(closed.slots_closed, 0);
    // Ownership transferred: closing the pool must not kill the claimed FC.
    claimed.ensure_alive().expect("claimed slot survives pool close");
    assert!(socket_live(claimed.api_socket()));
    let claimed_identity = claimed.identity();
    cleanup_claimed(claimed);
    assert!(matches!(
        observe_process(&claimed_identity).expect("observe"),
        ProcessObservation::Gone
    ));
    assert!(!slot.api_socket.exists());
    assert!(!slot.fifo_path.exists());
    assert!(!slot.slot_dir.exists());

    let reopened = FcWarmPool::open(config.clone()).expect("reopen pool");
    assert_eq!(reopened.initial_recovery().next_slot_seq, 2);
    let next = reopened.replenish(&shape, 1).expect("replenish new slot");
    assert_eq!(next.spawned, 1);
    let status = reopened.status();
    assert_eq!(status.slots.len(), 1);
    assert_eq!(status.slots[0].slot_id, 2, "slot ids must never be reused");
    let claimed2 = reopened.claim(&shape).expect("claim slot 2");
    assert_eq!(claimed2.slot_id(), 2);
    claimed2
        .complete_handoff(&reopened)
        .expect("complete reopened claim handoff");
    cleanup_claimed(claimed2);
    reopened.close().expect("close reopened pool");
    drop(pool);
    drop(reopened);

    area.write_evidence(
        "evidence.json",
        &json!({
            "replenish_ms": replenish_ms,
            "slot_identity": format!("{}:{}", slot.identity.pid, slot.identity.start_time_ticks),
            "slot_id_first": 1,
            "slot_id_reopened": 2,
            "forbidden_state_keys": FORBIDDEN_STATE_KEYS,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn real_wrong_shape_backpressure_and_exhaustion_are_explicit() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-wrong-shape");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape_a = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let mut shape_b = shape_a.clone();
    shape_b.mem_size_mib += 128;
    let mut variants = Vec::new();
    for (label, mutate) in [
        ("vcpu", Box::new(|s: &mut WarmPoolShape| s.vcpu_count = s.vcpu_count.saturating_add(1)) as Box<dyn Fn(&mut WarmPoolShape)>),
        ("mem", Box::new(|s: &mut WarmPoolShape| s.mem_size_mib += 1)),
        ("kernel", Box::new(|s: &mut WarmPoolShape| s.kernel_image = s.kernel_image.with_file_name("other-kernel"))),
        ("boot_args", Box::new(|s: &mut WarmPoolShape| s.boot_args.push_str(" extra=1"))),
        ("binary", Box::new(|s: &mut WarmPoolShape| s.firecracker_binary = s.firecracker_binary.with_file_name("other-fc"))),
        ("initrd", Box::new(|s: &mut WarmPoolShape| s.initrd = Some(s.kernel_image.with_file_name("initrd.img")))),
    ] {
        let mut shape = shape_a.clone();
        mutate(&mut shape);
        assert_ne!(shape, shape_a, "{label} variant must differ");
        variants.push((label, shape));
    }

    let config = area.pool_config("pool3", 2);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    let report = pool.replenish(&shape_a, 2).expect("replenish two slots");
    assert_eq!(report.spawned, 2);
    assert_eq!(report.live, 2);
    let identities_before: Vec<ProcessIdentity> = pool
        .status()
        .slots
        .iter()
        .map(|slot| slot.identity)
        .collect();

    let idempotent = pool.replenish(&shape_a, 2).expect("idempotent");
    assert_eq!(idempotent.spawned, 0);
    assert_eq!(idempotent.live, 2);
    assert!(matches!(
        pool.replenish(&shape_a, 3),
        Err(WarmPoolError::Backpressure {
            target: 3,
            capacity: 2,
            live: 2,
            ..
        })
    ));
    assert!(matches!(
        pool.replenish(&shape_b, 1),
        Err(WarmPoolError::Backpressure {
            target: 1,
            capacity: 2,
            live: 2,
            ..
        })
    ));

    for (label, shape) in &variants {
        let error = pool.claim(shape).expect_err("wrong shape must not claim");
        match error {
            WarmPoolError::WrongShape {
                requested,
                available,
            } => {
                assert_eq!(&*requested, shape, "{label}");
                assert_eq!(available, vec![shape_a.clone()], "{label}");
            }
            other => panic!("{label}: expected WrongShape, got {other:?}"),
        }
        let status = pool.status();
        assert_eq!(status.slots.len(), 2, "{label} consumed a slot");
        assert_eq!(
            status
                .slots
                .iter()
                .map(|slot| slot.identity)
                .collect::<Vec<_>>(),
            identities_before,
            "{label} mutated live slots"
        );
    }

    let slot1 = pool.claim(&shape_a).expect("claim first");
    let slot2 = pool.claim(&shape_a).expect("claim second");
    assert_eq!(slot1.slot_id(), 1);
    assert_eq!(slot2.slot_id(), 2);
    assert_eq!(
        pool.claim(&shape_a).unwrap_err(),
        WarmPoolError::Exhausted {
            shape: Box::new(shape_a.clone()),
            capacity: 2,
            live: 0,
        }
    );
    assert!(matches!(
        pool.claim(&shape_b),
        Err(WarmPoolError::Exhausted { .. })
    ));
    assert_eq!(pool.pending_claims(), 2);
    assert_eq!(state_processes(&state_snapshot(&root_dir)).len(), 2);
    complete_and_cleanup(&pool, slot1);
    complete_and_cleanup(&pool, slot2);
    assert_eq!(pool.pending_claims(), 0);
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());

    let refill_b = pool.replenish(&shape_b, 1).expect("replenish shape B");
    assert_eq!(refill_b.spawned, 1);
    let wrong = pool.claim(&shape_a).unwrap_err();
    assert!(matches!(
        wrong,
        WarmPoolError::WrongShape { available, .. } if available == vec![shape_b.clone()]
    ));
    let slot_b = pool.claim(&shape_b).expect("claim shape B");
    assert_eq!(slot_b.slot_id(), 3);
    complete_and_cleanup(&pool, slot_b);
    pool.close().expect("close pool");

    area.write_evidence(
        "evidence.json",
        &json!({
            "shape_variants": variants.iter().map(|(label, _)| *label).collect::<Vec<_>>(),
            "backpressure_target_3": true,
            "wrong_shape_claims": variants.len(),
            "exhausted_after_two_claims": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn real_slot_death_is_pruned_and_never_claimed() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-slot-death");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let config = area.pool_config("pool3", 2);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    pool.replenish(&shape, 2).expect("replenish two slots");
    let status = pool.status();
    let slot1 = status.slots.iter().find(|s| s.slot_id == 1).unwrap().clone();
    let slot2 = status.slots.iter().find(|s| s.slot_id == 2).unwrap().clone();

    // SAFETY: pid belongs to our warm slot identity.
    let rc = unsafe { libc::kill(slot1.identity.pid as libc::pid_t, libc::SIGKILL) };
    assert_eq!(rc, 0, "SIGKILL warm slot 1");
    assert!(wait_until(Duration::from_secs(5), || {
        !matches!(
            observe_process(&slot1.identity).expect("observe slot 1"),
            ProcessObservation::Running { .. }
        )
    }));

    let pruned = pool.prune().expect("prune dead slot");
    assert_eq!(pruned.removed.len(), 1);
    assert_eq!(pruned.removed[0].slot_id, 1);
    assert_eq!(pruned.removed[0].identity, slot1.identity);
    assert!(!slot1.slot_dir.exists());
    assert!(!slot1.api_socket.exists());
    let status = pool.status();
    assert_eq!(status.slots.len(), 1);
    assert_eq!(status.slots[0].slot_id, 2);
    let state = state_snapshot(&root_dir);
    let recorded = state_processes(&state);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["key"], "slot-2");

    let claimed = pool.claim(&shape).expect("claim surviving slot");
    assert_eq!(claimed.slot_id(), 2);
    assert_eq!(claimed.identity(), slot2.identity);
    assert_eq!(pool.pending_claims(), 1);
    complete_and_cleanup(&pool, claimed);
    assert!(matches!(
        pool.claim(&shape),
        Err(WarmPoolError::Exhausted { .. })
    ));

    // Death detected inside claim without an explicit prune: the dead slot
    // is removed and never handed out.
    pool.replenish(&shape, 1).expect("replenish slot 3");
    let dead = pool.status().slots[0].clone();
    assert_eq!(dead.slot_id, 3);
    let rc = unsafe { libc::kill(dead.identity.pid as libc::pid_t, libc::SIGKILL) };
    assert_eq!(rc, 0, "SIGKILL warm slot 3");
    assert!(wait_until(Duration::from_secs(5), || {
        !matches!(
            observe_process(&dead.identity).expect("observe slot 3"),
            ProcessObservation::Running { .. }
        )
    }));
    assert!(matches!(
        pool.claim(&shape),
        Err(WarmPoolError::Exhausted { .. })
    ));
    assert!(pool.status().slots.is_empty());
    assert!(!dead.slot_dir.exists());
    assert!(!dead.api_socket.exists());
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());
    pool.close().expect("close pool");
    drop(pool);

    area.write_evidence(
        "evidence.json",
        &json!({
            "pruned_slot_id": 1,
            "pruned_identity": format!("{}:{}", slot1.identity.pid, slot1.identity.start_time_ticks),
            "dead_on_claim_slot_id": 3,
            "never_claimed_dead": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn real_concurrent_claims_are_one_shot() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-concurrent-claims");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let config = area.pool_config("pool3", 2);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    pool.replenish(&shape, 2).expect("replenish two slots");
    let initial: BTreeSet<(u32, u64)> = pool
        .status()
        .slots
        .iter()
        .map(|slot| (slot.identity.pid, slot.identity.start_time_ticks))
        .collect();

    let claims = {
        let barrier = Barrier::new(8);
        thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let pool = &pool;
                let shape = &shape;
                let barrier = &barrier;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    pool.claim(shape)
                }));
            }
            handles
                .into_iter()
                .map(|handle| handle.join().expect("claim thread"))
                .collect::<Vec<_>>()
        })
    };
    let mut claimed_slots = Vec::new();
    let mut exhausted = 0usize;
    for result in claims {
        match result {
            Ok(slot) => claimed_slots.push(slot),
            Err(WarmPoolError::Exhausted { .. }) => exhausted += 1,
            Err(other) => panic!("unexpected concurrent claim error: {other:?}"),
        }
    }
    assert_eq!(claimed_slots.len(), 2);
    assert_eq!(exhausted, 6);
    let mut slot_ids = BTreeSet::new();
    let mut identities = BTreeSet::new();
    for slot in &claimed_slots {
        assert!(slot_ids.insert(slot.slot_id()));
        identities.insert((slot.identity().pid, slot.identity().start_time_ticks));
    }
    assert_eq!(slot_ids, BTreeSet::from([1, 2]));
    assert_eq!(identities, initial);
    assert!(pool.status().slots.is_empty());
    assert_eq!(pool.pending_claims(), 2);
    assert_eq!(state_processes(&state_snapshot(&root_dir)).len(), 2);
    for slot in claimed_slots {
        complete_and_cleanup(&pool, slot);
    }
    assert_eq!(pool.pending_claims(), 0);
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());

    // Single slot, eight concurrent claimers: exactly one owner.
    pool.replenish(&shape, 1).expect("replenish one slot");
    let claims = {
        let barrier = Barrier::new(8);
        thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let pool = &pool;
                let shape = &shape;
                let barrier = &barrier;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    pool.claim(shape)
                }));
            }
            handles
                .into_iter()
                .map(|handle| handle.join().expect("claim thread"))
                .collect::<Vec<_>>()
        })
    };
    let mut winners = Vec::new();
    let mut losers = 0usize;
    for result in claims {
        match result {
            Ok(slot) => winners.push(slot),
            Err(WarmPoolError::Exhausted { .. }) => losers += 1,
            Err(other) => panic!("unexpected concurrent claim error: {other:?}"),
        }
    }
    assert_eq!(winners.len(), 1);
    assert_eq!(losers, 7);
    assert_eq!(winners[0].slot_id(), 3);
    let winner = winners.remove(0);
    assert_eq!(pool.pending_claims(), 1);
    complete_and_cleanup(&pool, winner);
    pool.close().expect("close pool");
    drop(pool);

    area.write_evidence(
        "evidence.json",
        &json!({
            "first_round_claims_ok": 2,
            "first_round_exhausted": 6,
            "second_round_claims_ok": 1,
            "second_round_exhausted": 7,
            "unique_slot_ids": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn real_restart_lease_and_one_shot_slot_sequence() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-restart-lease");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let config = area.pool_config("pool3", 2);
    let root_dir = config.root_dir.clone();

    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    pool.replenish(&shape, 1).expect("replenish slot 1");
    let slot = pool.status().slots[0].clone();
    assert_eq!(slot.slot_id, 1);

    let second = FcWarmPool::open(config.clone()).expect_err("second live owner refused");
    match second {
        WarmPoolError::PoolOwned { path, holder } => {
            assert!(path.contains("runtime.lease"), "path was {path}");
            let holder = holder.expect("lease holder metadata");
            assert_eq!(holder.pid, std::process::id());
        }
        other => panic!("expected PoolOwned, got {other:?}"),
    }
    // The refused second open must not have touched the live slot.
    assert_eq!(
        observe_process(&slot.identity).expect("observe slot"),
        ProcessObservation::Running {
            identity: slot.identity
        }
    );
    assert_eq!(pool.status().slots.len(), 1);

    let closed = pool.close().expect("close pool");
    assert_eq!(closed.slots_closed, 1);
    assert!(matches!(
        observe_process(&slot.identity).expect("observe closed slot"),
        ProcessObservation::Gone
    ));
    assert!(!slot.slot_dir.exists());
    assert!(!slot.api_socket.exists());
    drop(pool);

    let reopened = FcWarmPool::open(config.clone()).expect("reopen after clean close");
    assert_eq!(reopened.initial_recovery().records_recovered, 0);
    assert_eq!(reopened.initial_recovery().next_slot_seq, 2);
    let report = reopened.replenish(&shape, 1).expect("replenish slot 2");
    assert_eq!(report.spawned, 1);
    assert_eq!(reopened.status().slots[0].slot_id, 2);
    reopened.close().expect("close reopened pool");
    drop(reopened);

    area.write_evidence(
        "evidence.json",
        &json!({
            "lease_refused": true,
            "slot_before_close": 1,
            "slot_after_reopen": 2,
            "one_shot_slot_sequence": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn fault_orphan_recovery_pid_reuse_and_corrupt_state() {
    let _guard = serial_guard();
    let mut area = TestArea::new("fault-orphan-recovery");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let pool_id = "pool3";
    let root_dir = area.dir.join("pool");
    fs::create_dir_all(&root_dir).expect("create pool root");
    let socket_dir = area.socket_dir.clone();
    let state_store = ProcessStateStore::in_dir(&root_dir);

    let socket9 = short_socket_path(&socket_dir, "wf-pool3-9.sock").expect("socket 9");
    let slot_dir9 = root_dir.join("slot-9");
    let mut orphan = spawn_raw_firecracker(&env, &slot_dir9, &socket9, "avfs-pool3-9");
    assert!(
        wait_until(Duration::from_secs(5), || socket_live(&socket9)),
        "raw orphan firecracker not ready"
    );
    let orphan_identity = process_identity(orphan.id()).expect("orphan identity");

    // PID-reuse record: points at this live test process with a mismatched
    // start time. Recovery must clean files but never signal the process.
    let self_identity = process_identity(std::process::id()).expect("self identity");
    let fake_identity = ProcessIdentity {
        pid: self_identity.pid,
        start_time_ticks: self_identity.start_time_ticks.wrapping_add(1),
    };
    let socket8 = short_socket_path(&socket_dir, "wf-pool3-8.sock").expect("socket 8");
    {
        let _stale = UnixListener::bind(&socket8).expect("bind stale socket 8");
    }
    let slot_dir8 = root_dir.join("slot-8");
    fs::create_dir_all(&slot_dir8).expect("slot dir 8");
    ensure_fifo(&slot_dir8.join("fifo")).expect("fifo 8");

    // Unrecorded leftover slot directory with a stale socket.
    let socket7 = short_socket_path(&socket_dir, "wf-pool3-7.sock").expect("socket 7");
    {
        let _stale = UnixListener::bind(&socket7).expect("bind stale socket 7");
    }
    let slot_dir7 = root_dir.join("slot-7");
    fs::create_dir_all(&slot_dir7).expect("slot dir 7");
    ensure_fifo(&slot_dir7.join("fifo")).expect("fifo 7");
    fs::write(slot_dir7.join("leftover"), b"x").expect("leftover file");

    let mut record = ProcessStateRecord::new("fc-warm-pool:pool3");
    record.cache = Some(json!({
        "format": 1,
        "pool_id": pool_id,
        "next_slot_seq": 10,
    }));
    record.push_process(
        ProcessRecord::new("slot-9", "firecracker-warm", ProcessStateStatus::Running)
            .with_identity(orphan_identity)
            .with_socket(socket9.clone())
            .with_extra(pool_state_extra(9, &slot_dir9)),
    );
    record.push_process(
        ProcessRecord::new("slot-8", "firecracker-warm", ProcessStateStatus::Running)
            .with_identity(fake_identity)
            .with_socket(socket8.clone())
            .with_extra(pool_state_extra(8, &slot_dir8)),
    );
    state_store.write(&record).expect("write crash state");

    let config = WarmPoolConfig::new(pool_id, &root_dir, &socket_dir, 2)
        .with_timeouts(10_000, 10, 500, 2_000);
    let pool = FcWarmPool::open(config.clone()).expect("open recovers crashed pool");
    let recovery = pool.initial_recovery().clone();
    assert_eq!(recovery.records_recovered, 2);
    assert_eq!(recovery.live_orphans_killed, 1);
    assert_eq!(recovery.pid_reused_untouched, 1);
    assert!(
        recovery.stale_slot_dirs_removed >= 3,
        "recovery report: {recovery:?}"
    );
    assert_eq!(recovery.next_slot_seq, 10);
    assert!(
        wait_until(Duration::from_secs(5), || {
            !matches!(
                observe_process(&orphan_identity).expect("observe orphan"),
                ProcessObservation::Running { .. }
            )
        }),
        "orphan should be killed by recovery"
    );
    let status = orphan.wait().expect("wait orphan");
    assert!(!status.success(), "orphan should have been killed: {status:?}");
    assert_eq!(
        observe_process(&orphan_identity).expect("observe orphan after wait"),
        ProcessObservation::Gone
    );
    assert_eq!(
        observe_process(&self_identity).expect("self must survive pid-reuse record"),
        ProcessObservation::Running {
            identity: self_identity
        }
    );
    assert!(!socket9.exists());
    assert!(!socket8.exists());
    assert!(!socket7.exists());
    assert!(!slot_dir9.exists());
    assert!(!slot_dir8.exists());
    assert!(!slot_dir7.exists());
    let state = state_snapshot(&root_dir);
    assert!(state_processes(&state).is_empty());
    assert_eq!(state["cache"]["next_slot_seq"], 10);

    let report = pool.replenish(&shape, 1).expect("replenish after recovery");
    assert_eq!(report.spawned, 1);
    let slot = pool.status().slots[0].clone();
    assert_eq!(slot.slot_id, 10, "slot ids advance past recovered records");
    let claimed = pool.claim(&shape).expect("claim recovered-pool slot");
    assert_eq!(claimed.slot_id(), 10);
    complete_and_cleanup(&pool, claimed);
    pool.close().expect("close recovered pool");
    drop(pool);

    // Corrupt cache fails closed and does not delete the file.
    fs::write(state_store.path(), b"{not-json").expect("corrupt state");
    match FcWarmPool::open(config.clone()) {
        Err(WarmPoolError::StateInvalid { path, .. }) => {
            assert!(path.ends_with("process-state.json"), "path {path}");
        }
        Err(other) => panic!("expected StateInvalid, got {other:?}"),
        Ok(_) => panic!("corrupt pool state must fail closed"),
    }
    assert_eq!(fs::read(state_store.path()).unwrap(), b"{not-json");
    fs::remove_file(state_store.path()).expect("remove corrupt state");

    // Wrong pool id in state fails closed.
    let mut wrong = ProcessStateRecord::new("fc-warm-pool:other");
    wrong.cache = Some(json!({
        "format": 1,
        "pool_id": "other",
        "next_slot_seq": 1,
    }));
    state_store.write(&wrong).expect("write foreign state");
    assert!(matches!(
        FcWarmPool::open(config.clone()),
        Err(WarmPoolError::StateInvalid { .. })
    ));
    fs::remove_file(state_store.path()).expect("remove foreign state");

    // Unrecorded live socket fails closed on open; after the listener is
    // gone the stale socket and leftover slot dir are swept.
    let socket3 = short_socket_path(&socket_dir, "wf-pool3-3.sock").expect("socket 3");
    let slot_dir3 = root_dir.join("slot-3");
    fs::create_dir_all(&slot_dir3).expect("slot dir 3");
    let live = UnixListener::bind(&socket3).expect("bind live unrecorded socket");
    match FcWarmPool::open(config.clone()) {
        Err(WarmPoolError::OrphanCleanup {
            slot_id: Some(3), ..
        }) => {}
        other => panic!("expected OrphanCleanup for live unrecorded socket, got {other:?}"),
    }
    assert!(is_socket_file(&socket3));
    assert!(slot_dir3.exists());
    drop(live);
    let recovered = FcWarmPool::open(config.clone()).expect("open after listener gone");
    assert!(recovered.initial_recovery().stale_slot_dirs_removed >= 1);
    assert!(!socket3.exists());
    assert!(!slot_dir3.exists());
    recovered.close().expect("close final pool");
    drop(recovered);

    area.write_evidence(
        "evidence.json",
        &json!({
            "recovery": recovery,
            "orphan_identity": format!("{}:{}", orphan_identity.pid, orphan_identity.start_time_ticks),
            "pid_reuse_untouched_pid": self_identity.pid,
            "corrupt_state_rejected": true,
            "foreign_pool_state_rejected": true,
            "unrecorded_live_socket_rejected": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, pool_id);
}

#[test]
fn fault_spawn_failure_and_bounded_ready_timeout() {
    let _guard = serial_guard();
    let mut area = TestArea::new("fault-spawn-timeout");
    let baseline_fds = fd_count();
    let kernel = area.kernel();
    let config = WarmPoolConfig::new("fault", area.dir.join("pool"), area.socket_dir.clone(), 1)
        .with_timeouts(400, 20, 300, 1_000);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");

    let exit_script = fake_fc_script(&area, "fc-exit.sh", "#!/bin/sh\nexit 7\n");
    let exit_shape = shape_for_binary(&exit_script, &kernel, 1, 128, "console=ttyS0");
    match pool.replenish(&exit_shape, 1) {
        Err(WarmPoolError::ChildExited { slot_id: 1, status: 7 }) => {}
        other => panic!("expected ChildExited slot 1 status 7, got {other:?}"),
    }
    assert!(pool.status().slots.is_empty());
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());
    assert!(!root_dir.join("slot-1").exists());

    let hang_script = fake_fc_script(
        &area,
        "fc-hang.sh",
        "#!/bin/sh\nwhile :; do sleep 1; done\n",
    );
    let hang_shape = shape_for_binary(&hang_script, &kernel, 1, 128, "console=ttyS0");
    let started = Instant::now();
    match pool.replenish(&hang_shape, 1) {
        Err(WarmPoolError::ReadyTimeout {
            slot_id: 2,
            timeout_ms: 400,
        }) => {}
        other => panic!("expected ReadyTimeout slot 2, got {other:?}"),
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(350),
        "ready timeout returned too early: {elapsed:?}"
    );
    assert!(
        elapsed <= Duration::from_secs(3),
        "ready timeout was not bounded: {elapsed:?}"
    );
    assert!(pool.status().slots.is_empty());
    assert!(!root_dir.join("slot-2").exists());
    assert!(
        processes_mentioning(&root_dir).is_empty(),
        "timed-out fake FC leaked: {:?}",
        processes_mentioning(&root_dir)
    );
    assert!(
        processes_with_cwd_under(&root_dir).is_empty(),
        "timed-out fake FC descendant leaked: {:?}",
        processes_with_cwd_under(&root_dir)
    );
    assert!(
        child_pids_of_self().is_empty(),
        "timed-out fake FC children leaked: {:?}",
        child_pids_of_self()
    );

    let missing_shape = shape_for_binary(
        &area.dir.join("missing-firecracker"),
        &kernel,
        1,
        128,
        "console=ttyS0",
    );
    match pool.replenish(&missing_shape, 1) {
        Err(WarmPoolError::Process {
            slot_id: Some(3),
            error: ProcessError::SpawnFailed { .. },
        }) => {}
        other => panic!("expected SpawnFailed slot 3, got {other:?}"),
    }
    assert!(!root_dir.join("slot-3").exists());
    assert!(pool.status().slots.is_empty());
    let state = state_snapshot(&root_dir);
    assert!(state_processes(&state).is_empty());
    assert_eq!(state["cache"]["next_slot_seq"], 4);
    pool.close().expect("close fault pool");
    drop(pool);
    assert!(pool_status_closed(&config.root_dir));

    area.write_evidence(
        "evidence.json",
        &json!({
            "spawn_failure": "ChildExited status 7",
            "ready_timeout_ms": 400,
            "ready_timeout_elapsed_ms": elapsed.as_millis(),
            "missing_binary": "SpawnFailed",
            "no_leaked_processes": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "fault");
}

fn pool_status_closed(root_dir: &Path) -> bool {
    let state = state_snapshot(root_dir);
    state_processes(&state).is_empty()
}

#[test]
fn real_sun_len_hashed_socket_path_works() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-sun-len");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let mut long_socket_dir = area.socket_dir.clone();
    while long_socket_dir.as_os_str().as_encoded_bytes().len() < 94 {
        let current = long_socket_dir.as_os_str().as_encoded_bytes().len();
        let remaining = 94 - current - 1;
        let take = remaining.min(12);
        if take == 0 {
            break;
        }
        long_socket_dir = long_socket_dir.join("d".repeat(take));
    }
    let long_len = long_socket_dir.as_os_str().as_encoded_bytes().len();
    assert!((90..=100).contains(&long_len), "long socket dir length {long_len}");
    fs::create_dir_all(&long_socket_dir).expect("create long socket dir");
    fs::set_permissions(&long_socket_dir, fs::Permissions::from_mode(0o700))
        .expect("chmod long socket dir");
    let config = WarmPoolConfig::new("pool3", area.dir.join("pool"), long_socket_dir.clone(), 1)
        .with_timeouts(15_000, 10, 500, 2_000);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool with long socket dir");
    pool.replenish(&shape, 1).expect("replenish with hashed socket");
    let slot = pool.status().slots[0].clone();
    let socket_bytes = slot.api_socket.as_os_str().as_encoded_bytes().len();
    assert!(
        socket_bytes <= MAX_UNIX_SOCKET_PATH_BYTES,
        "socket path {socket_bytes} bytes exceeds SUN_LEN-safe bound"
    );
    assert!(slot.api_socket.starts_with(&long_socket_dir));
    let leaf = slot
        .api_socket
        .file_name()
        .and_then(|name| name.to_str())
        .expect("socket leaf");
    assert!(
        leaf.starts_with('s') && leaf.len() < "wf-pool3-1.sock".len(),
        "expected hashed short leaf, got {leaf:?}"
    );
    assert!(socket_live(&slot.api_socket));
    let claimed = pool.claim(&shape).expect("claim hashed-socket slot");
    assert_eq!(claimed.slot_id(), 1);
    complete_and_cleanup(&pool, claimed);
    pool.close().expect("close pool");
    drop(pool);

    area.write_evidence(
        "evidence.json",
        &json!({
            "socket_dir_len": long_len,
            "socket_path_len": socket_bytes,
            "socket_leaf": leaf,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn real_cold_fallback_is_explicit_and_leaves_pool_capacity_untouched() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-cold-fallback");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let config = area.pool_config("pool3", 1);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    pool.replenish(&shape, 1).expect("fill warm capacity");
    let warm = pool.status().slots[0].clone();
    assert_eq!(warm.slot_id, 1);

    let mut cold = pool.spawn_cold(&shape).expect("explicit cold fallback");
    assert_eq!(cold.slot_id(), 2);
    cold.ensure_alive().expect("cold slot alive");
    assert!(socket_live(cold.api_socket()));
    let status = pool.status();
    assert_eq!(status.slots.len(), 1, "cold slot must not occupy warm capacity");
    assert_eq!(status.slots[0].slot_id, 1);
    assert_eq!(status.warming, 0);
    assert_eq!(pool.pending_claims(), 1);
    let state = state_snapshot(&root_dir);
    let recorded = state_processes(&state);
    assert_eq!(recorded.len(), 2);
    assert!(recorded.iter().any(|process| process["key"] == "slot-1"));
    assert!(recorded.iter().any(|process| process["key"] == "slot-2"));
    assert_eq!(state["cache"]["next_slot_seq"], 3);

    let claimed_warm = pool.claim(&shape).expect("claim warm slot");
    assert_eq!(pool.pending_claims(), 2);
    assert_eq!(state_processes(&state_snapshot(&root_dir)).len(), 2);
    cold.complete_handoff(&pool).expect("complete cold handoff");
    claimed_warm
        .complete_handoff(&pool)
        .expect("complete warm handoff");
    assert_eq!(pool.pending_claims(), 0);
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());
    pool.close().expect("close pool");
    cold.ensure_alive().expect("cold slot survives pool close");
    cleanup_claimed(cold);
    cleanup_claimed(claimed_warm);

    let reopened = FcWarmPool::open(config.clone()).expect("reopen pool");
    assert_eq!(reopened.initial_recovery().next_slot_seq, 3);
    reopened.close().expect("close reopened pool");
    drop(reopened);
    drop(pool);

    area.write_evidence(
        "evidence.json",
        &json!({
            "warm_slot_id": 1,
            "cold_slot_id": 2,
            "cold_left_pool_capacity_untouched": true,
            "next_slot_seq_after_cold": 3,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn fault_cold_spawn_timeout_cleans_up_without_pool_slot() {
    let _guard = serial_guard();
    let mut area = TestArea::new("fault-cold-timeout");
    let baseline_fds = fd_count();
    let kernel = area.kernel();
    let config = WarmPoolConfig::new("fault", area.dir.join("pool"), area.socket_dir.clone(), 1)
        .with_timeouts(400, 20, 300, 1_000);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    let hang_script = fake_fc_script(
        &area,
        "fc-cold-hang.sh",
        "#!/bin/sh\nwhile :; do sleep 1; done\n",
    );
    let hang_shape = shape_for_binary(&hang_script, &kernel, 1, 128, "console=ttyS0");
    match pool.spawn_cold(&hang_shape) {
        Err(WarmPoolError::ReadyTimeout {
            slot_id: 1,
            timeout_ms: 400,
        }) => {}
        other => panic!("expected ReadyTimeout slot 1, got {other:?}"),
    }
    assert!(pool.status().slots.is_empty());
    assert!(!root_dir.join("slot-1").exists());
    assert!(processes_mentioning(&root_dir).is_empty());
    assert!(processes_with_cwd_under(&root_dir).is_empty());
    assert!(child_pids_of_self().is_empty());
    let state = state_snapshot(&root_dir);
    assert!(state_processes(&state).is_empty());
    assert_eq!(state["cache"]["next_slot_seq"], 2);
    pool.close().expect("close pool");
    drop(pool);

    area.write_evidence(
        "evidence.json",
        &json!({
            "cold_timeout_ms": 400,
            "cold_failure_cleaned": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "fault");
}



#[test]
fn real_claim_handoff_requires_explicit_complete() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-claim-handoff");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let config = area.pool_config("pool3", 1);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    pool.replenish(&shape, 1).expect("replenish warm slot");

    let warm = pool.claim(&shape).expect("claim warm slot");
    assert_eq!(pool.pending_claims(), 1);
    let state = state_snapshot(&root_dir);
    let processes = state_processes(&state);
    assert_eq!(processes.len(), 1);
    assert_eq!(processes[0]["key"], "slot-1");
    assert_eq!(processes[0]["role"], "firecracker-warm");
    assert_eq!(processes[0]["identity"]["pid"], warm.identity().pid);

    let wrong = ProcessIdentity {
        pid: warm.identity().pid,
        start_time_ticks: warm.identity().start_time_ticks.wrapping_add(1),
    };
    assert!(matches!(
        pool.complete_claim(warm.slot_id(), wrong),
        Err(WarmPoolError::Process {
            slot_id: Some(1),
            error: ProcessError::IdentityMismatch { .. }
        })
    ));
    assert!(matches!(
        pool.complete_claim(999, warm.identity()),
        Err(WarmPoolError::ClaimNotHeld { slot_id: 999 })
    ));
    assert_eq!(pool.pending_claims(), 1);
    assert_eq!(state_processes(&state_snapshot(&root_dir)).len(), 1);
    warm.complete_handoff(&pool).expect("complete warm handoff");
    assert_eq!(pool.pending_claims(), 0);
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());
    assert!(matches!(
        pool.complete_claim(warm.slot_id(), warm.identity()),
        Err(WarmPoolError::ClaimNotHeld { slot_id: 1 })
    ));
    cleanup_claimed(warm);

    let cold = pool.spawn_cold(&shape).expect("spawn cold slot");
    assert_eq!(cold.slot_id(), 2);
    assert_eq!(pool.pending_claims(), 1);
    let state = state_snapshot(&root_dir);
    let processes = state_processes(&state);
    assert_eq!(processes.len(), 1);
    assert_eq!(processes[0]["key"], "slot-2");
    assert_eq!(processes[0]["identity"]["pid"], cold.identity().pid);
    cold.complete_handoff(&pool).expect("complete cold handoff");
    assert_eq!(pool.pending_claims(), 0);
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());
    cleanup_claimed(cold);
    pool.close().expect("close pool");
    drop(pool);

    area.write_evidence(
        "evidence.json",
        &json!({
            "warm_slot_id": 1,
            "cold_slot_id": 2,
            "record_retained_until_complete": true,
            "identity_mismatch_refused": true,
            "double_complete_refused": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn helper_claim_handoff_driver() {
    let Ok(spec_path) = std::env::var("AGENTVFS_POOL3_CLAIM_DRIVER") else {
        return;
    };
    let spec: Value =
        serde_json::from_slice(&fs::read(&spec_path).expect("read claim driver spec"))
            .expect("parse claim driver spec");
    let config: WarmPoolConfig =
        serde_json::from_value(spec["config"].clone()).expect("claim driver config");
    let shape: WarmPoolShape =
        serde_json::from_value(spec["shape"].clone()).expect("claim driver shape");
    let pool = FcWarmPool::open(config).expect("claim driver open pool");
    pool.replenish(&shape, 1).expect("claim driver replenish");
    let warm = pool.claim(&shape).expect("claim driver warm claim");
    let cold = pool.spawn_cold(&shape).expect("claim driver cold spawn");
    assert_eq!(pool.pending_claims(), 2);
    let slot_json = |slot: &agentvfs::sandbox_runtime_pool::ClaimedFcSlot| {
        json!({
            "slot_id": slot.slot_id(),
            "pid": slot.identity().pid,
            "start_time_ticks": slot.identity().start_time_ticks,
            "api_socket": slot.api_socket(),
            "slot_dir": slot.slot_dir(),
            "fifo_path": slot.fifo_path(),
        })
    };
    let ready = json!({
        "warm": slot_json(&warm),
        "cold": slot_json(&cold),
    });
    let ready_path = std::env::var("AGENTVFS_POOL3_CLAIM_READY").expect("claim ready path");
    fs::write(
        &ready_path,
        serde_json::to_vec(&ready).expect("serialize claim ready"),
    )
    .expect("write claim ready");
    // Deliberately never complete the handoff: the parent SIGKILLs this
    // process while both claimed pool records are still retained.
    loop {
        thread::sleep(Duration::from_secs(30));
    }
}

#[test]
fn real_claim_handoff_crash_before_complete_recovers_live_slots() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-claim-crash");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let shape = area.shape(&env, 1, 128, "console=ttyS0 reboot=k panic=1 pci=off");
    let config = area.pool_config("pool3", 2);
    let root_dir = config.root_dir.clone();
    let spec_path = area.dir.join("claim-driver.json");
    fs::write(
        &spec_path,
        serde_json::to_vec(&json!({ "config": config, "shape": shape }))
            .expect("serialize claim driver spec"),
    )
    .expect("write claim driver spec");
    let ready_path = area.dir.join("claim-ready.json");
    let exe = std::env::current_exe().expect("current test exe");
    let mut driver = Command::new(exe)
        .arg("--exact")
        .arg("helper_claim_handoff_driver")
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env("AGENTVFS_POOL3_CLAIM_DRIVER", &spec_path)
        .env("AGENTVFS_POOL3_CLAIM_READY", &ready_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn claim handoff driver");
    assert!(
        wait_until(Duration::from_secs(30), || ready_path.is_file()),
        "claim handoff driver did not write ready"
    );
    let ready: Value =
        serde_json::from_slice(&fs::read(&ready_path).expect("read claim ready"))
            .expect("parse claim ready");
    let mut identities = Vec::new();
    for key in ["warm", "cold"] {
        identities.push(ProcessIdentity {
            pid: ready[key]["pid"].as_u64().expect("pid") as u32,
            start_time_ticks: ready[key]["start_time_ticks"].as_u64().expect("ticks"),
        });
    }
    // While the driver is alive both claimed records are retained in the
    // pool state cache and both Firecracker processes are live.
    let state = state_snapshot(&root_dir);
    let retained = state_processes(&state);
    assert_eq!(retained.len(), 2, "both claimed records retained: {retained:?}");
    for identity in &identities {
        assert!(matches!(
            observe_process(identity).expect("observe claimed"),
            ProcessObservation::Running { .. }
        ));
    }

    // Crash the owner before either handoff completes.
    driver.kill().expect("kill claim handoff driver");
    let _ = driver.wait().expect("reap claim handoff driver");
    for identity in &identities {
        assert!(
            matches!(
                observe_process(identity).expect("observe orphaned claimed"),
                ProcessObservation::Running { .. }
            ),
            "claimed FC must remain as an orphan until pool recovery"
        );
    }

    let reopened = FcWarmPool::open(config.clone()).expect("reopen pool after claim crash");
    let recovery = reopened.initial_recovery().clone();
    assert_eq!(recovery.records_recovered, 2);
    assert_eq!(recovery.live_orphans_killed, 2);
    assert_eq!(reopened.pending_claims(), 0);
    reopened.close().expect("close recovered pool");
    drop(reopened);
    for identity in &identities {
        assert!(
            !matches!(
                observe_process(identity).expect("observe recovered"),
                ProcessObservation::Running { .. }
            ),
            "pool recovery must reap orphaned claimed FC {}",
            identity.pid
        );
    }
    for key in ["warm", "cold"] {
        let slot_dir = PathBuf::from(ready[key]["slot_dir"].as_str().expect("slot dir"));
        let api_socket = PathBuf::from(ready[key]["api_socket"].as_str().expect("socket"));
        assert!(!slot_dir.exists(), "slot dir leaked: {}", slot_dir.display());
        assert!(!api_socket.exists(), "socket leaked: {}", api_socket.display());
    }
    let state = state_snapshot(&root_dir);
    assert!(state_processes(&state).is_empty());
    assert_eq!(state["cache"]["next_slot_seq"], 3);

    area.write_evidence(
        "evidence.json",
        &json!({
            "records_recovered": recovery.records_recovered,
            "live_orphans_killed": recovery.live_orphans_killed,
            "slot_ids": [ready["warm"]["slot_id"], ready["cold"]["slot_id"]],
            "crash_before_complete_recovered": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "pool3");
}

#[test]
fn helper_crash_close_driver() {
    let Ok(spec_path) = std::env::var("AGENTVFS_POOL3_CRASH_DRIVER") else {
        return;
    };
    let spec: Value =
        serde_json::from_slice(&fs::read(&spec_path).expect("read driver spec"))
            .expect("parse driver spec");
    let config: WarmPoolConfig =
        serde_json::from_value(spec["config"].clone()).expect("driver config");
    let shape: WarmPoolShape =
        serde_json::from_value(spec["shape"].clone()).expect("driver shape");
    let pool = FcWarmPool::open(config).expect("driver open pool");
    let report = pool.replenish(&shape, 2).expect("driver replenish");
    assert_eq!(report.spawned, 2);
    let status = pool.status();
    let slots: Vec<Value> = status
        .slots
        .iter()
        .map(|slot| {
            json!({
                "slot_id": slot.slot_id,
                "pid": slot.identity.pid,
                "start_time_ticks": slot.identity.start_time_ticks,
                "api_socket": slot.api_socket,
                "slot_dir": slot.slot_dir,
            })
        })
        .collect();
    let ready_path = std::env::var("AGENTVFS_POOL3_CRASH_READY").expect("ready path");
    fs::write(
        &ready_path,
        serde_json::to_vec(&json!({ "slots": slots })).expect("serialize ready"),
    )
    .expect("write ready");
    // The parent SIGKILLs this process while close is in the TERM grace
    // window (the slot wrapper ignores SIGTERM, so both FCs remain live).
    let _ = pool.close();
}

#[test]
fn real_crash_in_close_keeps_records_until_cleanup() {
    let _guard = serial_guard();
    let mut area = TestArea::new("real-crash-close");
    let Some(env) = real_env(&mut area) else {
        return;
    };
    let baseline_fds = fd_count();
    let wrapper = area.dir.join("fc-crash-close.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nid=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--id\" ]; then id=\"$arg\"; fi\n  prev=\"$arg\"\ndone\ncase \"$id\" in\n  *-2) trap '' TERM ;;\nesac\nexec '{}' \"$@\"\n",
            env.firecracker.display()
        ),
    )
    .expect("write crash-close wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");
    let shape = shape_for_binary(
        &wrapper,
        &area.kernel(),
        1,
        128,
        "console=ttyS0 reboot=k panic=1 pci=off",
    );
    let pool_id = "pool3crash";
    let config = WarmPoolConfig::new(pool_id, area.dir.join("pool"), area.socket_dir.clone(), 2)
        .with_timeouts(15_000, 10, 10_000, 5_000);
    let root_dir = config.root_dir.clone();
    let spec_path = area.dir.join("driver.json");
    fs::write(
        &spec_path,
        serde_json::to_vec(&json!({ "config": config, "shape": shape }))
            .expect("serialize driver spec"),
    )
    .expect("write driver spec");
    let ready_path = area.dir.join("driver-ready.json");
    let exe = std::env::current_exe().expect("current test exe");
    let mut driver = Command::new(exe)
        .arg("--exact")
        .arg("helper_crash_close_driver")
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env("AGENTVFS_POOL3_CRASH_DRIVER", &spec_path)
        .env("AGENTVFS_POOL3_CRASH_READY", &ready_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn crash-close driver");
    assert!(
        wait_until(Duration::from_secs(20), || ready_path.is_file()),
        "crash-close driver never became ready"
    );
    let ready: Value =
        serde_json::from_slice(&fs::read(&ready_path).expect("read driver ready")).expect("parse ready");
    let slots = ready["slots"].as_array().expect("ready slots").clone();
    assert_eq!(slots.len(), 2);
    thread::sleep(Duration::from_millis(600));
    assert!(
        driver.try_wait().expect("driver try_wait").is_none(),
        "driver should still be blocked in close TERM grace"
    );
    let state = state_snapshot(&root_dir);
    let recorded = state_processes(&state);
    assert_eq!(
        recorded.len(),
        1,
        "close must persist exactly the not-yet-cleaned slot record: {state}"
    );
    assert_eq!(recorded[0]["key"], "slot-2");
    let slot1 = &slots[0];
    let slot2 = &slots[1];
    assert_eq!(slot1["slot_id"], 1);
    assert_eq!(slot2["slot_id"], 2);
    let identity1 = ProcessIdentity {
        pid: slot1["pid"].as_u64().unwrap() as u32,
        start_time_ticks: slot1["start_time_ticks"].as_u64().unwrap(),
    };
    let identity2 = ProcessIdentity {
        pid: slot2["pid"].as_u64().unwrap() as u32,
        start_time_ticks: slot2["start_time_ticks"].as_u64().unwrap(),
    };
    assert_eq!(recorded[0]["identity"]["pid"], identity2.pid);
    assert_eq!(
        recorded[0]["identity"]["start_time_ticks"],
        identity2.start_time_ticks
    );
    assert!(
        !matches!(
            observe_process(&identity1).expect("observe cleaned slot 1"),
            ProcessObservation::Running { .. }
        ),
        "slot 1 must already be dead before its record was removed"
    );
    assert!(!Path::new(slot1["api_socket"].as_str().unwrap()).exists());
    assert!(!Path::new(slot1["slot_dir"].as_str().unwrap()).exists());
    assert!(
        matches!(
            observe_process(&identity2).expect("observe crash-window slot 2"),
            ProcessObservation::Running { .. }
        ),
        "slot 2 must still be live in the crash window"
    );
    assert!(socket_live(Path::new(slot2["api_socket"].as_str().unwrap())));
    driver.kill().expect("SIGKILL crash-close driver");
    let status = driver.wait().expect("wait crash-close driver");
    assert!(!status.success());

    let recovered = FcWarmPool::open(config.clone()).expect("open recovers crash-in-close");
    let recovery = recovered.initial_recovery().clone();
    assert_eq!(recovery.records_recovered, 1);
    assert_eq!(recovery.live_orphans_killed, 1, "recovery report {recovery:?}");
    assert!(
        wait_until(Duration::from_secs(5), || {
            !matches!(
                observe_process(&identity2).expect("observe recovered slot"),
                ProcessObservation::Running { .. }
            )
        }),
        "orphan {identity2:?} still running after recovery"
    );
    assert!(!Path::new(slot2["api_socket"].as_str().unwrap()).exists());
    assert!(!Path::new(slot2["slot_dir"].as_str().unwrap()).exists());
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());
    recovered.close().expect("close recovered pool");
    drop(recovered);
    assert!(wait_until(Duration::from_secs(5), || {
        processes_mentioning(&root_dir).is_empty()
            && processes_mentioning(&area.socket_dir).is_empty()
    }));
    area.write_evidence(
        "evidence.json",
        &json!({
            "crash_in_close_records_persisted": true,
            "recovery": recovery,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, pool_id);
}

#[test]
fn fault_orphan_group_descendants_cleaned_identity_safe() {
    let _guard = serial_guard();
    let mut area = TestArea::new("fault-orphan-descendants");
    let baseline_fds = fd_count();
    let pool_id = "pool3grp";
    let root_dir = area.dir.join("pool");
    fs::create_dir_all(&root_dir).expect("create pool root");
    let socket_dir = area.socket_dir.clone();
    let script = area.dir.join("leader-with-descendant.sh");
    fs::write(&script, "#!/bin/sh\ntrap '' TERM\nsleep 300 &\nwait $!\n")
        .expect("write descendant leader script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod leader script");
    let mut command = Command::new(&script);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.process_group(0);
    let mut leader_child = command.spawn().expect("spawn leader with descendant");
    let leader_pid = leader_child.id();
    let leader_identity = process_identity(leader_pid).expect("leader identity");
    let mut descendant = None;
    assert!(
        wait_until(Duration::from_secs(5), || {
            descendant = find_live_descendant(leader_pid);
            descendant.is_some()
        }),
        "leader never spawned a descendant in its process group"
    );
    let descendant_identity = descendant.expect("descendant identity");

    let slot_id = 9u64;
    let slot_dir = root_dir.join(format!("slot-{slot_id}"));
    fs::create_dir_all(&slot_dir).expect("slot dir");
    let socket =
        short_socket_path(&socket_dir, &format!("wf-{pool_id}-{slot_id}.sock")).expect("socket");
    let mut record = ProcessStateRecord::new(format!("fc-warm-pool:{pool_id}"));
    record.cache = Some(json!({
        "format": 1,
        "pool_id": pool_id,
        "next_slot_seq": 10,
    }));
    record.push_process(
        ProcessRecord::new(
            format!("slot-{slot_id}"),
            "firecracker-warm",
            ProcessStateStatus::Running,
        )
        .with_identity(leader_identity)
        .with_socket(socket.clone())
        .with_extra(pool_state_extra(slot_id, &slot_dir)),
    );
    ProcessStateStore::in_dir(&root_dir)
        .write(&record)
        .expect("write orphan group state");

    let config = WarmPoolConfig::new(pool_id, &root_dir, &socket_dir, 2)
        .with_timeouts(10_000, 10, 500, 2_000);
    let pool = FcWarmPool::open(config.clone()).expect("recover orphan with descendants");
    let recovery = pool.initial_recovery().clone();
    assert_eq!(recovery.records_recovered, 1);
    assert_eq!(recovery.live_orphans_killed, 1, "recovery report {recovery:?}");
    assert!(!slot_dir.exists());
    assert!(!socket.exists());
    assert!(wait_until(Duration::from_secs(5), || {
        !matches!(
            observe_process(&leader_identity).expect("observe leader"),
            ProcessObservation::Running { .. }
        )
    }));
    assert!(
        wait_until(Duration::from_secs(5), || {
            !matches!(
                observe_process(&descendant_identity).expect("observe descendant"),
                ProcessObservation::Running { .. }
            )
        }),
        "descendant in leader group was not cleaned by identity-verified signal"
    );
    let _ = leader_child.wait().expect("reap leader");
    assert!(state_processes(&state_snapshot(&root_dir)).is_empty());
    pool.close().expect("close pool");
    drop(pool);
    area.write_evidence(
        "evidence.json",
        &json!({
            "leader": format!("{}:{}", leader_identity.pid, leader_identity.start_time_ticks),
            "descendant": format!("{}:{}", descendant_identity.pid, descendant_identity.start_time_ticks),
            "recovery": recovery,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, pool_id);
}

#[test]
fn fault_trickling_version_response_respects_absolute_ready_deadline() {
    let _guard = serial_guard();
    let mut area = TestArea::new("fault-trickle-ready");
    let baseline_fds = fd_count();
    let kernel = area.kernel();
    let marker = area.dir.join("trickle-request-seen");
    let script = area.dir.join("fc-trickle.py");
    let body = format!(
        "#!/usr/bin/env python3\nimport os, socket, sys, time\nmarker = {marker:?}\nsock_path = sys.argv[sys.argv.index('--api-sock') + 1]\ntry:\n    os.unlink(sock_path)\nexcept FileNotFoundError:\n    pass\ns = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\ns.bind(sock_path)\ns.listen(16)\nwhile True:\n    c, _ = s.accept()\n    try:\n        c.recv(4096)\n        with open(marker, 'w') as f:\n            f.write('seen')\n        payload = b'HTTP/1.1 200 OK\\r\\nContent-Length: 40\\r\\n\\r\\n' + b'x' * 40\n        for byte in payload:\n            c.sendall(bytes([byte]))\n            time.sleep(0.05)\n    except Exception:\n        pass\n    finally:\n        c.close()\n",
        marker = marker.to_string_lossy(),
    );
    fs::write(&script, body).expect("write trickle script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod trickle script");
    let shape = shape_for_binary(&script, &kernel, 1, 128, "console=ttyS0");
    let config = WarmPoolConfig::new("trickle", area.dir.join("pool"), area.socket_dir.clone(), 1)
        .with_timeouts(400, 20, 300, 1_000);
    let root_dir = config.root_dir.clone();
    let pool = FcWarmPool::open(config.clone()).expect("open pool");
    let started = Instant::now();
    let result = pool.replenish(&shape, 1);
    let elapsed = started.elapsed();
    match result {
        Err(WarmPoolError::ReadyTimeout {
            slot_id: 1,
            timeout_ms: 400,
        }) => {}
        other => panic!("expected bounded ReadyTimeout, got {other:?}"),
    }
    assert!(
        elapsed >= Duration::from_millis(350),
        "returned too early: {elapsed:?}"
    );
    assert!(
        elapsed <= Duration::from_secs(3),
        "trickling /version endpoint escaped the absolute deadline: {elapsed:?}"
    );
    assert!(
        marker.is_file(),
        "trickling endpoint never saw the /version request"
    );
    assert!(pool.status().slots.is_empty());
    assert!(!root_dir.join("slot-1").exists());
    assert!(
        processes_mentioning(&root_dir).is_empty(),
        "trickle fake FC leaked: {:?}",
        processes_mentioning(&root_dir)
    );
    assert!(
        processes_with_cwd_under(&root_dir).is_empty(),
        "trickle fake FC descendant leaked: {:?}",
        processes_with_cwd_under(&root_dir)
    );
    assert!(
        child_pids_of_self().is_empty(),
        "trickle fake FC children leaked: {:?}",
        child_pids_of_self()
    );
    let state = state_snapshot(&root_dir);
    assert!(state_processes(&state).is_empty());
    assert_eq!(state["cache"]["next_slot_seq"], 2);
    pool.close().expect("close pool");
    drop(pool);
    area.write_evidence(
        "evidence.json",
        &json!({
            "ready_timeout_ms": 400,
            "elapsed_ms": elapsed.as_millis(),
            "trickle_request_seen": true,
        }),
    );
    assert_no_leaks(&area, baseline_fds, &root_dir, "trickle");
}

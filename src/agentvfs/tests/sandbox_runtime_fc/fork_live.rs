//! Phase 3 real-KVM Runtime fork/family/layered/pool/recovery tests.
//!
//! All work dirs and short sockets live under `/mnt/disk/p3t/...`
//! (`AGENTVFS_FORK_LIVE_ROOT` override); per-run transcripts and summary
//! evidence are copied under `/mnt/disk/pando-sandbox-runtime-phase3/fork3`
//! (`AGENTVFS_FORK_EVIDENCE_ROOT` override).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use agentvfs::commit::RuntimeCompat;
use agentvfs::hash::{hash_to_hex, Hash};
use agentvfs::memsnap::manifest_head;
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::MemStore;
use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    canonical_vmstate_path, FirecrackerBackend, GUEST_READY_MARKER,
};
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    RuntimeService, RuntimeServiceConfig, SandboxBackend,
};
use agentvfs::sandbox_runtime::{
    CaptureMode, CheckpointRef, ChildForkOutcome, ForkReceipt, ForkServeMode, MemoryBackendV1,
    OperationBody, PendingRecoveryOutcome, PendingState, PrefaultMode, Receipt, RestoreReceipt,
    ResumeMode,
    RollbackReceipt, RuntimeConfigV1, RuntimeError, SandboxHandle, SandboxState,
};
use agentvfs::sandbox_runtime_process::{
    observe_process, process_identity, ProcessIdentity, ProcessObservation, ProcessRecord,
};
use serde_json::{json, Value};

use crate::common::{
    expect_checkpoint, expect_error, expect_lifecycle, expect_ok, expect_recovery, expect_status,
    guest_ping, guest_ram_get, guest_ram_set, guest_read, guest_send, guest_write, handle,
    kill_pid, parse_config, request, serial_guard, wait_until, LogScanner,
};

const DEFAULT_EVIDENCE_ROOT: &str = "/mnt/disk/pando-sandbox-runtime-phase3/fork3/real-evidence";

struct RealEnv {
    p0: PathBuf,
    nydusd: PathBuf,
    firecracker: PathBuf,
}

fn executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn real_env() -> Option<RealEnv> {
    let require = std::env::var("AGENTVFS_FC_REQUIRE_REAL").as_deref() == Ok("1");
    let mut missing = Vec::new();
    for dev in ["/dev/kvm", "/dev/userfaultfd"] {
        if OpenOptions::new().read(true).write(true).open(dev).is_err() {
            missing.push(format!("{dev} missing or not read/write"));
        }
    }
    let p0 = std::env::var_os("AGENTVFS_FC_P0")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/mnt/disk/pando-sandbox-runtime-phase0/final0/p0"));
    for required in [
        p0.join("vmlinuz"),
        p0.join("boot.rafs"),
        p0.join("blobs"),
        p0.join("irfs2").join("bin").join("busybox"),
    ] {
        if !required.exists() {
            missing.push(format!("P0 fixture missing {}", required.display()));
        }
    }
    let nydusd = std::env::var_os("AGENTVFS_NYDUSD_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from("/mnt/disk/pando-sandbox-runtime-phase0/final0/target/release/nydusd")
        });
    if !executable_file(&nydusd) {
        missing.push(format!("nydusd missing {}", nydusd.display()));
    }
    let firecracker = std::env::var_os("AGENTVFS_FC_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(
                "/home/zzh/agentvfs-public/thirdparty/firecracker/build/cargo_target/release/firecracker",
            )
        });
    if !executable_file(&firecracker) {
        missing.push(format!("firecracker missing {}", firecracker.display()));
    }
    for tool in ["cpio", "gzip"] {
        let ok = std::process::Command::new(tool)
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !ok {
            missing.push(format!("{tool} not installed"));
        }
    }
    if !missing.is_empty() {
        let summary = format!("SKIP_REAL_FC_FORK: {}", missing.join("; "));
        if require {
            panic!("{summary}");
        }
        eprintln!("{summary}");
        return None;
    }
    Some(RealEnv {
        p0,
        nydusd,
        firecracker,
    })
}

fn short_root() -> PathBuf {
    std::env::var_os("AGENTVFS_FORK_LIVE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/mnt/disk/p3t/fk3"))
}

fn evidence_root() -> PathBuf {
    std::env::var_os("AGENTVFS_FORK_EVIDENCE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_EVIDENCE_ROOT))
}

struct ForkDir {
    path: PathBuf,
    transcript: Vec<String>,
}

impl ForkDir {
    fn new(name: &str) -> Self {
        let root = short_root();
        fs::create_dir_all(&root).expect("create short fork live root");
        let path = root.join(format!("{name}-{}", std::process::id()));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).expect("create fork work dir");
        Self {
            path,
            transcript: Vec::new(),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn log(&mut self, line: impl AsRef<str>) {
        self.transcript.push(line.as_ref().to_string());
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path.join("transcript.log"))
            .and_then(|mut file| writeln!(file, "{}", line.as_ref()));
    }

    fn finish(&mut self, name: &str, summary: Value) {
        let root = evidence_root().join(format!("{name}-{}", std::process::id()));
        let _ = fs::create_dir_all(&root);
        let _ = fs::write(
            root.join("transcript.log"),
            self.transcript.join("\n") + "\n",
        );
        let _ = fs::write(
            root.join("summary.json"),
            serde_json::to_vec_pretty(&summary).unwrap_or_default(),
        );
    }
}

impl Drop for ForkDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("keeping failed fork live dir: {}", self.path.display());
            return;
        }
        let keep = std::env::var_os("AGENTVFS_FORK_KEEP").is_some();
        if !keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn build_initramfs(env: &RealEnv, dir: &ForkDir) -> PathBuf {
    let irfs = dir.join("irfs");
    if irfs.exists() {
        fs::remove_dir_all(&irfs).expect("clean irfs");
    }
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(env.p0.join("irfs2"))
        .arg(&irfs)
        .status()
        .expect("copy irfs2");
    assert!(status.success(), "cp -a irfs2 failed");
    let init_path = irfs.join("init");
    fs::write(&init_path, include_str!("fixtures/guest-init.sh")).expect("write guest init");
    fs::set_permissions(&init_path, fs::Permissions::from_mode(0o755)).expect("chmod guest init");
    fs::create_dir_all(irfs.join("tmp")).expect("create irfs tmp");
    let initrd = dir.join("initramfs.cpio.gz");
    let script = format!(
        "cd '{}' && find . | cpio -o -H newc --quiet | gzip > '{}'",
        irfs.display(),
        initrd.display()
    );
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(&script)
        .status()
        .expect("pack initramfs");
    assert!(status.success(), "pack initramfs failed");
    initrd
}

fn build_parent_config(
    env: &RealEnv,
    dir: &ForkDir,
    initrd: &Path,
    bootstrap: &Path,
    pool_warm: u32,
    fork_serve: ForkServeMode,
    kill_grace_ms: u64,
) -> RuntimeConfigV1 {
    build_parent_config_at(
        env,
        dir.path(),
        initrd,
        bootstrap,
        pool_warm,
        fork_serve,
        kill_grace_ms,
    )
}

fn build_parent_config_at(
    env: &RealEnv,
    base: &Path,
    initrd: &Path,
    bootstrap: &Path,
    pool_warm: u32,
    fork_serve: ForkServeMode,
    kill_grace_ms: u64,
) -> RuntimeConfigV1 {
    let sandbox_dir = base.join("psb");
    let socket_dir = base.join("ps");
    let store = base.join("pstore");
    let cache_dir = base.join("pcache");
    let value = json!({
        "sandbox_dir": sandbox_dir.to_string_lossy(),
        "store": store.to_string_lossy(),
        "branch": "main",
        "bootstrap": bootstrap.to_string_lossy(),
        "nydusd": {
            "binary": env.nydusd.to_string_lossy(),
            "request_queues": 1,
            "entry_timeout_ms": 1000,
            "attr_timeout_ms": 1000,
            "blobs_dir": env.p0.join("blobs").to_string_lossy(),
            "cache_dir": cache_dir.to_string_lossy(),
        },
        "vmm": "firecracker",
        "firecracker": {
            "binary": env.firecracker.to_string_lossy(),
            "kernel_image": env.p0.join("vmlinuz").to_string_lossy(),
            "initrd": initrd.to_string_lossy(),
            "vcpu_count": 1,
            "mem_size_mib": 512,
        },
        "mem": {
            "capture": "live_deferred",
            "land": "deferred",
            "dirty": "union",
            "prefault": "required",
            "root_guard": "swap_clean",
            "sparse": true,
            "flatten_every": 16,
        },
        "socket_dir": socket_dir.to_string_lossy(),
        "agentvfs": {
            "fc_api_sock": socket_dir.join("fc.sock").to_string_lossy(),
        },
        "pool": {"fc_warm": pool_warm},
        "fork_serve": match fork_serve {
            ForkServeMode::Family => "family",
            ForkServeMode::PerChild => "per_child",
        },
        "timeouts": {
            "ready_ms": 30_000,
            "quiesce_ms": 30_000,
            "land_ms": 120_000,
            "operation_ms": 180_000,
        },
        "kill_escalation": {
            "term_grace_ms": kill_grace_ms.min(2_000),
            "kill_grace_ms": kill_grace_ms,
        },
    });
    parse_config(value)
}

fn child_config(
    parent: &RuntimeConfigV1,
    base: &Path,
    index: u32,
    pool_warm: u32,
) -> RuntimeConfigV1 {
    let mut config = parent.clone();
    config.sandbox_dir = base.join(format!("c{index}sb"));
    config.socket_dir = base.join(format!("c{index}s"));
    config.store = base.join(format!("c{index}store"));
    config.parent_store = Some(parent.store.clone());
    config.nydusd.cache_dir = Some(base.join(format!("c{index}cache")));
    config.agentvfs.fc_api_sock = Some(config.socket_dir.join("fc.sock"));
    config.pool.fc_warm = pool_warm;
    config.validate().expect("child config validates");
    config
}

fn open_service(state_dir: &Path, backend: Arc<FirecrackerBackend>) -> RuntimeService {
    let backend: Arc<dyn SandboxBackend> = backend;
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.to_path_buf(),
        backend,
    })
    .expect("open runtime service")
}

fn state_file_for(state_dir: &Path, sandbox_id: &str) -> PathBuf {
    let mut found = None;
    if let Ok(entries) = fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let path = entry.path().join("process-state.json");
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if value["sandbox_id"] == json!(sandbox_id) {
                found = Some(path);
            }
        }
    }
    found.unwrap_or_else(|| {
        panic!(
            "no process state file for {sandbox_id} under {}",
            state_dir.display()
        )
    })
}

fn process_state_value(state_dir: &Path, sandbox_id: &str) -> Value {
    let path = state_file_for(state_dir, sandbox_id);
    serde_json::from_slice(&fs::read(&path).expect("read state")).expect("parse state")
}

fn process_record_for(state_dir: &Path, sandbox_id: &str, role: &str) -> ProcessRecord {
    let value = process_state_value(state_dir, sandbox_id);
    let processes: Vec<ProcessRecord> =
        serde_json::from_value(value["processes"].clone()).expect("parse process records");
    processes
        .into_iter()
        .find(|record| record.role == role)
        .unwrap_or_else(|| panic!("no {role} process record for {sandbox_id}"))
}

fn fc_guest_paths(state_dir: &Path, sandbox_id: &str) -> (PathBuf, PathBuf, PathBuf) {
    let record = process_record_for(state_dir, sandbox_id, "firecracker");
    let extra = record.extra.expect("firecracker extra");
    (
        PathBuf::from(extra["fifo"].as_str().expect("fifo path")),
        PathBuf::from(extra["guest_log"].as_str().expect("guest_log path")),
        PathBuf::from(extra["fc_api_socket"].as_str().expect("fc api path")),
    )
}

fn record_extra_bool(state_dir: &Path, sandbox_id: &str, key: &str) -> bool {
    let record = process_record_for(state_dir, sandbox_id, "firecracker");
    record
        .extra
        .and_then(|extra| extra.get(key).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn expect_restore(receipt: Receipt) -> RestoreReceipt {
    match receipt {
        Receipt::Restore(receipt) => receipt,
        other => panic!("expected restore receipt, got {other:?}"),
    }
}

fn expect_rollback(receipt: Receipt) -> RollbackReceipt {
    match receipt {
        Receipt::Rollback(receipt) => receipt,
        other => panic!("expected rollback receipt, got {other:?}"),
    }
}

fn expect_fork(receipt: Receipt) -> ForkReceipt {
    match receipt {
        Receipt::Fork(receipt) => receipt,
        other => panic!("expected fork receipt, got {other:?}"),
    }
}

fn wait_guest_ready(log: &Path, timeout: Duration) {
    assert!(
        wait_until(timeout, || {
            fs::read_to_string(log)
                .map(|text| text.contains(GUEST_READY_MARKER))
                .unwrap_or(false)
        }),
        "guest ready marker missing in {}: {:?}",
        log.display(),
        fs::read_to_string(log).unwrap_or_default()
    );
}

fn read_quiesce_sidecar(parent_config: &RuntimeConfigV1, manifest: &Hash) -> (String, u64) {
    let path = parent_config
        .sandbox_dir
        .join(format!("vmstate-{}.quiesce.json", hash_to_hex(manifest)));
    let value: Value =
        serde_json::from_slice(&fs::read(&path).expect("read quiesce sidecar")).expect("json");
    (
        value["kind"].as_str().expect("kind").to_string(),
        value["seq"].as_u64().expect("seq"),
    )
}

fn fork_request(
    op_id: &str,
    parent: &SandboxHandle,
    target: &CheckpointRef,
    children: &[SandboxHandle],
) -> agentvfs::sandbox_runtime::RuntimeRequest {
    request(
        op_id,
        parent,
        OperationBody::Fork {
            parent: target.clone(),
            children: children.to_vec(),
        },
    )
}

fn child_checkpoint_ref(commit: Hash, manifest: Hash, generation: u64) -> CheckpointRef {
    CheckpointRef {
        commit,
        manifest: Some(manifest),
        generation,
    }
}

fn send_child_go(fifo: &Path, log: &Path, quiesce: &(String, u64), fork_len: u64) -> LogScanner {
    let (kind, seq) = quiesce;
    let seq = *seq;
    assert_eq!(kind, "drain", "expected DRAIN checkpoint quiesce");
    let mut scanner = LogScanner::from_end(log);
    // Caller-owned release line (Runtime fork never writes guest GO).
    guest_send(fifo, &format!("GO {seq} - fork:{fork_len}"));
    let ack = scanner
        .wait_for_prefix(&format!("GO_ACK seq={seq}"), Duration::from_secs(15))
        .unwrap_or_else(|| panic!("child did not acknowledge GO seq {seq}"));
    assert!(ack.contains(&format!("GO_ACK seq={seq}")), "{ack}");
    scanner
}

fn assert_no_workdir_processes(dir: &ForkDir) {
    let needle = dir.path().to_string_lossy().to_string();
    let leaked = wait_until(Duration::from_secs(4), || {
        let mut found = Vec::new();
        for entry in fs::read_dir("/proc").expect("read /proc").flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            let args: Vec<String> = raw
                .split(|byte| *byte == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect();
            let Some(argv0) = args.first() else {
                continue;
            };
            let binary = Path::new(argv0)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !matches!(binary, "nydusd" | "firecracker" | "memsnap") {
                continue;
            }
            if args.iter().any(|arg| arg.contains(&needle)) {
                found.push(format!("{pid}:{binary}"));
            }
        }
        if found.is_empty() {
            return true;
        }
        eprintln!("leaked fork processes: {found:?}");
        false
    });
    assert!(
        leaked,
        "fork workdir processes leaked for {}",
        dir.path().display()
    );
}

fn assert_socket_absent(path: &Path) {
    assert!(
        !fs::symlink_metadata(path)
            .map(|meta| {
                use std::os::unix::fs::FileTypeExt;
                meta.file_type().is_socket() || meta.file_type().is_fifo() || meta.is_file()
            })
            .unwrap_or(false),
        "path {} leaked",
        path.display()
    );
}

fn process_record_identity(state_dir: &Path, sandbox_id: &str, role: &str) -> ProcessIdentity {
    process_record_for(state_dir, sandbox_id, role)
        .identity
        .expect("identity")
}

fn pin_live_locked(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

fn pool_state_path(config: &RuntimeConfigV1, handle: &SandboxHandle) -> PathBuf {
    let digest =
        blake3::hash(format!("{}:{}", handle.sandbox_id.as_str(), handle.generation).as_bytes())
            .to_hex();
    config
        .socket_dir
        .join("pool")
        .join(format!("sb-{}", &digest.as_str()[..16]))
        .join("process-state.json")
}

fn warm_slots(config: &RuntimeConfigV1, handle: &SandboxHandle) -> Vec<(u32, u64, PathBuf)> {
    let path = pool_state_path(config, handle);
    let value: Value = serde_json::from_slice(&fs::read(&path).expect("read pool state"))
        .expect("parse pool state");
    let processes: Vec<ProcessRecord> =
        serde_json::from_value(value["processes"].clone()).expect("pool processes");
    processes
        .into_iter()
        .filter(|record| record.role == "firecracker-warm")
        .filter_map(|record| {
            let identity = record.identity?;
            let socket = record.socket?;
            Some((identity.pid, identity.start_time_ticks, socket))
        })
        .collect()
}

/// True once the whole thread group has exited: a zombie leader with worker
/// threads still draining is not enough (pidfd waitid still reports running).
fn process_thread_group_exited(identity: &ProcessIdentity) -> bool {
    match observe_process(identity) {
        Ok(ProcessObservation::Zombie { .. }) => {
            match fs::read_dir(format!("/proc/{}/task", identity.pid)) {
                Ok(entries) => entries.flatten().count() <= 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            }
        }
        Ok(ProcessObservation::Gone | ProcessObservation::PidReused { .. }) => true,
        _ => false,
    }
}

fn kill_and_wait_gone(pid: u32) {
    kill_pid(pid, libc::SIGKILL);
    assert!(
        wait_until(Duration::from_secs(5), || {
            match process_identity(pid) {
                Ok(identity) => process_thread_group_exited(&identity),
                Err(_) => true,
            }
        }),
        "pid {pid} still running after SIGKILL"
    );
}

fn wait_killed(identity: ProcessIdentity) {
    assert!(
        wait_until(Duration::from_secs(5), || {
            process_thread_group_exited(&identity)
        }),
        "pid {} still running after SIGKILL",
        identity.pid
    );
}

fn wait_identity_not_running(identity: ProcessIdentity) {
    assert!(
        wait_until(Duration::from_secs(5), || matches!(
            observe_process(&identity),
            Ok(observation)
                if !matches!(
                    observation,
                    ProcessObservation::Running { .. } | ProcessObservation::Zombie { .. }
                )
        )),
        "pid {} still alive",
        identity.pid
    );
}

fn stop_sandbox(service: &RuntimeService, op_id: &str, sandbox: &SandboxHandle) {
    expect_lifecycle(expect_ok(service.handle_request(request(
        op_id,
        sandbox,
        OperationBody::Stop,
    ))));
}

fn checkpoint_sandbox(
    service: &RuntimeService,
    op_id: &str,
    sandbox: &SandboxHandle,
) -> agentvfs::sandbox_runtime::CheckpointReceipt {
    match expect_ok(service.handle_request(request(op_id, sandbox, OperationBody::Checkpoint))) {
        Receipt::Checkpoint(receipt) => {
            receipt.validate(CaptureMode::LiveDeferred).unwrap();
            receipt
        }
        other => panic!("expected checkpoint receipt, got {other:?}"),
    }
}

fn fork_children(
    service: &RuntimeService,
    op_id: &str,
    parent: &SandboxHandle,
    target: &CheckpointRef,
    children: &[SandboxHandle],
) -> ForkReceipt {
    let receipt = expect_fork(expect_ok(
        service.handle_request(fork_request(op_id, parent, target, children)),
    ));
    receipt.validate().expect("fork receipt validates");
    receipt
}

fn load_test_parent(
    _env: &RealEnv,
    _dir: &ForkDir,
    parent_config: &RuntimeConfigV1,
    state_dir: &Path,
) -> (
    Arc<FirecrackerBackend>,
    RuntimeService,
    SandboxHandle,
    PathBuf,
    PathBuf,
    LogScanner,
) {
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(state_dir, Arc::clone(&backend));
    let parent = handle("sb-parent", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-create",
        &parent,
        OperationBody::Create {
            config: Box::new(parent_config.clone()),
        },
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-start",
        &parent,
        OperationBody::Start,
    ))));
    let (fifo, log, _) = fc_guest_paths(state_dir, "sb-parent");
    wait_guest_ready(&log, Duration::from_secs(20));
    let mut scanner = LogScanner::from_end(&log);
    guest_ping(&fifo, &mut scanner, Duration::from_secs(10));
    (backend, service, parent, fifo, log, scanner)
}

#[test]
fn real_kvm_live_fork_child_failure_isolated_parent_continues() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fi");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "FAILURE_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "FAILURE_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_target = child_checkpoint_ref(root.commit.unwrap(), root.manifest.unwrap(), 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root.manifest.unwrap());

    // One child gets a Firecracker binary that exits immediately; the other
    // is a normal child. Pre-create both with typed Create requests.
    let bad_child = handle("sb-bad", 1);
    let good_child = handle("sb-good", 1);
    let mut bad_cfg = child_config(&parent_config, dir.path(), 0, 0);
    let bad_fc = dir.join("bad-fc");
    fs::write(&bad_fc, "#!/bin/sh\nexit 1\n").expect("write bad fc");
    fs::set_permissions(&bad_fc, fs::Permissions::from_mode(0o755)).unwrap();
    bad_cfg.firecracker.as_mut().unwrap().binary = bad_fc;
    let good_cfg = child_config(&parent_config, dir.path(), 1, 0);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "bad-create",
        &bad_child,
        OperationBody::Create {
            config: Box::new(bad_cfg.clone()),
        },
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "good-create",
        &good_child,
        OperationBody::Create {
            config: Box::new(good_cfg.clone()),
        },
    ))));

    let fork = fork_children(
        &service,
        "p-fork",
        &parent,
        &root_target,
        &[bad_child.clone(), good_child.clone()],
    );
    assert_eq!(fork.children.len(), 2);
    assert_eq!(fork.children[0].handle, bad_child);
    assert!(
        matches!(fork.children[0].outcome, ChildForkOutcome::Failed { .. }),
        "bad child must fail: {:?}",
        fork.children[0].outcome
    );
    assert_eq!(fork.children[1].handle, good_child);
    assert!(
        matches!(fork.children[1].outcome, ChildForkOutcome::Loaded { .. }),
        "good child must load: {:?}",
        fork.children[1].outcome
    );
    assert!(
        fork.family_serve.is_some(),
        "family serve remains for the loaded sibling"
    );

    let bad_status = expect_status(expect_ok(service.handle_request(request(
        "bad-status",
        &bad_child,
        OperationBody::Status,
    ))));
    assert_eq!(bad_status.state, SandboxState::Failed);
    assert!(bad_status.last_published.is_none());
    // Failed child has no leaked sockets/FIFO.
    let bad_sockets = bad_cfg.derived_sockets().unwrap();
    assert_socket_absent(&bad_sockets.vhost);
    assert_socket_absent(&bad_sockets.nydusd_api);
    assert_socket_absent(&bad_sockets.firecracker_api);
    assert_socket_absent(&bad_cfg.socket_dir.join("srv.sock"));
    assert_socket_absent(&bad_cfg.socket_dir.join("srvb.sock"));
    assert_socket_absent(&bad_cfg.sandbox_dir.join("fifo"));

    // Parent and loaded sibling continue.
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    let parent_status = expect_status(expect_ok(service.handle_request(request(
        "p-status",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(parent_status.state, SandboxState::Running);
    let (good_fifo, good_log, _) = fc_guest_paths(&state_dir, "sb-good");
    let mut good_scanner = send_child_go(&good_fifo, &good_log, &quiesce, 2);
    guest_ping(&good_fifo, &mut good_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &good_fifo,
            &mut good_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "FAILURE_ROOT"
    );
    assert_eq!(
        guest_ram_get(
            &good_fifo,
            &mut good_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "FAILURE_RAM"
    );

    stop_sandbox(&service, "good-stop", &good_child);
    stop_sandbox(&service, "p-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-failure-isolation",
        json!({
            "test": "real_kvm_live_fork_child_failure_isolated_parent_continues",
            "children": fork.children.iter().map(|c| json!({
                "sandbox_id": c.handle.sandbox_id.as_str(),
                "outcome": match &c.outcome {
                    ChildForkOutcome::Loaded { .. } => "loaded",
                    ChildForkOutcome::Failed { .. } => "failed",
                },
                "load_us": c.load_us,
            })).collect::<Vec<_>>(),
            "family_serve": fork.family_serve,
            "timings_us": fork.timings_us,
        }),
    );
}

#[test]
fn real_kvm_live_fork_per_child_serve_and_layered_restore() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fp");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::PerChild,
        3_000,
    );
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "PERCHILD_ROOT",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let child = handle("sb-pc", 1);
    let child_cfg = child_config(&parent_config, dir.path(), 0, 0);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c-create",
        &child,
        OperationBody::Create {
            config: Box::new(child_cfg.clone()),
        },
    ))));
    let fork = fork_children(&service, "p-fork", &parent, &root_target, &[child.clone()]);
    assert!(
        fork.family_serve.is_none(),
        "per_child mode has no shared family identity"
    );
    assert!(matches!(
        fork.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let serve_record = process_record_for(&state_dir, "sb-pc", "serve");
    assert_eq!(
        serve_record.status,
        agentvfs::sandbox_runtime_process::ProcessStateStatus::Running
    );
    let serve_identity = serve_record.identity.expect("serve identity");
    let serve_pid = serve_identity.pid;
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-pc");
    let mut c_scanner = send_child_go(&c_fifo, &c_log, &quiesce, 1);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PERCHILD_ROOT"
    );
    guest_write(
        &c_fifo,
        &mut c_scanner,
        "/pc.txt",
        "PERCHILD_VALUE",
        Duration::from_secs(10),
    );
    let diff = checkpoint_sandbox(&service, "c-diff", &child);
    let diff_commit = diff.commit.unwrap();
    let diff_manifest = diff.manifest.unwrap();
    // Restore the child from its own layered Diff.
    let restore = expect_restore(expect_ok(service.handle_request(request(
        "c-restore",
        &child,
        OperationBody::Restore {
            target: child_checkpoint_ref(diff_commit, diff_manifest, 1),
        },
    ))));
    restore.validate().unwrap();
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-pc");
    wait_until(Duration::from_secs(3), || Path::new(&c_fifo).exists());
    let mut c_scanner2 = LogScanner::from_end(&c_log);
    guest_ping(&c_fifo, &mut c_scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(&c_fifo, &mut c_scanner2, "/pc.txt", Duration::from_secs(10)),
        "PERCHILD_VALUE"
    );
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner2,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PERCHILD_ROOT"
    );

    stop_sandbox(&service, "c-stop", &child);
    wait_identity_not_running(serve_identity);
    stop_sandbox(&service, "p-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-per-child-serve",
        json!({
            "test": "real_kvm_live_fork_per_child_serve_and_layered_restore",
            "family_serve": fork.family_serve,
            "serve_pid": serve_pid,
            "diff_commit": hash_to_hex(&diff_commit),
            "diff_manifest": hash_to_hex(&diff_manifest),
            "timings_us": fork.timings_us,
        }),
    );
}

fn run_cow_fork_private_diff_restore_and_cleanup(fork_serve: ForkServeMode) {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("cow");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let mut parent_config =
        build_parent_config(&env, &dir, &initrd, &bootstrap, 0, fork_serve, 3_000);
    parent_config.mem.backend = Some(MemoryBackendV1::CowAdaptive);
    parent_config.mem.prefault = Some(PrefaultMode::OptOut);
    parent_config.firecracker.as_mut().unwrap().vcpu_count = 2;
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "COW_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "COW_RAM",
        "COW_PARENT_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-cow-root", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let child_a = handle("sb-cow-a", 1);
    let child_b = handle("sb-cow-b", 1);
    let cfg_a = child_config(&parent_config, dir.path(), 0, 0);
    let cfg_b = child_config(&parent_config, dir.path(), 1, 0);
    for (op, child, config) in [
        ("cow-a-create", &child_a, &cfg_a),
        ("cow-b-create", &child_b, &cfg_b),
    ] {
        expect_lifecycle(expect_ok(service.handle_request(request(
            op,
            child,
            OperationBody::Create {
                config: Box::new(config.clone()),
            },
        ))));
    }
    let fork = fork_children(
        &service,
        "p-cow-fork",
        &parent,
        &root_target,
        &[child_a.clone(), child_b.clone()],
    );
    if fork_serve == ForkServeMode::PerChild {
        assert!(fork.family_serve.is_none());
    } else {
        assert!(fork.family_serve.is_some());
    }
    assert!(fork
        .children
        .iter()
        .all(|child| matches!(child.outcome, ChildForkOutcome::Loaded { .. })));
    let serve_a = process_record_identity(&state_dir, "sb-cow-a", "serve");
    let serve_b = process_record_identity(&state_dir, "sb-cow-b", "serve");
    let (a_fifo, a_log, _) = fc_guest_paths(&state_dir, "sb-cow-a");
    let (b_fifo, b_log, _) = fc_guest_paths(&state_dir, "sb-cow-b");
    let mut a_scanner = send_child_go(&a_fifo, &a_log, &quiesce, 2);
    let mut b_scanner = send_child_go(&b_fifo, &b_log, &quiesce, 2);
    guest_ping(&a_fifo, &mut a_scanner, Duration::from_secs(10));
    guest_ping(&b_fifo, &mut b_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &a_fifo,
            &mut a_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "COW_ROOT"
    );
    assert_eq!(
        guest_read(
            &b_fifo,
            &mut b_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "COW_ROOT"
    );
    guest_write(
        &a_fifo,
        &mut a_scanner,
        "/private.txt",
        "COW_PRIVATE_A",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &a_fifo,
        &mut a_scanner,
        "COW_RAM",
        "COW_PRIVATE_RAM_A",
        Duration::from_secs(10),
    );
    assert_eq!(
        guest_ram_get(&b_fifo, &mut b_scanner, "COW_RAM", Duration::from_secs(10)),
        "COW_PARENT_RAM"
    );
    assert_eq!(
        guest_read(
            &b_fifo,
            &mut b_scanner,
            "/private.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );
    let export_a = agentvfs::cow::CowChildExport::open_at(serve_a.pid, 0, 512 * 1024 * 1024)
        .expect("open child A COW state");
    let export_b = agentvfs::cow::CowChildExport::open_at(
        serve_b.pid,
        if fork_serve == ForkServeMode::Family {
            1
        } else {
            0
        },
        512 * 1024 * 1024,
    )
    .expect("open child B COW state");
    let copy_ups_a = export_a.copy_ups().unwrap();
    let copy_ups_b = export_b.copy_ups().unwrap();
    assert!(copy_ups_a > 0);
    assert!(copy_ups_b > 0);
    assert_ne!(
        export_a.dirty_log_json().unwrap(),
        export_b.dirty_log_json().unwrap()
    );

    let diff = checkpoint_sandbox(&service, "cow-a-diff", &child_a);
    let diff_commit = diff.commit.unwrap();
    let diff_manifest = diff.manifest.unwrap();
    assert!(diff
        .runtime_compat
        .as_ref()
        .unwrap()
        .machine
        .contains("cow_adaptive_v1"));
    let head = manifest_head(&MemStore::open(&cfg_a.store).unwrap(), &diff_manifest).unwrap();
    assert_eq!(head.parent, Some(root_manifest));
    let restore = expect_restore(expect_ok(service.handle_request(request(
        "cow-a-restore",
        &child_a,
        OperationBody::Restore {
            target: child_checkpoint_ref(diff_commit, diff_manifest, 1),
        },
    ))));
    restore.validate().unwrap();
    let (a_fifo, a_log, _) = fc_guest_paths(&state_dir, "sb-cow-a");
    let mut a_restore_scanner = LogScanner::from_end(&a_log);
    guest_ping(&a_fifo, &mut a_restore_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &a_fifo,
            &mut a_restore_scanner,
            "/private.txt",
            Duration::from_secs(10)
        ),
        "COW_PRIVATE_A"
    );
    assert_eq!(
        guest_ram_get(
            &a_fifo,
            &mut a_restore_scanner,
            "COW_RAM",
            Duration::from_secs(10)
        ),
        "COW_PRIVATE_RAM_A"
    );
    guest_write(
        &a_fifo,
        &mut a_restore_scanner,
        "/private-two.txt",
        "COW_PRIVATE_TWO",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &a_fifo,
        &mut a_restore_scanner,
        "COW_RAM",
        "COW_PRIVATE_RAM_TWO",
        Duration::from_secs(10),
    );
    let diff_two = checkpoint_sandbox(&service, "cow-a-diff-two", &child_a);
    let diff_two_commit = diff_two.commit.unwrap();
    let diff_two_manifest = diff_two.manifest.unwrap();
    let head_two =
        manifest_head(&MemStore::open(&cfg_a.store).unwrap(), &diff_two_manifest).unwrap();
    assert_eq!(head_two.parent, Some(diff_manifest));
    let restore_two = expect_restore(expect_ok(service.handle_request(request(
        "cow-a-restore-two",
        &child_a,
        OperationBody::Restore {
            target: child_checkpoint_ref(diff_two_commit, diff_two_manifest, 1),
        },
    ))));
    restore_two.validate().unwrap();
    let (a_fifo, a_log, _) = fc_guest_paths(&state_dir, "sb-cow-a");
    let mut a_restore_two_scanner = LogScanner::from_end(&a_log);
    guest_ping(&a_fifo, &mut a_restore_two_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &a_fifo,
            &mut a_restore_two_scanner,
            "/private-two.txt",
            Duration::from_secs(10)
        ),
        "COW_PRIVATE_TWO"
    );
    assert_eq!(
        guest_ram_get(
            &a_fifo,
            &mut a_restore_two_scanner,
            "COW_RAM",
            Duration::from_secs(10)
        ),
        "COW_PRIVATE_RAM_TWO"
    );

    stop_sandbox(&service, "cow-a-stop", &child_a);
    stop_sandbox(&service, "cow-b-stop", &child_b);
    wait_identity_not_running(serve_a);
    wait_identity_not_running(serve_b);
    stop_sandbox(&service, "p-cow-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "cow-fork-private-diff-restore",
        json!({
            "test": "real_kvm_live_cow_fork_private_diff_restore_and_cleanup",
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "diff_commit": hash_to_hex(&diff_commit),
            "diff_manifest": hash_to_hex(&diff_manifest),
            "diff_two_commit": hash_to_hex(&diff_two_commit),
            "diff_two_manifest": hash_to_hex(&diff_two_manifest),
            "copy_ups_a": copy_ups_a,
            "copy_ups_b": copy_ups_b,
            "timings_us": fork.timings_us,
        }),
    );
}

#[test]
fn real_kvm_live_cow_fork_private_diff_restore_and_cleanup() {
    run_cow_fork_private_diff_restore_and_cleanup(ForkServeMode::PerChild);
}

#[test]
fn real_kvm_live_cow_family_private_diff_restore_and_cleanup() {
    run_cow_fork_private_diff_restore_and_cleanup(ForkServeMode::Family);
}

fn run_cow_crash_resume(fork_serve: ForkServeMode, stop_unrecovered_sibling: bool) {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new(match fork_serve {
        ForkServeMode::PerChild => "cwr",
        ForkServeMode::Family => "cwf",
    });
    let _initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let state_dir = dir.join("state");
    let helper_log = dir.join("cow-crash-helper.log");
    let mut helper = Command::new(std::env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "fork_live::fork_cow_crash_resume_helper",
        ])
        .env("AGENTVFS_FORK_COW_CRASH_DIR", dir.path())
        .env(
            "AGENTVFS_FORK_COW_CRASH_MODE",
            match fork_serve {
                ForkServeMode::PerChild => "per_child",
                ForkServeMode::Family => "family",
            },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&helper_log)
                .expect("helper log"),
        ))
        .stderr(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dir.join("cow-crash-helper.err"))
                .expect("helper err"),
        ))
        .spawn()
        .expect("spawn COW crash helper");
    let ready_path = dir.join("cow-crash-ready.json");
    assert!(wait_until(Duration::from_secs(120), || {
        ready_path.exists() || matches!(helper.try_wait(), Ok(Some(_)))
    }));
    assert!(
        ready_path.exists(),
        "COW crash helper did not set up; log: {}; err: {}",
        fs::read_to_string(&helper_log).unwrap_or_default(),
        fs::read_to_string(dir.join("cow-crash-helper.err")).unwrap_or_default()
    );
    let ready: Value =
        serde_json::from_slice(&fs::read(&ready_path).expect("read ready")).expect("parse ready");
    let root_commit =
        agentvfs::hash::hex_to_hash_strict(ready["root_commit"].as_str().expect("root commit"))
            .expect("root commit hex");
    let root_manifest = agentvfs::hash::hex_to_hash_strict(
        ready["root_manifest"].as_str().expect("root manifest"),
    )
    .expect("root manifest hex");
    assert!(ready["seed_build_us"].as_u64().expect("seed build") > 0);
    if fork_serve == ForkServeMode::Family {
        assert_eq!(ready["prewarm_claimed"], json!(true));
        for (sandbox_id, pair_index) in [("sb-cow-a", 0), ("sb-cow-b", 1)] {
            let record = process_record_for(&state_dir, sandbox_id, "serve");
            let extra = record.extra.expect("family serve extra");
            assert_eq!(extra["pair_index"], json!(pair_index));
            assert!(extra["pair_count"].as_u64().expect("pair count") >= 2);
        }
    }

    let child_a = handle("sb-cow-a", 1);
    let child_b = handle("sb-cow-b", 1);
    let identities = |sandbox_id: &str| {
        ["firecracker", "nydusd", "serve"]
            .map(|role| process_record_identity(&state_dir, sandbox_id, role))
    };
    let a_identities = identities("sb-cow-a");
    let b_identities = identities("sb-cow-b");
    if fork_serve == ForkServeMode::Family {
        assert_eq!(a_identities[2], b_identities[2]);
    } else {
        assert_ne!(a_identities[2], b_identities[2]);
    }
    let parent_identities = ["firecracker", "nydusd"]
        .map(|role| process_record_identity(&state_dir, "sb-parent", role));
    let parent_seed = state_process_value_identity(&state_dir, "sb-parent", "serve");

    kill_pid(helper.id(), libc::SIGKILL);
    assert!(!helper.wait().expect("wait crashed helper").success());
    for identity in a_identities
        .iter()
        .chain(b_identities.iter())
        .chain(parent_identities.iter())
    {
        assert!(matches!(
            observe_process(identity).expect("observe orphan"),
            ProcessObservation::Running { .. }
        ));
    }

    let a_state_path = state_file_for(&state_dir, "sb-cow-a");
    let original_a_state = fs::read(&a_state_path).expect("read original child state");
    let mut injected_a_state = process_state_value(&state_dir, "sb-cow-a");
    if fork_serve == ForkServeMode::Family {
        for process in injected_a_state["processes"]
            .as_array_mut()
            .expect("process array")
        {
            if process["key"] == json!("serve") {
                process["extra"]["pair_index"] = json!(99);
            }
        }
    } else {
        injected_a_state["cache"]["config"]["firecracker"]["vcpu_count"] = json!(1);
    }
    fs::write(&a_state_path, serde_json::to_vec(&injected_a_state).unwrap())
        .expect("inject recovery failure");
    let backend_bad = Arc::new(FirecrackerBackend::new());
    let service_bad = open_service(&state_dir, Arc::clone(&backend_bad));
    expect_error(service_bad.handle_request(request(
        "cow-crash-rejected-recover-a",
        &child_a,
        OperationBody::Recover,
    )));
    drop(service_bad);
    drop(backend_bad);
    for identity in a_identities.iter().chain(b_identities.iter()) {
        assert!(
            matches!(
                observe_process(identity).expect("observe process after rejected adoption"),
                ProcessObservation::Running { .. }
            ),
            "failed adoption must not kill pid {}",
            identity.pid
        );
    }
    fs::write(&a_state_path, original_a_state).expect("restore child state");

    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = Arc::new(open_service(&state_dir, Arc::clone(&backend2)));
    if stop_unrecovered_sibling {
        assert_eq!(fork_serve, ForkServeMode::Family);
        let recovered = expect_recovery(expect_ok(service2.handle_request(request(
            "cow-crash-recover-a-before-sibling-stop",
            &child_a,
            OperationBody::Recover,
        ))));
        assert_eq!(recovered.head, Some(root_commit));
        stop_sandbox(&service2, "cow-crash-stop-unrecovered-b", &child_b);
        wait_identity_not_running(b_identities[0]);
        wait_identity_not_running(b_identities[1]);
        for identity in a_identities {
            assert!(
                matches!(
                    observe_process(&identity).expect("observe recovered child and family"),
                    ProcessObservation::Running { .. }
                ),
                "recovered child/family pid {} is no longer running",
                identity.pid
            );
        }
        let (a_fifo, a_log, _) = fc_guest_paths(&state_dir, "sb-cow-a");
        let mut a_scanner = LogScanner::from_end(&a_log);
        guest_ping(&a_fifo, &mut a_scanner, Duration::from_secs(10));
        assert_eq!(
            guest_read(
                &a_fifo,
                &mut a_scanner,
                "/private.txt",
                Duration::from_secs(10)
            ),
            "COW_PRIVATE_A"
        );
        assert_eq!(
            guest_ram_get(&a_fifo, &mut a_scanner, "COW_RAM", Duration::from_secs(10)),
            "COW_PRIVATE_RAM_A"
        );
        let diff = checkpoint_sandbox(&service2, "cow-crash-sibling-stop-diff-a", &child_a);
        let head = manifest_head(
            &MemStore::open(&dir.join("c0store")).expect("open child store"),
            &diff.manifest.expect("diff manifest"),
        )
        .expect("diff head");
        assert_eq!(head.parent, Some(root_manifest));
        stop_sandbox(&service2, "cow-crash-sibling-stop-a", &child_a);
        for identity in a_identities {
            wait_identity_not_running(identity);
        }
        for identity in parent_identities
            .into_iter()
            .chain(parent_seed.into_iter())
        {
            kill_and_wait_gone(identity.pid);
        }
        assert_no_workdir_processes(&dir);
        dir.finish(
            "cow-crash-resume",
            json!({
                "test": "real_kvm_cow_family_recover_stop_unrecovered_sibling",
                "fork_serve": "family",
                "root_commit": hash_to_hex(&root_commit),
                "resumed_commit": hash_to_hex(&diff.commit.expect("resumed commit")),
                "a_identities": a_identities,
                "b_identities": b_identities,
                "seed_build_us": ready["seed_build_us"],
                "prewarm_claimed": ready["prewarm_claimed"],
                "unrecovered_sibling_stop_preserved_family": true,
            }),
        );
        return;
    }
    if fork_serve == ForkServeMode::Family {
        let service_a = Arc::clone(&service2);
        let child_a_request = child_a.clone();
        let service_b = Arc::clone(&service2);
        let child_b_request = child_b.clone();
        let recover_a = std::thread::spawn(move || {
            service_a.handle_request(request(
                "cow-crash-concurrent-recover-a",
                &child_a_request,
                OperationBody::Recover,
            ))
        });
        let recover_b = std::thread::spawn(move || {
            service_b.handle_request(request(
                "cow-crash-concurrent-recover-b",
                &child_b_request,
                OperationBody::Recover,
            ))
        });
        for (response, child, expected) in [
            (recover_a.join().expect("join recover A"), &child_a, a_identities),
            (recover_b.join().expect("join recover B"), &child_b, b_identities),
        ] {
            let recovered = expect_recovery(expect_ok(response));
            assert_eq!(recovered.head, Some(root_commit));
            assert_eq!(identities(child.sandbox_id.as_str()), expected);
        }
    } else {
        for (op, child, expected) in [
            ("cow-crash-recover-a", &child_a, a_identities),
            ("cow-crash-recover-b", &child_b, b_identities),
        ] {
            let recovered = expect_recovery(expect_ok(service2.handle_request(request(
                op,
                child,
                OperationBody::Recover,
            ))));
            assert_eq!(recovered.head, Some(root_commit));
            let actual = identities(child.sandbox_id.as_str());
            assert_eq!(actual, expected, "recover must preserve process identities");
        }
    }
    assert_eq!(backend2.tracked_runtime_count(), 2);

    let (a_fifo, a_log, _) = fc_guest_paths(&state_dir, "sb-cow-a");
    let (b_fifo, b_log, _) = fc_guest_paths(&state_dir, "sb-cow-b");
    let mut a_scanner = LogScanner::from_end(&a_log);
    let mut b_scanner = LogScanner::from_end(&b_log);
    guest_ping(&a_fifo, &mut a_scanner, Duration::from_secs(10));
    guest_ping(&b_fifo, &mut b_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &a_fifo,
            &mut a_scanner,
            "/private.txt",
            Duration::from_secs(10)
        ),
        "COW_PRIVATE_A"
    );
    assert_eq!(
        guest_read(
            &b_fifo,
            &mut b_scanner,
            "/private.txt",
            Duration::from_secs(10)
        ),
        "COW_PRIVATE_B"
    );
    assert_eq!(
        guest_ram_get(&a_fifo, &mut a_scanner, "COW_RAM", Duration::from_secs(10)),
        "COW_PRIVATE_RAM_A"
    );
    assert_eq!(
        guest_ram_get(&b_fifo, &mut b_scanner, "COW_RAM", Duration::from_secs(10)),
        "COW_PRIVATE_RAM_B"
    );
    guest_write(
        &a_fifo,
        &mut a_scanner,
        "/after-resume.txt",
        "COW_AFTER_RESUME_A",
        Duration::from_secs(10),
    );
    let diff = checkpoint_sandbox(&service2, "cow-crash-diff-a", &child_a);
    let diff_head = manifest_head(
        &MemStore::open(&dir.join("c0store")).expect("open child store"),
        &diff.manifest.expect("diff manifest"),
    )
    .expect("diff head");
    assert_eq!(diff_head.parent, Some(root_manifest));
    let status = expect_status(expect_ok(service2.handle_request(request(
        "cow-crash-status-a",
        &child_a,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(
        identities("sb-cow-a"),
        a_identities,
        "checkpoint after resume must not restart processes"
    );

    stop_sandbox(&service2, "cow-crash-stop-a", &child_a);
    wait_identity_not_running(a_identities[0]);
    wait_identity_not_running(a_identities[1]);
    assert!(matches!(
        observe_process(&b_identities[2]).expect("observe surviving family"),
        ProcessObservation::Running { .. }
    ));
    let mut b_after_a_stop = LogScanner::from_end(&b_log);
    guest_ping(&b_fifo, &mut b_after_a_stop, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &b_fifo,
            &mut b_after_a_stop,
            "/private.txt",
            Duration::from_secs(10)
        ),
        "COW_PRIVATE_B"
    );
    stop_sandbox(&service2, "cow-crash-stop-b", &child_b);
    for identity in b_identities {
        wait_identity_not_running(identity);
    }
    if fork_serve == ForkServeMode::PerChild {
        wait_identity_not_running(a_identities[2]);
    }

    for identity in parent_identities.into_iter().chain(parent_seed.into_iter()) {
        kill_and_wait_gone(identity.pid);
    }
    assert_no_workdir_processes(&dir);
    dir.finish(
        "cow-crash-resume",
        json!({
            "test": "real_kvm_cow_crash_resume",
            "fork_serve": match fork_serve {
                ForkServeMode::PerChild => "per_child",
                ForkServeMode::Family => "family",
            },
            "root_commit": hash_to_hex(&root_commit),
            "resumed_commit": hash_to_hex(&diff.commit.expect("resumed commit")),
            "a_identities": a_identities,
            "b_identities": b_identities,
            "seed_build_us": ready["seed_build_us"],
            "prewarm_claimed": ready["prewarm_claimed"],
            "rejected_adoption_preserved_processes": true,
            "concurrent_family_recover": fork_serve == ForkServeMode::Family,
        }),
    );
}

#[test]
fn real_kvm_cow_per_child_crash_resume() {
    run_cow_crash_resume(ForkServeMode::PerChild, false);
}

#[test]
fn real_kvm_cow_family_crash_resume() {
    run_cow_crash_resume(ForkServeMode::Family, false);
}

#[test]
fn real_kvm_cow_family_recover_stop_unrecovered_sibling() {
    run_cow_crash_resume(ForkServeMode::Family, true);
}

#[test]
#[ignore]
fn fork_cow_crash_resume_helper() {
    let Ok(base) = std::env::var("AGENTVFS_FORK_COW_CRASH_DIR").map(PathBuf::from) else {
        return;
    };
    let fork_serve = match std::env::var("AGENTVFS_FORK_COW_CRASH_MODE").as_deref() {
        Ok("family") => ForkServeMode::Family,
        _ => ForkServeMode::PerChild,
    };
    let Some(env) = real_env() else {
        return;
    };
    let initrd = base.join("initramfs.cpio.gz");
    let bootstrap = base.join("boot.rafs");
    let mut parent_config =
        build_parent_config_at(&env, &base, &initrd, &bootstrap, 0, fork_serve, 3_000);
    parent_config.mem.backend = Some(MemoryBackendV1::CowAdaptive);
    parent_config.mem.prefault = Some(PrefaultMode::OptOut);
    parent_config.firecracker.as_mut().unwrap().vcpu_count = 2;
    let state_dir = base.join("state");
    let helper_dir = ForkDir {
        path: base.clone(),
        transcript: Vec::new(),
    };
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &helper_dir, &parent_config, &state_dir);
    std::mem::forget(helper_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "COW_CRASH_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "COW_RAM",
        "COW_CRASH_PARENT_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "cow-crash-root", &parent);
    let root_commit = root.commit.expect("root commit");
    let root_manifest = root.manifest.expect("root manifest");
    let target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let seed_serve = if fork_serve == ForkServeMode::Family {
        assert!(wait_until(Duration::from_secs(30), || {
            state_process_value_identity(&state_dir, "sb-parent", "serve").is_some()
        }));
        state_process_value_identity(&state_dir, "sb-parent", "serve")
    } else {
        None
    };
    let child_a = handle("sb-cow-a", 1);
    let child_b = handle("sb-cow-b", 1);
    let cfg_a = child_config(&parent_config, &base, 0, 0);
    let cfg_b = child_config(&parent_config, &base, 1, 0);
    for (op, child, config) in [
        ("cow-crash-create-a", &child_a, &cfg_a),
        ("cow-crash-create-b", &child_b, &cfg_b),
    ] {
        expect_lifecycle(expect_ok(service.handle_request(request(
            op,
            child,
            OperationBody::Create {
                config: Box::new(config.clone()),
            },
        ))));
    }
    let fork = fork_children(
        &service,
        "cow-crash-fork",
        &parent,
        &target,
        &[child_a, child_b],
    );
    assert!(
        fork.children
            .iter()
            .all(|child| matches!(child.outcome, ChildForkOutcome::Loaded { .. })),
        "COW crash fork failed: {fork:?}"
    );
    let prewarm_claimed = seed_serve.is_some()
        && process_record_identity(&state_dir, "sb-cow-a", "serve") == seed_serve.unwrap();
    for (sandbox_id, suffix, quiesce_seq) in [("sb-cow-a", "A", 2), ("sb-cow-b", "B", 2)] {
        let (fifo, log, _) = fc_guest_paths(&state_dir, sandbox_id);
        let mut scanner = send_child_go(&fifo, &log, &quiesce, quiesce_seq);
        guest_ping(&fifo, &mut scanner, Duration::from_secs(10));
        guest_write(
            &fifo,
            &mut scanner,
            "/private.txt",
            &format!("COW_PRIVATE_{suffix}"),
            Duration::from_secs(10),
        );
        guest_ram_set(
            &fifo,
            &mut scanner,
            "COW_RAM",
            &format!("COW_PRIVATE_RAM_{suffix}"),
            Duration::from_secs(10),
        );
    }
    let ready = json!({
        "root_commit": hash_to_hex(&root_commit),
        "root_manifest": hash_to_hex(&root_manifest),
        "seed_build_us": fork.timings.seed_build_us,
        "seed_wait_us": fork.timings.seed_wait_us,
        "prewarm_claimed": prewarm_claimed,
    });
    let tmp = base.join("cow-crash-ready.tmp");
    fs::write(&tmp, serde_json::to_vec(&ready).unwrap()).expect("write ready");
    fs::rename(tmp, base.join("cow-crash-ready.json")).expect("publish ready");
    loop {
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn pending_artifact_json(pending: &Value) -> Value {
    json!({
        "operation_id": pending["operation_id"],
        "manifest": pending["manifest"],
        "manifest_depth": pending["manifest_depth"],
    })
}

fn pause_pending_fc(fc_api: &Path) {
    let pause = Command::new("python3")
        .arg("-c")
        .arg(format!(
            "import socket\ns=socket.socket(socket.AF_UNIX)\ns.connect({:?})\ns.sendall(b'PATCH /vm HTTP/1.1\\r\\nHost: localhost\\r\\nContent-Type: application/json\\r\\nContent-Length: 18\\r\\n\\r\\n{{\"state\":\"Paused\"}}')\nprint(s.recv(4096).decode())",
            fc_api.to_string_lossy().as_ref()
        ))
        .output()
        .expect("pause pending FC before crash");
    assert!(pause.status.success(), "pause FC failed: {pause:?}");
}

fn run_cow_pending_crash_resume(landed: bool) {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let live_dir = crate::live::LiveDir::new(if landed { "cow-pl" } else { "cow-pc" });
    let mut dir = ForkDir {
        path: live_dir.path().to_path_buf(),
        transcript: Vec::new(),
    };
    let _initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let (proxy, _fault, proxy_log) = crate::live::write_fc_proxy(&live_dir, &env.firecracker);
    let state_dir = dir.join("state");
    let helper_log = dir.join("pending-crash-helper.log");
    let mut helper = Command::new(std::env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "fork_live::fork_cow_pending_crash_resume_helper",
        ])
        .env("AGENTVFS_FORK_PENDING_CRASH_DIR", dir.path())
        .env(
            "AGENTVFS_FORK_PENDING_CRASH_MODE",
            if landed { "landed" } else { "captured" },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&helper_log)
                .expect("helper log"),
        ))
        .stderr(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dir.join("pending-crash-helper.err"))
                .expect("helper err"),
        ))
        .spawn()
        .expect("spawn pending crash helper");
    let ready_path = dir.join("pending-crash-ready.json");
    assert!(wait_until(Duration::from_secs(120), || {
        ready_path.exists() || matches!(helper.try_wait(), Ok(Some(_)))
    }));
    assert!(
        ready_path.exists(),
        "pending crash helper failed: {}; {}",
        fs::read_to_string(&helper_log).unwrap_or_default(),
        fs::read_to_string(dir.join("pending-crash-helper.err")).unwrap_or_default()
    );
    assert!(crate::live::wait_proxy_ready(&proxy_log));
    let ready: Value = serde_json::from_slice(&fs::read(&ready_path).expect("read ready"))
        .expect("parse ready");
    let root_commit = agentvfs::hash::hex_to_hash_strict(
        ready["root_commit"].as_str().expect("root commit"),
    )
    .expect("root commit hex");
    let artifact: agentvfs::sandbox_runtime::CapturedArtifactRef =
        serde_json::from_value(pending_artifact_json(&ready["pending"]))
            .expect("pending artifact");
    let child = handle("sb-pending-cow", 1);
    let identities = ["firecracker", "nydusd", "serve"]
        .map(|role| process_record_identity(&state_dir, "sb-pending-cow", role));
    if !landed {
        let (_, _, fc_api) = fc_guest_paths(&state_dir, "sb-pending-cow");
        pause_pending_fc(&fc_api);
        let export = agentvfs::cow::CowChildExport::open(
            identities[2].pid,
            512 * 1024 * 1024,
        )
        .expect("open pending COW export");
        export
            .freeze(Duration::from_secs(5))
            .expect("freeze pending coordinator before crash");
        let needle = dir.path().to_string_lossy().to_string();
        for entry in fs::read_dir("/proc").expect("read /proc").flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            let args: Vec<String> = raw
                .split(|byte| *byte == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect();
            if args.first().is_some_and(|arg| arg.ends_with("memsnap"))
                && args.iter().any(|arg| arg == "split")
                && args.iter().any(|arg| arg == "--defer-land")
                && args.iter().any(|arg| arg.contains(&needle))
            {
                eprintln!("killing deferred capture child {pid}");
                kill_pid(pid, libc::SIGKILL);
            }
        }
    }
    kill_pid(helper.id(), libc::SIGKILL);
    assert!(!helper.wait().expect("wait crashed helper").success());
    for identity in identities {
        assert!(matches!(
            observe_process(&identity).expect("observe pending orphan"),
            ProcessObservation::Running { .. }
        ));
    }
    let child_store = dir.join("c0store");
    if !landed {
        assert!(
            manifest_head(&MemStore::open(&child_store).expect("open child store"), &artifact.manifest)
                .is_err(),
            "captured fixture must start without a landed manifest"
        );
    }

    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = open_service(&state_dir, Arc::clone(&backend2));
    let recovered = expect_recovery(expect_ok(service2.handle_request(request(
        "pending-crash-recover",
        &child,
        OperationBody::Recover,
    ))));
    let published_commit = if landed {
        assert!(matches!(
            recovered.pending,
            PendingRecoveryOutcome::Committed { manifest, .. }
                if manifest == artifact.manifest
        ));
        recovered.head.expect("committed pending head")
    } else {
        assert!(matches!(
            recovered.pending,
            PendingRecoveryOutcome::Retryable { ref operation_id, .. }
                if operation_id == &artifact.operation_id
        ));
        let status = expect_status(expect_ok(service2.handle_request(request(
            "pending-crash-status",
            &child,
            OperationBody::Status,
        ))));
        assert_eq!(status.state, SandboxState::CapturedPending);
        let pending = status.pending.expect("recovered pending");
        assert_eq!(pending.state, PendingState::Uncertain);
        assert_eq!(
            process_state_value(&state_dir, "sb-pending-cow")["cache"]["pending"]
                ["capture_retained"],
            json!(true)
        );
        let op_id = artifact.operation_id.clone();
        let landed_receipt = expect_checkpoint(expect_ok(service2.handle_request(request(
            op_id.as_str(),
            &child,
            OperationBody::Land { artifact },
        ))));
        landed_receipt.validate(CaptureMode::LiveDeferred).unwrap();
        assert_eq!(landed_receipt.state, SandboxState::CapturedLanded);
        landed_receipt.commit.expect("landed commit")
    };
    assert_eq!(
        ["firecracker", "nydusd", "serve"]
            .map(|role| process_record_identity(&state_dir, "sb-pending-cow", role)),
        identities
    );
    let status = expect_status(expect_ok(service2.handle_request(request(
        "pending-crash-status-landed",
        &child,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    let (fifo, log, _) = fc_guest_paths(&state_dir, "sb-pending-cow");
    let mut scanner = LogScanner::from_end(&log);
    guest_ping(&fifo, &mut scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(&fifo, &mut scanner, "/pending.txt", Duration::from_secs(10)),
        "PENDING_PRIVATE"
    );
    assert_eq!(
        guest_ram_get(&fifo, &mut scanner, "PENDING_RAM", Duration::from_secs(10)),
        "PENDING_PRIVATE_RAM"
    );
    checkpoint_sandbox(&service2, "pending-crash-next-checkpoint", &child);
    stop_sandbox(&service2, "pending-crash-stop-child", &child);
    let parent = handle("sb-parent", 1);
    stop_sandbox(&service2, "pending-crash-stop-parent", &parent);
    let _ = fs::remove_file(proxy);
    let _ = fs::remove_file(dir.join("c0s/fc.sock.real"));
    let _ = fs::remove_file(dir.join("ps/fc.sock.real"));
    assert_no_workdir_processes(&dir);
    dir.finish(
        "cow-pending-crash-resume",
        json!({
            "test": if landed {
                "real_kvm_cow_uncertain_pending_crash_resume"
            } else {
                "real_kvm_cow_captured_pending_crash_resume"
            },
            "root_commit": hash_to_hex(&root_commit),
            "landed_commit": hash_to_hex(&published_commit),
            "identities": identities,
            "recapture": !landed,
            "pending_cleared": true,
            "subsequent_checkpoint": true,
        }),
    );
}

#[test]
fn real_kvm_cow_captured_pending_crash_resume() {
    run_cow_pending_crash_resume(false);
}

#[test]
fn real_kvm_cow_uncertain_pending_crash_resume() {
    run_cow_pending_crash_resume(true);
}

#[test]
#[ignore]
fn fork_cow_pending_crash_resume_helper() {
    let Ok(base) = std::env::var("AGENTVFS_FORK_PENDING_CRASH_DIR").map(PathBuf::from) else {
        return;
    };
    let landed = std::env::var("AGENTVFS_FORK_PENDING_CRASH_MODE").as_deref() == Ok("landed");
    let Some(env) = real_env() else {
        return;
    };
    let initrd = base.join("initramfs.cpio.gz");
    let bootstrap = base.join("boot.rafs");
    let mut parent_config = build_parent_config_at(
        &env,
        &base,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::PerChild,
        3_000,
    );
    parent_config.mem.backend = Some(MemoryBackendV1::CowAdaptive);
    parent_config.mem.prefault = Some(PrefaultMode::OptOut);
    parent_config.firecracker.as_mut().unwrap().vcpu_count = 2;
    parent_config.firecracker.as_mut().unwrap().binary = base.join("fc-wrapper.py");
    let state_dir = base.join("state");
    let helper_dir = ForkDir {
        path: base.clone(),
        transcript: Vec::new(),
    };
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &helper_dir, &parent_config, &state_dir);
    std::mem::forget(helper_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "PENDING_ROOT",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "pending-crash-root", &parent);
    let root_commit = root.commit.expect("root commit");
    let root_manifest = root.manifest.expect("root manifest");
    let target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let child = handle("sb-pending-cow", 1);
    let child_cfg = child_config(&parent_config, &base, 0, 0);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "pending-crash-create",
        &child,
        OperationBody::Create {
            config: Box::new(child_cfg),
        },
    ))));
    let fork = fork_children(
        &service,
        "pending-crash-fork",
        &parent,
        &target,
        std::slice::from_ref(&child),
    );
    assert!(fork.children.iter().all(|child| {
        matches!(child.outcome, ChildForkOutcome::Loaded { .. })
    }));
    let (fifo, log, _) = fc_guest_paths(&state_dir, "sb-pending-cow");
    let mut scanner = send_child_go(&fifo, &log, &quiesce, 1);
    guest_write(
        &fifo,
        &mut scanner,
        "/pending.txt",
        "PENDING_PRIVATE",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &fifo,
        &mut scanner,
        "PENDING_RAM",
        "PENDING_PRIVATE_RAM",
        Duration::from_secs(10),
    );
    crate::live::set_fc_resume_fault(
        &base.join("fc-proxy-fault"),
        if landed { "drop_resume" } else { "fail_resume" },
        1,
    );
    let error = expect_error(service.handle_request(request(
        "pending-crash-checkpoint",
        &child,
        OperationBody::Checkpoint,
    )));
    assert!(format!("{error:?}").contains("firecracker-resume"));
    let status = expect_status(expect_ok(service.handle_request(request(
        "pending-crash-status-before",
        &child,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    if !landed {
        let (_, _, fc_api) = fc_guest_paths(&state_dir, "sb-pending-cow");
        pause_pending_fc(&fc_api);
        let serve = process_record_identity(&state_dir, "sb-pending-cow", "serve");
        let export = agentvfs::cow::CowChildExport::open(serve.pid, 512 * 1024 * 1024)
            .expect("open pending COW export");
        export
            .freeze(Duration::from_secs(5))
            .expect("freeze pending coordinator before crash");
    }
    let pending = process_state_value(&state_dir, "sb-pending-cow")["cache"]["pending"].clone();
    if landed {
        let artifact: agentvfs::sandbox_runtime::CapturedArtifactRef =
            serde_json::from_value(pending_artifact_json(&pending)).expect("pending artifact");
        let op_id = artifact.operation_id.clone();
        expect_checkpoint(expect_ok(service.handle_request(request(
            op_id.as_str(),
            &child,
            OperationBody::Land { artifact },
        ))));
        let mut state = process_state_value(&state_dir, "sb-pending-cow");
        state["cache"]["state"] = json!("captured_pending");
        state["cache"]["pending"] = pending.clone();
        state["cache"]["pending"]["state"] = json!("uncertain");
        state["cache"]["last_published"] = serde_json::to_value(&target).unwrap();
        state["cache"]["cached_head"] = json!(hash_to_hex(&root_commit));
        state["cache"]["memory_base"] = json!({
            "manifest": hash_to_hex(&root_manifest),
            "depth": 0,
        });
        fs::write(
            state_file_for(&state_dir, "sb-pending-cow"),
            serde_json::to_vec(&state).unwrap(),
        )
        .expect("persist landed pending fixture");
    }
    let ready = json!({
        "root_commit": hash_to_hex(&root_commit),
        "pending": pending,
    });
    let tmp = base.join("pending-crash-ready.tmp");
    fs::write(&tmp, serde_json::to_vec(&ready).unwrap()).expect("write ready");
    fs::rename(tmp, base.join("pending-crash-ready.json")).expect("publish ready");
    loop {
        std::thread::sleep(Duration::from_secs(30));
    }
}

#[test]
fn real_kvm_live_fork_root_diff_family_layered_checkpoint_restore_and_cleanup() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fh");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&state_dir, backend);
    let parent = handle("sb-parent", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-create",
        &parent,
        OperationBody::Create {
            config: Box::new(parent_config.clone()),
        },
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-start",
        &parent,
        OperationBody::Start,
    ))));
    let (p_fifo, p_log, _p_fc_api) = fc_guest_paths(&state_dir, "sb-parent");
    wait_guest_ready(&p_log, Duration::from_secs(20));
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "PARENT_ROOT_V1",
        Duration::from_secs(10),
    );
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/shared.txt",
        "SHARED_ROOT_V1",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "ROOT_RAM_V1",
        Duration::from_secs(10),
    );
    let root = match expect_ok(service.handle_request(request(
        "p-root",
        &parent,
        OperationBody::Checkpoint,
    ))) {
        Receipt::Checkpoint(receipt) => receipt,
        other => panic!("expected checkpoint, got {other:?}"),
    };
    root.validate(CaptureMode::LiveDeferred).unwrap();
    let root_commit = root.commit.expect("root commit");
    let root_manifest = root.manifest.expect("root manifest");
    let root_tree = root.tree_root;
    let root_compat: RuntimeCompat = root.runtime_compat.clone().expect("compat");
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    dir.log(format!(
        "root checkpoint commit={} manifest={} tree={} depth={:?} quiesce={quiesce:?}",
        hash_to_hex(&root_commit),
        hash_to_hex(&root_manifest),
        hash_to_hex(&root_tree),
        root.manifest_depth
    ));

    // Pre-create two live_deferred children with typed Create requests.
    let child0 = handle("sb-c0", 1);
    let child1 = handle("sb-c1", 1);
    let mut child0_cfg = child_config(&parent_config, dir.path(), 0, 0);
    child0_cfg.execution_seed = Some(root_target.clone());
    let mut child1_cfg = child_config(&parent_config, dir.path(), 1, 0);
    child1_cfg.execution_seed = Some(root_target.clone());
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c0-create",
        &child0,
        OperationBody::Create {
            config: Box::new(child0_cfg.clone()),
        },
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c1-create",
        &child1,
        OperationBody::Create {
            config: Box::new(child1_cfg.clone()),
        },
    ))));

    for (id, cfg) in [("sb-c0", &child0_cfg), ("sb-c1", &child1_cfg)] {
        let identity = state_process_value_identity(&state_dir, id, "nydusd")
            .expect("restore-ready execution nydusd identity");
        assert!(matches!(
            observe_process(&identity),
            Ok(ProcessObservation::Running { .. })
        ));
        assert!(cfg.store.join("version").is_file());
        assert!(cfg.sandbox_dir.join("target-pins").is_dir());
    }
    let mut execution_pins = runtime_pin_files(&parent_config.store.join("pins"));
    execution_pins.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("runtime-execution-"))
    });
    assert_eq!(execution_pins.len(), 2);
    for pin in &execution_pins {
        assert!(pin_live_locked(pin));
    }
    let memsnap_failure = handle("sb-memsnap-fail", 1);
    let mut memsnap_failure_cfg = child_config(&parent_config, dir.path(), 8, 0);
    memsnap_failure_cfg.execution_seed = Some(root_target.clone());
    let previous_memsnap = std::env::var_os("AGENTVFS_MEMSNAP_BIN");
    let memsnap_path = real_memsnap_binary();
    let memsnap_backup = memsnap_path.with_extension("backup");
    fs::rename(&memsnap_path, &memsnap_backup).expect("stash memsnap for failure injection");
    std::env::remove_var("AGENTVFS_MEMSNAP_BIN");
    let memsnap_error = expect_error(service.handle_request(request(
        "execution-memsnap-fail-create",
        &memsnap_failure,
        OperationBody::Create {
            config: Box::new(memsnap_failure_cfg.clone()),
        },
    )));
    fs::rename(&memsnap_backup, &memsnap_path).expect("restore memsnap after failure injection");
    match previous_memsnap {
        Some(value) => std::env::set_var("AGENTVFS_MEMSNAP_BIN", value),
        None => std::env::remove_var("AGENTVFS_MEMSNAP_BIN"),
    }
    assert!(matches!(memsnap_error, RuntimeError::InvalidRequest { .. }));
    let failed_nydusd = state_process_value_identity(&state_dir, "sb-memsnap-fail", "nydusd")
        .expect("memsnap failure must retain the nydusd identity");
    assert!(
        state_process_value_identity(&state_dir, "sb-memsnap-fail", "serve").is_none(),
        "failed child must not retain shared family serve ownership"
    );
    assert!(!child_nydusd_pins(&parent_config.store.join("pins"))
            .iter()
        .any(|path| path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(&failed_nydusd.pid.to_string()))));
    stop_sandbox(&service, "execution-memsnap-fail-stop", &memsnap_failure);
    let intent_status = expect_status(expect_ok(service.handle_request(request(
        "c0-intent-status",
        &child0,
        OperationBody::Status,
    ))));
    assert_eq!(intent_status.state, SandboxState::Preparing);
    let warm = handle("sb-warm-start", 1);
    let mut warm_cfg = child_config(&parent_config, dir.path(), 3, 0);
    warm_cfg.execution_seed = Some(root_target.clone());
    expect_lifecycle(expect_ok(service.handle_request(request(
        "execution-warm-start-create",
        &warm,
        OperationBody::Create {
            config: Box::new(warm_cfg),
        },
    ))));
    let warm_start = expect_lifecycle(expect_ok(service.handle_request(request(
        "execution-warm-start",
        &warm,
        OperationBody::Start,
    ))));
    assert_eq!(warm_start.state, SandboxState::Running);
    assert_eq!(warm_start.timings.fc_spawn_us, 0);
    assert_eq!(warm_start.timings.guest_ready_us, 0);
    assert!(warm_start.timings.instance_start_us > 0);
    assert!(warm_start.timings.total_us < 100_000);
    let (warm_fifo, warm_log, _) = fc_guest_paths(&state_dir, "sb-warm-start");
    let mut warm_scanner = send_child_go(&warm_fifo, &warm_log, &quiesce, 1);
    guest_ping(&warm_fifo, &mut warm_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &warm_fifo,
            &mut warm_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PARENT_ROOT_V1"
    );
    assert_eq!(
        guest_ram_get(
            &warm_fifo,
            &mut warm_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "ROOT_RAM_V1"
    );
    stop_sandbox(&service, "execution-warm-start-stop", &warm);
    for (name, index, warm) in [("cold", 4, 0), ("pool", 5, 1)] {
        let failed = handle(&format!("sb-prepare-fail-{name}"), 1);
        let mut failed_cfg = child_config(&parent_config, dir.path(), index, 0);
        failed_cfg.execution_seed = Some(root_target.clone());
        failed_cfg.pool.fc_warm = warm;
        let bad_fc = dir.path().join(format!("bad-fc-{name}"));
        fs::write(&bad_fc, "#!/bin/sh\nexit 1\n").expect("write bad fc");
        fs::set_permissions(&bad_fc, fs::Permissions::from_mode(0o755)).unwrap();
        failed_cfg.firecracker.as_mut().unwrap().binary = bad_fc;
        let error = expect_error(service.handle_request(request(
            &format!("execution-prepare-fail-{name}"),
            &failed,
            OperationBody::Create {
                config: Box::new(failed_cfg.clone()),
            },
        )));
        assert!(matches!(
            error,
            RuntimeError::ChildExited { .. } | RuntimeError::Timeout { .. }
        ));
        assert!(!failed_cfg.sandbox_dir.join("fifo").exists());
        assert!(!failed_cfg.socket_dir.join("pool").exists());
        stop_sandbox(
            &service,
            &format!("execution-prepare-fail-{name}-stop"),
            &failed,
        );
    }
    let nydusd_failure = handle("sb-nydusd-fail", 1);
    let mut nydusd_failure_cfg = child_config(&parent_config, dir.path(), 6, 0);
    nydusd_failure_cfg.execution_seed = Some(root_target.clone());
    nydusd_failure_cfg.timeouts.ready_ms = 1_000;
    let killer = dir.join("kill-nydusd.sh");
    let real_nydusd =
        serde_json::to_string(&parent_config.nydusd.binary.to_string_lossy().as_ref())
        .expect("quote real nydusd");
    fs::write(
        &killer,
        format!("#!/bin/sh\n(sleep 0.005; kill -KILL $$) &\nexec {real_nydusd} \"$@\"\n"),
    )
    .expect("write nydusd killer");
    fs::set_permissions(&killer, fs::Permissions::from_mode(0o755)).unwrap();
    nydusd_failure_cfg.nydusd.binary = killer;
    let error = expect_error(service.handle_request(request(
        "execution-nydusd-fail",
        &nydusd_failure,
        OperationBody::Create {
            config: Box::new(nydusd_failure_cfg),
        },
    )));
    assert!(
        matches!(
            error,
            RuntimeError::ChildExited { .. }
                | RuntimeError::Timeout { .. }
                | RuntimeError::InvalidRequest { .. }
        ),
        "unexpected nydusd failure: {error:?}"
    );
    let failed_nydusd = state_process_value_identity(&state_dir, "sb-nydusd-fail", "nydusd")
        .expect("failed nydusd identity must remain recoverable");
    assert!(
        !child_nydusd_pins(&parent_config.store.join("pins"))
            .iter()
            .any(|path| path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&failed_nydusd.pid.to_string()))),
        "failed Create must remove the dead nydusd direct pin"
    );
    stop_sandbox(&service, "execution-nydusd-fail-stop", &nydusd_failure);
    let prepared_nydusd = process_record_identity(&state_dir, "sb-c0", "nydusd");
    let fork = expect_fork(expect_ok(service.handle_request(fork_request(
        "p-fork-root",
        &parent,
        &root_target,
        &[child0.clone(), child1.clone()],
    ))));
    fork.validate().unwrap();
    assert_eq!(fork.state, SandboxState::Running);
    assert_eq!(fork.parent_checkpoint, root_target);
    assert_eq!(fork.children.len(), 2);
    let family_identity = fork.family_serve.clone().expect("family serve identity");
    assert_eq!(family_identity.manifest, root_manifest);
    assert_eq!(
        process_record_identity(&state_dir, "sb-c0", "nydusd"),
        prepared_nydusd,
        "fork must reuse the restore-ready execution nydusd"
    );
    let unhealthy = handle("sb-unhealthy", 1);
    let mut unhealthy_cfg = child_config(&parent_config, dir.path(), 7, 0);
    unhealthy_cfg.execution_seed = Some(root_target.clone());
    expect_lifecycle(expect_ok(service.handle_request(request(
        "execution-unhealthy-create",
        &unhealthy,
        OperationBody::Create {
            config: Box::new(unhealthy_cfg),
        },
    ))));
    let unhealthy_fc = state_process_value_identity(&state_dir, "sb-unhealthy", "firecracker")
        .expect("execution firecracker identity");
    kill_pid(unhealthy_fc.pid, libc::SIGKILL);
    assert!(wait_until(Duration::from_secs(5), || {
        matches!(
            observe_process(&unhealthy_fc),
            Ok(ProcessObservation::Zombie { .. } | ProcessObservation::Gone)
        )
    }));
    let mut unhealthy_status = None;
    for attempt in 0..100 {
        unhealthy_status = Some(expect_status(expect_ok(service.handle_request(request(
            &format!("execution-unhealthy-status-{attempt}"),
            &unhealthy,
            OperationBody::Status,
        )))));
        if unhealthy_status.as_ref().unwrap().state == SandboxState::Failed {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(unhealthy_status.unwrap().state, SandboxState::Failed);
    let unhealthy_error = expect_error(service.handle_request(fork_request(
        "execution-unhealthy-fork",
        &parent,
        &root_target,
        &[unhealthy.clone()],
    )));
    assert!(matches!(unhealthy_error, RuntimeError::InvalidState { .. }));
    stop_sandbox(&service, "execution-unhealthy-stop", &unhealthy);
    for (index, result) in fork.children.iter().enumerate() {
        assert_eq!(
            result.handle,
            if index == 0 {
                child0.clone()
            } else {
                child1.clone()
            }
        );
        assert!(
            matches!(
                result.outcome,
                agentvfs::sandbox_runtime::ChildForkOutcome::Loaded { .. }
            ),
            "child {index} must load: {:?}",
            result.outcome
        );
        assert!(result.load_us > 0);
        assert_eq!(
            result.timings.snapshot_load_us, 0,
            "snapshot must be loaded during execution Create, not fork"
        );
    }
    dir.log(format!(
        "root fork family={} timings_us={} loads={:?}",
        family_identity.serve_id,
        fork.timings_us,
        fork.children.iter().map(|c| c.load_us).collect::<Vec<_>>()
    ));

    // Parent keeps running and its guest stays interactive.
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/parent-after-fork.txt",
        "PARENT_AFTER_FORK",
        Duration::from_secs(10),
    );
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    let parent_status = expect_status(expect_ok(service.handle_request(request(
        "p-status",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(parent_status.state, SandboxState::Running);
    let family_identity_proc = process_record_identity(&state_dir, "sb-c0", "serve");
    assert!(
        crate::common::state_processes(&state_dir)
            .iter()
            .any(|record| record.key == "seed_serve" && record.identity == Some(family_identity_proc)),
        "claimed execution family must retain its recoverable parent seed owner"
    );

    // Child local vmstate/quiesce materialization and pins.
    for cfg in [&child0_cfg, &child1_cfg] {
        assert!(cfg.socket_dir.join("srv.sock").exists());
        assert!(cfg.socket_dir.join("srvb.sock").exists());
        let local_vmstate = canonical_vmstate_path(cfg, &root_manifest);
        assert!(local_vmstate.is_file(), "child local vmstate missing");
        let sidecar = cfg.sandbox_dir.join(format!(
            "vmstate-{}.quiesce.json",
            hash_to_hex(&root_manifest)
        ));
        assert!(sidecar.is_file(), "child quiesce sidecar missing");
    }
    let parent_pin = parent_config.store.join("pins").join(format!(
        "c-{}-{}",
        &blake3::hash(child0_cfg.store.to_string_lossy().as_bytes())
            .to_hex()
            .as_str()[..16],
        process_record_identity(&state_dir, "sb-c0", "nydusd").pid
    ));
    assert!(parent_pin.is_file(), "child nydusd pin missing");
    assert!(
        pin_live_locked(&parent_pin),
        "child nydusd pin must be live-locked"
    );
    for pin in &execution_pins {
        assert!(
            pin_live_locked(pin),
            "execution intent pin must remain live after ownership transfer"
        );
    }

    // Caller owns GO: release both children, verify parent RAM/FS content.
    let (c0_fifo, c0_log, _) = fc_guest_paths(&state_dir, "sb-c0");
    let (c1_fifo, c1_log, _) = fc_guest_paths(&state_dir, "sb-c1");
    let mut c0_scanner = send_child_go(&c0_fifo, &c0_log, &quiesce, 2);
    let mut c1_scanner = send_child_go(&c1_fifo, &c1_log, &quiesce, 2);
    guest_ping(&c0_fifo, &mut c0_scanner, Duration::from_secs(10));
    guest_ping(&c1_fifo, &mut c1_scanner, Duration::from_secs(10));
    for (fifo, scanner) in [(&c0_fifo, &mut c0_scanner), (&c1_fifo, &mut c1_scanner)] {
        assert_eq!(
            guest_read(fifo, scanner, "/root.txt", Duration::from_secs(10)),
            "PARENT_ROOT_V1"
        );
        assert_eq!(
            guest_read(fifo, scanner, "/shared.txt", Duration::from_secs(10)),
            "SHARED_ROOT_V1"
        );
        assert_eq!(
            guest_ram_get(fifo, scanner, "ROOT_RAM", Duration::from_secs(10)),
            "ROOT_RAM_V1"
        );
        assert_eq!(
            guest_read(
                fifo,
                scanner,
                "/parent-after-fork.txt",
                Duration::from_secs(10)
            ),
            "<missing>",
            "fork must restore the checkpoint, not post-checkpoint parent writes"
        );
    }

    // Child writes its own state and checkpoints a sparse layered Diff into
    // its child store (parent store read-only, prefault/split layered).
    guest_write(
        &c0_fifo,
        &mut c0_scanner,
        "/child0.txt",
        "CHILD0_VALUE",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &c0_fifo,
        &mut c0_scanner,
        "CHILD0_RAM",
        "CHILD0_RAM_V1",
        Duration::from_secs(10),
    );
    let c0_diff = match expect_ok(service.handle_request(request(
        "c0-diff",
        &child0,
        OperationBody::Checkpoint,
    ))) {
        Receipt::Checkpoint(receipt) => receipt,
        other => panic!("expected child checkpoint, got {other:?}"),
    };
    c0_diff.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(c0_diff.manifest_depth, Some(1));
    let c0_diff_commit = c0_diff.commit.expect("child commit");
    let c0_diff_manifest = c0_diff.manifest.expect("child manifest");
    let child_objects =
        ObjectStore::new_pack_read_only(&child0_cfg.store).expect("open child store read-only");
    let c0_commit_obj = child_objects
        .read_commit(&c0_diff_commit)
        .expect("read child commit");
    assert_eq!(c0_commit_obj.runtime_snapshot_ref, Some(c0_diff_manifest));
    assert_eq!(c0_commit_obj.runtime_compat.as_ref(), Some(&root_compat));
    // The snapshot/create state-save commit is the published commit's
    // parent; it carries the same tree with no runtime snapshot pairing and
    // its own parent is the landed fork checkpoint commit.
    assert_eq!(c0_commit_obj.parents.len(), 1);
    let state_save = child_objects
        .read_commit(&c0_commit_obj.parents[0])
        .expect("read snapshot/create state-save commit");
    assert_eq!(state_save.tree, c0_diff.tree_root);
    assert_eq!(state_save.runtime_snapshot_ref, None);
    assert_eq!(state_save.parents, vec![root_commit]);
    let child_mem = MemStore::open(&child0_cfg.store).expect("open child mem store");
    let child_head = manifest_head(&child_mem, &c0_diff_manifest).expect("child manifest head");
    assert_eq!(child_head.depth, 1);
    assert_eq!(child_head.parent, Some(root_manifest));
    assert_eq!(
        ObjectStore::new_pack_read_only(&child0_cfg.store)
            .expect("child store read-only")
            .read_ref("main")
            .expect("child ref"),
        Some(c0_diff_commit)
    );
    assert_eq!(
        ObjectStore::new_pack_read_only(&parent_config.store)
            .expect("parent store read-only")
            .read_ref("main")
            .expect("parent ref"),
        Some(root_commit),
        "child Diff publish must not move the parent branch"
    );
    dir.log(format!(
        "child0 diff commit={} manifest={} depth={} parent={}",
        hash_to_hex(&c0_diff_commit),
        hash_to_hex(&c0_diff_manifest),
        child_head.depth,
        hash_to_hex(&root_manifest)
    ));

    // Child restore from its own layered Diff checkpoint rewinds guest state.
    guest_write(
        &c0_fifo,
        &mut c0_scanner,
        "/child0.txt",
        "CHILD0_LATER",
        Duration::from_secs(10),
    );
    let c0_restore = expect_restore(expect_ok(service.handle_request(request(
        "c0-restore-diff",
        &child0,
        OperationBody::Restore {
            target: child_checkpoint_ref(c0_diff_commit, c0_diff_manifest, 1),
        },
    ))));
    c0_restore.validate().expect("child restore receipt");
    assert_eq!(c0_restore.target_manifest, Some(c0_diff_manifest));
    let (c0_fifo, c0_log, _) = fc_guest_paths(&state_dir, "sb-c0");
    wait_until(Duration::from_secs(3), || {
        Path::new(&c0_fifo).exists() && Path::new(&c0_log).exists()
    });
    let mut c0_scanner2 = LogScanner::from_end(&c0_log);
    guest_ping(&c0_fifo, &mut c0_scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c0_fifo,
            &mut c0_scanner2,
            "/child0.txt",
            Duration::from_secs(10)
        ),
        "CHILD0_VALUE"
    );
    assert_eq!(
        guest_read(
            &c0_fifo,
            &mut c0_scanner2,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PARENT_ROOT_V1"
    );
    assert_eq!(
        guest_ram_get(
            &c0_fifo,
            &mut c0_scanner2,
            "CHILD0_RAM",
            Duration::from_secs(10)
        ),
        "CHILD0_RAM_V1"
    );
    // Child in-place rollback to the parent-layer root checkpoint: layered
    // target validation + nydusd rollback across the child/parent layers.
    guest_write(
        &c0_fifo,
        &mut c0_scanner2,
        "/child0.txt",
        "CHILD0_LATER",
        Duration::from_secs(10),
    );
    let c0_rollback = expect_rollback(expect_ok(service.handle_request(request(
        "c0-rb-root",
        &child0,
        OperationBody::Rollback {
            target: root_target.clone(),
            mode: ResumeMode::Inplace,
        },
    ))));
    c0_rollback.validate().unwrap();
    guest_ping(&c0_fifo, &mut c0_scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c0_fifo,
            &mut c0_scanner2,
            "/child0.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );
    assert_eq!(
        guest_read(
            &c0_fifo,
            &mut c0_scanner2,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PARENT_ROOT_V1"
    );
    assert_eq!(
        guest_ram_get(
            &c0_fifo,
            &mut c0_scanner2,
            "CHILD0_RAM",
            Duration::from_secs(10)
        ),
        "CHILD0_RAM_V1",
        "in-place rollback rewinds FS only; guest RAM is untouched"
    );
    assert_eq!(
        ObjectStore::new_pack_read_only(&parent_config.store)
            .expect("parent store read-only")
            .read_ref("main")
            .expect("parent ref"),
        Some(root_commit),
        "child Diff publish must not move the parent branch"
    );

    // Stop child1: sibling and parent keep running, child pin removed, and
    // child1's processes/sockets are reaped.
    let c1_nydusd = process_record_identity(&state_dir, "sb-c1", "nydusd");
    let c1_fc = process_record_identity(&state_dir, "sb-c1", "firecracker");
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c1-stop",
        &child1,
        OperationBody::Stop,
    ))));
    assert!(wait_until(Duration::from_secs(5), || {
        matches!(
            observe_process(&c1_fc).unwrap(),
            ProcessObservation::Gone | ProcessObservation::PidReused { .. }
        ) && matches!(
            observe_process(&c1_nydusd).unwrap(),
            ProcessObservation::Gone | ProcessObservation::PidReused { .. }
        )
    }));
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    guest_ping(&c0_fifo, &mut c0_scanner2, Duration::from_secs(10));

    // Parent Diff checkpoint (after fork) then fork child2 from that Diff.
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/shared.txt",
        "SHARED_DIFF_V2",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "DIFF_RAM",
        "DIFF_RAM_V2",
        Duration::from_secs(10),
    );
    let parent_diff = match expect_ok(service.handle_request(request(
        "p-diff",
        &parent,
        OperationBody::Checkpoint,
    ))) {
        Receipt::Checkpoint(receipt) => receipt,
        other => panic!("expected parent diff checkpoint, got {other:?}"),
    };
    parent_diff.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(parent_diff.manifest_depth, Some(1));
    let diff_commit = parent_diff.commit.expect("diff commit");
    let diff_manifest = parent_diff.manifest.expect("diff manifest");
    let diff_target = child_checkpoint_ref(diff_commit, diff_manifest, 1);
    let diff_quiesce = read_quiesce_sidecar(&parent_config, &diff_manifest);
    let child2 = handle("sb-c2", 1);
    let mut child2_cfg = child_config(&parent_config, dir.path(), 2, 0);
    child2_cfg.execution_seed = Some(diff_target.clone());
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c2-create",
        &child2,
        OperationBody::Create {
            config: Box::new(child2_cfg.clone()),
        },
    ))));
    let diff_fork = expect_fork(expect_ok(service.handle_request(fork_request(
        "p-fork-diff",
        &parent,
        &diff_target,
        &[child2.clone()],
    ))));
    diff_fork.validate().unwrap();
    assert_eq!(diff_fork.parent_checkpoint, diff_target);
    assert!(diff_fork.family_serve.is_some());
    let (c2_fifo, c2_log, _) = fc_guest_paths(&state_dir, "sb-c2");
    let mut c2_scanner = send_child_go(&c2_fifo, &c2_log, &diff_quiesce, 1);
    guest_ping(&c2_fifo, &mut c2_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c2_fifo,
            &mut c2_scanner,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "SHARED_DIFF_V2"
    );
    assert_eq!(
        guest_read(
            &c2_fifo,
            &mut c2_scanner,
            "/child0.txt",
            Duration::from_secs(10)
        ),
        "<missing>",
        "Diff fork must not see sibling state"
    );
    assert_eq!(
        guest_ram_get(
            &c2_fifo,
            &mut c2_scanner,
            "DIFF_RAM",
            Duration::from_secs(10)
        ),
        "DIFF_RAM_V2"
    );
    assert_eq!(
        guest_ram_get(
            &c2_fifo,
            &mut c2_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "ROOT_RAM_V1"
    );
    dir.log("root and Diff fork content exact; parent/sibling continue; child1 isolated");

    // Stop remaining children, then parent; verify full cleanup and free
    // writer lock/pins.
    for (id, child) in [("sb-c0", &child0), ("sb-c2", &child2)] {
        expect_lifecycle(expect_ok(service.handle_request(request(
            &format!("{id}-stop"),
            child,
            OperationBody::Stop,
        ))));
    }
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-stop",
        &parent,
        OperationBody::Stop,
    ))));
    assert_no_workdir_processes(&dir);
    assert!(
        wait_until(Duration::from_secs(5), || {
            ObjectStore::new_pack(&parent_config.store)
                .init_layout()
                .is_ok()
        }),
        "parent store writer lock not free after stop"
    );
    for (id, cfg) in [
        ("sb-parent", &parent_config),
        ("sb-c0", &child0_cfg),
        ("sb-c1", &child1_cfg),
        ("sb-c2", &child2_cfg),
    ] {
        let sockets = cfg.derived_sockets().unwrap();
        assert_socket_absent(&sockets.vhost);
        assert_socket_absent(&sockets.nydusd_api);
        assert_socket_absent(&sockets.firecracker_api);
        assert_socket_absent(&cfg.socket_dir.join("srv.sock"));
        assert_socket_absent(&cfg.socket_dir.join("srvb.sock"));
        assert_socket_absent(&cfg.sandbox_dir.join("fifo"));
        let state = expect_status(expect_ok(service.handle_request(request(
            &format!("{id}-status-final"),
            &if id == "sb-parent" {
                parent.clone()
            } else if id == "sb-c0" {
                child0.clone()
            } else if id == "sb-c1" {
                child1.clone()
            } else {
                child2.clone()
            },
            OperationBody::Status,
        ))));
        assert_eq!(state.state, SandboxState::Stopped);
    }
    dir.finish(
        "fork-root-diff",
        json!({
            "test": "real_kvm_live_fork_root_diff_family_layered_checkpoint_restore_and_cleanup",
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "diff_commit": hash_to_hex(&diff_commit),
            "diff_manifest": hash_to_hex(&diff_manifest),
            "child0_diff_commit": hash_to_hex(&c0_diff_commit),
            "child0_diff_manifest": hash_to_hex(&c0_diff_manifest),
            "family_serve": family_identity,
            "fork_timings_us": fork.timings_us,
            "diff_fork_timings_us": diff_fork.timings_us,
        }),
    );
}

fn run_execution_family_reused_across_fork_batches(cow_adaptive: bool) {
    use std::os::unix::fs::MetadataExt;

    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("frb");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let mut parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    if cow_adaptive {
        parent_config.mem.backend = Some(MemoryBackendV1::CowAdaptive);
        parent_config.mem.prefault = Some(PrefaultMode::OptOut);
        parent_config.firecracker.as_mut().unwrap().vcpu_count = 2;
    }
    let state_dir = dir.join("state");
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&state_dir, backend);
    let parent = handle("sb-parent", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-create",
        &parent,
        OperationBody::Create {
            config: Box::new(parent_config.clone()),
        },
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-start",
        &parent,
        OperationBody::Start,
    ))));
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_guest_ready(&p_log, Duration::from_secs(20));
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/batch.txt",
        "BATCH_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "BATCH_RAM",
        "BATCH_RAM_VALUE",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_manifest = root.manifest.expect("root manifest");
    let target = child_checkpoint_ref(root.commit.expect("root commit"), root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let seed_front = parent_config
        .sandbox_dir
        .join(format!("fs-{}", &hash_to_hex(&root_manifest)[..16]))
        .join("c0")
        .join("srv.sock");
    let mut expected_serve = None;
    let mut expected_identity = None;
    let mut batch_timings = Vec::new();

    for batch in 0..2 {
        let id = format!("sb-batch-{batch}");
        let child = handle(&id, 1);
        let mut config = child_config(&parent_config, dir.path(), 40 + batch, 0);
        config.execution_seed = Some(target.clone());
        expect_lifecycle(expect_ok(service.handle_request(request(
            &format!("batch-{batch}-create"),
            &child,
            OperationBody::Create {
                config: Box::new(config.clone()),
            },
        ))));
        let seed_pins: Vec<PathBuf> = runtime_pin_files(&parent_config.store.join("pins"))
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("runtime-seed-"))
            })
            .collect();
        assert_eq!(seed_pins.len(), 1, "one live seed pin protects reuse");
        assert!(pin_live_locked(&seed_pins[0]));
        let serve_identity = process_record_identity(&state_dir, &id, "serve");
        let fork = fork_children(
            &service,
            &format!("batch-{batch}-fork"),
            &parent,
            &target,
            std::slice::from_ref(&child),
        );
        let family = fork.family_serve.clone().expect("execution family");
        assert_eq!(fork.children[0].timings.snapshot_load_us, 0);
        if let Some(expected) = &expected_serve {
            assert_eq!(&family.serve_id, expected);
        } else {
            expected_serve = Some(family.serve_id.clone());
        }
        if let Some(expected) = &expected_identity {
            assert_eq!(&serve_identity, expected, "family process must be reused");
        } else {
            expected_identity = Some(serve_identity);
        }
        let child_front = config.socket_dir.join("srv.sock");
        assert_eq!(
            fs::metadata(&child_front).expect("child listener").ino(),
            fs::metadata(&seed_front).expect("seed listener").ino(),
            "batch {batch} must reuse pair index zero"
        );
        let (fifo, log, _) = fc_guest_paths(&state_dir, &id);
        let mut scanner = send_child_go(&fifo, &log, &quiesce, 1);
        guest_ping(&fifo, &mut scanner, Duration::from_secs(10));
        assert_eq!(
            guest_read(&fifo, &mut scanner, "/batch.txt", Duration::from_secs(10)),
            "BATCH_ROOT"
        );
        assert_eq!(
            guest_ram_get(&fifo, &mut scanner, "BATCH_RAM", Duration::from_secs(10)),
            "BATCH_RAM_VALUE"
        );
        if cow_adaptive && batch == 0 {
            guest_ram_set(
                &fifo,
                &mut scanner,
                "BATCH_RAM",
                "BATCH_PRIVATE_ZERO",
                Duration::from_secs(10),
            );
            guest_write(
                &fifo,
                &mut scanner,
                "/batch-private.txt",
                "BATCH_PRIVATE_ZERO",
                Duration::from_secs(10),
            );
        }
        if cow_adaptive && batch == 1 {
            assert_eq!(
                guest_ram_get(&fifo, &mut scanner, "BATCH_RAM", Duration::from_secs(10)),
                "BATCH_RAM_VALUE"
            );
            assert_eq!(
                guest_read(
                    &fifo,
                    &mut scanner,
                    "/batch-private.txt",
                    Duration::from_secs(10)
                ),
                "<missing>"
            );
        }
        batch_timings.push(json!({
            "create": "execution preload",
            "fork_wall_us": fork.timings_us,
            "backend_us": fork.children[0].load_us,
            "child": fork.children[0].timings,
        }));
        stop_sandbox(&service, &format!("batch-{batch}-stop"), &child);
        assert!(matches!(
            observe_process(&serve_identity),
            Ok(ProcessObservation::Running { .. })
        ));
        assert!(pin_live_locked(&seed_pins[0]));
        let execution_pins: Vec<PathBuf> = runtime_pin_files(&parent_config.store.join("pins"))
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("runtime-execution-"))
            })
            .collect();
        assert!(
            execution_pins.is_empty(),
            "stopped children must not accumulate duplicate pins: {execution_pins:?}"
        );
        let family_pins: Vec<PathBuf> = runtime_pin_files(&parent_config.store.join("pins"))
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("runtime-family-seed-"))
            })
            .collect();
        assert_eq!(family_pins.len(), 1);
        assert!(pin_live_locked(&family_pins[0]));
        let owner_count = fs::read_dir(parent_config.sandbox_dir.join("target-pins"))
            .expect("read family pin owner directory")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("runtime-family-seed-"))
            })
            .count();
        assert_eq!(
            owner_count, 1,
            "family pin owner must be crash-discoverable"
        );
        guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    }

    stop_sandbox(&service, "p-stop", &parent);
    assert_no_workdir_processes(&dir);
    assert!(wait_until(Duration::from_secs(5), || {
        runtime_pin_files(&parent_config.store.join("pins"))
            .into_iter()
            .all(|path| {
                !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with("runtime-seed-")
                            || name.starts_with("runtime-family-seed-")
                    })
            })
    }));
    dir.finish(
        "execution-family-two-batches",
        json!({
            "test": "real_kvm_execution_family_reused_across_fork_batches",
            "family_serve": expected_serve,
            "batches": batch_timings,
        }),
    );
}

#[test]
fn real_kvm_execution_family_reused_across_fork_batches() {
    run_execution_family_reused_across_fork_batches(false);
}

#[test]
fn real_kvm_cow_execution_family_reused_across_fork_batches() {
    run_execution_family_reused_across_fork_batches(true);
}

fn run_cow_seed_crash_resume(execution_children: bool) {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new(if execution_children { "esc" } else { "psc" });
    let _initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let state_dir = dir.join("state");
    let helper_log = dir.join("seed-crash-helper.log");
    let mut helper = Command::new(std::env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "fork_live::fork_cow_seed_crash_resume_helper",
        ])
        .env("AGENTVFS_FORK_SEED_CRASH_DIR", dir.path())
        .env(
            "AGENTVFS_FORK_SEED_CRASH_MODE",
            if execution_children { "execution" } else { "prewarm" },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&helper_log)
                .expect("helper log"),
        ))
        .stderr(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dir.join("seed-crash-helper.err"))
                .expect("helper err"),
        ))
        .spawn()
        .expect("spawn seed crash helper");
    let ready_path = dir.join("seed-crash-ready.json");
    assert!(wait_until(Duration::from_secs(120), || {
        ready_path.exists() || matches!(helper.try_wait(), Ok(Some(_)))
    }));
    assert!(
        ready_path.exists(),
        "seed crash helper failed: {}; {}",
        fs::read_to_string(&helper_log).unwrap_or_default(),
        fs::read_to_string(dir.join("seed-crash-helper.err")).unwrap_or_default()
    );
    let ready: Value = serde_json::from_slice(&fs::read(&ready_path).expect("read ready"))
        .expect("parse ready");
    let root_commit = agentvfs::hash::hex_to_hash_strict(
        ready["root_commit"].as_str().expect("root commit"),
    )
    .expect("root commit hex");
    let root_manifest = agentvfs::hash::hex_to_hash_strict(
        ready["root_manifest"].as_str().expect("root manifest"),
    )
    .expect("root manifest hex");
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let parent = handle("sb-parent", 1);
    let child_a = handle("sb-exec-a", 1);
    let child_b = handle("sb-exec-b", 1);
    let parent_identities = ["firecracker", "nydusd", "serve"]
        .map(|role| process_record_identity(&state_dir, "sb-parent", role));
    let identities = |sandbox_id: &str| {
        ["firecracker", "nydusd", "serve"]
            .map(|role| process_record_identity(&state_dir, sandbox_id, role))
    };
    let a_identities = execution_children.then(|| identities("sb-exec-a"));
    let b_identities = execution_children.then(|| identities("sb-exec-b"));
    let seed_record = process_record_for(&state_dir, "sb-parent", "serve");
    assert_eq!(
        process_state_value(&state_dir, "sb-parent")["cache"]["state"],
        json!("running")
    );
    assert_eq!(
        seed_record.extra.expect("seed extra")["execution_seed"],
        json!(execution_children)
    );

    kill_pid(helper.id(), libc::SIGKILL);
    assert!(!helper.wait().expect("wait crashed helper").success());
    for identity in parent_identities
        .iter()
        .chain(a_identities.iter().flatten())
        .chain(b_identities.iter().flatten())
    {
        assert!(matches!(
            observe_process(identity).expect("observe orphan"),
            ProcessObservation::Running { .. }
        ));
    }

    let parent_config = {
        let initrd = dir.join("initramfs.cpio.gz");
        let mut config = build_parent_config(
            &env,
            &dir,
            &initrd,
            &bootstrap,
            0,
            ForkServeMode::Family,
            3_000,
        );
        config.mem.backend = Some(MemoryBackendV1::CowAdaptive);
        config.mem.prefault = Some(PrefaultMode::OptOut);
        config.firecracker.as_mut().unwrap().vcpu_count = 2;
        config
    };
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = open_service(&state_dir, Arc::clone(&backend2));
    if execution_children {
        let recovered_b = expect_recovery(expect_ok(service2.handle_request(request(
            "seed-crash-recover-preparing-b",
            &child_b,
            OperationBody::Recover,
        ))));
        assert_eq!(recovered_b.head, Some(root_commit));
        let status_b = expect_status(expect_ok(service2.handle_request(request(
            "seed-crash-status-preparing-b",
            &child_b,
            OperationBody::Status,
        ))));
        assert_eq!(status_b.state, SandboxState::Preparing);
        assert_eq!(identities("sb-exec-b"), b_identities.unwrap());
    }
    let recovered_parent = expect_recovery(expect_ok(service2.handle_request(request(
        "seed-crash-recover-parent",
        &parent,
        OperationBody::Recover,
    ))));
    assert_eq!(recovered_parent.head, Some(root_commit));
    assert_eq!(
        process_record_identity(&state_dir, "sb-parent", "serve"),
        parent_identities[2]
    );
    if execution_children {
        let recovered_a = expect_recovery(expect_ok(service2.handle_request(request(
            "seed-crash-recover-running-a",
            &child_a,
            OperationBody::Recover,
        ))));
        assert_eq!(recovered_a.head, Some(root_commit));
        assert_eq!(identities("sb-exec-a"), a_identities.unwrap());
    }
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(&p_fifo, &mut p_scanner, "/root.txt", Duration::from_secs(10)),
        "SEED_CRASH_ROOT"
    );
    assert_eq!(
        guest_ram_get(&p_fifo, &mut p_scanner, "SEED_RAM", Duration::from_secs(10)),
        "SEED_PARENT_PRIVATE_RAM"
    );
    let family_pins = runtime_pin_files(&parent_config.store.join("pins"));
    assert!(family_pins.iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("runtime-seed-") || name.starts_with("runtime-family-seed-")
            })
            && pin_live_locked(path)
    }));

    if execution_children {
        let started = expect_lifecycle(expect_ok(service2.handle_request(request(
            "seed-crash-start-b",
            &child_b,
            OperationBody::Start,
        ))));
        assert_eq!(started.state, SandboxState::Running);
        assert_eq!(started.timings.fc_spawn_us, 0);
        assert_eq!(started.timings.guest_ready_us, 0);
        assert_eq!(identities("sb-exec-b"), b_identities.unwrap());
        let (a_fifo, a_log, _) = fc_guest_paths(&state_dir, "sb-exec-a");
        let mut a_scanner = LogScanner::from_end(&a_log);
        guest_ping(&a_fifo, &mut a_scanner, Duration::from_secs(10));
        assert_eq!(
            guest_read(
                &a_fifo,
                &mut a_scanner,
                "/exec-private.txt",
                Duration::from_secs(10)
            ),
            "EXEC_PRIVATE_A"
        );
        assert_eq!(
            guest_ram_get(&a_fifo, &mut a_scanner, "EXEC_RAM", Duration::from_secs(10)),
            "EXEC_PRIVATE_RAM_A"
        );
        let (b_fifo, b_log, _) = fc_guest_paths(&state_dir, "sb-exec-b");
        let mut b_scanner = send_child_go(&b_fifo, &b_log, &quiesce, 1);
        guest_ping(&b_fifo, &mut b_scanner, Duration::from_secs(10));
        assert_eq!(
            guest_read(&b_fifo, &mut b_scanner, "/root.txt", Duration::from_secs(10)),
            "SEED_CRASH_ROOT"
        );
        stop_sandbox(&service2, "seed-crash-stop-a", &child_a);
        stop_sandbox(&service2, "seed-crash-stop-b", &child_b);
        assert!(matches!(
            observe_process(&parent_identities[2]).expect("observe retained execution family"),
            ProcessObservation::Running { .. }
        ));
    }

    let child_c = handle("sb-exec-c", 1);
    let mut cfg_c = child_config(&parent_config, dir.path(), 2, 0);
    cfg_c.execution_seed = Some(root_target);
    let created_c = expect_lifecycle(expect_ok(service2.handle_request(request(
        "seed-crash-create-c",
        &child_c,
        OperationBody::Create {
            config: Box::new(cfg_c),
        },
    ))));
    assert_eq!(created_c.state, SandboxState::Preparing);
    assert_eq!(
        process_record_identity(&state_dir, "sb-exec-c", "serve"),
        parent_identities[2],
        "recovered parent must supply the same execution family"
    );
    let started_c = expect_lifecycle(expect_ok(service2.handle_request(request(
        "seed-crash-start-c",
        &child_c,
        OperationBody::Start,
    ))));
    assert_eq!(started_c.state, SandboxState::Running);
    assert_eq!(started_c.timings.fc_spawn_us, 0);
    assert_eq!(started_c.timings.guest_ready_us, 0);
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-exec-c");
    let mut c_scanner = send_child_go(&c_fifo, &c_log, &quiesce, 1);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(&c_fifo, &mut c_scanner, "/root.txt", Duration::from_secs(10)),
        "SEED_CRASH_ROOT"
    );
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/exec-private.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );
    assert_eq!(
        guest_ram_get(&c_fifo, &mut c_scanner, "EXEC_RAM", Duration::from_secs(10)),
        "EXEC_PARENT_RAM"
    );
    stop_sandbox(&service2, "seed-crash-stop-c", &child_c);
    stop_sandbox(&service2, "seed-crash-stop-parent", &parent);
    for identity in parent_identities
        .into_iter()
        .chain(a_identities.into_iter().flatten())
        .chain(b_identities.into_iter().flatten())
    {
        wait_identity_not_running(identity);
    }
    for pin in runtime_pin_files(&parent_config.store.join("pins")) {
        assert!(!pin_live_locked(&pin), "pin {} remained locked", pin.display());
    }
    assert_no_workdir_processes(&dir);
    dir.finish(
        "cow-seed-crash-resume",
        json!({
            "test": if execution_children {
                "real_kvm_cow_execution_seed_crash_resume"
            } else {
                "real_kvm_cow_parent_prewarm_crash_resume"
            },
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "parent_identities": parent_identities,
            "a_identities": a_identities,
            "b_identities": b_identities,
            "preparing_recovered": execution_children,
            "post_recovery_warm_start": true,
            "post_recovery_family_reused": true,
            "pins_released": true,
        }),
    );
}

#[test]
fn real_kvm_cow_parent_prewarm_crash_resume() {
    run_cow_seed_crash_resume(false);
}

#[test]
fn real_kvm_cow_execution_seed_crash_resume() {
    run_cow_seed_crash_resume(true);
}

#[test]
#[ignore]
fn fork_cow_seed_crash_resume_helper() {
    let Ok(base) = std::env::var("AGENTVFS_FORK_SEED_CRASH_DIR").map(PathBuf::from) else {
        return;
    };
    let execution_children = std::env::var("AGENTVFS_FORK_SEED_CRASH_MODE").as_deref()
        == Ok("execution");
    let Some(env) = real_env() else {
        return;
    };
    let initrd = base.join("initramfs.cpio.gz");
    let bootstrap = base.join("boot.rafs");
    let mut parent_config = build_parent_config_at(
        &env,
        &base,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    parent_config.mem.backend = Some(MemoryBackendV1::CowAdaptive);
    parent_config.mem.prefault = Some(PrefaultMode::OptOut);
    parent_config.firecracker.as_mut().unwrap().vcpu_count = 2;
    let state_dir = base.join("state");
    let helper_dir = ForkDir {
        path: base.clone(),
        transcript: Vec::new(),
    };
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &helper_dir, &parent_config, &state_dir);
    std::mem::forget(helper_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "SEED_CRASH_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "SEED_RAM",
        "SEED_PARENT_PRIVATE_RAM",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "EXEC_RAM",
        "EXEC_PARENT_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "seed-crash-root", &parent);
    let root_commit = root.commit.expect("root commit");
    let root_manifest = root.manifest.expect("root manifest");
    let target = child_checkpoint_ref(root_commit, root_manifest, 1);
    assert!(wait_until(Duration::from_secs(30), || {
        process_state_value(&state_dir, "sb-parent")["processes"]
            .as_array()
            .is_some_and(|processes| {
                processes.iter().any(|record| {
                    record["key"] == json!("seed_serve")
                        && record["status"] == json!("running")
                })
            })
    }));
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    if execution_children {
        for (index, name) in [(0, "sb-exec-a"), (1, "sb-exec-b")] {
            let child = handle(name, 1);
            let mut config = child_config(&parent_config, &base, index, 0);
            config.execution_seed = Some(target.clone());
            let created = expect_lifecycle(expect_ok(service.handle_request(request(
                &format!("seed-crash-create-{name}"),
                &child,
                OperationBody::Create {
                    config: Box::new(config),
                },
            ))));
            assert_eq!(created.state, SandboxState::Preparing);
        }
        let child_a = handle("sb-exec-a", 1);
        expect_lifecycle(expect_ok(service.handle_request(request(
            "seed-crash-start-a",
            &child_a,
            OperationBody::Start,
        ))));
        let (a_fifo, a_log, _) = fc_guest_paths(&state_dir, "sb-exec-a");
        let mut a_scanner = send_child_go(&a_fifo, &a_log, &quiesce, 1);
        guest_ping(&a_fifo, &mut a_scanner, Duration::from_secs(10));
        guest_write(
            &a_fifo,
            &mut a_scanner,
            "/exec-private.txt",
            "EXEC_PRIVATE_A",
            Duration::from_secs(10),
        );
        guest_ram_set(
            &a_fifo,
            &mut a_scanner,
            "EXEC_RAM",
            "EXEC_PRIVATE_RAM_A",
            Duration::from_secs(10),
        );
    }
    let ready = json!({
        "root_commit": hash_to_hex(&root_commit),
        "root_manifest": hash_to_hex(&root_manifest),
    });
    let tmp = base.join("seed-crash-ready.tmp");
    fs::write(&tmp, serde_json::to_vec(&ready).unwrap()).expect("write ready");
    fs::rename(tmp, base.join("seed-crash-ready.json")).expect("publish ready");
    loop {
        std::thread::sleep(Duration::from_secs(30));
    }
}

#[test]
fn real_kvm_live_restore_fork_warm_pool_claim_replenish_cold_fallback_cleanup() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fw");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        1,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&state_dir, Arc::clone(&backend));
    let parent = handle("sb-parent", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-create",
        &parent,
        OperationBody::Create {
            config: Box::new(parent_config.clone()),
        },
    ))));
    // Create warms one pure preboot FC slot in the per-sandbox pool.
    let warm = warm_slots(&parent_config, &parent);
    assert_eq!(
        warm.len(),
        1,
        "create must warm pool.fc_warm slots: {warm:?}"
    );
    let (warm_pid, _, warm_socket) = warm[0].clone();
    assert!(warm_socket.exists(), "warm slot socket missing");
    let warm_identity = process_identity(warm_pid).expect("warm identity");
    assert!(matches!(
        observe_process(&warm_identity).unwrap(),
        ProcessObservation::Running { .. }
    ));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "p-start",
        &parent,
        OperationBody::Start,
    ))));
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_guest_ready(&p_log, Duration::from_secs(20));
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert!(!record_extra_bool(&state_dir, "sb-parent", "pooled"));
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "POOL_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "POOL_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_target = child_checkpoint_ref(root.commit.unwrap(), root.manifest.unwrap(), 1);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/after-root.txt",
        "POOL_AFTER",
        Duration::from_secs(10),
    );

    // First restore claims the warm slot (pid transferred to the runtime)
    // and replenishes a fresh warm slot.
    let restore1 = expect_restore(expect_ok(service.handle_request(request(
        "p-restore-1",
        &parent,
        OperationBody::Restore {
            target: root_target.clone(),
        },
    ))));
    restore1.validate().unwrap();
    let pooled_fc = process_record_for(&state_dir, "sb-parent", "firecracker");
    assert_eq!(pooled_fc.identity.unwrap().pid, warm_pid);
    assert!(record_extra_bool(&state_dir, "sb-parent", "pooled"));
    let warm_after = warm_slots(&parent_config, &parent);
    assert_eq!(
        warm_after.len(),
        1,
        "restore must replenish: {warm_after:?}"
    );
    assert_ne!(
        warm_after[0].0, warm_pid,
        "claimed slot must not return to pool"
    );
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "POOL_ROOT"
    );
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/after-root.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );
    assert_eq!(
        guest_ram_get(&p_fifo, &mut p_scanner, "ROOT_RAM", Duration::from_secs(10)),
        "POOL_RAM"
    );
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/after-restore.txt",
        "POOL_LATER",
        Duration::from_secs(10),
    );

    // Kill the warm slot; the next restore must prune it and cold-fallback.
    let dead_warm_pid = warm_after[0].0;
    kill_and_wait_gone(dead_warm_pid);
    let restore2 = expect_restore(expect_ok(service.handle_request(request(
        "p-restore-2",
        &parent,
        OperationBody::Restore {
            target: root_target.clone(),
        },
    ))));
    restore2.validate().unwrap();
    let fallback_fc = process_record_for(&state_dir, "sb-parent", "firecracker");
    let fallback_pid = fallback_fc.identity.unwrap().pid;
    assert_ne!(fallback_pid, dead_warm_pid);
    assert!(record_extra_bool(&state_dir, "sb-parent", "pooled"));
    let warm_replenished = warm_slots(&parent_config, &parent);
    assert_eq!(warm_replenished.len(), 1);
    assert_ne!(warm_replenished[0].0, fallback_pid);
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "POOL_ROOT"
    );
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/after-restore.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );

    // Fork a child whose config also warms a pool; the child claims its own
    // warm FC slot and replenishes after load.
    let child_cfg = child_config(&parent_config, dir.path(), 0, 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c-create",
        &handle("sb-poolc", 1),
        OperationBody::Create {
            config: Box::new(child_cfg.clone()),
        },
    ))));
    let child = handle("sb-poolc", 1);
    let child_warm = warm_slots(&child_cfg, &child);
    assert_eq!(child_warm.len(), 1, "child create warms its pool");
    let child_warm_pid = child_warm[0].0;
    let fork = fork_children(
        &service,
        "p-fork-pool",
        &parent,
        &root_target,
        &[child.clone()],
    );
    assert!(matches!(
        fork.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let child_fc = process_record_for(&state_dir, "sb-poolc", "firecracker");
    assert_eq!(child_fc.identity.unwrap().pid, child_warm_pid);
    assert!(record_extra_bool(&state_dir, "sb-poolc", "pooled"));
    let child_warm_after = warm_slots(&child_cfg, &child);
    assert_eq!(child_warm_after.len(), 1);
    assert_ne!(child_warm_after[0].0, child_warm_pid);
    let quiesce = read_quiesce_sidecar(&parent_config, &root.manifest.unwrap());
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-poolc");
    let mut c_scanner = send_child_go(&c_fifo, &c_log, &quiesce, 1);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "POOL_ROOT"
    );

    let parent_pool_root = pool_state_path(&parent_config, &parent)
        .parent()
        .unwrap()
        .to_path_buf();
    let child_pool_root = pool_state_path(&child_cfg, &child)
        .parent()
        .unwrap()
        .to_path_buf();
    stop_sandbox(&service, "c-stop", &child);
    assert!(
        !child_pool_root.exists(),
        "child pool root must be cleaned on stop"
    );
    stop_sandbox(&service, "p-stop", &parent);
    assert!(
        !parent_pool_root.exists(),
        "parent pool root must be cleaned on stop"
    );
    assert_no_workdir_processes(&dir);
    let pins_dir = parent_config.store.join("pins");
    if let Ok(entries) = fs::read_dir(&pins_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("c-"),
                "child nydusd pin {name} leaked after stop"
            );
        }
    }
    dir.finish(
        "pres-pool-fork",
        json!({
            "test": "real_kvm_live_restore_fork_warm_pool_claim_replenish_cold_fallback_cleanup",
            "initial_warm_pid": warm_pid,
            "replenished_warm_pid": warm_after[0].0,
            "fallback_fc_pid": fallback_pid,
            "child_warm_pid": child_warm_pid,
        }),
    );
}

#[test]
fn real_kvm_live_fork_child_nydusd_kill_recover_and_restore_layered() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fk");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "RECOVER_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "RECOVER_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let c0 = handle("sb-rc0", 1);
    let c1 = handle("sb-rc1", 1);
    let c0_cfg = child_config(&parent_config, dir.path(), 0, 0);
    let c1_cfg = child_config(&parent_config, dir.path(), 1, 0);
    for (id, h, cfg) in [("c0-create", &c0, &c0_cfg), ("c1-create", &c1, &c1_cfg)] {
        expect_lifecycle(expect_ok(service.handle_request(request(
            id,
            h,
            OperationBody::Create {
                config: Box::new(cfg.clone()),
            },
        ))));
    }
    let fork = fork_children(
        &service,
        "p-fork",
        &parent,
        &root_target,
        &[c0.clone(), c1.clone()],
    );
    assert_eq!(fork.children.len(), 2);
    let (c0_fifo, c0_log, _) = fc_guest_paths(&state_dir, "sb-rc0");
    let (c1_fifo, c1_log, _) = fc_guest_paths(&state_dir, "sb-rc1");
    let mut c0_scanner = send_child_go(&c0_fifo, &c0_log, &quiesce, 2);
    let mut c1_scanner = send_child_go(&c1_fifo, &c1_log, &quiesce, 2);
    guest_ping(&c0_fifo, &mut c0_scanner, Duration::from_secs(10));
    guest_ping(&c1_fifo, &mut c1_scanner, Duration::from_secs(10));

    // Kill child0's nydusd (SIGKILL): child0 becomes Failed while sibling and
    // parent continue serving.
    let c0_nydusd = process_record_identity(&state_dir, "sb-rc0", "nydusd");
    kill_pid(c0_nydusd.pid, libc::SIGKILL);
    wait_killed(c0_nydusd);
    let c0_status = expect_status(expect_ok(service.handle_request(request(
        "c0-status-dead",
        &c0,
        OperationBody::Status,
    ))));
    assert_eq!(c0_status.state, SandboxState::Failed);
    wait_identity_not_running(c0_nydusd);
    guest_ping(&c1_fifo, &mut c1_scanner, Duration::from_secs(10));
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));

    // Cold layered recovery of child0: CAS truth resolves the branch ref
    // (parent commit) and root manifest through the parent layer.
    let recover = expect_recovery(expect_ok(service.handle_request(request(
        "c0-recover",
        &c0,
        OperationBody::Recover,
    ))));
    assert_eq!(recover.sandbox, c0);
    assert_eq!(recover.head, Some(root_commit));
    assert!(recover.checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == root_commit && checkpoint.manifest == Some(root_manifest)
    }));
    assert_eq!(
        recover.committed_truth,
        agentvfs::sandbox_runtime::TruthAuthority::Cas
    );
    assert!(!recover.fabricated_publication);
    let c0_after = expect_status(expect_ok(service.handle_request(request(
        "c0-status-stopped",
        &c0,
        OperationBody::Status,
    ))));
    assert_eq!(c0_after.state, SandboxState::Stopped);
    guest_ping(&c1_fifo, &mut c1_scanner, Duration::from_secs(10));
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));

    // Restore child0 from the layered parent checkpoint using its local
    // vmstate/quiesce copies and layered memsnap serve.
    let restore = expect_restore(expect_ok(service.handle_request(request(
        "c0-restore",
        &c0,
        OperationBody::Restore {
            target: root_target.clone(),
        },
    ))));
    restore.validate().unwrap();
    assert_eq!(restore.target_manifest, Some(root_manifest));
    let c0_status = expect_status(expect_ok(service.handle_request(request(
        "c0-status-running",
        &c0,
        OperationBody::Status,
    ))));
    assert_eq!(c0_status.state, SandboxState::Running);
    let (c0_fifo, c0_log, _) = fc_guest_paths(&state_dir, "sb-rc0");
    wait_until(Duration::from_secs(3), || Path::new(&c0_fifo).exists());
    let mut c0_scanner2 = LogScanner::from_end(&c0_log);
    guest_ping(&c0_fifo, &mut c0_scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c0_fifo,
            &mut c0_scanner2,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "RECOVER_ROOT"
    );
    assert_eq!(
        guest_ram_get(
            &c0_fifo,
            &mut c0_scanner2,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "RECOVER_RAM"
    );
    guest_write(
        &c0_fifo,
        &mut c0_scanner2,
        "/c0-restored.txt",
        "RECOVERED_CHILD",
        Duration::from_secs(10),
    );
    guest_ping(&c1_fifo, &mut c1_scanner, Duration::from_secs(10));

    stop_sandbox(&service, "c0-stop", &c0);
    stop_sandbox(&service, "c1-stop", &c1);
    stop_sandbox(&service, "p-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-child-recover",
        json!({
            "test": "real_kvm_live_fork_child_nydusd_kill_recover_and_restore_layered",
            "recover_head": recover.head.map(|h| hash_to_hex(&h)),
            "recover_checkpoints": recover.checkpoints.len(),
            "restore_timings": restore.timings,
        }),
    );
}

#[test]
fn real_kvm_live_fork_parent_nydusd_kill_socket_loss_lease_recover_restore() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fr");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let mut parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        2_000,
    );
    parent_config.timeouts.ready_ms = 2_000;
    parent_config.validate().expect("parent config validates");
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "PARENT_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "PARENT_ROOT_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root.commit.unwrap(), root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/after-root.txt",
        "PARENT_AFTER_ROOT",
        Duration::from_secs(10),
    );
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/shared.txt",
        "SHARED_V2",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "DIFF_RAM",
        "PARENT_DIFF_RAM",
        Duration::from_secs(10),
    );
    let diff = checkpoint_sandbox(&service, "p-diff", &parent);
    let diff_commit = diff.commit.unwrap();
    let diff_manifest = diff.manifest.unwrap();
    let diff_target = child_checkpoint_ref(diff_commit, diff_manifest, 1);
    let child_cfg = child_config(&parent_config, dir.path(), 0, 0);
    let child = handle("sb-c", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c-create",
        &child,
        OperationBody::Create {
            config: Box::new(child_cfg.clone()),
        },
    ))));
    let fork = fork_children(&service, "p-fork", &parent, &root_target, &[child.clone()]);
    assert!(matches!(
        fork.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-c");
    let mut c_scanner = send_child_go(&c_fifo, &c_log, &quiesce, 1);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));

    // Kill parent nydusd: parent Failed, child keeps running.
    let parent_nydusd = process_record_identity(&state_dir, "sb-parent", "nydusd");
    kill_pid(parent_nydusd.pid, libc::SIGKILL);
    wait_killed(parent_nydusd);
    let parent_status = expect_status(expect_ok(service.handle_request(request(
        "p-status-dead",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(parent_status.state, SandboxState::Failed);
    wait_identity_not_running(parent_nydusd);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));

    // Recover parent from layered CAS truth (root + Diff ancestry), keeping
    // the child untouched, then restore the Diff checkpoint.
    let recover = expect_recovery(expect_ok(service.handle_request(request(
        "p-recover",
        &parent,
        OperationBody::Recover,
    ))));
    assert_eq!(recover.head, Some(diff_commit));
    assert!(recover.checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == root_target.commit && checkpoint.manifest == Some(root_manifest)
    }));
    assert!(recover.checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == diff_commit && checkpoint.manifest == Some(diff_manifest)
    }));
    assert_eq!(
        recover.committed_truth,
        agentvfs::sandbox_runtime::TruthAuthority::Cas
    );
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));

    let restore = expect_restore(expect_ok(service.handle_request(request(
        "p-restore-diff",
        &parent,
        OperationBody::Restore {
            target: diff_target.clone(),
        },
    ))));
    restore.validate().unwrap();
    let (p_fifo, p_log, p_fc_api) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PARENT_ROOT"
    );
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/after-root.txt",
            Duration::from_secs(10)
        ),
        "PARENT_AFTER_ROOT"
    );
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "SHARED_V2"
    );
    assert_eq!(
        guest_ram_get(&p_fifo, &mut p_scanner, "DIFF_RAM", Duration::from_secs(10)),
        "PARENT_DIFF_RAM"
    );
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));

    // Socket loss: remove the parent FC API socket, checkpoint must fail
    // closed and recovery/restore must still succeed.
    fs::remove_file(&p_fc_api).expect("remove parent fc api socket");
    let socket_error = expect_error(service.handle_request(request(
        "p-ckpt-socket-loss",
        &parent,
        OperationBody::Checkpoint,
    )));
    assert!(
        matches!(
            socket_error,
            RuntimeError::ChildExited { .. }
                | RuntimeError::InvalidRequest { .. }
                | RuntimeError::PostFetchUncertain { .. }
                | RuntimeError::GuestQuiesceFailed { .. }
        ),
        "unexpected socket-loss error: {socket_error:?}"
    );
    let parent_status = expect_status(expect_ok(service.handle_request(request(
        "p-status-socket-loss",
        &parent,
        OperationBody::Status,
    ))));
    assert!(
        matches!(
            parent_status.state,
            SandboxState::Failed | SandboxState::CapturedPending
        ),
        "socket loss must not keep Running: {:?}",
        parent_status.state
    );
    let recover2 = expect_recovery(expect_ok(service.handle_request(request(
        "p-recover-2",
        &parent,
        OperationBody::Recover,
    ))));
    assert_eq!(recover2.head, Some(diff_commit));
    let restore2 = expect_restore(expect_ok(service.handle_request(request(
        "p-restore-diff-2",
        &parent,
        OperationBody::Restore {
            target: diff_target.clone(),
        },
    ))));
    restore2.validate().unwrap();
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "SHARED_V2"
    );

    // Writer lease held by an external writer blocks restore cleanly.
    stop_sandbox(&service, "c-stop", &child);
    stop_sandbox(&service, "p-stop", &parent);
    let writer = ObjectStore::new_pack(&parent_config.store);
    writer.init_layout().expect("hold parent writer lock");
    let lease_error = expect_error(service.handle_request(request(
        "p-restore-lease",
        &parent,
        OperationBody::Restore {
            target: diff_target.clone(),
        },
    )));
    assert!(
        matches!(lease_error, RuntimeError::WriterLeaseHeld { .. }),
        "expected writer lease refusal, got {lease_error:?}"
    );
    let lease_sockets = parent_config.derived_sockets().unwrap();
    assert_socket_absent(&lease_sockets.vhost);
    assert_socket_absent(&lease_sockets.nydusd_api);
    assert_socket_absent(&lease_sockets.firecracker_api);
    assert_socket_absent(&parent_config.socket_dir.join("srv.sock"));
    assert_socket_absent(&parent_config.socket_dir.join("srvb.sock"));
    assert_socket_absent(&parent_config.sandbox_dir.join("fifo"));
    drop(writer);
    let restore3 = expect_restore(expect_ok(service.handle_request(request(
        "p-restore-after-lease",
        &parent,
        OperationBody::Restore {
            target: diff_target,
        },
    ))));
    restore3.validate().unwrap();
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "SHARED_V2"
    );
    stop_sandbox(&service, "p-final-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-parent-recovery",
        json!({
            "test": "real_kvm_live_fork_parent_nydusd_kill_socket_loss_lease_recover_restore",
            "diff_commit": hash_to_hex(&diff_commit),
            "diff_manifest": hash_to_hex(&diff_manifest),
        }),
    );
}

#[test]
fn real_kvm_live_fork_child_nested_layers() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fn");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "NESTED_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "NESTED_ROOT_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);

    let mid = handle("sb-mid", 1);
    let mut mid_cfg = child_config(&parent_config, dir.path(), 0, 0);
    mid_cfg.execution_seed = Some(root_target.clone());
    expect_lifecycle(expect_ok(service.handle_request(request(
        "mid-create",
        &mid,
        OperationBody::Create {
            config: Box::new(mid_cfg.clone()),
        },
    ))));
    let fork1 = fork_children(&service, "mid-fork", &parent, &root_target, &[mid.clone()]);
    assert!(matches!(
        fork1.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let (mid_fifo, mid_log, _) = fc_guest_paths(&state_dir, "sb-mid");
    let mut mid_scanner = send_child_go(&mid_fifo, &mid_log, &quiesce, 1);
    guest_ping(&mid_fifo, &mut mid_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &mid_fifo,
            &mut mid_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "NESTED_ROOT"
    );
    guest_write(
        &mid_fifo,
        &mut mid_scanner,
        "/mid.txt",
        "MID_VALUE",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &mid_fifo,
        &mut mid_scanner,
        "MID_RAM",
        "NESTED_MID_RAM",
        Duration::from_secs(10),
    );
    let mid_diff = checkpoint_sandbox(&service, "mid-diff", &mid);
    let mid_commit = mid_diff.commit.unwrap();
    let mid_manifest = mid_diff.manifest.unwrap();
    let mid_target = child_checkpoint_ref(mid_commit, mid_manifest, 1);
    let mid_quiesce = read_quiesce_sidecar(&mid_cfg, &mid_manifest);

    // Grandchild config names the nearest parent layer (the middle child's
    // store); Runtime expands the full read-only chain
    // [mid store, parent store] for validation, serve and nydusd config.
    let mut leaf_cfg = child_config(&parent_config, dir.path(), 1, 0);
    leaf_cfg.parent_store = Some(mid_cfg.store.clone());
    leaf_cfg.execution_seed = Some(mid_target.clone());
    leaf_cfg.validate().expect("grandchild config validates");
    let leaf = handle("sb-leaf", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "leaf-create",
        &leaf,
        OperationBody::Create {
            config: Box::new(leaf_cfg.clone()),
        },
    ))));
    let fork2 = fork_children(&service, "leaf-fork", &mid, &mid_target, &[leaf.clone()]);
    assert_eq!(fork2.children.len(), 1);
    assert!(
        matches!(fork2.children[0].outcome, ChildForkOutcome::Loaded { .. }),
        "nested grandchild must load: {:?}",
        fork2.children[0].outcome
    );
    let leaf_nydusd_cfg: Value = serde_json::from_slice(
        &fs::read(leaf_cfg.sandbox_dir.join("nydusd-cfg.json"))
            .expect("read grandchild nydusd config"),
    )
    .expect("grandchild nydusd config JSON");
    assert_eq!(
        leaf_nydusd_cfg["agentvfs"]["parent_store"],
        json!(mid_cfg.store.to_string_lossy())
    );
    assert_eq!(
        leaf_nydusd_cfg["agentvfs"]["parent_stores"],
        json!([
            mid_cfg.store.to_string_lossy(),
            parent_config.store.to_string_lossy(),
        ])
    );
    let (leaf_fifo, leaf_log, _) = fc_guest_paths(&state_dir, "sb-leaf");
    let mut leaf_scanner = send_child_go(&leaf_fifo, &leaf_log, &mid_quiesce, 1);
    guest_ping(&leaf_fifo, &mut leaf_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "NESTED_ROOT"
    );
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/mid.txt",
            Duration::from_secs(10)
        ),
        "MID_VALUE"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo,
            &mut leaf_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "NESTED_ROOT_RAM"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo,
            &mut leaf_scanner,
            "MID_RAM",
            Duration::from_secs(10)
        ),
        "NESTED_MID_RAM"
    );
    guest_ping(&mid_fifo, &mut mid_scanner, Duration::from_secs(10));
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));

    stop_sandbox(&service, "leaf-stop", &leaf);
    stop_sandbox(&service, "mid-stop", &mid);
    stop_sandbox(&service, "p-stop", &parent);
    for store in [&parent_config.store, &mid_cfg.store] {
        let pins_dir = store.join("pins");
        if let Ok(entries) = fs::read_dir(&pins_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(
                    !name.starts_with("c-"),
                    "child nydusd pin {name} leaked after nested fork cleanup"
                );
            }
        }
    }
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-nested",
        json!({
            "test": "real_kvm_live_fork_child_nested_layers",
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "mid_commit": hash_to_hex(&mid_commit),
            "mid_manifest": hash_to_hex(&mid_manifest),
            "grand_chain": [
                mid_cfg.store.to_string_lossy(),
                parent_config.store.to_string_lossy(),
            ],
            "leaf_timings_us": fork2.timings_us,
        }),
    );
}

#[test]
fn real_kvm_live_fork_child_forks_before_checkpoint_layered_chain() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fb");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "PRE_CKPT_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "PRE_CKPT_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);

    // Mid child has not made any checkpoint/land of its own: its store has
    // no mem.pack. It forks leaf from its inherited root checkpoint.
    let mid = handle("sb-mid", 1);
    let mid_cfg = child_config(&parent_config, dir.path(), 0, 0);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "mid-create",
        &mid,
        OperationBody::Create {
            config: Box::new(mid_cfg.clone()),
        },
    ))));
    let fork_mid = fork_children(&service, "mid-fork", &parent, &root_target, &[mid.clone()]);
    assert!(matches!(
        fork_mid.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let (mid_fifo, mid_log, _) = fc_guest_paths(&state_dir, "sb-mid");
    let mut mid_scanner = send_child_go(&mid_fifo, &mid_log, &quiesce, 1);
    guest_ping(&mid_fifo, &mut mid_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &mid_fifo,
            &mut mid_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PRE_CKPT_ROOT"
    );
    guest_write(
        &mid_fifo,
        &mut mid_scanner,
        "/mid-live.txt",
        "MID_BEFORE_CKPT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &mid_fifo,
        &mut mid_scanner,
        "MID_RAM",
        "MID_LIVE_RAM",
        Duration::from_secs(10),
    );
    assert!(
        !mid_cfg.store.join("mem.pack").exists(),
        "fresh middle child must not have a mem.pack before its own land"
    );

    let leaf = handle("sb-leaf", 1);
    let mut leaf_cfg = child_config(&parent_config, dir.path(), 1, 0);
    leaf_cfg.parent_store = Some(mid_cfg.store.clone());
    leaf_cfg.validate().expect("leaf config validates");
    expect_lifecycle(expect_ok(service.handle_request(request(
        "leaf-create",
        &leaf,
        OperationBody::Create {
            config: Box::new(leaf_cfg.clone()),
        },
    ))));
    let fork_leaf = fork_children(&service, "leaf-fork", &mid, &root_target, &[leaf.clone()]);
    assert!(
        matches!(
            fork_leaf.children[0].outcome,
            ChildForkOutcome::Loaded { .. }
        ),
        "fresh middle child must fork its inherited checkpoint: {:?}",
        fork_leaf.children[0].outcome
    );
    assert!(
        !leaf_cfg.store.join("mem.pack").exists(),
        "fresh leaf must not have a mem.pack before its own land"
    );
    let leaf_nydusd_cfg: Value = serde_json::from_slice(
        &fs::read(leaf_cfg.sandbox_dir.join("nydusd-cfg.json")).expect("read leaf nydusd config"),
    )
    .expect("leaf nydusd config JSON");
    assert_eq!(
        leaf_nydusd_cfg["agentvfs"]["parent_store"],
        json!(mid_cfg.store.to_string_lossy())
    );
    assert_eq!(
        leaf_nydusd_cfg["agentvfs"]["parent_stores"],
        json!([
            mid_cfg.store.to_string_lossy(),
            parent_config.store.to_string_lossy(),
        ])
    );
    let (leaf_fifo, leaf_log, _) = fc_guest_paths(&state_dir, "sb-leaf");
    let mut leaf_scanner = send_child_go(&leaf_fifo, &leaf_log, &quiesce, 1);
    guest_ping(&leaf_fifo, &mut leaf_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PRE_CKPT_ROOT"
    );
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/mid-live.txt",
            Duration::from_secs(10)
        ),
        "<missing>",
        "leaf forks the inherited root checkpoint, not mid's unlanded live writes"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo,
            &mut leaf_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "PRE_CKPT_RAM"
    );
    assert_eq!(
        guest_ram_get(
            &mid_fifo,
            &mut mid_scanner,
            "MID_RAM",
            Duration::from_secs(10)
        ),
        "MID_LIVE_RAM"
    );

    // Great-grandchild: leaf also forks before any own checkpoint, so the
    // parent chain [leaf store (no mem.pack), mid store (no mem.pack), root
    // store] must resolve the ancestor manifest through missing layers.
    let great = handle("sb-great", 1);
    let mut great_cfg = child_config(&parent_config, dir.path(), 2, 0);
    great_cfg.parent_store = Some(leaf_cfg.store.clone());
    great_cfg
        .validate()
        .expect("great-grandchild config validates");
    expect_lifecycle(expect_ok(service.handle_request(request(
        "great-create",
        &great,
        OperationBody::Create {
            config: Box::new(great_cfg.clone()),
        },
    ))));
    let fork_great = fork_children(
        &service,
        "great-fork",
        &leaf,
        &root_target,
        &[great.clone()],
    );
    assert!(
        matches!(
            fork_great.children[0].outcome,
            ChildForkOutcome::Loaded { .. }
        ),
        "great-grandchild must load through missing intermediate mem layers: {:?}",
        fork_great.children[0].outcome
    );
    let great_nydusd_cfg: Value = serde_json::from_slice(
        &fs::read(great_cfg.sandbox_dir.join("nydusd-cfg.json")).expect("read great nydusd config"),
    )
    .expect("great nydusd config JSON");
    assert_eq!(
        great_nydusd_cfg["agentvfs"]["parent_stores"],
        json!([
            leaf_cfg.store.to_string_lossy(),
            mid_cfg.store.to_string_lossy(),
            parent_config.store.to_string_lossy(),
        ])
    );
    let (great_fifo, great_log, _) = fc_guest_paths(&state_dir, "sb-great");
    let mut great_scanner = send_child_go(&great_fifo, &great_log, &quiesce, 1);
    guest_ping(&great_fifo, &mut great_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &great_fifo,
            &mut great_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PRE_CKPT_ROOT"
    );
    assert_eq!(
        guest_ram_get(
            &great_fifo,
            &mut great_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "PRE_CKPT_RAM"
    );
    guest_ping(&mid_fifo, &mut mid_scanner, Duration::from_secs(10));
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));

    stop_sandbox(&service, "great-stop", &great);
    stop_sandbox(&service, "leaf-stop", &leaf);
    stop_sandbox(&service, "mid-stop", &mid);
    stop_sandbox(&service, "p-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-before-checkpoint",
        json!({
            "test": "real_kvm_live_fork_child_forks_before_checkpoint_layered_chain",
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "leaf_chain": [
                mid_cfg.store.to_string_lossy(),
                parent_config.store.to_string_lossy(),
            ],
            "great_chain": [
                leaf_cfg.store.to_string_lossy(),
                mid_cfg.store.to_string_lossy(),
                parent_config.store.to_string_lossy(),
            ],
        }),
    );
}

const FC_API_PROXY_SCRIPT: &str = r#"#!/usr/bin/env python3
import os
import socket
import sys
import time

FAULT = __FAULT__
LOG = __LOG__


def log(msg):
    with open(LOG, "a", encoding="utf-8") as handle:
        handle.write(f"{time.time_ns()} {msg}\n")


def read_request(conn):
    conn.settimeout(10)
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = conn.recv(4096)
        if not chunk:
            return None
        data += chunk
    head, rest = data.split(b"\r\n\r\n", 1)
    clen = 0
    for line in head.split(b"\r\n")[1:]:
        name, _, value = line.partition(b":")
        if name.strip().lower() == b"content-length":
            clen = int(value.strip())
    while len(rest) < clen:
        chunk = conn.recv(4096)
        if not chunk:
            break
        rest += chunk
    return head + b"\r\n\r\n" + rest


def read_response(sock):
    sock.settimeout(5)
    data = b""
    while True:
        try:
            chunk = sock.recv(4096)
        except socket.timeout:
            break
        if not chunk:
            break
        data += chunk
        idx = data.find(b"\r\n\r\n")
        if idx >= 0:
            head = data[:idx].split(b"\r\n")
            parts = head[0].split()
            status = int(parts[1]) if len(parts) > 1 else 0
            clen = None
            for line in head[1:]:
                name, _, value = line.partition(b":")
                if name.strip().lower() == b"content-length":
                    try:
                        clen = int(value.strip())
                    except ValueError:
                        clen = None
            if 100 <= status < 200 or status in (204, 304):
                return data
            if clen is not None and len(data) >= idx + 4 + clen:
                return data[: idx + 4 + clen]
    return data


def take_fault(method, path, body):
    if not (method == b"PATCH" and path == b"/vm" and b"Resumed" in body):
        return None
    try:
        with open(FAULT, "r", encoding="utf-8") as handle:
            parts = handle.read().strip().split()
    except OSError:
        return None
    if len(parts) < 2 or parts[0] != "fail_resume":
        return None
    try:
        count = int(parts[1])
    except ValueError:
        return None
    if count <= 0:
        return None
    if count == 1:
        try:
            os.unlink(FAULT)
        except OSError:
            pass
    else:
        with open(FAULT, "w", encoding="utf-8") as handle:
            handle.write(f"fail_resume {count - 1}\n")
    return "fail_resume"


def handle(client, real_sock):
    req = read_request(client)
    if req is None:
        return
    header_end = req.find(b"\r\n\r\n")
    if header_end < 0:
        return
    request_line = req[: req.find(b"\r\n")].split()
    if len(request_line) < 2:
        return
    method, path = request_line[0], request_line[1]
    body = req[header_end + 4 :]
    upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    upstream.connect(real_sock)
    upstream.settimeout(10)
    mode = take_fault(method, path, body)
    if mode == "fail_resume":
        log("PATCH Resumed fail")
        upstream.close()
        client.sendall(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        return
    upstream.sendall(req)
    response = read_response(upstream)
    upstream.close()
    client.sendall(response)


def main():
    api, real_sock = sys.argv[1], sys.argv[2]
    deadline = time.time() + 30.0
    while time.time() < deadline:
        if os.path.exists(real_sock):
            probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                probe.connect(real_sock)
                probe.close()
                break
            except OSError:
                probe.close()
        time.sleep(0.01)
    else:
        log("PROXY ERROR real firecracker socket not ready")
        sys.exit(3)
    try:
        os.unlink(api)
    except OSError:
        pass
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(api)
    server.listen(16)
    log("PROXY READY")
    while True:
        conn, _ = server.accept()
        try:
            handle(conn, real_sock)
        except Exception as exc:  # noqa: BLE001
            log(f"ERROR {exc}")
        finally:
            try:
                conn.close()
            except OSError:
                pass


if __name__ == "__main__":
    main()
"#;

const FC_API_WRAPPER_SCRIPT: &str = r#"#!/usr/bin/env python3
import os
import subprocess
import sys

REAL = __REAL__
PROXY = __PROXY__


def main():
    args = sys.argv[1:]
    api = None
    for index, arg in enumerate(args):
        if arg == "--api-sock" and index + 1 < len(args):
            api = args[index + 1]
    if not api:
        os.execv(REAL, [REAL] + args)
    real_sock = api + ".real"
    try:
        os.unlink(real_sock)
    except OSError:
        pass
    forwarded = []
    skip = False
    for arg in args:
        if skip:
            skip = False
            forwarded.extend(["--api-sock", real_sock])
            continue
        if arg == "--api-sock":
            skip = True
            continue
        forwarded.append(arg)
    subprocess.Popen(
        [sys.executable, PROXY, api, real_sock],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    os.execv(REAL, [REAL] + forwarded)


if __name__ == "__main__":
    main()
"#;

fn write_fc_api_proxy(dir: &Path, real_fc: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let proxy_script = dir.join("fc-api-proxy.py");
    let wrapper = dir.join("fc-api-wrapper.py");
    let fault = dir.join("fc-api-fault");
    let log = dir.join("fc-api-proxy.log");
    let quote = |path: &Path| {
        serde_json::to_string(path.to_string_lossy().as_ref()).expect("quote proxy path")
    };
    let proxy_content = FC_API_PROXY_SCRIPT
        .replace("__FAULT__", &quote(&fault))
        .replace("__LOG__", &quote(&log));
    fs::write(&proxy_script, proxy_content).expect("write fc api proxy");
    fs::set_permissions(&proxy_script, fs::Permissions::from_mode(0o755))
        .expect("chmod fc api proxy");
    let wrapper_content = FC_API_WRAPPER_SCRIPT
        .replace("__REAL__", &quote(real_fc))
        .replace("__PROXY__", &quote(&proxy_script));
    fs::write(&wrapper, wrapper_content).expect("write fc api wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod fc api wrapper");
    (wrapper, fault, log)
}

fn set_fc_resume_fault(fault: &Path, mode: &str, count: u32) {
    fs::write(fault, format!("{mode} {count}\n")).expect("write fc resume fault");
}

fn record_extra_string(
    state_dir: &Path,
    sandbox_id: &str,
    role: &str,
    key: &str,
) -> Option<String> {
    process_record_for(state_dir, sandbox_id, role)
        .extra
        .and_then(|extra| extra.get(key).and_then(Value::as_str).map(str::to_string))
}

#[test]
fn real_kvm_live_fork_pooled_active_fc_api_socket_checkpoint_pending_land() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fa");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let (fc_wrapper, fault, _proxy_log) = write_fc_api_proxy(dir.path(), &env.firecracker);
    let mut parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        1,
        ForkServeMode::Family,
        3_000,
    );
    parent_config.firecracker.as_mut().unwrap().binary = fc_wrapper;
    parent_config.validate().expect("parent config validates");
    let parent_default_fc = parent_config
        .derived_sockets()
        .expect("parent sockets")
        .firecracker_api;
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    assert!(
        parent_default_fc.exists(),
        "cold parent FC socket missing after Start"
    );
    let warm = warm_slots(&parent_config, &parent);
    assert_eq!(warm.len(), 1, "parent create warms one slot: {warm:?}");
    let (warm_pid, warm_ticks, warm_socket) = warm[0].clone();

    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "POOL_API_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "POOL_API_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);

    // Pooled restore: the parent claims the warm slot; all later FC API
    // traffic (checkpoint/pending land resume fences) must use the claimed
    // slot socket while the default cold fc.sock is absent.
    let restore = expect_restore(expect_ok(service.handle_request(request(
        "p-restore-pooled",
        &parent,
        OperationBody::Restore {
            target: root_target.clone(),
        },
    ))));
    restore.validate().unwrap();
    let parent_fc = process_record_for(&state_dir, "sb-parent", "firecracker");
    assert_eq!(parent_fc.identity.unwrap().pid, warm_pid);
    assert!(record_extra_bool(&state_dir, "sb-parent", "pooled"));
    assert_eq!(
        record_extra_string(&state_dir, "sb-parent", "firecracker", "fc_api_socket").as_deref(),
        Some(warm_socket.to_string_lossy().as_ref())
    );
    assert_socket_absent(&parent_default_fc);
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "POOL_API_ROOT"
    );
    assert_eq!(
        guest_ram_get(&p_fifo, &mut p_scanner, "ROOT_RAM", Duration::from_secs(10)),
        "POOL_API_RAM"
    );

    // Normal live checkpoint after pooled restore (resume fence on slot sock).
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/after-pooled-restore.txt",
        "POOLED_RESTORE",
        Duration::from_secs(10),
    );
    let pooled_diff = checkpoint_sandbox(&service, "p-pooled-diff", &parent);
    assert_eq!(pooled_diff.manifest_depth, Some(1));
    assert_socket_absent(&parent_default_fc);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/after-pooled-restore.txt",
            Duration::from_secs(10)
        ),
        "POOLED_RESTORE"
    );

    // Pending checkpoint (resume fault) + same-id Land retry after pooled
    // restore: the fault must be consumed on the claimed slot socket.
    set_fc_resume_fault(&fault, "fail_resume", 1);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/pooled-pending.txt",
        "POOLED_PENDING",
        Duration::from_secs(10),
    );
    let pending_error = expect_error(service.handle_request(request(
        "p-pooled-pending",
        &parent,
        OperationBody::Checkpoint,
    )));
    match &pending_error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-resume"), "{reason}");
        }
        other => panic!("expected InvalidRequest firecracker-resume, got {other:?}"),
    }
    assert!(
        !fault.exists(),
        "resume fault was not consumed by the claimed slot socket proxy"
    );
    assert_socket_absent(&parent_default_fc);
    let status = expect_status(expect_ok(service.handle_request(request(
        "p-pooled-pending-status",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    let pending = status.pending.expect("pooled pending retained");
    assert_eq!(pending.state, PendingState::Captured);
    let pooled_artifact = pending.captured.expect("pooled pending artifact");
    assert_socket_absent(&parent_default_fc);
    let pooled_land = expect_checkpoint(expect_ok(service.handle_request(request(
        "p-pooled-pending",
        &parent,
        OperationBody::Land {
            artifact: pooled_artifact,
        },
    ))));
    pooled_land.validate(CaptureMode::LiveDeferred).unwrap();
    let pooled_commit = pooled_land.commit.expect("pooled land commit");
    assert_socket_absent(&parent_default_fc);
    let status = expect_status(expect_ok(service.handle_request(request(
        "p-pooled-landed-status",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/pooled-pending.txt",
            Duration::from_secs(10)
        ),
        "POOLED_PENDING"
    );

    // Pooled fork: child claims its own warm slot; the child's default cold
    // fc.sock never exists and checkpoint/pending-land must use the slot sock.
    let child = handle("sb-poolchild", 1);
    let child_cfg = child_config(&parent_config, dir.path(), 0, 1);
    let child_default_fc = child_cfg
        .derived_sockets()
        .expect("child sockets")
        .firecracker_api;
    expect_lifecycle(expect_ok(service.handle_request(request(
        "c-pooled-create",
        &child,
        OperationBody::Create {
            config: Box::new(child_cfg.clone()),
        },
    ))));
    let child_warm = warm_slots(&child_cfg, &child);
    assert_eq!(child_warm.len(), 1, "child create warms one slot");
    let (child_warm_pid, child_warm_ticks, child_warm_socket) = child_warm[0].clone();
    assert_socket_absent(&child_default_fc);
    let fork = fork_children(
        &service,
        "p-pooled-fork",
        &parent,
        &root_target,
        &[child.clone()],
    );
    assert!(matches!(
        fork.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let child_fc = process_record_for(&state_dir, "sb-poolchild", "firecracker");
    assert_eq!(child_fc.identity.unwrap().pid, child_warm_pid);
    assert!(record_extra_bool(&state_dir, "sb-poolchild", "pooled"));
    assert_eq!(
        record_extra_string(&state_dir, "sb-poolchild", "firecracker", "fc_api_socket").as_deref(),
        Some(child_warm_socket.to_string_lossy().as_ref())
    );
    assert_socket_absent(&child_default_fc);
    let child_warm_after = warm_slots(&child_cfg, &child);
    assert_eq!(child_warm_after.len(), 1);
    assert_ne!(child_warm_after[0].0, child_warm_pid);
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-poolchild");
    let mut c_scanner = send_child_go(&c_fifo, &c_log, &quiesce, 1);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "POOL_API_ROOT"
    );

    guest_write(
        &c_fifo,
        &mut c_scanner,
        "/child-pooled.txt",
        "CHILD_POOLED",
        Duration::from_secs(10),
    );
    let child_ckpt = checkpoint_sandbox(&service, "c-pooled-ckpt", &child);
    assert_eq!(child_ckpt.manifest_depth, Some(1));
    assert_socket_absent(&child_default_fc);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/child-pooled.txt",
            Duration::from_secs(10)
        ),
        "CHILD_POOLED"
    );

    set_fc_resume_fault(&fault, "fail_resume", 1);
    guest_write(
        &c_fifo,
        &mut c_scanner,
        "/child-pending.txt",
        "CHILD_PENDING",
        Duration::from_secs(10),
    );
    let child_pending_error = expect_error(service.handle_request(request(
        "c-pooled-pending",
        &child,
        OperationBody::Checkpoint,
    )));
    match &child_pending_error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-resume"), "{reason}");
        }
        other => panic!("expected InvalidRequest firecracker-resume, got {other:?}"),
    }
    assert!(
        !fault.exists(),
        "child resume fault was not consumed by the claimed slot socket proxy"
    );
    assert_socket_absent(&child_default_fc);
    let child_status = expect_status(expect_ok(service.handle_request(request(
        "c-pooled-pending-status",
        &child,
        OperationBody::Status,
    ))));
    assert_eq!(child_status.state, SandboxState::CapturedPending);
    let child_pending = child_status.pending.expect("child pending retained");
    assert_eq!(child_pending.state, PendingState::Captured);
    let child_artifact = child_pending.captured.expect("child pending artifact");
    assert_socket_absent(&child_default_fc);
    let child_land = expect_checkpoint(expect_ok(service.handle_request(request(
        "c-pooled-pending",
        &child,
        OperationBody::Land {
            artifact: child_artifact,
        },
    ))));
    child_land.validate(CaptureMode::LiveDeferred).unwrap();
    let child_commit = child_land.commit.expect("child land commit");
    assert_socket_absent(&child_default_fc);
    let child_status = expect_status(expect_ok(service.handle_request(request(
        "c-pooled-landed-status",
        &child,
        OperationBody::Status,
    ))));
    assert_eq!(child_status.state, SandboxState::Running);
    assert!(child_status.pending.is_none());
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/child-pending.txt",
            Duration::from_secs(10)
        ),
        "CHILD_PENDING"
    );
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));

    let parent_pool_root = pool_state_path(&parent_config, &parent)
        .parent()
        .expect("parent pool root")
        .to_path_buf();
    let child_pool_root = pool_state_path(&child_cfg, &child)
        .parent()
        .expect("child pool root")
        .to_path_buf();
    let parent_warm_after = warm_slots(&parent_config, &parent);
    let child_warm_identities: Vec<ProcessIdentity> = child_warm_after
        .iter()
        .map(|(pid, ticks, _)| ProcessIdentity {
            pid: *pid,
            start_time_ticks: *ticks,
        })
        .collect();
    let parent_warm_identities: Vec<ProcessIdentity> = parent_warm_after
        .iter()
        .map(|(pid, ticks, _)| ProcessIdentity {
            pid: *pid,
            start_time_ticks: *ticks,
        })
        .collect();
    stop_sandbox(&service, "c-pooled-stop", &child);
    stop_sandbox(&service, "p-pooled-stop", &parent);
    assert_socket_absent(&parent_default_fc);
    assert_socket_absent(&child_default_fc);
    assert!(!parent_pool_root.exists());
    assert!(!child_pool_root.exists());
    assert!(!parent_config.socket_dir.join("pool").exists());
    assert!(!child_cfg.socket_dir.join("pool").exists());
    for identity in [
        ProcessIdentity {
            pid: warm_pid,
            start_time_ticks: warm_ticks,
        },
        ProcessIdentity {
            pid: child_warm_pid,
            start_time_ticks: child_warm_ticks,
        },
    ]
    .into_iter()
    .chain(parent_warm_identities)
    .chain(child_warm_identities)
    {
        wait_identity_not_running(identity);
    }
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-pooled-active-socket",
        json!({
            "test": "real_kvm_live_fork_pooled_active_fc_api_socket_checkpoint_pending_land",
            "root_commit": hash_to_hex(&root_commit),
            "pooled_restore_commit": hash_to_hex(&pooled_commit),
            "pooled_restore_manifest": hash_to_hex(&pooled_land.manifest.expect("pooled manifest")),
            "child_pooled_commit": hash_to_hex(&child_commit),
            "parent_warm_pid": warm_pid,
            "child_warm_pid": child_warm_pid,
            "child_pooled_fc_api_socket": child_warm_socket.to_string_lossy(),
        }),
    );
}

const SLOW_FC_HELPER_SENTINEL: &str = "slow-fc-sentinel";
const SLOW_FC_HELPER_STARTED: &str = "slow-fc-started";
const SLOW_MEM_HELPER_SENTINEL: &str = "slow-memsnap-sentinel";
const SLOW_MEM_HELPER_STARTED: &str = "slow-memsnap-started";

fn write_slow_fc_wrapper(dir: &Path, real_fc: &Path) -> PathBuf {
    let wrapper = dir.join("slow-fc-wrapper.py");
    let sentinel = dir.join(SLOW_FC_HELPER_SENTINEL);
    let started = dir.join(SLOW_FC_HELPER_STARTED);
    let quote =
        |path: &Path| serde_json::to_string(path.to_string_lossy().as_ref()).expect("quote path");
    let script = format!(
        "#!/usr/bin/env python3\nimport os, sys, time\nREAL={}\nSENTINEL={}\nSTARTED={}\nargs=sys.argv[1:]\nif os.path.exists(SENTINEL):\n    with open(STARTED, 'w') as handle:\n        handle.write(str(os.getpid()))\n    time.sleep(30)\nos.execv(REAL, [REAL] + args)\n",
        quote(real_fc),
        quote(&sentinel),
        quote(&started)
    );
    fs::write(&wrapper, script).expect("write slow fc wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))
        .expect("chmod slow fc wrapper");
    wrapper
}

fn real_memsnap_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("current test exe");
    let deps = exe.parent().expect("test exe dir");
    let debug = deps.parent().expect("target debug dir");
    let candidate = debug.join("memsnap");
    assert!(
        candidate.is_file(),
        "memsnap binary missing at {}",
        candidate.display()
    );
    candidate
}

fn write_slow_memsnap_wrapper(dir: &Path, real_memsnap: &Path) -> PathBuf {
    let wrapper = dir.join("slow-memsnap-wrapper.py");
    let sentinel = dir.join(SLOW_MEM_HELPER_SENTINEL);
    let started = dir.join(SLOW_MEM_HELPER_STARTED);
    let quote =
        |path: &Path| serde_json::to_string(path.to_string_lossy().as_ref()).expect("quote path");
    let script = format!(
        "#!/usr/bin/env python3\nimport os, sys, time\nREAL={}\nSENTINEL={}\nSTARTED={}\nargs=sys.argv[1:]\nif os.path.exists(SENTINEL) and any(arg.endswith('/c0s/srv.sock') for arg in args):\n    with open(STARTED, 'w') as handle:\n        handle.write(str(os.getpid()))\n    time.sleep(30)\nos.execv(REAL, [REAL] + args)\n",
        quote(real_memsnap),
        quote(&sentinel),
        quote(&started)
    );
    fs::write(&wrapper, script).expect("write slow memsnap wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))
        .expect("chmod slow memsnap wrapper");
    wrapper
}

fn state_process_value_identity(
    state_dir: &Path,
    sandbox_id: &str,
    role: &str,
) -> Option<ProcessIdentity> {
    let value = process_state_value(state_dir, sandbox_id);
    value["processes"].as_array().and_then(|processes| {
        processes
            .iter()
            .find(|process| process["role"] == json!(role))
            .and_then(|process| {
                let identity = process.get("identity")?;
                Some(ProcessIdentity {
                    pid: identity["pid"].as_u64()? as u32,
                    start_time_ticks: identity["start_time_ticks"].as_u64()?,
                })
            })
    })
}

#[test]
fn real_kvm_live_cold_fc_pre_ready_crash_recovery() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fcr");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let _wrapper = write_slow_fc_wrapper(dir.path(), &env.firecracker);
    let state_dir = dir.join("state");
    let exe = std::env::current_exe().expect("current test exe");
    let helper_log = dir.join("pre-ready-fc-helper.log");
    let mut helper = Command::new(exe)
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "fork_live::fork_pre_ready_fc_helper",
        ])
        .env("AGENTVFS_FORK_PRE_READY_DIR", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&helper_log)
                .expect("helper log"),
        ))
        .stderr(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dir.join("pre-ready-fc-helper.err"))
                .expect("helper err"),
        ))
        .spawn()
        .expect("spawn pre-ready fc helper");
    let setup_path = dir.join("pre-ready-fc-ready.json");
    assert!(
        wait_file(&setup_path, Duration::from_secs(90)),
        "pre-ready fc helper did not set up; log: {}",
        fs::read_to_string(&helper_log).unwrap_or_default()
    );
    let setup: Value =
        serde_json::from_slice(&fs::read(&setup_path).expect("read setup")).expect("setup JSON");
    let root_commit =
        agentvfs::hash::hex_to_hash_strict(setup["root_commit"].as_str().expect("commit"))
            .expect("commit hex");
    let root_manifest =
        agentvfs::hash::hex_to_hash_strict(setup["root_manifest"].as_str().expect("manifest"))
            .expect("manifest hex");
    let started_path = dir.path().join(SLOW_FC_HELPER_STARTED);
    assert!(
        wait_file(&started_path, Duration::from_secs(30)),
        "slow FC wrapper never entered the pre-readiness window"
    );
    let started_pid: u32 = fs::read_to_string(&started_path)
        .expect("read started pid")
        .trim()
        .parse()
        .expect("parse started pid");
    let mut parent_config = build_parent_config_at(
        &env,
        dir.path(),
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    parent_config.firecracker.as_mut().unwrap().binary = dir.path().join("slow-fc-wrapper.py");
    let parent_default_fc = parent_config
        .derived_sockets()
        .expect("parent sockets")
        .firecracker_api;
    let persisted_fc = state_process_value_identity(&state_dir, "sb-parent", "firecracker")
        .expect("persisted firecracker record before readiness");
    assert_eq!(
        persisted_fc.pid, started_pid,
        "cold FC identity must be persisted before API readiness"
    );
    assert!(
        !parent_default_fc.exists(),
        "FC API socket must not exist yet in the pre-readiness window"
    );
    assert!(
        matches!(
            observe_process(&persisted_fc).expect("observe slow fc"),
            ProcessObservation::Running { .. }
        ),
        "slow FC must be live while blocked before readiness"
    );

    kill_pid(helper.id(), libc::SIGKILL);
    let status = helper.wait().expect("wait helper");
    assert!(!status.success());
    assert!(
        matches!(
            observe_process(&persisted_fc).expect("observe orphan slow fc"),
            ProcessObservation::Running { .. }
        ),
        "slow FC must remain an orphan after the Runtime crash"
    );
    let _ = fs::remove_file(dir.path().join(SLOW_FC_HELPER_SENTINEL));

    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = open_service(&state_dir, Arc::clone(&backend2));
    let parent = handle("sb-parent", 1);
    let recovered = expect_recovery(expect_ok(service2.handle_request(request(
        "pre-ready-fc-recover",
        &parent,
        OperationBody::Recover,
    ))));
    assert_eq!(recovered.head, Some(root_commit));
    wait_identity_not_running(persisted_fc);
    assert_socket_absent(&parent_default_fc);
    let restore = expect_restore(expect_ok(service2.handle_request(request(
        "pre-ready-fc-restore",
        &parent,
        OperationBody::Restore {
            target: child_checkpoint_ref(root_commit, root_manifest, 1),
        },
    ))));
    restore.validate().unwrap();
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "PRE_READY_ROOT"
    );
    assert_eq!(
        guest_ram_get(&p_fifo, &mut p_scanner, "ROOT_RAM", Duration::from_secs(10)),
        "PRE_READY_RAM"
    );
    stop_sandbox(&service2, "pre-ready-fc-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-pre-ready-fc",
        json!({
            "test": "real_kvm_live_cold_fc_pre_ready_crash_recovery",
            "persisted_fc_pid": started_pid,
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
        }),
    );
}

#[test]
#[ignore]
fn fork_pre_ready_fc_helper() {
    let Ok(dir_path) = std::env::var("AGENTVFS_FORK_PRE_READY_DIR") else {
        return;
    };
    let base = PathBuf::from(dir_path);
    let Some(env) = real_env() else {
        return;
    };
    let initrd = base.join("initramfs.cpio.gz");
    let bootstrap = base.join("boot.rafs");
    let mut parent_config = build_parent_config_at(
        &env,
        &base,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    parent_config.firecracker.as_mut().unwrap().binary = base.join("slow-fc-wrapper.py");
    parent_config.validate().expect("helper config validates");
    let state_dir = base.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) = load_test_parent(
        &env,
        &ForkDir {
            path: PathBuf::from("/nonexistent-fork-helper-dir"),
            transcript: Vec::new(),
        },
        &parent_config,
        &state_dir,
    );
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "PRE_READY_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "PRE_READY_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root-pre-ready", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let ready = json!({
        "root_commit": hash_to_hex(&root_commit),
        "root_manifest": hash_to_hex(&root_manifest),
    });
    let tmp = base.join("pre-ready-fc-ready.tmp");
    fs::write(&tmp, serde_json::to_vec(&ready).unwrap()).expect("write ready tmp");
    fs::rename(&tmp, base.join("pre-ready-fc-ready.json")).expect("publish ready");
    fs::write(base.join(SLOW_FC_HELPER_SENTINEL), b"1").expect("enable slow fc");
    let result = service.handle_request(request(
        "p-restore-pre-ready",
        &parent,
        OperationBody::Restore { target },
    ));
    let error = json!({"response": format!("{result:?}")});
    let _ = fs::write(
        base.join("pre-ready-fc-result.json"),
        serde_json::to_vec(&error).unwrap(),
    );
    loop {
        std::thread::sleep(Duration::from_secs(30));
    }
}

#[test]
fn real_kvm_live_family_serve_pre_ready_crash_recovery() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fsr");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let real_memsnap = real_memsnap_binary();
    let wrapper = write_slow_memsnap_wrapper(dir.path(), &real_memsnap);
    let state_dir = dir.join("state");
    let exe = std::env::current_exe().expect("current test exe");
    let helper_log = dir.join("pre-ready-family-helper.log");
    let mut helper = Command::new(exe)
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "fork_live::fork_pre_ready_family_helper",
        ])
        .env("AGENTVFS_FORK_PRE_READY_DIR", dir.path())
        .env("AGENTVFS_MEMSNAP_BIN", &wrapper)
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&helper_log)
                .expect("helper log"),
        ))
        .stderr(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dir.join("pre-ready-family-helper.err"))
                .expect("helper err"),
        ))
        .spawn()
        .expect("spawn pre-ready family helper");
    let setup_path = dir.join("pre-ready-family-ready.json");
    assert!(
        wait_file(&setup_path, Duration::from_secs(90)),
        "pre-ready family helper did not set up; log: {}",
        fs::read_to_string(&helper_log).unwrap_or_default()
    );
    let setup: Value =
        serde_json::from_slice(&fs::read(&setup_path).expect("read setup")).expect("setup JSON");
    let root_commit =
        agentvfs::hash::hex_to_hash_strict(setup["root_commit"].as_str().expect("commit"))
            .expect("commit hex");
    let root_manifest =
        agentvfs::hash::hex_to_hash_strict(setup["root_manifest"].as_str().expect("manifest"))
            .expect("manifest hex");
    let started_path = dir.path().join(SLOW_MEM_HELPER_STARTED);
    assert!(
        wait_file(&started_path, Duration::from_secs(30)),
        "slow memsnap wrapper never entered the family-serve pre-readiness window"
    );
    let started_pid: u32 = fs::read_to_string(&started_path)
        .expect("read started pid")
        .trim()
        .parse()
        .expect("parse started pid");
    let parent_config = build_parent_config_at(
        &env,
        dir.path(),
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let child_cfg = child_config(&parent_config, dir.path(), 0, 0);
    let persisted_serve = state_process_value_identity(&state_dir, "sb-child", "serve")
        .expect("family serve identity persisted by post-spawn hook");
    assert_eq!(
        persisted_serve.pid, started_pid,
        "family serve identity must be persisted before all-socket readiness"
    );
    assert!(
        state_process_value_identity(&state_dir, "sb-child", "firecracker").is_none(),
        "family serve hook must run before child FC preparation"
    );
    assert_socket_absent(&child_cfg.socket_dir.join("srv.sock"));
    assert_socket_absent(&child_cfg.socket_dir.join("srvb.sock"));
    let precreated_nydusd = state_process_value_identity(&state_dir, "sb-child", "nydusd")
            .expect("pre-created child nydusd record");

    kill_pid(helper.id(), libc::SIGKILL);
    let status = helper.wait().expect("wait helper");
    assert!(!status.success());
    assert!(
        matches!(
            observe_process(&persisted_serve).expect("observe orphan family serve"),
            ProcessObservation::Running { .. }
        ),
        "family serve must remain an orphan after the Runtime crash"
    );
    let _ = fs::remove_file(dir.path().join(SLOW_MEM_HELPER_SENTINEL));

    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = open_service(&state_dir, Arc::clone(&backend2));
    let parent = handle("sb-parent", 1);
    let child = handle("sb-child", 1);
    let child_recover = expect_recovery(expect_ok(service2.handle_request(request(
        "pre-ready-family-recover-child",
        &child,
        OperationBody::Recover,
    ))));
    assert!(child_recover.head.is_none());
    for identity in [persisted_serve, precreated_nydusd] {
        wait_identity_not_running(identity);
    }
    assert_socket_absent(&child_cfg.socket_dir.join("srv.sock"));
    assert_socket_absent(&child_cfg.socket_dir.join("srvb.sock"));
    assert!(!child_cfg.sandbox_dir.join("target-pins").exists());
    let parent_recover = expect_recovery(expect_ok(service2.handle_request(request(
        "pre-ready-family-recover-parent",
        &parent,
        OperationBody::Recover,
    ))));
    assert_eq!(parent_recover.head, Some(root_commit));
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let restore = expect_restore(expect_ok(service2.handle_request(request(
        "pre-ready-family-restore-parent",
        &parent,
        OperationBody::Restore {
            target: root_target.clone(),
        },
    ))));
    restore.validate().unwrap();
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "FAMILY_PRE_ROOT"
    );

    // Retry fork cleanly with the recovered parent and a fresh child.
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let child2 = handle("sb-child2", 1);
    let child2_cfg = child_config(&parent_config, dir.path(), 1, 0);
    expect_lifecycle(expect_ok(service2.handle_request(request(
        "pre-ready-family-child2-create",
        &child2,
        OperationBody::Create {
            config: Box::new(child2_cfg.clone()),
        },
    ))));
    let fork2 = fork_children(
        &service2,
        "pre-ready-family-child2-fork",
        &parent,
        &root_target,
        &[child2.clone()],
    );
    assert!(matches!(
        fork2.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let (c2_fifo, c2_log, _) = fc_guest_paths(&state_dir, "sb-child2");
    let mut c2_scanner = send_child_go(&c2_fifo, &c2_log, &quiesce, 1);
    guest_ping(&c2_fifo, &mut c2_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c2_fifo,
            &mut c2_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "FAMILY_PRE_ROOT"
    );
    stop_sandbox(&service2, "pre-ready-family-child2-stop", &child2);
    stop_sandbox(&service2, "pre-ready-family-parent-stop", &parent);
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-pre-ready-family",
        json!({
            "test": "real_kvm_live_family_serve_pre_ready_crash_recovery",
            "persisted_serve_pid": started_pid,
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "retry_fork": true,
        }),
    );
}

#[test]
#[ignore]
fn fork_pre_ready_family_helper() {
    let Ok(dir_path) = std::env::var("AGENTVFS_FORK_PRE_READY_DIR") else {
        return;
    };
    let base = PathBuf::from(dir_path);
    let Some(env) = real_env() else {
        return;
    };
    let initrd = base.join("initramfs.cpio.gz");
    let bootstrap = base.join("boot.rafs");
    let mut parent_config = build_parent_config_at(
        &env,
        &base,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    parent_config.timeouts.ready_ms = 60_000;
    let state_dir = base.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) = load_test_parent(
        &env,
        &ForkDir {
            path: PathBuf::from("/nonexistent-fork-helper-dir"),
            transcript: Vec::new(),
        },
        &parent_config,
        &state_dir,
    );
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "FAMILY_PRE_ROOT",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root-pre-ready-family", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let child = handle("sb-child", 1);
    let child_cfg = child_config(&parent_config, &base, 0, 0);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "pre-ready-family-child-create",
        &child,
        OperationBody::Create {
            config: Box::new(child_cfg),
        },
    ))));
    let ready = json!({
        "root_commit": hash_to_hex(&root_commit),
        "root_manifest": hash_to_hex(&root_manifest),
    });
    let tmp = base.join("pre-ready-family-ready.tmp");
    fs::write(&tmp, serde_json::to_vec(&ready).unwrap()).expect("write ready tmp");
    fs::rename(&tmp, base.join("pre-ready-family-ready.json")).expect("publish ready");
    expect_restore(expect_ok(service.handle_request(request(
        "pre-ready-family-restore",
        &parent,
        OperationBody::Restore {
            target: root_target.clone(),
        },
    ))));
    let warmup = handle("sb-warmup", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "pre-ready-family-warmup-create",
        &warmup,
        OperationBody::Create {
            config: Box::new(child_config(&parent_config, &base, 1, 0)),
        },
    ))));
    fork_children(
        &service,
        "pre-ready-family-warmup-fork",
        &parent,
        &root_target,
        &[warmup.clone()],
    );
    stop_sandbox(&service, "pre-ready-family-warmup-stop", &warmup);
    fs::write(base.join(SLOW_MEM_HELPER_SENTINEL), b"1").expect("enable slow memsnap");
    let result = service.handle_request(fork_request(
        "pre-ready-family-fork",
        &parent,
        &root_target,
        &[child],
    ));
    let _ = fs::write(
        base.join("pre-ready-family-result.json"),
        serde_json::to_vec(&json!({"response": format!("{result:?}")})).unwrap(),
    );
    loop {
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn runtime_pin_files(pins_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(pins_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("runtime-"))
        })
        .collect()
}

fn child_nydusd_pins(pins_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(pins_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("c-"))
        })
        .collect()
}

#[test]
fn real_kvm_live_family_last_child_pin_barrier_and_gc_reclaim() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fbar");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/base.txt",
        "BARRIER_BASE",
        Duration::from_secs(10),
    );
    let base = checkpoint_sandbox(&service, "bar-base", &parent);
    let base_commit = base.commit.expect("base commit");
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "BARRIER_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "BARRIER_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "bar-root", &parent);
    let root_commit = root.commit.expect("root commit");
    let root_manifest = root.manifest.expect("root manifest");
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);

    let child0 = handle("sb-bar0", 1);
    let child1 = handle("sb-bar1", 1);
    let child0_cfg = child_config(&parent_config, dir.path(), 0, 0);
    let child1_cfg = child_config(&parent_config, dir.path(), 1, 0);
    for (handle, cfg) in [(&child0, &child0_cfg), (&child1, &child1_cfg)] {
        expect_lifecycle(expect_ok(service.handle_request(request(
            "bar-create",
            handle,
            OperationBody::Create {
                config: Box::new(cfg.clone()),
            },
        ))));
    }
    let fork = fork_children(
        &service,
        "bar-fork",
        &parent,
        &root_target,
        &[child0.clone(), child1.clone()],
    );
    for (index, outcome) in fork.children.iter().enumerate() {
        assert!(
            matches!(outcome.outcome, ChildForkOutcome::Loaded { .. }),
            "family pin-barrier child {index} must load: {:?}",
            outcome.outcome
        );
    }
    assert!(
        fork.family_serve.is_some(),
        "family-mode fork must share a serve"
    );
    let family_serve_identity = process_record_identity(&state_dir, "sb-bar0", "serve");
    assert_eq!(
        family_serve_identity,
        process_record_identity(&state_dir, "sb-bar1", "serve"),
        "both family children must record the same shared serve identity"
    );

    // Stop the parent so the root store writer lock is free for GC while the
    // family children and shared serve stay live.
    stop_sandbox(&service, "bar-parent-stop", &parent);
    let root_pins = runtime_pin_files(&parent_config.store.join("pins"));
    assert_eq!(
        root_pins.len(),
        2,
        "each family child must hold one root-layer lifetime pin"
    );
    for pin in &root_pins {
        assert!(
            pin_live_locked(pin),
            "family child lifetime pin must be live-locked: {}",
            pin.display()
        );
    }
    let child0_owner_dir = child0_cfg.sandbox_dir.join("target-pins");
    let child1_owner_dir = child1_cfg.sandbox_dir.join("target-pins");
    for owner_dir in [&child0_owner_dir, &child1_owner_dir] {
        assert!(
            fs::read_dir(owner_dir)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false),
            "child pin ownership missing at {}",
            owner_dir.display()
        );
    }

    // Make the forked target non-head-reachable so runtime pins are the only
    // protection for its exact closure.
    let root_writer = ObjectStore::new_pack(&parent_config.store);
    root_writer.init_layout().expect("init root writer");
    root_writer
        .write_ref("main", &base_commit)
        .expect("move root head back to base");
    let refs = root_writer.list_refs().expect("list root refs");
    for (name, target) in refs {
        if name != "main" && target == root_commit {
            assert!(
                root_writer
                    .delete_ref(&name)
                    .expect("delete root target history ref"),
                "history ref {name} missing during delete"
            );
        }
    }
    let root_ro =
        ObjectStore::new_pack_read_only(&parent_config.store).expect("open root read-only");
    assert_eq!(
        root_ro.read_ref("main").expect("read root head"),
        Some(base_commit)
    );
    assert!(
        root_ro
            .list_refs()
            .expect("list refs")
            .iter()
            .all(|(_, target)| *target != root_commit),
        "root target must be non-head-reachable"
    );
    drop(root_ro);
    let gc_error = root_writer
        .gc(true)
        .expect_err("live family child pins must refuse root GC");
    let gc_refused = gc_error.to_string();
    assert!(
        gc_refused.contains("gc refused") && gc_refused.contains("live child pin"),
        "unexpected live-pin GC error: {gc_refused}"
    );
    drop(root_writer);

    // Stop the first (non-last) child: its direct processes die, but the
    // shared family serve still owns the closure. Every pin and ownership
    // sidecar must remain live until the final family owner exits.
    stop_sandbox(&service, "bar-child0-stop", &child0);
    assert!(
        matches!(
            observe_process(&family_serve_identity).expect("observe family serve"),
            ProcessObservation::Running { .. }
        ),
        "family serve must stay alive for the remaining child"
    );
    let pins_after_first_stop = runtime_pin_files(&parent_config.store.join("pins"));
    assert_eq!(
        pins_after_first_stop.len(),
        root_pins.len(),
        "non-last child stop must not drop lifetime pins while the family serve lives"
    );
    for pin in &pins_after_first_stop {
        assert!(
            pin_live_locked(pin),
            "pin must remain live-locked after first child stop: {}",
            pin.display()
        );
    }
    for owner_dir in [&child0_owner_dir, &child1_owner_dir] {
        assert!(
            fs::read_dir(owner_dir)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false),
            "ownership sidecar must remain until family serve reaped: {}",
            owner_dir.display()
        );
    }
    let gc_writer = ObjectStore::new_pack(&parent_config.store);
    gc_writer.init_layout().expect("init second root writer");
    let gc_error = gc_writer
        .gc(true)
        .expect_err("family serve keep-alive pin must still refuse GC");
    let gc_refused_shared = gc_error.to_string();
    assert!(
        gc_refused_shared.contains("gc refused") && gc_refused_shared.contains("live child pin"),
        "unexpected shared-family GC error: {gc_refused_shared}"
    );
    drop(gc_writer);

    // Stop the last child: the family serve shutdown is confirmed, then all
    // pins/sidecars are released and GC can reclaim the unreachable target.
    stop_sandbox(&service, "bar-child1-stop", &child1);
    wait_identity_not_running(family_serve_identity);
    assert!(
        runtime_pin_files(&parent_config.store.join("pins")).is_empty(),
        "lifetime pins must be removed once the final family owner exits"
    );
    assert!(
        !child0_owner_dir.exists(),
        "stopped first child pin ownership must be released with the family serve"
    );
    assert!(
        !child1_owner_dir.exists(),
        "last child pin ownership must be released with the family serve"
    );
    let root_writer = ObjectStore::new_pack(&parent_config.store);
    root_writer.init_layout().expect("init final root writer");
    root_writer
        .gc(true)
        .expect("GC must succeed after final family owner exit");
    drop(root_writer);
    let root_ro =
        ObjectStore::new_pack_read_only(&parent_config.store).expect("open final root read-only");
    assert_eq!(
        root_ro.read_ref("main").expect("read final root head"),
        Some(base_commit)
    );
    assert!(
        !root_ro.object_exists(&root_commit),
        "unreachable target commit must be reclaimed without pin overprotection"
    );
    drop(root_ro);

    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-family-last-child-pin-barrier",
        json!({
            "test": "real_kvm_live_family_last_child_pin_barrier_and_gc_reclaim",
            "base_commit": hash_to_hex(&base_commit),
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "root_pin_files": root_pins.len(),
            "gc_refused_while_family_live": gc_refused,
            "gc_refused_while_one_child_live": gc_refused_shared,
            "reclaimed_after_final_family_exit": true,
        }),
    );
}

#[test]
fn real_kvm_live_nested_target_pins_stop_mid_rollback_gc_crash_recovery() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fgc");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let state_dir = dir.join("state");
    let exe = std::env::current_exe().expect("current test exe");
    let helper_log = dir.join("gc-helper.log");
    let mut helper = Command::new(exe)
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "fork_live::fork_nested_gc_helper",
        ])
        .env("AGENTVFS_FORK_GC_DIR", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&helper_log)
                .expect("helper log"),
        ))
        .stderr(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dir.join("gc-helper.err"))
                .expect("helper err"),
        ))
        .spawn()
        .expect("spawn nested gc helper");
    let ready_path = dir.join("gc.ready");
    assert!(
        wait_file(&ready_path, Duration::from_secs(120)),
        "nested gc helper did not become ready; log: {}",
        fs::read_to_string(&helper_log).unwrap_or_default()
    );
    let ready: Value = serde_json::from_slice(&fs::read(&ready_path).expect("read gc ready"))
            .expect("gc ready JSON");
    let root_commit =
        agentvfs::hash::hex_to_hash_strict(ready["root_commit"].as_str().expect("root commit"))
            .expect("root commit hex");
    let root_manifest =
        agentvfs::hash::hex_to_hash_strict(ready["root_manifest"].as_str().expect("root manifest"))
    .expect("root manifest hex");
    let base_commit =
        agentvfs::hash::hex_to_hash_strict(ready["base_commit"].as_str().expect("base commit"))
            .expect("base commit hex");
    let mid_commit =
        agentvfs::hash::hex_to_hash_strict(ready["mid_commit"].as_str().expect("mid commit"))
            .expect("mid commit hex");
    let mid_manifest =
        agentvfs::hash::hex_to_hash_strict(ready["mid_manifest"].as_str().expect("mid manifest"))
            .expect("mid manifest hex");
    let gc_refused = ready["gc_refused"].as_str().expect("gc refused text");
    assert!(
        gc_refused.contains("gc refused") && gc_refused.contains("live child pin"),
        "expected live-pin GC refusal, got {gc_refused:?}"
    );
    let leaf_identities: Vec<ProcessIdentity> = ["leaf_fc", "leaf_nydusd", "leaf_serve"]
        .iter()
        .map(|key| ProcessIdentity {
            pid: ready[key]["pid"].as_u64().expect("pid") as u32,
            start_time_ticks: ready[key]["start_time_ticks"].as_u64().expect("ticks"),
        })
        .collect();
    for identity in &leaf_identities {
        assert!(matches!(
            observe_process(identity).expect("observe leaf orphan"),
            ProcessObservation::Running { .. }
        ));
    }

    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let mid_cfg = child_config(&parent_config, dir.path(), 0, 0);
    let mut leaf_cfg = child_config(&parent_config, dir.path(), 1, 0);
    leaf_cfg.parent_store = Some(mid_cfg.store.clone());
    leaf_cfg.validate().expect("leaf config validates");
    let root_runtime_pins = runtime_pin_files(&parent_config.store.join("pins"));
    assert!(
        !root_runtime_pins.is_empty(),
        "leaf lifetime target pins missing from root store"
    );
    for pin in &root_runtime_pins {
        assert!(
            pin_live_locked(pin),
            "leaf root-layer target pin must be live-locked: {}",
            pin.display()
        );
    }
    let mid_runtime_pins = runtime_pin_files(&mid_cfg.store.join("pins"));
    assert!(
        !mid_runtime_pins.is_empty(),
        "leaf lifetime target pins missing from mid store"
    );
    for pin in &mid_runtime_pins {
        assert!(
            pin_live_locked(pin),
            "leaf mid-layer target pin must be live-locked: {}",
            pin.display()
        );
    }
    let leaf_owner_dir = leaf_cfg.sandbox_dir.join("target-pins");
    assert!(
        fs::read_dir(&leaf_owner_dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false),
        "leaf recorded pin ownership missing"
    );

    // Crash the Runtime: leaf processes stay alive and its pin files become
    // stale (unlocked) while their recorded roots keep protecting the closure.
    kill_pid(helper.id(), libc::SIGKILL);
    let status = helper.wait().expect("wait helper");
    assert!(!status.success());
    for identity in &leaf_identities {
        assert!(matches!(
            observe_process(identity).expect("observe leaf orphan after crash"),
            ProcessObservation::Running { .. }
        ));
    }
    for pin in root_runtime_pins.iter().chain(mid_runtime_pins.iter()) {
        assert!(
            !pin_live_locked(pin),
            "runtime crash must release the pin flock: {}",
            pin.display()
        );
        assert!(
            pin.is_file(),
            "stale pin file must remain protected: {}",
            pin.display()
        );
    }
    assert!(
        fs::read_dir(&leaf_owner_dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false),
        "pin ownership must remain recorded until cleanup"
    );
    // Simulate SIGKILL between writing the atomic ownership temp file and
    // renaming it to `<id>.json`: truncated JSON with the exact temp shape.
    let crash_tmp_owner = leaf_owner_dir.join("runtime-restore-999999-1.tmp.999999");
    fs::write(&crash_tmp_owner, b"{\"format\":1,\"id\":\"runtime-restore-")
        .expect("write kill-before-rename temp sidecar");

    // Live leaf guest still serves exact FS/RAM after stop-mid-first, parent
    // rollback and the refused GC.
    let (leaf_fifo, leaf_log, _) = fc_guest_paths(&state_dir, "sb-leaf");
    let mut leaf_scanner = LogScanner::from_end(&leaf_log);
    guest_ping(&leaf_fifo, &mut leaf_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "GC_ROOT"
    );
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/mid.txt",
            Duration::from_secs(10)
        ),
        "GC_MID"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo,
            &mut leaf_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "GC_ROOT_RAM"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo,
            &mut leaf_scanner,
            "MID_RAM",
            Duration::from_secs(10)
        ),
        "GC_MID_RAM"
    );

    // With stale pins (no live flock), GC is allowed to run but must preserve
    // the pinned root-target closure in both FS and memory halves.
    let root_writer = ObjectStore::new_pack(&parent_config.store);
    root_writer.init_layout().expect("init root gc writer");
    root_writer
        .gc(true)
        .expect("stale recorded pins must protect, not fail");
    drop(root_writer);
    let root_ro =
        ObjectStore::new_pack_read_only(&parent_config.store).expect("open root store read-only");
    assert_eq!(
        root_ro.read_ref("main").expect("read root head"),
        Some(base_commit),
        "rollback must make the root target non-head-reachable"
    );
    assert!(
        root_ro.object_exists(&root_commit),
        "root target commit must survive stale-pin GC"
    );
    let root_commit_obj = root_ro
        .read_commit(&root_commit)
        .expect("read root target commit");
    assert!(
        root_ro.object_exists(&root_commit_obj.tree),
        "root target tree must survive stale-pin GC"
    );
    let root_mem =
        MemStore::open_read_only(&parent_config.store).expect("open root memory read-only");
    let root_head = manifest_head(&root_mem, &root_manifest).expect("root manifest survives gc");
    assert_eq!(root_head.fs_root, root_commit_obj.tree);
    drop(root_mem);
    drop(root_ro);

    // Cold recovery on a fresh Runtime: recover leaf kills persisted
    // processes and removes stale pins by recorded ownership.
    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = open_service(&state_dir, Arc::clone(&backend2));
    let leaf = handle("sb-leaf", 1);
    assert!(
        crash_tmp_owner.is_file(),
        "kill-before-rename temp sidecar must be present before recover"
    );
    let recovered = expect_recovery(expect_ok(service2.handle_request(request(
        "gc-leaf-recover",
        &leaf,
        OperationBody::Recover,
    ))));
    assert_eq!(recovered.head, Some(mid_commit));
    assert!(recovered.checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == mid_commit && checkpoint.manifest == Some(mid_manifest)
    }));
    for identity in &leaf_identities {
        wait_identity_not_running(*identity);
    }
    assert!(
        !crash_tmp_owner.exists(),
        "incomplete ownership temp file must be removed by recover"
    );
    assert!(
        root_runtime_pins.iter().all(|pin| !pin.exists()),
        "stale root-layer lifetime pins leaked after recover"
    );
    assert!(
        mid_runtime_pins.iter().all(|pin| !pin.exists()),
        "stale mid-layer lifetime pins leaked after recover"
    );
    assert!(!leaf_owner_dir.exists());
    assert!(
        child_nydusd_pins(&mid_cfg.store.join("pins")).is_empty(),
        "leaf direct-parent nydusd pin leaked after recover"
    );
    assert!(!mid_cfg.sandbox_dir.join("target-pins").exists());
    assert!(
        !parent_config.store.join("pins").join("pins.lock").exists()
            || runtime_pin_files(&parent_config.store.join("pins")).is_empty()
    );
    // A retry with a distinct operation id (the crash-window reproduction
    // retried Recover twice) must also succeed cleanly once the temp is gone.
    let recovered_retry = expect_recovery(expect_ok(service2.handle_request(request(
        "gc-leaf-recover-retry",
        &leaf,
        OperationBody::Recover,
    ))));
    assert_eq!(recovered_retry.head, Some(mid_commit));
    assert!(
        root_runtime_pins.iter().all(|pin| !pin.exists()),
        "repeated recover must not resurrect root-layer pins"
    );
    assert!(
        mid_runtime_pins.iter().all(|pin| !pin.exists()),
        "repeated recover must not resurrect mid-layer pins"
    );
    assert!(!leaf_owner_dir.exists());
    assert!(!crash_tmp_owner.exists());

    // Restore leaf from the layered mid checkpoint target (whose ancestor
    // closure lives in the rolled-back root store).
    let leaf_target = CheckpointRef {
        commit: mid_commit,
        manifest: Some(mid_manifest),
        generation: 1,
    };
    let restore = expect_restore(expect_ok(service2.handle_request(request(
        "gc-leaf-restore",
        &leaf,
        OperationBody::Restore {
            target: leaf_target,
        },
    ))));
    restore.validate().unwrap();
    assert!(
        !runtime_pin_files(&parent_config.store.join("pins")).is_empty(),
        "restored leaf must re-acquire root-layer target pins"
    );
    let (leaf_fifo2, leaf_log2, _) = fc_guest_paths(&state_dir, "sb-leaf");
    wait_until(Duration::from_secs(3), || Path::new(&leaf_fifo2).exists());
    let mut leaf_scanner2 = LogScanner::from_end(&leaf_log2);
    guest_ping(&leaf_fifo2, &mut leaf_scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &leaf_fifo2,
            &mut leaf_scanner2,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "GC_ROOT"
    );
    assert_eq!(
        guest_read(
            &leaf_fifo2,
            &mut leaf_scanner2,
            "/mid.txt",
            Duration::from_secs(10)
        ),
        "GC_MID"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo2,
            &mut leaf_scanner2,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "GC_ROOT_RAM"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo2,
            &mut leaf_scanner2,
            "MID_RAM",
            Duration::from_secs(10)
        ),
        "GC_MID_RAM"
    );

    stop_sandbox(&service2, "gc-leaf-stop", &leaf);
    assert!(
        runtime_pin_files(&parent_config.store.join("pins")).is_empty(),
        "root-layer lifetime pins must be removed after leaf stop"
    );
    assert!(
        runtime_pin_files(&mid_cfg.store.join("pins")).is_empty(),
        "mid-layer lifetime pins must be removed after leaf stop"
    );
    assert!(child_nydusd_pins(&mid_cfg.store.join("pins")).is_empty());
    assert!(!leaf_owner_dir.exists());

    // Once pins are gone the unreachable target can finally be reclaimed:
    // no overprotection forever.
    let root_writer = ObjectStore::new_pack(&parent_config.store);
    root_writer.init_layout().expect("init root gc writer");
    root_writer.gc(true).expect("root GC after pin cleanup");
    drop(root_writer);
    let root_ro =
        ObjectStore::new_pack_read_only(&parent_config.store).expect("open root read-only");
    assert_eq!(
        root_ro.read_ref("main").expect("read root head"),
        Some(base_commit)
    );
    assert!(
        !root_ro.object_exists(&root_commit),
        "unreachable root target must be reclaimed once pins are removed"
    );
    drop(root_ro);

    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-nested-gc-pins",
        json!({
            "test": "real_kvm_live_nested_target_pins_stop_mid_rollback_gc_crash_recovery",
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "base_commit": hash_to_hex(&base_commit),
            "mid_commit": hash_to_hex(&mid_commit),
            "mid_manifest": hash_to_hex(&mid_manifest),
            "gc_live_refused": gc_refused,
            "root_pin_files": root_runtime_pins.len(),
            "mid_pin_files": mid_runtime_pins.len(),
            "cold_recovery_restore_exact": true,
            "reclaimed_after_stop": true,
            "tmp_sidecar_recover_retries": 2,
            "tmp_sidecar_kill_before_rename": true,
        }),
    );
}

#[test]
#[ignore]
fn fork_nested_gc_helper() {
    let Ok(dir_path) = std::env::var("AGENTVFS_FORK_GC_DIR") else {
        return;
    };
    let base = PathBuf::from(dir_path);
    let Some(env) = real_env() else {
        return;
    };
    let initrd = base.join("initramfs.cpio.gz");
    let bootstrap = base.join("boot.rafs");
    let parent_config = build_parent_config_at(
        &env,
        &base,
        &initrd,
        &bootstrap,
        0,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = base.join("state");
    let dummy_dir = ForkDir {
        path: PathBuf::from("/nonexistent-fork-helper-dir"),
        transcript: Vec::new(),
    };
    let (_backend, service, parent, p_fifo, _p_log, mut p_scanner) =
        load_test_parent(&env, &dummy_dir, &parent_config, &state_dir);
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/base.txt",
        "GC_BASE",
        Duration::from_secs(10),
    );
    let base_ckpt = checkpoint_sandbox(&service, "p-root-base", &parent);
    let base_commit = base_ckpt.commit.unwrap();
    let base_manifest = base_ckpt.manifest.unwrap();
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "GC_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "GC_ROOT_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "p-root-target", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let root_quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);

    let mid = handle("sb-mid", 1);
    let mid_cfg = child_config(&parent_config, &base, 0, 0);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "gc-mid-create",
        &mid,
        OperationBody::Create {
            config: Box::new(mid_cfg.clone()),
        },
    ))));
    let fork_mid = fork_children(
        &service,
        "gc-mid-fork",
        &parent,
        &root_target,
        &[mid.clone()],
    );
    assert!(matches!(
        fork_mid.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let (mid_fifo, mid_log, _) = fc_guest_paths(&state_dir, "sb-mid");
    let mut mid_scanner = send_child_go(&mid_fifo, &mid_log, &root_quiesce, 1);
    guest_ping(&mid_fifo, &mut mid_scanner, Duration::from_secs(10));
    guest_write(
        &mid_fifo,
        &mut mid_scanner,
        "/mid.txt",
        "GC_MID",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &mid_fifo,
        &mut mid_scanner,
        "MID_RAM",
        "GC_MID_RAM",
        Duration::from_secs(10),
    );
    let mid_ckpt = checkpoint_sandbox(&service, "gc-mid-ckpt", &mid);
    let mid_commit = mid_ckpt.commit.unwrap();
    let mid_manifest = mid_ckpt.manifest.unwrap();
    let mid_target = child_checkpoint_ref(mid_commit, mid_manifest, 1);
    let mid_quiesce = read_quiesce_sidecar(&mid_cfg, &mid_manifest);

    let leaf = handle("sb-leaf", 1);
    let mut leaf_cfg = child_config(&parent_config, &base, 1, 0);
    leaf_cfg.parent_store = Some(mid_cfg.store.clone());
    leaf_cfg.validate().expect("leaf config validates");
    expect_lifecycle(expect_ok(service.handle_request(request(
        "gc-leaf-create",
        &leaf,
        OperationBody::Create {
            config: Box::new(leaf_cfg.clone()),
        },
    ))));
    let fork_leaf = fork_children(&service, "gc-leaf-fork", &mid, &mid_target, &[leaf.clone()]);
    assert!(matches!(
        fork_leaf.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let (leaf_fifo, leaf_log, _) = fc_guest_paths(&state_dir, "sb-leaf");
    let mut leaf_scanner = send_child_go(&leaf_fifo, &leaf_log, &mid_quiesce, 1);
    guest_ping(&leaf_fifo, &mut leaf_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "GC_ROOT"
    );
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/mid.txt",
            Duration::from_secs(10)
        ),
        "GC_MID"
    );

    // Stop mid first while leaf continues; then roll parent back to the
    // older base checkpoint so the root target is no longer head-reachable,
    // and stop parent to free the root writer lock.
    stop_sandbox(&service, "gc-mid-stop", &mid);
    let rollback = expect_rollback(expect_ok(service.handle_request(request(
        "gc-parent-rollback",
        &parent,
        OperationBody::Rollback {
            target: child_checkpoint_ref(base_commit, base_manifest, 1),
            mode: ResumeMode::Inplace,
        },
    ))));
    rollback.validate().unwrap();
    stop_sandbox(&service, "gc-parent-stop", &parent);
    guest_ping(&leaf_fifo, &mut leaf_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "GC_ROOT"
    );
    assert_eq!(
        guest_read(
            &leaf_fifo,
            &mut leaf_scanner,
            "/mid.txt",
            Duration::from_secs(10)
        ),
        "GC_MID"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo,
            &mut leaf_scanner,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "GC_ROOT_RAM"
    );
    assert_eq!(
        guest_ram_get(
            &leaf_fifo,
            &mut leaf_scanner,
            "MID_RAM",
            Duration::from_secs(10)
        ),
        "GC_MID_RAM"
    );
    // Rollback moves main to the base commit; also retire any history ref
    // that still pins the root target so it is genuinely non-head-reachable.
    let root_writer = ObjectStore::new_pack(&parent_config.store);
    root_writer.init_layout().expect("init root ref writer");
    for (name, target) in root_writer.list_refs().expect("list root refs") {
        if name != "main" && target == root_commit {
            assert!(
                root_writer
                    .delete_ref(&name)
                    .expect("delete root target history ref"),
                "history ref {name} missing during delete"
            );
        }
    }
    let root_store =
        ObjectStore::new_pack_read_only(&parent_config.store).expect("open root store");
    assert_eq!(
        root_store.read_ref("main").expect("read root head"),
        Some(base_commit)
    );
    assert!(
        root_store
            .list_refs()
            .expect("list refs")
            .iter()
            .all(|(_, target)| *target != root_commit),
        "root target must be non-head-reachable"
    );
    drop(root_store);

    let gc_error = root_writer
        .gc(true)
        .expect_err("live leaf pins must refuse root GC");
    drop(root_writer);
    let gc_refused = gc_error.to_string();
    assert!(
        gc_refused.contains("gc refused") && gc_refused.contains("live child pin"),
        "unexpected GC error: {gc_refused}"
    );

    let identity_json = |identity: ProcessIdentity| json!({"pid": identity.pid, "start_time_ticks": identity.start_time_ticks});
    let ready = json!({
        "base_commit": hash_to_hex(&base_commit),
        "root_commit": hash_to_hex(&root_commit),
        "root_manifest": hash_to_hex(&root_manifest),
        "mid_commit": hash_to_hex(&mid_commit),
        "mid_manifest": hash_to_hex(&mid_manifest),
        "gc_refused": gc_refused,
        "leaf_fc": identity_json(process_record_identity(&state_dir, "sb-leaf", "firecracker")),
        "leaf_nydusd": identity_json(process_record_identity(&state_dir, "sb-leaf", "nydusd")),
        "leaf_serve": identity_json(process_record_identity(&state_dir, "sb-leaf", "serve")),
    });
    let tmp = base.join("gc.ready.tmp");
    fs::write(&tmp, serde_json::to_vec(&ready).unwrap()).expect("write gc ready tmp");
    fs::rename(&tmp, base.join("gc.ready")).expect("publish gc ready");
    loop {
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn wait_file(path: &Path, timeout: Duration) -> bool {
    wait_until(timeout, || path.is_file())
}

#[test]
fn real_kvm_live_fork_crash_restart_recovery_from_cas() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let mut dir = ForkDir::new("fc");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let parent_config = build_parent_config(
        &env,
        &dir,
        &initrd,
        &bootstrap,
        2,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = dir.join("state");
    let child_cfg = child_config(&parent_config, dir.path(), 0, 0);
    let exe = std::env::current_exe().expect("current test exe");
    let helper_log = dir.join("helper.log");
    let mut helper = Command::new(exe)
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "fork_live::fork_crash_helper",
        ])
        .env("AGENTVFS_FORK_CRASH_DIR", dir.path())
        .env("AGENTVFS_FORK_CRASH_POOL_WARM", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&helper_log)
                .expect("helper log"),
        ))
        .stderr(Stdio::from(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dir.join("helper.err"))
                .expect("helper err"),
        ))
        .spawn()
        .expect("spawn crash helper");
    let ready_path = dir.join("crash.ready");
    assert!(
        wait_file(&ready_path, Duration::from_secs(90)),
        "crash helper did not become ready; helper log: {}",
        fs::read_to_string(&helper_log).unwrap_or_default()
    );
    let ready: Value =
        serde_json::from_slice(&fs::read(&ready_path).expect("read ready")).expect("ready JSON");
    let root_commit =
        agentvfs::hash::hex_to_hash_strict(ready["root_commit"].as_str().expect("root commit"))
            .expect("commit hex");
    let root_manifest =
        agentvfs::hash::hex_to_hash_strict(ready["root_manifest"].as_str().expect("root manifest"))
            .expect("manifest hex");
    let orphan_pids: Vec<u32> = [
        "parent_fc",
        "parent_nydusd",
        "child_fc",
        "child_nydusd",
        "serve",
    ]
    .iter()
    .map(|key| ready[key]["pid"].as_u64().expect("pid") as u32)
    .collect();
    let orphan_identities: Vec<ProcessIdentity> = [
        "parent_fc",
        "parent_nydusd",
        "child_fc",
        "child_nydusd",
        "serve",
    ]
    .iter()
    .map(|key| ProcessIdentity {
        pid: ready[key]["pid"].as_u64().expect("pid") as u32,
        start_time_ticks: ready[key]["start_time_ticks"].as_u64().expect("ticks"),
    })
    .collect();
    assert!(
        orphan_identities.iter().all(|identity| matches!(
            observe_process(identity).unwrap(),
            ProcessObservation::Running { .. }
        )),
        "orphan processes must be alive before crash recovery"
    );
    let warm_slots_json = ready["warm_slots"].as_array().expect("warm_slots in ready");
    assert_eq!(warm_slots_json.len(), 2, "parent pool warms two slots");
    let warm_identities: Vec<ProcessIdentity> = warm_slots_json
        .iter()
        .map(|slot| ProcessIdentity {
            pid: slot["pid"].as_u64().expect("warm pid") as u32,
            start_time_ticks: slot["start_time_ticks"].as_u64().expect("warm ticks"),
        })
        .collect();
    let warm_sockets: Vec<PathBuf> = warm_slots_json
        .iter()
        .map(|slot| PathBuf::from(slot["socket"].as_str().expect("warm socket")))
        .collect();
    assert!(
        warm_identities.iter().all(|identity| matches!(
            observe_process(identity).unwrap(),
            ProcessObservation::Running { .. }
        )),
        "warm pool slots must be alive before the crash"
    );
    assert_eq!(ready["parent_pooled"].as_bool(), Some(true));
    let claimed_slot_dir = PathBuf::from(
        ready["claimed_slot_dir"]
            .as_str()
            .expect("claimed slot dir"),
    );
    let pool_root = pool_state_path(&parent_config, &handle("sb-parent", 1))
        .parent()
        .expect("pool root")
        .to_path_buf();
    assert_eq!(
        pool_root,
        PathBuf::from(ready["pool_root"].as_str().expect("ready pool root"))
    );
    let pool_parent_dir = parent_config.socket_dir.join("pool");
    assert!(pool_root.exists(), "pool root must exist before crash");
    assert!(
        claimed_slot_dir.exists(),
        "claimed warm slot dir must exist before crash"
    );

    // SIGKILL the runtime process: its FC/nydusd/family serve stay alive as
    // orphans holding writer locks/pins, and the warm pool slots stay alive
    // as orphaned preboot Firecracker processes.
    kill_pid(helper.id(), libc::SIGKILL);
    let status = helper.wait().expect("wait helper");
    assert!(!status.success());
    dir.log(format!(
        "helper killed; orphan pids={orphan_pids:?} still running"
    ));
    assert!(
        warm_identities.iter().all(|identity| matches!(
            observe_process(identity).unwrap(),
            ProcessObservation::Running { .. }
        )),
        "warm pool slots must survive the runtime crash as orphans"
    );

    // Fresh Runtime process/backend/state reopen: active states classify
    // Failed; both parent and child recover from layered CAS truth, reap
    // orphan processes (FC -> nydusd -> family serve), clean sockets/pins
    // and writer locks.
    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = open_service(&state_dir, Arc::clone(&backend2));
    let parent = handle("sb-parent", 1);
    let child = handle("sb-child", 1);
    let parent_status = expect_status(expect_ok(service2.handle_request(request(
        "crash-p-status",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(parent_status.state, SandboxState::Failed);
    let child_status = expect_status(expect_ok(service2.handle_request(request(
        "crash-c-status",
        &child,
        OperationBody::Status,
    ))));
    assert_eq!(child_status.state, SandboxState::Failed);
    let parent_recover = expect_recovery(expect_ok(service2.handle_request(request(
        "crash-p-recover",
        &parent,
        OperationBody::Recover,
    ))));
    assert_eq!(parent_recover.head, Some(root_commit));
    assert!(parent_recover.checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == root_commit && checkpoint.manifest == Some(root_manifest)
    }));
    // Parent Recover must also open and clean the persisted warm pool:
    // recorded warm-slot orphans reaped, claimed slot dir, pool root and
    // warm sockets removed, and no slots replenished during recovery.
    for identity in &warm_identities {
        wait_identity_not_running(*identity);
    }
    assert!(
        !claimed_slot_dir.exists(),
        "claimed warm slot dir leaked after crash recovery"
    );
    assert!(
        !pool_root.exists(),
        "warm pool root leaked after crash recovery: {}",
        pool_root.display()
    );
    assert!(
        !pool_parent_dir.exists(),
        "warm pool parent dir leaked after crash recovery: {}",
        pool_parent_dir.display()
    );
    for socket in &warm_sockets {
        assert_socket_absent(socket);
    }
    if let Ok(entries) = fs::read_dir(&parent_config.socket_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("wf-"),
                "warm pool socket {name} leaked after crash recovery"
            );
        }
    }
    assert!(
        !pool_state_path(&parent_config, &parent).exists(),
        "recovery must not replenish warm pool slots"
    );
    let child_recover = expect_recovery(expect_ok(service2.handle_request(request(
        "crash-c-recover",
        &child,
        OperationBody::Recover,
    ))));
    assert_eq!(child_recover.head, Some(root_commit));
    assert!(child_recover.checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == root_commit && checkpoint.manifest == Some(root_manifest)
    }));
    for identity in &orphan_identities {
        wait_identity_not_running(*identity);
    }
    assert!(
        wait_until(Duration::from_secs(5), || {
            ObjectStore::new_pack(&parent_config.store)
                .init_layout()
                .is_ok()
        }),
        "parent writer lock not free after crash recovery"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            ObjectStore::new_pack(&child_cfg.store)
                .init_layout()
                .is_ok()
        }),
        "child writer lock not free after crash recovery"
    );
    let parent_paths = parent_config.derived_sockets().unwrap();
    for path in [
        &parent_paths.vhost,
        &parent_paths.nydusd_api,
        &parent_paths.firecracker_api,
        &parent_config.sandbox_dir.join("fifo"),
    ] {
        assert_socket_absent(path);
    }
    let child_paths = child_cfg.derived_sockets().unwrap();
    for path in [
        &child_paths.vhost,
        &child_paths.nydusd_api,
        &child_paths.firecracker_api,
        &child_cfg.socket_dir.join("srv.sock"),
        &child_cfg.socket_dir.join("srvb.sock"),
        &child_cfg.sandbox_dir.join("fifo"),
    ] {
        assert_socket_absent(path);
    }
    let pins_dir = parent_config.store.join("pins");
    if let Ok(entries) = fs::read_dir(&pins_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("c-"),
                "child nydusd pin {name} leaked after crash recovery"
            );
        }
    }

    // Restore both parent and child from the landed root checkpoint and
    // verify exact RAM/FS content after the crash.
    let target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let parent_restore = expect_restore(expect_ok(service2.handle_request(request(
        "crash-p-restore",
        &parent,
        OperationBody::Restore {
            target: target.clone(),
        },
    ))));
    parent_restore.validate().unwrap();
    let restored_warm = warm_slots(&parent_config, &parent);
    assert_eq!(restored_warm.len(), 2, "restore replenishes warm pool");
    assert!(
        record_extra_bool(&state_dir, "sb-parent", "pooled"),
        "restored parent claims a warm pool slot"
    );
    assert!(pool_root.exists(), "restore recreates the warm pool root");
    let child_restore = expect_restore(expect_ok(service2.handle_request(request(
        "crash-c-restore",
        &child,
        OperationBody::Restore { target },
    ))));
    child_restore.validate().unwrap();
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_until(Duration::from_secs(3), || Path::new(&p_fifo).exists());
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &p_fifo,
            &mut p_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "CRASH_ROOT"
    );
    assert_eq!(
        guest_ram_get(&p_fifo, &mut p_scanner, "ROOT_RAM", Duration::from_secs(10)),
        "CRASH_RAM"
    );
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-child");
    wait_until(Duration::from_secs(3), || Path::new(&c_fifo).exists());
    let mut c_scanner = LogScanner::from_end(&c_log);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "CRASH_ROOT"
    );
    assert_eq!(
        guest_ram_get(&c_fifo, &mut c_scanner, "ROOT_RAM", Duration::from_secs(10)),
        "CRASH_RAM"
    );
    stop_sandbox(&service2, "crash-c-stop", &child);
    stop_sandbox(&service2, "crash-p-stop", &parent);
    for (pid, ticks, socket) in &restored_warm {
        wait_identity_not_running(ProcessIdentity {
            pid: *pid,
            start_time_ticks: *ticks,
        });
        assert_socket_absent(socket);
    }
    assert!(
        !pool_root.exists(),
        "warm pool root leaked after stop: {}",
        pool_root.display()
    );
    assert!(
        !pool_parent_dir.exists(),
        "warm pool parent dir leaked after stop: {}",
        pool_parent_dir.display()
    );
    if let Ok(entries) = fs::read_dir(&parent_config.socket_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("wf-"),
                "warm pool socket {name} leaked after stop"
            );
        }
    }
    assert_no_workdir_processes(&dir);
    dir.finish(
        "fork-crash-recovery",
        json!({
            "test": "real_kvm_live_fork_crash_restart_recovery_from_cas",
            "root_commit": hash_to_hex(&root_commit),
            "root_manifest": hash_to_hex(&root_manifest),
            "orphan_pids": orphan_pids,
            "parent_recover_head": parent_recover.head.map(|h| hash_to_hex(&h)),
            "child_recover_head": child_recover.head.map(|h| hash_to_hex(&h)),
        }),
    );
}

/// Ignored helper run in a child test-binary process: starts a real parent
/// + forked child, verifies GO/content, writes `crash.ready`, then idles
/// until the parent test SIGKILLs the process (simulating a runtime crash).
#[test]
#[ignore]
fn fork_crash_helper() {
    let Ok(dir_path) = std::env::var("AGENTVFS_FORK_CRASH_DIR") else {
        return;
    };
    let base = PathBuf::from(dir_path);
    let Some(env) = real_env() else {
        return;
    };
    let initrd = base.join("initramfs.cpio.gz");
    let bootstrap = base.join("boot.rafs");
    let pool_warm: u32 = std::env::var("AGENTVFS_FORK_CRASH_POOL_WARM")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let parent_config = build_parent_config_at(
        &env,
        &base,
        &initrd,
        &bootstrap,
        pool_warm,
        ForkServeMode::Family,
        3_000,
    );
    let state_dir = base.join("state");
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&state_dir, backend);
    let parent = handle("sb-parent", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "crash-p-create",
        &parent,
        OperationBody::Create {
            config: Box::new(parent_config.clone()),
        },
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "crash-p-start",
        &parent,
        OperationBody::Start,
    ))));
    let (p_fifo, p_log, _) = fc_guest_paths(&state_dir, "sb-parent");
    wait_guest_ready(&p_log, Duration::from_secs(20));
    let mut p_scanner = LogScanner::from_end(&p_log);
    guest_ping(&p_fifo, &mut p_scanner, Duration::from_secs(10));
    guest_write(
        &p_fifo,
        &mut p_scanner,
        "/root.txt",
        "CRASH_ROOT",
        Duration::from_secs(10),
    );
    guest_ram_set(
        &p_fifo,
        &mut p_scanner,
        "ROOT_RAM",
        "CRASH_RAM",
        Duration::from_secs(10),
    );
    let root = checkpoint_sandbox(&service, "crash-p-root", &parent);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let target = child_checkpoint_ref(root_commit, root_manifest, 1);
    let quiesce = read_quiesce_sidecar(&parent_config, &root_manifest);
    let child_cfg = child_config(&parent_config, &base, 0, 0);
    let child = handle("sb-child", 1);
    expect_lifecycle(expect_ok(service.handle_request(request(
        "crash-c-create",
        &child,
        OperationBody::Create {
            config: Box::new(child_cfg.clone()),
        },
    ))));
    let fork = fork_children(&service, "crash-p-fork", &parent, &target, &[child.clone()]);
    assert!(matches!(
        fork.children[0].outcome,
        ChildForkOutcome::Loaded { .. }
    ));
    let (c_fifo, c_log, _) = fc_guest_paths(&state_dir, "sb-child");
    let mut c_scanner = send_child_go(&c_fifo, &c_log, &quiesce, 1);
    guest_ping(&c_fifo, &mut c_scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &c_fifo,
            &mut c_scanner,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "CRASH_ROOT"
    );
    if pool_warm != 0 {
        // Restore the parent once so its FC is a claimed warm-pool slot and
        // the pool replenishes warm slots alongside the claimed slot dir.
        let restore = expect_restore(expect_ok(service.handle_request(request(
            "crash-p-restore-warm",
            &parent,
            OperationBody::Restore {
                target: target.clone(),
            },
        ))));
        restore.validate().unwrap();
    }
    let identity_json = |identity: ProcessIdentity| json!({"pid": identity.pid, "start_time_ticks": identity.start_time_ticks});
    let parent_fc_record = process_record_for(&state_dir, "sb-parent", "firecracker");
    let parent_extra = parent_fc_record.extra.clone().unwrap_or(Value::Null);
    let parent_pooled = parent_extra
        .get("pooled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let claimed_slot_dir = parent_extra
        .get("claimed_slot_dir")
        .and_then(Value::as_str)
        .map(str::to_string);
    let warm = warm_slots(&parent_config, &parent);
    let warm_json: Vec<Value> = warm
        .iter()
        .map(|(pid, ticks, socket)| {
            json!({
                "pid": pid,
                "start_time_ticks": ticks,
                "socket": socket.to_string_lossy(),
            })
        })
        .collect();
    let ready = json!({
        "root_commit": hash_to_hex(&root_commit),
        "root_manifest": hash_to_hex(&root_manifest),
        "parent_fc": identity_json(parent_fc_record.identity.expect("parent fc identity")),
        "parent_nydusd": identity_json(process_record_identity(&state_dir, "sb-parent", "nydusd")),
        "child_fc": identity_json(process_record_identity(&state_dir, "sb-child", "firecracker")),
        "child_nydusd": identity_json(process_record_identity(&state_dir, "sb-child", "nydusd")),
        "serve": identity_json(process_record_identity(&state_dir, "sb-child", "serve")),
        "parent_pooled": parent_pooled,
        "claimed_slot_dir": claimed_slot_dir,
        "pool_root": pool_state_path(&parent_config, &parent)
            .parent()
            .expect("pool root")
            .to_string_lossy(),
        "warm_slots": warm_json,
    });
    let tmp = base.join("crash.ready.tmp");
    fs::write(&tmp, serde_json::to_vec(&ready).unwrap()).expect("write ready tmp");
    fs::rename(&tmp, base.join("crash.ready")).expect("publish ready");
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

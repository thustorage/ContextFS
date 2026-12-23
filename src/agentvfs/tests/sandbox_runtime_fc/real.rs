use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentvfs::hash::{hash_to_hex, Hash};
use agentvfs::object_store::ObjectStore;
use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    derived_sockets_checked, firecracker_process_spec, nydusd_process_spec, render_nydusd_config,
    sandbox_media_paths, FirecrackerBackend, GUEST_READY_MARKER,
};
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    one_shot_line, RuntimeServer, RuntimeServerConfig, RuntimeService, RuntimeServiceConfig,
    SandboxBackend,
};
use agentvfs::sandbox_runtime::{
    CaptureMode, CapturedArtifactRef, CheckpointRef, CheckpointWatermark, DerivedSockets,
    DirtyMode, LandModeV1, MemPolicyV1, OperationBody, OperationId, PendingRecoveryOutcome,
    PrefaultMode, ResumeMode, RootGuard, RuntimeConfigV1, RuntimeError, RuntimeRequest,
    RuntimeResponse, SandboxState, TruthAuthority,
};
use agentvfs::sandbox_runtime_process::{
    probe_unix_socket, ProcessError, ProcessIdentity, ProcessStateStatus, ProcessStateStore,
    SocketProbe,
};
use serde_json::{json, Value};

use crate::common::{
    config_json, create_request, expect_checkpoint, expect_error, expect_lifecycle, expect_ok,
    expect_recovery, expect_rollback, expect_status, file_mode, find_process, guest_ping,
    guest_read, guest_write, handle, hex_bytes, is_fifo, is_socket, kill_pid, parse_config,
    parse_hash_hex, paths_for, read_proc_cmdline, read_proc_environ, request, serial_guard,
    state_processes, test_root, wait_file_contains, wait_process_gone, wait_until, ConfigPaths,
    FirecrackerConfigPaths, LogScanner, Timeouts,
};
use agentvfs::sandbox_runtime::sandbox_runtime_fc::SandboxMediaPaths;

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

fn first_existing(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|path| executable_file(path))
        .cloned()
}

fn real_env() -> Option<RealEnv> {
    let require = std::env::var("AGENTVFS_FC_REQUIRE_REAL").as_deref() == Ok("1");
    let mut missing = Vec::new();

    let kvm_ok = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();
    if !kvm_ok {
        missing.push("/dev/kvm missing or not read/write".to_string());
    }

    let p0_candidates = {
        let mut candidates = Vec::new();
        if let Some(value) = std::env::var_os("AGENTVFS_FC_P0") {
            candidates.push(PathBuf::from(value));
        }
        candidates.push(PathBuf::from(
            "/mnt/disk/pando-sandbox-runtime-phase1/fc1/p0",
        ));
        candidates.push(PathBuf::from(
            "/mnt/disk/pando-sandbox-runtime-phase0/final0/p0",
        ));
        candidates
    };
    let mut p0 = None;
    for candidate in &p0_candidates {
        let irfs2 = candidate.join("irfs2");
        if candidate.join("vmlinuz").is_file()
            && candidate.join("boot.rafs").is_file()
            && candidate.join("blobs").is_dir()
            && irfs2.join("bin").join("busybox").exists()
            && irfs2
                .join("lib")
                .join("modules")
                .join("virtiofs.ko")
                .is_file()
        {
            p0 = Some(candidate.clone());
            break;
        }
    }
    let p0 = match p0 {
        Some(path) => path,
        None => {
            missing.push("P0 fixture (vmlinuz/boot.rafs/blobs/irfs2) not found".to_string());
            PathBuf::new()
        }
    };

    let nydusd_candidates = {
        let mut candidates = Vec::new();
        if let Some(value) = std::env::var_os("AGENTVFS_NYDUSD_BIN") {
            candidates.push(PathBuf::from(value));
        }
        candidates.push(PathBuf::from(
            "/mnt/disk/pando-sandbox-runtime-phase1/fc1/target/release/nydusd",
        ));
        candidates.push(PathBuf::from(
            "/mnt/disk/pando-sandbox-runtime-phase1/fc1/target/debug/nydusd",
        ));
        candidates.push(PathBuf::from(
            "/mnt/disk/pando-sandbox-runtime-phase0/final0/target/release/nydusd",
        ));
        candidates.push(PathBuf::from(
            "/mnt/disk/pando-sandbox-runtime-phase0/final0/target/debug/nydusd",
        ));
        candidates.push(PathBuf::from(
            "/home/zzh/agentvfs-public/target/release/nydusd",
        ));
        candidates
    };
    let nydusd = match first_existing(&nydusd_candidates) {
        Some(path) => path,
        None => {
            missing.push("executable nydusd binary not found".to_string());
            PathBuf::new()
        }
    };

    let firecracker_candidates = {
        let mut candidates = Vec::new();
        if let Some(value) = std::env::var_os("AGENTVFS_FC_BIN") {
            candidates.push(PathBuf::from(value));
        }
        candidates.push(PathBuf::from(
            "/home/zzh/agentvfs-public/thirdparty/firecracker/build/cargo_target/release/firecracker",
        ));
        candidates
    };
    let firecracker = match first_existing(&firecracker_candidates) {
        Some(path) => path,
        None => {
            missing.push("executable firecracker binary not found".to_string());
            PathBuf::new()
        }
    };

    for tool in ["cpio", "gzip"] {
        let ok = Command::new(tool)
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !ok {
            missing.push(format!("{tool} not installed"));
        }
    }

    if !missing.is_empty() {
        let summary = format!("SKIP_REAL_FC: {}", missing.join("; "));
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

struct EvidenceDir {
    path: PathBuf,
}

impl EvidenceDir {
    fn new(name: &str) -> Self {
        let path = test_root().join(name);
        if path.exists() {
            fs::remove_dir_all(&path).expect("clean evidence dir");
        }
        fs::create_dir_all(&path).expect("create evidence dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn log(&self, line: &str) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.join("transcript.log"))
            .expect("open transcript");
        writeln!(file, "{line}").expect("write transcript");
        file.flush().expect("flush transcript");
    }

    fn write_json(&self, name: &str, value: &Value) {
        let path = self.join(name);
        let bytes = serde_json::to_vec_pretty(value).expect("serialize evidence");
        fs::write(&path, bytes).expect("write evidence json");
    }
}

impl Drop for EvidenceDir {
    fn drop(&mut self) {
        eprintln!("real FC evidence kept at {}", self.path.display());
    }
}

fn build_initramfs(env: &RealEnv, dir: &EvidenceDir) -> PathBuf {
    let irfs = dir.join("irfs");
    if irfs.exists() {
        fs::remove_dir_all(&irfs).expect("clean irfs");
    }
    let status = Command::new("cp")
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
    let status = Command::new("sh")
        .arg("-c")
        .arg(&script)
        .status()
        .expect("pack initramfs");
    assert!(status.success(), "pack initramfs failed");
    assert!(initrd.is_file(), "initramfs missing");
    initrd
}

fn copy_bootstrap(env: &RealEnv, dir: &EvidenceDir) -> PathBuf {
    let dest = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &dest).expect("copy boot.rafs");
    dest
}

struct RealConfig {
    config: RuntimeConfigV1,
    media: SandboxMediaPaths,
    sockets: DerivedSockets,
    state_dir: PathBuf,
    paths: agentvfs::sandbox_runtime::sandbox_runtime_service::SandboxPaths,
}

fn build_real_config(
    env: &RealEnv,
    dir: &EvidenceDir,
    prefix: &str,
    initrd: &Path,
    bootstrap: &Path,
) -> RealConfig {
    let base = dir.path();
    let sandbox_dir = base.join(format!("{prefix}sb"));
    let socket_dir = base.join(format!("{prefix}s"));
    let store = base.join(format!("{prefix}store"));
    let cache_dir = base.join(format!("{prefix}cache"));
    let config_paths = ConfigPaths {
        sandbox_dir,
        socket_dir,
        store,
        bootstrap: bootstrap.to_path_buf(),
        blobs_dir: env.p0.join("blobs"),
        cache_dir,
        branch: "main".into(),
    };
    let timeouts = Timeouts {
        ready_ms: 30_000,
        quiesce_ms: 30_000,
        operation_ms: 60_000,
        term_grace_ms: 3_000,
        kill_grace_ms: 3_000,
    };
    let value = config_json(
        &config_paths,
        &env.nydusd,
        Some(FirecrackerConfigPaths {
            binary: &env.firecracker,
            kernel_image: &env.p0.join("vmlinuz"),
            initrd: Some(initrd),
        }),
        &timeouts,
    );
    let config = parse_config(value);
    let media = sandbox_media_paths(&config);
    let sockets = derived_sockets_checked(&config).expect("derived sockets");
    let state_dir = base.join(format!("{prefix}state"));
    let paths = paths_for(&config, &state_dir.join("sb-unused"));
    RealConfig {
        config,
        media,
        sockets,
        state_dir,
        paths,
    }
}

fn open_real_service(state_dir: &Path, backend: Arc<FirecrackerBackend>) -> RuntimeService {
    let backend: Arc<dyn SandboxBackend> = backend;
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.to_path_buf(),
        backend,
    })
    .expect("open runtime service")
}

fn log_real_env(env: &RealEnv, dir: &EvidenceDir) {
    let kvm_version =
        fs::read_to_string("/sys/module/kvm/version").unwrap_or_else(|_| "unknown".into());
    dir.log(&format!(
        "REAL_FC env: p0={} nydusd={} firecracker={} kvm_version={}",
        env.p0.display(),
        env.nydusd.display(),
        env.firecracker.display(),
        kvm_version.trim()
    ));
    for (label, path) in [
        ("nydusd", &env.nydusd),
        ("firecracker", &env.firecracker),
        ("p0_vmlinuz", &env.p0.join("vmlinuz")),
        ("p0_boot_rafs", &env.p0.join("boot.rafs")),
    ] {
        let size = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        dir.log(&format!(
            "binary {label}: {} bytes path={}",
            size,
            path.display()
        ));
    }
}

type CommitChainEntry = (Hash, Hash, Vec<Hash>);
type BranchChain = (Hash, Vec<CommitChainEntry>);

fn read_branch_chain(store_path: &Path, branch: &str) -> Option<BranchChain> {
    let store = ObjectStore::new_pack_read_only(store_path).expect("open store read-only");
    let target = store.read_ref(branch).expect("read branch ref")?;
    let mut chain = Vec::new();
    let mut stack = vec![target];
    let mut seen = BTreeSet::new();
    while let Some(commit_hash) = stack.pop() {
        if !seen.insert(commit_hash) {
            continue;
        }
        let commit = store.read_commit(&commit_hash).expect("read commit");
        for parent in commit.parents.iter().rev() {
            stack.push(*parent);
        }
        chain.push((commit_hash, commit.tree, commit.parents));
    }
    Some((target, chain))
}

fn read_commit(store_path: &Path, commit: &Hash) -> (Hash, Vec<Hash>) {
    let store = ObjectStore::new_pack_read_only(store_path).expect("open store read-only");
    let commit = store.read_commit(commit).expect("read commit");
    (commit.tree, commit.parents)
}

fn assert_no_workdir_processes(dir: &EvidenceDir) {
    let needle = dir.path().to_string_lossy().to_string();
    let leaked = wait_until(Duration::from_secs(2), || {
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
            let role = match binary {
                "nydusd" => "nydusd",
                "firecracker" => "firecracker",
                _ => continue,
            };
            if args.iter().any(|arg| arg.contains(&needle)) {
                found.push(format!("{pid}:{role}"));
            }
        }
        if found.is_empty() {
            return true;
        }
        eprintln!("leaked processes: {found:?}");
        false
    });
    assert!(
        leaked,
        "workdir processes leaked for {}",
        dir.path().display()
    );
}

fn assert_sockets_short(sockets: &DerivedSockets) {
    for socket in [
        &sockets.vhost,
        &sockets.nydusd_api,
        &sockets.firecracker_api,
    ] {
        assert!(
            socket.as_os_str().len() <= 107,
            "socket path too long ({}): {}",
            socket.as_os_str().len(),
            socket.display()
        );
    }
}

fn identity_from_state(state_dir: &Path, role: &str, socket: &Path) -> ProcessIdentity {
    let processes = state_processes(state_dir);
    processes
        .iter()
        .find(|record| record.role == role && record.socket.as_deref() == Some(socket))
        .unwrap_or_else(|| panic!("missing process record for {role} at {}", socket.display()))
        .identity
        .expect("process identity")
}

fn assert_process_alive(identity: &ProcessIdentity, label: &str) {
    assert!(
        matches!(
            agentvfs::sandbox_runtime_process::observe_process(identity).unwrap(),
            agentvfs::sandbox_runtime_process::ProcessObservation::Running { .. }
        ),
        "{label} pid {} is not running",
        identity.pid
    );
}

fn write_writer_lock_free(store_path: &Path) {
    let writer = ObjectStore::new_pack(store_path);
    writer
        .init_layout()
        .expect("store writer.lock must be free");
    drop(writer);
}

#[test]
fn real_kvm_fs_only_lifecycle_checkpoint_rollback_stop_recover() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = EvidenceDir::new("real-life");
    log_real_env(&env, &dir);
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = copy_bootstrap(&env, &dir);
    let real = build_real_config(&env, &dir, "", &initrd, &bootstrap);
    assert_sockets_short(&real.sockets);
    dir.log(&format!(
        "paths: sockets vhost={} api={} fc={} fifo={} store={}",
        real.sockets.vhost.display(),
        real.sockets.nydusd_api.display(),
        real.sockets.firecracker_api.display(),
        real.media.fifo.display(),
        real.config.store.display()
    ));

    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_real_service(&real.state_dir, Arc::clone(&backend));
    let second_backend: Arc<dyn SandboxBackend> = backend.clone();
    let second = RuntimeService::open(RuntimeServiceConfig {
        state_dir: real.state_dir.clone(),
        backend: second_backend,
    });
    match second {
        Err(ProcessError::WriterLeaseHeld { .. }) => {
            dir.log("lease: second runtime refused (WriterLeaseHeld)")
        }
        Ok(_) => panic!("second runtime service must be refused"),
        Err(other) => panic!("unexpected lease error: {other}"),
    }
    let sandbox = handle("sb-real", 1);

    // --- create -----------------------------------------------------------
    let create_receipt = expect_lifecycle(expect_ok(service.handle_request(create_request(
        "fc-create",
        &sandbox,
        &real.config,
    ))));
    assert_eq!(create_receipt.state, SandboxState::Preparing);
    dir.write_json(
        "create-receipt.json",
        &serde_json::to_value(&create_receipt).unwrap(),
    );
    dir.log("create: ok Preparing");
    let nydusd_id = identity_from_state(&real.state_dir, "nydusd", &real.sockets.vhost);
    assert_process_alive(&nydusd_id, "nydusd");
    assert!(is_socket(&real.sockets.vhost));
    assert!(is_socket(&real.sockets.nydusd_api));
    assert!(real.media.nydusd_config.is_file());
    assert_eq!(file_mode(&real.media.nydusd_config), 0o600);
    let on_disk_cfg: Value =
        serde_json::from_slice(&fs::read(&real.media.nydusd_config).unwrap()).unwrap();
    assert_eq!(
        on_disk_cfg,
        render_nydusd_config(&real.config).unwrap(),
        "rendered nydusd config must match the config on disk"
    );
    let cfg_text = on_disk_cfg.to_string();
    for forbidden in ["block", "dax", "memserve", "runtime/prepare"] {
        assert!(!cfg_text.contains(forbidden));
    }
    let status_spec = nydusd_process_spec(&real.config, &real.paths).expect("nydusd spec");
    assert_eq!(
        status_spec.program, env.nydusd,
        "nydusd process spec program"
    );
    let nydusd_status = agentvfs::sandbox_runtime::sandbox_runtime_fc::unix_http_checked_json(
        &real.sockets.nydusd_api,
        "GET",
        "/api/v2/agentvfs/status",
        None,
        5_000,
    )
    .expect("nydusd status at create");
    assert_eq!(nydusd_status["branch"], json!("main"));
    assert!(nydusd_status["commit"].is_null());
    assert!(nydusd_status["head"].is_null());
    let status = expect_status(expect_ok(service.handle_request(request(
        "fc-status-create",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Preparing);
    assert_eq!(status.capture_mode, CaptureMode::FsOnly);
    assert!(status.pending.is_none());

    // --- start ------------------------------------------------------------
    let start_receipt = expect_lifecycle(expect_ok(service.handle_request(request(
        "fc-start",
        &sandbox,
        OperationBody::Start,
    ))));
    assert_eq!(start_receipt.state, SandboxState::Running);
    dir.write_json(
        "start-receipt.json",
        &serde_json::to_value(&start_receipt).unwrap(),
    );
    dir.log("start: ok Running");
    let fc_id = identity_from_state(
        &real.state_dir,
        "firecracker",
        &real.sockets.firecracker_api,
    );
    let nydusd_id = identity_from_state(&real.state_dir, "nydusd", &real.sockets.vhost);
    assert_process_alive(&fc_id, "firecracker");
    assert_process_alive(&nydusd_id, "nydusd");
    assert!(is_socket(&real.sockets.firecracker_api));
    assert!(is_fifo(&real.media.fifo));
    assert_eq!(file_mode(&real.media.fifo), 0o600);
    assert!(
        wait_file_contains(
            &real.media.guest_log,
            GUEST_READY_MARKER,
            Duration::from_secs(2)
        ),
        "guest ready marker missing: {}",
        fs::read_to_string(&real.media.guest_log).unwrap_or_default()
    );
    let fc_spec = firecracker_process_spec(
        &real.config,
        &real.paths,
        &fs::File::open(&real.media.fifo).expect("open fifo for spec check"),
        "sb-real",
    )
    .expect("fc spec");
    assert_eq!(fc_spec.program, env.firecracker);
    let nydusd_cmdline = read_proc_cmdline(nydusd_id.pid);
    for expected in [
        "virtiofs",
        "--sock",
        &real.sockets.vhost.to_string_lossy(),
        "--apisock",
        &real.sockets.nydusd_api.to_string_lossy(),
        "--config",
        &real.media.nydusd_config.to_string_lossy(),
        "--bootstrap",
        &bootstrap.to_string_lossy(),
    ]
    .map(|value| value.to_string())
    {
        assert!(
            nydusd_cmdline.contains(&expected),
            "nydusd cmdline missing {expected:?}: {nydusd_cmdline}"
        );
    }
    let nydusd_environ = String::from_utf8_lossy(&read_proc_environ(nydusd_id.pid)).into_owned();
    assert!(
        !nydusd_environ.contains("AGENTVFS_MEMSERVE_SOCK="),
        "fs_only nydusd must not run with memserve env"
    );
    let fc_cmdline = read_proc_cmdline(fc_id.pid);
    for expected in [
        "--api-sock",
        &real.sockets.firecracker_api.to_string_lossy(),
        "--id",
        "agentvfs-fc-sb-real",
    ]
    .map(|value| value.to_string())
    {
        assert!(
            fc_cmdline.contains(&expected),
            "firecracker cmdline missing {expected:?}: {fc_cmdline}"
        );
    }
    let mut scanner = LogScanner::from_end(&real.media.guest_log);
    guest_ping(&real.media.fifo, &mut scanner, Duration::from_secs(5));
    dir.log("guest: PING -> GUEST_PONG");

    // --- stage A: guest writes + checkpoint A -----------------------------
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/guest-a.txt",
        "FC1_A_V1",
        Duration::from_secs(10),
    );
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/guest-dir/note.txt",
        "FC1_NOTE_V1",
        Duration::from_secs(10),
    );
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-a.txt",
            Duration::from_secs(10)
        ),
        "FC1_A_V1"
    );
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-dir/note.txt",
            Duration::from_secs(10)
        ),
        "FC1_NOTE_V1"
    );
    dir.log("guest: stage A writes synced");

    let checkpoint_a = expect_checkpoint(expect_ok(service.handle_request(request(
        "fc-ckpt-a",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    checkpoint_a
        .validate(CaptureMode::FsOnly)
        .expect("fs_only checkpoint A receipt validates");
    assert_eq!(checkpoint_a.state, SandboxState::Running);
    assert_eq!(checkpoint_a.watermark, CheckpointWatermark::Published);
    assert!(checkpoint_a.lineage_advanced);
    assert!(checkpoint_a.manifest.is_none());
    assert!(checkpoint_a.manifest_depth.is_none());
    assert!(checkpoint_a.runtime_snapshot_ref.is_none());
    assert!(checkpoint_a.runtime_compat.is_none());
    assert!(checkpoint_a.timings.total_us > 0);
    let commit_a = checkpoint_a.commit.expect("checkpoint A commit");
    let tree_a = checkpoint_a.tree_root;
    assert!(!commit_a.is_zero());
    assert!(!tree_a.is_zero());
    dir.write_json(
        "checkpoint-a.json",
        &serde_json::to_value(&checkpoint_a).unwrap(),
    );
    dir.log(&format!(
        "checkpoint A: commit={} tree={} objects_timings_total_us={}",
        hash_to_hex(&commit_a),
        hash_to_hex(&tree_a),
        checkpoint_a.timings.total_us
    ));
    let status = expect_status(expect_ok(service.handle_request(request(
        "fc-status-a",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.unwrap().commit, commit_a);
    let nydusd_status = agentvfs::sandbox_runtime::sandbox_runtime_fc::unix_http_checked_json(
        &real.sockets.nydusd_api,
        "GET",
        "/api/v2/agentvfs/status",
        None,
        5_000,
    )
    .expect("nydusd status after checkpoint A");
    assert_eq!(nydusd_status["commit"], json!(hash_to_hex(&commit_a)));
    assert_eq!(nydusd_status["head"], json!(hash_to_hex(&tree_a)));
    let (branch_head, chain) = read_branch_chain(&real.config.store, "main").expect("branch main");
    assert_eq!(branch_head, commit_a);
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].0, commit_a);
    assert_eq!(chain[0].1, tree_a);
    assert!(chain[0].2.is_empty());
    dir.write_json(
        "cas-a.json",
        &json!({
            "head": hash_to_hex(&commit_a),
            "tree": hash_to_hex(&tree_a),
            "fc_pid": fc_id.pid,
            "nydusd_pid": nydusd_id.pid,
        }),
    );
    let processes = state_processes(&real.state_dir);
    let persisted_fc = find_process(&processes, "firecracker")
        .expect("persisted firecracker")
        .identity
        .unwrap();
    assert_eq!(persisted_fc, fc_id, "VMM process identity must not change");

    // --- stage B: dirty writes + checkpoint B -----------------------------
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/guest-a.txt",
        "FC1_A_DIRTY",
        Duration::from_secs(10),
    );
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/guest-b.txt",
        "FC1_B_V1",
        Duration::from_secs(10),
    );
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-a.txt",
            Duration::from_secs(10)
        ),
        "FC1_A_DIRTY"
    );
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-b.txt",
            Duration::from_secs(10)
        ),
        "FC1_B_V1"
    );
    let checkpoint_b = expect_checkpoint(expect_ok(service.handle_request(request(
        "fc-ckpt-b",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    checkpoint_b
        .validate(CaptureMode::FsOnly)
        .expect("fs_only checkpoint B receipt validates");
    let commit_b = checkpoint_b.commit.expect("checkpoint B commit");
    let tree_b = checkpoint_b.tree_root;
    assert_ne!(commit_b, commit_a);
    assert_ne!(tree_b, tree_a);
    assert!(checkpoint_b.lineage_advanced);
    dir.write_json(
        "checkpoint-b.json",
        &serde_json::to_value(&checkpoint_b).unwrap(),
    );
    dir.log(&format!(
        "checkpoint B: commit={} tree={}",
        hash_to_hex(&commit_b),
        hash_to_hex(&tree_b)
    ));
    let (branch_head, _) = read_branch_chain(&real.config.store, "main").expect("branch main");
    assert_eq!(branch_head, commit_b);
    let (tree, parents) = read_commit(&real.config.store, &commit_b);
    assert_eq!(tree, tree_b);
    assert_eq!(parents, vec![commit_a]);

    // --- rollback to A (drained in-place under the running VMM) -----------
    let rollback_receipt = expect_rollback(expect_ok(service.handle_request(request(
        "fc-rollback-a",
        &sandbox,
        OperationBody::Rollback {
            target: CheckpointRef {
                commit: commit_a,
                manifest: None,
                generation: 1,
            },
            mode: ResumeMode::Inplace,
        },
    ))));
    rollback_receipt
        .validate()
        .expect("rollback receipt validates");
    assert_eq!(rollback_receipt.state, SandboxState::Running);
    assert_eq!(rollback_receipt.target_commit, commit_a);
    assert!(rollback_receipt.target_manifest.is_none());
    assert_eq!(rollback_receipt.mode, ResumeMode::Inplace);
    assert_eq!(rollback_receipt.generation, 1);
    assert!(!rollback_receipt.resume_token.as_str().is_empty());
    assert!(rollback_receipt.timings.drain_us > 0);
    assert!(rollback_receipt.timings.fs_us > 0);
    assert!(rollback_receipt.timings.resume_us > 0);
    assert!(rollback_receipt.timings.total_us > 0);
    dir.write_json(
        "rollback-a.json",
        &serde_json::to_value(&rollback_receipt).unwrap(),
    );
    dir.log(&format!(
        "rollback to A: drain_us={} fs_us={} resume_us={} token={}",
        rollback_receipt.timings.drain_us,
        rollback_receipt.timings.fs_us,
        rollback_receipt.timings.resume_us,
        rollback_receipt.resume_token.as_str()
    ));
    let guest_log_text = fs::read_to_string(&real.media.guest_log).unwrap_or_default();
    assert!(
        guest_log_text.contains("RBDRAIN_SYNCED seq=1"),
        "{guest_log_text}"
    );
    assert!(guest_log_text.contains("GO_ACK seq=1"), "{guest_log_text}");
    assert!(
        !guest_log_text.contains("RBDRAIN_WATCHDOG"),
        "{guest_log_text}"
    );
    assert_process_alive(&fc_id, "firecracker after rollback");
    assert_process_alive(&nydusd_id, "nydusd after rollback");
    let status = expect_status(expect_ok(service.handle_request(request(
        "fc-status-rb",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.unwrap().commit, commit_a);
    let nydusd_status = agentvfs::sandbox_runtime::sandbox_runtime_fc::unix_http_checked_json(
        &real.sockets.nydusd_api,
        "GET",
        "/api/v2/agentvfs/status",
        None,
        5_000,
    )
    .expect("nydusd status after rollback");
    assert_eq!(nydusd_status["commit"], json!(hash_to_hex(&commit_a)));
    assert_eq!(nydusd_status["head"], json!(hash_to_hex(&tree_a)));
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-a.txt",
            Duration::from_secs(10)
        ),
        "FC1_A_V1",
        "rollback must rewind guest-a.txt to checkpoint A"
    );
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-b.txt",
            Duration::from_secs(10)
        ),
        "<missing>",
        "rollback must remove guest-b.txt created after checkpoint A"
    );
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-dir/note.txt",
            Duration::from_secs(10)
        ),
        "FC1_NOTE_V1"
    );
    let (branch_head, _) = read_branch_chain(&real.config.store, "main").expect("branch main");
    assert_eq!(branch_head, commit_a);
    let (tree_a_check, parents_a) = read_commit(&real.config.store, &commit_a);
    assert_eq!(tree_a_check, tree_a);
    assert!(parents_a.is_empty());
    let (tree_b_check, parents_b) = read_commit(&real.config.store, &commit_b);
    assert_eq!(tree_b_check, tree_b);
    assert_eq!(parents_b, vec![commit_a]);
    dir.log("rollback: guest rewound, branch ref moved back to A, B commit retained in CAS");

    // --- stage C: post-rollback checkpoint ancestry resets to A -----------
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/guest-c.txt",
        "FC1_C_V1",
        Duration::from_secs(10),
    );
    assert_eq!(
        guest_read(
            &real.media.fifo,
            &mut scanner,
            "/guest-c.txt",
            Duration::from_secs(10)
        ),
        "FC1_C_V1"
    );
    let checkpoint_c = expect_checkpoint(expect_ok(service.handle_request(request(
        "fc-ckpt-c",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    checkpoint_c
        .validate(CaptureMode::FsOnly)
        .expect("fs_only checkpoint C receipt validates");
    let commit_c = checkpoint_c.commit.expect("checkpoint C commit");
    let tree_c = checkpoint_c.tree_root;
    assert_ne!(commit_c, commit_a);
    assert_ne!(commit_c, commit_b);
    assert_ne!(tree_c, tree_a);
    dir.write_json(
        "checkpoint-c.json",
        &serde_json::to_value(&checkpoint_c).unwrap(),
    );
    dir.log(&format!(
        "checkpoint C: commit={} tree={}",
        hash_to_hex(&commit_c),
        hash_to_hex(&tree_c)
    ));
    let (branch_head, chain) = read_branch_chain(&real.config.store, "main").expect("branch main");
    assert_eq!(branch_head, commit_c);
    let (tree_c_check, parents_c) = read_commit(&real.config.store, &commit_c);
    assert_eq!(tree_c_check, tree_c);
    assert_eq!(
        parents_c,
        vec![commit_a],
        "post-rollback checkpoint must chain on A, not on the orphaned B"
    );
    let chain_commits: Vec<Hash> = chain.iter().map(|(commit, _, _)| *commit).collect();
    assert_eq!(chain_commits, vec![commit_c, commit_a]);
    dir.write_json(
        "cas-c.json",
        &json!({
            "head": hash_to_hex(&commit_c),
            "tree": hash_to_hex(&tree_c),
            "parents": parents_c.iter().map(hash_to_hex).collect::<Vec<_>>(),
            "chain": chain_commits.iter().map(hash_to_hex).collect::<Vec<_>>(),
            "orphaned_b_commit": hash_to_hex(&commit_b),
        }),
    );

    // --- fs_only boundary errors ------------------------------------------
    let restore_rollback = expect_error(service.handle_request(request(
        "fc-rb-restore",
        &sandbox,
        OperationBody::Rollback {
            target: CheckpointRef {
                commit: commit_a,
                manifest: None,
                generation: 1,
            },
            mode: ResumeMode::Restore,
        },
    )));
    assert!(
        matches!(restore_rollback, RuntimeError::NotImplemented { .. }),
        "rollback(restore) must be NotImplemented: {restore_rollback:?}"
    );
    let unknown_target = parse_hash_hex(&hex_bytes(0xab));
    let unknown_rollback = expect_error(service.handle_request(request(
        "fc-rb-unknown",
        &sandbox,
        OperationBody::Rollback {
            target: CheckpointRef {
                commit: unknown_target,
                manifest: None,
                generation: 1,
            },
            mode: ResumeMode::Inplace,
        },
    )));
    assert!(
        matches!(unknown_rollback, RuntimeError::InvalidState { .. }),
        "uncommitted rollback target must be rejected: {unknown_rollback:?}"
    );
    let land_artifact = CapturedArtifactRef {
        operation_id: OperationId::new("fc-land").unwrap(),
        manifest: parse_hash_hex(&hex_bytes(0x55)),
        manifest_depth: 1,
    };
    let land = expect_error(service.handle_request(request(
        "fc-land",
        &sandbox,
        OperationBody::Land {
            artifact: land_artifact,
        },
    )));
    assert!(
        matches!(land, RuntimeError::NotImplemented { .. }),
        "land must be NotImplemented: {land:?}"
    );
    let restore = expect_error(service.handle_request(request(
        "fc-restore",
        &sandbox,
        OperationBody::Restore {
            target: CheckpointRef {
                commit: commit_a,
                manifest: None,
                generation: 1,
            },
        },
    )));
    assert!(
        matches!(restore, RuntimeError::NotImplemented { .. }),
        "restore must be NotImplemented: {restore:?}"
    );
    let fork = expect_error(service.handle_request(request(
        "fc-fork",
        &sandbox,
        OperationBody::Fork {
            parent: CheckpointRef {
                commit: commit_a,
                manifest: None,
                generation: 1,
            },
            children: vec![handle("sb-fork-child", 1)],
        },
    )));
    assert!(
        matches!(fork, RuntimeError::NotImplemented { .. }),
        "fork must be NotImplemented: {fork:?}"
    );
    let mut live_config = real.config.clone();
    live_config.firecracker = None;
    live_config.mem = MemPolicyV1 {
        capture: CaptureMode::LiveDeferred,
        backend: None,
        land: Some(LandModeV1::Deferred),
        dirty: Some(DirtyMode::Union),
        prefault: Some(PrefaultMode::Required),
        root_guard: Some(RootGuard::SwapClean),
        sparse: None,
        flatten_every: None,
    };
    let live_create = expect_error(service.handle_request(create_request(
        "fc-live-create",
        &handle("sb-live", 1),
        &live_config,
    )));
    assert!(
        matches!(
            live_create,
            RuntimeError::InvalidRequest { ref reason }
                if reason.contains("live_deferred backend requires firecracker settings")
        ),
        "live_deferred create without firecracker settings must fail closed: {live_create:?}"
    );
    let status = expect_status(expect_ok(service.handle_request(request(
        "fc-status-boundary",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.unwrap().commit, commit_c);
    dir.log("boundaries: fs_only restore/land/fork/rollback(restore) NotImplemented; live_deferred requires firecracker settings; unknown target rejected");

    // --- second writer refusal while nydusd holds writer.lock -------------
    let store_attempt = ObjectStore::new_pack(&real.config.store);
    let writer_error = store_attempt
        .init_layout()
        .expect_err("second store writer must be refused");
    let writer_text = writer_error.to_string();
    assert!(
        writer_text.contains("already has a live writer"),
        "unexpected second-writer error: {writer_text}"
    );
    drop(store_attempt);
    let mut second_config = real.config.clone();
    second_config.sandbox_dir = dir.join("sb-second");
    second_config.socket_dir = dir.join("s-second");
    let second_create = expect_error(service.handle_request(create_request(
        "fc-create-second",
        &handle("sb-second", 1),
        &second_config,
    )));
    assert!(
        matches!(second_create, RuntimeError::WriterLeaseHeld { .. }),
        "second sandbox on the same store must be refused: {second_create:?}"
    );
    assert_eq!(backend.tracked_runtime_count(), 1);
    dir.log("writer.lock: second store writer and second sandbox on same store refused");

    // --- stop -------------------------------------------------------------
    let stop_receipt = expect_lifecycle(expect_ok(service.handle_request(request(
        "fc-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stop_receipt.state, SandboxState::Stopped);
    dir.write_json(
        "stop-receipt.json",
        &serde_json::to_value(&stop_receipt).unwrap(),
    );
    assert!(wait_process_gone(&fc_id, Duration::from_secs(5)));
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(5)));
    assert!(!real.sockets.vhost.exists());
    assert!(!real.sockets.nydusd_api.exists());
    assert!(!real.sockets.firecracker_api.exists());
    assert!(!real.media.fifo.exists());
    assert_eq!(backend.tracked_runtime_count(), 0);
    let processes = state_processes(&real.state_dir);
    for role in ["nydusd", "firecracker"] {
        let record = find_process(&processes, role)
            .unwrap_or_else(|| panic!("missing stopped process record for {role}"));
        assert_eq!(record.status, ProcessStateStatus::Stopped);
    }
    write_writer_lock_free(&real.config.store);
    let (branch_head, chain) = read_branch_chain(&real.config.store, "main").expect("branch main");
    assert_eq!(
        branch_head, commit_c,
        "graceful stop must not move the branch"
    );
    assert_eq!(
        chain
            .iter()
            .map(|(commit, _, _)| *commit)
            .collect::<Vec<_>>(),
        vec![commit_c, commit_a]
    );
    dir.log("stop: processes gone, sockets/fifo removed, writer.lock free, CAS head still C");
    assert_no_workdir_processes(&dir);
    let status = expect_status(expect_ok(service.handle_request(request(
        "fc-status-stop",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit_c);

    // --- recover from Stopped --------------------------------------------
    let recovery = expect_recovery(expect_ok(service.handle_request(request(
        "fc-recover",
        &sandbox,
        OperationBody::Recover,
    ))));
    dir.write_json(
        "recover-receipt.json",
        &serde_json::to_value(&recovery).unwrap(),
    );
    assert_eq!(recovery.committed_truth, TruthAuthority::Cas);
    assert_eq!(recovery.head, Some(commit_c));
    assert_eq!(recovery.pending, PendingRecoveryOutcome::None);
    assert!(!recovery.lineage_advanced);
    assert!(!recovery.fabricated_publication);
    assert_eq!(
        recovery.orphaned_commits,
        vec![commit_b],
        "cached rolled-back commit B is orphaned by the CAS lineage C -> A"
    );
    let recovered_commits: BTreeSet<Hash> = recovery
        .checkpoints
        .iter()
        .map(|checkpoint| checkpoint.commit)
        .collect();
    assert_eq!(
        recovered_commits,
        BTreeSet::from([commit_c, commit_a]),
        "recovery publishes exactly the CAS lineage C -> A"
    );
    assert!(!recovered_commits.contains(&commit_b));
    for checkpoint in &recovery.checkpoints {
        assert!(checkpoint.manifest.is_none());
        let expected_tree = if checkpoint.commit == commit_c {
            tree_c
        } else if checkpoint.commit == commit_a {
            tree_a
        } else {
            panic!(
                "unexpected recovered commit {}",
                hash_to_hex(&checkpoint.commit)
            );
        };
        assert_eq!(checkpoint.tree, expected_tree);
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "fc-status-recover",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit_c);
    write_writer_lock_free(&real.config.store);
    let (branch_head, _) = read_branch_chain(&real.config.store, "main").expect("branch main");
    assert_eq!(branch_head, commit_c);
    dir.log(&format!(
        "recover: Stopped, CAS truth head=C {} checkpoints=C+A, pending=None",
        hash_to_hex(&commit_c)
    ));

    dir.write_json(
        "summary.json",
        &json!({
            "result": "pass",
            "sandbox": "sb-real",
            "fc_pid": fc_id.pid,
            "nydusd_pid": nydusd_id.pid,
            "commit_a": hash_to_hex(&commit_a),
            "tree_a": hash_to_hex(&tree_a),
            "commit_b": hash_to_hex(&commit_b),
            "tree_b": hash_to_hex(&tree_b),
            "commit_c": hash_to_hex(&commit_c),
            "tree_c": hash_to_hex(&tree_c),
            "nydusd_bin": env.nydusd.display().to_string(),
            "firecracker_bin": env.firecracker.display().to_string(),
            "p0": env.p0.display().to_string(),
            "evidence_dir": dir.path().display().to_string(),
        }),
    );
}

#[test]
fn real_kvm_kill_stop_truth_and_failed_recover_orphan_cleanup() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = EvidenceDir::new("real-kill");
    log_real_env(&env, &dir);
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = copy_bootstrap(&env, &dir);
    let real = build_real_config(&env, &dir, "", &initrd, &bootstrap);
    assert_sockets_short(&real.sockets);
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_real_service(&real.state_dir, Arc::clone(&backend));
    let sandbox = handle("sb-kill", 1);

    expect_lifecycle(expect_ok(service.handle_request(create_request(
        "kill-create",
        &sandbox,
        &real.config,
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "kill-start",
        &sandbox,
        OperationBody::Start,
    ))));
    let fc_id = identity_from_state(
        &real.state_dir,
        "firecracker",
        &real.sockets.firecracker_api,
    );
    let nydusd_id = identity_from_state(&real.state_dir, "nydusd", &real.sockets.vhost);
    let mut scanner = LogScanner::from_end(&real.media.guest_log);
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/kill-a.txt",
        "FC1_KILL_A",
        Duration::from_secs(10),
    );
    let checkpoint_a = expect_checkpoint(expect_ok(service.handle_request(request(
        "kill-ckpt-a",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    checkpoint_a.validate(CaptureMode::FsOnly).unwrap();
    let commit_a = checkpoint_a.commit.unwrap();
    let tree_a = checkpoint_a.tree_root;
    dir.write_json(
        "checkpoint-a.json",
        &serde_json::to_value(&checkpoint_a).unwrap(),
    );
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/kill-b.txt",
        "FC1_KILL_DIRTY",
        Duration::from_secs(10),
    );
    dir.log("kill: uncommitted dirty write staged after checkpoint A");

    let kill_receipt = expect_lifecycle(expect_ok(service.handle_request(request(
        "kill-op",
        &sandbox,
        OperationBody::Kill,
    ))));
    assert_eq!(kill_receipt.state, SandboxState::Stopped);
    dir.write_json(
        "kill-receipt.json",
        &serde_json::to_value(&kill_receipt).unwrap(),
    );
    assert!(wait_process_gone(&fc_id, Duration::from_secs(5)));
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(5)));
    assert!(!real.sockets.vhost.exists());
    assert!(!real.sockets.nydusd_api.exists());
    assert!(!real.sockets.firecracker_api.exists());
    assert!(!real.media.fifo.exists());
    assert_eq!(backend.tracked_runtime_count(), 0);
    write_writer_lock_free(&real.config.store);
    let (branch_head, chain) = read_branch_chain(&real.config.store, "main").expect("branch main");
    assert_eq!(branch_head, commit_a, "kill must not advance CAS lineage");
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].1, tree_a);
    let processes = state_processes(&real.state_dir);
    let keys: Vec<String> = processes.iter().map(|record| record.key.clone()).collect();
    assert!(keys.iter().any(|key| key == "nydusd"));
    assert!(keys.iter().any(|key| key == "firecracker"));
    dir.log(
        "kill: processes reaped, sockets/fifo removed, CAS head still A (dirty write discarded)",
    );
    assert_no_workdir_processes(&dir);

    let recovery = expect_recovery(expect_ok(service.handle_request(request(
        "kill-recover",
        &sandbox,
        OperationBody::Recover,
    ))));
    dir.write_json(
        "recover-after-kill.json",
        &serde_json::to_value(&recovery).unwrap(),
    );
    assert_eq!(recovery.committed_truth, TruthAuthority::Cas);
    assert_eq!(recovery.head, Some(commit_a));
    assert_eq!(recovery.checkpoints.len(), 1);
    assert_eq!(recovery.checkpoints[0].commit, commit_a);
    assert_eq!(recovery.checkpoints[0].tree, tree_a);
    assert_eq!(recovery.pending, PendingRecoveryOutcome::None);
    assert!(!recovery.fabricated_publication);
    assert!(!recovery.lineage_advanced);
    let status = expect_status(expect_ok(service.handle_request(request(
        "kill-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit_a);
    dir.log("kill recover: Stopped, CAS truth head=A, only commit A published, pending=None");

    // Second sandbox: kill -9 Firecracker externally, status marks Failed,
    // recover cleans the live nydusd orphan and restores CAS truth.
    let real2 = build_real_config(&env, &dir, "f", &initrd, &bootstrap);
    let sandbox2 = handle("sb-failed", 1);
    expect_lifecycle(expect_ok(service.handle_request(create_request(
        "failed-create",
        &sandbox2,
        &real2.config,
    ))));
    expect_lifecycle(expect_ok(service.handle_request(request(
        "failed-start",
        &sandbox2,
        OperationBody::Start,
    ))));
    let fc2 = identity_from_state(
        &real.state_dir,
        "firecracker",
        &real2.sockets.firecracker_api,
    );
    let nydusd2 = identity_from_state(&real.state_dir, "nydusd", &real2.sockets.vhost);
    let mut scanner2 = LogScanner::from_end(&real2.media.guest_log);
    guest_write(
        &real2.media.fifo,
        &mut scanner2,
        "/failed-a.txt",
        "FC1_FAILED_A",
        Duration::from_secs(10),
    );
    let checkpoint2 = expect_checkpoint(expect_ok(service.handle_request(request(
        "failed-ckpt",
        &sandbox2,
        OperationBody::Checkpoint,
    ))));
    checkpoint2.validate(CaptureMode::FsOnly).unwrap();
    let commit2 = checkpoint2.commit.unwrap();
    let tree2 = checkpoint2.tree_root;
    dir.write_json(
        "failed-checkpoint.json",
        &serde_json::to_value(&checkpoint2).unwrap(),
    );
    // External SIGKILL of the VMM (simulated crash). The killed VMM is our
    // unreaped child; polling status reaps it through the single supervisor
    // reaper once the thread group exit is waitable.
    kill_pid(fc2.pid, libc::SIGKILL);
    let mut failed = false;
    let mut last_state = SandboxState::Running;
    for attempt in 0..100 {
        let status = expect_status(expect_ok(service.handle_request(request(
            &format!("failed-status-{attempt}"),
            &sandbox2,
            OperationBody::Status,
        ))));
        last_state = status.state;
        if status.state == SandboxState::Failed {
            failed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        failed,
        "external SIGKILL was not observed as Failed (last state {last_state:?})"
    );
    assert_process_alive(&nydusd2, "nydusd after firecracker crash");
    assert!(wait_process_gone(&fc2, Duration::from_secs(5)));
    dir.log("failed: external SIGKILL of Firecracker observed; status marked Failed");
    let recovery = expect_recovery(expect_ok(service.handle_request(request(
        "failed-recover",
        &sandbox2,
        OperationBody::Recover,
    ))));
    dir.write_json(
        "recover-after-failed.json",
        &serde_json::to_value(&recovery).unwrap(),
    );
    assert_eq!(recovery.committed_truth, TruthAuthority::Cas);
    assert_eq!(recovery.head, Some(commit2));
    assert_eq!(recovery.checkpoints.len(), 1);
    assert_eq!(recovery.checkpoints[0].commit, commit2);
    assert_eq!(recovery.checkpoints[0].tree, tree2);
    assert_eq!(recovery.pending, PendingRecoveryOutcome::None);
    assert!(!recovery.fabricated_publication);
    assert_eq!(backend.tracked_runtime_count(), 0);
    assert!(wait_process_gone(&nydusd2, Duration::from_secs(5)));
    assert!(!real2.sockets.vhost.exists());
    assert!(!real2.sockets.nydusd_api.exists());
    assert!(!real2.sockets.firecracker_api.exists());
    assert!(!real2.media.fifo.exists());
    write_writer_lock_free(&real2.config.store);
    let (branch_head, chain) = read_branch_chain(&real2.config.store, "main").expect("branch main");
    assert_eq!(branch_head, commit2);
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].1, tree2);
    let status = expect_status(expect_ok(service.handle_request(request(
        "failed-status-after",
        &sandbox2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit2);
    dir.log("failed recover: orphan nydusd reaped, sockets/fifo removed, CAS truth head=A2, pending=None");
    assert_no_workdir_processes(&dir);

    dir.write_json(
        "summary.json",
        &json!({
            "result": "pass",
            "kill_commit_a": hash_to_hex(&commit_a),
            "kill_tree_a": hash_to_hex(&tree_a),
            "failed_commit": hash_to_hex(&commit2),
            "failed_tree": hash_to_hex(&tree2),
            "evidence_dir": dir.path().display().to_string(),
        }),
    );
}

fn slot_dir_for(state_dir: &Path, sandbox_id: &str, generation: u64) -> PathBuf {
    let digest = blake3::hash(sandbox_id.as_bytes()).to_hex();
    state_dir.join(format!("sb-{}-{}", &digest.as_str()[..24], generation))
}

struct ServeChild {
    child: Option<Child>,
    socket: PathBuf,
}

impl ServeChild {
    fn start(dir: &EvidenceDir, state_dir: &Path, socket: &Path, label: &str) -> Self {
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).expect("create control socket parent");
        }
        let stderr_path = dir.join(&format!("serve-{label}.stderr.log"));
        let stderr = fs::File::create(&stderr_path).expect("create serve stderr log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentvfs-sandbox"));
        command
            .arg("serve")
            .arg("--socket")
            .arg(socket)
            .arg("--state-dir")
            .arg(state_dir)
            .args(["--workers", "2", "--backend", "fc"])
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr));
        let mut child = command.spawn().expect("spawn agentvfs-sandbox serve");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait serve") {
                panic!(
                    "agentvfs-sandbox serve exited early: {status:?}; stderr: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                );
            }
            if probe_unix_socket(socket).ok() == Some(SocketProbe::Live) {
                return Self {
                    child: Some(child),
                    socket: socket.to_path_buf(),
                };
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("serve did not bind control socket {}", socket.display());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn request(&self, request: &RuntimeRequest) -> RuntimeResponse {
        let line = serde_json::to_string(request).expect("serialize request");
        let response = one_shot_line(&self.socket, &line).expect("one-shot control request");
        serde_json::from_str(&response).expect("parse runtime response")
    }

    fn sigkill(&mut self) {
        let mut child = self.child.take().expect("live serve child");
        kill_pid(child.id(), libc::SIGKILL);
        let status = child.wait().expect("reap killed serve");
        assert!(!status.success(), "SIGKILLed serve reported success");
    }

    fn terminate_graceful(&mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("live serve child");
        kill_pid(child.id(), libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait serve") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("serve did not exit after SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ServeChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn real_kvm_create_persist_failure_sigkill_restart_cleanup() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = EvidenceDir::new("real-persist-create");
    log_real_env(&env, &dir);
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = copy_bootstrap(&env, &dir);
    let real = build_real_config(&env, &dir, "", &initrd, &bootstrap);
    assert_sockets_short(&real.sockets);
    let sandbox = handle("sb-persist-create", 1);
    let slot_dir = slot_dir_for(&real.state_dir, "sb-persist-create", 1);
    fs::create_dir_all(&slot_dir).expect("create slot dir");
    // A read-only ops directory lets the pre-create transition and backend
    // spawn merges succeed, then makes the service's final commit
    // operation-record write fail with EACCES after the backend succeeded.
    let ops_dir = slot_dir.join("ops");
    fs::create_dir_all(&ops_dir).expect("create ops dir");
    fs::set_permissions(&ops_dir, fs::Permissions::from_mode(0o500)).expect("lock ops dir");
    let control_socket = dir.join("control.sock");
    let mut service = ServeChild::start(&dir, &real.state_dir, &control_socket, "create-1");
    dir.log("create-persist: issuing create with final commit ops path blocked");
    let error = expect_error(service.request(&create_request("pc-create", &sandbox, &real.config)));
    assert!(
        matches!(error, RuntimeError::InvalidRequest { .. }),
        "expected InvalidRequest persistence failure, got {error:?}"
    );
    dir.write_json("create-error.json", &json!({"error": error}));
    let state_file = slot_dir.join("process-state.json");
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .expect("read persisted state")
        .expect("persisted state present");
    let cache = record.cache.clone().expect("cache present");
    assert_eq!(cache["state"], json!("failed"));
    assert!(cache["config"].is_object());
    assert_eq!(record.processes.len(), 1);
    assert_eq!(record.processes[0].role, "nydusd");
    let nydusd_id = record.processes[0].identity.expect("nydusd identity");
    assert_process_alive(&nydusd_id, "nydusd after create commit failure");
    assert!(is_socket(&real.sockets.vhost));
    dir.log(&format!(
        "create-persist: failed state kept config+nydusd pid={} alive",
        nydusd_id.pid
    ));

    service.sigkill();
    dir.log("create-persist: SIGKILLed service; nydusd orphan still alive");
    assert_process_alive(&nydusd_id, "nydusd orphan after service SIGKILL");
    fs::set_permissions(&ops_dir, fs::Permissions::from_mode(0o700)).expect("repair ops dir");
    let mut service2 = ServeChild::start(&dir, &real.state_dir, &control_socket, "create-2");
    let status = expect_status(expect_ok(service2.request(&request(
        "pc-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    let recovery = expect_recovery(expect_ok(service2.request(&request(
        "pc-recover",
        &sandbox,
        OperationBody::Recover,
    ))));
    dir.write_json(
        "recover-receipt.json",
        &serde_json::to_value(&recovery).unwrap(),
    );
    assert_eq!(recovery.committed_truth, TruthAuthority::Cas);
    assert!(recovery.head.is_none());
    assert_eq!(recovery.pending, PendingRecoveryOutcome::None);
    assert!(!recovery.fabricated_publication);
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(5)));
    assert!(!real.sockets.vhost.exists());
    assert!(!real.sockets.nydusd_api.exists());
    assert!(!real.sockets.firecracker_api.exists());
    assert!(!real.media.fifo.exists());
    write_writer_lock_free(&real.config.store);
    assert_no_workdir_processes(&dir);
    let status = expect_status(expect_ok(service2.request(&request(
        "pc-status-after",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    let exit = service2.terminate_graceful();
    assert!(exit.success(), "serve exit status {exit:?}");
    assert!(!control_socket.exists());
    dir.log("create-persist: restart recover removed orphan nydusd and freed writer.lock");
    dir.write_json(
        "summary.json",
        &json!({
            "result": "pass",
            "scenario": "create-persist-sigkill-restart",
            "nydusd_pid": nydusd_id.pid,
            "evidence_dir": dir.path().display().to_string(),
        }),
    );
}

#[test]
fn real_kvm_start_persist_failure_sigkill_restart_cleanup() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = EvidenceDir::new("real-persist-start");
    log_real_env(&env, &dir);
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = copy_bootstrap(&env, &dir);
    let real = build_real_config(&env, &dir, "", &initrd, &bootstrap);
    assert_sockets_short(&real.sockets);
    let sandbox = handle("sb-persist-start", 1);
    let control_socket = dir.join("control.sock");
    let mut service = ServeChild::start(&dir, &real.state_dir, &control_socket, "start-1");
    let create_receipt = expect_lifecycle(expect_ok(service.request(&create_request(
        "ps-create",
        &sandbox,
        &real.config,
    ))));
    assert_eq!(create_receipt.state, SandboxState::Preparing);
    let slot_dir = slot_dir_for(&real.state_dir, "sb-persist-start", 1);
    let ops_dir = slot_dir.join("ops");
    assert!(ops_dir.is_dir());
    fs::set_permissions(&ops_dir, fs::Permissions::from_mode(0o500)).expect("lock ops dir");
    dir.log("start-persist: issuing start with final commit ops dir read-only");
    let error = expect_error(service.request(&request("ps-start", &sandbox, OperationBody::Start)));
    assert!(
        matches!(error, RuntimeError::InvalidRequest { .. }),
        "expected InvalidRequest persistence failure, got {error:?}"
    );
    dir.write_json("start-error.json", &json!({"error": error}));
    let state_file = slot_dir.join("process-state.json");
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .expect("read persisted state")
        .expect("persisted state present");
    let cache = record.cache.clone().expect("cache present");
    assert_eq!(cache["state"], json!("failed"));
    assert!(cache["config"].is_object());
    assert_eq!(record.processes.len(), 2);
    let nydusd_id = record
        .processes
        .iter()
        .find(|process| process.role == "nydusd")
        .and_then(|process| process.identity)
        .expect("nydusd identity");
    let fc_id = record
        .processes
        .iter()
        .find(|process| process.role == "firecracker")
        .and_then(|process| process.identity)
        .expect("firecracker identity");
    assert_process_alive(&nydusd_id, "nydusd after start commit failure");
    assert_process_alive(&fc_id, "firecracker after start commit failure");
    assert!(
        wait_file_contains(
            &real.media.guest_log,
            GUEST_READY_MARKER,
            Duration::from_secs(2)
        ),
        "real guest did not boot before the commit failure"
    );
    dir.log(&format!(
        "start-persist: failed state kept config+nydusd pid={}+firecracker pid={} alive; guest booted",
        nydusd_id.pid, fc_id.pid
    ));

    service.sigkill();
    dir.log("start-persist: SIGKILLed service; both real processes orphaned");
    assert_process_alive(&nydusd_id, "nydusd orphan after service SIGKILL");
    assert_process_alive(&fc_id, "firecracker orphan after service SIGKILL");
    fs::set_permissions(&ops_dir, fs::Permissions::from_mode(0o700)).expect("repair ops dir");
    let mut service2 = ServeChild::start(&dir, &real.state_dir, &control_socket, "start-2");
    let status = expect_status(expect_ok(service2.request(&request(
        "ps-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    let recovery = expect_recovery(expect_ok(service2.request(&request(
        "ps-recover",
        &sandbox,
        OperationBody::Recover,
    ))));
    dir.write_json(
        "recover-receipt.json",
        &serde_json::to_value(&recovery).unwrap(),
    );
    assert_eq!(recovery.committed_truth, TruthAuthority::Cas);
    assert!(recovery.head.is_none());
    assert_eq!(recovery.pending, PendingRecoveryOutcome::None);
    assert!(!recovery.fabricated_publication);
    assert!(wait_process_gone(&fc_id, Duration::from_secs(5)));
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(5)));
    assert!(!real.sockets.vhost.exists());
    assert!(!real.sockets.nydusd_api.exists());
    assert!(!real.sockets.firecracker_api.exists());
    assert!(!real.media.fifo.exists());
    write_writer_lock_free(&real.config.store);
    assert_no_workdir_processes(&dir);
    let status = expect_status(expect_ok(service2.request(&request(
        "ps-status-after",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    let exit = service2.terminate_graceful();
    assert!(exit.success(), "serve exit status {exit:?}");
    assert!(!control_socket.exists());
    dir.log("start-persist: restart recover removed FC+nydusd orphans and freed writer.lock");
    dir.write_json(
        "summary.json",
        &json!({
            "result": "pass",
            "scenario": "start-persist-sigkill-restart",
            "nydusd_pid": nydusd_id.pid,
            "firecracker_pid": fc_id.pid,
            "evidence_dir": dir.path().display().to_string(),
        }),
    );
}

#[derive(Clone, serde::Serialize)]
struct RollbackLatencySample {
    iteration: u64,
    request_us: u64,
    backend_total_us: u64,
    drain_us: u64,
    fs_us: u64,
    resume_us: u64,
}

fn nearest_rank(sorted: &[u64], basis_points: u64) -> u64 {
    assert!(!sorted.is_empty());
    let rank = (sorted.len() as u64 * basis_points).div_ceil(10_000).max(1);
    sorted[(rank - 1) as usize]
}

fn latency_distribution(
    samples: &[RollbackLatencySample],
    select: fn(&RollbackLatencySample) -> u64,
) -> Value {
    let mut values: Vec<u64> = samples.iter().map(select).collect();
    values.sort_unstable();
    json!({
        "min_us": values[0],
        "p50_us": nearest_rank(&values, 5_000),
        "p95_us": nearest_rank(&values, 9_500),
        "p99_us": nearest_rank(&values, 9_900),
        "p99_9_us": nearest_rank(&values, 9_990),
        "max_us": values[values.len() - 1],
    })
}

fn uds_request(socket: &Path, request: &RuntimeRequest) -> RuntimeResponse {
    let line = serde_json::to_string(request).expect("serialize runtime request");
    let response = one_shot_line(socket, &line).expect("runtime UDS request");
    serde_json::from_str(&response)
        .unwrap_or_else(|error| panic!("invalid runtime response {response:?}: {error}"))
}

#[test]
#[ignore = "explicit real-KVM in-place rollback latency benchmark"]
fn real_kvm_fs_only_inplace_rollback_latency_distribution() {
    if std::env::var("AGENTVFS_FC_ROLLBACK_P99").as_deref() != Ok("1") {
        eprintln!("SKIP_ROLLBACK_P99: set AGENTVFS_FC_ROLLBACK_P99=1");
        return;
    }
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let sample_count = std::env::var("AGENTVFS_FC_ROLLBACK_P99_SAMPLES")
        .ok()
        .map(|value| value.parse::<u64>().expect("sample count"))
        .unwrap_or(1_000);
    assert!(sample_count >= 100, "P99 needs at least 100 samples");
    let warmup_count = std::env::var("AGENTVFS_FC_ROLLBACK_P99_WARMUP")
        .ok()
        .map(|value| value.parse::<u64>().expect("warmup count"))
        .unwrap_or(25);
    let dir = EvidenceDir::new("real-rollback-p99");
    log_real_env(&env, &dir);
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = copy_bootstrap(&env, &dir);
    let real = build_real_config(&env, &dir, "", &initrd, &bootstrap);
    assert_sockets_short(&real.sockets);
    let service = Arc::new(open_real_service(
        &real.state_dir,
        Arc::new(FirecrackerBackend::new()),
    ));
    let control_socket = dir.join("ctl.sock");
    let server = RuntimeServer::bind(
        RuntimeServerConfig::new(&control_socket, 4),
        Arc::clone(&service),
    )
    .expect("bind runtime UDS server");
    let shutdown = server.shutdown_flag();
    let server_thread = std::thread::spawn(move || server.serve());
    let sandbox = handle("sb-p99", 1);
    expect_lifecycle(expect_ok(uds_request(
        &control_socket,
        &create_request("p99-create", &sandbox, &real.config),
    )));
    expect_lifecycle(expect_ok(uds_request(
        &control_socket,
        &request("p99-start", &sandbox, OperationBody::Start),
    )));
    let mut scanner = LogScanner::from_end(&real.media.guest_log);
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/p99-base.txt",
        "P99_BASE",
        Duration::from_secs(10),
    );
    let checkpoint_a = expect_checkpoint(expect_ok(uds_request(
        &control_socket,
        &request("p99-ckpt-a", &sandbox, OperationBody::Checkpoint),
    )));
    checkpoint_a.validate(CaptureMode::FsOnly).unwrap();
    let commit_a = checkpoint_a.commit.expect("checkpoint A commit");
    let target_a = CheckpointRef {
        commit: commit_a,
        manifest: None,
        generation: 1,
    };
    let alternate_targets = std::env::var("AGENTVFS_FC_ROLLBACK_P99_ALTERNATE_TARGETS").as_deref()
        == Ok("1");
    let target_b = if alternate_targets {
        guest_write(
            &real.media.fifo,
            &mut scanner,
            "/p99-b.txt",
            "P99_B",
            Duration::from_secs(10),
        );
        let checkpoint_b = expect_checkpoint(expect_ok(uds_request(
            &control_socket,
            &request("p99-ckpt-b", &sandbox, OperationBody::Checkpoint),
        )));
        checkpoint_b.validate(CaptureMode::FsOnly).unwrap();
        Some(CheckpointRef {
            commit: checkpoint_b.commit.expect("checkpoint B commit"),
            manifest: None,
            generation: 1,
        })
    } else {
        None
    };
    let mut samples = Vec::with_capacity(sample_count as usize);
    for iteration in 0..warmup_count + sample_count {
        guest_write(
            &real.media.fifo,
            &mut scanner,
            "/p99-delta.txt",
            &format!("P99_DELTA_{iteration}"),
            Duration::from_secs(10),
        );
        let target = if iteration % 2 == 1 {
            target_b.as_ref().unwrap_or(&target_a)
        } else {
            &target_a
        };
        let started = Instant::now();
        let rollback = expect_rollback(expect_ok(uds_request(
            &control_socket,
            &request(
                &format!("p99-rb-{iteration}"),
                &sandbox,
                OperationBody::Rollback {
                    target: target.clone(),
                    mode: ResumeMode::Inplace,
                },
            ),
        )));
        let request_us = started.elapsed().as_micros() as u64;
        rollback.validate().expect("rollback receipt validates");
        assert_eq!(rollback.target_commit, target.commit);
        assert_eq!(rollback.mode, ResumeMode::Inplace);
        if iteration >= warmup_count {
            samples.push(RollbackLatencySample {
                iteration: iteration - warmup_count,
                request_us,
                backend_total_us: rollback.timings.total_us,
                drain_us: rollback.timings.drain_us,
                fs_us: rollback.timings.fs_us,
                resume_us: rollback.timings.resume_us,
            });
        }
        assert_eq!(
            guest_read(
                &real.media.fifo,
                &mut scanner,
                "/p99-delta.txt",
                Duration::from_secs(10)
            ),
            "<missing>"
        );
        assert_eq!(
            guest_read(
                &real.media.fifo,
                &mut scanner,
                "/p99-base.txt",
                Duration::from_secs(10)
            ),
            "P99_BASE"
        );
        if let Some(target_b) = &target_b {
            let expected_b = if target.commit == target_b.commit {
                "P99_B"
            } else {
                "<missing>"
            };
            assert_eq!(
                guest_read(
                    &real.media.fifo,
                    &mut scanner,
                    "/p99-b.txt",
                    Duration::from_secs(10)
                ),
                expected_b
            );
        }
    }
    expect_lifecycle(expect_ok(uds_request(
        &control_socket,
        &request("p99-stop", &sandbox, OperationBody::Stop),
    )));
    shutdown.signal();
    server_thread
        .join()
        .expect("join runtime UDS server")
        .expect("runtime UDS server exits cleanly");
    assert_no_workdir_processes(&dir);
    let request_distribution = latency_distribution(&samples, |sample| sample.request_us);
    let request_p99_us = request_distribution["p99_us"].as_u64().unwrap();
    let threshold_us = std::env::var("AGENTVFS_FC_ROLLBACK_P99_ASSERT_US")
        .ok()
        .map(|value| value.parse::<u64>().expect("P99 threshold"));
    let threshold_passed = threshold_us.map_or(true, |threshold| request_p99_us < threshold);
    dir.write_json(
        "rollback-p99.json",
        &json!({
            "schema": 1,
            "result": if threshold_passed { "pass" } else { "fail" },
            "workload": {
                "mode": "fs_only_inplace",
                "transport": "runtime_uds_line_json",
                "dirty_files_per_iteration": 1,
                "target": if alternate_targets {
                    "alternate_two_published_checkpoints"
                } else {
                    "fixed_published_checkpoint_at_current_head"
                },
                "state_changing_targets": alternate_targets,
                "verification": "delta missing and target content exact after every rollback",
            },
            "sample_count": sample_count,
            "warmup_count": warmup_count,
            "percentile_method": "nearest_rank",
            "request": request_distribution,
            "backend_total": latency_distribution(&samples, |sample| sample.backend_total_us),
            "service_overhead": latency_distribution(&samples, |sample| {
                sample.request_us.saturating_sub(sample.backend_total_us)
            }),
            "drain": latency_distribution(&samples, |sample| sample.drain_us),
            "fs": latency_distribution(&samples, |sample| sample.fs_us),
            "resume": latency_distribution(&samples, |sample| sample.resume_us),
            "threshold_us": threshold_us,
            "nydusd": env.nydusd.display().to_string(),
            "firecracker": env.firecracker.display().to_string(),
            "p0": env.p0.display().to_string(),
            "samples": &samples,
        }),
    );
    dir.log(&format!(
        "rollback P99: request={request_p99_us}us samples={sample_count} warmup={warmup_count}"
    ));
    if let Some(threshold_us) = threshold_us {
        assert!(
            request_p99_us < threshold_us,
            "in-place rollback request P99 {request_p99_us}us must be below {threshold_us}us; evidence={}",
            dir.path().display()
        );
    }
}

#[derive(Clone, serde::Serialize)]
struct CheckpointLatencySample {
    iteration: u64,
    request_us: u64,
    backend_total_us: u64,
    pause_us: u64,
    prepare_fs_us: u64,
    resume_us: u64,
}

fn checkpoint_latency_distribution(
    samples: &[CheckpointLatencySample],
    select: fn(&CheckpointLatencySample) -> u64,
) -> Value {
    let mut values: Vec<u64> = samples.iter().map(select).collect();
    values.sort_unstable();
    json!({
        "min_us": values[0],
        "p50_us": nearest_rank(&values, 5_000),
        "p95_us": nearest_rank(&values, 9_500),
        "p99_us": nearest_rank(&values, 9_900),
        "p99_9_us": nearest_rank(&values, 9_990),
        "max_us": values[values.len() - 1],
    })
}

#[test]
#[ignore = "explicit real-KVM checkpoint latency benchmark"]
fn real_kvm_fs_only_checkpoint_latency_distribution() {
    if std::env::var("AGENTVFS_FC_CHECKPOINT_P99").as_deref() != Ok("1") {
        eprintln!("SKIP_CHECKPOINT_P99: set AGENTVFS_FC_CHECKPOINT_P99=1");
        return;
    }
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let sample_count = std::env::var("AGENTVFS_FC_CHECKPOINT_P99_SAMPLES")
        .ok()
        .map(|value| value.parse::<u64>().expect("sample count"))
        .unwrap_or(1_000);
    assert!(sample_count >= 100, "P99 needs at least 100 samples");
    let warmup_count = std::env::var("AGENTVFS_FC_CHECKPOINT_P99_WARMUP")
        .ok()
        .map(|value| value.parse::<u64>().expect("warmup count"))
        .unwrap_or(25);
    let dir = EvidenceDir::new("real-checkpoint-p99");
    log_real_env(&env, &dir);
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = copy_bootstrap(&env, &dir);
    let real = build_real_config(&env, &dir, "", &initrd, &bootstrap);
    assert_sockets_short(&real.sockets);
    let service = Arc::new(open_real_service(
        &real.state_dir,
        Arc::new(FirecrackerBackend::new()),
    ));
    let control_socket = dir.join("ctl.sock");
    let server = RuntimeServer::bind(
        RuntimeServerConfig::new(&control_socket, 4),
        Arc::clone(&service),
    )
    .expect("bind runtime UDS server");
    let shutdown = server.shutdown_flag();
    let server_thread = std::thread::spawn(move || server.serve());
    let sandbox = handle("sb-cp-p99", 1);
    expect_lifecycle(expect_ok(uds_request(
        &control_socket,
        &create_request("cp-create", &sandbox, &real.config),
    )));
    expect_lifecycle(expect_ok(uds_request(
        &control_socket,
        &request("cp-start", &sandbox, OperationBody::Start),
    )));
    let mut scanner = LogScanner::from_end(&real.media.guest_log);
    guest_write(
        &real.media.fifo,
        &mut scanner,
        "/cp-base.txt",
        "CP_BASE",
        Duration::from_secs(10),
    );
    expect_checkpoint(expect_ok(uds_request(
        &control_socket,
        &request("cp-ckpt-base", &sandbox, OperationBody::Checkpoint),
    )));
    let mut samples = Vec::with_capacity(sample_count as usize);
    for iteration in 0..warmup_count + sample_count {
        let expected = format!("CP_DELTA_{iteration}");
        guest_write(
            &real.media.fifo,
            &mut scanner,
            "/cp-delta.txt",
            &expected,
            Duration::from_secs(10),
        );
        let started = Instant::now();
        let checkpoint = expect_checkpoint(expect_ok(uds_request(
            &control_socket,
            &request(
                &format!("cp-ckpt-{iteration}"),
                &sandbox,
                OperationBody::Checkpoint,
            ),
        )));
        let request_us = started.elapsed().as_micros() as u64;
        checkpoint.validate(CaptureMode::FsOnly).unwrap();
        assert_eq!(checkpoint.state, SandboxState::Running);
        assert!(checkpoint.lineage_advanced);
        if iteration >= warmup_count {
            samples.push(CheckpointLatencySample {
                iteration: iteration - warmup_count,
                request_us,
                backend_total_us: checkpoint.timings.total_us,
                pause_us: checkpoint.timings.pause_us,
                prepare_fs_us: checkpoint.timings.prepare_fs_us,
                resume_us: checkpoint.timings.resume_us,
            });
        }
        assert_eq!(
            guest_read(
                &real.media.fifo,
                &mut scanner,
                "/cp-delta.txt",
                Duration::from_secs(10)
            ),
            expected
        );
    }
    expect_lifecycle(expect_ok(uds_request(
        &control_socket,
        &request("cp-stop", &sandbox, OperationBody::Stop),
    )));
    shutdown.signal();
    server_thread
        .join()
        .expect("join runtime UDS server")
        .expect("runtime UDS server exits cleanly");
    assert_no_workdir_processes(&dir);
    let request_distribution = checkpoint_latency_distribution(&samples, |sample| sample.request_us);
    let request_p99_us = request_distribution["p99_us"].as_u64().unwrap();
    let threshold_us = std::env::var("AGENTVFS_FC_CHECKPOINT_P99_ASSERT_US")
        .ok()
        .map(|value| value.parse::<u64>().expect("P99 threshold"));
    let threshold_passed = threshold_us.map_or(true, |threshold| request_p99_us < threshold);
    dir.write_json(
        "checkpoint-p99.json",
        &json!({
            "schema": 1,
            "result": if threshold_passed { "pass" } else { "fail" },
            "workload": {
                "mode": "fs_only_checkpoint",
                "transport": "runtime_uds_line_json",
                "dirty_files_per_iteration": 1,
                "target": "new_published_checkpoint_per_iteration",
                "verification": "receipt validates and guest content is exact after every checkpoint",
            },
            "sample_count": sample_count,
            "warmup_count": warmup_count,
            "percentile_method": "nearest_rank",
            "request": request_distribution,
            "backend_total": checkpoint_latency_distribution(&samples, |sample| sample.backend_total_us),
            "service_overhead": checkpoint_latency_distribution(&samples, |sample| {
                sample.request_us.saturating_sub(sample.backend_total_us)
            }),
            "pause": checkpoint_latency_distribution(&samples, |sample| sample.pause_us),
            "prepare_fs": checkpoint_latency_distribution(&samples, |sample| sample.prepare_fs_us),
            "resume": checkpoint_latency_distribution(&samples, |sample| sample.resume_us),
            "threshold_us": threshold_us,
            "nydusd": env.nydusd.display().to_string(),
            "firecracker": env.firecracker.display().to_string(),
            "p0": env.p0.display().to_string(),
            "samples": &samples,
        }),
    );
    dir.log(&format!(
        "checkpoint P99: request={request_p99_us}us samples={sample_count} warmup={warmup_count}"
    ));
    if let Some(threshold_us) = threshold_us {
        assert!(
            request_p99_us < threshold_us,
            "checkpoint request P99 {request_p99_us}us must be below {threshold_us}us; evidence={}",
            dir.path().display()
        );
    }
}

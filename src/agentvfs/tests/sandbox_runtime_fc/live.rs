use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agentvfs::commit::RuntimeCompat;
use agentvfs::hash::{hash_to_hex, Hash};
use agentvfs::memsnap::manifest_head;
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::MemStore;
use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    canonical_vmstate_path, derived_sockets_checked, FirecrackerBackend, SERVE_BACKEND_SOCKET_NAME,
    SERVE_FRONT_SOCKET_NAME,
};
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    RuntimeService, RuntimeServiceConfig, SandboxBackend,
};
use agentvfs::sandbox_runtime::{
    CaptureMode, CheckpointRef, CheckpointWatermark, OperationBody, Receipt, ResumeMode,
    RestoreReceipt, RollbackReceipt, RootProofPhase, RuntimeConfigV1, RuntimeError, SandboxState,
};
use agentvfs::sandbox_runtime_process::{
    observe_process, ProcessObservation, ProcessStateStatus,
};
use serde_json::{json, Value};

use crate::common::{
    expect_checkpoint, expect_error, expect_lifecycle, expect_ok, expect_recovery, expect_rollback,
    expect_status, guest_ping, guest_read, guest_write, handle, is_fifo, is_socket, parse_config,
    paths_for, request, serial_guard, wait_until, LogScanner,
};

const LIVE_TEST_ROOT: &str = "/mnt/disk/pando-sandbox-runtime-phase2/restore2/fc-live";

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
    let kvm_ok = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();
    if !kvm_ok {
        missing.push("/dev/kvm missing or not read/write".into());
    }
    let uffd_ok = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/userfaultfd")
        .is_ok();
    if !uffd_ok {
        missing.push("/dev/userfaultfd missing or not read/write".into());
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
        let summary = format!("SKIP_REAL_FC_LIVE: {}", missing.join("; "));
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

struct LiveDir {
    path: PathBuf,
}

impl LiveDir {
    fn new(name: &str) -> Self {
        let root = std::env::var_os("AGENTVFS_LIVE_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(LIVE_TEST_ROOT));
        let path = root.join(format!("{name}-{}", std::process::id()));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).expect("create live test dir");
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
    }
}

impl Drop for LiveDir {
    fn drop(&mut self) {
        eprintln!("live FC evidence kept at {}", self.path.display());
    }
}

fn build_initramfs(env: &RealEnv, dir: &LiveDir) -> PathBuf {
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
    initrd
}

struct LiveConfig {
    config: RuntimeConfigV1,
    media: agentvfs::sandbox_runtime::sandbox_runtime_fc::SandboxMediaPaths,
    sockets: agentvfs::sandbox_runtime::DerivedSockets,
    state_dir: PathBuf,
}

fn build_live_config(
    env: &RealEnv,
    dir: &LiveDir,
    prefix: &str,
    initrd: &Path,
    bootstrap: &Path,
    dax_window_mib: Option<u64>,
) -> LiveConfig {
    let base = dir.path();
    let sandbox_dir = base.join(format!("{prefix}sb"));
    let socket_dir = base.join(format!("{prefix}s"));
    let store = base.join(format!("{prefix}store"));
    let cache_dir = base.join(format!("{prefix}cache"));
    let mut agentvfs = json!({
        "fc_api_sock": socket_dir.join("fc.sock").to_string_lossy(),
    });
    if let Some(dax) = dax_window_mib {
        agentvfs["dax_window_mib"] = json!(dax);
    }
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
        "agentvfs": agentvfs,
        "timeouts": {
            "ready_ms": 30000,
            "quiesce_ms": 30000,
            "land_ms": 120000,
            "operation_ms": 180000,
        },
        "kill_escalation": {
            "term_grace_ms": 3000,
            "kill_grace_ms": 3000,
        },
    });
    let config = parse_config(value);
    let media = agentvfs::sandbox_runtime::sandbox_runtime_fc::sandbox_media_paths(&config);
    let sockets = derived_sockets_checked(&config).expect("derived sockets");
    let state_dir = base.join(format!("{prefix}state"));
    let _ = paths_for(&config, &state_dir.join("sb-unused"));
    LiveConfig {
        config,
        media,
        sockets,
        state_dir,
    }
}

fn open_service(state_dir: &Path, backend: Arc<FirecrackerBackend>) -> RuntimeService {
    let backend: Arc<dyn SandboxBackend> = backend;
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.to_path_buf(),
        backend,
    })
    .expect("open runtime service")
}

fn read_commit(store_path: &Path, commit: &Hash) -> agentvfs::commit::Commit {
    let store = ObjectStore::new_pack_read_only(store_path).expect("open store read-only");
    store.read_commit(commit).expect("read commit")
}

fn branch_head(store_path: &Path, branch: &str) -> Option<Hash> {
    let store = ObjectStore::new_pack_read_only(store_path).expect("open store read-only");
    store.read_ref(branch).expect("read ref")
}

fn commit_ancestors(store_path: &Path, commit: &Hash) -> BTreeSet<Hash> {
    let store = ObjectStore::new_pack_read_only(store_path).expect("open store read-only");
    let mut seen = BTreeSet::new();
    let mut stack = vec![*commit];
    while let Some(next) = stack.pop() {
        if !seen.insert(next) {
            continue;
        }
        if store.object_tag(&next).expect("tag").as_slice() == agentvfs::commit::COMMIT_TAG {
            let commit = store.read_commit(&next).expect("read commit");
            for parent in commit.parents {
                stack.push(parent);
            }
        }
    }
    seen
}

fn manifest_head_info(store: &Path, manifest: &Hash) -> agentvfs::memsnap::ManifestHead {
    let mem = MemStore::open(store).expect("open MemStore");
    manifest_head(&mem, manifest).expect("manifest head")
}

fn assert_no_workdir_processes(dir: &LiveDir) {
    let needle = dir.path().to_string_lossy().to_string();
    let leaked = wait_until(Duration::from_secs(3), || {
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
        eprintln!("leaked processes: {found:?}");
        false
    });
    assert!(leaked, "workdir processes leaked for {}", dir.path().display());
}

fn expect_restore(receipt: Receipt) -> RestoreReceipt {
    match receipt {
        Receipt::Restore(receipt) => receipt,
        other => panic!("expected restore receipt, got {other:?}"),
    }
}

fn expect_rollback_any(receipt: Receipt) -> RollbackReceipt {
    match receipt {
        Receipt::Rollback(receipt) => receipt,
        other => panic!("expected rollback receipt, got {other:?}"),
    }
}

fn checkpoint_ref(commit: Hash, manifest: Hash) -> CheckpointRef {
    CheckpointRef {
        commit,
        manifest: Some(manifest),
        generation: 1,
    }
}

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

#[test]
fn real_kvm_live_root_diff_uffd_restore_rollback_content_lease_guard_and_cleanup() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-flow");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let live = build_live_config(&env, &dir, "", &initrd, &bootstrap, None);
    assert_eq!(live.config.mem.capture, CaptureMode::LiveDeferred);
    dir.log(&format!(
        "env p0={} nydusd={} firecracker={} store={}",
        env.p0.display(),
        env.nydusd.display(),
        env.firecracker.display(),
        live.config.store.display()
    ));

    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, Arc::clone(&backend));
    // Writer lease: a second runtime service on the same state dir refuses.
    let second = RuntimeService::open(RuntimeServiceConfig {
        state_dir: live.state_dir.clone(),
        backend: Arc::new(FirecrackerBackend::new()) as Arc<dyn SandboxBackend>,
    });
    assert!(matches!(
        second,
        Err(agentvfs::sandbox_runtime_process::ProcessError::WriterLeaseHeld { .. })
    ));
    let sandbox = handle("sb-live", 1);

    let created = expect_lifecycle(expect_ok(service.handle_request(request(
        "live-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    ))));
    assert_eq!(created.state, SandboxState::Preparing);
    let started = expect_lifecycle(expect_ok(service.handle_request(request(
        "live-start",
        &sandbox,
        OperationBody::Start,
    ))));
    assert_eq!(started.state, SandboxState::Running);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fs::read_to_string(&live.media.guest_log)
                .map(|text| text.contains("FC1_GUEST_READY"))
                .unwrap_or(false)
        }),
        "guest ready marker missing: {}",
        fs::read_to_string(&live.media.guest_log).unwrap_or_default()
    );
    // Double-writer refusal while nydusd holds writer.lock.
    let writer_error = ObjectStore::new_pack(&live.config.store)
        .init_layout()
        .expect_err("second store writer must be refused");
    assert!(
        writer_error.to_string().contains("already has a live writer"),
        "unexpected writer error: {writer_error}"
    );
    dir.log("lease: second runtime and second store writer refused");

    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner, Duration::from_secs(5));
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/root-a.txt",
        "LIVE_ROOT_A",
        Duration::from_secs(10),
    );
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/shared.txt",
        "LIVE_V1",
        Duration::from_secs(10),
    );

    // --- Root checkpoint (pre+post swap-clean proofs + dirty settle) ------
    let root_receipt = expect_checkpoint(expect_ok(service.handle_request(request(
        "live-ckpt-root",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    root_receipt
        .validate(CaptureMode::LiveDeferred)
        .expect("root receipt validates");
    assert_eq!(root_receipt.state, SandboxState::CapturedLanded);
    assert_eq!(root_receipt.watermark, CheckpointWatermark::Published);
    assert!(root_receipt.lineage_advanced);
    let root_manifest = root_receipt.manifest.expect("root manifest");
    let root_depth = root_receipt.manifest_depth.expect("root depth");
    assert_eq!(root_depth, 0);
    assert_eq!(root_receipt.runtime_snapshot_ref, Some(root_manifest));
    let root_compat: RuntimeCompat = root_receipt.runtime_compat.clone().expect("root compat");
    assert_eq!(root_compat.vmm, "firecracker");
    assert!(!root_compat.vmm_version.is_empty());
    assert_eq!(root_compat.mem_bytes, 512 * 1024 * 1024);
    assert_eq!(root_compat.vcpus, 1);
    let root_commit = root_receipt.commit.expect("root commit");
    assert!(!root_receipt.tree_root.is_zero());
    assert!(root_receipt.timings.pause_us > 0);
    assert!(root_receipt.timings.prepare_fs_us > 0);
    assert!(root_receipt.timings.capture_us > 0);
    assert!(root_receipt.timings.resume_us > 0);
    assert!(root_receipt.timings.land_us > 0);
    assert!(root_receipt.timings.publish_us > 0);
    assert!(root_receipt.timings.total_us > 0);
    dir.log(&format!(
        "root checkpoint commit={} tree={} manifest={} timings={:?}",
        hash_to_hex(&root_commit),
        hash_to_hex(&root_receipt.tree_root),
        hash_to_hex(&root_manifest),
        root_receipt.timings
    ));
    let root_commit_obj = read_commit(&live.config.store, &root_commit);
    assert_eq!(root_commit_obj.tree, root_receipt.tree_root);
    assert_eq!(root_commit_obj.runtime_snapshot_ref, Some(root_manifest));
    assert_eq!(root_commit_obj.runtime_compat.as_ref(), Some(&root_compat));
    assert_eq!(root_commit_obj.parents.len(), 1);
    assert_eq!(
        read_commit(&live.config.store, &root_commit_obj.parents[0])
            .runtime_snapshot_ref,
        None
    );
    let root_head = manifest_head_info(&live.config.store, &root_manifest);
    assert_eq!(root_head.depth, 0);
    assert_eq!(root_head.parent, None);
    assert_eq!(root_head.fs_root, root_receipt.tree_root);
    assert!(canonical_vmstate_path(&live.config, &root_manifest).is_file());
    assert_eq!(branch_head(&live.config.store, "main"), Some(root_commit));
    let status = expect_status(expect_ok(service.handle_request(request(
        "live-status-root",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.capture_mode, CaptureMode::LiveDeferred);
    assert_eq!(status.last_published.as_ref().unwrap().commit, root_commit);
    assert_eq!(
        status.last_published.as_ref().unwrap().manifest,
        Some(root_manifest)
    );
    assert!(status.pending.is_none());

    // --- Parented Diff checkpoint (dirty union + prefault + sparse) -------
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/shared.txt",
        "LIVE_V2",
        Duration::from_secs(10),
    );
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/diff-b.txt",
        "LIVE_DIFF_B",
        Duration::from_secs(10),
    );
    let diff_receipt = expect_checkpoint(expect_ok(service.handle_request(request(
        "live-ckpt-diff",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    diff_receipt
        .validate(CaptureMode::LiveDeferred)
        .expect("diff receipt validates");
    assert_eq!(diff_receipt.state, SandboxState::CapturedLanded);
    assert_eq!(diff_receipt.watermark, CheckpointWatermark::Published);
    assert!(diff_receipt.lineage_advanced);
    let diff_manifest = diff_receipt.manifest.expect("diff manifest");
    assert_eq!(diff_receipt.manifest_depth, Some(1));
    assert_eq!(diff_receipt.runtime_snapshot_ref, Some(diff_manifest));
    let diff_compat = diff_receipt.runtime_compat.clone().expect("diff compat");
    assert_eq!(diff_compat, root_compat);
    let diff_commit = diff_receipt.commit.expect("diff commit");
    let diff_commit_obj = read_commit(&live.config.store, &diff_commit);
    assert_eq!(diff_commit_obj.tree, diff_receipt.tree_root);
    assert_eq!(diff_commit_obj.runtime_snapshot_ref, Some(diff_manifest));
    assert_eq!(diff_commit_obj.runtime_compat.as_ref(), Some(&diff_compat));
    assert!(commit_ancestors(&live.config.store, &diff_commit).contains(&root_commit));
    let diff_head = manifest_head_info(&live.config.store, &diff_manifest);
    assert_eq!(diff_head.depth, 1);
    assert_eq!(diff_head.parent, Some(root_manifest));
    assert_eq!(diff_head.fs_root, diff_receipt.tree_root);
    assert!(canonical_vmstate_path(&live.config, &diff_manifest).is_file());
    dir.log(&format!(
        "diff checkpoint commit={} tree={} manifest={} depth={} parent={}",
        hash_to_hex(&diff_commit),
        hash_to_hex(&diff_receipt.tree_root),
        hash_to_hex(&diff_manifest),
        diff_receipt.manifest_depth.unwrap(),
        hash_to_hex(&root_manifest)
    ));

    // --- Drained in-place rollback (running VM) to the Diff ---------------
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/shared.txt",
        "LIVE_V3",
        Duration::from_secs(10),
    );
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/pre-rb.txt",
        "LIVE_PRE_RB",
        Duration::from_secs(10),
    );
    let inplace = expect_rollback(expect_ok(service.handle_request(request(
        "live-rb-diff",
        &sandbox,
        OperationBody::Rollback {
            target: checkpoint_ref(diff_commit, diff_manifest),
            mode: ResumeMode::Inplace,
        },
    ))));
    inplace.validate().expect("inplace rollback validates");
    assert_eq!(inplace.mode, ResumeMode::Inplace);
    assert_eq!(inplace.target_commit, diff_commit);
    assert_eq!(inplace.target_manifest, Some(diff_manifest));
    assert!(inplace.timings.drain_us > 0);
    assert!(inplace.timings.fs_us > 0);
    assert!(inplace.timings.resume_us > 0);
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert!(guest_log.contains("RBDRAIN_SYNCED"));
    assert!(guest_log.contains("GO_ACK"));
    assert!(!guest_log.contains("RBDRAIN_WATCHDOG"));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "LIVE_V2"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner,
            "/diff-b.txt",
            Duration::from_secs(10)
        ),
        "LIVE_DIFF_B"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner,
            "/pre-rb.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );
    assert_eq!(branch_head(&live.config.store, "main"), Some(diff_commit));
    dir.log("in-place rollback to diff: guest rewound, branch ref moved");

    // --- Restore the root checkpoint via dual-UFFD lazy serve -------------
    let restore_root = expect_restore(expect_ok(service.handle_request(request(
        "live-restore-root",
        &sandbox,
        OperationBody::Restore {
            target: checkpoint_ref(root_commit, root_manifest),
        },
    ))));
    restore_root
        .validate()
        .expect("restore receipt validates");
    assert_eq!(restore_root.state, SandboxState::Running);
    assert_eq!(restore_root.mode, ResumeMode::Restore);
    assert_eq!(restore_root.target_commit, root_commit);
    assert_eq!(restore_root.target_manifest, Some(root_manifest));
    assert_eq!(restore_root.generation, 1);
    assert!(!restore_root.resume_token.as_str().is_empty());
    assert!(restore_root.timings.stop_us > 0);
    assert!(restore_root.timings.serve_us > 0);
    assert!(restore_root.timings.fs_us > 0);
    assert!(restore_root.timings.load_us > 0);
    assert!(restore_root.timings.total_us > 0);
    dir.log(&format!(
        "restore root: timings={:?} token={}",
        restore_root.timings,
        restore_root.resume_token.as_str()
    ));
    // Dual-UFFD handshake proof: both Firecracker and nydusd registered
    // their UFFD VMAs with the serve before snapshot load returned, FC first.
    let serve_log_path = live.config.sandbox_dir.join("serve.log");
    let serve_log = fs::read_to_string(&serve_log_path).unwrap_or_default();
    assert_eq!(
        count_occurrences(&serve_log, "firecracker handshake"),
        1,
        "serve.log missing firecracker handshake: {serve_log}"
    );
    assert_eq!(
        count_occurrences(&serve_log, "backend handshake"),
        1,
        "serve.log missing backend handshake: {serve_log}"
    );
    let fc_pos = serve_log.find("firecracker handshake").unwrap();
    let backend_pos = serve_log.find("backend handshake").unwrap();
    assert!(
        fc_pos < backend_pos,
        "firecracker handshake must precede nydusd SET_MEM_TABLE registration: {serve_log}"
    );
    assert_eq!(
        branch_head(&live.config.store, "main"),
        Some(root_commit),
        "restore must pin the exact target commit"
    );
    let nydusd_status = agentvfs::sandbox_runtime::sandbox_runtime_fc::unix_http_checked_json(
        &live.sockets.nydusd_api,
        "GET",
        "/api/v2/agentvfs/status",
        None,
        5_000,
    )
    .expect("nydusd status after restore");
    assert_eq!(nydusd_status["commit"], json!(hash_to_hex(&root_commit)));
    assert_eq!(
        nydusd_status["runtime_snapshot_ref"],
        json!(hash_to_hex(&root_manifest))
    );
    let processes = crate::common::state_processes(&live.state_dir);
    for role in ["firecracker", "nydusd", "serve"] {
        let record = crate::common::find_process(&processes, role)
            .unwrap_or_else(|| panic!("missing restored process record for {role}: {processes:?}"));
        assert_eq!(record.status, ProcessStateStatus::Running, "{role}");
        let identity = record.identity.expect("identity");
        assert!(matches!(
            observe_process(&identity).expect("observe"),
            ProcessObservation::Running { .. }
        ));
    }
    // New FC process stdout truncated guest.log; scan after restore.
    wait_until(Duration::from_secs(2), || {
        is_fifo(&live.media.fifo) && is_socket(&live.sockets.firecracker_api)
    });
    let mut scanner2 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "LIVE_V1",
        "restore root must rewind shared.txt to root content"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/root-a.txt",
            Duration::from_secs(10)
        ),
        "LIVE_ROOT_A"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/diff-b.txt",
            Duration::from_secs(10)
        ),
        "<missing>",
        "restore root must hide diff-only files"
    );
    guest_write(
        &live.media.fifo,
        &mut scanner2,
        "/post-restore.txt",
        "LIVE_POST_RESTORE",
        Duration::from_secs(10),
    );
    dir.log("restore root: lazy UFFD content exact, dual handshakes ordered");

    // --- In-place rollback after restore (process continuity) -------------
    let rb_after_restore = expect_rollback_any(expect_ok(service.handle_request(request(
        "live-rb-after-restore",
        &sandbox,
        OperationBody::Rollback {
            target: checkpoint_ref(diff_commit, diff_manifest),
            mode: ResumeMode::Inplace,
        },
    ))));
    assert_eq!(rb_after_restore.mode, ResumeMode::Inplace);
    assert_eq!(rb_after_restore.target_commit, diff_commit);
    assert!(rb_after_restore.timings.drain_us > 0);
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "LIVE_V2"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/diff-b.txt",
            Duration::from_secs(10)
        ),
        "LIVE_DIFF_B"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/post-restore.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );
    assert_eq!(branch_head(&live.config.store, "main"), Some(diff_commit));
    dir.log("in-place rollback after restore: content rewound, process continuity");

    // --- Restore the sparse Diff checkpoint (parent-chain UFFD serve) -----
    let restore_diff = expect_restore(expect_ok(service.handle_request(request(
        "live-restore-diff",
        &sandbox,
        OperationBody::Restore {
            target: checkpoint_ref(diff_commit, diff_manifest),
        },
    ))));
    restore_diff.validate().expect("diff restore validates");
    assert_eq!(restore_diff.target_commit, diff_commit);
    assert_eq!(restore_diff.target_manifest, Some(diff_manifest));
    assert!(restore_diff.timings.load_us > 0);
    let serve_log2 = fs::read_to_string(&serve_log_path).unwrap_or_default();
    assert_eq!(
        count_occurrences(&serve_log2, "firecracker handshake"),
        2,
        "second restore must register a fresh firecracker UFFD: {serve_log2}"
    );
    assert_eq!(
        count_occurrences(&serve_log2, "backend handshake"),
        2,
        "second restore must register a fresh nydusd UFFD: {serve_log2}"
    );
    let last_fc = serve_log2.rfind("firecracker handshake").unwrap();
    let last_backend = serve_log2.rfind("backend handshake").unwrap();
    assert!(last_fc < last_backend);
    assert_eq!(branch_head(&live.config.store, "main"), Some(diff_commit));
    let mut scanner3 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner3, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner3,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "LIVE_V2"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner3,
            "/diff-b.txt",
            Duration::from_secs(10)
        ),
        "LIVE_DIFF_B"
    );
    guest_write(
        &live.media.fifo,
        &mut scanner3,
        "/after-diff-restore.txt",
        "LIVE_DIFF_RESTORE",
        Duration::from_secs(10),
    );
    dir.log("restore sparse diff: parent-chain UFFD content exact");

    // --- rollback mode=restore to the root checkpoint ---------------------
    let restore_via_rollback = expect_rollback_any(expect_ok(service.handle_request(request(
        "live-rollback-restore-root",
        &sandbox,
        OperationBody::Rollback {
            target: checkpoint_ref(root_commit, root_manifest),
            mode: ResumeMode::Restore,
        },
    ))));
    assert_eq!(restore_via_rollback.mode, ResumeMode::Restore);
    assert_eq!(restore_via_rollback.target_commit, root_commit);
    assert_eq!(restore_via_rollback.target_manifest, Some(root_manifest));
    assert!(restore_via_rollback.timings.load_us > 0);
    let mut scanner4 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner4, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner4,
            "/shared.txt",
            Duration::from_secs(10)
        ),
        "LIVE_V1"
    );
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner4,
            "/diff-b.txt",
            Duration::from_secs(10)
        ),
        "<missing>"
    );
    dir.log("rollback mode=restore root: content exact");

    // --- Stop: reap all processes, sockets, FIFO, writer lock -------------
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "live-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_no_workdir_processes(&dir);
    let (serve_front, serve_back) = (
        live.config.socket_dir.join(SERVE_FRONT_SOCKET_NAME),
        live.config.socket_dir.join(SERVE_BACKEND_SOCKET_NAME),
    );
    for path in [
        &live.sockets.vhost,
        &live.sockets.nydusd_api,
        &live.sockets.firecracker_api,
        &serve_front,
        &serve_back,
    ] {
        assert!(!path.exists(), "socket {} leaked after stop", path.display());
    }
    assert!(!live.media.fifo.exists(), "fifo leaked after stop");
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    let status_after_stop = expect_status(expect_ok(service.handle_request(request(
        "live-status-stopped",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_after_stop.state, SandboxState::Stopped);
    dir.log("stop: processes reaped, sockets/fifo removed, writer.lock free");

    // --- Restart recovery: CAS truth wins, lease re-acquired --------------
    drop(service);
    let backend2 = Arc::new(FirecrackerBackend::new());
    let service2 = open_service(&live.state_dir, backend2);
    let report = expect_recovery(expect_ok(service2.handle_request(request(
        "live-recover",
        &sandbox,
        OperationBody::Recover,
    ))));
    assert_eq!(report.committed_truth, agentvfs::sandbox_runtime::TruthAuthority::Cas);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
    assert_eq!(report.head, Some(root_commit));
    assert_eq!(
        report.pending,
        agentvfs::sandbox_runtime::PendingRecoveryOutcome::None
    );
    assert!(report.checkpoints.iter().any(|cp| {
        cp.commit == root_commit && cp.manifest == Some(root_manifest)
    }));
    dir.log("recover: CAS truth reconciled after stop/restart");
}


fn scan_kill_fc_when_capture_child(store_needle: String, fc_pid: u32, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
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
            if binary != "memsnap" {
                continue;
            }
            let has_store = args.iter().any(|arg| arg.contains(&store_needle));
            let has_live = args.iter().any(|arg| arg == "--live");
            let has_defer = args.iter().any(|arg| arg == "--defer-land");
            if has_store && has_live && has_defer {
                // SAFETY: plain kill to the Firecracker child the runtime spawned.
                let _ = pid;
                unsafe {
                    libc::kill(fc_pid as libc::pid_t, libc::SIGKILL);
                }
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn real_kvm_live_root_guard_kill_during_capture_discards_capture_and_cleans_up() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-guard");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let live = build_live_config(&env, &dir, "", &initrd, &bootstrap, None);
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, Arc::clone(&backend));
    let sandbox = handle("sb-guard", 1);
    expect_ok(service.handle_request(request(
        "guard-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("guard-start", &sandbox, OperationBody::Start)));
    assert!(wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&live.media.guest_log)
            .map(|text| text.contains("FC1_GUEST_READY"))
            .unwrap_or(false)
    }));
    let processes = crate::common::state_processes(&live.state_dir);
    let fc_identity = crate::common::find_process(&processes, "firecracker")
        .expect("firecracker process record")
        .identity
        .expect("identity");
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/guard.txt",
        "GUARD_CONTENT",
        Duration::from_secs(10),
    );
    let store_needle = live.config.store.to_string_lossy().to_string();
    let fc_pid = fc_identity.pid;
    let killer = std::thread::spawn(move || {
        // Killing FC once the deferred split child exists guarantees the
        // pre-capture proof already passed and the post-capture identity
        // proof fails closed.
        scan_kill_fc_when_capture_child(store_needle, fc_pid, Duration::from_secs(10))
    });
    let error = expect_error(service.handle_request(request(
        "guard-ckpt",
        &sandbox,
        OperationBody::Checkpoint,
    )));
    assert!(killer.join().expect("killer thread"), "capture child not observed");
    assert!(
        matches!(
            error,
            RuntimeError::SwapProofUnavailable {
                phase: RootProofPhase::PostCapture,
                ..
            }
        ),
        "expected post-capture proof rejection, got {error:?}"
    );
    assert!(matches!(
        observe_process(&fc_identity).expect("observe fc"),
        ProcessObservation::Gone
            | ProcessObservation::Zombie { .. }
            | ProcessObservation::PidReused { .. }
    ));
    let status = expect_status(expect_ok(service.handle_request(request(
        "guard-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    assert!(status.pending.is_none());
    assert!(status.last_published.is_none());
    // No root manifest/commit was published: no ancestor carries a runtime
    // snapshot ref or compat.
    if let Some(head) = branch_head(&live.config.store, "main") {
        let store = ObjectStore::new_pack_read_only(&live.config.store).expect("store");
        for ancestor in commit_ancestors(&live.config.store, &head) {
            if store.object_tag(&ancestor).expect("tag").as_slice()
                == agentvfs::commit::COMMIT_TAG
            {
                let commit = read_commit(&live.config.store, &ancestor);
                assert!(
                    commit.runtime_snapshot_ref.is_none(),
                    "failed root capture must not publish a root manifest"
                );
                assert!(commit.runtime_compat.is_none());
            }
        }
    }
    for entry in fs::read_dir(&live.config.sandbox_dir).expect("read sandbox dir") {
        let entry = entry.expect("entry");
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.starts_with("vmstate-"),
            "discarded capture leaked canonical vmstate {name}"
        );
    }
    // Stop cleans the surviving nydusd and all files without touching CAS.
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "guard-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_no_workdir_processes(&dir);
    let (serve_front, serve_back) = (
        live.config.socket_dir.join(SERVE_FRONT_SOCKET_NAME),
        live.config.socket_dir.join(SERVE_BACKEND_SOCKET_NAME),
    );
    for path in [
        &live.sockets.vhost,
        &live.sockets.nydusd_api,
        &live.sockets.firecracker_api,
        &serve_front,
        &serve_back,
    ] {
        assert!(!path.exists(), "socket {} leaked after stop", path.display());
    }
    assert!(!live.media.fifo.exists());
    assert!(wait_until(Duration::from_secs(3), || {
        let writer = ObjectStore::new_pack(&live.config.store);
        writer.init_layout().is_ok()
    }));
    dir.log("post-proof kill: capture discarded, no root manifest, cleanup complete");
}

#[test]
fn real_kvm_live_restore_abort_before_stop_keeps_running_and_cleanup() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-abort");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let live = build_live_config(&env, &dir, "", &initrd, &bootstrap, None);
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, Arc::clone(&backend));
    let sandbox = handle("sb-abort", 1);
    expect_ok(service.handle_request(request(
        "abort-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("abort-start", &sandbox, OperationBody::Start)));
    assert!(wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&live.media.guest_log)
            .map(|text| text.contains("FC1_GUEST_READY"))
            .unwrap_or(false)
    }));
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/keep.txt",
        "KEEP_V1",
        Duration::from_secs(10),
    );
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "abort-ckpt",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let target = checkpoint_ref(root_commit, root_manifest);
    // Remove the canonical vmstate: restore aborts in pre-stop validation.
    let vmstate = canonical_vmstate_path(&live.config, &root_manifest);
    let backup = vmstate.with_extension("bin.bak");
    fs::rename(&vmstate, &backup).expect("hide vmstate");
    let error = expect_error(service.handle_request(request(
        "abort-restore",
        &sandbox,
        OperationBody::Restore {
            target: target.clone(),
        },
    )));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }), "{error:?}");
    // Old generation keeps running; abort keeps published truth and state.
    let status = expect_status(expect_ok(service.handle_request(request(
        "abort-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.as_ref().unwrap().commit, root_commit);
    assert_eq!(branch_head(&live.config.store, "main"), Some(root_commit));
    guest_ping(&live.media.fifo, &mut scanner, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner,
            "/keep.txt",
            Duration::from_secs(10)
        ),
        "KEEP_V1"
    );
    fs::rename(&backup, &vmstate).expect("restore vmstate");
    let restored = expect_restore(expect_ok(service.handle_request(request(
        "abort-restore-ok",
        &sandbox,
        OperationBody::Restore { target },
    ))));
    assert_eq!(restored.target_commit, root_commit);
    let mut scanner2 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/keep.txt",
            Duration::from_secs(10)
        ),
        "KEEP_V1"
    );
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "abort-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_no_workdir_processes(&dir);
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    dir.log("restore abort pre-stop keeps running generation; retry restores; cleanup ok");
}

#[test]
fn real_kvm_live_typed_dax_fc_api_sock_boot_and_checkpoint() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-dax");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let live = build_live_config(&env, &dir, "", &initrd, &bootstrap, Some(64));
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, Arc::clone(&backend));
    let sandbox = handle("sb-dax", 1);
    expect_ok(service.handle_request(request(
        "dax-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("dax-start", &sandbox, OperationBody::Start)));
    assert!(wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&live.media.guest_log)
            .map(|text| text.contains("FC1_GUEST_READY"))
            .unwrap_or(false)
    }));
    // Typed DAX/fc_api_sock flowed into the rendered nydusd config.
    let on_disk: Value =
        serde_json::from_slice(&fs::read(&live.media.nydusd_config).expect("read config"))
            .expect("parse config");
    assert_eq!(on_disk["agentvfs"]["dax"], json!(true));
    assert_eq!(
        on_disk["agentvfs"]["fc_api_sock"],
        json!(live.sockets.firecracker_api.to_string_lossy())
    );
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner, Duration::from_secs(10));
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/dax.txt",
        "DAX_V1",
        Duration::from_secs(10),
    );
    let receipt = expect_checkpoint(expect_ok(service.handle_request(request(
        "dax-ckpt",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    receipt.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(receipt.manifest_depth, Some(0));
    assert_eq!(receipt.state, SandboxState::CapturedLanded);
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "dax-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_no_workdir_processes(&dir);
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    dir.log("typed DAX + fc_api_sock: live root checkpoint ok");
}

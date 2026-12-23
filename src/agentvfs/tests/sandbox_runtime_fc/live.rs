use std::collections::{BTreeMap, BTreeSet};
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
    CaptureMode, CheckpointRef, CheckpointWatermark, FetchState, OperationBody, OperationId,
    PendingCheckpointRecord, PendingManifestShape, PendingQuiesce, PendingQuiesceKind,
    PendingRecoveryOutcome, PendingState, Receipt, RestoreReceipt, ResumeMode, RollbackReceipt,
    RootProofPhase, RuntimeConfigV1, RuntimeError, SandboxState,
};
use agentvfs::sandbox_runtime_process::{
    observe_process, ProcessObservation, ProcessStateRecord, ProcessStateStatus, ProcessStateStore,
};
use serde_json::{json, Value};

use crate::common::{
    expect_checkpoint, expect_error, expect_lifecycle, expect_ok, expect_recovery, expect_rollback,
    expect_status, guest_ping, guest_ram_get, guest_ram_set, guest_read, guest_send, guest_write,
    handle, is_fifo, is_socket, parse_config, paths_for, request, serial_guard, wait_until,
    LogScanner,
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

pub(crate) struct LiveDir {
    path: PathBuf,
}

impl LiveDir {
    pub(crate) fn new(name: &str) -> Self {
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

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn join(&self, name: &str) -> PathBuf {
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

struct LiveConfigOptions<'a> {
    kernel_image: &'a Path,
    blobs_dir: &'a Path,
    firecracker_binary: Option<&'a Path>,
    boot_args: Option<&'a str>,
    vcpu_count: u32,
    mem_size_mib: u64,
    ready_ms: u64,
    quiesce_ms: u64,
    land_ms: u64,
    operation_ms: u64,
}

fn build_live_config(
    env: &RealEnv,
    dir: &LiveDir,
    prefix: &str,
    initrd: &Path,
    bootstrap: &Path,
    dax_window_mib: Option<u64>,
) -> LiveConfig {
    let kernel = env.p0.join("vmlinuz");
    let blobs = env.p0.join("blobs");
    build_live_config_with(
        env,
        dir,
        prefix,
        initrd,
        bootstrap,
        dax_window_mib,
        &LiveConfigOptions {
            kernel_image: &kernel,
            blobs_dir: &blobs,
            firecracker_binary: None,
            boot_args: None,
            vcpu_count: 1,
            mem_size_mib: 512,
            ready_ms: 30_000,
            quiesce_ms: 30_000,
            land_ms: 120_000,
            operation_ms: 180_000,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn build_live_config_with(
    env: &RealEnv,
    dir: &LiveDir,
    prefix: &str,
    initrd: &Path,
    bootstrap: &Path,
    dax_window_mib: Option<u64>,
    options: &LiveConfigOptions<'_>,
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
    let fc_binary = options.firecracker_binary.unwrap_or(&env.firecracker);
    let mut firecracker = json!({
        "binary": fc_binary.to_string_lossy(),
        "kernel_image": options.kernel_image.to_string_lossy(),
        "initrd": initrd.to_string_lossy(),
        "vcpu_count": options.vcpu_count,
        "mem_size_mib": options.mem_size_mib,
    });
    if let Some(boot_args) = options.boot_args {
        firecracker["boot_args"] = json!(boot_args);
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
            "blobs_dir": options.blobs_dir.to_string_lossy(),
            "cache_dir": cache_dir.to_string_lossy(),
        },
        "vmm": "firecracker",
        "firecracker": firecracker,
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
            "ready_ms": options.ready_ms,
            "quiesce_ms": options.quiesce_ms,
            "land_ms": options.land_ms,
            "operation_ms": options.operation_ms,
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

    guest_ram_set(
        &live.media.fifo,
        &mut scanner,
        "ROOT_RAM",
        "ROOT_RAM_ONLY_V1",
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
    assert!(root_receipt.timings.quiesce_us > 0);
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
    assert!(wait_until(Duration::from_secs(3), || {
        crate::common::state_processes(&live.state_dir)
            .iter()
            .any(|record| {
                record.key == "seed_serve" && record.status == ProcessStateStatus::Running
            })
    }));
    let root_seed_identity = crate::common::state_processes(&live.state_dir)
        .into_iter()
        .find(|record| record.key == "seed_serve")
        .and_then(|record| record.identity)
        .expect("root seed identity");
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
    guest_ram_set(
        &live.media.fifo,
        &mut scanner,
        "DIFF_RAM",
        "DIFF_RAM_ONLY_V2",
        Duration::from_secs(10),
    );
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
    assert!(diff_receipt.timings.quiesce_us > 0);
    assert!(diff_receipt.timings.prefault_us > 0);
    assert!(diff_receipt.timings.dirty_fetch_us > 0);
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
    assert!(wait_until(Duration::from_secs(3), || {
        let records = crate::common::state_processes(&live.state_dir);
        let seeds: Vec<_> = records
            .iter()
            .filter(|record| record.key == "seed_serve")
            .collect();
        seeds.len() == 1
            && seeds[0].status == ProcessStateStatus::Running
            && seeds[0].identity != Some(root_seed_identity)
            && !matches!(
                observe_process(&root_seed_identity),
                Ok(ProcessObservation::Running { .. })
            )
    }));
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
    assert!(
        wait_until(Duration::from_secs(3), || {
            crate::common::state_processes(&live.state_dir)
                .iter()
                .any(|record| {
                    record.key == "seed_serve" && record.status == ProcessStateStatus::Running
                })
        }),
        "prewarmed seed serve identity did not become ready"
    );
    expect_status(expect_ok(service.handle_request(request(
        "live-status-after-seed-prewarm",
        &sandbox,
        OperationBody::Status,
    ))));
    assert!(
        crate::common::state_processes(&live.state_dir)
            .iter()
            .any(|record| {
                record.key == "seed_serve" && record.status == ProcessStateStatus::Running
            }),
        "service status must preserve the ready seed serve identity"
    );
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
    assert_eq!(
        guest_ram_get(
            &live.media.fifo,
            &mut scanner2,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "ROOT_RAM_ONLY_V1",
        "restore root must rewind the RAM-only marker"
    );
    assert_eq!(
        guest_ram_get(
            &live.media.fifo,
            &mut scanner2,
            "DIFF_RAM",
            Duration::from_secs(10)
        ),
        "",
        "pre-diff RAM marker must not exist at the root checkpoint"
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
    assert_eq!(
        guest_ram_get(
            &live.media.fifo,
            &mut scanner3,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "ROOT_RAM_ONLY_V1"
    );
    assert_eq!(
        guest_ram_get(
            &live.media.fifo,
            &mut scanner3,
            "DIFF_RAM",
            Duration::from_secs(10)
        ),
        "DIFF_RAM_ONLY_V2",
        "restore sparse diff must recover the RAM-only diff marker"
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
    assert_eq!(
        guest_ram_get(
            &live.media.fifo,
            &mut scanner4,
            "ROOT_RAM",
            Duration::from_secs(10)
        ),
        "ROOT_RAM_ONLY_V1"
    );
    assert_eq!(
        guest_ram_get(
            &live.media.fifo,
            &mut scanner4,
            "DIFF_RAM",
            Duration::from_secs(10)
        ),
        ""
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
    // Malformed quiesce sidecar fails closed before the destructive stop.
    let sidecar = live
        .config
        .sandbox_dir
        .join(format!("vmstate-{}.quiesce.json", hash_to_hex(&root_manifest)));
    let sidecar_backup = sidecar.with_extension("json.bak");
    fs::rename(&sidecar, &sidecar_backup).expect("hide quiesce sidecar");
    fs::write(&sidecar, b"{\"version\":1,\"kind\":\"bogus\",\"seq\":1}")
        .expect("write malformed sidecar");
    let error = expect_error(service.handle_request(request(
        "abort-restore-sidecar",
        &sandbox,
        OperationBody::Restore {
            target: target.clone(),
        },
    )));
    assert!(
        matches!(&error, RuntimeError::InvalidRequest { reason } if reason.contains("quiesce sidecar")),
        "{error:?}"
    );
    let status = expect_status(expect_ok(service.handle_request(request(
        "abort-status-sidecar",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(branch_head(&live.config.store, "main"), Some(root_commit));
    guest_ping(&live.media.fifo, &mut scanner, Duration::from_secs(10));
    fs::remove_file(&sidecar).expect("remove malformed sidecar");
    fs::rename(&sidecar_backup, &sidecar).expect("restore sidecar");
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

const FC_PROXY_SCRIPT: &str = r#"#!/usr/bin/env python3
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
    if len(parts) < 2:
        return None
    mode = parts[0]
    if mode not in ("drop_resume", "fail_resume"):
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
            handle.write(f"{mode} {count - 1}\n")
    return mode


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
    if method == b"PATCH" and path == b"/vm" and b'"Paused"' in body:
        log("PATCH Paused")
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
    if mode == "drop_resume":
        log("PATCH Resumed drop")
        return
    if method == b"PATCH" and path == b"/vm" and b'"Resumed"' in body:
        log("PATCH Resumed")
    client.sendall(response)


def main():
    api, real_sock = sys.argv[1], sys.argv[2]
    deadline = time.time() + 30.0
    ready = False
    while time.time() < deadline:
        if os.path.exists(real_sock):
            probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                probe.connect(real_sock)
                probe.close()
                ready = True
                break
            except OSError:
                probe.close()
        time.sleep(0.01)
    if not ready:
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

const FC_WRAPPER_SCRIPT: &str = r#"#!/usr/bin/env python3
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

pub(crate) fn write_fc_proxy(dir: &LiveDir, real_fc: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let proxy_script = dir.join("fc-proxy.py");
    let wrapper = dir.join("fc-wrapper.py");
    let fault = dir.join("fc-proxy-fault");
    let log = dir.join("fc-proxy.log");
    let quote = |path: &Path| {
        serde_json::to_string(path.to_string_lossy().as_ref()).expect("quote proxy path")
    };
    let proxy_content = FC_PROXY_SCRIPT
        .replace("__FAULT__", &quote(&fault))
        .replace("__LOG__", &quote(&log));
    fs::write(&proxy_script, proxy_content).expect("write fc proxy");
    fs::set_permissions(&proxy_script, fs::Permissions::from_mode(0o755)).expect("chmod fc proxy");
    let wrapper_content = FC_WRAPPER_SCRIPT
        .replace("__REAL__", &quote(real_fc))
        .replace("__PROXY__", &quote(&proxy_script));
    fs::write(&wrapper, wrapper_content).expect("write fc wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod fc wrapper");
    (wrapper, fault, log)
}

pub(crate) fn set_fc_resume_fault(fault: &Path, mode: &str, count: u32) {
    fs::write(fault, format!("{mode} {count}\n")).expect("write fc resume fault");
}

fn proxy_patch_events(log: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(log) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| line.split_once(' ').map(|(_, event)| event.to_string()))
        .filter(|event| event.starts_with("PATCH "))
        .collect()
}

pub(crate) fn wait_proxy_ready(log: &Path) -> bool {
    wait_until(Duration::from_secs(10), || {
        fs::read_to_string(log)
            .map(|text| text.contains("PROXY READY"))
            .unwrap_or(false)
    })
}

fn assert_no_proxy_processes(dir: &LiveDir) {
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
            if args.iter().any(|arg| arg.contains(&needle))
                && args.iter().any(|arg| {
                    arg.contains("fc-proxy") || arg.contains("fc-wrapper")
                })
            {
                found.push(format!("{pid}:{}", args.join(" ")));
            }
        }
        found.is_empty()
    });
    assert!(
        leaked,
        "fc proxy/wrapper process leaked for {}",
        dir.path().display()
    );
}

fn persisted_pending_record(state_dir: &Path) -> Value {
    let files: Vec<PathBuf> = fs::read_dir(state_dir)
        .expect("read state dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join("process-state.json").is_file())
        .collect();
    assert_eq!(files.len(), 1, "expected one sandbox state slot: {files:?}");
    let process_state = files[0].join("process-state.json");
    let value: Value =
        serde_json::from_slice(&fs::read(&process_state).expect("read process state"))
            .expect("parse process state");
    value["cache"]["pending"].clone()
}

fn simple_live_sandbox(
    env: &RealEnv,
    dir: &LiveDir,
    prefix: &str,
    firecracker_binary: Option<&Path>,
) -> LiveConfig {
    let initrd = build_initramfs(env, dir);
    let boot_name = format!("{prefix}boot.rafs");
    let bootstrap = dir.join(&boot_name);
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let kernel = env.p0.join("vmlinuz");
    let blobs = env.p0.join("blobs");
    build_live_config_with(
        env,
        dir,
        prefix,
        &initrd,
        &bootstrap,
        None,
        &LiveConfigOptions {
            kernel_image: &kernel,
            blobs_dir: &blobs,
            firecracker_binary,
            boot_args: None,
            vcpu_count: 1,
            mem_size_mib: 512,
            ready_ms: 30_000,
            quiesce_ms: 30_000,
            land_ms: 120_000,
            operation_ms: 180_000,
        },
    )
}

fn wait_guest_ready(live: &LiveConfig) {
    assert!(
        wait_until(Duration::from_secs(10), || {
            fs::read_to_string(&live.media.guest_log)
                .map(|text| text.contains("FC1_GUEST_READY"))
                .unwrap_or(false)
        }),
        "guest ready marker missing: {}",
        fs::read_to_string(&live.media.guest_log).unwrap_or_default()
    );
}

fn build_p162_reset_fixture(dir: &LiveDir) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let fixture = Path::new("/mnt/disk/agentstate/fc-fixture");
    let src_root = fixture.join("p162__mem").join("rootfs");
    let kernel = fixture.join("vmlinuz");
    let initrd = fixture.join("irfs.cpio.gz");
    let nydus_image = std::env::var_os("NYDUS_IMAGE")
        .or_else(|| std::env::var_os("NYDUS_IMAGE_BIN"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from("/mnt/disk/pando-sandbox-runtime-phase0/final0/tools/nydus-image")
        });
    for path in [&src_root, &kernel, &initrd, &nydus_image] {
        assert!(path.exists(), "p162 fixture input missing: {}", path.display());
    }
    assert!(
        executable_file(&nydus_image),
        "nydus-image not executable: {}",
        nydus_image.display()
    );
    let rootfs = dir.join("p162-rootfs");
    if rootfs.exists() {
        fs::remove_dir_all(&rootfs).expect("clean p162 rootfs");
    }
    let copied = Command::new("cp")
        .arg("-a")
        .arg(&src_root)
        .arg(&rootfs)
        .status()
        .expect("copy p162 rootfs");
    assert!(copied.success(), "cp -a p162 rootfs failed");
    let guest_init = rootfs.join("opt/agentstate/guest-init.sh");
    let text = fs::read_to_string(&guest_init).expect("read p162 guest-init");
    if !text.contains("FC1_GUEST_READY") {
        let updated = text.replacen(
            "echo ASRUN_BOOT\n",
            "echo ASRUN_BOOT\necho FC1_GUEST_READY\n",
            1,
        );
        assert_ne!(updated, text, "p162 guest-init missing echo ASRUN_BOOT");
        fs::write(&guest_init, updated).expect("write p162 guest-init");
    }
    let bootstrap = dir.join("p162-boot.rafs");
    let blobs = dir.join("p162-blobs");
    let _ = fs::remove_file(&bootstrap);
    if blobs.exists() {
        fs::remove_dir_all(&blobs).expect("clean p162 blobs");
    }
    fs::create_dir_all(&blobs).expect("create p162 blobs");
    let output = Command::new(&nydus_image)
        .arg("create")
        .arg("-t")
        .arg("dir-rafs")
        .arg("-B")
        .arg(&bootstrap)
        .arg("-D")
        .arg(&blobs)
        .arg(&rootfs)
        .output()
        .expect("run nydus-image create");
    assert!(
        output.status.success(),
        "nydus-image create failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = fs::remove_dir_all(&rootfs);
    (bootstrap, blobs, kernel, initrd)
}

struct EventScanner {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
}

impl EventScanner {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            pending: Vec::new(),
        }
    }

    fn reset_to_end(&mut self) {
        self.offset = fs::metadata(&self.path).map(|meta| meta.len()).unwrap_or(0);
        self.pending.clear();
    }

    fn poll(&mut self) -> Vec<String> {
        let bytes = fs::read(&self.path).unwrap_or_default();
        if (bytes.len() as u64) < self.offset {
            self.offset = 0;
            self.pending.clear();
        }
        let start = self.offset as usize;
        if start < bytes.len() {
            self.pending.extend_from_slice(&bytes[start..]);
            self.offset = bytes.len() as u64;
        }
        let mut lines = Vec::new();
        while let Some(position) = self.pending.iter().position(|&byte| byte == b'\n') {
            let mut line: Vec<u8> = self.pending.drain(..=position).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            lines.push(String::from_utf8_lossy(&line).trim().to_string());
        }
        lines
    }
}

fn parse_atverb_event(line: &str) -> Option<(u64, String, Value)> {
    let rest = line.strip_prefix("ATVERB ")?;
    let (seq_text, rest) = rest.split_once(' ')?;
    let seq = seq_text.parse::<u64>().ok()?;
    let (verb, payload) = rest.split_once(' ')?;
    let value: Value = serde_json::from_str(payload).ok()?;
    Some((seq, verb.to_string(), value))
}

#[test]
fn real_kvm_p162_reset_replay_restore_open_inode_dev_null_and_python() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-p162-reset");
    let (bootstrap, blobs, kernel, initrd) = build_p162_reset_fixture(&dir);
    let live = build_live_config_with(
        &env,
        &dir,
        "",
        &initrd,
        &bootstrap,
        None,
        &LiveConfigOptions {
            kernel_image: &kernel,
            blobs_dir: &blobs,
            firecracker_binary: None,
            boot_args: Some(
                "console=ttyS0 reboot=k panic=1 pci=off asshape=reset asprefault=0",
            ),
            vcpu_count: 2,
            mem_size_mib: 1024,
            ready_ms: 60_000,
            quiesce_ms: 60_000,
            land_ms: 180_000,
            operation_ms: 300_000,
        },
    );
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, backend);
    let sandbox = handle("sb-p162-reset", 1);
    expect_ok(service.handle_request(request(
        "p162-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("p162-start", &sandbox, OperationBody::Start)));
    assert!(
        wait_until(Duration::from_secs(20), || {
            fs::read_to_string(&live.media.guest_log)
                .map(|text| text.contains("FC1_GUEST_READY"))
                .unwrap_or(false)
        }),
        "p162 guest ready marker missing: {}",
        fs::read_to_string(&live.media.guest_log).unwrap_or_default()
    );
    dir.log(&format!(
        "p162 reset replay start: kernel={} initrd={} bootstrap={} store={}",
        kernel.display(),
        initrd.display(),
        bootstrap.display(),
        live.config.store.display()
    ));

    #[derive(Clone)]
    struct CkptInfo {
        commit: Hash,
        manifest: Hash,
        seq: u64,
        depth: u32,
    }
    let mut ckpts: BTreeMap<String, CkptInfo> = BTreeMap::new();
    let mut label_order = Vec::new();
    let mut restore_n = 0u64;
    let mut scanner = EventScanner::new(live.media.guest_log.clone());
    let observed_path = dir.join("guest-harness.log");
    let mut observed = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&observed_path)
        .expect("create observed log");
    let mut held_ok = 0usize;
    let mut held_bad = 0usize;
    let mut coverage_failures: Vec<String> = Vec::new();
    let mut coverage_ok = 0usize;
    let mut ticker_verify_ok = 0usize;
    let mut mem_pattern = false;
    let mut mem_dirty = false;
    let mut mem_read = false;
    let mut mem_done = false;
    let mut asrun_done_rc0 = false;
    let mut fatal: Option<String> = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(240);
    loop {
        for line in scanner.poll() {
            let _ = writeln!(observed, "{line}");
            let _ = observed.flush();
            if line.contains("ASRUN_FATAL") {
                fatal = Some(line.clone());
            }
            if line.starts_with("probe atomicity-verify ") {
                if line.contains("held=ok fresh_ok=True") {
                    held_ok += 1;
                } else {
                    held_bad += 1;
                }
            }
            if let Some(rest) = line.strip_prefix("COVERAGE-PROBE ") {
                match serde_json::from_str::<Value>(rest) {
                    Ok(value) => {
                        if value.get("ok") == Some(&json!(true)) {
                            coverage_ok += 1;
                            if value.get("name") == Some(&json!("ticker-verify")) {
                                ticker_verify_ok += 1;
                            }
                        } else {
                            coverage_failures.push(line.clone());
                        }
                    }
                    Err(_) => coverage_failures.push(format!("malformed: {line}")),
                }
            }
            if line.starts_with("MEM_PATTERN ") {
                mem_pattern = true;
            }
            if line.starts_with("MEM_DIRTY ") {
                mem_dirty = true;
            }
            if line.starts_with("MEM_READ ") {
                mem_read = true;
            }
            if line.trim() == "MEM_DONE" {
                mem_done = true;
            }
            if line.contains("ASRUN_DONE rc=0") {
                asrun_done_rc0 = true;
            }
            if let Some((seq, verb, payload)) = parse_atverb_event(&line) {
                match verb.as_str() {
                    "checkpoint" => {
                        let label = payload["label"]
                            .as_str()
                            .expect("checkpoint label")
                            .to_string();
                        let op_id = format!("p162-ckpt-{label}-{seq}");
                        let receipt = expect_checkpoint(expect_ok(service.handle_request(
                            request(&op_id, &sandbox, OperationBody::Checkpoint),
                        )));
                        receipt
                            .validate(CaptureMode::LiveDeferred)
                            .expect("p162 checkpoint receipt validates");
                        assert_eq!(receipt.state, SandboxState::CapturedLanded);
                        assert_eq!(receipt.watermark, CheckpointWatermark::Published);
                        assert!(receipt.lineage_advanced);
                        let manifest = receipt.manifest.expect("manifest");
                        let commit = receipt.commit.expect("commit");
                        let depth = receipt.manifest_depth.expect("depth");
                        assert_eq!(receipt.runtime_snapshot_ref, Some(manifest));
                        assert_eq!(depth, ckpts.len() as u32);
                        let tm = &receipt.timings;
                        assert!(
                            tm.quiesce_us > 0
                                && tm.pause_us > 0
                                && tm.prepare_fs_us > 0
                                && tm.capture_us > 0
                                && tm.resume_us > 0
                                && tm.land_us > 0
                                && tm.publish_us > 0
                                && tm.total_us > 0,
                            "p162 checkpoint timings missing: {tm:?}"
                        );
                        let sidecar = live.config.sandbox_dir.join(format!(
                            "vmstate-{}.quiesce.json",
                            hash_to_hex(&manifest)
                        ));
                        let sidecar_value: Value =
                            serde_json::from_slice(&fs::read(&sidecar).expect("read sidecar"))
                                .expect("parse sidecar");
                        assert_eq!(sidecar_value["version"], json!(1));
                        assert_eq!(sidecar_value["kind"], json!("parked_go"));
                        assert_eq!(sidecar_value["seq"], json!(seq));
                        dir.log(&format!(
                            "p162 checkpoint {label} seq={seq} depth={depth} commit={} manifest={} timings={tm:?}",
                            hash_to_hex(&commit),
                            hash_to_hex(&manifest)
                        ));
                        ckpts.insert(
                            label.clone(),
                            CkptInfo {
                                commit,
                                manifest,
                                seq,
                                depth,
                            },
                        );
                        label_order.push(label);
                        guest_send(&live.media.fifo, &format!("GO {seq} -"));
                    }
                    "rollback" => {
                        let label = payload["label"]
                            .as_str()
                            .expect("rollback label")
                            .to_string();
                        let resume_step = payload["resume_step"].as_u64();
                        let info = ckpts
                            .get(&label)
                            .unwrap_or_else(|| panic!("rollback {label} without checkpoint"))
                            .clone();
                        restore_n += 1;
                        let op_id = format!("p162-restore-{label}-{seq}-{restore_n}");
                        let restored = expect_restore(expect_ok(service.handle_request(
                            request(
                                &op_id,
                                &sandbox,
                                OperationBody::Restore {
                                    target: checkpoint_ref(info.commit, info.manifest),
                                },
                            ),
                        )));
                        restored.validate().expect("p162 restore receipt validates");
                        assert_eq!(restored.state, SandboxState::Running);
                        assert_eq!(restored.target_commit, info.commit);
                        assert_eq!(restored.target_manifest, Some(info.manifest));
                        let tm = &restored.timings;
                        assert!(
                            tm.stop_us > 0
                                && tm.serve_us > 0
                                && tm.fs_us > 0
                                && tm.load_us > 0
                                && tm.resume_us > 0
                                && tm.total_us > 0,
                            "p162 restore timings missing: {tm:?}"
                        );
                        dir.log(&format!(
                            "p162 restore {label} depth={} seq={seq} restore_n={restore_n} timings={tm:?}",
                            info.depth
                        ));
                        scanner.reset_to_end();
                        let resume = resume_step
                            .map(|step| step.to_string())
                            .unwrap_or_else(|| "-".to_string());
                        guest_send(
                            &live.media.fifo,
                            &format!(
                                "GO {} {} lin:restore{restore_n}",
                                info.seq, resume
                            ),
                        );
                    }
                    other => panic!("unexpected p162 ATVERB verb {other}: {line}"),
                }
            }
        }
        if fatal.is_some() || asrun_done_rc0 {
            break;
        }
        if fs::read_to_string(&live.media.guest_log)
            .map(|text| text.contains("ASRUN_DONE rc=") && !text.contains("ASRUN_DONE rc=0"))
            .unwrap_or(false)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "p162 reset replay timed out; guest log tail:\n{}",
            read_tail_text(&live.media.guest_log, 8192)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(fatal.is_none(), "p162 guest reported ASRUN_FATAL: {fatal:?}");
    assert!(
        asrun_done_rc0,
        "p162 guest did not finish with ASRUN_DONE rc=0: {}",
        read_tail_text(&observed_path, 8192)
    );
    assert_eq!(label_order, vec!["c1", "c2", "c3"]);
    assert_eq!(restore_n, 3);
    assert_eq!(held_ok, 3, "atomicity-verify held=ok fresh_ok=True count");
    assert_eq!(held_bad, 0, "atomicity-verify failures observed");
    assert!(
        coverage_failures.is_empty(),
        "coverage probes failed: {coverage_failures:?}"
    );
    assert!(coverage_ok >= 24, "coverage probe count {coverage_ok}");
    assert!(ticker_verify_ok >= 6, "ticker-verify count {ticker_verify_ok}");
    assert!(mem_pattern && mem_dirty && mem_read && mem_done);
    assert_eq!(branch_head(&live.config.store, "main"), Some(ckpts["c3"].commit));
    dir.log(&format!(
        "p162 reset replay complete: held_ok={held_ok} coverage_ok={coverage_ok} ticker_verify={ticker_verify_ok} restores={restore_n} observed={}",
        observed_path.display()
    ));

    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "p162-stop",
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
        assert!(!path.exists(), "socket leaked after p162 stop: {}", path.display());
    }
    assert!(!live.media.fifo.exists(), "fifo leaked after p162 stop");
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
}

fn read_tail_text(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(max_bytes);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn write_fresh_persisted_state(
    state_dir: &Path,
    config: &RuntimeConfigV1,
    sandbox: &agentvfs::sandbox_runtime::SandboxHandle,
    state: &str,
    pending: &PendingCheckpointRecord,
) {
    let digest = blake3::hash(sandbox.sandbox_id.as_str().as_bytes()).to_hex();
    let slot_dir = state_dir.join(format!(
        "sb-{}-{}",
        &digest.as_str()[..24],
        sandbox.generation
    ));
    fs::create_dir_all(&slot_dir).expect("create fresh slot dir");
    let cache = json!({
        "format": 1,
        "handle": sandbox,
        "state": state,
        "config": config,
        "last_published": null,
        "cached_head": null,
        "cached_receipt": null,
        "pending": pending,
        "boundaries_blocked": false,
        "memory_base": null,
    });
    let record = ProcessStateRecord::new(sandbox.sandbox_id.as_str())
        .with_generation(sandbox.generation)
        .with_cache(cache);
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write fresh persisted state");
}

#[test]
fn real_kvm_fresh_backend_same_id_land_retry_after_restart() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-fresh-land");
    let initrd = build_initramfs(&env, &dir);
    let bootstrap = dir.join("boot.rafs");
    fs::copy(env.p0.join("boot.rafs"), &bootstrap).expect("copy boot.rafs");
    let live = build_live_config(&env, &dir, "", &initrd, &bootstrap, None);
    let backend1 = Arc::new(FirecrackerBackend::new());
    let service1 = open_service(&live.state_dir, backend1);
    let sandbox = handle("sb-fresh-land", 1);
    expect_ok(service1.handle_request(request(
        "fresh-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service1.handle_request(request("fresh-start", &sandbox, OperationBody::Start)));
    assert!(wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&live.media.guest_log)
            .map(|text| text.contains("FC1_GUEST_READY"))
            .unwrap_or(false)
    }));
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/fresh.txt",
        "FRESH_LAND_V1",
        Duration::from_secs(10),
    );
    let root = expect_checkpoint(expect_ok(service1.handle_request(request(
        "fresh-root",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    root.validate(CaptureMode::LiveDeferred).unwrap();
    let root_commit = root.commit.expect("root commit");
    let root_manifest = root.manifest.expect("root manifest");
    let root_tree = root.tree_root;
    let root_compat = root.runtime_compat.clone().expect("root compat");
    let root_obj = read_commit(&live.config.store, &root_commit);
    assert_eq!(root_obj.parents.len(), 1);
    let old = root_obj.parents[0];
    assert!(canonical_vmstate_path(&live.config, &root_manifest).is_file());
    let head = manifest_head_info(&live.config.store, &root_manifest);
    let tail_hash = head.tail_hash;

    let stopped = expect_lifecycle(expect_ok(service1.handle_request(request(
        "fresh-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    drop(service1);
    assert_no_workdir_processes(&dir);

    let pending_record = |op_id: &str,
                          manifest: Hash,
                          tail: Hash,
                          state: PendingState| -> PendingCheckpointRecord {
        PendingCheckpointRecord {
            operation_id: OperationId::new(op_id).expect("operation id"),
            is_root: true,
            tree: root_tree,
            expected_old: Some(old),
            manifest,
            manifest_depth: 0,
            shape: PendingManifestShape::RootDense,
            mem_size: 512 * 1024 * 1024,
            tail_hash: tail,
            vmstate: canonical_vmstate_path(&live.config, &manifest),
            store: live.config.store.clone(),
            dirty_parent: None,
            dirty_fetch: FetchState::Issued,
            state,
            vm_paused: state == PendingState::Captured,
            resumed_at_ns: Some(1),
            blocked_subsequent_boundaries: false,
            capture_retained: false,
            quiesce: Some(PendingQuiesce {
                kind: PendingQuiesceKind::Drain,
                seq: 700_000_001,
            }),
            vm_resumed: state != PendingState::Captured,
            guest_released: state != PendingState::Captured,
            detail: None,
        }
    };
    let rewind_to_old = || {
        assert!(
            wait_until(Duration::from_secs(5), || {
                ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
            }),
            "writer lock not free before ref rewind"
        );
        let writer = ObjectStore::new_pack(&live.config.store);
        writer.init_layout().expect("open store writer");
        writer.write_ref("main", &old).expect("rewind branch ref");
        assert_eq!(branch_head(&live.config.store, "main"), Some(old));
    };

    // --- Variant A: persisted Stopped + landed pending -------------------
    rewind_to_old();
    let state_a = dir.join("fresh-state-a");
    let pending_a = pending_record(
        "fresh-land-a",
        root_manifest,
        tail_hash,
        PendingState::Landed,
    );
    write_fresh_persisted_state(&state_a, &live.config, &sandbox, "stopped", &pending_a);
    let backend_a = Arc::new(FirecrackerBackend::new());
    let service_a = open_service(&state_a, backend_a);
    let status_a = expect_status(expect_ok(service_a.handle_request(request(
        "fresh-a-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_a.state, SandboxState::Stopped);
    let pending_status_a = status_a.pending.expect("pending survives");
    assert_eq!(pending_status_a.operation_id.as_str(), "fresh-land-a");
    let artifact_a = pending_status_a.captured.expect("artifact");
    let land_a = expect_checkpoint(expect_ok(service_a.handle_request(request(
        "fresh-land-a",
        &sandbox,
        OperationBody::Land {
            artifact: artifact_a,
        },
    ))));
    land_a.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(land_a.state, SandboxState::CapturedLanded);
    assert_eq!(land_a.watermark, CheckpointWatermark::Published);
    let commit_a = land_a.commit.expect("landed commit");
    assert_eq!(land_a.tree_root, root_tree);
    assert_eq!(land_a.manifest, Some(root_manifest));
    assert_eq!(land_a.manifest_depth, Some(0));
    let commit_a_obj = read_commit(&live.config.store, &commit_a);
    assert_eq!(commit_a_obj.tree, root_tree);
    assert_eq!(commit_a_obj.parents, vec![old]);
    assert_eq!(commit_a_obj.runtime_snapshot_ref, Some(root_manifest));
    assert_eq!(commit_a_obj.runtime_compat, Some(root_compat.clone()));
    assert_eq!(branch_head(&live.config.store, "main"), Some(commit_a));
    let status_a = expect_status(expect_ok(service_a.handle_request(request(
        "fresh-a-status-after",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_a.state, SandboxState::Stopped);
    assert!(status_a.pending.is_none());
    assert_eq!(status_a.last_published.unwrap().commit, commit_a);
    assert_no_workdir_processes(&dir);
    assert!(wait_until(Duration::from_secs(5), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    drop(service_a);

    // --- Variant B: captured_pending -> open Failed -> Recover Retryable -
    rewind_to_old();
    let state_b = dir.join("fresh-state-b");
    let pending_b = pending_record(
        "fresh-land-b",
        root_manifest,
        tail_hash,
        PendingState::Landed,
    );
    write_fresh_persisted_state(
        &state_b,
        &live.config,
        &sandbox,
        "captured_pending",
        &pending_b,
    );
    let backend_b = Arc::new(FirecrackerBackend::new());
    let service_b = open_service(&state_b, backend_b);
    let status_b = expect_status(expect_ok(service_b.handle_request(request(
        "fresh-b-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_b.state, SandboxState::Failed);
    assert_eq!(status_b.pending.unwrap().state, PendingState::Landed);
    let report_b = expect_recovery(expect_ok(service_b.handle_request(request(
        "fresh-b-recover",
        &sandbox,
        OperationBody::Recover,
    ))));
    assert!(matches!(
        report_b.pending,
        PendingRecoveryOutcome::Retryable { ref operation_id, .. }
            if operation_id.as_str() == "fresh-land-b"
    ));
    let status_b = expect_status(expect_ok(service_b.handle_request(request(
        "fresh-b-status-recovered",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_b.state, SandboxState::Stopped);
    let pending_b = status_b.pending.expect("retryable pending");
    assert_eq!(pending_b.state, PendingState::Uncertain);
    let artifact_b = pending_b.captured.expect("artifact");
    let land_b = expect_checkpoint(expect_ok(service_b.handle_request(request(
        "fresh-land-b",
        &sandbox,
        OperationBody::Land {
            artifact: artifact_b,
        },
    ))));
    land_b.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(land_b.state, SandboxState::CapturedLanded);
    let commit_b = land_b.commit.expect("landed commit");
    let commit_b_obj = read_commit(&live.config.store, &commit_b);
    assert_eq!(commit_b_obj.parents, vec![old]);
    assert_eq!(commit_b_obj.tree, root_tree);
    assert_eq!(commit_b_obj.runtime_snapshot_ref, Some(root_manifest));
    assert_eq!(commit_b_obj.runtime_compat, Some(root_compat));
    assert_eq!(branch_head(&live.config.store, "main"), Some(commit_b));
    let status_b = expect_status(expect_ok(service_b.handle_request(request(
        "fresh-b-status-after",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_b.state, SandboxState::Stopped);
    assert!(status_b.pending.is_none());
    assert_eq!(status_b.last_published.unwrap().commit, commit_b);
    assert_no_workdir_processes(&dir);
    assert!(wait_until(Duration::from_secs(5), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    drop(service_b);

    // --- Variant C: unlanded lost manifest fails without publishing ------
    rewind_to_old();
    let state_c = dir.join("fresh-state-c");
    let absent_manifest = Hash([0x7a; 32]);
    assert_ne!(absent_manifest, root_manifest);
    let pending_c = pending_record(
        "fresh-land-c",
        absent_manifest,
        Hash([0x5c; 32]),
        PendingState::Captured,
    );
    write_fresh_persisted_state(
        &state_c,
        &live.config,
        &sandbox,
        "captured_pending",
        &pending_c,
    );
    let backend_c = Arc::new(FirecrackerBackend::new());
    let service_c = open_service(&state_c, backend_c);
    let status_c = expect_status(expect_ok(service_c.handle_request(request(
        "fresh-c-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_c.state, SandboxState::Failed);
    let report_c = expect_recovery(expect_ok(service_c.handle_request(request(
        "fresh-c-recover",
        &sandbox,
        OperationBody::Recover,
    ))));
    assert_eq!(
        report_c.pending,
        PendingRecoveryOutcome::StopRestoreOrNewSafeRoot {
            reason: agentvfs::sandbox_runtime::PendingLossReason::MissingArtifact,
        }
    );
    let status_c = expect_status(expect_ok(service_c.handle_request(request(
        "fresh-c-status-recovered",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status_c.state, SandboxState::Stopped);
    let pending_c = status_c.pending.expect("pending kept as Lost");
    assert_eq!(pending_c.operation_id.as_str(), "fresh-land-c");
    assert_eq!(pending_c.state, PendingState::Lost);
    let artifact_c = pending_c.captured.expect("artifact metadata retained");
    let error_c = expect_error(service_c.handle_request(request(
        "fresh-land-c",
        &sandbox,
        OperationBody::Land {
            artifact: artifact_c,
        },
    )));
    assert!(matches!(error_c, RuntimeError::InvalidState { .. }), "{error_c:?}");
    assert_eq!(branch_head(&live.config.store, "main"), Some(old));
    assert_no_workdir_processes(&dir);
    assert!(wait_until(Duration::from_secs(5), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    dir.log("fresh backend restart Land retry variants A/B/C complete");
}

#[test]
fn real_kvm_live_resume_fault_same_id_land_root_and_diff() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-resume-fault");
    let (proxy, fault, proxy_log) = write_fc_proxy(&dir, &env.firecracker);
    let live = simple_live_sandbox(&env, &dir, "", Some(&proxy));
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, backend);
    let sandbox = handle("sb-resume-fault", 1);
    expect_ok(service.handle_request(request(
        "resume-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("resume-start", &sandbox, OperationBody::Start)));
    wait_guest_ready(&live);
    assert!(wait_proxy_ready(&proxy_log), "fc proxy did not start");
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/root.txt",
        "RESUME_ROOT_V1",
        Duration::from_secs(10),
    );

    // --- Root checkpoint: normal resume response is dropped --------------
    set_fc_resume_fault(&fault, "drop_resume", 1);
    let error = expect_error(service.handle_request(request(
        "root-drop",
        &sandbox,
        OperationBody::Checkpoint,
    )));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-resume"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "root-drop-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(
        status.state,
        SandboxState::CapturedPending,
        "paused/drain-blocked generation must not report Running"
    );
    let pending = status.pending.expect("root pending retained");
    assert_eq!(pending.operation_id.as_str(), "root-drop");
    assert_eq!(pending.state, PendingState::Captured);
    let root_artifact = pending.captured.expect("root artifact");
    let record = persisted_pending_record(&live.state_dir);
    assert_eq!(record["vm_paused"], json!(true));
    assert_eq!(record["vm_resumed"], json!(false));
    assert_eq!(record["guest_released"], json!(false));
    assert_eq!(record["quiesce"]["kind"], json!("drain"));
    assert_eq!(record["quiesce"]["seq"], json!(700_000_001));
    assert_eq!(
        proxy_patch_events(&proxy_log),
        vec!["PATCH Paused", "PATCH Resumed drop"]
    );
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert!(guest_log.contains("RBDRAIN_SYNCED seq=700000001"), "{guest_log}");
    assert!(!guest_log.contains("GO_ACK seq=700000001"), "{guest_log}");

    // Same-id Land retries the checked resume fence, releases GO, lands, publishes.
    let root_land = expect_checkpoint(expect_ok(service.handle_request(request(
        "root-drop",
        &sandbox,
        OperationBody::Land {
            artifact: root_artifact,
        },
    ))));
    root_land.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(root_land.state, SandboxState::CapturedLanded);
    assert_eq!(root_land.manifest_depth, Some(0));
    let root_commit = root_land.commit.expect("root commit");
    assert_eq!(
        proxy_patch_events(&proxy_log),
        vec!["PATCH Paused", "PATCH Resumed drop", "PATCH Resumed"]
    );
    let status = expect_status(expect_ok(service.handle_request(request(
        "root-drop-status-landed",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.unwrap().commit, root_commit);
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 1);
    assert!(!guest_log.contains("RBDRAIN_WATCHDOG"), "{guest_log}");
    let mut scanner2 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/root.txt",
            Duration::from_secs(10)
        ),
        "RESUME_ROOT_V1"
    );

    // --- Diff checkpoint: normal resume returns HTTP 500 ------------------
    guest_write(
        &live.media.fifo,
        &mut scanner2,
        "/diff.txt",
        "RESUME_DIFF_V1",
        Duration::from_secs(10),
    );
    set_fc_resume_fault(&fault, "fail_resume", 1);
    let error = expect_error(service.handle_request(request(
        "diff-fail",
        &sandbox,
        OperationBody::Checkpoint,
    )));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-resume"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "diff-fail-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(
        status.state,
        SandboxState::CapturedPending,
        "paused diff generation must not report Running"
    );
    let pending = status.pending.expect("diff pending retained");
    assert_eq!(pending.operation_id.as_str(), "diff-fail");
    assert_eq!(pending.state, PendingState::Captured);
    let diff_artifact = pending.captured.expect("diff artifact");
    let record = persisted_pending_record(&live.state_dir);
    assert_eq!(record["manifest_depth"], json!(1));
    assert_eq!(record["vm_paused"], json!(true));
    assert_eq!(record["vm_resumed"], json!(false));
    assert_eq!(record["guest_released"], json!(false));
    assert_eq!(
        proxy_patch_events(&proxy_log),
        vec![
            "PATCH Paused",
            "PATCH Resumed drop",
            "PATCH Resumed",
            "PATCH Paused",
            "PATCH Resumed fail"
        ]
    );
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(count_occurrences(&guest_log, "RBDRAIN_SYNCED seq=700000001"), 2);
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 1);

    let diff_land = expect_checkpoint(expect_ok(service.handle_request(request(
        "diff-fail",
        &sandbox,
        OperationBody::Land {
            artifact: diff_artifact,
        },
    ))));
    diff_land.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(diff_land.state, SandboxState::CapturedLanded);
    assert_eq!(diff_land.manifest_depth, Some(1));
    let diff_commit = diff_land.commit.expect("diff commit");
    assert_eq!(
        proxy_patch_events(&proxy_log),
        vec![
            "PATCH Paused",
            "PATCH Resumed drop",
            "PATCH Resumed",
            "PATCH Paused",
            "PATCH Resumed fail",
            "PATCH Resumed"
        ]
    );
    let status = expect_status(expect_ok(service.handle_request(request(
        "diff-fail-status-landed",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.unwrap().commit, diff_commit);
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 2);
    assert!(!guest_log.contains("RBDRAIN_WATCHDOG"), "{guest_log}");
    let mut scanner3 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner3, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner3,
            "/diff.txt",
            Duration::from_secs(10)
        ),
        "RESUME_DIFF_V1"
    );
    dir.log("resume drop/HTTP-failure root+diff retried via same-id Land; PATCH/GO ordering ok");

    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "resume-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    let _ = fs::remove_file(live.sockets.firecracker_api.with_file_name("fc.sock.real"));
    assert_no_workdir_processes(&dir);
    assert_no_proxy_processes(&dir);
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
}

#[test]
fn real_kvm_live_resume_fence_failure_tears_down_without_running() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-fence-teardown");
    let (proxy, fault, proxy_log) = write_fc_proxy(&dir, &env.firecracker);
    let live = simple_live_sandbox(&env, &dir, "", Some(&proxy));
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, backend);
    let sandbox = handle("sb-fence-teardown", 1);
    expect_ok(service.handle_request(request(
        "fence-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("fence-start", &sandbox, OperationBody::Start)));
    wait_guest_ready(&live);
    assert!(wait_proxy_ready(&proxy_log), "fc proxy did not start");
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/fence.txt",
        "FENCE_V1",
        Duration::from_secs(10),
    );
    // Both the checkpoint resume and the Land retry resume fail with HTTP 500.
    set_fc_resume_fault(&fault, "fail_resume", 2);
    let error = expect_error(service.handle_request(request(
        "fence-fail",
        &sandbox,
        OperationBody::Checkpoint,
    )));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-resume"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "fence-fail-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    let pending = status.pending.expect("pending retained");
    assert_eq!(pending.operation_id.as_str(), "fence-fail");
    let artifact = pending.captured.expect("artifact");

    let error = expect_error(service.handle_request(request(
        "fence-fail",
        &sandbox,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    )));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-resume-fence"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "fence-fail-status-after",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_ne!(
        status.state,
        SandboxState::Running,
        "ambiguous resume fence failure must not report Running"
    );
    assert_eq!(status.state, SandboxState::Failed);
    let pending = status.pending.expect("pending kept conservative");
    assert_eq!(pending.state, PendingState::Captured);
    let record = persisted_pending_record(&live.state_dir);
    assert_eq!(record["vm_paused"], json!(true));
    assert_eq!(record["vm_resumed"], json!(false));
    assert_eq!(record["guest_released"], json!(false));
    assert_eq!(
        proxy_patch_events(&proxy_log),
        vec![
            "PATCH Paused",
            "PATCH Resumed fail",
            "PATCH Resumed fail"
        ]
    );
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert!(guest_log.contains("RBDRAIN_SYNCED seq=700000001"), "{guest_log}");
    assert!(!guest_log.contains("GO_ACK seq=700000001"), "{guest_log}");
    let _ = fs::remove_file(live.sockets.firecracker_api.with_file_name("fc.sock.real"));
    assert_no_workdir_processes(&dir);
    assert_no_proxy_processes(&dir);
    for path in [
        &live.sockets.vhost,
        &live.sockets.nydusd_api,
        &live.sockets.firecracker_api,
    ] {
        assert!(!path.exists(), "socket leaked after fence teardown: {}", path.display());
    }
    assert!(!live.media.fifo.exists());
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    let killed = expect_lifecycle(expect_ok(service.handle_request(request(
        "fence-kill",
        &sandbox,
        OperationBody::Kill,
    ))));
    assert_eq!(killed.state, SandboxState::Stopped);
    dir.log("resume fence ambiguity tore down generation and never reported Running");
}

#[test]
fn real_kvm_live_go_failure_same_id_land_and_fence_teardown() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-go-failure");
    let live = simple_live_sandbox(&env, &dir, "", None);
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, backend);
    let sandbox = handle("sb-go-failure", 1);
    expect_ok(service.handle_request(request(
        "go-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("go-start", &sandbox, OperationBody::Start)));
    wait_guest_ready(&live);
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_send(&live.media.fifo, "DRAIN_REJECT_GO 1");
    assert!(scanner
        .wait_for_prefix("DRAIN_REJECT_GO_ACK 1", Duration::from_secs(5))
        .is_some());
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/go-root.txt",
        "GO_ROOT_V1",
        Duration::from_secs(10),
    );

    // --- Root: GO is rejected once, same-id Land retries GO and succeeds --
    let error = expect_error(service.handle_request(request(
        "go-fail",
        &sandbox,
        OperationBody::Checkpoint,
    )));
    match &error {
        RuntimeError::GuestQuiesceFailed { detail } => {
            assert!(detail.contains("rejected GO"), "{detail}");
        }
        other => panic!("expected GuestQuiesceFailed, got {other:?}"),
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "go-fail-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    let pending = status.pending.expect("go pending retained");
    assert_eq!(pending.operation_id.as_str(), "go-fail");
    let artifact = pending.captured.expect("artifact");
    let record = persisted_pending_record(&live.state_dir);
    assert_eq!(record["vm_paused"], json!(true));
    assert_eq!(record["vm_resumed"], json!(true));
    assert_eq!(record["guest_released"], json!(false));
    assert_eq!(record["quiesce"]["kind"], json!("drain"));
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(count_occurrences(&guest_log, "GO_BAD seq=700000001"), 1);
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 0);

    let land = expect_checkpoint(expect_ok(service.handle_request(request(
        "go-fail",
        &sandbox,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    ))));
    land.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(land.state, SandboxState::CapturedLanded);
    assert_eq!(land.manifest_depth, Some(0));
    let status = expect_status(expect_ok(service.handle_request(request(
        "go-fail-status-landed",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 1);
    let mut scanner2 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/go-root.txt",
            Duration::from_secs(10)
        ),
        "GO_ROOT_V1"
    );

    // --- Diff: GO is rejected twice -> Land fence ambiguity tears down ----
    guest_send(&live.media.fifo, "DRAIN_REJECT_GO 2");
    assert!(scanner2
        .wait_for_prefix("DRAIN_REJECT_GO_ACK 2", Duration::from_secs(5))
        .is_some());
    guest_write(
        &live.media.fifo,
        &mut scanner2,
        "/go-diff.txt",
        "GO_DIFF_V1",
        Duration::from_secs(10),
    );
    let error = expect_error(service.handle_request(request(
        "go-diff-fail",
        &sandbox,
        OperationBody::Checkpoint,
    )));
    match &error {
        RuntimeError::GuestQuiesceFailed { detail } => {
            assert!(detail.contains("rejected GO"), "{detail}");
        }
        other => panic!("expected GuestQuiesceFailed, got {other:?}"),
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "go-diff-status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    let pending = status.pending.expect("diff pending retained");
    assert_eq!(pending.operation_id.as_str(), "go-diff-fail");
    let artifact = pending.captured.expect("diff artifact");
    assert_eq!(artifact.manifest_depth, 1);
    let record = persisted_pending_record(&live.state_dir);
    assert_eq!(record["manifest_depth"], json!(1));
    assert_eq!(record["vm_paused"], json!(true));
    assert_eq!(record["vm_resumed"], json!(true));
    assert_eq!(record["guest_released"], json!(false));
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(count_occurrences(&guest_log, "GO_BAD seq=700000001"), 2);
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 1);

    let error = expect_error(service.handle_request(request(
        "go-diff-fail",
        &sandbox,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    )));
    match &error {
        RuntimeError::GuestQuiesceFailed { detail } => {
            assert!(detail.contains("rejected GO"), "{detail}");
        }
        other => panic!("expected GuestQuiesceFailed, got {other:?}"),
    }
    let status = expect_status(expect_ok(service.handle_request(request(
        "go-diff-status-after",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_ne!(
        status.state,
        SandboxState::Running,
        "ambiguous GO fence failure must not report Running"
    );
    assert_eq!(status.state, SandboxState::Failed);
    let pending = status.pending.expect("pending kept conservative");
    assert_eq!(pending.state, PendingState::Captured);
    let record = persisted_pending_record(&live.state_dir);
    assert_eq!(record["vm_paused"], json!(true));
    assert_eq!(record["vm_resumed"], json!(true));
    assert_eq!(record["guest_released"], json!(false));
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(count_occurrences(&guest_log, "GO_BAD seq=700000001"), 3);
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 1);
    assert_no_workdir_processes(&dir);
    for path in [
        &live.sockets.vhost,
        &live.sockets.nydusd_api,
        &live.sockets.firecracker_api,
    ] {
        assert!(!path.exists(), "socket leaked after GO fence teardown: {}", path.display());
    }
    assert!(!live.media.fifo.exists());
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
    let killed = expect_lifecycle(expect_ok(service.handle_request(request(
        "go-diff-kill",
        &sandbox,
        OperationBody::Kill,
    ))));
    assert_eq!(killed.state, SandboxState::Stopped);
    dir.log("GO failure same-id Land root retry and diff fence teardown verified");
}

#[test]
fn real_kvm_live_parked_boundary_freshness_and_release_immediate_checkpoint() {
    let _guard = serial_guard();
    let Some(env) = real_env() else {
        return;
    };
    let dir = LiveDir::new("live-parked-freshness");
    let live = simple_live_sandbox(&env, &dir, "", None);
    let backend = Arc::new(FirecrackerBackend::new());
    let service = open_service(&live.state_dir, backend);
    let sandbox = handle("sb-parked-freshness", 1);
    expect_ok(service.handle_request(request(
        "park-create",
        &sandbox,
        OperationBody::Create {
            config: Box::new(live.config.clone()),
        },
    )));
    expect_ok(service.handle_request(request("park-start", &sandbox, OperationBody::Start)));
    wait_guest_ready(&live);
    let mut scanner = LogScanner::from_end(&live.media.guest_log);
    guest_write(
        &live.media.fifo,
        &mut scanner,
        "/park.txt",
        "PARK_V1",
        Duration::from_secs(10),
    );

    // First fresh parked ATVERB boundary (seq 41).
    guest_send(&live.media.fifo, "PARK 41");
    assert!(
        scanner
            .wait_for_prefix("ATVERB 41 checkpoint", Duration::from_secs(10))
            .is_some(),
        "guest did not print ATVERB 41"
    );
    let park1 = expect_checkpoint(expect_ok(service.handle_request(request(
        "park-1",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(park1.state, SandboxState::CapturedLanded);
    let park1_manifest = park1.manifest.expect("park1 manifest");
    let park1_sidecar = live
        .config
        .sandbox_dir
        .join(format!("vmstate-{}.quiesce.json", hash_to_hex(&park1_manifest)));
    let sidecar: Value =
        serde_json::from_slice(&fs::read(&park1_sidecar).expect("park1 sidecar"))
            .expect("parse park1 sidecar");
    assert_eq!(sidecar["kind"], json!("parked_go"));
    assert_eq!(sidecar["seq"], json!(41));
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert!(
        !guest_log.contains("RBDRAIN_SYNCED seq=700000001"),
        "parked boundary must not send DRAIN: {guest_log}"
    );
    guest_send(&live.media.fifo, "GO 41 -");

    // A second fresh ATVERB at a new offset is also accepted from the same VM.
    guest_send(&live.media.fifo, "PARK 42");
    assert!(
        scanner
            .wait_for_prefix("ATVERB 42 checkpoint", Duration::from_secs(10))
            .is_some(),
        "guest did not print ATVERB 42"
    );
    let park2 = expect_checkpoint(expect_ok(service.handle_request(request(
        "park-2",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(park2.state, SandboxState::CapturedLanded);
    assert_eq!(park2.manifest_depth, Some(1));
    let park2_manifest = park2.manifest.expect("park2 manifest");
    let park2_sidecar = live
        .config
        .sandbox_dir
        .join(format!("vmstate-{}.quiesce.json", hash_to_hex(&park2_manifest)));
    let sidecar: Value =
        serde_json::from_slice(&fs::read(&park2_sidecar).expect("park2 sidecar"))
            .expect("parse park2 sidecar");
    assert_eq!(sidecar["kind"], json!("parked_go"));
    assert_eq!(sidecar["seq"], json!(42));
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert!(
        !guest_log.contains("RBDRAIN_SYNCED seq=700000001"),
        "second fresh parked boundary must not send DRAIN: {guest_log}"
    );

    // Release seq 42 and immediately request another checkpoint without any
    // new guest boundary: the consumed ATVERB must not be reused; quiesce
    // must run the DRAIN/GO protocol.
    guest_send(&live.media.fifo, "GO 42 -");
    let stale_check = expect_checkpoint(expect_ok(service.handle_request(request(
        "stale-check",
        &sandbox,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(stale_check.state, SandboxState::CapturedLanded);
    assert_eq!(stale_check.manifest_depth, Some(2));
    let stale_manifest = stale_check.manifest.expect("stale-check manifest");
    let stale_sidecar = live
        .config
        .sandbox_dir
        .join(format!("vmstate-{}.quiesce.json", hash_to_hex(&stale_manifest)));
    let sidecar: Value =
        serde_json::from_slice(&fs::read(&stale_sidecar).expect("stale sidecar"))
            .expect("parse stale sidecar");
    assert_eq!(sidecar["kind"], json!("drain"));
    assert_eq!(sidecar["seq"], json!(700_000_001));
    let guest_log = fs::read_to_string(&live.media.guest_log).unwrap_or_default();
    assert_eq!(
        count_occurrences(&guest_log, "RBDRAIN_SYNCED seq=700000001"),
        1,
        "immediate checkpoint after release must run DRAIN quiesce: {guest_log}"
    );
    assert_eq!(count_occurrences(&guest_log, "GO_ACK seq=700000001"), 1);
    let mut scanner2 = LogScanner::from_end(&live.media.guest_log);
    guest_ping(&live.media.fifo, &mut scanner2, Duration::from_secs(10));
    assert_eq!(
        guest_read(
            &live.media.fifo,
            &mut scanner2,
            "/park.txt",
            Duration::from_secs(10)
        ),
        "PARK_V1"
    );
    dir.log("parked ATVERB freshness: fresh boundaries accepted, released boundary not reused, DRAIN ran");

    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "park-stop",
        &sandbox,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_no_workdir_processes(&dir);
    assert!(wait_until(Duration::from_secs(3), || {
        ObjectStore::new_pack(&live.config.store).init_layout().is_ok()
    }));
}

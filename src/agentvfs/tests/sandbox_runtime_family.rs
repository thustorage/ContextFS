//! Phase 3 fork-family boundary tests: typed family planning, owned memsnap
//! family serve lifecycle, real dual-UFFD multi-child handshakes, per-child
//! failure/disconnect isolation, early child death, startup failures and
//! no process/fd/socket leaks.
//!
//! All work dirs/sockets live under the short `/mnt/disk/p3t/family3` root
//! (`AGENTVFS_FAMILY_WORK_ROOT` override); run logs/evidence stay under
//! `/mnt/disk/pando-sandbox-runtime-phase3/family3`.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::RawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agentvfs::commit::{Commit, RuntimeCompat};
use agentvfs::hash::{hash_to_hex, Hash};
use agentvfs::memserve_fc::{send_handshake, RegionMapping};
use agentvfs::memsnap::{
    encode_manifest, encode_sparse_manifest, zero_chunk_hash, BlockManifest, Manifest, SparseBlock,
    SparseManifest, SparseRun, MANIFEST_VERSION_BITMAP, MANIFEST_VERSION_FC,
    MANIFEST_VERSION_FC_SPARSE, PAGE_SIZE,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::MemStore;
use agentvfs::sandbox_runtime::sandbox_runtime_fc::MEMSERVE_SOCK_ENV;
use agentvfs::sandbox_runtime::{
    CaptureMode, CheckpointRef, FetchState, ForkReceipt, OperationContext, OperationId,
    PendingCapture, PendingState, ResumeToken, RuntimeError, SandboxHandle, SandboxId,
    SandboxState,
};
use agentvfs::sandbox_runtime_family::{
    plan_fork_family, read_bounded_family_log_tail, validate_landed_fork_checkpoint,
    validate_landed_fork_checkpoint_layered, ChildSocketPair, FamilyServeConfig,
    ForkCheckpointProof, ForkChildOutcome, ForkFamilyPlan, ForkFamilyRequest, ForkTemplate,
    LandedForkCheckpoint, MemsnapFamilyServe, MAX_FAMILY_SERVE_LOG_TAIL_BYTES,
    MAX_FORK_FAMILY_CHILDREN, MAX_FORK_FAMILY_GENERATION,
};
use agentvfs::sandbox_runtime_process::{observe_process, ProcessObservation, StopPolicy};

const PAGE: usize = 4096;
const DEFAULT_WORK_ROOT: &str = "/mnt/disk/p3t/family3/w";

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn serial_guard() -> MutexGuard<'static, ()> {
    TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn work_root() -> PathBuf {
    match std::env::var_os("AGENTVFS_FAMILY_WORK_ROOT") {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from(DEFAULT_WORK_ROOT),
    }
}

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let root = work_root();
        fs::create_dir_all(&root).expect("create work root");
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = root.join(format!("{name}-{:x}-{counter}", std::process::id()));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.join(name);
        fs::write(&path, body).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("keeping failed family test dir: {}", self.path.display());
            return;
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn handle(id: &str, generation: u64) -> SandboxHandle {
    SandboxHandle {
        sandbox_id: SandboxId::new(id).unwrap(),
        generation,
    }
}

fn relative_path_between(base: &Path, target: &Path) -> PathBuf {
    let base_components: Vec<_> = base.components().collect();
    let target_components: Vec<_> = target.components().collect();
    let mut common = 0usize;
    while common < base_components.len()
        && common < target_components.len()
        && base_components[common] == target_components[common]
    {
        common += 1;
    }
    let mut relative = PathBuf::new();
    for component in &base_components[common..] {
        if matches!(component, std::path::Component::Normal(_)) {
            relative.push("..");
        }
    }
    for component in &target_components[common..] {
        relative.push(component.as_os_str());
    }
    relative
}

fn assert_absolute_store_rejected(error: RuntimeError) {
    assert!(
        matches!(&error, RuntimeError::InvalidRequest { .. }),
        "{error:?}"
    );
    let text = error.to_string();
    assert!(text.contains("must be absolute"), "{text}");
}

fn pair_for(dir: &TestDir, child: usize) -> ChildSocketPair {
    let child_dir = dir.join(&format!("c{child}"));
    ChildSocketPair {
        front: child_dir.join("front.sock"),
        backend: child_dir.join("back.sock"),
    }
}

fn make_pairs(dir: &TestDir, count: usize) -> Vec<ChildSocketPair> {
    (0..count).map(|i| pair_for(dir, i)).collect()
}

fn tail_body(vmstate: &[u8]) -> Vec<u8> {
    let mut body = (vmstate.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(vmstate);
    body
}

fn chunk_body(page: &[u8]) -> Vec<u8> {
    assert_eq!(page.len(), PAGE);
    let mut body = (PAGE as u64).to_le_bytes().to_vec();
    body.extend_from_slice(page);
    body
}

fn zero_body() -> Vec<u8> {
    chunk_body(&[0u8; PAGE])
}

fn fill_page(fill: u8, slot: u8) -> Vec<u8> {
    let mut page = vec![fill; PAGE];
    page[PAGE - 1] = slot;
    page
}

// ---------------------------------------------------------------------------
// Store fixture: a real pack store with a landed dense root and a sparse Diff
// ---------------------------------------------------------------------------

struct StoreFixture {
    dir: TestDir,
    store: PathBuf,
    root_checkpoint: CheckpointRef,
    root_manifest: Hash,
    root_tree: Hash,
    diff_checkpoint: CheckpointRef,
    diff_manifest: Hash,
    diff_tree: Hash,
}

fn init_pack_store(store: &Path) -> (ObjectStore, MemStore) {
    fs::create_dir_all(store).expect("create store dir");
    fs::write(store.join("version"), b"2\n").expect("write version");
    let objects = ObjectStore::new_pack(store);
    objects.init_layout().expect("init pack store");
    let mem = MemStore::open(store).expect("open mem store");
    (objects, mem)
}

fn write_commit(
    objects: &ObjectStore,
    branch: &str,
    tree: Hash,
    parents: Vec<Hash>,
    manifest: Hash,
    mem_bytes: u64,
    timestamp: u64,
) -> Hash {
    let mut commit = Commit::new(tree, parents, timestamp);
    commit.runtime_snapshot_ref = Some(manifest);
    commit.runtime_compat = Some(RuntimeCompat::new(
        "firecracker",
        "1.17.0",
        mem_bytes,
        1,
        "machine",
    ));
    let hash = objects.write_commit(&commit).expect("write commit");
    objects.write_ref(branch, &hash).expect("write ref");
    hash
}

fn seed_dense_manifest(
    mem: &mut MemStore,
    fs_root: Hash,
    branch: &str,
    fills: &[u8],
    vmstate: &[u8],
) -> (Hash, Hash) {
    let zero = zero_chunk_hash();
    mem.write_record(b"chunk", &zero_body())
        .expect("zero chunk");
    let mut page_hashes = Vec::new();
    for (slot, fill) in fills.iter().enumerate() {
        let body = if *fill == 0 {
            zero
        } else {
            mem.write_record(b"chunk", &chunk_body(&fill_page(*fill, slot as u8)))
                .expect("page chunk")
        };
        page_hashes.push(body);
    }
    let tail_hash = mem
        .write_record(b"mtail", &tail_body(vmstate))
        .expect("mtail");
    let manifest = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: (fills.len() * PAGE) as u64,
            page_hashes,
        }],
        tail_hash,
        branch: branch.to_string(),
        fs_root,
    };
    let mbody = encode_manifest(&manifest).expect("encode manifest");
    let mhash = mem.write_record(b"mman", &mbody).expect("mman");
    mem.note_mem_anchor(&fs_root, &mhash).expect("anchor");
    mem.commit().expect("commit mem");
    (mhash, tail_hash)
}

fn seed_sparse_diff(
    mem: &mut MemStore,
    parent_manifest: Hash,
    fs_root: Hash,
    branch: &str,
    fills: &[u8],
    vmstate: &[u8],
) -> (Hash, Hash) {
    mem.write_record(b"chunk", &zero_body())
        .expect("zero chunk");
    let mut nonzero_runs = Vec::new();
    let mut zero_runs = Vec::new();
    let mut hashes = Vec::new();
    for (slot, fill) in fills.iter().enumerate() {
        if *fill == 0 {
            if zero_runs
                .last()
                .is_some_and(|r: &SparseRun| r.start + r.len == slot as u64)
            {
                zero_runs.last_mut().unwrap().len += 1;
            } else {
                zero_runs.push(SparseRun {
                    start: slot as u64,
                    len: 1,
                });
            }
        } else {
            let hash = mem
                .write_record(b"chunk", &chunk_body(&fill_page(*fill, slot as u8)))
                .expect("diff chunk");
            if nonzero_runs
                .last()
                .is_some_and(|r: &SparseRun| r.start + r.len == slot as u64)
            {
                nonzero_runs.last_mut().unwrap().len += 1;
            } else {
                nonzero_runs.push(SparseRun {
                    start: slot as u64,
                    len: 1,
                });
            }
            hashes.push(hash);
        }
    }
    let tail_hash = mem
        .write_record(b"mtail", &tail_body(vmstate))
        .expect("diff mtail");
    let sparse = SparseManifest {
        depth: 1,
        parent: parent_manifest,
        section_id: 1,
        instance_id: 2,
        version_id: 3,
        block: SparseBlock {
            name: b"fc-mem".to_vec(),
            used_length: (fills.len() * PAGE) as u64,
            nonzero_runs,
            hashes,
            zero_runs,
        },
        tail_hash,
        branch: branch.to_string(),
        fs_root,
    };
    let mbody = encode_sparse_manifest(&sparse).expect("encode sparse manifest");
    let mhash = mem.write_record(b"mman", &mbody).expect("diff mman");
    // The sparse diff's parent root is the same store here; closure validation
    // walks the chain. The anchor record names the new fs_root.
    mem.note_mem_anchor(&fs_root, &mhash).expect("anchor diff");
    mem.commit().expect("commit diff");
    (mhash, tail_hash)
}

fn store_fixture(name: &str) -> StoreFixture {
    let dir = TestDir::new(name);
    let store = dir.join("store");
    let (objects, mut mem) = init_pack_store(&store);
    let root_tree = Hash([0x10; 32]);
    let root_fills = [0x11u8, 0x22, 0x33];
    let root_vmstate = b"root-vmstate".to_vec();
    let (root_manifest, _root_tail) =
        seed_dense_manifest(&mut mem, root_tree, "main", &root_fills, &root_vmstate);
    let mem_bytes = (root_fills.len() * PAGE) as u64;
    let root_commit = write_commit(
        &objects,
        "main",
        root_tree,
        Vec::new(),
        root_manifest,
        mem_bytes,
        1,
    );

    // Sparse Diff at depth 1: slot 0 re-dirtied, slot 1 zero-override,
    // slot 2 inherits from the parent root.
    let diff_tree = Hash([0x20; 32]);
    let diff_fills = [0x44u8, 0x00, 0x00];
    let diff_vmstate = b"diff-vmstate".to_vec();
    let (diff_manifest, _diff_tail) = seed_sparse_diff(
        &mut mem,
        root_manifest,
        diff_tree,
        "main",
        &diff_fills,
        &diff_vmstate,
    );
    let diff_commit = write_commit(
        &objects,
        "main",
        diff_tree,
        vec![root_commit],
        diff_manifest,
        mem_bytes,
        2,
    );
    drop(mem);
    drop(objects);

    StoreFixture {
        dir,
        store,
        root_checkpoint: CheckpointRef {
            commit: root_commit,
            manifest: Some(root_manifest),
            generation: 1,
        },
        root_manifest,
        root_tree,
        diff_checkpoint: CheckpointRef {
            commit: diff_commit,
            manifest: Some(diff_manifest),
            generation: 1,
        },
        diff_manifest,
        diff_tree,
    }
}

fn op_id() -> OperationId {
    OperationId::new("op-fork-family").unwrap()
}

fn plan_for(
    fixture: &StoreFixture,
    checkpoint: &LandedForkCheckpoint,
    children: &[SandboxHandle],
    pairs: &[ChildSocketPair],
    parent_store: Option<&Path>,
) -> Result<ForkFamilyPlan, RuntimeError> {
    let committed = vec![
        fixture.root_checkpoint.clone(),
        fixture.diff_checkpoint.clone(),
    ];
    let parent = handle("sb-parent", 1);
    let parent_stores: Vec<PathBuf> = parent_store.map(Path::to_path_buf).into_iter().collect();
    plan_fork_family(&ForkFamilyRequest {
        op_id: &op_id(),
        parent: &parent,
        store: &fixture.store,
        parent_stores: &parent_stores,
        state: SandboxState::Running,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &committed,
        boundaries_blocked: false,
        busy: false,
        checkpoint,
        children,
        child_socket_pairs: pairs,
    })
}

fn serve_config(memsnap: &Path, log: &Path) -> FamilyServeConfig {
    FamilyServeConfig::new(memsnap, log)
        .with_ready_timeout_ms(10_000)
        .with_poll_interval_ms(10)
        .with_stop_policy(
            StopPolicy::default()
                .with_term_grace_ms(300)
                .with_kill_grace_ms(2_000),
        )
}

fn memsnap_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_memsnap"))
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// Process/fd/socket leak helpers
// ---------------------------------------------------------------------------

struct FdSnapshot {
    targets: Vec<String>,
    pidfds: usize,
}

fn snapshot_fds() -> FdSnapshot {
    let mut targets = Vec::new();
    for entry in fs::read_dir("/proc/self/fd").expect("read /proc/self/fd") {
        let entry = entry.expect("fd entry");
        if let Ok(target) = fs::read_link(entry.path()) {
            targets.push(target.to_string_lossy().to_string());
        }
    }
    targets.sort();
    let pidfds = targets
        .iter()
        .filter(|target| target.contains("anon_inode:[pidfd]"))
        .count();
    FdSnapshot { targets, pidfds }
}

fn assert_no_fd_leaks(baseline: &FdSnapshot) {
    let after = snapshot_fds();
    assert_eq!(
        after.pidfds, baseline.pidfds,
        "pidfd count changed: before {:?} after {:?}",
        baseline.targets, after.targets
    );
    assert_eq!(
        after.targets.len(),
        baseline.targets.len(),
        "fd count changed: before {:?} after {:?}",
        baseline.targets,
        after.targets
    );
}

fn assert_paths_absent(paths: &[PathBuf]) {
    for path in paths {
        assert!(
            !path.exists(),
            "path leaked after family serve cleanup: {}",
            path.display()
        );
    }
}

fn assert_process_gone(pid: u32, start_ticks: u64) {
    let identity = agentvfs::sandbox_runtime::FcProcessIdentity {
        pid,
        start_time_ticks: start_ticks,
    };
    assert!(
        wait_until(Duration::from_secs(3), || {
            matches!(
                observe_process(&identity).expect("observe process"),
                ProcessObservation::Gone | ProcessObservation::PidReused { .. }
            )
        }),
        "process {pid} (start {start_ticks}) leaked"
    );
}

// ---------------------------------------------------------------------------
// Planning tests
// ---------------------------------------------------------------------------

#[test]
fn fork_template_opens_validated_storage_once() {
    let _guard = serial_guard();
    let fixture = store_fixture("fork-template");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let template = ForkTemplate::open(&fixture.store, &[], &fixture.root_checkpoint)
        .expect("open fork template");
    assert_eq!(template.checkpoint(), &checkpoint);
}

#[test]
fn fork_template_reuses_publication_proof() {
    let _guard = serial_guard();
    let fixture = store_fixture("fork-template-publication");
    let expected = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let memory = MemStore::open_read_only(&fixture.store).expect("open memory");
    let head =
        agentvfs::memsnap::manifest_head(&memory, &fixture.root_manifest).expect("manifest head");
    let compat = RuntimeCompat::new(
        "firecracker",
        "1.17.0",
        head.page_count * PAGE_SIZE as u64,
        1,
        "machine",
    );
    let template = ForkTemplate::from_published(
        fixture.root_checkpoint.clone(),
        fixture.root_tree,
        head,
        compat,
    )
    .expect("publication proof");
    assert_eq!(template.checkpoint().checkpoint(), expected.checkpoint());
    assert_eq!(template.checkpoint().tree(), expected.tree());
    assert_eq!(template.checkpoint().manifest(), expected.manifest());
    assert_eq!(template.checkpoint().tail_hash(), expected.tail_hash());
    assert_eq!(template.checkpoint().mem_size(), expected.mem_size());
    assert_eq!(
        template.checkpoint().runtime_compat(),
        expected.runtime_compat()
    );
    assert_eq!(template.checkpoint().closure_records(), 0);
    assert_eq!(
        template.checkpoint().proof(),
        ForkCheckpointProof::Publication
    );
    template
        .checkpoint()
        .validate_against_store(&fixture.store)
        .expect("publication proof supports standalone store revalidation");
}

#[test]
fn landed_root_and_sparse_diff_validate_and_plan_ordered_pairs() {
    let _guard = serial_guard();
    let fixture = store_fixture("plan-root");
    let root = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("root validates");
    assert_eq!(root.manifest(), fixture.root_manifest);
    assert_eq!(root.tree(), fixture.root_tree);
    assert_eq!(root.fs_root(), fixture.root_tree);
    assert_eq!(root.manifest_version(), MANIFEST_VERSION_FC);
    assert_eq!(root.manifest_depth(), 0);
    assert_eq!(root.mem_size(), 3 * PAGE as u64);
    assert_eq!(root.page_count(), 3);
    assert_eq!(root.runtime_compat().vmm, "firecracker");
    assert!(matches!(
        root.shape(),
        agentvfs::sandbox_runtime_family::ForkCheckpointShape::Dense
    ));

    let diff = validate_landed_fork_checkpoint(&fixture.store, &fixture.diff_checkpoint)
        .expect("sparse diff validates");
    assert_eq!(diff.manifest_version(), MANIFEST_VERSION_FC_SPARSE);
    assert_eq!(diff.manifest_depth(), 1);
    assert!(matches!(
        diff.shape(),
        agentvfs::sandbox_runtime_family::ForkCheckpointShape::Sparse { parent }
            if *parent == fixture.root_manifest
    ));
    assert_eq!(diff.tree(), fixture.diff_tree);

    // Ordered pairs are preserved verbatim; outcomes start Planned; identity
    // is deterministic and pinned to the validated manifest.
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 2), handle("sb-c1", 2)];
    let plan = plan_for(&fixture, &diff, &children, &pairs, None).expect("plan diff family");
    assert_eq!(plan.children.len(), 2);
    for (i, child) in plan.children.iter().enumerate() {
        assert_eq!(child.index, i);
        assert_eq!(child.handle, children[i]);
        assert_eq!(child.sockets, pairs[i]);
        assert_eq!(child.outcome, ForkChildOutcome::Planned);
    }
    assert_eq!(plan.socket_pairs(), pairs);
    assert_eq!(
        plan.socket_paths(),
        vec![
            pairs[0].front.clone(),
            pairs[0].backend.clone(),
            pairs[1].front.clone(),
            pairs[1].backend.clone()
        ]
    );
    assert_eq!(plan.identity.manifest, fixture.diff_manifest);
    assert!(plan.identity.serve_id.starts_with("family-"));
    plan.identity.validate().unwrap();
    plan.validate().unwrap();

    let again = plan_for(&fixture, &diff, &children, &pairs, None).expect("repeat plan");
    assert_eq!(
        plan, again,
        "planning is deterministic for identical inputs"
    );

    // A different operation id yields a distinct family serve identity.
    let parent = handle("sb-parent", 1);
    let committed = vec![fixture.diff_checkpoint.clone()];
    let other = plan_fork_family(&ForkFamilyRequest {
        op_id: &OperationId::new("op-other").unwrap(),
        parent: &parent,
        store: &fixture.store,
        parent_stores: &[],
        state: SandboxState::Running,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &committed,
        boundaries_blocked: false,
        busy: false,
        checkpoint: &diff,
        children: &children,
        child_socket_pairs: &pairs,
    })
    .expect("other op plan");
    assert_ne!(plan.identity.serve_id, other.identity.serve_id);
    assert_eq!(plan.identity.manifest, other.identity.manifest);
}

#[test]
fn plan_request_builds_from_operation_context_with_parent_store() {
    let _guard = serial_guard();
    let fixture = store_fixture("plan-ctx");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 1);
    let children = [handle("sb-ctx-child", 1)];
    let parent = handle("sb-parent", 1);
    let committed = [fixture.root_checkpoint.clone()];
    let op = OperationId::new("op-ctx").unwrap();
    let parent_store = fixture.dir.join("parent-store");
    let context = OperationContext {
        state: SandboxState::Running,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &committed,
        recorded_operations: &[],
        busy: false,
    };
    let request = ForkFamilyRequest::from_operation_context(
        &op,
        &parent,
        &fixture.store,
        std::slice::from_ref(&parent_store),
        &context,
        &checkpoint,
        &children,
        &pairs,
    );
    let plan = plan_fork_family(&request).expect("plan from OperationContext");
    assert_eq!(plan.parent_stores, vec![parent_store]);
    assert_eq!(plan.store, fixture.store);
    assert_eq!(plan.children[0].handle, children[0]);
    assert_eq!(plan.identity.manifest, fixture.root_manifest);
}

#[test]
fn fork_receipt_requires_explicit_per_child_outcomes() {
    let _guard = serial_guard();
    let fixture = store_fixture("plan-receipt");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let token = ResumeToken::new("resume-child-0").unwrap();
    let outcomes = vec![
        ForkChildOutcome::Loaded {
            resume_token: token.clone(),
        },
        ForkChildOutcome::Failed {
            error: Box::new(RuntimeError::ChildExited {
                child: 2,
                status: 137,
            }),
        },
    ];
    let receipt: ForkReceipt = plan
        .fork_receipt(SandboxState::Running, &outcomes, &[1234, 0], 5000)
        .expect("receipt");
    receipt.validate().unwrap();
    assert_eq!(receipt.parent_checkpoint, fixture.root_checkpoint);
    assert_eq!(receipt.family_serve, Some(plan.identity.clone()));
    assert_eq!(receipt.children.len(), 2);
    assert_eq!(receipt.children[0].handle, children[0]);
    assert_eq!(receipt.children[0].load_us, 1234);
    assert!(matches!(
        receipt.children[0].outcome,
        agentvfs::sandbox_runtime::ChildForkOutcome::Loaded { .. }
    ));
    assert!(matches!(
        receipt.children[1].outcome,
        agentvfs::sandbox_runtime::ChildForkOutcome::Failed { .. }
    ));

    let planned = vec![ForkChildOutcome::Planned, ForkChildOutcome::Planned];
    let err = plan
        .fork_receipt(SandboxState::Running, &planned, &[0, 0], 0)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    let err = plan
        .fork_receipt(SandboxState::Running, &outcomes[..1], &[0, 0], 0)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
}

#[test]
fn plan_rejects_fs_only_pending_busy_state_and_uncommitted_parent() {
    let _guard = serial_guard();
    let fixture = store_fixture("plan-reject");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let parent = handle("sb-parent", 1);
    let committed = vec![fixture.root_checkpoint.clone()];
    let build = |capture_mode: CaptureMode,
                 state: SandboxState,
                 pending: Option<&PendingCapture>,
                 committed: &[CheckpointRef],
                 boundaries_blocked: bool,
                 busy: bool| {
        plan_fork_family(&ForkFamilyRequest {
            op_id: &op_id(),
            parent: &parent,
            store: &fixture.store,
            parent_stores: &[],
            state,
            capture_mode,
            pending,
            committed_checkpoints: committed,
            boundaries_blocked,
            busy,
            checkpoint: &checkpoint,
            children: &children,
            child_socket_pairs: &pairs,
        })
    };

    let err = build(
        CaptureMode::FsOnly,
        SandboxState::Running,
        None,
        &committed,
        false,
        false,
    )
    .unwrap_err();
    assert!(
        matches!(err, RuntimeError::NotImplemented { .. }),
        "{err:?}"
    );

    let artifact = agentvfs::sandbox_runtime::CapturedArtifactRef {
        operation_id: OperationId::new("op-pending").unwrap(),
        manifest: Hash([0x77; 32]),
        manifest_depth: 1,
    };
    for (state, dirty_fetch) in [
        (PendingState::Captured, FetchState::Issued),
        (PendingState::Landed, FetchState::Issued),
        (PendingState::Uncertain, FetchState::Uncertain),
    ] {
        let pending = PendingCapture {
            operation_id: OperationId::new("op-pending").unwrap(),
            state,
            dirty_fetch,
            captured: Some(artifact.clone()),
            dirty_parent: Some(fixture.root_manifest),
        };
        let err = build(
            CaptureMode::LiveDeferred,
            SandboxState::Running,
            Some(&pending),
            &committed,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            matches!(&err, RuntimeError::InvalidState { reason, .. } if reason.contains("CapturedPending")),
            "{state:?}: {err:?}"
        );
    }

    let err = build(
        CaptureMode::LiveDeferred,
        SandboxState::CapturedPending,
        None,
        &committed,
        false,
        false,
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidState { .. }));

    let err = build(
        CaptureMode::LiveDeferred,
        SandboxState::Running,
        None,
        &committed,
        true,
        false,
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidState { .. }));

    let err = build(
        CaptureMode::LiveDeferred,
        SandboxState::Running,
        None,
        &committed,
        false,
        true,
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::Busy { .. }));

    let err = build(
        CaptureMode::LiveDeferred,
        SandboxState::Running,
        None,
        &[],
        false,
        false,
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidState { .. }));

    let wrong_manifest = vec![CheckpointRef {
        commit: fixture.root_checkpoint.commit,
        manifest: Some(fixture.diff_manifest),
        generation: 1,
    }];
    let err = build(
        CaptureMode::LiveDeferred,
        SandboxState::Running,
        None,
        &wrong_manifest,
        false,
        false,
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidState { .. }));
}

#[test]
fn checkpoint_validation_rejects_bad_store_pairing_closure_and_shapes() {
    let _guard = serial_guard();
    let fixture = store_fixture("validate-bad");
    let good = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("good root validates");

    let missing_version = TestDir::new("no-version");
    let err = validate_landed_fork_checkpoint(missing_version.path(), &fixture.root_checkpoint)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    let err = validate_landed_fork_checkpoint(
        &fixture.store,
        &CheckpointRef {
            commit: fixture.root_checkpoint.commit,
            manifest: None,
            generation: 1,
        },
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    let err = validate_landed_fork_checkpoint(
        &fixture.store,
        &CheckpointRef {
            commit: fixture.root_checkpoint.commit,
            manifest: Some(Hash([0x99; 32])),
            generation: 1,
        },
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    let err = validate_landed_fork_checkpoint(
        &fixture.store,
        &CheckpointRef {
            commit: Hash([0x99; 32]),
            manifest: Some(fixture.root_manifest),
            generation: 1,
        },
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    // A commit missing runtime_compat is not a landed live_deferred checkpoint.
    let bad_dir = TestDir::new("no-compat");
    let bad_store = bad_dir.join("store");
    let (objects, mut mem) = init_pack_store(&bad_store);
    let tree = Hash([0x31; 32]);
    let vmstate = b"vmstate";
    let (manifest, _) = seed_dense_manifest(&mut mem, tree, "main", &[0x12], vmstate);
    let mut commit = Commit::new(tree, Vec::new(), 7);
    commit.runtime_snapshot_ref = Some(manifest);
    let commit_hash = objects.write_commit(&commit).expect("write commit");
    let err = validate_landed_fork_checkpoint(
        &bad_store,
        &CheckpointRef {
            commit: commit_hash,
            manifest: Some(manifest),
            generation: 1,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );

    // A commit whose tree disagrees with manifest.fs_root fails closed.
    let mismatch_dir = TestDir::new("fs-root-mismatch");
    let mismatch_store = mismatch_dir.join("store");
    let (objects, mut mem) = init_pack_store(&mismatch_store);
    let manifest_tree = Hash([0x41; 32]);
    let (manifest, _) = seed_dense_manifest(&mut mem, manifest_tree, "main", &[0x13], vmstate);
    let commit_hash = write_commit(
        &objects,
        "main",
        Hash([0x42; 32]),
        Vec::new(),
        manifest,
        4 * PAGE as u64,
        8,
    );
    let err = validate_landed_fork_checkpoint(
        &mismatch_store,
        &CheckpointRef {
            commit: commit_hash,
            manifest: Some(manifest),
            generation: 1,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );

    // Missing chunk closure fails validation.
    let closure_dir = TestDir::new("broken-closure");
    let closure_store = closure_dir.join("store");
    let (objects, mut mem) = init_pack_store(&closure_store);
    let tree = Hash([0x51; 32]);
    let zero = zero_chunk_hash();
    mem.write_record(b"chunk", &zero_body()).unwrap();
    let missing_chunk = Hash([0xad; 32]);
    let tail = mem.write_record(b"mtail", &tail_body(vmstate)).unwrap();
    let manifest = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: (2 * PAGE) as u64,
            page_hashes: vec![missing_chunk, zero],
        }],
        tail_hash: tail,
        branch: "main".into(),
        fs_root: tree,
    };
    let mhash = mem
        .write_record(b"mman", &encode_manifest(&manifest).unwrap())
        .unwrap();
    mem.commit().unwrap();
    let commit_hash = write_commit(
        &objects,
        "main",
        tree,
        Vec::new(),
        mhash,
        2 * PAGE as u64,
        9,
    );
    let err = validate_landed_fork_checkpoint(
        &closure_store,
        &CheckpointRef {
            commit: commit_hash,
            manifest: Some(mhash),
            generation: 1,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );

    // QEMU / non-FC manifest (bitmap v2) is not forkable.
    let qemu_dir = TestDir::new("qemu-manifest");
    let qemu_store = qemu_dir.join("store");
    let (objects, mut mem) = init_pack_store(&qemu_store);
    let tree = Hash([0x61; 32]);
    mem.write_record(b"chunk", &zero_body()).unwrap();
    let tail = mem.write_record(b"mtail", &tail_body(vmstate)).unwrap();
    let qemu = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: vec![1, 2, 3],
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: PAGE as u64,
            page_hashes: vec![zero],
        }],
        tail_hash: tail,
        branch: "main".into(),
        fs_root: tree,
    };
    let qhash = mem
        .write_record(b"mman", &encode_manifest(&qemu).unwrap())
        .unwrap();
    mem.commit().unwrap();
    let commit_hash = write_commit(&objects, "main", tree, Vec::new(), qhash, PAGE as u64, 10);
    let err = validate_landed_fork_checkpoint(
        &qemu_store,
        &CheckpointRef {
            commit: commit_hash,
            manifest: Some(qhash),
            generation: 1,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );

    // Token tamper: no public mutation exists on the proof token; plan
    // validation rejects a mismatched family identity built from different
    // inputs.
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let mut plan = plan_for(&fixture, &good, &children, &pairs, None).expect("plan");
    plan.identity.manifest = fixture.diff_manifest;
    let err = plan.validate().unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
}

#[test]
fn plan_bounds_children_handles_generations_and_socket_collisions() {
    let _guard = serial_guard();
    let fixture = store_fixture("plan-bounds");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let parent = handle("sb-parent", 1);
    let committed = vec![fixture.root_checkpoint.clone()];
    let build = |children: &[SandboxHandle], pairs: &[ChildSocketPair]| {
        plan_fork_family(&ForkFamilyRequest {
            op_id: &op_id(),
            parent: &parent,
            store: &fixture.store,
            parent_stores: &[],
            state: SandboxState::Running,
            capture_mode: CaptureMode::LiveDeferred,
            pending: None,
            committed_checkpoints: &committed,
            boundaries_blocked: false,
            busy: false,
            checkpoint: &checkpoint,
            children,
            child_socket_pairs: pairs,
        })
    };

    // Zero children / pair count mismatch.
    let err = build(&[], &[]).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    let one = [handle("sb-c0", 1)];
    let pairs = make_pairs(&fixture.dir, 2);
    let err = build(&one, &pairs).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    // Duplicate child id and parent-id reuse.
    let dup = [handle("sb-c0", 1), handle("sb-c0", 2)];
    let pairs2 = make_pairs(&fixture.dir, 2);
    let err = build(&dup, &pairs2).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    let same_parent = [handle("sb-parent", 1)];
    let pairs1 = make_pairs(&fixture.dir, 1);
    let err = build(&same_parent, &pairs1).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    // Generation bounds: zero and above the family bound.
    let zero_gen = [handle("sb-c0", 0)];
    let err = build(&zero_gen, &pairs1).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    let huge_gen = [handle("sb-c0", MAX_FORK_FAMILY_GENERATION + 1)];
    let err = build(&huge_gen, &pairs1).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    // Duplicate socket paths across pairs, and front == backend.
    let dup_pairs = vec![
        pair_for(&fixture.dir, 0),
        ChildSocketPair {
            front: pair_for(&fixture.dir, 0).front,
            backend: pair_for(&fixture.dir, 2).backend,
        },
    ];
    let children2 = [handle("sb-c0", 1), handle("sb-c1", 1)];
    let err = build(&children2, &dup_pairs).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    let same_pair = [ChildSocketPair {
        front: fixture.dir.join("same.sock"),
        backend: fixture.dir.join("same.sock"),
    }];
    let err = build(&one, &same_pair).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    // Relative path and over-long sun_path path are rejected.
    let relative = [ChildSocketPair {
        front: PathBuf::from("relative/front.sock"),
        backend: fixture.dir.join("b.sock"),
    }];
    let err = build(&one, &relative).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    let long = "x".repeat(200);
    let too_long = [ChildSocketPair {
        front: PathBuf::from(format!("/tmp/{long}.sock")),
        backend: fixture.dir.join("b.sock"),
    }];
    let err = build(&one, &too_long).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    // Existing non-socket and live-socket collisions are rejected.
    let regular_path = fixture.dir.join("regular.sock");
    fs::write(&regular_path, b"not a socket").unwrap();
    let regular = [ChildSocketPair {
        front: regular_path.clone(),
        backend: fixture.dir.join("b.sock"),
    }];
    let err = build(&one, &regular).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    let live_path = fixture.dir.join("live.sock");
    let _listener = UnixListener::bind(&live_path).expect("bind live socket");
    let live = [ChildSocketPair {
        front: live_path.clone(),
        backend: fixture.dir.join("b.sock"),
    }];
    let err = build(&one, &live).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
    assert!(live_path.exists(), "planning must not remove a live socket");

    // Stale socket is allowed at planning; spawn clears it later.
    let stale_path = fixture.dir.join("stale.sock");
    {
        let listener = UnixListener::bind(&stale_path).expect("bind stale");
        drop(listener);
    }
    assert!(stale_path.exists());
    let stale = [ChildSocketPair {
        front: stale_path.clone(),
        backend: fixture.dir.join("b-stale.sock"),
    }];
    let plan = build(&one, &stale).expect("stale socket allowed at plan");
    assert_eq!(plan.children[0].sockets.front, stale_path);

    // Max children accepted; one over the cap rejected.
    let max_dir = TestDir::new("max");
    let max_children: Vec<SandboxHandle> = (0..MAX_FORK_FAMILY_CHILDREN)
        .map(|i| handle(&format!("c{i}"), 1))
        .collect();
    let max_pairs = make_pairs(&max_dir, MAX_FORK_FAMILY_CHILDREN);
    let plan = build(&max_children, &max_pairs).expect("max children plan");
    assert_eq!(plan.children.len(), MAX_FORK_FAMILY_CHILDREN);
    let over_children: Vec<SandboxHandle> = (0..=MAX_FORK_FAMILY_CHILDREN)
        .map(|i| handle(&format!("c{i}"), 1))
        .collect();
    let over_pairs = make_pairs(&max_dir, MAX_FORK_FAMILY_CHILDREN + 1);
    let err = build(&over_children, &over_pairs).unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));

    // primary store and parent_store must be distinct paths.
    let parent_store = fixture.dir.join("parent-store");
    let plan = plan_for(
        &fixture,
        &checkpoint,
        &children2,
        &make_pairs(&fixture.dir, 2),
        Some(&parent_store),
    )
    .expect("distinct parent_store plans");
    assert_eq!(plan.parent_stores, vec![parent_store]);
    let err = plan_for(
        &fixture,
        &checkpoint,
        &children2,
        &make_pairs(&fixture.dir, 2),
        Some(&fixture.store),
    )
    .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
}

#[test]
fn relative_store_paths_are_rejected_at_validation_plan_spec_and_spawn() {
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("relative-store");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate absolute root checkpoint");
    let pairs = make_pairs(&fixture.dir, 1);
    let children = vec![handle("sb-rel-child", 1)];
    let parent = handle("sb-parent", 1);
    let committed = vec![fixture.root_checkpoint.clone()];

    // A relative store that resolves to the valid fixture store from the
    // Runtime's cwd: it must still be rejected at the validation boundary.
    let runtime_cwd = std::env::current_dir().expect("current dir");
    let relative_store = relative_path_between(&runtime_cwd, &fixture.store);
    assert!(!relative_store.is_absolute());
    assert_eq!(
        runtime_cwd
            .join(&relative_store)
            .canonicalize()
            .expect("relative path resolves"),
        fixture.store.canonicalize().expect("store canonicalizes")
    );
    let err = validate_landed_fork_checkpoint(&relative_store, &fixture.root_checkpoint)
        .expect_err("relative store must be rejected before store access");
    assert_absolute_store_rejected(err);

    let relative_request = ForkFamilyRequest {
        op_id: &op_id(),
        parent: &parent,
        store: &relative_store,
        parent_stores: &[],
        state: SandboxState::Running,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &committed,
        boundaries_blocked: false,
        busy: false,
        checkpoint: &checkpoint,
        children: &children,
        child_socket_pairs: &pairs,
    };
    let err = plan_fork_family(&relative_request).expect_err("relative store must not plan");
    assert_absolute_store_rejected(err);

    let relative_parent = relative_path_between(&runtime_cwd, fixture.dir.path());
    assert!(!relative_parent.is_absolute());
    let relative_parent_request = ForkFamilyRequest {
        store: &fixture.store,
        parent_stores: std::slice::from_ref(&relative_parent),
        ..relative_request
    };
    let err = plan_fork_family(&relative_parent_request)
        .expect_err("relative parent_store must not plan");
    assert_absolute_store_rejected(err);

    // A plan carrying a relative store/parent_store is rejected by validate,
    // spec generation (even with a different serve current_dir) and spawn
    // before any log/process/socket/store access.
    let different_cwd = fixture.dir.join("different-serve-cwd");
    fs::create_dir_all(&different_cwd).expect("create different serve cwd");
    // A decoy store under the different cwd is the wrong store a relative
    // argument would target if it were not rejected.
    let decoy_store = different_cwd.join("decoy-store");
    fs::create_dir_all(&decoy_store).expect("create decoy store dir");
    fs::write(decoy_store.join("version"), b"2\n").expect("write decoy version");
    let log = fixture.dir.join("serve-relative.log");
    let bin = memsnap_binary();

    let mut plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    plan.store = relative_store.clone();
    assert_absolute_store_rejected(plan.validate().expect_err("relative plan store"));
    let err = agentvfs::sandbox_runtime_family::memsnap_family_serve_spec(
        &plan,
        &bin,
        &log,
        Some(&different_cwd),
    )
    .expect_err("spec must reject relative store with different cwd");
    assert_absolute_store_rejected(err);
    let err = MemsnapFamilyServe::spawn(
        &plan,
        serve_config(&bin, &log).with_working_dir(&different_cwd),
    )
    .expect_err("spawn must reject relative store with different cwd");
    assert_absolute_store_rejected(err);
    assert!(!log.exists(), "rejected spawn must not create a serve log");
    assert_paths_absent(&plan.socket_paths());

    plan.store = fixture.store.clone();
    plan.parent_stores = vec![relative_parent.clone()];
    assert_absolute_store_rejected(plan.validate().expect_err("relative plan parent_store"));
    let err = agentvfs::sandbox_runtime_family::memsnap_family_serve_spec(
        &plan,
        &bin,
        &log,
        Some(&different_cwd),
    )
    .expect_err("spec must reject relative parent_store with different cwd");
    assert_absolute_store_rejected(err);
    let err = MemsnapFamilyServe::spawn(
        &plan,
        serve_config(&bin, &log).with_working_dir(&different_cwd),
    )
    .expect_err("spawn must reject relative parent_store with different cwd");
    assert_absolute_store_rejected(err);
    assert!(!log.exists(), "rejected spawn must not create a serve log");
    assert_no_fd_leaks(&baseline);
}

#[test]
fn memsnap_family_serve_spec_has_exact_pair_order_and_optional_parent_store() {
    let _guard = serial_guard();
    let fixture = store_fixture("spec-args");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 3);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 2), handle("sb-c2", 3)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve-family.log");
    let bin = memsnap_binary();
    let spec = agentvfs::sandbox_runtime_family::memsnap_family_serve_spec(
        &plan,
        &bin,
        &log,
        Some(fixture.dir.path()),
    )
    .expect("spec");
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut expected = vec![
        "serve".to_string(),
        "--firecracker".into(),
        "--manifest".into(),
        hash_to_hex(&fixture.root_manifest),
        "--store".into(),
        fixture.store.display().to_string(),
    ];
    for pair in &pairs {
        expected.push("--sock".into());
        expected.push(pair.front.display().to_string());
        expected.push("--backend-sock".into());
        expected.push(pair.backend.display().to_string());
    }
    assert_eq!(
        args, expected,
        "repeated pair flags must follow child order"
    );
    assert!(spec
        .env_removes
        .iter()
        .any(|key| key == std::ffi::OsStr::new(MEMSERVE_SOCK_ENV)));
    assert!(spec
        .env_removes
        .iter()
        .any(|key| key == std::ffi::OsStr::new("AGENTVFS_FC_SERVE_THREADS")));
    assert_eq!(spec.current_dir.as_deref(), Some(fixture.dir.path()));

    // Optional --parent-store generation (argument contract only; M36 owns
    // the layered reader implementation/evidence).
    let parent_store = fixture.dir.join("parent-store");
    let layered = plan_for(
        &fixture,
        &checkpoint,
        &children,
        &pairs,
        Some(&parent_store),
    )
    .expect("layered plan");
    let spec =
        agentvfs::sandbox_runtime_family::memsnap_family_serve_spec(&layered, &bin, &log, None)
            .expect("layered spec");
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let store_pos = args.iter().position(|a| a == "--store").unwrap();
    assert_eq!(args[store_pos + 1], fixture.store.display().to_string());
    assert_eq!(args[store_pos + 2], "--parent-store");
    assert_eq!(args[store_pos + 3], parent_store.display().to_string());
    let parent_pos = store_pos + 2;
    let first_sock = args.iter().position(|a| a == "--sock").unwrap();
    assert!(
        parent_pos < first_sock,
        "--parent-store must precede the child socket pairs"
    );

    // Tampered family identity is rejected before any process can spawn.
    let mut bad = plan.clone();
    bad.identity.manifest = fixture.diff_manifest;
    let err = agentvfs::sandbox_runtime_family::memsnap_family_serve_spec(&bad, &bin, &log, None)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest { .. }));
}

// ---------------------------------------------------------------------------
// Real UFFD helpers
// ---------------------------------------------------------------------------

fn uffd_available() -> bool {
    let fd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    let uffd = unsafe { libc::ioctl(fd, 0xAA00, 0) };
    let ok = uffd >= 0;
    if ok {
        unsafe { libc::close(uffd) };
    }
    unsafe { libc::close(fd) };
    ok
}

fn register_uffd(base: u64, len: u64) -> RawFd {
    let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(devfd >= 0, "open /dev/userfaultfd");
    let uffd = unsafe { libc::ioctl(devfd, 0xAA00, 0) };
    assert!(
        uffd >= 0,
        "USERFAULTFD_IOC_NEW: {}",
        std::io::Error::last_os_error()
    );
    unsafe { libc::close(devfd) };
    let mut api = [0u8; 24];
    api[..8].copy_from_slice(&0xAAu64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC018_AA3F, api.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_API: {}", std::io::Error::last_os_error());
    let mut reg = [0u8; 32];
    reg[0..8].copy_from_slice(&base.to_ne_bytes());
    reg[8..16].copy_from_slice(&len.to_ne_bytes());
    reg[16..24].copy_from_slice(&1u64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC020_AA00, reg.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());
    uffd
}

struct ChildMem {
    memfd: RawFd,
    map_len: usize,
    vma_fc: u64,
    vma_be: u64,
    uffd_fc: RawFd,
    uffd_be: RawFd,
}

impl ChildMem {
    fn new(pages: usize) -> Self {
        let len = pages * PAGE;
        let fd = unsafe { libc::memfd_create(c"fc-family-guest-ram".as_ptr(), 0) };
        assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
        assert_eq!(unsafe { libc::ftruncate(fd, len as i64) }, 0);
        let map = || unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            assert_ne!(
                p,
                libc::MAP_FAILED,
                "mmap: {}",
                std::io::Error::last_os_error()
            );
            p as u64
        };
        let vma_fc = map();
        let vma_be = map();
        let uffd_fc = register_uffd(vma_fc, len as u64);
        let uffd_be = register_uffd(vma_be, len as u64);
        Self {
            memfd: fd,
            map_len: len,
            vma_fc,
            vma_be,
            uffd_fc,
            uffd_be,
        }
    }

    fn close_uffds(&mut self) {
        if self.uffd_fc >= 0 {
            unsafe { libc::close(self.uffd_fc) };
            self.uffd_fc = -1;
        }
        if self.uffd_be >= 0 {
            unsafe { libc::close(self.uffd_be) };
            self.uffd_be = -1;
        }
    }
}

impl Drop for ChildMem {
    fn drop(&mut self) {
        self.close_uffds();
        unsafe {
            libc::munmap(self.vma_fc as *mut libc::c_void, self.map_len);
            libc::munmap(self.vma_be as *mut libc::c_void, self.map_len);
            libc::close(self.memfd);
        }
    }
}

fn handshake_child(
    pairs: &[ChildSocketPair],
    child: usize,
    mem: &ChildMem,
    pages: usize,
) -> (UnixStream, UnixStream) {
    let len = (pages * PAGE) as u64;
    let fc = UnixStream::connect(&pairs[child].front).expect("connect child front");
    send_handshake(
        &fc,
        &[RegionMapping {
            base: mem.vma_fc,
            size: len,
            offset: 0,
            granule: PAGE_SIZE,
        }],
        mem.uffd_fc,
    )
    .expect("send front handshake");
    let be = UnixStream::connect(&pairs[child].backend).expect("connect child backend");
    send_handshake(
        &be,
        &[RegionMapping {
            base: mem.vma_be,
            size: len,
            offset: 0,
            granule: PAGE_SIZE,
        }],
        mem.uffd_be,
    )
    .expect("send backend handshake");
    (fc, be)
}

fn rd(vma: u64, offset: u64) -> u8 {
    unsafe { ((vma + offset) as *const u8).read_volatile() }
}

fn rd_with_timeout(vma: u64, offset: u64, timeout: Duration) -> Option<u8> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let value = rd(vma, offset);
        let _ = tx.send(value);
    });
    rx.recv_timeout(timeout).ok()
}

// ---------------------------------------------------------------------------
// Process ownership tests
// ---------------------------------------------------------------------------

#[test]
fn family_serve_starts_ready_and_cleans_up_process_socket_dirs_and_fds() {
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("serve-ready");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve-family.log");
    // Socket parents do not exist yet: the owner creates and cleans them.
    let created_dirs: Vec<PathBuf> = pairs
        .iter()
        .flat_map(|p| {
            [
                p.front.parent().unwrap().to_path_buf(),
                p.backend.parent().unwrap().to_path_buf(),
            ]
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    for dir in &created_dirs {
        assert!(!dir.exists());
    }

    let config = serve_config(&memsnap_binary(), &log);
    let mut serve = MemsnapFamilyServe::spawn(&plan, config).expect("spawn family serve");
    assert_eq!(serve.identity(), &plan.identity);
    let expected_handles: Vec<SandboxHandle> =
        plan.children.iter().map(|c| c.handle.clone()).collect();
    assert_eq!(serve.child_handles(), expected_handles.as_slice());
    assert_eq!(serve.child_sockets(), pairs.as_slice());
    assert_eq!(serve.socket_paths(), plan.socket_paths().as_slice());
    assert!(serve.log_path().exists());
    assert!(serve.log_tail(Some(8)).len() <= 8);
    for pair in &pairs {
        assert!(pair.front.exists(), "front socket missing");
        assert!(pair.backend.exists(), "backend socket missing");
    }
    assert!(serve.is_running().expect("is_running"));
    let identity = serve.process_identity();
    let cmdline = fs::read(format!("/proc/{}/cmdline", identity.pid)).expect("read cmdline");
    let cmdline = String::from_utf8_lossy(&cmdline);
    let expected_pairs: Vec<String> = pairs
        .iter()
        .flat_map(|pair| {
            [
                "--sock".to_string(),
                pair.front.display().to_string(),
                "--backend-sock".to_string(),
                pair.backend.display().to_string(),
            ]
        })
        .collect();
    let cmdline_joined: &str = cmdline.as_ref();
    let tokens: Vec<&str> = cmdline_joined
        .split('\0')
        .filter(|t| !t.is_empty())
        .collect();
    let expected_tokens: Vec<&str> = expected_pairs.iter().map(String::as_str).collect();
    let starts: Vec<usize> = tokens
        .windows(expected_tokens.len())
        .enumerate()
        .filter(|(_, window)| *window == expected_tokens.as_slice())
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        starts.len(),
        1,
        "child pair flags must appear once in plan order: {cmdline_joined}"
    );
    let pair2_front = pairs[1].front.display().to_string();
    let pair2_first = tokens
        .iter()
        .position(|t| *t == pair2_front.as_str())
        .expect("pair 2 front in cmdline");
    assert!(
        starts[0] < pair2_first,
        "child pair flags out of order: {cmdline_joined}"
    );

    // Natural stop: the serve has no peers yet and parks; owner shutdown must
    // terminate it, remove its sockets/dirs and report an exit.
    let report = serve.shutdown().expect("shutdown");
    assert_eq!(report.identity, plan.identity);
    assert!(report.exit.is_some());
    assert_eq!(report.children.len(), 2);
    assert_eq!(report.children[0].handle, children[0]);
    assert_eq!(report.children[1].handle, children[1]);
    assert_process_gone(identity.pid, identity.start_time_ticks);
    assert_paths_absent(&plan.socket_paths());
    for dir in &created_dirs {
        assert!(
            !dir.exists(),
            "created socket dir leaked: {}",
            dir.display()
        );
    }
    assert_no_fd_leaks(&baseline);
}

#[test]
fn dropping_family_serve_kills_process_and_removes_sockets_and_dirs() {
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("serve-drop");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve-family.log");
    let mut serve = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect("spawn family serve");
    let identity = serve.process_identity();
    let socket_paths = serve.socket_paths().to_vec();
    let socket_dirs: Vec<PathBuf> = pairs
        .iter()
        .flat_map(|p| {
            [
                p.front.parent().unwrap().to_path_buf(),
                p.backend.parent().unwrap().to_path_buf(),
            ]
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert!(serve.is_running().expect("running"));
    drop(serve);
    assert_process_gone(identity.pid, identity.start_time_ticks);
    assert_paths_absent(&socket_paths);
    for dir in socket_dirs {
        assert!(
            !dir.exists(),
            "created socket dir leaked: {}",
            dir.display()
        );
    }
    assert_no_fd_leaks(&baseline);
}

#[test]
fn stale_socket_paths_are_cleared_before_serve_bind() {
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("serve-stale");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 1);
    for pair in &pairs {
        for path in pair.paths() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let listener = UnixListener::bind(path).expect("bind stale");
            drop(listener);
            assert!(path.exists());
        }
    }
    let children = vec![handle("sb-c0", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan stale");
    let log = fixture.dir.join("serve-family.log");
    let mut serve = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect("spawn over stale sockets");
    let identity = serve.process_identity();
    assert!(serve.is_running().unwrap());
    let outcome = serve.stop().expect("stop");
    assert!(outcome.already_exited || outcome.term_signal_sent || outcome.kill_signal_sent);
    assert_process_gone(identity.pid, identity.start_time_ticks);
    assert_paths_absent(&plan.socket_paths());
    assert_no_fd_leaks(&baseline);
}

#[test]
fn real_dual_uffd_handshakes_serve_multiple_children_in_pair_order() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("uffd-multi");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve-family.log");
    let mut serve = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect("spawn family serve");
    let identity = serve.process_identity();

    let pages = 3usize;
    let mem0 = ChildMem::new(pages);
    let mem1 = ChildMem::new(pages);
    let (fc0, be0) = handshake_child(&pairs, 0, &mem0, pages);
    let (fc1, be1) = handshake_child(&pairs, 1, &mem1, pages);
    assert!(
        wait_until(Duration::from_secs(5), || {
            let tail = serve.log_tail(None);
            tail.contains("c1 firecracker handshake")
                && tail.contains("c1 backend handshake")
                && tail.contains("c2 firecracker handshake")
                && tail.contains("c2 backend handshake")
        }),
        "family handshake log missing: {}",
        serve.log_tail(None)
    );

    // Only child 0 faults: pair 0's front stream serves slot 0 (0x11), pair
    // 1's streams stay idle. The per-child rollup must attribute the faults
    // to child 1 (1-based pair order), with child 2 at zero.
    assert_eq!(rd(mem0.vma_fc, 0), 0x11, "child 0 front slot 0");
    assert_eq!(rd(mem0.vma_be, PAGE as u64), 0x22, "child 0 backend slot 1");
    // Child 1's separate memfd is filled from the same manifest by its own
    // pair, proving both pairs are bound to distinct listening sockets.
    assert_eq!(
        rd(mem1.vma_fc, 2 * PAGE as u64),
        0x33,
        "child 1 front slot 2"
    );
    assert_eq!(rd(mem1.vma_fc, PAGE as u64), 0x22, "child 1 front slot 1");

    drop((fc0, be0, fc1, be1));
    let exit = serve
        .wait_exit(Duration::from_secs(10))
        .expect("wait exit")
        .expect("all four streams ended; family serve exits");
    assert!(exit.success(), "clean family serve exit: {exit:?}");
    let report = serve.shutdown().expect("shutdown report");
    assert!(report.already_exited);
    assert!(report.sockets_removed <= 4);
    for child in &report.children {
        let stats = child.stats.as_ref().expect("SERVED_CHILD rollup present");
        assert!(stats.faults >= 1, "child {} stats: {stats:?}", child.index);
        assert!(
            stats.bytes >= PAGE as u64,
            "child {} stats: {stats:?}",
            child.index
        );
    }
    let tail = report.log_tail;
    assert!(tail.contains("SERVED_CHILD child=1 "), "{tail}");
    assert!(tail.contains("SERVED_CHILD child=2 "), "{tail}");
    assert!(tail.contains("SERVED_PEER role=firecracker"), "{tail}");
    assert_process_gone(identity.pid, identity.start_time_ticks);
    assert_paths_absent(&plan.socket_paths());
    drop((mem0, mem1));
    assert_no_fd_leaks(&baseline);
}

#[test]
fn per_child_poison_is_isolated_and_sibling_continues_serving() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("uffd-poison");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve-family.log");
    let mut serve = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect("spawn family serve");
    let identity = serve.process_identity();

    // Child 1 registers a 4-page region while the manifest has 3 pages:
    // faulting slot 3 is a fault past the manifest and poisons ONLY child 1.
    let mut mem0 = ChildMem::new(4);
    let mem1 = ChildMem::new(4);
    let (fc0, be0) = handshake_child(&pairs, 0, &mem0, 4);
    let invalid_addr = mem0.vma_fc + 3 * PAGE as u64;
    let invalid_reader = std::thread::spawn(move || rd(invalid_addr, 0));
    // Wait until child 1's streams have been reaped by the coordinator.
    assert!(
        wait_until(Duration::from_secs(5), || {
            let tail = serve.log_tail(None);
            tail.contains("c1 firecracker stream ended") && tail.contains("c1 backend stream ended")
        }),
        "poison stream ends missing: {}",
        serve.log_tail(None)
    );
    assert!(
        serve.is_running().expect("still running"),
        "single child poison must not exit the family serve while sibling may connect"
    );

    // Child 2 connects late and serves normally after child 1's poison.
    let (fc1, be1) = handshake_child(&pairs, 1, &mem1, 4);
    assert_eq!(
        rd_with_timeout(mem1.vma_fc, 2 * PAGE as u64, Duration::from_secs(10)),
        Some(0x33),
        "sibling child 2 must keep serving after child 1 failure"
    );
    assert_eq!(
        rd_with_timeout(mem1.vma_be, 0, Duration::from_secs(10)),
        Some(0x11),
        "sibling child 2 backend must keep serving"
    );

    // Child 1's blocked fault falls through once its test-side uffd copies
    // are released and the worker's uffd is closed.
    mem0.close_uffds();
    let fallthrough = invalid_reader.join().expect("invalid reader");
    assert_eq!(
        fallthrough, 0,
        "poisoned child fault must not be fabricated"
    );

    drop((fc0, be0, fc1, be1));
    let exit = serve
        .wait_exit(Duration::from_secs(10))
        .expect("wait exit")
        .expect("family serve reaps all streams after first error");
    assert!(
        !exit.success(),
        "first child error must surface as failure: {exit:?}"
    );
    let report = serve.shutdown().expect("shutdown report");
    let tail = report.log_tail;
    assert!(tail.contains("c1 firecracker handshake"), "{tail}");
    assert!(tail.contains("c2 firecracker handshake"), "{tail}");
    assert!(
        tail.contains("c2 firecracker stream ended (faults=1")
            && tail.contains("c2 backend stream ended (faults=1"),
        "sibling stream end stats must show it served: {tail}"
    );
    // CLI failed before printing SERVED_CHILD; explicit per-child report shows
    // absent rollups rather than fabricating zeros.
    if let Some(child) = report.children.iter().find(|c| c.index == 1) {
        if let Some(stats) = &child.stats {
            assert!(stats.faults >= 1);
        }
    }
    assert_process_gone(identity.pid, identity.start_time_ticks);
    assert_paths_absent(&plan.socket_paths());
    drop((mem0, mem1));
    assert_no_fd_leaks(&baseline);
}

#[test]
fn per_child_disconnect_keeps_sibling_serving_and_exits_cleanly() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("uffd-disconnect");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve-family.log");
    let mut serve = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect("spawn family serve");
    let identity = serve.process_identity();

    let mem0 = ChildMem::new(3);
    let mem1 = ChildMem::new(3);
    let (fc0, be0) = handshake_child(&pairs, 0, &mem0, 3);
    assert!(
        wait_until(Duration::from_secs(5), || {
            let tail = serve.log_tail(None);
            tail.contains("c1 firecracker handshake") && tail.contains("c1 backend handshake")
        }),
        "child 1 handshakes missing: {}",
        serve.log_tail(None)
    );
    // Disconnect only child 1's backend stream: its firecracker stream (and
    // every sibling stream) must keep serving.
    drop(be0);
    assert!(
        wait_until(Duration::from_secs(5), || {
            serve.log_tail(None).contains("c1 backend stream ended")
        }),
        "child 1 backend disconnect not reaped: {}",
        serve.log_tail(None)
    );
    assert_eq!(
        rd_with_timeout(mem0.vma_fc, 0, Duration::from_secs(10)),
        Some(0x11),
        "child 1 firecracker stream survives a backend-only disconnect"
    );
    drop(fc0);
    assert!(
        wait_until(Duration::from_secs(5), || {
            serve.log_tail(None).contains("c1 firecracker stream ended")
        }),
        "child 1 firecracker disconnect not reaped: {}",
        serve.log_tail(None)
    );
    assert!(
        serve.is_running().expect("still running"),
        "child 1's disconnect must not terminate the family serve"
    );

    let (fc1, be1) = handshake_child(&pairs, 1, &mem1, 3);
    assert_eq!(
        rd_with_timeout(mem1.vma_fc, 2 * PAGE as u64, Duration::from_secs(10)),
        Some(0x33),
        "child 2 continues serving after child 1 disconnects"
    );
    drop((fc1, be1));
    let exit = serve
        .wait_exit(Duration::from_secs(10))
        .expect("wait exit")
        .expect("both children's pairs were established; serve exits");
    assert!(
        exit.success(),
        "disconnect-only family exits cleanly: {exit:?}"
    );
    let report = serve.shutdown().expect("shutdown report");
    let child1 = report.children.iter().find(|c| c.index == 0).unwrap();
    let child2 = report.children.iter().find(|c| c.index == 1).unwrap();
    let stats1 = child1.stats.as_ref().expect("child 1 rollup");
    assert!(
        stats1.faults >= 1,
        "child 1 firecracker stream served before disconnect: {stats1:?}"
    );
    let stats2 = child2.stats.as_ref().expect("child 2 rollup");
    assert!(stats2.faults >= 1, "child 2 stats: {stats2:?}");
    assert!(stats2.pages >= 1);
    assert!(
        report
            .log_tail
            .contains("c1 backend stream ended (faults=0 pages=0 bytes=0)"),
        "{}",
        report.log_tail
    );
    assert!(
        report.log_tail.contains("c1 firecracker stream ended"),
        "{}",
        report.log_tail
    );
    assert!(
        report.log_tail.contains("c2 firecracker stream ended"),
        "{}",
        report.log_tail
    );
    assert_process_gone(identity.pid, identity.start_time_ticks);
    assert_paths_absent(&plan.socket_paths());
    drop((mem0, mem1));
    assert_no_fd_leaks(&baseline);
}

#[test]
fn early_child_death_before_handshake_keeps_sibling_serving_and_owner_reaps() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("uffd-early-death");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve-family.log");
    let mut serve = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect("spawn family serve");
    let identity = serve.process_identity();

    // Child 1 connects its front socket and dies before handshaking.
    {
        let dead = UnixStream::connect(&pairs[0].front).expect("connect dead child");
        drop(dead);
    }
    assert!(
        wait_until(Duration::from_secs(5), || {
            serve
                .log_tail(None)
                .contains("c1 firecracker peer went away before its handshake")
        }),
        "dead child handshake log missing: {}",
        serve.log_tail(None)
    );

    let mem1 = ChildMem::new(3);
    let (fc1, be1) = handshake_child(&pairs, 1, &mem1, 3);
    assert_eq!(
        rd_with_timeout(mem1.vma_fc, 0, Duration::from_secs(10)),
        Some(0x11),
        "healthy sibling serves despite child 1 dying early"
    );
    drop((fc1, be1));
    // Child 1 never established a pair: the family coordinator parks by
    // design until its owner terminates it.
    assert_eq!(
        serve.wait_exit(Duration::from_millis(300)).expect("wait"),
        None,
        "serve must park while an expected child role never connected"
    );
    assert!(serve.is_running().expect("still alive"));

    let outcome = serve.stop().expect("owner stop");
    assert!(
        outcome.term_signal_sent || outcome.kill_signal_sent || outcome.already_exited,
        "stop outcome: {outcome:?}"
    );
    let report = serve.shutdown().expect("shutdown report");
    assert!(report.exit.is_some());
    assert_process_gone(identity.pid, identity.start_time_ticks);
    assert_paths_absent(&plan.socket_paths());
    drop(mem1);
    assert_no_fd_leaks(&baseline);
}

// ---------------------------------------------------------------------------
// Startup failure / bounded logs / collisions
// ---------------------------------------------------------------------------

#[test]
fn startup_early_exit_and_ready_timeout_clean_up_processes_sockets_and_fds() {
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("startup-fail");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let socket_paths = plan.socket_paths();

    // 1. Early exit before binding any socket; bounded stderr tail included.
    let pidfile = fixture.dir.join("early.pid");
    let script = fixture.dir.write_script(
        "fake-early-exit.sh",
        &format!(
            "#!/bin/sh\necho $$ > '{}'\ni=0\nwhile [ $i -lt 200 ]; do echo \"line-$i-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" >&2; i=$((i+1)); done\necho TAIL_MARKER >&2\nexit 7\n",
            pidfile.display()
        ),
    );
    let log = fixture.dir.join("early.log");
    let config = serve_config(&script, &log)
        .with_ready_timeout_ms(2_000)
        .with_max_log_tail_bytes(128);
    let err = MemsnapFamilyServe::spawn(&plan, config).expect_err("early exit must fail");
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(text.contains("not ready"), "{text}");
    assert!(
        text.contains("TAIL_MARKER"),
        "bounded log tail missing marker: {text}"
    );
    assert!(
        !text.contains("line-0-"),
        "log tail was not bounded: {text}"
    );
    let tail = read_bounded_family_log_tail(&log, 64);
    assert!(
        tail.len() <= 64,
        "bounded log tail exceeded 64 bytes: {}",
        tail.len()
    );
    assert!(wait_until(Duration::from_secs(2), || {
        if let Ok(pid) = fs::read_to_string(&pidfile) {
            let pid = pid.trim().parse::<u32>().unwrap_or(0);
            pid == 0 || !Path::new(&format!("/proc/{pid}")).exists()
        } else {
            false
        }
    }));
    assert_paths_absent(&socket_paths);
    assert_no_fd_leaks(&baseline);

    // 2. Readiness timeout kills the process group and cleans up.
    let slow_pidfile = fixture.dir.join("slow.pid");
    let slow = fixture.dir.write_script(
        "fake-slow.sh",
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nwhile :; do sleep 1; done\n",
            slow_pidfile.display()
        ),
    );
    let log = fixture.dir.join("slow.log");
    let config = serve_config(&slow, &log)
        .with_ready_timeout_ms(150)
        .with_poll_interval_ms(20);
    let err = MemsnapFamilyServe::spawn(&plan, config).expect_err("timeout must fail");
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );
    assert!(
        wait_until(Duration::from_secs(2), || slow_pidfile.exists()),
        "slow helper never wrote its pidfile"
    );
    let slow_pid: u32 = fs::read_to_string(&slow_pidfile)
        .expect("pidfile written")
        .trim()
        .parse()
        .expect("pid");
    assert!(
        wait_until(Duration::from_secs(3), || {
            !Path::new(&format!("/proc/{slow_pid}")).exists()
        }),
        "timed-out serve process {slow_pid} leaked"
    );
    assert_paths_absent(&socket_paths);
    assert_no_fd_leaks(&baseline);

    // 3. A fake that binds one socket and exits still leaves no socket behind.
    let bind_pidfile = fixture.dir.join("bind.pid");
    let front = pairs[0].front.display().to_string();
    let script = fixture.dir.write_script(
        "fake-bind-exit.py",
        &format!(
            "#!/usr/bin/env python3\nimport os, socket, sys\np = {front:?}\nos.makedirs(os.path.dirname(p), exist_ok=True)\ns = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\ns.bind(p)\ns.listen(1)\nopen({pidfile:?}, 'w').write(str(os.getpid()))\nsys.stderr.write('BOUND_THEN_DIED\\n')\nsys.stderr.flush()\nsys.exit(9)\n",
            front = front,
            pidfile = bind_pidfile.display().to_string(),
        ),
    );
    let log = fixture.dir.join("bind.log");
    let err = MemsnapFamilyServe::spawn(
        &plan,
        serve_config(&script, &log).with_ready_timeout_ms(2_000),
    )
    .expect_err("bound-then-exit must fail readiness");
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("BOUND_THEN_DIED"), "{err}");
    assert_paths_absent(&socket_paths);
    assert_no_fd_leaks(&baseline);
}

#[test]
fn spawn_rechecks_manifest_identity_and_live_socket_collisions_before_spawning() {
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("spawn-preflight");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 1);
    let children = vec![handle("sb-c0", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let log = fixture.dir.join("serve.log");

    // A live socket created after planning is rejected before any spawn.
    fs::create_dir_all(pairs[0].front.parent().unwrap()).unwrap();
    let live = UnixListener::bind(&pairs[0].front).expect("bind live contract");
    let err = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect_err("live socket collision must fail");
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("live"), "{err}");
    assert!(pairs[0].front.exists(), "live socket must not be removed");
    assert!(
        !log.exists(),
        "no process was spawned, so no log should exist"
    );
    drop(live);
    fs::remove_file(&pairs[0].front).unwrap();

    // A store whose manifest pairing no longer validates fails before spawn.
    let version = fixture.store.join("version");
    fs::rename(&version, fixture.store.join("version.bak")).unwrap();
    let err = MemsnapFamilyServe::spawn(&plan, serve_config(&memsnap_binary(), &log))
        .expect_err("manifest revalidation must fail");
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );
    assert_paths_absent(&plan.socket_paths());
    assert_no_fd_leaks(&baseline);
    fs::rename(fixture.store.join("version.bak"), &version).unwrap();
}

#[test]
fn prevalidated_spawn_skips_store_recheck_while_standalone_spawn_rechecks() {
    let _guard = serial_guard();
    let baseline = snapshot_fds();
    let fixture = store_fixture("prevalidated-spawn");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 1);
    let children = vec![handle("sb-c0", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    let script = fixture.dir.write_script(
        "fake-prevalidated.py",
        &format!(
            "#!/usr/bin/env python3\nimport os, socket, time\nsockets=[]\nfor path in [{front:?}, {back:?}]:\n os.makedirs(os.path.dirname(path), exist_ok=True)\n s=socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n s.bind(path)\n s.listen(1)\n sockets.append(s)\nwhile True: time.sleep(1)\n",
            front = pairs[0].front.display().to_string(),
            back = pairs[0].backend.display().to_string(),
        ),
    );
    let log = fixture.dir.join("serve.log");
    let version = fixture.store.join("version");
    fs::rename(&version, fixture.store.join("version.bak")).unwrap();
    let err = MemsnapFamilyServe::spawn(&plan, serve_config(&script, &log))
        .expect_err("standalone spawn must revalidate the store");
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );
    let mut serve = MemsnapFamilyServe::spawn_with_post_spawn_prevalidated(
        &plan,
        serve_config(&script, &log),
        |_| Ok(()),
    )
    .map_err(|failure| failure.error)
    .expect("prevalidated spawn must trust the caller's completed validation");
    serve.stop().expect("stop prevalidated fake serve");
    serve.shutdown().expect("shutdown prevalidated fake serve");
    assert_no_fd_leaks(&baseline);
    fs::rename(fixture.store.join("version.bak"), version).unwrap();
}

#[test]
fn family_serve_child_outcomes_are_explicit_and_bounded() {
    let _guard = serial_guard();
    let fixture = store_fixture("outcomes");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 3);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1), handle("sb-c2", 1)];
    let plan = plan_for(&fixture, &checkpoint, &children, &pairs, None).expect("plan");
    assert!(plan
        .children
        .iter()
        .all(|child| child.outcome == ForkChildOutcome::Planned));

    let stats = agentvfs::sandbox_runtime_family::parse_served_child_stats(
        "noise\nSERVED_CHILD child=1 faults=2 pages=3 bytes=12288 extents=1\nSERVED_CHILD child=3 faults=0 pages=0 bytes=0 extents=0\nSERVED bytes=12288\n",
    );
    assert_eq!(stats.len(), 2);
    assert_eq!(stats[&0].faults, 2);
    assert_eq!(stats[&0].bytes, 12288);
    assert_eq!(stats[&2].faults, 0);
    assert!(
        !stats.contains_key(&1),
        "missing trailing child is explicit None"
    );

    // Bounded tail reads clamp at the documented hard cap.
    let log = fixture.dir.join("big.log");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log)
        .unwrap();
    file.write_all(&vec![b'x'; MAX_FAMILY_SERVE_LOG_TAIL_BYTES + 1000])
        .unwrap();
    file.flush().unwrap();
    let tail = read_bounded_family_log_tail(&log, MAX_FAMILY_SERVE_LOG_TAIL_BYTES * 4);
    assert!(tail.len() <= MAX_FAMILY_SERVE_LOG_TAIL_BYTES);
}

fn seed_sparse_diff_depth(
    mem: &mut MemStore,
    depth: u32,
    parent_manifest: Hash,
    fs_root: Hash,
    branch: &str,
    fills: &[u8],
    vmstate: &[u8],
) -> (Hash, Hash) {
    mem.write_record(b"chunk", &zero_body())
        .expect("zero chunk");
    let mut nonzero_runs = Vec::new();
    let mut zero_runs = Vec::new();
    let mut hashes = Vec::new();
    for (slot, fill) in fills.iter().enumerate() {
        if *fill == 0 {
            if zero_runs
                .last()
                .is_some_and(|r: &SparseRun| r.start + r.len == slot as u64)
            {
                zero_runs.last_mut().unwrap().len += 1;
            } else {
                zero_runs.push(SparseRun {
                    start: slot as u64,
                    len: 1,
                });
            }
        } else {
            let hash = mem
                .write_record(b"chunk", &chunk_body(&fill_page(*fill, slot as u8)))
                .expect("diff chunk");
            if nonzero_runs
                .last()
                .is_some_and(|r: &SparseRun| r.start + r.len == slot as u64)
            {
                nonzero_runs.last_mut().unwrap().len += 1;
            } else {
                nonzero_runs.push(SparseRun {
                    start: slot as u64,
                    len: 1,
                });
            }
            hashes.push(hash);
        }
    }
    let tail_hash = mem
        .write_record(b"mtail", &tail_body(vmstate))
        .expect("diff mtail");
    let sparse = SparseManifest {
        depth,
        parent: parent_manifest,
        section_id: depth,
        instance_id: depth + 1,
        version_id: depth + 2,
        block: SparseBlock {
            name: b"fc-mem".to_vec(),
            used_length: (fills.len() * PAGE) as u64,
            nonzero_runs,
            hashes,
            zero_runs,
        },
        tail_hash,
        branch: branch.to_string(),
        fs_root,
    };
    let mbody = encode_sparse_manifest(&sparse).expect("encode sparse manifest");
    let mhash = mem.write_record(b"mman", &mbody).expect("diff mman");
    mem.note_mem_anchor(&fs_root, &mhash).expect("anchor diff");
    mem.commit().expect("commit diff");
    (mhash, tail_hash)
}

#[test]
fn layered_validate_and_plan_accept_parent_layer_manifests_and_nested_chain() {
    let _guard = serial_guard();
    let dir = TestDir::new("layered-family");
    let parent_store = dir.join("parent-store");
    let child_store = dir.join("child-store");
    let grand_store = dir.join("grand-store");
    let mem_bytes = (3 * PAGE) as u64;

    let parent_tree = Hash([0x10; 32]);
    let child_tree = Hash([0x20; 32]);
    let grand_tree = Hash([0x30; 32]);
    let (parent_commit, parent_manifest) = {
        let (objects, mut mem) = init_pack_store(&parent_store);
        let (manifest, _tail) = seed_dense_manifest(
            &mut mem,
            parent_tree,
            "main",
            &[0x11, 0x22, 0x33],
            b"parent-vmstate",
        );
        let commit = write_commit(
            &objects,
            "main",
            parent_tree,
            Vec::new(),
            manifest,
            mem_bytes,
            1,
        );
        (commit, manifest)
    };

    let (child_commit, child_manifest) = {
        let (objects, mut mem) = init_pack_store(&child_store);
        let (manifest, _tail) = seed_sparse_diff_depth(
            &mut mem,
            1,
            parent_manifest,
            child_tree,
            "main",
            &[0x44, 0x00, 0x00],
            b"child-vmstate",
        );
        let commit = write_commit(
            &objects,
            "main",
            child_tree,
            vec![parent_commit],
            manifest,
            mem_bytes,
            2,
        );
        (commit, manifest)
    };

    let (grand_commit, grand_manifest) = {
        let (objects, mut mem) = init_pack_store(&grand_store);
        let (manifest, _tail) = seed_sparse_diff_depth(
            &mut mem,
            2,
            child_manifest,
            grand_tree,
            "main",
            &[0x00, 0x55, 0x00],
            b"grand-vmstate",
        );
        let commit = write_commit(
            &objects,
            "main",
            grand_tree,
            vec![child_commit],
            manifest,
            mem_bytes,
            3,
        );
        (commit, manifest)
    };

    // A parent-layer commit/manifest validates only when its parent layer is
    // supplied; single-store validation fails closed.
    let parent_checkpoint = CheckpointRef {
        commit: parent_commit,
        manifest: Some(parent_manifest),
        generation: 1,
    };
    assert!(validate_landed_fork_checkpoint(&child_store, &parent_checkpoint).is_err());
    let parent_validated = validate_landed_fork_checkpoint_layered(
        &child_store,
        std::slice::from_ref(&parent_store),
        &parent_checkpoint,
    )
    .expect("parent-layer manifest validates through the child layer");
    assert_eq!(parent_validated.manifest(), parent_manifest);
    assert_eq!(parent_validated.tree(), parent_tree);

    // Nested two-layer chain: grandchild manifest -> child manifest -> parent
    // manifest and chunks across all three stores.
    let grand_checkpoint = CheckpointRef {
        commit: grand_commit,
        manifest: Some(grand_manifest),
        generation: 1,
    };
    let grand_layers = vec![child_store.clone(), parent_store.clone()];
    assert!(validate_landed_fork_checkpoint(&grand_store, &grand_checkpoint).is_err());
    let grand_validated =
        validate_landed_fork_checkpoint_layered(&grand_store, &grand_layers, &grand_checkpoint)
            .expect("nested layered manifest validates");
    assert_eq!(grand_validated.manifest(), grand_manifest);
    assert_eq!(grand_validated.manifest_depth(), 2);
    // Missing parent layer fails closed.
    assert!(validate_landed_fork_checkpoint_layered(
        &grand_store,
        std::slice::from_ref(&child_store),
        &grand_checkpoint
    )
    .is_err());

    let pairs = make_pairs(&dir, 1);
    let children = [handle("sb-grand-child", 1)];
    let parent = handle("sb-grand-parent", 1);
    let committed = vec![grand_checkpoint.clone()];
    let request = ForkFamilyRequest {
        op_id: &op_id(),
        parent: &parent,
        store: &grand_store,
        parent_stores: &grand_layers,
        state: SandboxState::Running,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &committed,
        boundaries_blocked: false,
        busy: false,
        checkpoint: &grand_validated,
        children: &children,
        child_socket_pairs: &pairs,
    };
    let plan = plan_fork_family(&request).expect("nested layered family plan");
    assert_eq!(plan.parent_stores, grand_layers);
    let bin = memsnap_binary();
    let log = dir.join("serve-family.log");
    let spec = agentvfs::sandbox_runtime_family::memsnap_family_serve_spec(&plan, &bin, &log, None)
        .expect("layered spec");
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let store_pos = args.iter().position(|a| a == "--store").unwrap();
    assert_eq!(args[store_pos + 1], grand_store.display().to_string());
    assert_eq!(args[store_pos + 2], "--parent-store");
    assert_eq!(args[store_pos + 3], child_store.display().to_string());
    assert_eq!(args[store_pos + 4], "--parent-store");
    assert_eq!(args[store_pos + 5], parent_store.display().to_string());

    // Spawn validates the layered checkpoint against the supplied chain
    // before touching sockets/logs; a missing layer fails closed.
    let mut missing_layer_plan = plan.clone();
    missing_layer_plan.parent_stores = vec![dir.join("absent-layer")];
    let err = MemsnapFamilyServe::spawn(&missing_layer_plan, serve_config(&bin, &log))
        .expect_err("missing parent layer must fail spawn validation");
    assert!(
        err.to_string().contains("fork parent memory store")
            || err.to_string().contains("open fork parent")
            || err.to_string().contains("manifest"),
        "{err}"
    );
    assert!(
        !log.exists(),
        "rejected layered spawn must not create a log"
    );
    assert_paths_absent(&plan.socket_paths());
    let _ = (parent_commit, child_commit, grand_manifest);
}

#[test]
fn family_serve_spec_emits_repeated_parent_stores() {
    let _guard = serial_guard();
    let fixture = store_fixture("spec-repeated-parents");
    let checkpoint = validate_landed_fork_checkpoint(&fixture.store, &fixture.root_checkpoint)
        .expect("validate root");
    let pairs = make_pairs(&fixture.dir, 2);
    let children = vec![handle("sb-c0", 1), handle("sb-c1", 1)];
    let parent = handle("sb-parent", 1);
    let committed = vec![fixture.root_checkpoint.clone()];
    let parent_a = fixture.dir.join("parent-a");
    let parent_b = fixture.dir.join("parent-b");
    let parents = vec![parent_a.clone(), parent_b.clone()];
    let plan = plan_fork_family(&ForkFamilyRequest {
        op_id: &op_id(),
        parent: &parent,
        store: &fixture.store,
        parent_stores: &parents,
        state: SandboxState::Running,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &committed,
        boundaries_blocked: false,
        busy: false,
        checkpoint: &checkpoint,
        children: &children,
        child_socket_pairs: &pairs,
    })
    .expect("repeated layered plan");
    assert_eq!(plan.parent_stores, vec![parent_a.clone(), parent_b.clone()]);
    let bin = memsnap_binary();
    let log = fixture.dir.join("serve-family.log");
    let spec = agentvfs::sandbox_runtime_family::memsnap_family_serve_spec(&plan, &bin, &log, None)
        .expect("spec");
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let store_pos = args.iter().position(|a| a == "--store").unwrap();
    assert_eq!(args[store_pos + 2], "--parent-store");
    assert_eq!(args[store_pos + 3], parent_a.display().to_string());
    assert_eq!(args[store_pos + 4], "--parent-store");
    assert_eq!(args[store_pos + 5], parent_b.display().to_string());
    // Duplicate parent layer rejected.
    let dup = vec![parent_a.clone(), parent_a.clone()];
    let err = plan_fork_family(&ForkFamilyRequest {
        parent_stores: &dup,
        ..ForkFamilyRequest {
            op_id: &op_id(),
            parent: &parent,
            store: &fixture.store,
            parent_stores: &parents,
            state: SandboxState::Running,
            capture_mode: CaptureMode::LiveDeferred,
            pending: None,
            committed_checkpoints: &committed,
            boundaries_blocked: false,
            busy: false,
            checkpoint: &checkpoint,
            children: &children,
            child_socket_pairs: &pairs,
        }
    })
    .unwrap_err();
    assert!(
        matches!(err, RuntimeError::InvalidRequest { .. }),
        "{err:?}"
    );
}

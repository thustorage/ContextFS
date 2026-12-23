//! Phase 3 fork-family boundary for the synchronous Firecracker Runtime.
//!
//! This module owns the fork-family planning and family `memsnap serve`
//! boundaries consumed by the Runtime fork integration in
//! `sandbox_runtime_fc`:
//!
//! - typed fork-family planning from a validated landed FC `live_deferred`
//!   root/Diff checkpoint: bounded children/handles/generations, ordered and
//!   unique child dual-UFFD socket pairs, deterministic family identity and
//!   explicit per-child outcomes;
//! - ownership of one `memsnap serve --firecracker` family process over the
//!   existing repeated `--sock`/`--backend-sock` protocol: [`ProcessSpec`]
//!   construction in exact child-pair order, [`ProcessSupervisor`] lifetime,
//!   bounded readiness/log tails, manifest identity revalidation, and full
//!   process/socket cleanup on every exit path.
//!
//! Planning is pure apart from read-only checkpoint validation and socket
//! collision probing. Serving processes are never started without first
//! revalidating the committed landed checkpoint from CAS: a pending/uncertain
//! capture, an `fs_only` sandbox, an uncommitted checkpoint, a non-Firecracker
//! commit, a broken memory closure or a manifest/identity mismatch fails
//! closed before any process or socket exists. Memory algorithms and wire
//! protocols stay in `memsnap`/`memserve_fc`; this module only sequences the
//! existing family CLI flags and observes their documented `SERVED_CHILD`
//! rollups (including zero rows for children that never established a
//! stream).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::commit::{RuntimeCompat, COMMIT_TAG};
use crate::cow::{CowTemplate, COW_LOWER_FD};
use crate::hash::{hash_to_hex, Hash};
use crate::memserve;
use crate::memsnap::{
    verify_memory_closure, ManifestHead, MANIFEST_MAX_DEPTH, MANIFEST_VERSION_FC,
    MANIFEST_VERSION_FC_SPARSE, PAGE_SIZE,
};
use crate::object_store::ObjectStore;
use crate::pack_store::MemStore;
use crate::sandbox_runtime::sandbox_runtime_fc::{
    MEMSERVE_SOCK_ENV, SERVE_BACKEND_SOCKET_NAME, SERVE_FRONT_SOCKET_NAME,
};
use crate::sandbox_runtime::{
    CaptureMode, CheckpointRef, ChildForkOutcome, ChildForkResult, FamilyServeIdentity,
    ForkReceipt, KillEscalation, OperationContext, OperationId, OperationKind, PendingCapture,
    ResumeToken, RuntimeConfigV1, RuntimeError, SandboxHandle, SandboxState, TimeoutSettings,
    MAX_PARENT_CHAIN_DEPTH,
};
use crate::sandbox_runtime_process::{
    clear_stale_socket, probe_unix_socket, validate_socket_path, ExitInfo, ProcessHandle,
    ProcessIdentity, ProcessSpec, ProcessSupervisor, ReadyInfo, ReadyPolicy, SocketProbe,
    StdioSpec, StopOutcome, StopPolicy,
};

/// Hard cap on one fork family's child count (and therefore on its `2N`
/// listener pairs, log attribution rows and per-child outcome slots).
pub const MAX_FORK_FAMILY_CHILDREN: usize = 64;
/// Protocol bound for handle generations carried by family plans. Existing
/// `SandboxHandle::validate` rejects generation 0; family planning also
/// refuses values outside the bounded 32-bit range so plans/receipts stay
/// serializable within the runtime's validated identifier bounds.
pub const MAX_FORK_FAMILY_GENERATION: u64 = u32::MAX as u64;
/// Hard cap on the family serve log tail read for readiness errors, shutdown
/// reports and per-child `SERVED_CHILD` parsing.
pub const MAX_FAMILY_SERVE_LOG_TAIL_BYTES: usize = 64 * 1024;
/// Default family serve log leaf name (inside the fork operation dir).
pub const FAMILY_SERVE_LOG_FILE: &str = "serve-family.log";
/// Readiness phase name for a `memsnap` family serve process.
pub const FAMILY_SERVE_READY_PHASE: &str = "memsnap-family-serve-ready";
/// Ambient threaded-serve switch: family mode requires the threaded
/// coordinator, so the owner removes an inherited `=0` opt-out.
const SERVE_THREADS_ENV: &str = "AGENTVFS_FC_SERVE_THREADS";

fn invalid(reason: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidRequest {
        reason: reason.into(),
    }
}

fn fork_invalid_state(state: SandboxState, reason: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidState {
        state,
        operation: OperationKind::Fork,
        reason: reason.into(),
    }
}

fn validate_plan_generation(handle: &SandboxHandle, label: &str) -> Result<(), RuntimeError> {
    handle.validate()?;
    if handle.generation > MAX_FORK_FAMILY_GENERATION {
        return Err(invalid(format!(
            "{label} generation {} exceeds the family bound {MAX_FORK_FAMILY_GENERATION}",
            handle.generation
        )));
    }
    Ok(())
}

fn check_store_path(path: &Path, label: &str) -> Result<(), RuntimeError> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Err(invalid(format!("{label} must not be empty")));
    }
    if bytes.contains(&0) {
        return Err(invalid(format!("{label} must not contain NUL")));
    }
    // RuntimeConfigV1 requires absolute store/parent_store paths. A relative
    // path would be resolved against the Runtime process cwd during
    // validation and against the serve's current_dir after spawn, which may
    // differ: reject it at every boundary instead of silently retargeting.
    if !path.is_absolute() {
        return Err(invalid(format!(
            "{label} must be absolute (matching RuntimeConfigV1 store paths): {}",
            path.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Landed root/Diff checkpoint validation
// ---------------------------------------------------------------------------

/// Shape of a validated landed Firecracker live-deferred memory manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ForkCheckpointShape {
    /// Dense v3 FC manifest, depth 0, no parent (parentless root or a dense
    /// flattened Diff).
    Dense,
    /// Sparse v4 FC Diff linked to its parent manifest at `depth >= 1`.
    Sparse { parent: Hash },
}

/// Proof-carrying metadata for one validated landed FC `live_deferred`
/// checkpoint (root or Diff). Constructed only by
/// [`validate_landed_fork_checkpoint`]; fields are read through accessors so
/// callers cannot fabricate a plan around an unverified manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkCheckpointProof {
    CompleteClosure,
    Publication,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LandedForkCheckpoint {
    checkpoint: CheckpointRef,
    tree: Hash,
    manifest_version: u32,
    manifest_depth: u32,
    shape: ForkCheckpointShape,
    fs_root: Hash,
    tail_hash: Hash,
    page_count: u64,
    mem_size: u64,
    closure_records: usize,
    runtime_compat: RuntimeCompat,
    proof: ForkCheckpointProof,
}

impl LandedForkCheckpoint {
    pub fn checkpoint(&self) -> &CheckpointRef {
        &self.checkpoint
    }

    pub fn commit(&self) -> Hash {
        self.checkpoint.commit
    }

    pub fn manifest(&self) -> Hash {
        self.checkpoint
            .manifest
            .expect("validated fork checkpoint always names a manifest")
    }

    pub fn tree(&self) -> Hash {
        self.tree
    }

    pub fn manifest_version(&self) -> u32 {
        self.manifest_version
    }

    pub fn manifest_depth(&self) -> u32 {
        self.manifest_depth
    }

    pub fn shape(&self) -> &ForkCheckpointShape {
        &self.shape
    }

    pub fn fs_root(&self) -> Hash {
        self.fs_root
    }

    pub fn tail_hash(&self) -> Hash {
        self.tail_hash
    }

    pub fn page_count(&self) -> u64 {
        self.page_count
    }

    pub fn mem_size(&self) -> u64 {
        self.mem_size
    }

    pub fn closure_records(&self) -> usize {
        self.closure_records
    }

    pub fn proof(&self) -> ForkCheckpointProof {
        self.proof
    }

    pub fn runtime_compat(&self) -> &RuntimeCompat {
        &self.runtime_compat
    }

    /// Construct proof from a publication that has already verified the
    /// complete memory closure, rather than reopening and revalidating it.
    pub fn from_published(
        checkpoint: CheckpointRef,
        tree: Hash,
        head: ManifestHead,
        runtime_compat: RuntimeCompat,
    ) -> Result<Self, RuntimeError> {
        if !head.is_fc() || head.block_count != 1 || head.page_count == 0 {
            return Err(invalid(
                "published fork manifest is not a single-block FC manifest",
            ));
        }
        if head.depth > MAX_PARENT_CHAIN_DEPTH {
            return Err(invalid(
                "published fork manifest exceeds the parent-chain bound",
            ));
        }
        let shape = match head.version {
            MANIFEST_VERSION_FC if head.depth == 0 && head.parent.is_none() => {
                ForkCheckpointShape::Dense
            }
            MANIFEST_VERSION_FC_SPARSE if head.depth > 0 => {
                let parent = head
                    .parent
                    .ok_or_else(|| invalid("published sparse fork manifest has no parent"))?;
                if parent.is_zero() {
                    return Err(invalid("published sparse fork manifest has a zero parent"));
                }
                ForkCheckpointShape::Sparse { parent }
            }
            _ => return Err(invalid("published fork manifest has inconsistent shape")),
        };
        if tree != head.fs_root {
            return Err(invalid("published fork checkpoint tree/manifest mismatch"));
        }
        let mem_size = head
            .page_count
            .checked_mul(PAGE_SIZE)
            .ok_or_else(|| invalid("published fork manifest page space overflows"))?;
        let validated = Self {
            checkpoint,
            tree: head.fs_root,
            manifest_version: head.version,
            manifest_depth: head.depth,
            shape,
            fs_root: head.fs_root,
            tail_hash: head.tail_hash,
            page_count: head.page_count,
            mem_size,
            closure_records: 0,
            runtime_compat,
            proof: ForkCheckpointProof::Publication,
        };
        validated.validate()?;
        Ok(validated)
    }

    /// Self-consistency check for a validated checkpoint token.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        self.checkpoint.validate()?;
        let Some(manifest) = self.checkpoint.manifest else {
            return Err(invalid(
                "fork parent checkpoint requires a landed memory manifest",
            ));
        };
        if manifest.is_zero() {
            return Err(invalid("fork parent manifest must be non-zero"));
        }
        if self.tree != self.fs_root {
            return Err(invalid(format!(
                "fork checkpoint tree {} != manifest fs_root {}",
                hash_to_hex(&self.tree),
                hash_to_hex(&self.fs_root)
            )));
        }
        if self.page_count == 0 {
            return Err(invalid("fork manifest page count must be non-zero"));
        }
        let expected_mem = self
            .page_count
            .checked_mul(PAGE_SIZE)
            .ok_or_else(|| invalid("fork manifest page space overflows"))?;
        if self.mem_size != expected_mem {
            return Err(invalid(format!(
                "fork manifest mem_size {} != pages*{PAGE_SIZE} {expected_mem}",
                self.mem_size
            )));
        }
        if self.runtime_compat.mem_bytes != self.mem_size {
            return Err(invalid(format!(
                "fork runtime compat mem_bytes {} != manifest mem_size {}",
                self.runtime_compat.mem_bytes, self.mem_size
            )));
        }
        if self.runtime_compat.vmm != "firecracker" {
            return Err(invalid(format!(
                "fork checkpoint runtime compat vmm {:?} is not firecracker",
                self.runtime_compat.vmm
            )));
        }
        match &self.shape {
            ForkCheckpointShape::Dense => {
                if self.manifest_version != MANIFEST_VERSION_FC || self.manifest_depth != 0 {
                    return Err(invalid(format!(
                        "dense fork manifest requires v3/depth 0, got v{}/depth {}",
                        self.manifest_version, self.manifest_depth
                    )));
                }
            }
            ForkCheckpointShape::Sparse { parent } => {
                if self.manifest_version != MANIFEST_VERSION_FC_SPARSE
                    || self.manifest_depth == 0
                    || self.manifest_depth > MANIFEST_MAX_DEPTH
                {
                    return Err(invalid(format!(
                        "sparse fork manifest requires v4/depth 1..={MANIFEST_MAX_DEPTH}, got v{}/depth {}",
                        self.manifest_version, self.manifest_depth
                    )));
                }
                if parent.is_zero() {
                    return Err(invalid("sparse fork manifest parent must be non-zero"));
                }
            }
        }
        if self.closure_records == 0 && self.proof == ForkCheckpointProof::CompleteClosure {
            return Err(invalid("fork manifest closure record count is zero"));
        }
        Ok(())
    }

    /// Revalidate this checkpoint token against the store and require exact
    /// field equality (manifest identity, closure, commit pairing, compat).
    pub fn validate_against_store(&self, store: &Path) -> Result<(), RuntimeError> {
        self.validate_against_store_layered(store, &[])
    }

    /// Layered revalidation: the primary store plus nearest-first read-only
    /// parent layers resolve commit, manifest head and memory closure.
    pub fn validate_against_store_layered(
        &self,
        store: &Path,
        parent_stores: &[PathBuf],
    ) -> Result<(), RuntimeError> {
        let mut current =
            validate_landed_fork_checkpoint_layered(store, parent_stores, &self.checkpoint)?;
        if self.proof == ForkCheckpointProof::Publication {
            current.proof = ForkCheckpointProof::Publication;
            current.closure_records = 0;
        }
        if current != *self {
            return Err(invalid(format!(
                "fork manifest identity mismatch in store {}: planned manifest {} (depth {}, fs_root {}) vs store manifest {} (depth {}, fs_root {})",
                store.display(),
                hash_to_hex(&self.manifest()),
                self.manifest_depth,
                hash_to_hex(&self.fs_root),
                hash_to_hex(&current.manifest()),
                current.manifest_depth,
                hash_to_hex(&current.fs_root)
            )));
        }
        Ok(())
    }
}

/// Open the primary and nearest-first parent memory stores read-only for
/// validation. Fork-child stores (primary or intermediate ancestors) may not
/// have a `mem.pack` until their first land; those layers are skipped while
/// duplicates/cycles across the declared chain still fail closed.
fn open_memory_layers_for_validation(
    store: &Path,
    parent_stores: &[PathBuf],
) -> Result<Vec<MemStore>, RuntimeError> {
    let canonical = |path: &Path| -> Result<PathBuf, RuntimeError> {
        match fs::canonicalize(path) {
            Ok(resolved) => Ok(resolved),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::path::absolute(path)
                .map_err(|error| {
                    invalid(format!("resolve memory layer {}: {error}", path.display()))
                }),
            Err(error) => Err(invalid(format!(
                "resolve memory layer {}: {error}",
                path.display()
            ))),
        }
    };
    let primary = canonical(store)?;
    let mut seen = BTreeSet::new();
    seen.insert(primary);
    for (index, parent) in parent_stores.iter().enumerate() {
        let key = canonical(parent)?;
        if !seen.insert(key) {
            return Err(invalid(format!(
                "memory parent layer {index} '{}' duplicates the primary store or another layer",
                parent.display()
            )));
        }
    }
    let mut layers = Vec::with_capacity(1 + parent_stores.len());
    for layer in std::iter::once(store.to_path_buf()).chain(parent_stores.iter().cloned()) {
        if !layer.join("version").is_file() {
            return Err(invalid(format!(
                "open fork parent memory store {}: store is not initialized (missing version)",
                layer.display()
            )));
        }
        if !layer.join(crate::pack_store::MEM_PACK_FILE).is_file() {
            // A freshly forked child has only its FS half until its first
            // land; reads fall through to the remaining parent layers.
            continue;
        }
        layers.push(MemStore::open_read_only(&layer).map_err(|error| {
            invalid(format!(
                "open fork parent memory store {}: {error}",
                layer.display()
            ))
        })?);
    }
    if layers.is_empty() {
        return Err(invalid(format!(
            "open fork parent memory store {}: no layer in the chain has a {}",
            store.display(),
            crate::pack_store::MEM_PACK_FILE
        )));
    }
    Ok(layers)
}

fn open_object_store_read_only_layered(
    store: &Path,
    parent_stores: &[PathBuf],
) -> Result<ObjectStore, RuntimeError> {
    let mut seen = BTreeSet::new();
    for parent in parent_stores {
        check_store_path(parent, "fork parent layer")?;
        if parent == store || !seen.insert(parent.as_path()) {
            return Err(invalid(format!(
                "fork parent layer {} duplicates the primary store or another layer",
                parent.display()
            )));
        }
    }
    if parent_stores.is_empty() {
        return ObjectStore::new_pack_read_only(store).map_err(|error| {
            invalid(format!(
                "open fork parent store read-only {}: {error}",
                store.display()
            ))
        });
    }
    let deepest = parent_stores.last().expect("non-empty parent layers");
    let mut parent = ObjectStore::new_pack_read_only(deepest).map_err(|error| {
        invalid(format!(
            "open fork parent layer read-only {}: {error}",
            deepest.display()
        ))
    })?;
    for layer in parent_stores[..parent_stores.len() - 1].iter().rev() {
        parent = ObjectStore::new_pack_layered_read_only(layer, parent).map_err(|error| {
            invalid(format!(
                "open fork parent layer read-only {}: {error}",
                layer.display()
            ))
        })?;
    }
    ObjectStore::new_pack_layered_read_only(store, parent).map_err(|error| {
        invalid(format!(
            "open fork parent store read-only {}: {error}",
            store.display()
        ))
    })
}

/// Validate one committed landed FC `live_deferred` checkpoint from CAS:
/// commit object pairing (`runtime_snapshot_ref == manifest`, Firecracker
/// `RuntimeCompat`), FC dense-v3/v4-sparse manifest shape/depth, exact
/// `manifest.fs_root == commit.tree`, complete memory closure, and a mem
/// size consistent with the commit compatibility record. Root and sparse
/// Diff checkpoints are accepted; `fs_only`/file/legacy/non-FC manifests
/// fail closed. Pending captures are not consulted here — planners reject an
/// active pending capture before validating the target.
pub fn validate_landed_fork_checkpoint(
    store: &Path,
    checkpoint: &CheckpointRef,
) -> Result<LandedForkCheckpoint, RuntimeError> {
    validate_landed_fork_checkpoint_layered(store, &[], checkpoint)
}

/// Validated checkpoint and the read-only storage opened to validate it.
/// Keeping these handles alive makes the template suitable for later seeded
/// fork paths without reopening the same lower layers.
pub struct ForkTemplate {
    checkpoint: LandedForkCheckpoint,
    _objects: Option<ObjectStore>,
    _memory_layers: Option<Vec<MemStore>>,
}

impl ForkTemplate {
    pub fn from_published(
        checkpoint: CheckpointRef,
        tree: Hash,
        head: ManifestHead,
        runtime_compat: RuntimeCompat,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            checkpoint: LandedForkCheckpoint::from_published(
                checkpoint,
                tree,
                head,
                runtime_compat,
            )?,
            _objects: None,
            _memory_layers: None,
        })
    }

    pub fn checkpoint(&self) -> &LandedForkCheckpoint {
        &self.checkpoint
    }

    /// Open the primary store and nearest-first read-only parent layers,
    /// then validate the commit chain, manifest head and complete memory closure.
    pub fn open(
        store: &Path,
        parent_stores: &[PathBuf],
        checkpoint: &CheckpointRef,
    ) -> Result<Self, RuntimeError> {
        checkpoint.validate()?;
        check_store_path(store, "fork parent store")?;
        let Some(manifest) = checkpoint.manifest else {
            return Err(invalid(
                "fork parent checkpoint requires a landed memory manifest",
            ));
        };
        if manifest.is_zero() {
            return Err(invalid("fork parent manifest must be non-zero"));
        }
        if !store.join("version").is_file() {
            return Err(invalid(format!(
                "fork parent store {} has no version file",
                store.display()
            )));
        }

        let objects = open_object_store_read_only_layered(store, parent_stores)?;
        let tag = objects.object_tag(&checkpoint.commit).map_err(|error| {
            invalid(format!(
                "fork parent commit {}: {error}",
                hash_to_hex(&checkpoint.commit)
            ))
        })?;
        if tag.as_slice() != COMMIT_TAG {
            return Err(invalid(format!(
                "fork parent {} is not a commit object",
                hash_to_hex(&checkpoint.commit)
            )));
        }
        let commit = objects.read_commit(&checkpoint.commit).map_err(|error| {
            invalid(format!(
                "read fork parent commit {}: {error}",
                hash_to_hex(&checkpoint.commit)
            ))
        })?;
        if commit.runtime_snapshot_ref != Some(manifest) {
            return Err(invalid(format!(
                "fork parent commit {} runtime_snapshot_ref {:?} does not equal manifest {}",
                hash_to_hex(&checkpoint.commit),
                commit.runtime_snapshot_ref.map(|h| hash_to_hex(&h)),
                hash_to_hex(&manifest)
            )));
        }
        let runtime_compat = commit.runtime_compat.clone().ok_or_else(|| {
            invalid(format!(
                "fork parent commit {} has no runtime compat",
                hash_to_hex(&checkpoint.commit)
            ))
        })?;
        if runtime_compat.vmm != "firecracker" {
            return Err(invalid(format!(
                "fork parent commit {} runtime compat vmm {:?} is not firecracker",
                hash_to_hex(&checkpoint.commit),
                runtime_compat.vmm
            )));
        }

        let layers = open_memory_layers_for_validation(store, parent_stores)?;
        let head = memserve::manifest_head_layered(&layers[0], &layers[1..], &manifest).map_err(
            |error| {
                invalid(format!(
                    "fork parent manifest head {}: {error}",
                    hash_to_hex(&manifest)
                ))
            },
        )?;
        if !head.is_fc() || head.block_count != 1 || head.page_count == 0 {
            return Err(invalid(format!(
            "fork parent manifest {} is not a non-empty single-block Firecracker manifest (version {}, blocks {}, pages {})",
            hash_to_hex(&manifest),
            head.version,
            head.block_count,
            head.page_count
        )));
        }
        if head.depth > MAX_PARENT_CHAIN_DEPTH {
            return Err(invalid(format!(
                "fork parent manifest depth {} exceeds {MAX_PARENT_CHAIN_DEPTH}",
                head.depth
            )));
        }
        let shape = match head.version {
            MANIFEST_VERSION_FC => {
                if head.depth != 0 || head.parent.is_some() {
                    return Err(invalid(format!(
                        "dense FC fork manifest {} carries depth {} / parent {:?}",
                        hash_to_hex(&manifest),
                        head.depth,
                        head.parent.map(|h| hash_to_hex(&h))
                    )));
                }
                ForkCheckpointShape::Dense
            }
            MANIFEST_VERSION_FC_SPARSE => {
                let Some(parent) = head.parent else {
                    return Err(invalid(format!(
                        "sparse fork manifest {} has no parent",
                        hash_to_hex(&manifest)
                    )));
                };
                if head.depth == 0 || parent.is_zero() {
                    return Err(invalid(format!(
                        "sparse fork manifest {} has invalid depth {} / parent {}",
                        hash_to_hex(&manifest),
                        head.depth,
                        hash_to_hex(&parent)
                    )));
                }
                ForkCheckpointShape::Sparse { parent }
            }
            other => {
                return Err(invalid(format!(
                    "fork parent manifest {} is not a Firecracker manifest (version {other})",
                    hash_to_hex(&manifest)
                )))
            }
        };
        if head.fs_root != commit.tree {
            return Err(invalid(format!(
                "fork manifest fs_root {} != commit tree {}",
                hash_to_hex(&head.fs_root),
                hash_to_hex(&commit.tree)
            )));
        }
        let mem_size = head
            .page_count
            .checked_mul(PAGE_SIZE)
            .ok_or_else(|| invalid("fork manifest page space overflows"))?;
        if runtime_compat.mem_bytes != mem_size {
            return Err(invalid(format!(
                "fork runtime compat mem_bytes {} != manifest page space {}",
                runtime_compat.mem_bytes, mem_size
            )));
        }
        let reader =
            memserve::layered_memory_reader(&layers[0], &layers[1..]).map_err(|error| {
                invalid(format!(
                    "fork parent manifest closure layers {}: {error}",
                    hash_to_hex(&manifest)
                ))
            })?;
        let closure_records = verify_memory_closure(&reader, &[manifest]).map_err(|error| {
            invalid(format!(
                "fork parent manifest closure {}: {error}",
                hash_to_hex(&manifest)
            ))
        })?;
        let validated = LandedForkCheckpoint {
            checkpoint: checkpoint.clone(),
            tree: commit.tree,
            manifest_version: head.version,
            manifest_depth: head.depth,
            shape,
            fs_root: head.fs_root,
            tail_hash: head.tail_hash,
            page_count: head.page_count,
            mem_size,
            closure_records,
            runtime_compat,
            proof: ForkCheckpointProof::CompleteClosure,
        };
        validated.validate()?;
        Ok(Self {
            checkpoint: validated,
            _objects: Some(objects),
            _memory_layers: Some(layers),
        })
    }
}

/// Layered form of [`validate_landed_fork_checkpoint`]: the primary store
/// plus nearest-first read-only parent layers resolve the commit chain,
/// manifest head and complete memory closure (nested fork chains allowed).
pub fn validate_landed_fork_checkpoint_layered(
    store: &Path,
    parent_stores: &[PathBuf],
    checkpoint: &CheckpointRef,
) -> Result<LandedForkCheckpoint, RuntimeError> {
    Ok(ForkTemplate::open(store, parent_stores, checkpoint)?.checkpoint)
}

// ---------------------------------------------------------------------------
// Typed fork-family planning
// ---------------------------------------------------------------------------

/// One child's ordered dual-UFFD handshake socket pair. `front` is the
/// Firecracker UFFD socket (`--sock`); `backend` is the nydusd cooperative
/// registration socket (`--backend-sock`). Listener pair order is child order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildSocketPair {
    pub front: PathBuf,
    pub backend: PathBuf,
}

impl ChildSocketPair {
    /// Derive the canonical pair under one child's short socket directory,
    /// using the Phase 2 restore socket leaf names (`srv.sock`/`srvb.sock`).
    pub fn for_socket_dir(socket_dir: &Path) -> Result<Self, RuntimeError> {
        let pair = Self {
            front: socket_dir.join(SERVE_FRONT_SOCKET_NAME),
            backend: socket_dir.join(SERVE_BACKEND_SOCKET_NAME),
        };
        pair.validate()?;
        Ok(pair)
    }

    /// Validate both paths are absolute `sun_path`-safe Unix socket paths and
    /// belong to distinct files.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        validate_socket_path(&self.front)
            .map_err(|error| invalid(format!("child front socket: {error}")))?;
        validate_socket_path(&self.backend)
            .map_err(|error| invalid(format!("child backend socket: {error}")))?;
        if self.front == self.backend {
            return Err(invalid(format!(
                "child front and backend socket paths must differ: {}",
                self.front.display()
            )));
        }
        Ok(())
    }

    pub fn paths(&self) -> [&Path; 2] {
        [&self.front, &self.backend]
    }
}

/// Explicit per-child fork outcome. `Planned` is the initial state; execution
/// replaces it with `Loaded`/`Failed` before converting into the Phase 0
/// contract's `ChildForkOutcome`/`ForkReceipt` shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ForkChildOutcome {
    Planned,
    Loaded { resume_token: ResumeToken },
    Failed { error: Box<RuntimeError> },
}

impl ForkChildOutcome {
    pub fn to_receipt_outcome(&self) -> Result<ChildForkOutcome, RuntimeError> {
        match self {
            ForkChildOutcome::Planned => Err(invalid(
                "fork receipt requires an explicit loaded or failed outcome for every child",
            )),
            ForkChildOutcome::Loaded { resume_token } => Ok(ChildForkOutcome::Loaded {
                resume_token: resume_token.clone(),
            }),
            ForkChildOutcome::Failed { error } => Ok(ChildForkOutcome::Failed {
                error: error.clone(),
            }),
        }
    }
}

/// One planned child, in family pair order (`index == position`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ForkChildPlan {
    pub index: usize,
    pub handle: SandboxHandle,
    pub sockets: ChildSocketPair,
    pub outcome: ForkChildOutcome,
}

/// Inputs for pure typed fork-family planning. The checkpoint must be the
/// proof-carrying output of [`validate_landed_fork_checkpoint`].
pub struct ForkFamilyRequest<'a> {
    pub op_id: &'a OperationId,
    pub parent: &'a SandboxHandle,
    pub store: &'a Path,
    /// Nearest-first read-only parent memory layers (nested fork chain).
    pub parent_stores: &'a [PathBuf],
    pub state: SandboxState,
    pub capture_mode: CaptureMode,
    pub pending: Option<&'a PendingCapture>,
    pub committed_checkpoints: &'a [CheckpointRef],
    pub boundaries_blocked: bool,
    pub busy: bool,
    pub checkpoint: &'a LandedForkCheckpoint,
    pub children: &'a [SandboxHandle],
    pub child_socket_pairs: &'a [ChildSocketPair],
}

impl<'a> ForkFamilyRequest<'a> {
    /// Build a request from the existing Phase 0 [`OperationContext`] plus
    /// the family-specific store(s), checkpoint, children and sockets.
    /// `boundaries_blocked` is not carried by `OperationContext`; callers set
    /// the request field explicitly when a retained-capture dirty-failure
    /// fence is active.
    #[allow(clippy::too_many_arguments)]
    pub fn from_operation_context(
        op_id: &'a OperationId,
        parent: &'a SandboxHandle,
        store: &'a Path,
        parent_stores: &'a [PathBuf],
        context: &'a OperationContext<'a>,
        checkpoint: &'a LandedForkCheckpoint,
        children: &'a [SandboxHandle],
        child_socket_pairs: &'a [ChildSocketPair],
    ) -> Self {
        Self {
            op_id,
            parent,
            store,
            parent_stores,
            state: context.state,
            capture_mode: context.capture_mode,
            pending: context.pending,
            committed_checkpoints: context.committed_checkpoints,
            boundaries_blocked: false,
            busy: context.busy,
            checkpoint,
            children,
            child_socket_pairs,
        }
    }
}

/// Validated, ordered fork-family plan. No daemon, child VM or layered child
/// store is created here; the plan is the typed contract later integration
/// consumes to build child configs/processes and the family serve. `store` is
/// the primary memory store; `parent_store` is an optional parent layer path
/// forwarded to the serve as `--parent-store` (layered reads are owned by
/// M36; single-store behavior is unchanged when absent). Both paths must be
/// absolute, matching `RuntimeConfigV1`, so validation and serve execution
/// (which may use a different `current_dir`) always name the same store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ForkFamilyPlan {
    pub op_id: OperationId,
    pub parent: SandboxHandle,
    pub checkpoint: LandedForkCheckpoint,
    pub identity: FamilyServeIdentity,
    pub store: PathBuf,
    /// Nearest-first read-only parent memory layers (nested fork chain).
    pub parent_stores: Vec<PathBuf>,
    pub children: Vec<ForkChildPlan>,
}

impl ForkFamilyPlan {
    pub fn manifest(&self) -> Hash {
        self.identity.manifest
    }

    /// All planned socket paths in exact repeated-flag order:
    /// `[front0, backend0, front1, backend1, ...]`.
    pub fn socket_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(self.children.len() * 2);
        for child in &self.children {
            paths.push(child.sockets.front.clone());
            paths.push(child.sockets.backend.clone());
        }
        paths
    }

    pub fn socket_pairs(&self) -> Vec<ChildSocketPair> {
        self.children
            .iter()
            .map(|child| child.sockets.clone())
            .collect()
    }

    /// Validate structural invariants, bounds, ordering/uniqueness, outcome
    /// shape and deterministic family identity consistency.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        validate_plan_generation(&self.parent, "parent")?;
        check_store_path(&self.store, "fork memory store")?;
        let mut seen_layers: BTreeSet<&Path> = BTreeSet::new();
        seen_layers.insert(self.store.as_path());
        for parent_store in &self.parent_stores {
            check_store_path(parent_store, "fork parent store")?;
            if !seen_layers.insert(parent_store.as_path()) {
                return Err(invalid(format!(
                    "fork parent_store {} duplicates the primary store or another parent layer",
                    parent_store.display()
                )));
            }
        }
        self.checkpoint.validate()?;
        self.identity.validate()?;
        if self.identity.manifest != self.checkpoint.manifest() {
            return Err(invalid(format!(
                "family serve identity manifest {} != fork checkpoint manifest {}",
                hash_to_hex(&self.identity.manifest),
                hash_to_hex(&self.checkpoint.manifest())
            )));
        }
        if self.children.is_empty() {
            return Err(invalid("fork family requires at least one child"));
        }
        if self.children.len() > MAX_FORK_FAMILY_CHILDREN {
            return Err(invalid(format!(
                "fork family has {} children, over the {MAX_FORK_FAMILY_CHILDREN}-child bound",
                self.children.len()
            )));
        }
        let mut ids: BTreeSet<&str> = BTreeSet::new();
        let mut socket_paths: BTreeSet<&Path> = BTreeSet::new();
        for (index, child) in self.children.iter().enumerate() {
            if child.index != index {
                return Err(invalid(format!(
                    "fork child index {} is out of order at position {index}",
                    child.index
                )));
            }
            validate_plan_generation(&child.handle, "child")?;
            if child.handle.sandbox_id == self.parent.sandbox_id {
                return Err(invalid(format!(
                    "fork child {} reuses the parent sandbox id",
                    child.handle.sandbox_id
                )));
            }
            if !ids.insert(child.handle.sandbox_id.as_str()) {
                return Err(invalid(format!(
                    "duplicate fork child sandbox id {}",
                    child.handle.sandbox_id
                )));
            }
            child.sockets.validate()?;
            for path in child.sockets.paths() {
                if !socket_paths.insert(path) {
                    return Err(invalid(format!(
                        "duplicate fork child socket path {}",
                        path.display()
                    )));
                }
            }
        }
        let expected_identity = derive_family_serve_id(
            &self.op_id,
            &self.parent,
            &self.checkpoint,
            &self
                .children
                .iter()
                .map(|c| c.handle.clone())
                .collect::<Vec<_>>(),
            &self.socket_pairs(),
        )?;
        if self.identity.serve_id != expected_identity {
            return Err(invalid(format!(
                "family serve identity {:?} does not match the plan ({expected_identity:?})",
                self.identity.serve_id
            )));
        }
        Ok(())
    }

    /// Convert explicit per-child outcomes and load timings into the Phase 0
    /// [`ForkReceipt`], preserving pair order and handle identity.
    pub fn fork_receipt(
        &self,
        state: SandboxState,
        outcomes: &[ForkChildOutcome],
        load_us: &[u64],
        timings_us: u64,
    ) -> Result<ForkReceipt, RuntimeError> {
        self.validate()?;
        if outcomes.len() != self.children.len() {
            return Err(invalid(format!(
                "fork family has {} children but {} outcomes",
                self.children.len(),
                outcomes.len()
            )));
        }
        if load_us.len() != self.children.len() {
            return Err(invalid(format!(
                "fork family has {} children but {} load timings",
                self.children.len(),
                load_us.len()
            )));
        }
        let mut children = Vec::with_capacity(self.children.len());
        for (index, child) in self.children.iter().enumerate() {
            children.push(ChildForkResult {
                handle: child.handle.clone(),
                outcome: outcomes[index].to_receipt_outcome()?,
                load_us: load_us[index],
                timings: crate::sandbox_runtime::ForkChildTimings::default(),
            });
        }
        let receipt = ForkReceipt {
            op_id: self.op_id.clone(),
            sandbox: self.parent.clone(),
            state,
            parent_checkpoint: self.checkpoint.checkpoint().clone(),
            children,
            family_serve: Some(self.identity.clone()),
            timings_us,
            timings: crate::sandbox_runtime::ForkTimings::default(),
        };
        receipt.validate()?;
        Ok(receipt)
    }
}

fn derive_family_serve_id(
    op_id: &OperationId,
    parent: &SandboxHandle,
    checkpoint: &LandedForkCheckpoint,
    children: &[SandboxHandle],
    socket_pairs: &[ChildSocketPair],
) -> Result<String, RuntimeError> {
    if children.len() != socket_pairs.len() {
        return Err(invalid(format!(
            "fork family has {} children but {} socket pairs",
            children.len(),
            socket_pairs.len()
        )));
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"agentvfs-fork-family-serve-v1\0");
    hasher.update(op_id.as_str().as_bytes());
    hasher.update(&[0]);
    hasher.update(parent.sandbox_id.as_str().as_bytes());
    hasher.update(&[0]);
    hasher.update(&parent.generation.to_le_bytes());
    hasher.update(&checkpoint.commit().0);
    hasher.update(&checkpoint.manifest().0);
    hasher.update(&(children.len() as u64).to_le_bytes());
    for (child, pair) in children.iter().zip(socket_pairs.iter()) {
        hasher.update(child.sandbox_id.as_str().as_bytes());
        hasher.update(&[0]);
        hasher.update(&child.generation.to_le_bytes());
        hasher.update(pair.front.as_os_str().as_encoded_bytes());
        hasher.update(&[0]);
        hasher.update(pair.backend.as_os_str().as_encoded_bytes());
        hasher.update(&[0]);
    }
    let digest = hasher.finalize().to_hex();
    Ok(format!("family-{}", &digest[..24]))
}

fn check_socket_path_available(path: &Path) -> Result<(), RuntimeError> {
    match probe_unix_socket(path).map_err(|error| {
        invalid(format!(
            "probe fork child socket {}: {error}",
            path.display()
        ))
    })? {
        SocketProbe::Absent | SocketProbe::Stale => Ok(()),
        SocketProbe::Live => Err(invalid(format!(
            "fork child socket path {} collides with a live Unix socket",
            path.display()
        ))),
        SocketProbe::NotSocket { reason } => Err(invalid(format!(
            "fork child socket path {} exists and is not a Unix socket: {reason}",
            path.display()
        ))),
    }
}

/// Pure typed fork-family planning. Validation order is fail-closed and
/// aligned with the Phase 0 state machine: parent handle/generation and
/// store paths, busy, pending capture refusal, Running state, fs-only
/// refusal, boundary-block fence, checkpoint commitment/landed validation,
/// bounded children/handles/generations, ordered unique socket pairs
/// (including live-socket and non-socket collisions), then deterministic
/// family identity and explicit per-child outcomes. No service or child
/// process is touched.
pub fn plan_fork_family(request: &ForkFamilyRequest<'_>) -> Result<ForkFamilyPlan, RuntimeError> {
    request.parent.validate()?;
    validate_plan_generation(request.parent, "parent")?;
    check_store_path(request.store, "fork memory store")?;
    let mut seen_layers: BTreeSet<&Path> = BTreeSet::new();
    seen_layers.insert(request.store);
    for parent_store in request.parent_stores {
        check_store_path(parent_store, "fork parent store")?;
        if !seen_layers.insert(parent_store.as_path()) {
            return Err(invalid(format!(
                "fork parent_store {} duplicates the primary store or another parent layer",
                parent_store.display()
            )));
        }
    }
    if request.busy {
        return Err(RuntimeError::Busy {
            state: request.state,
        });
    }
    if let Some(pending) = request.pending {
        let detail = match pending
            .captured
            .as_ref()
            .map(|artifact| hash_to_hex(&artifact.manifest))
        {
            Some(manifest) => format!(" (pending manifest {manifest})"),
            None => String::new(),
        };
        return Err(fork_invalid_state(
            request.state,
            format!(
                "CapturedPending{pending_detail} must resolve by retrying the same captured manifest before fork; invalidate-and-continue is forbidden",
                pending_detail = detail
            ),
        ));
    }
    if request.state != SandboxState::Running {
        return Err(fork_invalid_state(
            request.state,
            "fork requires Running state",
        ));
    }
    if request.capture_mode == CaptureMode::FsOnly {
        return Err(RuntimeError::NotImplemented {
            feature: "fork in fs_only v1 mode (live_deferred only)".into(),
        });
    }
    if request.boundaries_blocked {
        return Err(fork_invalid_state(
            request.state,
            "subsequent fork boundaries are blocked after a retained-capture dirty-failure resume; restore the last published checkpoint or start a new swap-safe root",
        ));
    }
    request.checkpoint.validate()?;
    if request.checkpoint.manifest_depth() > MAX_PARENT_CHAIN_DEPTH {
        return Err(invalid(format!(
            "fork checkpoint manifest depth {} exceeds {MAX_PARENT_CHAIN_DEPTH}",
            request.checkpoint.manifest_depth()
        )));
    }
    let parent_checkpoint = request.checkpoint.checkpoint();
    if parent_checkpoint.manifest.is_none() {
        return Err(fork_invalid_state(
            request.state,
            "fork parent checkpoint has no landed memory manifest",
        ));
    }
    let committed = request.committed_checkpoints.iter().any(|candidate| {
        candidate.commit == parent_checkpoint.commit
            && candidate.manifest == parent_checkpoint.manifest
    });
    if !committed {
        return Err(fork_invalid_state(
            request.state,
            "fork parent checkpoint is not committed in CAS",
        ));
    }
    if request.children.is_empty() {
        return Err(invalid("fork family requires at least one child"));
    }
    if request.children.len() > MAX_FORK_FAMILY_CHILDREN {
        return Err(invalid(format!(
            "fork family has {} children, over the {MAX_FORK_FAMILY_CHILDREN}-child bound",
            request.children.len()
        )));
    }
    if request.child_socket_pairs.len() != request.children.len() {
        return Err(invalid(format!(
            "fork family has {} children but {} child socket pairs; ordered pairs must match children one-to-one",
            request.children.len(),
            request.child_socket_pairs.len()
        )));
    }
    let mut child_ids: BTreeSet<&str> = BTreeSet::new();
    let mut socket_paths: BTreeSet<&Path> = BTreeSet::new();
    for (index, child) in request.children.iter().enumerate() {
        validate_plan_generation(child, &format!("child {index}"))?;
        if child.sandbox_id == request.parent.sandbox_id {
            return Err(invalid(format!(
                "fork child {index} reuses the parent sandbox id {}",
                child.sandbox_id
            )));
        }
        if !child_ids.insert(child.sandbox_id.as_str()) {
            return Err(invalid(format!(
                "duplicate fork child sandbox id {} at child {index}",
                child.sandbox_id
            )));
        }
        let pair = &request.child_socket_pairs[index];
        pair.validate()?;
        for path in pair.paths() {
            if !socket_paths.insert(path) {
                return Err(invalid(format!(
                    "duplicate fork child socket path {} at child {index}",
                    path.display()
                )));
            }
            check_socket_path_available(path)?;
        }
    }

    let identity = FamilyServeIdentity {
        serve_id: derive_family_serve_id(
            request.op_id,
            request.parent,
            request.checkpoint,
            request.children,
            request.child_socket_pairs,
        )?,
        manifest: request.checkpoint.manifest(),
    };
    identity.validate()?;
    let children = request
        .children
        .iter()
        .zip(request.child_socket_pairs.iter())
        .enumerate()
        .map(|(index, (handle, sockets))| ForkChildPlan {
            index,
            handle: handle.clone(),
            sockets: sockets.clone(),
            outcome: ForkChildOutcome::Planned,
        })
        .collect();
    let plan = ForkFamilyPlan {
        op_id: request.op_id.clone(),
        parent: request.parent.clone(),
        checkpoint: request.checkpoint.clone(),
        identity,
        store: request.store.to_path_buf(),
        parent_stores: request.parent_stores.to_vec(),
        children,
    };
    plan.validate()?;
    Ok(plan)
}

// ---------------------------------------------------------------------------
// memsnap family serve ownership
// ---------------------------------------------------------------------------

/// Configuration for one owned family serve process.
#[derive(Clone, Debug)]
pub struct FamilyServeConfig {
    pub memsnap_binary: PathBuf,
    pub log_path: PathBuf,
    pub working_dir: Option<PathBuf>,
    pub ready_timeout_ms: u64,
    pub ready_poll_ms: u64,
    pub max_log_tail_bytes: usize,
    pub stop_policy: StopPolicy,
    pub cow_template: Option<Arc<CowTemplate>>,
}

impl FamilyServeConfig {
    pub fn new(memsnap_binary: impl Into<PathBuf>, log_path: impl Into<PathBuf>) -> Self {
        Self {
            memsnap_binary: memsnap_binary.into(),
            log_path: log_path.into(),
            working_dir: None,
            ready_timeout_ms: 30_000,
            ready_poll_ms: 20,
            max_log_tail_bytes: MAX_FAMILY_SERVE_LOG_TAIL_BYTES,
            stop_policy: StopPolicy::default(),
            cow_template: None,
        }
    }

    /// Build bounded readiness/log settings from the typed Runtime timeouts
    /// and kill escalation already used by the Phase 2 backend.
    pub fn from_runtime_limits(
        memsnap_binary: impl Into<PathBuf>,
        log_path: impl Into<PathBuf>,
        timeouts: &TimeoutSettings,
        kill_escalation: &KillEscalation,
    ) -> Self {
        Self::new(memsnap_binary, log_path)
            .with_ready_timeout_ms(timeouts.ready_ms.max(1))
            .with_stop_policy(StopPolicy::from(kill_escalation))
    }

    pub fn with_working_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    pub fn with_ready_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.ready_timeout_ms = timeout_ms;
        self
    }

    pub fn with_poll_interval_ms(mut self, poll_ms: u64) -> Self {
        self.ready_poll_ms = poll_ms.max(1);
        self
    }

    pub fn with_max_log_tail_bytes(mut self, max_bytes: usize) -> Self {
        self.max_log_tail_bytes = max_bytes;
        self
    }

    pub fn with_stop_policy(mut self, policy: StopPolicy) -> Self {
        self.stop_policy = policy;
        self
    }

    pub fn with_cow_template(mut self, template: Arc<CowTemplate>) -> Self {
        self.cow_template = Some(template);
        self
    }

    fn validate(&self) -> Result<(), RuntimeError> {
        let metadata = fs::metadata(&self.memsnap_binary).map_err(|error| {
            invalid(format!(
                "memsnap binary {}: {error}",
                self.memsnap_binary.display()
            ))
        })?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(invalid(format!(
                "memsnap binary {} is not an executable file",
                self.memsnap_binary.display()
            )));
        }
        if self.log_path.as_os_str().is_empty() {
            return Err(invalid("family serve log path must not be empty"));
        }
        if self.ready_timeout_ms == 0 {
            return Err(invalid("family serve readiness timeout must be non-zero"));
        }
        if self.ready_poll_ms == 0 {
            return Err(invalid("family serve readiness poll must be non-zero"));
        }
        if self.max_log_tail_bytes == 0 || self.max_log_tail_bytes > MAX_FAMILY_SERVE_LOG_TAIL_BYTES
        {
            return Err(invalid(format!(
                "family serve log tail bound {} is outside 1..={MAX_FAMILY_SERVE_LOG_TAIL_BYTES}",
                self.max_log_tail_bytes
            )));
        }
        if self
            .working_dir
            .as_ref()
            .is_some_and(|dir| dir.as_os_str().is_empty())
        {
            return Err(invalid("family serve working_dir must not be empty"));
        }
        Ok(())
    }
}

/// Build the `memsnap serve --firecracker` [`ProcessSpec`] for a family plan
/// using the existing repeated `--sock`/`--backend-sock` CLI protocol. Pair
/// order is exactly the plan child order: for each child i, `--sock front_i
/// --backend-sock backend_i`; the manifest hash is the validated checkpoint
/// manifest (also pinned by `plan.identity.manifest`). The plan's `store`
/// and optional `parent_store` are validated absolute paths, so the
/// generated arguments resolve to the same directories regardless of the
/// serve `current_dir`. The child environment drops `AGENTVFS_MEMSERVE_SOCK`
/// and any inherited serial-serve opt-out so the family coordinator always
/// runs threaded.
pub fn memsnap_family_serve_spec(
    plan: &ForkFamilyPlan,
    memsnap_binary: &Path,
    log_path: &Path,
    working_dir: Option<&Path>,
) -> Result<ProcessSpec, RuntimeError> {
    plan.validate()?;
    if log_path.as_os_str().is_empty() {
        return Err(invalid("family serve log path must not be empty"));
    }
    let metadata = fs::metadata(memsnap_binary).map_err(|error| {
        invalid(format!(
            "memsnap binary {}: {error}",
            memsnap_binary.display()
        ))
    })?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(invalid(format!(
            "memsnap binary {} is not an executable file",
            memsnap_binary.display()
        )));
    }
    let manifest = plan.identity.manifest;
    let mut spec = ProcessSpec::new(memsnap_binary)
        .arg("serve")
        .arg("--firecracker")
        .arg("--manifest")
        .arg(hash_to_hex(&manifest))
        .arg("--store")
        .arg(&plan.store);
    for parent_store in &plan.parent_stores {
        spec = spec.arg("--parent-store").arg(parent_store);
    }
    for child in &plan.children {
        spec = spec
            .arg("--sock")
            .arg(&child.sockets.front)
            .arg("--backend-sock")
            .arg(&child.sockets.backend);
    }
    spec = spec
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::Append(log_path.to_path_buf()))
        .stderr(StdioSpec::Append(log_path.to_path_buf()))
        .env_remove(MEMSERVE_SOCK_ENV)
        .env_remove(SERVE_THREADS_ENV);
    if let Some(dir) = working_dir {
        spec = spec.current_dir(dir);
    }
    spec.validate().map_err(RuntimeError::from)?;
    Ok(spec)
}

pub fn memsnap_cow_family_serve_spec(
    plan: &ForkFamilyPlan,
    memsnap_binary: &Path,
    log_path: &Path,
    working_dir: Option<&Path>,
    template: &Arc<CowTemplate>,
) -> Result<ProcessSpec, RuntimeError> {
    if template.manifest() != plan.identity.manifest {
        return Err(invalid("COW family template manifest mismatch"));
    }
    if template.mem_size() != plan.checkpoint.mem_size() {
        return Err(invalid("COW family template memory size mismatch"));
    }
    Ok(
        memsnap_family_serve_spec(plan, memsnap_binary, log_path, working_dir)?
            .arg("--cow")
            .arg("--cow-lower-fd")
            .arg(COW_LOWER_FD.to_string())
            .arg("--cow-mem-size")
            .arg(template.mem_size().to_string())
            .arg("--cow-vcpus")
            .arg(plan.checkpoint.runtime_compat().vcpus.to_string())
            .inherit_fd(template.lower().as_raw_fd(), COW_LOWER_FD),
    )
}

/// Per-child rollup parsed from one `SERVED_CHILD` line.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FamilyChildStats {
    pub faults: u64,
    pub pages: u64,
    pub bytes: u64,
    pub extents: u64,
}

/// Explicit per-child family serve outcome: the plan's ordered child handle
/// plus its `SERVED_CHILD` rollup when the serve printed one. `None` means no
/// rollup was observed (the child never established streams or the serve
/// failed before its exit tail).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FamilyServeChildReport {
    pub index: usize,
    pub handle: SandboxHandle,
    pub stats: Option<FamilyChildStats>,
}

/// Complete report returned by [`MemsnapFamilyServe::shutdown`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FamilyServeShutdown {
    pub identity: FamilyServeIdentity,
    pub exit: Option<ExitInfo>,
    pub already_exited: bool,
    pub term_signal_sent: bool,
    pub kill_signal_sent: bool,
    pub escalated: bool,
    pub sockets_removed: usize,
    pub log_tail: String,
    pub children: Vec<FamilyServeChildReport>,
}

/// Bounded read of a log tail (missing log yields an empty string). Reads
/// only the last `max_bytes` bytes; never loads an unbounded log into memory.
pub fn read_bounded_family_log_tail(path: &Path, max_bytes: usize) -> String {
    let max_bytes = max_bytes.min(MAX_FAMILY_SERVE_LOG_TAIL_BYTES);
    if max_bytes == 0 {
        return String::new();
    }
    let Ok(metadata) = fs::metadata(path) else {
        return String::new();
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return String::new();
    }
    let start = metadata.len().saturating_sub(max_bytes as u64);
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::with_capacity((metadata.len() - start) as usize);
    if (&mut file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return String::new();
    }
    if bytes.len() > max_bytes {
        bytes.truncate(max_bytes);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Parse `SERVED_CHILD child=<1-based> faults=... pages=... bytes=...
/// extents=...` lines from a bounded family serve log tail. Returns a map
/// keyed by 0-based child index (pair order). Malformed or partial lines are
/// ignored; a later line for the same child replaces an earlier one.
pub fn parse_served_child_stats(log_tail: &str) -> BTreeMap<usize, FamilyChildStats> {
    let mut stats = BTreeMap::new();
    for line in log_tail.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("SERVED_CHILD ") else {
            continue;
        };
        let mut child: Option<usize> = None;
        let mut faults: Option<u64> = None;
        let mut pages: Option<u64> = None;
        let mut bytes: Option<u64> = None;
        let mut extents: Option<u64> = None;
        for token in rest.split_whitespace() {
            let Some((key, value)) = token.split_once('=') else {
                continue;
            };
            let parsed = value.parse::<u64>().ok();
            match key {
                "child" => {
                    child = parsed
                        .and_then(|v| usize::try_from(v).ok())
                        .and_then(|v| v.checked_sub(1));
                }
                "faults" => faults = parsed,
                "pages" => pages = parsed,
                "bytes" => bytes = parsed,
                "extents" => extents = parsed,
                _ => {}
            }
        }
        if let (Some(index), Some(faults), Some(pages), Some(bytes), Some(extents)) =
            (child, faults, pages, bytes, extents)
        {
            stats.insert(
                index,
                FamilyChildStats {
                    faults,
                    pages,
                    bytes,
                    extents,
                },
            );
        }
    }
    stats
}

fn is_socket_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

fn create_socket_dir_if_missing(path: &Path) -> Result<Option<PathBuf>, RuntimeError> {
    let Some(parent) = path.parent() else {
        return Err(invalid(format!(
            "socket path {} has no parent directory",
            path.display()
        )));
    };
    if parent.exists() {
        if !parent.is_dir() {
            return Err(invalid(format!(
                "socket parent {} exists and is not a directory",
                parent.display()
            )));
        }
        return Ok(None);
    }
    fs::create_dir_all(parent).map_err(|error| {
        invalid(format!(
            "create socket parent {}: {error}",
            parent.display()
        ))
    })?;
    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    Ok(Some(parent.to_path_buf()))
}

fn create_log_parent_if_missing(path: &Path) -> Result<(), RuntimeError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent.exists() {
        return Ok(());
    }
    fs::create_dir_all(parent).map_err(|error| {
        invalid(format!(
            "create family serve log parent {}: {error}",
            parent.display()
        ))
    })
}

fn preflight_socket_path(path: &Path) -> Result<(), RuntimeError> {
    match probe_unix_socket(path).map_err(|error| {
        invalid(format!(
            "probe fork child socket {}: {error}",
            path.display()
        ))
    })? {
        SocketProbe::Absent => Ok(()),
        SocketProbe::Stale => {
            clear_stale_socket(path).map_err(|error| {
                invalid(format!(
                    "clear stale fork child socket {}: {error}",
                    path.display()
                ))
            })?;
            Ok(())
        }
        SocketProbe::Live => Err(invalid(format!(
            "fork child socket {} is live; refusing family serve collision",
            path.display()
        ))),
        SocketProbe::NotSocket { reason } => Err(invalid(format!(
            "fork child socket {} is not a Unix socket: {reason}",
            path.display()
        ))),
    }
}

fn remove_planned_sockets(paths: &[PathBuf]) -> Result<usize, RuntimeError> {
    let mut removed = 0usize;
    let mut first_error: Option<RuntimeError> = None;
    for path in paths {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                first_error.get_or_insert(invalid(format!(
                    "stat family serve socket {}: {error}",
                    path.display()
                )));
            }
            Ok(metadata) if metadata.file_type().is_socket() => match fs::remove_file(path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    first_error.get_or_insert(invalid(format!(
                        "remove family serve socket {}: {error}",
                        path.display()
                    )));
                }
            },
            Ok(_) => {
                first_error.get_or_insert(invalid(format!(
                    "planned family serve socket path {} was replaced by a non-socket; refusing to remove it",
                    path.display()
                )));
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(removed),
    }
}

fn remove_created_dirs(dirs: &[PathBuf]) {
    for dir in dirs.iter().rev() {
        let _ = fs::remove_dir(dir);
    }
}

/// Owner of one `memsnap serve --firecracker` family process. Owns the
/// [`ProcessSupervisor`] handle, the ordered socket pairs and the bounded log
/// path; every exit/cleanup path stops and reaps the process and removes the
/// planned sockets.
pub struct MemsnapFamilyServe {
    supervisor: ProcessSupervisor,
    handle: ProcessHandle,
    identity: FamilyServeIdentity,
    child_handles: Vec<SandboxHandle>,
    sockets: Vec<ChildSocketPair>,
    socket_paths: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
    log_path: PathBuf,
    max_log_tail_bytes: usize,
    stop_policy: StopPolicy,
    kill_on_drop: bool,
    ready: ReadyInfo,
}

/// Failure returned by [`MemsnapFamilyServe::spawn_with_post_spawn`]. When
/// post-spawn persistence or readiness fails, cleanup skips/errs killing the
/// spawned process: `cleanup_confirmed == false` and `serve == Some(partial)`
/// carrying the still-owned process so the caller can retain its lifetime
/// pins (or register the partial serve) and retry reaping before releasing
/// any CAS/GC protection. `cleanup_confirmed == true` means the serve was
/// reaped and no process remains.
pub struct FamilyServeSpawnFailure {
    pub error: RuntimeError,
    pub cleanup_confirmed: bool,
    pub cleanup_error: Option<RuntimeError>,
    pub serve: Option<MemsnapFamilyServe>,
}

impl From<RuntimeError> for FamilyServeSpawnFailure {
    fn from(error: RuntimeError) -> Self {
        Self {
            error,
            cleanup_confirmed: true,
            cleanup_error: None,
            serve: None,
        }
    }
}

impl From<RuntimeError> for Box<FamilyServeSpawnFailure> {
    fn from(error: RuntimeError) -> Self {
        Box::new(FamilyServeSpawnFailure::from(error))
    }
}

#[cfg(test)]
thread_local! {
    static TEST_FAMILY_SPAWN_KILL_TIMEOUTS: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    static TEST_FAMILY_READY_FAILURE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_test_family_spawn_kill_timeouts(count: u32) {
    TEST_FAMILY_SPAWN_KILL_TIMEOUTS.with(|remaining| remaining.set(count));
}

#[cfg(test)]
pub(crate) fn set_test_family_spawn_ready_failure(fail: bool) {
    TEST_FAMILY_READY_FAILURE.with(|flag| flag.set(fail));
}

fn kill_after_spawn_failure(
    supervisor: &mut ProcessSupervisor,
    handle: ProcessHandle,
    kill_grace_ms: u64,
) -> Result<(), RuntimeError> {
    #[cfg(test)]
    if TEST_FAMILY_SPAWN_KILL_TIMEOUTS.with(|remaining| {
        let left = remaining.get();
        if left > 0 {
            remaining.set(left - 1);
            true
        } else {
            false
        }
    }) {
        return Err(RuntimeError::Timeout {
            phase: "stop".into(),
            timeout_ms: kill_grace_ms,
        });
    }
    supervisor
        .kill(handle, kill_grace_ms)
        .map(|_| ())
        .map_err(RuntimeError::from)
}

impl MemsnapFamilyServe {
    /// Spawn and wait for one family serve. The plan's committed landed
    /// checkpoint is revalidated against `plan.store` before any
    /// process or socket exists (manifest identity + closure + commit
    /// pairing). All planned sockets are validated collision-free, stale
    /// paths cleared and missing socket parents created, then the process is
    /// spawned under [`ProcessSupervisor`], its identity handed to the
    /// caller's immediate post-spawn hook (before readiness), and awaited
    /// with a bounded readiness deadline. Any failure kills/reaps the child,
    /// removes planned sockets/created dirs and returns a structured error
    /// carrying the bounded log tail.
    pub fn spawn(plan: &ForkFamilyPlan, config: FamilyServeConfig) -> Result<Self, RuntimeError> {
        match Self::spawn_with_post_spawn(plan, config, |_| Ok(())) {
            Ok(serve) => Ok(serve),
            Err(failure) => {
                let FamilyServeSpawnFailure {
                    error,
                    cleanup_confirmed,
                    cleanup_error,
                    serve,
                } = *failure;
                if let Some(serve) = serve {
                    eprintln!(
                        "agentvfs: family serve {} standalone spawn cleanup unconfirmed (confirmed={cleanup_confirmed}, cleanup={cleanup_error:?}); dropping partial serve after primary error: {error}",
                        serve.identity.serve_id
                    );
                    drop(serve);
                }
                Err(error)
            }
        }
    }

    /// Spawn and wait for one family serve, invoking `post_spawn` immediately
    /// after the process exists and before all-socket readiness is awaited.
    /// The hook lets the Runtime durably persist ownership of the serve
    /// identity before any readiness/config work; a hook or readiness failure
    /// attempts kill/reap cleanup and propagates whether that cleanup was
    /// confirmed. When unconfirmed, the partial serve is returned so the
    /// caller can retain its lifetime pins and retry reaping before any
    /// CAS/GC protection is released.
    pub fn spawn_with_post_spawn<F>(
        plan: &ForkFamilyPlan,
        config: FamilyServeConfig,
        post_spawn: F,
    ) -> Result<Self, Box<FamilyServeSpawnFailure>>
    where
        F: FnOnce(ProcessHandle) -> Result<(), RuntimeError>,
    {
        Self::spawn_with_post_spawn_inner(plan, config, post_spawn, true)
    }

    /// Spawn after the caller has validated the exact checkpoint against the
    /// same store chain in the current operation. Standalone callers must use
    /// `spawn` or `spawn_with_post_spawn`, which revalidate before spawning.
    pub fn spawn_with_post_spawn_prevalidated<F>(
        plan: &ForkFamilyPlan,
        config: FamilyServeConfig,
        post_spawn: F,
    ) -> Result<Self, Box<FamilyServeSpawnFailure>>
    where
        F: FnOnce(ProcessHandle) -> Result<(), RuntimeError>,
    {
        Self::spawn_with_post_spawn_inner(plan, config, post_spawn, false)
    }

    fn spawn_with_post_spawn_inner<F>(
        plan: &ForkFamilyPlan,
        config: FamilyServeConfig,
        post_spawn: F,
        revalidate: bool,
    ) -> Result<Self, Box<FamilyServeSpawnFailure>>
    where
        F: FnOnce(ProcessHandle) -> Result<(), RuntimeError>,
    {
        plan.validate()?;
        config.validate()?;
        if revalidate {
            plan.checkpoint
                .validate_against_store_layered(&plan.store, &plan.parent_stores)?;
        }

        let socket_paths = plan.socket_paths();
        let mut created_dirs: Vec<PathBuf> = Vec::new();
        let mut preflight = Ok(());
        for path in &socket_paths {
            preflight = preflight_socket_path(path).and_then(|()| {
                if let Some(created) = create_socket_dir_if_missing(path)? {
                    if !created_dirs.contains(&created) {
                        created_dirs.push(created);
                    }
                }
                Ok(())
            });
            if preflight.is_err() {
                break;
            }
        }
        if let Err(error) = preflight {
            remove_created_dirs(&created_dirs);
            return Err(error.into());
        }
        if let Err(error) = create_log_parent_if_missing(&config.log_path) {
            remove_created_dirs(&created_dirs);
            return Err(error.into());
        }

        let spec = match if let Some(template) = &config.cow_template {
            memsnap_cow_family_serve_spec(
                plan,
                &config.memsnap_binary,
                &config.log_path,
                config.working_dir.as_deref(),
                template,
            )
        } else {
            memsnap_family_serve_spec(
            plan,
            &config.memsnap_binary,
            &config.log_path,
            config.working_dir.as_deref(),
            )
        } {
            Ok(spec) => spec,
            Err(error) => {
                remove_created_dirs(&created_dirs);
                return Err(error.into());
            }
        };
        let mut supervisor = ProcessSupervisor::new();
        let handle = match supervisor.spawn(&spec) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = remove_planned_sockets(&socket_paths);
                remove_created_dirs(&created_dirs);
                return Err(error.to_runtime_error().into());
            }
        };
        if let Err(error) = post_spawn(handle) {
            let kill_grace_ms = config.stop_policy.kill_grace_ms.max(1);
            let cleanup = kill_after_spawn_failure(&mut supervisor, handle, kill_grace_ms);
            let _ = remove_planned_sockets(&socket_paths);
            remove_created_dirs(&created_dirs);
            if let Err(cleanup_error) = cleanup {
                let partial = Self {
                    supervisor,
                    handle,
                    identity: plan.identity.clone(),
                    child_handles: plan.children.iter().map(|c| c.handle.clone()).collect(),
                    sockets: plan.socket_pairs(),
                    socket_paths,
                    created_dirs,
                    log_path: config.log_path,
                    max_log_tail_bytes: config.max_log_tail_bytes,
                    stop_policy: config.stop_policy,
                    kill_on_drop: true,
                    ready: ReadyInfo {
                        waited_ms: 0,
                        attempts: 0,
                    },
                };
                return Err(Box::new(FamilyServeSpawnFailure {
                    error,
                    cleanup_confirmed: false,
                    cleanup_error: Some(cleanup_error),
                    serve: Some(partial),
                }));
            }
            return Err(Box::new(FamilyServeSpawnFailure {
                error,
                cleanup_confirmed: true,
                cleanup_error: None,
                serve: None,
            }));
        }
        let policy = ReadyPolicy::new(config.ready_timeout_ms, FAMILY_SERVE_READY_PHASE)
            .with_poll_interval_ms(config.ready_poll_ms);
        let probe_paths = socket_paths.clone();
        #[cfg(test)]
        let injected_ready_failure = TEST_FAMILY_READY_FAILURE.with(|flag| flag.replace(false));
        #[cfg(not(test))]
        let injected_ready_failure = false;
        let ready: Result<ReadyInfo, String> = if injected_ready_failure {
            Err("injected family readiness failure".to_string())
        } else {
            supervisor
                .wait_ready_with(handle, &policy, move |_| {
                    probe_paths.iter().all(|path| is_socket_file(path))
                })
                .map_err(|error| error.to_string())
        };
        match ready {
            Ok(info) => Ok(Self {
                supervisor,
                handle,
                identity: plan.identity.clone(),
                child_handles: plan.children.iter().map(|c| c.handle.clone()).collect(),
                sockets: plan.socket_pairs(),
                socket_paths,
                created_dirs,
                log_path: config.log_path,
                max_log_tail_bytes: config.max_log_tail_bytes,
                stop_policy: config.stop_policy,
                kill_on_drop: true,
                ready: info,
            }),
            Err(error) => {
                let tail =
                    read_bounded_family_log_tail(&config.log_path, config.max_log_tail_bytes);
                let error = invalid(format!(
                    "memsnap family serve not ready: {error}; bounded log tail: {}",
                    tail.trim_end()
                ));
                let kill_grace_ms = config.stop_policy.kill_grace_ms.max(1);
                let cleanup = kill_after_spawn_failure(&mut supervisor, handle, kill_grace_ms);
                let _ = remove_planned_sockets(&socket_paths);
                remove_created_dirs(&created_dirs);
                if let Err(cleanup_error) = cleanup {
                    let partial = Self {
                        supervisor,
                        handle,
                        identity: plan.identity.clone(),
                        child_handles: plan.children.iter().map(|c| c.handle.clone()).collect(),
                        sockets: plan.socket_pairs(),
                        socket_paths,
                        created_dirs,
                        log_path: config.log_path,
                        max_log_tail_bytes: config.max_log_tail_bytes,
                        stop_policy: config.stop_policy,
                        kill_on_drop: true,
                        ready: ReadyInfo {
                            waited_ms: 0,
                            attempts: 0,
                        },
                    };
                    return Err(Box::new(FamilyServeSpawnFailure {
                        error,
                        cleanup_confirmed: false,
                        cleanup_error: Some(cleanup_error),
                        serve: Some(partial),
                    }));
                }
                Err(Box::new(FamilyServeSpawnFailure {
                    error,
                    cleanup_confirmed: true,
                    cleanup_error: None,
                    serve: None,
                }))
            }
        }
    }

    pub fn adopt(
        handle: ProcessHandle,
        identity: FamilyServeIdentity,
        child_handles: Vec<crate::sandbox_runtime::SandboxHandle>,
        sockets: Vec<ChildSocketPair>,
        log_path: PathBuf,
        stop_policy: StopPolicy,
    ) -> Result<Self, RuntimeError> {
        let mut supervisor = ProcessSupervisor::new();
        supervisor.adopt(handle)?;
        let socket_paths = sockets
            .iter()
            .flat_map(|pair| [pair.front.clone(), pair.backend.clone()])
            .collect();
        Ok(Self {
            supervisor,
            handle,
            identity,
            child_handles,
            sockets,
            socket_paths,
            created_dirs: Vec::new(),
            log_path,
            max_log_tail_bytes: MAX_FAMILY_SERVE_LOG_TAIL_BYTES,
            stop_policy,
            kill_on_drop: false,
            ready: ReadyInfo {
                waited_ms: 0,
                attempts: 0,
            },
        })
    }

    pub fn activate_adopted(&mut self) -> Result<(), RuntimeError> {
        self.supervisor.activate_adopted(self.handle)?;
        self.kill_on_drop = true;
        Ok(())
    }

    pub fn is_armed(&self) -> bool {
        self.kill_on_drop
    }

    pub fn identity(&self) -> &FamilyServeIdentity {
        &self.identity
    }

    pub fn handle(&self) -> ProcessHandle {
        self.handle
    }

    pub fn process_identity(&self) -> ProcessIdentity {
        self.handle.identity
    }

    pub fn pid(&self) -> u32 {
        self.handle.identity.pid
    }

    pub fn child_handles(&self) -> &[SandboxHandle] {
        &self.child_handles
    }

    pub fn child_sockets(&self) -> &[ChildSocketPair] {
        &self.sockets
    }

    pub fn socket_paths(&self) -> &[PathBuf] {
        &self.socket_paths
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn ready_info(&self) -> &ReadyInfo {
        &self.ready
    }

    /// Bounded tail of the serve log (defaults to the configured cap and is
    /// always clamped to [`MAX_FAMILY_SERVE_LOG_TAIL_BYTES`]).
    pub fn log_tail(&self, max_bytes: Option<usize>) -> String {
        let limit = max_bytes
            .unwrap_or(self.max_log_tail_bytes)
            .min(MAX_FAMILY_SERVE_LOG_TAIL_BYTES);
        read_bounded_family_log_tail(&self.log_path, limit)
    }

    pub fn exit_status(&self) -> Option<ExitInfo> {
        self.supervisor.exit_status(self.handle)
    }

    /// Non-blocking liveness check through the single supervisor reaper.
    pub fn is_running(&mut self) -> Result<bool, RuntimeError> {
        match self
            .supervisor
            .reap(self.handle)
            .map_err(RuntimeError::from)?
        {
            Some(_) => {
                let _ = self.cleanup_sockets();
                self.cleanup_dirs();
                Ok(false)
            }
            None => Ok(true),
        }
    }

    /// Wait for natural exit up to `timeout`; on exit, remove the planned
    /// sockets and return the reaped [`ExitInfo`]. `None` means still running.
    pub fn wait_exit(&mut self, timeout: Duration) -> Result<Option<ExitInfo>, RuntimeError> {
        let exit = self
            .supervisor
            .wait_exit(self.handle, timeout)
            .map_err(RuntimeError::from)?;
        if exit.is_some() {
            let sockets = self.cleanup_sockets();
            self.cleanup_dirs();
            sockets?;
        }
        Ok(exit)
    }

    /// Graceful stop (SIGTERM then SIGKILL per the configured policy) and
    /// socket cleanup. Idempotent once the process completed.
    pub fn stop(&mut self) -> Result<StopOutcome, RuntimeError> {
        let outcome = self
            .supervisor
            .stop(self.handle, &self.stop_policy)
            .map_err(RuntimeError::from)?;
        let sockets = self.cleanup_sockets();
        self.cleanup_dirs();
        sockets?;
        Ok(outcome)
    }

    /// Immediate SIGKILL and grouped cleanup with the given kill grace.
    pub fn kill(&mut self, kill_grace_ms: u64) -> Result<StopOutcome, RuntimeError> {
        let outcome = self
            .supervisor
            .kill(self.handle, kill_grace_ms.max(1))
            .map_err(RuntimeError::from)?;
        let sockets = self.cleanup_sockets();
        self.cleanup_dirs();
        sockets?;
        Ok(outcome)
    }

    /// Stop if needed, clean all sockets/dirs and return the bounded log tail
    /// plus explicit per-child `SERVED_CHILD` outcomes in plan order.
    pub fn shutdown(&mut self) -> Result<FamilyServeShutdown, RuntimeError> {
        let (already_exited, exit, term_signal_sent, kill_signal_sent, escalated) =
            match self.supervisor.exit_status(self.handle) {
                Some(exit) => (true, Some(exit), false, false, false),
                None => match self.supervisor.stop(self.handle, &self.stop_policy) {
                    Ok(outcome) => (
                        outcome.already_exited,
                        Some(outcome.exit),
                        outcome.term_signal_sent,
                        outcome.kill_signal_sent,
                        outcome.escalated,
                    ),
                    Err(error) => {
                        let _ = self.cleanup_sockets();
                        self.cleanup_dirs();
                        return Err(error.into());
                    }
                },
            };
        let sockets = self.cleanup_sockets();
        self.cleanup_dirs();
        let sockets_removed = sockets?;
        let log_tail = self.log_tail(None);
        let stats = parse_served_child_stats(&log_tail);
        let children = self
            .child_handles
            .iter()
            .enumerate()
            .map(|(index, handle)| FamilyServeChildReport {
                index,
                handle: handle.clone(),
                stats: stats.get(&index).cloned(),
            })
            .collect();
        Ok(FamilyServeShutdown {
            identity: self.identity.clone(),
            exit,
            already_exited,
            term_signal_sent,
            kill_signal_sent,
            escalated,
            sockets_removed,
            log_tail,
            children,
        })
    }

    fn cleanup_sockets(&mut self) -> Result<usize, RuntimeError> {
        remove_planned_sockets(&self.socket_paths)
    }

    fn cleanup_dirs(&mut self) {
        let dirs = std::mem::take(&mut self.created_dirs);
        remove_created_dirs(&dirs);
    }
}

impl std::fmt::Debug for MemsnapFamilyServe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemsnapFamilyServe")
            .field("handle", &self.handle)
            .field("identity", &self.identity)
            .field("log_path", &self.log_path)
            .finish()
    }
}

impl Drop for MemsnapFamilyServe {
    fn drop(&mut self) {
        if !self.kill_on_drop {
            return;
        }
        if self.supervisor.is_live(self.handle) {
            if let Err(error) = self
                .supervisor
                .kill(self.handle, self.stop_policy.kill_grace_ms.max(1))
            {
                eprintln!(
                    "agentvfs: family serve {} drop kill not confirmed: {error}",
                    self.identity.serve_id
                );
            }
        }
        if let Err(error) = self.cleanup_sockets() {
            eprintln!(
                "agentvfs: family serve {} drop socket cleanup failed: {error}",
                self.identity.serve_id
            );
        }
        self.cleanup_dirs();
    }
}

/// The primary memory store for a parent sandbox's typed config. The
/// optional parent layer is a plan/CLI input (`--parent-store`), not read
/// from ambient configuration by family planning.
pub fn store_from_config(config: &RuntimeConfigV1) -> &Path {
    &config.store
}

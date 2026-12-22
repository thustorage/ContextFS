//! Deployment-independent repository operations over an ObjectStore.
//!
//! This is the host-capable Rust workspace API: no RAFS image, VMM, mounted
//! inode table, or runtime snapshot is required. AgentVfs delegates the same
//! operations and keeps only mounted-view concerns in its own wrapper.

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::commit::{
    derive_turn_tool, encode_commit, runtime_reuse, Commit, EditOp, RuntimeCompat,
    RuntimeReuseDecision, RuntimeReuseInputs, COMMIT_TAG,
};
use crate::error::CasError;
use crate::hash::{object_hash, Hash, ZERO_HASH};
use crate::merge_state::{MergePlan, MergePlanStatus, MergeResolution};
use crate::object_store::ObjectStore;
use crate::tree_serialize::rebuild_working_tree;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitPublication {
    pub root: Hash,
    pub commit: Hash,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommitProvenance {
    pub agent_id: String,
    pub task_id: String,
    pub session_id: u64,
    pub policy_version: u32,
    pub label: String,
}

impl CommitProvenance {
    /// Encode a turn in the existing session_id field and a tool call in the
    /// existing label field, preserving the AVC1 wire format.
    pub fn turn_tool(agent_id: &str, task_id: &str, turn: u64, tool_call_id: &str) -> Self {
        Self {
            agent_id: agent_id.to_string(),
            task_id: task_id.to_string(),
            session_id: turn,
            policy_version: 0,
            label: format!("turn={turn} tool_call={tool_call_id}"),
        }
    }
}

/// Which side of a merge may donate its runtime snapshot to the published
/// merge commit. The selection NEVER merges memory: at most one side's
/// existing snapshot (manifest reference) is attached to the new commit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimeSelection {
    /// Never attach a runtime link — the historical link-free merge shape.
    None,
    /// Try `ours`, then `theirs`, in that fixed order: the first side whose
    /// snapshot is VALID for the merge tree is reused. Sides without a
    /// runtime link are skipped, and so is a linked-but-invalid side — a
    /// search, never an error.
    #[default]
    Automatic,
    /// Reuse `ours`' snapshot. A linked-but-invalid `ours` is a loud error;
    /// an unlinked `ours` simply carries no runtime link.
    Ours,
    /// Same discipline as `Ours`, for `theirs`.
    Theirs,
}

/// One side's runtime snapshot cleared for attachment to a merge commit:
/// the manifest reference plus the compatibility block the new commit
/// carries (the source's own — reuse never invents one).
#[derive(Clone, Debug)]
struct SelectedRuntime {
    mman: Hash,
    compat: Option<RuntimeCompat>,
}

/// The internal runtime-choice parameters of a merge publication.
#[derive(Clone, Copy, Debug)]
struct MergeRuntimeChoice {
    selection: RuntimeSelection,
    allow_legacy_unsafe: bool,
}

/// `merge_commit_with_provenance`'s default: search ours-then-theirs for a
/// reusable snapshot, fail closed on unknown compatibility.
const MERGE_RUNTIME_AUTOMATIC: MergeRuntimeChoice = MergeRuntimeChoice {
    selection: RuntimeSelection::Automatic,
    allow_legacy_unsafe: false,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FanInRequest {
    pub operation_id: String,
    pub target_branch: String,
    pub sources: Vec<String>,
    pub conflict_policy: crate::fan_in::FanInConflictPolicy,
    pub provenance: CommitProvenance,
}

#[doc(hidden)]
pub type FanInReplanHook = Box<dyn FnMut() -> io::Result<()> + Send + 'static>;

pub(crate) fn map_cas(e: CasError) -> io::Error {
    match e {
        CasError::Missing(_) => io::Error::from_raw_os_error(libc::ENOENT),
        CasError::InvalidInput(_) => io::Error::from_raw_os_error(libc::EINVAL),
        CasError::Corrupt(message) | CasError::Unreadable(message) => {
            eprintln!("agentvfs: CAS error: {message}");
            io::Error::from_raw_os_error(libc::EIO)
        }
        CasError::Io(e) => e,
    }
}

fn commit_timestamp_ns() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    now.as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(now.subsec_nanos() as u64)
}

fn store_commit(store: &ObjectStore, hash: &Hash) -> io::Result<Commit> {
    store.read_commit(hash).map_err(map_cas)
}

fn find_commit_by_tree(store: &ObjectStore, tree: &Hash) -> io::Result<Option<Hash>> {
    let mut stack: Vec<Hash> = store
        .list_refs()
        .map_err(map_cas)?
        .into_iter()
        .map(|(_, hash)| hash)
        .collect();
    let mut seen = BTreeSet::new();
    let mut best = None;
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) {
            continue;
        }
        if store.object_tag(&hash).map_err(map_cas)?.as_slice() != COMMIT_TAG {
            continue;
        }
        let commit = store.read_commit(&hash).map_err(map_cas)?;
        if commit.tree == *tree {
            best = Some(best.map_or(hash, |current: Hash| current.min(hash)));
        }
        stack.extend(commit.parents);
    }
    Ok(best)
}

/// The commit a ref whose target is a legacy tree must be migrated to:
/// the lowest commit already naming that tree, or a freshly minted
/// "legacy tree root" commit. Shared by the legacy-migration paths and the
/// workspace-session prepared-commit mint.
pub(crate) fn canonical_legacy_commit(store: &ObjectStore, tree: &Hash) -> io::Result<Hash> {
    if let Some(commit) = find_commit_by_tree(store, tree)? {
        return Ok(commit);
    }
    let mut commit = Commit::new(*tree, Vec::new(), 0);
    commit.label = "legacy tree root".into();
    store.write_commit(&commit).map_err(map_cas)
}

pub(crate) fn publish_tree_commit(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
) -> io::Result<CommitPublication> {
    let expected = store.read_ref(branch).map_err(map_cas)?;
    publish_tree_commit_expected(store, branch, root, expected)
}

fn publish_tree_commit_expected(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
    expected: Option<Hash>,
) -> io::Result<CommitPublication> {
    publish_tree_commit_expected_with_provenance(
        store,
        branch,
        root,
        expected,
        &CommitProvenance::default(),
        None,
    )
}

fn publish_tree_commit_expected_with_provenance(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
    expected: Option<Hash>,
    provenance: &CommitProvenance,
    structured_label: Option<&str>,
) -> io::Result<CommitPublication> {
    publish_tree_commit_expected_with_edit_ops(
        store,
        branch,
        root,
        expected,
        provenance,
        structured_label,
        &[],
    )
}

fn publish_tree_commit_expected_with_edit_ops(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
    expected: Option<Hash>,
    provenance: &CommitProvenance,
    structured_label: Option<&str>,
    edit_ops: &[EditOp],
) -> io::Result<CommitPublication> {
    let timestamp_ns = commit_timestamp_ns();
    let mut parents = Vec::new();
    let mut migrated_legacy: Option<Hash> = None;

    if let Some(head) = expected {
        match store.object_tag(&head).map_err(map_cas)?.as_slice() {
            tag if tag == COMMIT_TAG => {
                let previous = store.read_commit(&head).map_err(map_cas)?;
                if previous.tree == root {
                    return Ok(CommitPublication { root, commit: head });
                }
                parents.push(head);
            }
            b"tree" => {
                let legacy_id = canonical_legacy_commit(store, &head)?;
                if head == root {
                    if !store
                        .compare_and_swap_ref(branch, expected, &legacy_id)
                        .map_err(map_cas)?
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!("agentvfs: branch '{branch}' changed during legacy migration"),
                        ));
                    }
                    return Ok(CommitPublication {
                        root,
                        commit: legacy_id,
                    });
                }
                migrated_legacy = Some(legacy_id);
            }
            tag => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "agentvfs: branch '{branch}' has unsupported ref object tag {:?}",
                        String::from_utf8_lossy(tag)
                    ),
                ));
            }
        }
    }
    if let Some(parent) = migrated_legacy {
        parents.push(parent);
    }

    let mut commit = Commit::new(root, parents, timestamp_ns);
    commit.session_id = provenance.session_id;
    commit.policy_version = provenance.policy_version;
    commit.label = provenance.label.clone();
    commit.agent_id = provenance.agent_id.clone();
    commit.task_id = provenance.task_id.clone();
    let (turn_id, tool_call_id) = derive_turn_tool(
        provenance.session_id,
        structured_label.unwrap_or(&provenance.label),
    );
    commit.turn_id = turn_id;
    commit.tool_call_id = tool_call_id;
    commit.edit_ops = edit_ops.to_vec();
    let commit = store.write_commit(&commit).map_err(map_cas)?;
    if !store
        .compare_and_swap_ref(branch, expected, &commit)
        .map_err(map_cas)?
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("agentvfs: branch '{branch}' changed during commit"),
        ));
    }
    Ok(CommitPublication { root, commit })
}

pub(crate) fn reset_ref_to_tree(store: &ObjectStore, branch: &str, root: Hash) -> io::Result<Hash> {
    let expected = store.read_ref(branch).map_err(map_cas)?;
    if let Some(head) = expected {
        if store.object_tag(&head).map_err(map_cas)?.as_slice() == COMMIT_TAG
            && store.read_commit(&head).map_err(map_cas)?.tree == root
        {
            return Ok(head);
        }
    }
    let target = canonical_legacy_commit(store, &root)?;
    crate::retention::retain_ref_history(store, branch, expected).map_err(map_cas)?;
    if !store
        .compare_and_swap_ref(branch, expected, &target)
        .map_err(map_cas)?
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("agentvfs: branch '{branch}' changed during reset"),
        ));
    }
    Ok(target)
}

pub(crate) fn reset_ref_to_target(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
    target: Option<Hash>,
) -> io::Result<Hash> {
    let Some(target) = target else {
        return reset_ref_to_tree(store, branch, root);
    };
    if store.tree_root_for_ref(&target).map_err(map_cas)? != root {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "agentvfs: reset commit does not name the requested tree",
        ));
    }
    let expected = store.read_ref(branch).map_err(map_cas)?;
    if expected == Some(target) {
        return Ok(target);
    }
    crate::retention::retain_ref_history(store, branch, expected).map_err(map_cas)?;
    if !store
        .compare_and_swap_ref(branch, expected, &target)
        .map_err(map_cas)?
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("agentvfs: branch '{branch}' changed during reset"),
        ));
    }
    Ok(target)
}

/// One live workspace in the repository registry. The registry holds the
/// working tree WEAKLY: the workspace owns the only strong reference, so
/// dropping the `Workspace` value frees the tree and the entry goes stale
/// (no strong Repository↔Workspace cycle, and no leak keeps GC blocked).
struct WorkspaceRegistration {
    id: u64,
    branch: String,
    tree: Weak<WorkingTree>,
}

const FAN_IN_OPERATION_SHARDS: usize = 256;

pub struct Repository {
    store: Arc<ObjectStore>,
    /// Repo-wide gate. Exclusive for GC and whole-repository mutations;
    /// shared for per-workspace commits, read-only report/ref listings, and
    /// fan-in plan/report work. Merge publication shares it too and
    /// serializes branch advancement through the ref CAS. Lock order: control ->
    /// workspaces -> tree (and tree.control() inside the shared gate).
    control: RwLock<()>,
    /// Stable operation-id shards keep one operation single-writer while
    /// allowing unrelated fan-ins to overlap.
    fan_in_operations: [Mutex<()>; FAN_IN_OPERATION_SHARDS],
    fan_in_replan_hook: Mutex<Option<FanInReplanHook>>,
    /// Live workspaces on this repository, guarded by its own mutex. Lock
    /// order: control → workspaces → tree. Nothing may take the control lock
    /// while holding the workspaces mutex (that would invert the order).
    workspaces: Mutex<Vec<WorkspaceRegistration>>,
    next_workspace_id: AtomicU64,
    merge_options: crate::merge::MergeOptions,
    merge_registry: Option<crate::merge_plugins::PluginRegistry>,
    merge_extended: bool,
}

impl Repository {
    pub fn new(store: ObjectStore) -> Self {
        Self::from_arc(Arc::new(store))
    }

    pub fn from_arc(store: Arc<ObjectStore>) -> Self {
        Self {
            store,
            control: RwLock::new(()),
            fan_in_operations: std::array::from_fn(|_| Mutex::new(())),
            fan_in_replan_hook: Mutex::new(None),
            workspaces: Mutex::new(Vec::new()),
            next_workspace_id: AtomicU64::new(1),
            merge_options: crate::merge::MergeOptions::default(),
            merge_registry: None,
            merge_extended: false,
        }
    }

    pub fn configure_merge(
        &mut self,
        options: crate::merge::MergeOptions,
        registry: Option<crate::merge_plugins::PluginRegistry>,
    ) -> crate::error::Result<()> {
        options.validate(registry.as_ref())?;
        self.merge_options = options;
        self.merge_registry = registry;
        self.merge_extended = true;
        Ok(())
    }

    pub fn merge_context(&self) -> crate::merge::MergeContext<'_> {
        crate::merge::MergeContext {
            options: self.merge_options.clone(),
            registry: self.merge_registry.as_ref(),
        }
    }

    /// The exclusive repo-wide gate: GC and every branch-moving verb.
    pub(crate) fn lock(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.control.write().expect("repository control poisoned")
    }

    /// The shared repo-wide gate: a commit holds it while working on its own
    /// workspace, so GC and the branch-moving verbs stay out without
    /// serializing commits against each other. The read-only listings
    /// (`fan_in_status`, `fan_in_reports`, `remote_refs`) hold it too:
    /// their objects are immutable or atomically published, while GC and
    /// whole-repository mutations stay excluded. Fan-in plan builds,
    /// plan/report writes, publication probes and merge publication share it.
    pub(crate) fn lock_shared(&self) -> std::sync::RwLockReadGuard<'_, ()> {
        self.control.read().expect("repository control poisoned")
    }

    pub fn store(&self) -> &ObjectStore {
        &self.store
    }

    pub(crate) fn store_arc(&self) -> Arc<ObjectStore> {
        self.store.clone()
    }

    /// Register a live workspace so GC can see its uncommitted delta. Called
    /// with the control lock held (workspace_create/workspace_attach), so the
    /// workspaces mutex is taken in the documented order. The tree is held
    /// weakly: the entry dies with the workspace's own strong reference.
    pub(crate) fn register_workspace(&self, branch: &str, tree: &Arc<WorkingTree>) -> u64 {
        let id = self.next_workspace_id.fetch_add(1, Ordering::Relaxed);
        let mut workspaces = self.lock_workspaces();
        Self::prune_stale_workspaces_locked(&mut workspaces);
        workspaces.push(WorkspaceRegistration {
            id,
            branch: branch.to_string(),
            tree: Arc::downgrade(tree),
        });
        id
    }

    /// Remove one workspace's registration. Runs from `Drop for Workspace`
    /// with NO lock held, so only the workspaces mutex is taken — never the
    /// control lock (the registry→control direction is forbidden).
    pub(crate) fn unregister_workspace(&self, id: u64) {
        let mut workspaces = self.lock_workspaces();
        workspaces.retain(|registration| registration.id != id);
    }

    fn lock_workspaces(&self) -> std::sync::MutexGuard<'_, Vec<WorkspaceRegistration>> {
        self.workspaces
            .lock()
            .expect("repository workspace registry poisoned")
    }

    fn prune_stale_workspaces_locked(workspaces: &mut Vec<WorkspaceRegistration>) {
        workspaces.retain(|registration| registration.tree.strong_count() > 0);
    }

    /// GC gate: refuse while ANY live workspace on this store carries an
    /// uncommitted delta. The refusal is independent of the pending set —
    /// drained-and-fsynced delta objects are durable but reachable from no
    /// ref, so compaction would still drop them. The caller must hold the
    /// control lock (lock order control → workspaces → tree; each tree lock
    /// is taken only for the emptiness probe).
    pub(crate) fn assert_gc_safe(&self) -> io::Result<()> {
        let mut workspaces = self.lock_workspaces();
        Self::prune_stale_workspaces_locked(&mut workspaces);
        for registration in workspaces.iter() {
            if let Some(tree) = registration.tree.upgrade() {
                if tree.has_pending_delta() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "agentvfs: gc refused: workspace '{}' has an uncommitted delta; \
                             commit it or drop the workspace first",
                            registration.branch
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn assert_branch_clean(&self, branch: &str) -> io::Result<()> {
        let _control = self.lock_shared();
        let mut workspaces = self.lock_workspaces();
        Self::prune_stale_workspaces_locked(&mut workspaces);
        for registration in workspaces.iter().filter(|item| item.branch == branch) {
            if registration
                .tree
                .upgrade()
                .is_some_and(|tree| tree.has_pending_delta())
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "agentvfs: fan-in target '{branch}' has an uncommitted workspace delta"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Run store GC with the workspace registry gate: any live workspace with
    /// an uncommitted delta makes it fail loudly, even after the objects were
    /// drained and fsynced. Clean workspaces never block.
    pub fn gc(&self) -> io::Result<()> {
        let _control = self.control.write().expect("repository control poisoned");
        self.assert_gc_safe()?;
        self.store.gc(false).map_err(map_cas)?;
        Ok(())
    }

    /// Delete every retention ref of `branch` whose target is provably
    /// contained in the current branch head's closure (commit-parent
    /// reachability, or a legacy tree equal to the head's tree). Unprovable
    /// roots — including everything on an unborn branch — are kept, and a
    /// partial prune leaves the remaining retention refs in place (each
    /// deletion is atomic; a re-run finishes the job).
    pub fn prune_redundant_history(&self, branch: &str) -> io::Result<usize> {
        let _control = self.control.write().expect("repository control poisoned");
        crate::retention::prune_redundant_history(&self.store, branch).map_err(map_cas)
    }

    /// Restore files or directories from `source` — a commit or a legacy tree
    /// hash — into the existing dirty overlay of `tree`. The branch ref never
    /// moves, uncommitted state on other paths is preserved, a path the
    /// source lacks is tombstoned (with its subtree), and directory restores
    /// are recursive: the overlay under the path is made to match the source
    /// exactly (extra local paths under it are removed, source tombstones are
    /// carried). Structural file↔dir conflicts are rejected loudly BEFORE any
    /// mutation, leaving the workspace untouched. Returns the post-restore
    /// live diff.
    ///
    /// The source closure is protected by a pack-store pin for the whole
    /// operation, so a concurrent GC refuses instead of reclaiming objects
    /// mid-read.
    pub fn restore_paths(
        &self,
        branch: &str,
        tree: &WorkingTree,
        source: &Hash,
        paths: &[&[u8]],
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let _control = self.control.write().expect("repository control poisoned");
        if paths.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: restore requires at least one path",
            ));
        }
        let source_root = self.store.tree_root_for_ref(source).map_err(map_cas)?;
        let _pins = RestorePins::acquire(&self.store, &source_root)?;
        let directives = plan_restore(&self.store, &source_root, paths)?;
        tree.restore_apply(|view| {
            let mut removes = Vec::new();
            let mut upserts = Vec::new();
            for directive in &directives {
                directive.apply_to_view(view, &mut removes, &mut upserts)?;
            }
            Ok((removes, upserts, ()))
        })?;
        crate::inspection::live_diff(&self.store, branch, tree).map_err(map_cas)
    }

    /// Publish an explicitly materialized tree. The caller must derive it
    /// from the branch's current head; mutable workspaces should prefer
    /// `commit_working_tree`, which rejects stale views.
    pub fn commit_tree(&self, branch: &str, root: Hash) -> io::Result<CommitPublication> {
        let _control = self.control.write().expect("repository control poisoned");
        publish_tree_commit(&self.store, branch, root)
    }

    /// Commit a mutable WorkingTree only when its base identity still matches
    /// the branch head. That sampled head is also the final CAS expected-old,
    /// so a concurrent advance loses with WouldBlock instead of accepting old
    /// content. Merge/reset advances require a rebuild first.
    /// Successful publication refreshes the view for the next commit. If that
    /// refresh fails, the ref is already advanced and the next attempt still
    /// requires an explicit rebuild. AgentVfs checkpoints intentionally keep
    /// using `commit_tree`: their base_root stays frozen until the next swap.
    pub fn commit_working_tree(
        &self,
        branch: &str,
        tree: &WorkingTree,
    ) -> io::Result<CommitPublication> {
        self.commit_working_tree_with_provenance(branch, tree, &CommitProvenance::default())
    }

    pub fn commit_working_tree_with_provenance(
        &self,
        branch: &str,
        tree: &WorkingTree,
        provenance: &CommitProvenance,
    ) -> io::Result<CommitPublication> {
        self.commit_working_tree_with_edit_ops(branch, tree, provenance, &[])
    }

    pub fn commit_working_tree_with_edit_ops(
        &self,
        branch: &str,
        tree: &WorkingTree,
        provenance: &CommitProvenance,
        edit_ops: &[EditOp],
    ) -> io::Result<CommitPublication> {
        // A commit needs no repo-wide exclusion: the shared gate keeps GC and
        // the branch-moving verbs out, and this tree's own control lock keeps
        // two commits on the same workspace apart. Commits on different
        // workspaces therefore overlap; the ref CAS remains the publication
        // serialization point.
        let _gate = self.lock_shared();
        let _workspace = tree.control();
        let expected = self.store.read_ref(branch).map_err(map_cas)?;
        let expected_root = match expected {
            Some(target) => Some(self.store.tree_root_for_ref(&target).map_err(map_cas)?),
            None => None,
        };
        if tree.base_root() != expected_root {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "agentvfs: working tree is behind branch '{branch}'; refresh or rebuild it before commit"
                ),
            ));
        }
        let root = crate::tree_serialize::serialize_working_tree_v2(
            tree,
            &self.store,
            &mut Vec::new(),
            None,
        )
        .map_err(map_cas)?;
        let published = publish_tree_commit_expected_with_edit_ops(
            &self.store,
            branch,
            root,
            expected,
            provenance,
            None,
            edit_ops,
        )?;
        rebuild_working_tree(&root, &self.store, tree).map_err(map_cas)?;
        Ok(published)
    }

    /// Move a branch ref. Rebuild dependent WorkingTrees before committing;
    /// `commit_working_tree` rejects them while their base is stale.
    pub fn reset_to_tree(&self, branch: &str, root: Hash) -> io::Result<Hash> {
        let _control = self.control.write().expect("repository control poisoned");
        reset_ref_to_tree(&self.store, branch, root)
    }

    /// Move a branch ref to an exact commit. Rebuild dependent WorkingTrees
    /// before committing; `commit_working_tree` rejects stale views.
    pub fn reset_to_target(
        &self,
        branch: &str,
        root: Hash,
        target: Option<Hash>,
    ) -> io::Result<Hash> {
        let _control = self.control.write().expect("repository control poisoned");
        reset_ref_to_target(&self.store, branch, root, target)
    }

    /// Revert a commit or legacy tree by publishing its root as a new commit
    /// whose parent is the current branch head. Unlike reset_to_target, the
    /// head moves forward. An unborn branch creates a root commit.
    pub fn revert(&self, branch: &str, target: &Hash) -> io::Result<CommitPublication> {
        self.revert_with_provenance(branch, target, &CommitProvenance::default())
    }

    pub fn revert_with_provenance(
        &self,
        branch: &str,
        target: &Hash,
        provenance: &CommitProvenance,
    ) -> io::Result<CommitPublication> {
        let _control = self.lock();
        let root = self.store.tree_root_for_ref(target).map_err(map_cas)?;
        let expected = self.store.read_ref(branch).map_err(map_cas)?;
        let mut provenance = provenance.clone();
        let structured_label = provenance.label.clone();
        if provenance.label.is_empty() {
            provenance.label = format!("revert {target}");
        } else {
            provenance.label = format!("revert {target}; {}", provenance.label);
        }
        publish_tree_commit_expected_with_provenance(
            &self.store,
            branch,
            root,
            expected,
            &provenance,
            Some(&structured_label),
        )
    }

    /// Read-only over the store and the tree, so it shares the commit gate
    /// (GC and the branch-moving verbs stay out) and takes this tree's own
    /// control lock: a commit on THIS workspace keeps the head/delta pair
    /// consistent, and commits on other workspaces no longer park behind a
    /// status poll.
    pub fn status(
        &self,
        branch: &str,
        tree: &WorkingTree,
    ) -> io::Result<crate::inspection::RepositoryStatus> {
        let _gate = self.lock_shared();
        let _workspace = tree.control();
        crate::inspection::status(&self.store, branch, tree).map_err(map_cas)
    }

    /// Read-only like [`Self::status`] and gated the same way.
    pub fn live_diff(
        &self,
        branch: &str,
        tree: &WorkingTree,
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let _gate = self.lock_shared();
        let _workspace = tree.control();
        crate::inspection::live_diff(&self.store, branch, tree).map_err(map_cas)
    }

    /// Read-only over immutable objects, so it shares the commit gate.
    pub fn committed_diff(
        &self,
        from: &Hash,
        to: &Hash,
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let _gate = self.lock_shared();
        crate::inspection::committed_diff(&self.store, from, to).map_err(map_cas)
    }

    pub fn log(
        &self,
        branch: &str,
        limit: usize,
    ) -> io::Result<Vec<crate::inspection::CommitSummary>> {
        // One ref read plus immutable objects: the shared gate is enough.
        let _gate = self.lock_shared();
        let Some(head) = self.store.read_ref(branch).map_err(map_cas)? else {
            return Ok(Vec::new());
        };
        match self.store.object_tag(&head).map_err(map_cas)?.as_slice() {
            tag if tag == COMMIT_TAG => {
                crate::inspection::log_walk(&self.store, Some(head), limit).map_err(map_cas)
            }
            b"tree" => {
                if let Some(commit) = find_commit_by_tree(&self.store, &head)? {
                    return crate::inspection::log_walk(&self.store, Some(commit), limit)
                        .map_err(map_cas);
                }
                if limit == 0 {
                    return Ok(Vec::new());
                }
                let mut commit = Commit::new(head, Vec::new(), 0);
                commit.label = "legacy tree root".into();
                let id = object_hash(COMMIT_TAG, &encode_commit(&commit).map_err(map_cas)?);
                Ok(vec![crate::inspection::CommitSummary { id, commit }])
            }
            tag => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "agentvfs: cannot log ref with object tag {:?}",
                    String::from_utf8_lossy(tag)
                ),
            )),
        }
    }

    /// Read-only over immutable objects, so it shares the commit gate.
    pub fn show(&self, target: &Hash) -> io::Result<crate::inspection::CommitDetails> {
        let _gate = self.lock_shared();
        crate::inspection::show(&self.store, target).map_err(map_cas)
    }

    #[doc(hidden)]
    pub fn set_fan_in_replan_hook_for_test(&self, hook: Option<FanInReplanHook>) {
        *self
            .fan_in_replan_hook
            .lock()
            .expect("fan-in replan hook mutex poisoned") = hook;
    }

    pub(crate) fn fire_fan_in_replan_hook(&self) -> io::Result<()> {
        let mut hook = self
            .fan_in_replan_hook
            .lock()
            .expect("fan-in replan hook mutex poisoned");
        match hook.as_mut() {
            Some(hook) => hook(),
            None => Ok(()),
        }
    }

    fn fan_in_operation(&self, operation_id: &str) -> io::Result<std::sync::MutexGuard<'_, ()>> {
        let key = crate::fan_in::fan_in_operation_key(operation_id).map_err(map_cas)?;
        Ok(self.fan_in_operations[usize::from(key.0[0])]
            .lock()
            .expect("fan-in operation mutex poisoned"))
    }

    /// Run or resume an operation through its stable single-writer shard.
    /// Independent Repository instances must not run, abort, or forget
    /// operations on the same store concurrently; the resident authority
    /// enforces that ownership for pack stores.
    pub fn fan_in(&self, request: &FanInRequest) -> io::Result<crate::fan_in::FanInReport> {
        let _operation = self.fan_in_operation(&request.operation_id)?;
        crate::fan_in_run::run(self, request)
    }

    /// Resume a stored fan-in operation by id through the same single-writer
    /// operation lock as `fan_in`. Terminal reports (Complete/Aborted) are
    /// returned untouched and an unknown id is NotFound. A conflicted step
    /// publishes once its durable plan is fully resolved; a stale resolved
    /// plan is replanned against the current head while keeping compatible
    /// resolutions.
    pub fn fan_in_continue(&self, operation_id: &str) -> io::Result<crate::fan_in::FanInReport> {
        let _operation = self.fan_in_operation(operation_id)?;
        crate::fan_in_run::continue_run(self, operation_id)
    }

    /// The stored report for one operation. Journal records are immutable,
    /// pointer updates are serialized per operation, and `fan_in_forget`
    /// excludes readers with the exclusive gate. The shared gate therefore
    /// lets status polls run beside commits without exposing a partial report.
    pub fn fan_in_status(&self, operation_id: &str) -> io::Result<crate::fan_in::FanInReport> {
        let _gate = self.lock_shared();
        Ok(self
            .store
            .read_fan_in_report(operation_id)
            .map_err(map_cas)?
            .report)
    }

    /// Every stored report, sorted by operation id. Read-only like
    /// [`Self::fan_in_status`] and gated the same way: the shared gate keeps
    /// GC and the branch-moving verbs out without serializing against
    /// commits.
    pub fn fan_in_reports(&self) -> io::Result<Vec<crate::fan_in::FanInReport>> {
        let _gate = self.lock_shared();
        Ok(self
            .store
            .list_fan_in_reports()
            .map_err(map_cas)?
            .into_iter()
            .map(|stored| stored.report)
            .collect())
    }

    pub fn fan_in_abort(&self, operation_id: &str) -> io::Result<crate::fan_in::FanInReport> {
        let _operation = self.fan_in_operation(operation_id)?;
        crate::fan_in_run::abort(self, operation_id)
    }

    pub fn fan_in_forget(&self, operation_id: &str) -> io::Result<bool> {
        let _operation = self.fan_in_operation(operation_id)?;
        crate::fan_in_run::forget(self, operation_id)
    }

    /// The `remotes/` refs, optionally filtered by `prefix`. Read-only:
    /// every verb that moves them (`fetch_ref`, `remote_prune`,
    /// `remote_forget`) takes the exclusive gate, so the shared gate is
    /// enough and a listing no longer blocks commits.
    pub fn remote_refs(&self, prefix: Option<&str>) -> io::Result<Vec<crate::remote::RemoteRef>> {
        let _gate = self.lock_shared();
        crate::remote::list_remote_refs(&self.store, prefix).map_err(map_cas)
    }

    pub fn remote_prune(&self, name: &str, expected: Hash) -> io::Result<bool> {
        crate::remote::validate_remote_ref(name).map_err(map_cas)?;
        let _control = self.lock();
        let Some(current) = self.store.read_ref(name).map_err(map_cas)? else {
            return Ok(false);
        };
        let mut workspaces = self.lock_workspaces();
        Self::prune_stale_workspaces_locked(&mut workspaces);
        if workspaces.iter().any(|workspace| workspace.branch == name) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: remote ref '{name}' is attached to a live workspace"),
            ));
        }
        drop(workspaces);
        if current != expected {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: remote ref '{name}' changed during prune"),
            ));
        }
        crate::retention::retain_ref_history(&self.store, name, Some(expected)).map_err(map_cas)?;
        if !self
            .store
            .compare_and_delete_ref(name, &expected)
            .map_err(map_cas)?
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: remote ref '{name}' changed during prune"),
            ));
        }
        Ok(true)
    }

    pub fn remote_forget(&self, name: &str, head: &Hash) -> io::Result<bool> {
        crate::remote::validate_remote_ref(name).map_err(map_cas)?;
        let _control = self.lock();
        crate::retention::forget_ref_history(&self.store, name, head).map_err(map_cas)
    }

    pub fn branch_delete(&self, name: &str) -> io::Result<bool> {
        let _control = self.lock();
        let Some(head) = self.store.read_ref(name).map_err(map_cas)? else {
            return Ok(false);
        };
        crate::retention::retain_ref_history(&self.store, name, Some(head)).map_err(map_cas)?;
        self.store.delete_ref(name).map_err(map_cas)
    }

    pub fn fetch_ref(
        &self,
        source: &ObjectStore,
        source_ref: &str,
        remote_ref: &str,
        expected_old: Option<Hash>,
    ) -> io::Result<crate::transfer::FetchOutcome> {
        let _control = self.control.write().expect("repository control poisoned");
        crate::transfer::fetch_ref(source, source_ref, &self.store, remote_ref, expected_old)
            .map_err(map_cas)
    }

    fn normalize_merge_ref(&self, branch: &str, target: Hash) -> io::Result<Hash> {
        if self.store.object_tag(&target).map_err(map_cas)?.as_slice() == COMMIT_TAG {
            return Ok(target);
        }
        let root = self.store.tree_root_for_ref(&target).map_err(map_cas)?;
        let tree = WorkingTree::new();
        rebuild_working_tree(&root, &self.store, &tree).map_err(map_cas)?;
        crate::working_tree::ensure_working_tree_identities(&self.store, &tree).map_err(map_cas)?;
        let root = crate::merge_state::serialize_merge_tree(&tree, &self.store).map_err(map_cas)?;
        reset_ref_to_tree(&self.store, branch, root)
    }

    fn build_merge_plan(&self, ours: Hash, theirs: Hash, target: &str) -> io::Result<MergePlan> {
        if self.merge_extended {
            let ctx = self.merge_context();
            let (plan, report) = self.build_merge_plan_ctx(ours, theirs, target, &ctx)?;
            self.write_merge_plan_ctx(&plan, report, &ctx.options)?;
            return Ok(plan);
        }
        let base = crate::merge::merge_base(&self.store, &ours, &theirs)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "agentvfs: no common ancestor")
            })?;
        let (kind, tree, conflicts) = if ours == theirs {
            (
                crate::merge::MergeKind::UpToDate,
                Some(store_commit(&self.store, &ours)?.tree),
                Vec::new(),
            )
        } else if base == ours {
            (
                crate::merge::MergeKind::FastForward,
                Some(store_commit(&self.store, &theirs)?.tree),
                Vec::new(),
            )
        } else if base == theirs {
            (
                crate::merge::MergeKind::UpToDate,
                Some(store_commit(&self.store, &ours)?.tree),
                Vec::new(),
            )
        } else {
            match crate::merge::three_way_merge(&self.store, &base, &ours, &theirs)
                .map_err(map_cas)?
            {
                crate::merge::MergeTreeOutcome::Merged(tree) => {
                    crate::working_tree::ensure_working_tree_identities_with_memo(
                        &self.store,
                        &tree,
                        &mut crate::attrs::AttrsMemo::new(),
                    )
                    .map_err(map_cas)?;
                    (
                        crate::merge::MergeKind::Merge,
                        Some(
                            crate::merge_state::serialize_merge_tree(&tree, &self.store)
                                .map_err(map_cas)?,
                        ),
                        Vec::new(),
                    )
                }
                crate::merge::MergeTreeOutcome::Conflicts(conflicts) => {
                    (crate::merge::MergeKind::Merge, None, conflicts)
                }
            }
        };
        let status = if conflicts.is_empty() {
            MergePlanStatus::Ready
        } else {
            MergePlanStatus::Open
        };
        let mut plan = MergePlan {
            id: ZERO_HASH,
            target_branch: target.to_string(),
            base,
            ours,
            theirs,
            kind,
            tree,
            prepared_commit: None,
            status,
            conflicts,
        };
        plan.id = crate::merge_state::merge_plan_id(&plan).map_err(map_cas)?;
        Ok(plan)
    }

    fn build_merge_plan_ctx(
        &self,
        ours: Hash,
        theirs: Hash,
        target: &str,
        ctx: &crate::merge::MergeContext<'_>,
    ) -> io::Result<(MergePlan, crate::merge::MergeReport)> {
        ctx.options.validate(ctx.registry).map_err(map_cas)?;
        let base = crate::merge::merge_base(&self.store, &ours, &theirs)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "agentvfs: no common ancestor")
            })?;
        let options_digest = ctx.options.digest();
        let mut report = crate::merge::MergeReport {
            version: crate::merge::MERGE_REPORT_VERSION,
            engine: crate::merge::MergeEngineKind::Legacy,
            base,
            ours,
            theirs,
            options_digest,
            renames: Vec::new(),
            events: Vec::new(),
            paths: Vec::new(),
        };
        let (kind, tree, conflicts) = if ours == theirs {
            (
                crate::merge::MergeKind::UpToDate,
                Some(store_commit(&self.store, &ours)?.tree),
                Vec::new(),
            )
        } else if base == ours {
            (
                crate::merge::MergeKind::FastForward,
                Some(store_commit(&self.store, &theirs)?.tree),
                Vec::new(),
            )
        } else if base == theirs {
            (
                crate::merge::MergeKind::UpToDate,
                Some(store_commit(&self.store, &ours)?.tree),
                Vec::new(),
            )
        } else {
            let mut memo = crate::attrs::AttrsMemo::new();
            let run = crate::merge::three_way_merge_ctx_with_memo(
                &self.store,
                &base,
                &ours,
                &theirs,
                ctx,
                &mut memo,
            )
            .map_err(map_cas)?;
            report = run.report;
            match run.outcome {
                crate::merge::MergeTreeOutcome::Merged(tree) => {
                    crate::working_tree::ensure_working_tree_identities_with_memo(
                        &self.store,
                        &tree,
                        &mut memo,
                    )
                    .map_err(map_cas)?;
                    (
                        crate::merge::MergeKind::Merge,
                        Some(
                            crate::merge_state::serialize_merge_tree(&tree, &self.store)
                                .map_err(map_cas)?,
                        ),
                        Vec::new(),
                    )
                }
                crate::merge::MergeTreeOutcome::Conflicts(conflicts) => {
                    (crate::merge::MergeKind::Merge, None, conflicts)
                }
            }
        };
        let status = if conflicts.is_empty() {
            MergePlanStatus::Ready
        } else {
            MergePlanStatus::Open
        };
        let mut plan = MergePlan {
            id: ZERO_HASH,
            target_branch: target.to_string(),
            base,
            ours,
            theirs,
            kind,
            tree,
            prepared_commit: None,
            status,
            conflicts,
        };
        plan.id = crate::merge_state::merge_plan_id_with_options(&plan, &options_digest)
            .map_err(map_cas)?;
        Ok((plan, report))
    }

    fn write_merge_plan_ctx(
        &self,
        plan: &MergePlan,
        report: crate::merge::MergeReport,
        options: &crate::merge::MergeOptions,
    ) -> io::Result<()> {
        self.store.write_merge_plan(plan).map_err(map_cas)?;
        self.store
            .write_merge_plan_extras(
                &plan.id,
                &crate::merge_state::MergePlanExtras::with_options(
                    plan.id,
                    report,
                    options.clone(),
                ),
            )
            .map_err(map_cas)
    }

    /// The commit a Ready plan publishes: a pure function of the plan, the
    /// provenance, and the runtime selection, so minting it earlier or twice
    /// cannot change what a retry would publish.
    fn build_merge_commit(
        plan: &MergePlan,
        root: Hash,
        provenance: &CommitProvenance,
        selected: Option<&SelectedRuntime>,
    ) -> Commit {
        let mut commit = Commit::new(root, vec![plan.ours, plan.theirs], commit_timestamp_ns());
        let merge_label = format!("merge {} into {}", plan.theirs, plan.target_branch);
        if provenance.label.is_empty() {
            commit.label = merge_label;
        } else {
            commit.label = format!("{merge_label}; {}", provenance.label);
        }
        commit.session_id = provenance.session_id;
        commit.policy_version = provenance.policy_version;
        commit.agent_id = provenance.agent_id.clone();
        commit.task_id = provenance.task_id.clone();
        // The raw provenance label (before the merge prefix) is the
        // p135-encoded segment, if any.
        let (turn_id, tool_call_id) = derive_turn_tool(provenance.session_id, &provenance.label);
        commit.turn_id = turn_id;
        commit.tool_call_id = tool_call_id;
        if let Some(selected) = selected {
            commit.runtime_snapshot_ref = Some(selected.mman);
            commit.runtime_compat = selected.compat.clone();
        }
        commit
    }

    /// Mint the commit a Ready, link-free plan will publish, before the plan is
    /// written, so `merge_commit` publishes without rewriting the plan to
    /// record `prepared_commit`. The plan is still the only durable record of
    /// that commit, and the write-before-reference order is unchanged: the
    /// plan's own `fsync_pending` makes the commit durable before the plan
    /// pointer that names it lands.
    ///
    /// Plans whose parents carry a runtime link keep minting at publish time:
    /// `merge_commit` re-derives the selection there and requires it to match
    /// the prepared commit, so an earlier mint would turn a memory-layer race
    /// into a hard error.
    fn prepare_link_free_merge_commit(
        &self,
        plan: &mut MergePlan,
        provenance: &CommitProvenance,
    ) -> io::Result<()> {
        if plan.kind != crate::merge::MergeKind::Merge
            || plan.unresolved()
            || plan.prepared_commit.is_some()
        {
            return Ok(());
        }
        let Some(root) = plan.tree else {
            return Ok(());
        };
        if self
            .select_merge_runtime(plan, root, MERGE_RUNTIME_AUTOMATIC)?
            .is_some()
        {
            return Ok(());
        }
        let commit = Self::build_merge_commit(plan, root, provenance, None);
        let commit = self.store.write_commit(&commit).map_err(map_cas)?;
        plan.prepared_commit = Some(commit);
        Ok(())
    }

    pub fn merge_plan_with_context(
        &self,
        source: &str,
        target: &str,
        ctx: &crate::merge::MergeContext<'_>,
    ) -> io::Result<MergePlan> {
        if source == target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: cannot merge a branch into itself",
            ));
        }
        let _control = self.control.write().expect("repository control poisoned");
        let ours = self
            .store
            .read_ref(target)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: target branch '{target}' has no head"),
                )
            })?;
        let theirs = self
            .store
            .read_ref(source)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: source branch '{source}' has no head"),
                )
            })?;
        let ours = self.normalize_merge_ref(target, ours)?;
        let theirs = self.normalize_merge_ref(source, theirs)?;
        let (plan, report) = self.build_merge_plan_ctx(ours, theirs, target, ctx)?;
        self.write_merge_plan_ctx(&plan, report, &ctx.options)?;
        Ok(plan)
    }

    pub(crate) fn prepare_merge_plan_from_commit(
        &self,
        source: Hash,
        target: &str,
    ) -> io::Result<MergePlan> {
        if self.merge_extended {
            return self.prepare_merge_plan_from_commit_with_context(
                source,
                target,
                &self.merge_context(),
            );
        }
        // A commit target moves no ref below, so the build runs under the
        // shared gate; a legacy tree ref is normalized by resetting the
        // branch, which keeps the exclusive gate.
        let gate = self.lock_shared();
        let ours = self.plan_target_head(target)?;
        if self.is_commit(ours)? {
            self.require_commit_source(source)?;
            return self.build_merge_plan(ours, source, target);
        }
        drop(gate);
        let _control = self.lock();
        let ours = self.plan_target_head(target)?;
        self.require_commit_source(source)?;
        let ours = self.normalize_merge_ref(target, ours)?;
        self.build_merge_plan(ours, source, target)
    }

    pub(crate) fn prepare_merge_plan_from_commit_with_context(
        &self,
        source: Hash,
        target: &str,
        ctx: &crate::merge::MergeContext<'_>,
    ) -> io::Result<MergePlan> {
        self.prepare_merge_plan_from_commit_ctx(source, target, ctx, None)
    }

    /// Fan-in path: prepare the plan and, when it is Ready and link-free, mint
    /// the commit it will publish so `merge_commit` publishes without a second
    /// plan write.
    pub(crate) fn prepare_merge_plan_from_commit_with_provenance(
        &self,
        source: Hash,
        target: &str,
        provenance: &CommitProvenance,
    ) -> io::Result<MergePlan> {
        if !self.merge_extended {
            return self.prepare_merge_plan_from_commit(source, target);
        }
        self.prepare_merge_plan_from_commit_ctx(
            source,
            target,
            &self.merge_context(),
            Some(provenance),
        )
    }

    fn prepare_merge_plan_from_commit_ctx(
        &self,
        source: Hash,
        target: &str,
        ctx: &crate::merge::MergeContext<'_>,
        provenance: Option<&CommitProvenance>,
    ) -> io::Result<MergePlan> {
        // A commit target moves no ref below, so the build runs under the
        // shared gate and commits on other workspaces keep going; the plan
        // records `ours` and the publish-time CAS rejects it if the branch
        // advanced meanwhile. A legacy tree ref is normalized by resetting
        // the branch (a commit mint, a reflog entry and a CAS), which keeps
        // the exclusive gate.
        let gate = self.lock_shared();
        let ours = self.plan_target_head(target)?;
        if self.is_commit(ours)? {
            self.require_commit_source(source)?;
            return self.build_and_store_plan(ours, source, target, ctx, provenance);
        }
        drop(gate);
        let _control = self.lock();
        let ours = self.plan_target_head(target)?;
        self.require_commit_source(source)?;
        let ours = self.normalize_merge_ref(target, ours)?;
        self.build_and_store_plan(ours, source, target, ctx, provenance)
    }

    /// Build the plan against `ours`, mint its prepared commit when a
    /// provenance is given, and store it. The caller's gate guard is still
    /// alive for the whole call.
    fn build_and_store_plan(
        &self,
        ours: Hash,
        source: Hash,
        target: &str,
        ctx: &crate::merge::MergeContext<'_>,
        provenance: Option<&CommitProvenance>,
    ) -> io::Result<MergePlan> {
        let (mut plan, report) = self.build_merge_plan_ctx(ours, source, target, ctx)?;
        if let Some(provenance) = provenance {
            self.prepare_link_free_merge_commit(&mut plan, provenance)?;
        }
        self.write_merge_plan_ctx(&plan, report, &ctx.options)?;
        Ok(plan)
    }

    /// The target head a plan is built against.
    fn plan_target_head(&self, target: &str) -> io::Result<Hash> {
        self.store
            .read_ref(target)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: target branch '{target}' has no head"),
                )
            })
    }

    fn is_commit(&self, hash: Hash) -> io::Result<bool> {
        Ok(self.store.object_tag(&hash).map_err(map_cas)?.as_slice() == COMMIT_TAG)
    }

    fn require_commit_source(&self, source: Hash) -> io::Result<()> {
        if self.is_commit(source)? {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "agentvfs: fan-in source must name a commit",
        ))
    }

    pub fn merge_plan(&self, source: &str, target: &str) -> io::Result<MergePlan> {
        if source == target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: cannot merge a branch into itself",
            ));
        }
        let _control = self.control.write().expect("repository control poisoned");
        let ours = self
            .store
            .read_ref(target)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: target branch '{target}' has no head"),
                )
            })?;
        let theirs = self
            .store
            .read_ref(source)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: source branch '{source}' has no head"),
                )
            })?;
        let ours = self.normalize_merge_ref(target, ours)?;
        let theirs = self.normalize_merge_ref(source, theirs)?;
        let plan = self.build_merge_plan(ours, theirs, target)?;
        self.store.write_merge_plan(&plan).map_err(map_cas)?;
        Ok(plan)
    }

    fn finish_resolution_pass(&self, plan: &mut MergePlan) -> io::Result<()> {
        let base =
            crate::merge_state::load_commit_tree(&self.store, &plan.base).map_err(map_cas)?;
        let ours =
            crate::merge_state::load_commit_tree(&self.store, &plan.ours).map_err(map_cas)?;
        let theirs =
            crate::merge_state::load_commit_tree(&self.store, &plan.theirs).map_err(map_cas)?;
        crate::merge_state::apply_merge_resolutions(
            &self.store,
            &base,
            &ours,
            &theirs,
            &plan.conflicts,
        )
        .map_err(map_cas)?;
        let base = crate::merge_state::commit_merge_tree(&base, &self.store).map_err(map_cas)?;
        let ours = crate::merge_state::commit_merge_tree(&ours, &self.store).map_err(map_cas)?;
        let theirs =
            crate::merge_state::commit_merge_tree(&theirs, &self.store).map_err(map_cas)?;
        match crate::merge::three_way_merge(&self.store, &base, &ours, &theirs).map_err(map_cas)? {
            crate::merge::MergeTreeOutcome::Merged(tree) => {
                crate::working_tree::ensure_working_tree_identities(&self.store, &tree)
                    .map_err(map_cas)?;
                plan.tree = Some(
                    crate::merge_state::serialize_merge_tree(&tree, &self.store)
                        .map_err(map_cas)?,
                );
                plan.status = MergePlanStatus::Ready;
                Ok(())
            }
            crate::merge::MergeTreeOutcome::Conflicts(conflicts) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "agentvfs: resolutions leave {} structural conflicts",
                    conflicts.len()
                ),
            )),
        }
    }

    fn finish_resolution_pass_with_context(
        &self,
        plan: &mut MergePlan,
        ctx: &crate::merge::MergeContext<'_>,
    ) -> io::Result<()> {
        let base =
            crate::merge_state::load_commit_tree(&self.store, &plan.base).map_err(map_cas)?;
        let ours =
            crate::merge_state::load_commit_tree(&self.store, &plan.ours).map_err(map_cas)?;
        let theirs =
            crate::merge_state::load_commit_tree(&self.store, &plan.theirs).map_err(map_cas)?;
        crate::merge_state::apply_merge_resolutions(
            &self.store,
            &base,
            &ours,
            &theirs,
            &plan.conflicts,
        )
        .map_err(map_cas)?;
        let base = crate::merge_state::commit_merge_tree(&base, &self.store).map_err(map_cas)?;
        let ours = crate::merge_state::commit_merge_tree(&ours, &self.store).map_err(map_cas)?;
        let theirs =
            crate::merge_state::commit_merge_tree(&theirs, &self.store).map_err(map_cas)?;
        let run = crate::merge::three_way_merge_ctx(&self.store, &base, &ours, &theirs, ctx)
            .map_err(map_cas)?;
        match run.outcome {
            crate::merge::MergeTreeOutcome::Merged(tree) => {
                crate::working_tree::ensure_working_tree_identities(&self.store, &tree)
                    .map_err(map_cas)?;
                plan.tree = Some(
                    crate::merge_state::serialize_merge_tree(&tree, &self.store)
                        .map_err(map_cas)?,
                );
                plan.status = MergePlanStatus::Ready;
                self.write_merge_plan_ctx(plan, run.report, &ctx.options)
            }
            crate::merge::MergeTreeOutcome::Conflicts(conflicts) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "agentvfs: resolutions leave {} structural conflicts",
                    conflicts.len()
                ),
            )),
        }
    }

    /// Replan against the current target head while pinning the original
    /// source commit. Resolutions migrate only when every conflict input is
    /// unchanged; the old plan remains durable and publication still uses CAS.
    pub fn merge_replan(&self, id: &Hash) -> io::Result<MergePlan> {
        if self.merge_extended {
            return self.merge_replan_with_context(id, &self.merge_context());
        }
        let _control = self.control.write().expect("repository control poisoned");
        if self.read_rebase_if_present(id)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: merge-replan does not apply to rebase; continue or abort the rebase",
            ));
        }
        let previous = self.store.read_merge_plan(id).map_err(map_cas)?.plan;
        let target = previous.target_branch.clone();
        let current = self
            .store
            .read_ref(&target)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: target branch '{target}' has no head"),
                )
            })?;
        let ours = self.normalize_merge_ref(&target, current)?;
        if ours == previous.ours {
            return Ok(previous);
        }

        let mut plan = self.build_merge_plan(ours, previous.theirs, &target)?;
        for conflict in &mut plan.conflicts {
            conflict.resolution = previous
                .conflicts
                .iter()
                .find(|old| {
                    old.path == conflict.path
                        && old.kind == conflict.kind
                        && old.base == conflict.base
                        && old.ours == conflict.ours
                        && old.theirs == conflict.theirs
                })
                .and_then(|old| old.resolution);
        }
        if !plan.conflicts.is_empty() && !plan.unresolved() {
            self.finish_resolution_pass(&mut plan)?;
        }
        self.store.write_merge_plan(&plan).map_err(map_cas)?;
        Ok(plan)
    }

    pub fn merge_replan_with_context(
        &self,
        id: &Hash,
        ctx: &crate::merge::MergeContext<'_>,
    ) -> io::Result<MergePlan> {
        let _control = self.control.write().expect("repository control poisoned");
        if self.read_rebase_if_present(id)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: merge-replan does not apply to rebase; continue or abort the rebase",
            ));
        }
        let previous = self.store.read_merge_plan(id).map_err(map_cas)?.plan;
        let previous_extras = self.store.read_merge_plan_extras(id).map_err(map_cas)?;
        if let Some(options) = previous_extras.as_ref().and_then(|extras| extras.options.as_ref()) {
            if options.digest() != ctx.options.digest() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: merge options changed between plan and replan",
                ));
            }
        }
        let target = previous.target_branch.clone();
        let current = self
            .store
            .read_ref(&target)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: target branch '{target}' has no head"),
                )
            })?;
        let ours = self.normalize_merge_ref(&target, current)?;
        if ours == previous.ours {
            return Ok(previous);
        }

        let (mut plan, report) = self.build_merge_plan_ctx(ours, previous.theirs, &target, ctx)?;
        let next_extras = crate::merge_state::MergePlanExtras::with_options(
            plan.id,
            report.clone(),
            ctx.options.clone(),
        );
        fn rename_identity(
            extras: &Option<crate::merge_state::MergePlanExtras>,
            path: &[u8],
        ) -> Option<crate::merge::PathRename> {
            extras.as_ref()?.report.paths.iter().find(|trace| {
                trace.path == path && trace.rename.is_some()
            })?.rename.clone()
        }
        for conflict in &mut plan.conflicts {
            conflict.resolution = previous
                .conflicts
                .iter()
                .find(|old| {
                    let same_inputs = old.kind == conflict.kind
                        && old.base == conflict.base
                        && old.ours == conflict.ours
                        && old.theirs == conflict.theirs;
                    let same_unit = if old.path == conflict.path {
                        true
                    } else {
                        match (
                            rename_identity(&previous_extras, &old.path),
                            rename_identity(&Some(next_extras.clone()), &conflict.path),
                        ) {
                            (Some(old_identity), Some(new_identity)) => old_identity == new_identity,
                            _ => false,
                        }
                    };
                    same_inputs && same_unit
                })
                .and_then(|old| old.resolution);
        }
        if !plan.conflicts.is_empty() && !plan.unresolved() {
            self.finish_resolution_pass_with_context(&mut plan, ctx)?;
        } else {
            self.write_merge_plan_ctx(&plan, report, &ctx.options)?;
        }
        Ok(plan)
    }

    pub fn merge_resolve_with_context(
        &self,
        id: &Hash,
        path: &[u8],
        resolution: crate::merge_state::MergeResolution,
        ctx: &crate::merge::MergeContext<'_>,
    ) -> io::Result<MergePlan> {
        let _control = self.control.write().expect("repository control poisoned");
        if let Some(mut rebase) = self.read_rebase_if_present(id)? {
            crate::merge_state::validate_merge_resolution(&self.store, &resolution).map_err(map_cas)?;
            let conflict = rebase
                .merge
                .conflicts
                .iter_mut()
                .find(|conflict| conflict.path == path)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("merge conflict path {:?} not found", String::from_utf8_lossy(path)),
                    )
                })?;
            conflict.resolution = Some(resolution);
            if !rebase.unresolved() {
                self.finish_resolution_pass(&mut rebase.merge)?;
            }
            self.store.write_rebase_plan(&rebase).map_err(map_cas)?;
            return Ok(rebase.merge);
        }
        let mut stored = self.store.read_merge_plan(id).map_err(map_cas)?;
        if let Some(options) = self
            .store
            .read_merge_plan_extras(id)
            .map_err(map_cas)?
            .and_then(|extras| extras.options)
        {
            if options.digest() != ctx.options.digest() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: merge options changed between plan and resolution",
                ));
            }
        }
        if stored.plan.prepared_commit.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: a merge with a prepared commit cannot be re-resolved",
            ));
        }
        crate::merge_state::validate_merge_resolution(&self.store, &resolution).map_err(map_cas)?;
        let conflict = stored
            .plan
            .conflicts
            .iter_mut()
            .find(|conflict| conflict.path == path)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("merge conflict path {:?} not found", String::from_utf8_lossy(path)),
                )
            })?;
        conflict.resolution = Some(resolution);
        if !stored.plan.unresolved() {
            self.finish_resolution_pass_with_context(&mut stored.plan, ctx)?;
        } else {
            self.store.write_merge_plan(&stored.plan).map_err(map_cas)?;
        }
        Ok(stored.plan)
    }

    pub fn merge_report(&self, id: &Hash) -> io::Result<Option<crate::merge::MergeReport>> {
        Ok(self
            .store
            .read_merge_plan_extras(id)
            .map_err(map_cas)?
            .map(|extras| extras.report))
    }

    pub fn merge_resolve(
        &self,
        id: &Hash,
        path: &[u8],
        resolution: MergeResolution,
    ) -> io::Result<MergePlan> {
        if self.merge_extended {
            return self.merge_resolve_with_context(id, path, resolution, &self.merge_context());
        }
        let _control = self.control.write().expect("repository control poisoned");
        if let Some(mut rebase) = self.read_rebase_if_present(id)? {
            if rebase.prepared_commit.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: cannot resolve conflicts after a rebase commit is prepared",
                ));
            }
            let conflict = rebase
                .merge
                .conflicts
                .iter_mut()
                .find(|conflict| conflict.path == path)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "agentvfs: rebase conflict path not found",
                    )
                })?;
            crate::merge_state::validate_merge_resolution(&self.store, &resolution).map_err(map_cas)?;
            conflict.resolution = Some(resolution);
            if !rebase.unresolved() {
                self.finish_resolution_pass(&mut rebase.merge)?;
            }
            self.store.write_rebase_plan(&rebase).map_err(map_cas)?;
            return Ok(rebase.merge);
        }
        let mut stored = self.store.read_merge_plan(id).map_err(map_cas)?;
        if stored.plan.prepared_commit.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: cannot resolve conflicts after merge publication is prepared",
            ));
        }
        let conflict = stored
            .plan
            .conflicts
            .iter_mut()
            .find(|conflict| conflict.path == path)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "agentvfs: merge conflict path not found",
                )
            })?;
        crate::merge_state::validate_merge_resolution(&self.store, &resolution).map_err(map_cas)?;
        conflict.resolution = Some(resolution);

        if !stored.plan.unresolved() {
            self.finish_resolution_pass(&mut stored.plan)?;
        }
        self.store.write_merge_plan(&stored.plan).map_err(map_cas)?;
        Ok(stored.plan)
    }

    /// Read-only: a plan is an immutable object behind an atomic pointer;
    /// removal and publication leave no partially encoded object to read.
    pub fn merge_status(&self, id: &Hash) -> io::Result<MergePlan> {
        let _gate = self.lock_shared();
        if let Some(rebase) = self.read_rebase_if_present(id)? {
            return Ok(rebase.merge);
        }
        Ok(self.store.read_merge_plan(id).map_err(map_cas)?.plan)
    }

    pub fn merge_abort(&self, id: &Hash) -> io::Result<bool> {
        let _control = self.control.write().expect("repository control poisoned");
        if self.read_rebase_if_present(id)?.is_some() {
            return self.store.delete_rebase_plan(id).map_err(map_cas);
        }
        self.store.delete_merge_plan(id).map_err(map_cas)
    }

    /// Publish a merge without changing any caller-owned WorkingTree. Rebuild
    /// affected views before further mutation; `commit_working_tree` enforces
    /// that refresh on the next commit.
    pub fn merge_commit(&self, id: &Hash) -> io::Result<CommitPublication> {
        self.merge_commit_with(id, |_, _| Ok(()))
    }

    /// Publish a merge with agent metadata. Fast-forward and up-to-date plans
    /// reuse an existing commit, so provenance does not alter that commit.
    /// The two-parent merge arm searches `ours`-then-`theirs` for a reusable
    /// runtime snapshot (`RuntimeSelection::Automatic`).
    pub fn merge_commit_with_provenance(
        &self,
        id: &Hash,
        provenance: &CommitProvenance,
    ) -> io::Result<CommitPublication> {
        self.merge_commit_with_prov(id, provenance, MERGE_RUNTIME_AUTOMATIC, |_, _| Ok(()))
    }

    /// Publish a merge with an explicit runtime-snapshot selection. Only the
    /// two-parent merge arm honors it — fast-forward and up-to-date plans
    /// keep their existing commits verbatim. `RuntimeSelection::Automatic`
    /// searches ours-then-theirs and skips unusable candidates; an explicit
    /// `Ours`/`Theirs` whose side carries a runtime link that fails
    /// validation (tree mismatch, incomplete memory, fs_root mismatch, or a
    /// compatibility block the fail-closed reuse check refuses) is a loud
    /// error. `allow_legacy_unsafe` is the explicit opt-in that lets a
    /// pre-compat (compat-less) snapshot lineage be reused anyway.
    pub fn merge_commit_with_provenance_and_runtime(
        &self,
        id: &Hash,
        provenance: &CommitProvenance,
        selection: RuntimeSelection,
        allow_legacy_unsafe: bool,
    ) -> io::Result<CommitPublication> {
        self.merge_commit_with_prov(
            id,
            provenance,
            MergeRuntimeChoice {
                selection,
                allow_legacy_unsafe,
            },
            |_, _| Ok(()),
        )
    }

    pub(crate) fn merge_commit_with<F>(
        &self,
        id: &Hash,
        after_publish: F,
    ) -> io::Result<CommitPublication>
    where
        F: FnOnce(&Hash, &Hash) -> io::Result<()>,
    {
        self.merge_commit_with_prov(id, &CommitProvenance::default(), MERGE_RUNTIME_AUTOMATIC, after_publish)
    }

    fn merge_commit_with_prov<F>(
        &self,
        id: &Hash,
        provenance: &CommitProvenance,
        runtime: MergeRuntimeChoice,
        after_publish: F,
    ) -> io::Result<CommitPublication>
    where
        F: FnOnce(&Hash, &Hash) -> io::Result<()>,
    {
        let _gate = self.lock_shared();
        if self.read_rebase_if_present(id)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: a rebase plan must use rebase-continue, not merge-commit",
            ));
        }
        let stored = self.store.read_merge_plan(id).map_err(map_cas)?;
        let mut plan = stored.plan;
        if plan.unresolved() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "agentvfs: merge has unresolved conflicts",
            ));
        }

        let (root, commit) = match plan.kind {
            crate::merge::MergeKind::UpToDate => {
                (store_commit(&self.store, &plan.ours)?.tree, plan.ours)
            }
            crate::merge::MergeKind::FastForward => {
                (store_commit(&self.store, &plan.theirs)?.tree, plan.theirs)
            }
            crate::merge::MergeKind::Merge => {
                let root = plan.tree.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "agentvfs: merge plan is ready but has no tree",
                    )
                })?;
                // The runtime snapshot rides the NEW merge commit only: a
                // deterministic function of the plan and the stores, so a
                // prepared-commit retry must land on exactly the same link.
                let selected = self.select_merge_runtime(&plan, root, runtime)?;
                let commit = if let Some(commit) = plan.prepared_commit {
                    let prepared = store_commit(&self.store, &commit)?;
                    if prepared.tree != root || prepared.parents != vec![plan.ours, plan.theirs] {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "agentvfs: prepared merge commit does not match its plan",
                        ));
                    }
                    let expected_ref = selected.as_ref().map(|selected| selected.mman);
                    if prepared.runtime_snapshot_ref != expected_ref {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "agentvfs: prepared merge commit's runtime link does not match its selection",
                        ));
                    }
                    let expected_compat = selected.as_ref().and_then(|s| s.compat.as_ref());
                    if prepared.runtime_compat.as_ref() != expected_compat {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "agentvfs: prepared merge commit's runtime compat does not match its selection",
                        ));
                    }
                    commit
                } else {
                    let commit =
                        Self::build_merge_commit(&plan, root, provenance, selected.as_ref());
                    let commit = self.store.write_commit(&commit).map_err(map_cas)?;
                    plan.prepared_commit = Some(commit);
                    self.store.write_merge_plan(&plan).map_err(map_cas)?;
                    commit
                };
                // A published merge commit must never name memory that is
                // not durable: fsync the memory half before the ref CAS
                // (the FS commit object rides the CAS's own fsync ordering).
                if selected.is_some() {
                    let mut own_mem =
                        crate::pack_store::MemStore::open(self.store.root()).map_err(map_cas)?;
                    own_mem.commit().map_err(map_cas)?;
                }
                (root, commit)
            }
        };
        let current = self.store.read_ref(&plan.target_branch).map_err(map_cas)?;
        let needs_publish = match plan.kind {
            crate::merge::MergeKind::UpToDate => {
                if current != Some(plan.ours) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "agentvfs: target branch '{}' advanced during merge",
                            plan.target_branch
                        ),
                    ));
                }
                false
            }
            crate::merge::MergeKind::FastForward => {
                if current == Some(plan.theirs) {
                    false
                } else if current == Some(plan.ours) {
                    true
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "agentvfs: target branch '{}' advanced during merge",
                            plan.target_branch
                        ),
                    ));
                }
            }
            crate::merge::MergeKind::Merge => {
                if current == Some(commit) {
                    false
                } else if current == Some(plan.ours) {
                    true
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "agentvfs: target branch '{}' advanced during merge",
                            plan.target_branch
                        ),
                    ));
                }
            }
        };
        if needs_publish
            && !self
                .store
                .compare_and_swap_ref(&plan.target_branch, Some(plan.ours), &commit)
                .map_err(map_cas)?
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "agentvfs: target branch '{}' advanced during merge",
                    plan.target_branch
                ),
            ));
        }

        after_publish(&root, &commit)?;
        self.store.delete_merge_plan(id).map_err(map_cas)?;
        Ok(CommitPublication { root, commit })
    }

    /// The memory layers for runtime reads, nearest-first: this store's own
    /// root, then the FS parent chain's roots (a fork child may read memory
    /// its parent holds). `None` when the root is not a pack-layout store —
    /// the directory layout has no memory half.
    fn open_memory_layers(&self) -> io::Result<Option<Vec<crate::pack_store::MemStore>>> {
        crate::memsnap::open_memory_layers(&self.store).map_err(map_cas)
    }

    fn open_memory_layers_for_publication(
        &self,
    ) -> io::Result<Option<Vec<crate::pack_store::MemStore>>> {
        crate::memsnap::open_memory_layers_for_publication(&self.store).map_err(map_cas)
    }

    /// Decide whether one merge parent's runtime snapshot may stand in for
    /// the merge commit. Every gate is structural: the source tree must
    /// equal the merge tree, the runtime link must exist, the memory
    /// closure must verify completely in this store's memory layers, the
    /// manifest's recorded fs_root must equal the merge tree, and the
    /// compatibility evidence must pass the fail-closed reuse check.
    /// Memory is never merged — reuse attaches a reference or nothing.
    fn evaluate_runtime_candidate(
        reader: &crate::memsnap::LayeredMemoryReader<'_>,
        source: &Commit,
        final_root: Hash,
        allow_legacy_unsafe: bool,
    ) -> Result<SelectedRuntime, String> {
        let Some(mman) = source.runtime_snapshot_ref else {
            return Err("source commit carries no runtime link".to_string());
        };
        if source.tree != final_root {
            return Err(format!(
                "source tree {} does not equal the merge tree {}",
                crate::hash::hash_to_hex(&source.tree),
                crate::hash::hash_to_hex(&final_root)
            ));
        }
        crate::memsnap::verify_memory_closure(reader, &[mman])
            .map_err(|error| format!("memory closure incomplete for {mman}: {error}"))?;
        let manifest = crate::memsnap::load_manifest_from_reader(reader, &mman)
            .map_err(|error| format!("manifest {mman} does not resolve: {error}"))?;
        if manifest.fs_root != final_root {
            return Err(format!(
                "manifest fs_root {} does not equal the merge tree {}",
                crate::hash::hash_to_hex(&manifest.fs_root),
                crate::hash::hash_to_hex(&final_root)
            ));
        }
        let compat = source.runtime_compat.as_ref();
        let decision = runtime_reuse(RuntimeReuseInputs {
            base_tree: source.tree,
            candidate_tree: final_root,
            manifest_fs_root: manifest.fs_root,
            base_compat: compat,
            candidate_compat: compat,
            allow_legacy_unsafe,
        });
        match decision {
            RuntimeReuseDecision::Reuse => Ok(SelectedRuntime {
                mman,
                compat: compat.cloned(),
            }),
            RuntimeReuseDecision::Recapture(block) => {
                Err(format!("runtime reuse refused ({block:?})"))
            }
        }
    }

    /// Resolve the runtime selection for a merge publication. `Automatic`
    /// searches ours-then-theirs and skips every unusable candidate; an
    /// explicit `Ours`/`Theirs` whose side carries a runtime link that
    /// fails validation fails loudly. A selection that names an unlinked
    /// side, and `RuntimeSelection::None`, attach nothing. Link-free
    /// histories never open the memory half at all, so link-free merges
    /// behave exactly as they did before runtime selection existed.
    fn select_merge_runtime(
        &self,
        plan: &MergePlan,
        root: Hash,
        choice: MergeRuntimeChoice,
    ) -> io::Result<Option<SelectedRuntime>> {
        if choice.selection == RuntimeSelection::None {
            return Ok(None);
        }
        let automatic = choice.selection == RuntimeSelection::Automatic;
        let sides: Vec<Hash> = match choice.selection {
            RuntimeSelection::Ours => vec![plan.ours],
            RuntimeSelection::Theirs => vec![plan.theirs],
            _ => vec![plan.ours, plan.theirs],
        };
        let mut linked: Vec<Commit> = Vec::new();
        for side in &sides {
            let commit = store_commit(&self.store, side)?;
            if commit.runtime_snapshot_ref.is_some() {
                linked.push(commit);
            } else if !automatic {
                // An explicit selection of an unlinked side carries no
                // runtime: there is nothing to reuse.
                return Ok(None);
            }
        }
        if linked.is_empty() {
            return Ok(None);
        }
        // Some side carries a link: the memory half must be readable here.
        let Some(layers) = self.open_memory_layers()? else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "agentvfs: a merge parent carries a runtime link but this store has no pack-layout memory half",
            ));
        };
        let reader = crate::memsnap::LayeredMemoryReader::new(
            layers
                .iter()
                .map(|store| store as &dyn crate::memsnap::MemoryRecordReader)
                .collect(),
        )
        .map_err(map_cas)?;
        for commit in &linked {
            match Self::evaluate_runtime_candidate(&reader, commit, root, choice.allow_legacy_unsafe)
            {
                Ok(selected) => return Ok(Some(selected)),
                Err(reason) => {
                    if !automatic {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("agentvfs: selected runtime snapshot is not reusable: {reason}"),
                        ));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Publish a runtime checkpoint: a commit that pairs `tree` with a
    /// memory snapshot (`manifest`, a record in this store's memory half)
    /// and the AVC4 runtime-compatibility block. The full discipline:
    ///
    /// * `tree` must be a stored tree object;
    /// * the memory closure must verify completely (own memory root first,
    ///   then the FS parent chain) — missing or corrupt memory never
    ///   publishes;
    /// * the manifest's recorded `fs_root` must equal `tree`;
    /// * identical current state (head commit with exactly this tree,
    ///   manifest and compatibility, and the expected-old still matching)
    ///   is idempotently reused — no new commit;
    /// * the SAME tree with a DIFFERENT manifest or compatibility is a
    ///   RECAPTURE: a new single-parent commit is minted, never swallowed
    ///   by a same-tree no-op;
    /// * a legacy-tree head is canonically migrated for the parent;
    /// * provenance, turn/tool encoding and the AVC4 shape follow the
    ///   standard publication paths;
    /// * the memory half is fsynced (and its anchor recorded) BEFORE the
    ///   expected-old CAS, so a published ref never names memory that is
    ///   not durable; a lost CAS moves nothing.
    pub fn publish_runtime_checkpoint(
        &self,
        branch: &str,
        tree: Hash,
        expected_old: Option<Hash>,
        manifest: Hash,
        compat: &RuntimeCompat,
        provenance: &CommitProvenance,
    ) -> io::Result<CommitPublication> {
        let _control = self.lock();
        let profile = std::env::var_os("AGENTVFS_RUNTIME_PROFILE").is_some_and(|value| value == "1");
        let closure_started = Instant::now();
        match self.store.object_tag(&tree).map_err(map_cas)?.as_slice() {
            b"tree" => {}
            tag => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "agentvfs: runtime checkpoint tree {} is not a tree object ({:?})",
                        crate::hash::hash_to_hex(&tree),
                        String::from_utf8_lossy(tag)
                    ),
                ));
            }
        }
        let current = self.store.read_ref(branch).map_err(map_cas)?;

        // Fail-closed validation before anything is minted. Keep the primary
        // handle for the anchor below instead of reopening the same store.
        let Some(mut layers) = self.open_memory_layers_for_publication()? else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "agentvfs: a runtime checkpoint requires a pack-layout memory half",
            ));
        };
        {
            let reader = crate::memsnap::LayeredMemoryReader::new(
                layers
                    .iter()
                    .map(|store| store as &dyn crate::memsnap::MemoryRecordReader)
                    .collect(),
            )
            .map_err(map_cas)?;
            crate::memsnap::verify_memory_closure(&reader, &[manifest]).map_err(map_cas)?;
            let loaded = crate::memsnap::load_manifest_from_reader(&reader, &manifest)
                .map_err(map_cas)?;
            if loaded.fs_root != tree {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "agentvfs: runtime checkpoint manifest fs_root {} does not pair with tree {}",
                        crate::hash::hash_to_hex(&loaded.fs_root),
                        crate::hash::hash_to_hex(&tree)
                    ),
                ));
            }
        }
        if profile {
            eprintln!(
                "agentvfs-profile publish closure_us={}",
                closure_started.elapsed().as_micros()
            );
        }

        // Idempotent reuse is allowed only after the complete closure has
        // been verified, so a missing manifest cannot masquerade as success.
        if current == expected_old {
            if let Some(head) = current {
                if self.store.object_tag(&head).map_err(map_cas)?.as_slice() == COMMIT_TAG {
                    let head_commit = store_commit(&self.store, &head)?;
                    if head_commit.tree == tree
                        && head_commit.runtime_snapshot_ref == Some(manifest)
                        && head_commit.runtime_compat.as_ref() == Some(compat)
                    {
                        return Ok(CommitPublication {
                            root: tree,
                            commit: head,
                        });
                    }
                }
            }
        }

        // Mint the (possibly recapture) commit: single parent, the current
        // head canonically migrated when it is a legacy tree.
        let mut parents = Vec::new();
        if let Some(head) = current {
            match self.store.object_tag(&head).map_err(map_cas)?.as_slice() {
                tag if tag == COMMIT_TAG => parents.push(head),
                b"tree" => parents.push(canonical_legacy_commit(&self.store, &head)?),
                tag => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "agentvfs: branch '{branch}' has unsupported ref object tag {:?}",
                            String::from_utf8_lossy(tag)
                        ),
                    ));
                }
            }
        }
        let mut commit = Commit::new(tree, parents, commit_timestamp_ns());
        commit.session_id = provenance.session_id;
        commit.policy_version = provenance.policy_version;
        commit.label = provenance.label.clone();
        commit.agent_id = provenance.agent_id.clone();
        commit.task_id = provenance.task_id.clone();
        let (turn_id, tool_call_id) = derive_turn_tool(provenance.session_id, &provenance.label);
        commit.turn_id = turn_id;
        commit.tool_call_id = tool_call_id;
        commit.runtime_snapshot_ref = Some(manifest);
        commit.runtime_compat = Some(compat.clone());
        let commit = self.store.write_commit(&commit).map_err(map_cas)?;

        // Memory durability first: the anchor pairing, then the memory
        // half's fsync; the FS commit object rides the CAS's own
        // data-before-metadata fsync.
        let own_mem = &mut layers[0];
        let anchor_started = Instant::now();
        own_mem.note_mem_anchor(&tree, &manifest).map_err(map_cas)?;
        let anchor_us = anchor_started.elapsed().as_micros();
        let commit_started = Instant::now();
        own_mem.commit().map_err(map_cas)?;
        if profile {
            eprintln!(
                "agentvfs-profile publish anchor_us={anchor_us} mem_commit_us={}",
                commit_started.elapsed().as_micros()
            );
        }

        let cas_started = Instant::now();
        if !self
            .store
            .compare_and_swap_ref(branch, expected_old, &commit)
            .map_err(map_cas)?
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: branch '{branch}' changed during runtime checkpoint"),
            ));
        }
        if profile {
            eprintln!("agentvfs-profile publish cas_us={}", cas_started.elapsed().as_micros());
        }
        Ok(CommitPublication { root: tree, commit })
    }
}

/// GC exclusion for an in-progress restore: the same pins/<id> mechanism the
/// commit transfer uses. Pack-backend layers record the source root as a GC
/// root and hold an flock for the operation's lifetime — a concurrent sweep
/// refuses (`live child pin`) instead of compacting objects the restore is
/// still reading. The directory backend needs no pins (its GC is age-fenced
/// per object) and creates none.
struct RestorePins {
    paths: Vec<std::path::PathBuf>,
    _files: Vec<std::fs::File>,
}

static NEXT_RESTORE_PIN: AtomicU64 = AtomicU64::new(1);

impl RestorePins {
    fn acquire(store: &ObjectStore, root: &Hash) -> io::Result<Self> {
        let id = format!(
            "restore-{}-{}",
            std::process::id(),
            NEXT_RESTORE_PIN.fetch_add(1, Ordering::Relaxed)
        );
        fn acquire_layer(
            store: &ObjectStore,
            id: &str,
            root: &Hash,
            pins: &mut RestorePins,
        ) -> io::Result<()> {
            if let Some(parent) = store.transfer_parent() {
                acquire_layer(parent, id, root, pins)?;
            }
            if let Some(file) = store.create_transfer_pin(id, Some(root)).map_err(map_cas)? {
                pins.paths
                    .push(store.root().join(crate::pack_store::PINS_DIR).join(id));
                pins._files.push(file);
            }
            Ok(())
        }
        let mut pins = RestorePins {
            paths: Vec::new(),
            _files: Vec::new(),
        };
        acquire_layer(store, &id, root, &mut pins)?;
        Ok(pins)
    }
}

impl Drop for RestorePins {
    fn drop(&mut self) {
        for path in &self.paths {
            let result = (|| -> io::Result<()> {
                let dirlock = std::fs::OpenOptions::new().read(true).write(true).open(
                    path.parent()
                        .unwrap_or_else(|| std::path::Path::new("/"))
                        .join(crate::pack_store::PINS_LOCK_FILE),
                )?;
                dirlock.lock_shared()?;
                match std::fs::remove_file(path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            })();
            if let Err(e) = result {
                eprintln!(
                    "agentvfs: failed to remove restore pin '{}': {e}; stale roots remain protected",
                    path.display()
                );
            }
        }
    }
}

fn restore_path_error(path: &[u8], problem: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "agentvfs: restore path '{}': {problem}",
            String::from_utf8_lossy(path)
        ),
    )
}

fn restore_conflict(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn restore_prefix(path: &[u8]) -> Vec<u8> {
    let mut prefix = path.to_vec();
    prefix.push(b'/');
    prefix
}

/// One requested restore path, fully resolved against the source BEFORE any
/// tree mutation: every store read happens in `plan_restore`, so the
/// tree-lock phase (`WorkingTree::restore_apply`) is validation plus pure
/// map planning only.
enum RestoreDirective {
    /// The source lacks the path: the overlay must show it absent — remove
    /// the path and everything below it (hygiene decides tombstone vs erase
    /// per path).
    Absent { path: Vec<u8> },
    /// The source provides `entries`: the path's own entry first, then every
    /// descendant for a directory (source tombstones carried verbatim).
    /// `ensure_dirs` carries the source's ancestor Tree entries for ancestors
    /// the overlay currently lacks.
    Present {
        ensure_dirs: Vec<(Vec<u8>, Entry)>,
        entries: Vec<(Vec<u8>, Entry)>,
    },
}

impl RestoreDirective {
    /// Validate against the merged overlay view and extend the mutation
    /// lists. Runs under the tree lock; it must not fail after extending.
    fn apply_to_view(
        &self,
        view: &std::collections::BTreeMap<Vec<u8>, Entry>,
        removes: &mut Vec<Vec<u8>>,
        upserts: &mut Vec<(Vec<u8>, Entry)>,
    ) -> io::Result<()> {
        let (path, entries, ensure_dirs) = match self {
            RestoreDirective::Absent { path } => (path, None, &Vec::new()),
            RestoreDirective::Present {
                ensure_dirs,
                entries,
            } => (&entries[0].0, Some(entries), ensure_dirs),
        };
        // Every proper ancestor must be absent or a live directory: restoring
        // under (or tombstoning under) a live file would mint unreachable
        // overlay shapes.
        for ancestor in crate::working_tree::vpath_ancestors(path) {
            if let Some(entry) = view.get(&ancestor) {
                if entry.kind != EntryKind::Deleted && entry.kind != EntryKind::Tree {
                    return Err(restore_conflict(format!(
                        "agentvfs: restore of '{}' refused: ancestor '{}' is a live \
                         entry of kind {:?} in the working tree (structural conflict)",
                        String::from_utf8_lossy(path),
                        String::from_utf8_lossy(&ancestor),
                        entry.kind,
                    )));
                }
            }
        }
        let prefix = restore_prefix(path);
        let Some(entries) = entries else {
            // Absent in the source: the path and its whole subtree go.
            removes.push(path.clone());
            for (below, _) in view
                .range(prefix.clone()..)
                .take_while(|(below, _)| below.starts_with(&prefix))
            {
                removes.push(below.clone());
            }
            return Ok(());
        };
        let is_dir = entries[0].1.kind == EntryKind::Tree;
        if let Some(existing) = view.get(path) {
            let live_file_over_dir =
                is_dir && existing.kind != EntryKind::Deleted && existing.kind != EntryKind::Tree;
            let live_dir_over_file = !is_dir && existing.kind == EntryKind::Tree;
            if live_file_over_dir || live_dir_over_file {
                return Err(restore_conflict(format!(
                    "agentvfs: restore of '{}' refused: the working tree holds a live \
                     entry of kind {:?} where the source provides a {} (structural conflict)",
                    String::from_utf8_lossy(path),
                    existing.kind,
                    if is_dir { "directory" } else { "non-directory" },
                )));
            }
        }
        // Revive ancestors the overlay lacks (never touching live ones).
        for (ancestor, entry) in ensure_dirs {
            let missing = match view.get(ancestor) {
                None => true,
                Some(existing) => existing.kind == EntryKind::Deleted,
            };
            if missing {
                upserts.push((ancestor.clone(), *entry));
            }
        }
        let source_paths: std::collections::BTreeSet<&[u8]> = entries
            .iter()
            .map(|(source_path, _)| source_path.as_slice())
            .collect();
        upserts.extend(entries.iter().cloned());
        if is_dir {
            // Local paths under the directory that the source does not carry
            // are removed, so the restored subtree matches the source exactly.
            for (below, _) in view
                .range(prefix.clone()..)
                .take_while(|(below, _)| below.starts_with(&prefix))
            {
                if !source_paths.contains(below.as_slice()) {
                    removes.push(below.clone());
                }
            }
        } else {
            // A file replaces whatever hid below it.
            for (below, _) in view
                .range(prefix.clone()..)
                .take_while(|(below, _)| below.starts_with(&prefix))
            {
                removes.push(below.clone());
            }
        }
        Ok(())
    }
}

/// One path's source resolution: the ancestor Tree entries on the way to the
/// path, plus the entry itself and (for a directory) its full subtree.
struct SourceResolution {
    ancestors: Vec<(Vec<u8>, Entry)>,
    entries: Vec<(Vec<u8>, Entry)>,
}

fn join_vpath(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut vpath = dir.to_vec();
    vpath.push(b'/');
    vpath.extend_from_slice(name);
    vpath
}

/// Full-depth collection of a source directory's subtree, source tombstones
/// included verbatim (they are part of the state being restored).
fn collect_source_subtree(
    store: &ObjectStore,
    dir_hash: &Hash,
    dir_path: &[u8],
    out: &mut Vec<(Vec<u8>, Entry)>,
) -> io::Result<()> {
    let mut stack: Vec<(Hash, Vec<u8>)> = vec![(*dir_hash, dir_path.to_vec())];
    while let Some((hash, path)) = stack.pop() {
        let (_body, entries) =
            crate::tree_serialize::load_tree_entries(store, &hash).map_err(map_cas)?;
        for (name, entry) in entries {
            let child = join_vpath(&path, &name);
            if entry.kind == EntryKind::Tree {
                stack.push((entry.hash, child.clone()));
            }
            out.push((child, entry));
        }
    }
    Ok(())
}

/// Resolve one validated path against the source root by walking its
/// components. `Ok(None)` = the source lacks the path.
fn resolve_source_path(
    store: &ObjectStore,
    source_root: &Hash,
    path: &[u8],
) -> io::Result<Option<SourceResolution>> {
    let components: Vec<&[u8]> = path
        .get(1..)
        .unwrap_or(&[])
        .split(|&byte| byte == b'/')
        .collect();
    let mut current = *source_root;
    let mut ancestors: Vec<(Vec<u8>, Entry)> = Vec::new();
    let mut walked = Vec::new();
    for (depth, component) in components.iter().enumerate() {
        let (_body, entries) =
            crate::tree_serialize::load_tree_entries(store, &current).map_err(map_cas)?;
        let Some((_, entry)) = entries.iter().find(|(name, _)| name == component) else {
            return Ok(None);
        };
        walked.push(b'/');
        walked.extend_from_slice(component);
        let last = depth + 1 == components.len();
        if entry.kind == EntryKind::Tree {
            if last {
                let mut resolved = SourceResolution {
                    ancestors,
                    entries: vec![(walked.clone(), *entry)],
                };
                collect_source_subtree(store, &entry.hash, &walked, &mut resolved.entries)?;
                return Ok(Some(resolved));
            }
            ancestors.push((walked.clone(), *entry));
            current = entry.hash;
        } else if last {
            return Ok(Some(SourceResolution {
                ancestors,
                entries: vec![(walked, *entry)],
            }));
        } else {
            // A file in the middle of the path: the source cannot provide
            // anything below it.
            return Ok(None);
        }
    }
    Ok(None)
}

/// Validate and resolve every requested path, refusing duplicates and
/// overlaps up front. Source reads happen here, under the caller's pins.
fn plan_restore(
    store: &ObjectStore,
    source_root: &Hash,
    paths: &[&[u8]],
) -> io::Result<Vec<RestoreDirective>> {
    let mut sorted: Vec<&[u8]> = paths.to_vec();
    for path in &sorted {
        crate::working_tree::validate_vpath(path)
            .map_err(|err| restore_path_error(path, &format!("{err}")))?;
    }
    sorted.sort_unstable();
    for pair in sorted.windows(2) {
        if pair[1] == pair[0] {
            return Err(restore_path_error(pair[1], "requested more than once"));
        }
        if pair[1].starts_with(&restore_prefix(pair[0])) {
            return Err(restore_path_error(
                pair[1],
                "overlaps an earlier requested path's subtree",
            ));
        }
    }
    let mut directives = Vec::with_capacity(sorted.len());
    for path in sorted {
        directives.push(match resolve_source_path(store, source_root, path)? {
            None => RestoreDirective::Absent {
                path: path.to_vec(),
            },
            Some(resolution) => RestoreDirective::Present {
                ensure_dirs: resolution.ancestors,
                entries: resolution.entries,
            },
        });
    }
    Ok(directives)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::working_tree::{Entry, EntryKind};
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::sync::Barrier;
    use std::time::Duration;

    #[test]
    fn commit_working_tree_cas_rejects_a_head_advanced_since_the_view_check() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let empty = WorkingTree::new();
        let empty_root =
            crate::tree_serialize::serialize_working_tree_v2(&empty, &store, &mut Vec::new(), None)
                .unwrap();
        let base = publish_tree_commit(&store, "main", empty_root).unwrap();

        let first = WorkingTree::new();
        first.upsert(
            b"/a",
            Entry {
                kind: EntryKind::Blob,
                hash: store.write_blob(b"first").unwrap(),
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        let first_root =
            crate::tree_serialize::serialize_working_tree_v2(&first, &store, &mut Vec::new(), None)
                .unwrap();
        let first = publish_tree_commit(&store, "main", first_root).unwrap();

        let second = WorkingTree::new();
        second.upsert(
            b"/a",
            Entry {
                kind: EntryKind::Blob,
                hash: store.write_blob(b"second").unwrap(),
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        let second_root = crate::tree_serialize::serialize_working_tree_v2(
            &second,
            &store,
            &mut Vec::new(),
            None,
        )
        .unwrap();
        let err = publish_tree_commit_expected(&store, "main", second_root, Some(base.commit))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(store.read_ref("main").unwrap(), Some(first.commit));
    }

    /// What the three read-only listings answer, un-unwrapped so a caller
    /// sees the real error instead of a timeout.
    type ListingResults = (
        io::Result<crate::fan_in::FanInReport>,
        io::Result<Vec<crate::fan_in::FanInReport>>,
        io::Result<Vec<crate::remote::RemoteRef>>,
    );

    /// A pack-backed repository seeded with the two things the read-only
    /// listings read: one fan-in report and one `remotes/` ref. Returns the
    /// seeded remote head so a caller can assert on it.
    fn seeded_listing_repo() -> (tempfile::TempDir, Repository, Hash) {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let empty_root = crate::tree_serialize::serialize_working_tree_v2(
            &WorkingTree::new(),
            &store,
            &mut Vec::new(),
            None,
        )
        .unwrap();
        let seed = publish_tree_commit(&store, "main", empty_root).unwrap();
        store
            .write_ref("remotes/origin/main", &seed.commit)
            .unwrap();
        let report = crate::fan_in::FanInReport {
            operation_id: "op-a".to_string(),
            target_branch: "main".to_string(),
            initial_head: seed.commit,
            final_head: seed.commit,
            conflict_policy: crate::fan_in::FanInConflictPolicy::Stop,
            provenance: CommitProvenance::default(),
            steps: vec![crate::fan_in::FanInStep {
                source: "feature".to_string(),
                source_commit: seed.commit,
                status: crate::fan_in::FanInStepStatus::Pending,
            }],
            status: crate::fan_in::FanInReportStatus::Running,
        };
        store.write_fan_in_report(&report).unwrap();
        (tmp, Repository::new(store), seed.commit)
    }

    /// One thread that answers all three listings. The first channel fires
    /// before the first call, so a timeout on the second is a blocked
    /// listing and not a thread that never started.
    fn spawn_listing_reader(
        repo: &Arc<Repository>,
    ) -> (
        mpsc::Receiver<()>,
        mpsc::Receiver<ListingResults>,
        std::thread::JoinHandle<()>,
    ) {
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let repo = Arc::clone(repo);
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            done_tx
                .send((
                    repo.fan_in_status("op-a"),
                    repo.fan_in_reports(),
                    repo.remote_refs(None),
                ))
                .unwrap();
        });
        (started_rx, done_rx, handle)
    }

    fn assert_seeded_listings(results: ListingResults, head: Hash) {
        let (status, reports, refs) = results;
        let status = status.expect("fan_in_status");
        assert_eq!(status.operation_id, "op-a");
        assert_eq!(status.steps.len(), 1);
        let reports = reports.expect("fan_in_reports");
        assert_eq!(reports.len(), 1, "exactly the seeded report");
        assert_eq!(reports[0].operation_id, "op-a");
        assert_eq!(reports[0].steps.len(), 1);
        let refs = refs.expect("remote_refs");
        assert_eq!(
            refs,
            vec![crate::remote::RemoteRef {
                name: "remotes/origin/main".to_string(),
                head,
            }]
        );
    }

    type InspectionResults = (
        io::Result<crate::inspection::RepositoryStatus>,
        io::Result<Vec<crate::tree_delta::DeltaOp>>,
        io::Result<Vec<crate::inspection::CommitSummary>>,
        io::Result<crate::inspection::CommitDetails>,
        io::Result<Vec<crate::tree_delta::DeltaOp>>,
        io::Result<MergePlan>,
    );

    /// One thread that runs every read-only inspection verb against the
    /// seeded branch. The first channel fires before the first call, so a
    /// timeout on the second is a blocked verb and not a thread that never
    /// started.
    fn spawn_inspection_reader(
        repo: &Arc<Repository>,
        head: Hash,
    ) -> (
        mpsc::Receiver<()>,
        mpsc::Receiver<InspectionResults>,
        std::thread::JoinHandle<()>,
    ) {
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let repo = Arc::clone(repo);
        let handle = std::thread::spawn(move || {
            let tree = WorkingTree::new();
            started_tx.send(()).unwrap();
            done_tx
                .send((
                    repo.status("main", &tree),
                    repo.live_diff("main", &tree),
                    repo.log("main", 10),
                    repo.show(&head),
                    repo.committed_diff(&head, &head),
                    repo.merge_status(&head),
                ))
                .unwrap();
        });
        (started_rx, done_rx, handle)
    }

    /// The read-only inspection verbs must run under the SHARED gate, like
    /// the listings: holding the shared gate here is what a commit in
    /// flight looks like, and a status poll must not park behind a commit
    /// on another workspace. The exclusive gate must still exclude them —
    /// that half separates "shared" from "ungated".
    #[test]
    fn read_only_inspection_shares_the_commit_gate() {
        let (_tmp, repo, head) = seeded_listing_repo();
        let repo = Arc::new(repo);

        let shared = repo.lock_shared();
        let (started, done, reader) = spawn_inspection_reader(&repo, head);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        let (status, live, log, show, committed, plan) = done
            .recv_timeout(Duration::from_secs(10))
            .expect("the inspection verbs must complete while a commit holds the shared gate");
        assert_eq!(status.expect("status").head, Some(head));
        assert!(
            live.expect("live_diff").is_empty(),
            "an empty tree over an empty root"
        );
        assert_eq!(log.expect("log").len(), 1);
        assert_eq!(show.expect("show").summary.id, head);
        assert!(committed.expect("committed_diff").is_empty());
        assert_eq!(
            plan.expect_err("no plan carries the head's id").kind(),
            io::ErrorKind::NotFound
        );
        drop(shared);
        reader.join().unwrap();

        let exclusive = repo.lock();
        let (started, done, reader) = spawn_inspection_reader(&repo, head);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            done.recv_timeout(Duration::from_millis(250)).is_err(),
            "the exclusive gate must still exclude the inspection verbs"
        );
        drop(exclusive);
        let _results = done
            .recv_timeout(Duration::from_secs(10))
            .expect("the verbs must run once the exclusive gate drops");
        reader.join().unwrap();
    }

    fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
        payload
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string())
    }

    /// The three read-only listings must run under the SHARED gate. Holding
    /// the shared gate here is what a commit in flight looks like: under the
    /// exclusive gate (the old code) each call parked until that commit
    /// finished, so one status poll inside a 128-source fan-in serialized
    /// every other workspace's commit behind it. The exclusive gate must
    /// still exclude them — that half separates "shared" from "ungated".
    #[test]
    fn read_only_listings_share_the_commit_gate() {
        let (_tmp, repo, head) = seeded_listing_repo();
        let repo = Arc::new(repo);

        let shared = repo.lock_shared();
        let (started, done, reader) = spawn_listing_reader(&repo);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        let results = done
            .recv_timeout(Duration::from_secs(10))
            .expect("the listings must complete while a commit holds the shared gate");
        assert_seeded_listings(results, head);
        drop(shared);
        reader.join().unwrap();

        let exclusive = repo.lock();
        let (started, done, reader) = spawn_listing_reader(&repo);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            done.recv_timeout(Duration::from_millis(250)).is_err(),
            "the exclusive gate must still exclude the listings"
        );
        drop(exclusive);
        let results = done
            .recv_timeout(Duration::from_secs(10))
            .expect("the listings must run once the exclusive gate drops");
        assert_seeded_listings(results, head);
        reader.join().unwrap();
    }

    /// The listings under load: commits on two workspaces (shared gate), a
    /// branch create/delete loop (exclusive gate) and three reader threads
    /// all run at once. Nothing the concurrent verbs do may surface as a
    /// listing error or a partial value — the seeded report and remote ref
    /// must read back whole on every pass — and every commit must land.
    #[test]
    fn listings_stay_consistent_under_concurrent_commits() {
        const COMMITS: u32 = 200;
        const SCRATCH_ROUNDS: u32 = 100;
        const READERS: usize = 3;
        const TIMEOUT: Duration = Duration::from_secs(60);

        let (_tmp, repo, head) = seeded_listing_repo();
        let empty_root = crate::tree_serialize::serialize_working_tree_v2(
            &WorkingTree::new(),
            repo.store(),
            &mut Vec::new(),
            None,
        )
        .unwrap();
        let repo = Arc::new(repo);
        let stop = Arc::new(AtomicBool::new(false));
        // Two commit writers, the branch-move loop, the readers — and this
        // thread, which releases the barrier below.
        let start = Arc::new(Barrier::new(2 + 1 + READERS + 1));
        let mut workers: Vec<(String, mpsc::Receiver<()>)> = Vec::new();

        for (branch, name) in [("w1", "/one.txt"), ("w2", "/two.txt")] {
            let repo = Arc::clone(&repo);
            let start = Arc::clone(&start);
            let (tx, rx) = mpsc::channel();
            workers.push((format!("commits on {branch}"), rx));
            std::thread::spawn(move || {
                let tree = WorkingTree::new();
                start.wait();
                for i in 0..COMMITS {
                    tree.upsert(
                        name.as_bytes(),
                        Entry {
                            kind: EntryKind::Blob,
                            hash: repo
                                .store()
                                .write_blob(format!("{name}-{i}").as_bytes())
                                .unwrap(),
                            mode: 0o100644,
                            uid: 0,
                            gid: 0,
                            attrs: None,
                        },
                    );
                    repo.commit_working_tree_with_provenance(
                        branch,
                        &tree,
                        &CommitProvenance::default(),
                    )
                    .unwrap_or_else(|error| panic!("commit {i} on {branch}: {error}"));
                }
                tx.send(()).unwrap();
            });
        }

        // A branch-move verb, so the readers also interleave with the
        // exclusive gate and not only with commits.
        {
            let repo = Arc::clone(&repo);
            let start = Arc::clone(&start);
            let (tx, rx) = mpsc::channel();
            workers.push(("scratch branch create/delete".to_string(), rx));
            std::thread::spawn(move || {
                start.wait();
                for round in 0..SCRATCH_ROUNDS {
                    publish_tree_commit(repo.store(), "scratch", empty_root)
                        .unwrap_or_else(|error| panic!("scratch publish {round}: {error}"));
                    assert!(
                        repo.branch_delete("scratch").unwrap(),
                        "scratch must exist at delete {round}"
                    );
                }
                tx.send(()).unwrap();
            });
        }

        let mut readers = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let repo = Arc::clone(&repo);
            let start = Arc::clone(&start);
            let stop = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                start.wait();
                let mut passes = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    assert_seeded_listings(
                        (
                            repo.fan_in_status("op-a"),
                            repo.fan_in_reports(),
                            repo.remote_refs(None),
                        ),
                        head,
                    );
                    passes += 1;
                    std::thread::yield_now();
                }
                passes
            }));
        }

        start.wait();
        for (name, rx) in workers {
            rx.recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("{name} never finished: the gate deadlocked"));
        }
        stop.store(true, Ordering::Relaxed);
        let mut passes = 0u64;
        for reader in readers {
            passes += reader.join().unwrap_or_else(|payload| {
                panic!("a listing reader panicked: {}", panic_text(&*payload))
            });
        }
        assert!(
            passes >= READERS as u64,
            "every reader must complete at least one pass"
        );
        for branch in ["w1", "w2"] {
            assert!(
                repo.store().read_ref(branch).unwrap().is_some(),
                "{branch} must carry its commits"
            );
        }
    }

    /// A repository whose `main` and `feature` diverged from a common
    /// commit on different paths, so a plan between them is a clean
    /// three-way merge.
    fn plan_repo(extended: bool) -> (tempfile::TempDir, Repository, Hash, Hash) {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let mut repo = Repository::new(store);
        if extended {
            repo.configure_merge(crate::merge::MergeOptions::default(), None)
                .unwrap();
        }
        let base = repo
            .commit_tree("main", plan_tree(repo.store(), &[(b"/f", b"base")]))
            .unwrap();
        repo.store().write_ref("feature", &base.commit).unwrap();
        let theirs = repo
            .commit_tree(
                "feature",
                plan_tree(repo.store(), &[(b"/f", b"base"), (b"/theirs", b"t")]),
            )
            .unwrap();
        let ours = repo
            .commit_tree(
                "main",
                plan_tree(repo.store(), &[(b"/f", b"base"), (b"/ours", b"o")]),
            )
            .unwrap();
        (tmp, repo, ours.commit, theirs.commit)
    }

    fn plan_tree(store: &ObjectStore, files: &[(&[u8], &[u8])]) -> Hash {
        let tree = WorkingTree::new();
        for (path, body) in files {
            tree.upsert(
                path,
                Entry {
                    kind: EntryKind::Blob,
                    hash: store.write_blob(body).unwrap(),
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: None,
                },
            );
        }
        crate::tree_serialize::serialize_working_tree_v2(&tree, store, &mut Vec::new(), None)
            .unwrap()
    }

    /// One thread that builds a fan-in plan against `main`. The first
    /// channel fires before the call, so a timeout on the second is a
    /// blocked build and not a thread that never started.
    fn spawn_plan_builder(
        repo: &Arc<Repository>,
        source: Hash,
    ) -> (
        mpsc::Receiver<()>,
        mpsc::Receiver<io::Result<crate::merge_state::MergePlan>>,
        std::thread::JoinHandle<()>,
    ) {
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let repo = Arc::clone(repo);
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            done_tx
                .send(repo.prepare_merge_plan_from_commit_with_provenance(
                    source,
                    "main",
                    &CommitProvenance::default(),
                ))
                .unwrap();
        });
        (started_rx, done_rx, handle)
    }

    #[test]
    fn merge_commit_runs_under_the_shared_gate() {
        for extended in [false, true] {
            let (_tmp, repo, _ours, theirs) = plan_repo(extended);
            let plan = repo.prepare_merge_plan_from_commit(theirs, "main").unwrap();
            repo.store().write_merge_plan(&plan).unwrap();
            let repo = Arc::new(repo);
            let gate = repo.lock_shared();
            let (done_tx, done_rx) = mpsc::channel();
            let worker = {
                let repo = Arc::clone(&repo);
                std::thread::spawn(move || {
                    done_tx.send(repo.merge_commit(&plan.id)).unwrap();
                })
            };
            let outcome = done_rx.recv_timeout(Duration::from_secs(2));
            drop(gate);
            assert!(
                outcome.is_ok(),
                "merge publication blocked behind the shared commit gate (extended={extended})"
            );
            let _published = outcome.unwrap().unwrap();
            worker.join().unwrap();
        }
    }

    /// A fan-in plan build must run under the SHARED gate. Holding the shared
    /// gate here is what a commit in flight looks like: under the exclusive
    /// gate (the old code) every plan build parked every other workspace's
    /// commit behind it, and the build is the step's CPU-heavy half. The
    /// exclusive gate must still exclude it — that half separates "shared"
    /// from "ungated".
    #[test]
    fn plan_build_runs_under_the_shared_gate() {
        for extended in [false, true] {
            let (_tmp, repo, _ours, theirs) = plan_repo(extended);
            let repo = Arc::new(repo);

            let shared = repo.lock_shared();
            let (started, done, builder) = spawn_plan_builder(&repo, theirs);
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            let plan = done
                .recv_timeout(Duration::from_secs(10))
                .expect("a plan build must complete while a commit holds the shared gate")
                .expect("plan build");
            assert_eq!(plan.kind, crate::merge::MergeKind::Merge);
            assert!(plan.conflicts.is_empty());
            assert_eq!(
                plan.prepared_commit.is_some(),
                extended,
                "only the extended path mints the prepared commit"
            );
            drop(shared);
            builder.join().unwrap();

            let exclusive = repo.lock();
            let (started, done, builder) = spawn_plan_builder(&repo, theirs);
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(
                done.recv_timeout(Duration::from_millis(250)).is_err(),
                "the exclusive gate must still exclude a plan build"
            );
            drop(exclusive);
            done.recv_timeout(Duration::from_secs(10))
                .expect("the build must run once the exclusive gate drops")
                .expect("plan build");
            builder.join().unwrap();
        }
    }

    /// A merge plan decodes each attrs block once per step. Rename detection
    /// flattens base, ours and theirs — asking every entry for its inode id
    /// and then for its hardlink marker — and the identity pass walks the
    /// merged tree again; with host-directory entries the same block was
    /// read eight times per path per fan-in step before the plan-scoped
    /// memo. The recording seam in `object_store` counts the reads.
    #[test]
    fn a_fan_in_step_reads_each_attrs_block_once() {
        use crate::host_workspace::HostWorkspace;
        use std::collections::HashSet;

        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let mut repo = Repository::new(store);
        repo.configure_merge(
            crate::merge::MergeOptions {
                rename: crate::rename_detect::RenameOptions {
                    enabled: true,
                    ..crate::rename_detect::RenameOptions::default()
                },
                ..crate::merge::MergeOptions::default()
            },
            None,
        )
        .unwrap();
        let repo = Arc::new(repo);

        let integration = tmp.path().join("integration");
        let mut target = HostWorkspace::create(repo.clone(), "main", &integration, None).unwrap();
        for i in 0..300u32 {
            let dir = integration.join(format!("base/dir-{}", i % 16));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("file-{i}.txt")), format!("base-{i}:")).unwrap();
        }
        target.harvest().unwrap();
        let base = target.commit(&CommitProvenance::default()).unwrap().commit;
        std::fs::write(integration.join("target.txt"), b"target\n").unwrap();
        target.harvest().unwrap();
        target.commit(&CommitProvenance::default()).unwrap();

        let mut sources = Vec::new();
        for i in 0..2u32 {
            let branch = format!("src/{i}");
            let root = tmp.path().join(format!("source-{i}"));
            let mut source =
                HostWorkspace::create(repo.clone(), &branch, &root, Some(base)).unwrap();
            std::fs::write(root.join(format!("source-{i}.txt")), b"x").unwrap();
            source.harvest().unwrap();
            source.commit(&CommitProvenance::default()).unwrap();
            drop(source);
            sources.push(branch);
        }

        let request = FanInRequest {
            operation_id: "attrs-once".to_string(),
            target_branch: "main".to_string(),
            sources,
            conflict_policy: crate::fan_in::FanInConflictPolicy::Stop,
            provenance: CommitProvenance::default(),
        };
        crate::object_store::read_seam::start_recording();
        let report = repo.fan_in(&request).unwrap();
        let reads = crate::object_store::read_seam::take_object_reads();
        assert_eq!(report.status, crate::fan_in::FanInReportStatus::Complete);
        assert_eq!(report.steps.len(), 2);

        let attrs: Vec<&crate::object_store::read_seam::ObjectRead> =
            reads.iter().filter(|read| read.tag == "attrs").collect();
        let distinct: HashSet<Hash> = attrs.iter().map(|read| read.hash).collect();
        assert!(
            attrs.len() <= 2 * distinct.len() + 16,
            "{} attrs reads for {} distinct blocks over two steps",
            attrs.len(),
            distinct.len()
        );
    }

    #[test]
    fn fan_in_journal_does_not_encode_full_report_states() {
        let (_tmp, repo, _ours, _theirs) = plan_repo(false);
        let request = FanInRequest {
            operation_id: "op-without-full-report-hashes".to_string(),
            target_branch: "main".to_string(),
            sources: vec!["feature".to_string()],
            conflict_policy: crate::fan_in::FanInConflictPolicy::Stop,
            provenance: CommitProvenance::default(),
        };
        crate::fan_in::take_full_report_hashes();
        let report = repo.fan_in(&request).unwrap();
        assert_eq!(report.status, crate::fan_in::FanInReportStatus::Complete);
        assert_eq!(
            crate::fan_in::take_full_report_hashes(),
            0,
            "journal updates must diff the durable state directly"
        );
    }

    #[test]
    fn independent_fan_in_operations_overlap() {
        let (_tmp, repo, _ours, _theirs) = plan_repo(false);
        let repo = Arc::new(repo);
        let request = |operation_id: &str| FanInRequest {
            operation_id: operation_id.to_string(),
            target_branch: "main".to_string(),
            sources: vec!["feature".to_string()],
            conflict_policy: crate::fan_in::FanInConflictPolicy::Stop,
            provenance: CommitProvenance::default(),
        };
        let key_a = crate::fan_in::fan_in_operation_key("op-independent-a").unwrap();
        let other = (0..1000)
            .map(|index| format!("op-independent-b-{index}"))
            .find(|id| {
                crate::fan_in::fan_in_operation_key(id).unwrap().0[0] != key_a.0[0]
            })
            .unwrap();
        crate::fan_in::pointer_seam::arm(&key_a);

        let first = {
            let repo = Arc::clone(&repo);
            let request = request("op-independent-a");
            std::thread::spawn(move || repo.fan_in(&request))
        };
        crate::fan_in::pointer_seam::wait_parked(&key_a);
        let (done_tx, done_rx) = mpsc::channel();
        let second = {
            let repo = Arc::clone(&repo);
            let request = request(&other);
            std::thread::spawn(move || {
                let result = repo.fan_in(&request);
                done_tx.send(result).unwrap();
            })
        };
        let early = done_rx.recv_timeout(Duration::from_secs(5));
        crate::fan_in::pointer_seam::release(&key_a);
        first
            .join()
            .expect("first fan-in thread")
            .expect("first fan-in");
        second.join().expect("second fan-in thread");
        let report = early
            .expect("an unrelated operation must finish while this report write is parked")
            .expect("second fan-in");
        assert_eq!(report.status, crate::fan_in::FanInReportStatus::Complete);
    }

    /// A legacy tree ref is normalized by RESETTING the branch (a commit
    /// mint, a reflog entry and a CAS), so that leg keeps the exclusive gate
    /// even though a commit target shares it.
    #[test]
    fn a_legacy_tree_ref_plan_build_keeps_the_exclusive_gate() {
        let (_tmp, repo, _ours, theirs) = plan_repo(false);
        let legacy = plan_tree(repo.store(), &[(b"/legacy", b"legacy")]);
        repo.store().write_ref("main", &legacy).unwrap();
        let repo = Arc::new(repo);

        let shared = repo.lock_shared();
        let (started, done, builder) = spawn_plan_builder(&repo, theirs);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            done.recv_timeout(Duration::from_millis(250)).is_err(),
            "normalizing a legacy tree ref must wait for the exclusive gate"
        );
        drop(shared);
        // The plan itself may not build (the normalized root shares no
        // ancestor with the source); what matters is that the call finished
        // and that the branch now names a commit.
        let _ = done
            .recv_timeout(Duration::from_secs(10))
            .expect("the call must finish once the gate drops");
        builder.join().unwrap();
        let head = repo.store().read_ref("main").unwrap().unwrap();
        assert_eq!(
            repo.store().object_tag(&head).unwrap().as_slice(),
            COMMIT_TAG.as_slice(),
            "the branch must name a commit after normalization"
        );
    }
}

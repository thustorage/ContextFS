//! Deployment-independent repository operations over an ObjectStore.
//!
//! This is the host-capable Rust workspace API: no RAFS image, VMM, mounted
//! inode table, or runtime snapshot is required. AgentVfs delegates the same
//! operations and keeps only mounted-view concerns in its own wrapper.

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::commit::{derive_turn_tool, encode_commit, Commit, EditOp, COMMIT_TAG};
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

fn canonical_legacy_commit(store: &ObjectStore, tree: &Hash) -> io::Result<Hash> {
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

pub struct Repository {
    store: Arc<ObjectStore>,
    control: Mutex<()>,
    fan_in_operations: Mutex<()>,
    fan_in_replan_hook: Mutex<Option<FanInReplanHook>>,
    /// Live workspaces on this repository, guarded by its own mutex. Lock
    /// order: control → workspaces → tree. Nothing may take the control lock
    /// while holding the workspaces mutex (that would invert the order).
    workspaces: Mutex<Vec<WorkspaceRegistration>>,
    next_workspace_id: AtomicU64,
}

impl Repository {
    pub fn new(store: ObjectStore) -> Self {
        Self::from_arc(Arc::new(store))
    }

    pub fn from_arc(store: Arc<ObjectStore>) -> Self {
        Self {
            store,
            control: Mutex::new(()),
            fan_in_operations: Mutex::new(()),
            fan_in_replan_hook: Mutex::new(None),
            workspaces: Mutex::new(Vec::new()),
            next_workspace_id: AtomicU64::new(1),
        }
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.control.lock().expect("repository mutex poisoned")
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
        let _control = self.lock();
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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

    pub fn status(
        &self,
        branch: &str,
        tree: &WorkingTree,
    ) -> io::Result<crate::inspection::RepositoryStatus> {
        let _control = self.lock();
        crate::inspection::status(&self.store, branch, tree).map_err(map_cas)
    }

    pub fn live_diff(
        &self,
        branch: &str,
        tree: &WorkingTree,
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let _control = self.lock();
        crate::inspection::live_diff(&self.store, branch, tree).map_err(map_cas)
    }

    pub fn committed_diff(
        &self,
        from: &Hash,
        to: &Hash,
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let _control = self.lock();
        crate::inspection::committed_diff(&self.store, from, to).map_err(map_cas)
    }

    pub fn log(
        &self,
        branch: &str,
        limit: usize,
    ) -> io::Result<Vec<crate::inspection::CommitSummary>> {
        let _control = self.lock();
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

    pub fn show(&self, target: &Hash) -> io::Result<crate::inspection::CommitDetails> {
        let _control = self.lock();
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

    /// Run or resume an operation through this Repository's single-writer
    /// control plane. Independent Repository instances must not run, abort, or
    /// forget operations on the same store concurrently; the resident
    /// authority enforces that ownership for pack stores.
    pub fn fan_in(&self, request: &FanInRequest) -> io::Result<crate::fan_in::FanInReport> {
        let _operation = self
            .fan_in_operations
            .lock()
            .expect("fan-in operation mutex poisoned");
        crate::fan_in_run::run(self, request)
    }

    /// Resume a stored fan-in operation by id through the same single-writer
    /// operation lock as `fan_in`. Terminal reports (Complete/Aborted) are
    /// returned untouched and an unknown id is NotFound. A conflicted step
    /// publishes once its durable plan is fully resolved; a stale resolved
    /// plan is replanned against the current head while keeping compatible
    /// resolutions.
    pub fn fan_in_continue(&self, operation_id: &str) -> io::Result<crate::fan_in::FanInReport> {
        let _operation = self
            .fan_in_operations
            .lock()
            .expect("fan-in operation mutex poisoned");
        crate::fan_in_run::continue_run(self, operation_id)
    }

    pub fn fan_in_status(&self, operation_id: &str) -> io::Result<crate::fan_in::FanInReport> {
        let _control = self.lock();
        Ok(self
            .store
            .read_fan_in_report(operation_id)
            .map_err(map_cas)?
            .report)
    }

    pub fn fan_in_reports(&self) -> io::Result<Vec<crate::fan_in::FanInReport>> {
        let _control = self.lock();
        Ok(self
            .store
            .list_fan_in_reports()
            .map_err(map_cas)?
            .into_iter()
            .map(|stored| stored.report)
            .collect())
    }

    pub fn fan_in_abort(&self, operation_id: &str) -> io::Result<crate::fan_in::FanInReport> {
        let _operation = self
            .fan_in_operations
            .lock()
            .expect("fan-in operation mutex poisoned");
        crate::fan_in_run::abort(self, operation_id)
    }

    pub fn fan_in_forget(&self, operation_id: &str) -> io::Result<bool> {
        let _operation = self
            .fan_in_operations
            .lock()
            .expect("fan-in operation mutex poisoned");
        crate::fan_in_run::forget(self, operation_id)
    }

    pub fn remote_refs(&self, prefix: Option<&str>) -> io::Result<Vec<crate::remote::RemoteRef>> {
        let _control = self.lock();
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
        let _control = self.control.lock().expect("repository mutex poisoned");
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
                    crate::working_tree::ensure_working_tree_identities(&self.store, &tree)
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

    pub(crate) fn prepare_merge_plan_from_commit(
        &self,
        source: Hash,
        target: &str,
    ) -> io::Result<MergePlan> {
        let _control = self.lock();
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
        if self.store.object_tag(&source).map_err(map_cas)?.as_slice() != COMMIT_TAG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: fan-in source must name a commit",
            ));
        }
        let ours = self.normalize_merge_ref(target, ours)?;
        self.build_merge_plan(ours, source, target)
    }

    pub fn merge_plan(&self, source: &str, target: &str) -> io::Result<MergePlan> {
        if source == target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: cannot merge a branch into itself",
            ));
        }
        let _control = self.control.lock().expect("repository mutex poisoned");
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

    /// Replan against the current target head while pinning the original
    /// source commit. Resolutions migrate only when every conflict input is
    /// unchanged; the old plan remains durable and publication still uses CAS.
    pub fn merge_replan(&self, id: &Hash) -> io::Result<MergePlan> {
        let _control = self.control.lock().expect("repository mutex poisoned");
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

    pub fn merge_resolve(
        &self,
        id: &Hash,
        path: &[u8],
        resolution: MergeResolution,
    ) -> io::Result<MergePlan> {
        let _control = self.control.lock().expect("repository mutex poisoned");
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

    pub fn merge_status(&self, id: &Hash) -> io::Result<MergePlan> {
        let _control = self.control.lock().expect("repository mutex poisoned");
        if let Some(rebase) = self.read_rebase_if_present(id)? {
            return Ok(rebase.merge);
        }
        Ok(self.store.read_merge_plan(id).map_err(map_cas)?.plan)
    }

    pub fn merge_abort(&self, id: &Hash) -> io::Result<bool> {
        let _control = self.control.lock().expect("repository mutex poisoned");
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
    pub fn merge_commit_with_provenance(
        &self,
        id: &Hash,
        provenance: &CommitProvenance,
    ) -> io::Result<CommitPublication> {
        self.merge_commit_with_prov(id, provenance, |_, _| Ok(()))
    }

    pub(crate) fn merge_commit_with<F>(
        &self,
        id: &Hash,
        after_publish: F,
    ) -> io::Result<CommitPublication>
    where
        F: FnOnce(&Hash, &Hash) -> io::Result<()>,
    {
        self.merge_commit_with_prov(id, &CommitProvenance::default(), after_publish)
    }

    fn merge_commit_with_prov<F>(
        &self,
        id: &Hash,
        provenance: &CommitProvenance,
        after_publish: F,
    ) -> io::Result<CommitPublication>
    where
        F: FnOnce(&Hash, &Hash) -> io::Result<()>,
    {
        let _control = self.control.lock().expect("repository mutex poisoned");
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
                let commit = if let Some(commit) = plan.prepared_commit {
                    let prepared = store_commit(&self.store, &commit)?;
                    if prepared.tree != root || prepared.parents != vec![plan.ours, plan.theirs] {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "agentvfs: prepared merge commit does not match its plan",
                        ));
                    }
                    commit
                } else {
                    let mut commit =
                        Commit::new(root, vec![plan.ours, plan.theirs], commit_timestamp_ns());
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
                    // The raw provenance label (before the merge prefix) is
                    // the p135-encoded segment, if any.
                    let (turn_id, tool_call_id) =
                        derive_turn_tool(provenance.session_id, &provenance.label);
                    commit.turn_id = turn_id;
                    commit.tool_call_id = tool_call_id;
                    let commit = self.store.write_commit(&commit).map_err(map_cas)?;
                    plan.prepared_commit = Some(commit);
                    self.store.write_merge_plan(&plan).map_err(map_cas)?;
                    commit
                };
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
}

//! Deployment-independent repository operations over an ObjectStore.
//!
//! This is the host-capable Rust workspace API: no RAFS image, VMM, mounted
//! inode table, or runtime snapshot is required. AgentVfs delegates the same
//! operations and keeps only mounted-view concerns in its own wrapper.

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::commit::{encode_commit, Commit, COMMIT_TAG};
use crate::error::CasError;
use crate::hash::{object_hash, Hash, ZERO_HASH};
use crate::merge_state::{MergePlan, MergePlanStatus, MergeResolution};
use crate::object_store::ObjectStore;
use crate::tree_serialize::rebuild_working_tree;
use crate::working_tree::WorkingTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitPublication {
    pub root: Hash,
    pub commit: Hash,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    )
}

fn publish_tree_commit_expected_with_provenance(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
    expected: Option<Hash>,
    provenance: &CommitProvenance,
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

pub struct Repository {
    store: Arc<ObjectStore>,
    control: Mutex<()>,
}

impl Repository {
    pub fn new(store: ObjectStore) -> Self {
        Self::from_arc(Arc::new(store))
    }

    pub fn from_arc(store: Arc<ObjectStore>) -> Self {
        Self {
            store,
            control: Mutex::new(()),
        }
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.control.lock().expect("repository mutex poisoned")
    }

    pub fn store(&self) -> &ObjectStore {
        &self.store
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
        let published = publish_tree_commit_expected_with_provenance(
            &self.store,
            branch,
            root,
            expected,
            provenance,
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
            let base = crate::merge_state::load_commit_tree(&self.store, &stored.plan.base)
                .map_err(map_cas)?;
            let ours = crate::merge_state::load_commit_tree(&self.store, &stored.plan.ours)
                .map_err(map_cas)?;
            let theirs = crate::merge_state::load_commit_tree(&self.store, &stored.plan.theirs)
                .map_err(map_cas)?;
            crate::merge_state::apply_merge_resolutions(
                &self.store,
                &base,
                &ours,
                &theirs,
                &stored.plan.conflicts,
            )
            .map_err(map_cas)?;
            let base =
                crate::merge_state::commit_merge_tree(&base, &self.store).map_err(map_cas)?;
            let ours =
                crate::merge_state::commit_merge_tree(&ours, &self.store).map_err(map_cas)?;
            let theirs =
                crate::merge_state::commit_merge_tree(&theirs, &self.store).map_err(map_cas)?;
            match crate::merge::three_way_merge(&self.store, &base, &ours, &theirs)
                .map_err(map_cas)?
            {
                crate::merge::MergeTreeOutcome::Merged(tree) => {
                    crate::working_tree::ensure_working_tree_identities(&self.store, &tree)
                        .map_err(map_cas)?;
                    stored.plan.tree = Some(
                        crate::merge_state::serialize_merge_tree(&tree, &self.store)
                            .map_err(map_cas)?,
                    );
                    stored.plan.status = MergePlanStatus::Ready;
                }
                crate::merge::MergeTreeOutcome::Conflicts(conflicts) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "agentvfs: resolutions leave {} structural conflicts",
                            conflicts.len()
                        ),
                    ));
                }
            }
        }
        self.store.write_merge_plan(&stored.plan).map_err(map_cas)?;
        Ok(stored.plan)
    }

    pub fn merge_status(&self, id: &Hash) -> io::Result<MergePlan> {
        let _control = self.control.lock().expect("repository mutex poisoned");
        Ok(self.store.read_merge_plan(id).map_err(map_cas)?.plan)
    }

    pub fn merge_abort(&self, id: &Hash) -> io::Result<bool> {
        let _control = self.control.lock().expect("repository mutex poisoned");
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

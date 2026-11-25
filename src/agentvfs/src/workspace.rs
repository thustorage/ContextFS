//! Workspace identity, attachment, provenance, and inspection.
//! A Workspace owns its branch and WorkingTree; there is no global
//! branch_select and no implicit mounted runtime.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use crate::attrs::{derive_dir_inode_id, derive_inode_id, write_attrs_block, AttrsBlock};
use crate::hash::{Hash, ZERO_HASH};
use crate::inspection::{CommitDetails, CommitSummary, RepositoryStatus};
use crate::object_store::ObjectStore;
use crate::repository::{map_cas, CommitProvenance, CommitPublication, Repository};
use crate::tree_delta::DeltaOp;
use crate::working_tree::{
    validate_vpath, vpath_ancestors, Entry, EntryKind, StorePageSource, WorkingTree,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deployment {
    Host,
    Sandbox,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceStatus {
    pub deployment: Deployment,
    pub status: RepositoryStatus,
}

pub struct Workspace {
    repo: Arc<Repository>,
    /// Registry slot handed out at creation; `Drop` hands it back.
    id: u64,
    branch: String,
    deployment: Deployment,
    /// The only strong reference to the tree: the repository's registry holds
    /// it weakly, so a dropped workspace frees it and unblocks GC.
    tree: Arc<WorkingTree>,
}

impl Workspace {
    fn new(
        repo: Arc<Repository>,
        id: u64,
        branch: String,
        deployment: Deployment,
        tree: Arc<WorkingTree>,
    ) -> Self {
        Self {
            repo,
            id,
            branch,
            deployment,
            tree,
        }
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    pub fn deployment(&self) -> Deployment {
        self.deployment
    }

    pub fn repository(&self) -> &Repository {
        &self.repo
    }

    pub fn store(&self) -> &ObjectStore {
        self.repo.store()
    }

    pub fn tree(&self) -> &WorkingTree {
        &self.tree
    }

    pub fn head(&self) -> io::Result<Option<Hash>> {
        self.store().read_ref(&self.branch).map_err(map_cas)
    }

    pub fn refresh(&self) -> io::Result<Option<Hash>> {
        self.repo.workspace_refresh(self)
    }

    /// Write a blob into the overlay, serialized against GC and commit under
    /// the repository control lock (control → tree order). Ancestors are
    /// ensured atomically: existing live directories keep their metadata
    /// verbatim, missing or tombstoned ancestors become deterministic
    /// directory entries, and a file ancestor or a live directory at the
    /// target fails loudly BEFORE any store or overlay mutation — the
    /// unreachable file-with-children overlay shape can never be minted.
    pub fn write_blob(&self, path: &[u8], data: &[u8]) -> io::Result<()> {
        let _control = self.repo.lock();
        self.write_blob_control_held(path, data)
    }

    /// `write_blob` for callers already holding the repository control lock
    /// (daemon harvest paths): the same store write and delta mutation
    /// serialized against GC, without re-taking the control lock.
    pub(crate) fn write_blob_control_held(&self, path: &[u8], data: &[u8]) -> io::Result<()> {
        validate_vpath(path)?;
        // Conflict scan first: every proper ancestor must be absent,
        // tombstoned, or a live directory, and the target must not be a live
        // directory. Nothing is written to the store or the overlay until
        // the scan passes.
        let mut missing: Vec<Vec<u8>> = Vec::new();
        for ancestor in vpath_ancestors(path) {
            match self.tree.try_lookup_raw(&ancestor)? {
                None => missing.push(ancestor),
                Some(entry) if entry.kind == EntryKind::Deleted => missing.push(ancestor),
                Some(entry) if entry.kind != EntryKind::Tree => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        format!(
                            "agentvfs: write_blob '{}' refused: ancestor '{}' is a live {:?}",
                            String::from_utf8_lossy(path),
                            String::from_utf8_lossy(&ancestor),
                            entry.kind,
                        ),
                    ));
                }
                Some(_) => {}
            }
        }
        if let Some(entry) = self.tree.try_lookup_raw(path)? {
            if entry.kind == EntryKind::Tree {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!(
                        "agentvfs: write_blob '{}' refused: a live directory holds the path",
                        String::from_utf8_lossy(path),
                    ),
                ));
            }
        }
        // All store writes happen before any overlay mutation, so a store
        // failure leaves the tree untouched; the tree mutations below are
        // infallible.
        let hash = self.store().write_blob(data).map_err(map_cas)?;
        let attrs = write_attrs_block(
            self.store(),
            &AttrsBlock {
                xattrs: Vec::new(),
                device: None,
                inode_id: Some(derive_inode_id(&hash, path)),
            },
        )
        .map_err(map_cas)?;
        let mut dir_entries = Vec::with_capacity(missing.len());
        for dir in &missing {
            let attrs = write_attrs_block(
                self.store(),
                &AttrsBlock {
                    xattrs: Vec::new(),
                    device: None,
                    inode_id: Some(derive_dir_inode_id(dir)),
                },
            )
            .map_err(map_cas)?;
            dir_entries.push((
                dir.clone(),
                Entry {
                    kind: EntryKind::Tree,
                    hash: ZERO_HASH,
                    mode: 0o40755,
                    uid: 0,
                    gid: 0,
                    attrs: Some(attrs),
                },
            ));
        }
        for (dir, entry) in dir_entries {
            self.tree.ensure_directory_entry(&dir, entry)?;
        }
        self.tree.upsert(
            path,
            Entry {
                kind: EntryKind::Blob,
                hash,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: Some(attrs),
            },
        );
        Ok(())
    }

    /// Remove a path from the overlay, serialized against GC and commit
    /// under the repository control lock.
    pub fn try_remove(&self, path: &[u8]) -> io::Result<()> {
        let _control = self.repo.lock();
        self.remove_control_held(path)
    }

    pub fn remove(&self, path: &[u8]) {
        self.try_remove(path)
            .expect("lazy base materialization failed");
    }

    /// `remove` for callers already holding the repository control lock
    /// (daemon harvest paths).
    pub(crate) fn remove_control_held(&self, path: &[u8]) -> io::Result<()> {
        self.tree.try_remove(path)
    }

    pub fn read(&self, path: &[u8]) -> io::Result<Vec<u8>> {
        let entry = self
            .tree
            .try_lookup(path)?
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        self.store().read_blob(&entry.hash).map_err(map_cas)
    }

    pub fn commit(&self, provenance: &CommitProvenance) -> io::Result<CommitPublication> {
        self.repo
            .commit_working_tree_with_provenance(&self.branch, &self.tree, provenance)
    }

    pub fn commit_with_edit_ops(
        &self,
        provenance: &CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<CommitPublication> {
        self.repo
            .commit_working_tree_with_edit_ops(&self.branch, &self.tree, provenance, edit_ops)
    }

    pub fn merge_plan(&self, source: &str) -> io::Result<crate::merge_state::MergePlan> {
        self.repo.merge_plan(source, &self.branch)
    }

    pub fn merge_replan(&self, id: &Hash) -> io::Result<crate::merge_state::MergePlan> {
        self.repo.merge_replan(id)
    }

    pub fn merge_resolve(
        &self,
        id: &Hash,
        path: &[u8],
        resolution: crate::merge_state::MergeResolution,
    ) -> io::Result<crate::merge_state::MergePlan> {
        self.repo.merge_resolve(id, path, resolution)
    }

    pub fn merge_abort(&self, id: &Hash) -> io::Result<bool> {
        self.repo.merge_abort(id)
    }

    pub fn merge_commit(
        &self,
        id: &Hash,
        provenance: &CommitProvenance,
    ) -> io::Result<CommitPublication> {
        let published = self.repo.merge_commit_with_provenance(id, provenance)?;
        self.refresh()?;
        Ok(published)
    }

    pub fn reset_to_tree(&self, root: Hash) -> io::Result<Hash> {
        let target = self.repo.reset_to_tree(&self.branch, root)?;
        self.refresh()?;
        Ok(target)
    }

    pub fn revert(
        &self,
        target: &Hash,
        provenance: &CommitProvenance,
    ) -> io::Result<CommitPublication> {
        let published = self
            .repo
            .revert_with_provenance(&self.branch, target, provenance)?;
        self.refresh()?;
        Ok(published)
    }

    pub fn branch_delete(&self) -> io::Result<bool> {
        self.repo.branch_delete(&self.branch)
    }

    pub fn status(&self) -> io::Result<WorkspaceStatus> {
        Ok(WorkspaceStatus {
            deployment: self.deployment,
            status: self.repo.status(&self.branch, &self.tree)?,
        })
    }

    pub fn live_diff(&self) -> io::Result<Vec<DeltaOp>> {
        self.repo.live_diff(&self.branch, &self.tree)
    }

    pub fn committed_diff(&self, from: &Hash, to: &Hash) -> io::Result<Vec<DeltaOp>> {
        self.repo.committed_diff(from, to)
    }

    pub fn log(&self, limit: usize) -> io::Result<Vec<CommitSummary>> {
        self.repo.log(&self.branch, limit)
    }

    pub fn show(&self, target: &Hash) -> io::Result<CommitDetails> {
        self.repo.show(target)
    }

    /// Run store GC with the same quiesce contract as Repository::gc: any
    /// pending objects or ANY live workspace with an uncommitted delta (this
    /// one included) make it fail loudly. Commit and checkpoint every
    /// workspace on this store first; uncommitted blobs are never drained to
    /// make GC pass.
    pub fn gc(&self) -> io::Result<()> {
        let _control = self.repo.lock();
        self.repo.assert_gc_safe()?;
        self.store().gc(false).map_err(map_cas)?;
        Ok(())
    }

    /// Restore files or directories from a commit or legacy tree hash into
    /// this workspace's dirty overlay. The branch ref does not move, local
    /// changes on other paths survive, paths missing from the source are
    /// tombstoned, and file↔dir structural conflicts fail loudly with the
    /// workspace untouched. Returns the post-restore live diff.
    pub fn restore_paths(&self, source: &Hash, paths: &[&[u8]]) -> io::Result<Vec<DeltaOp>> {
        self.repo
            .restore_paths(&self.branch, &self.tree, source, paths)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.repo.unregister_workspace(self.id);
    }
}

impl Repository {
    /// Create a workspace without changing any other workspace's branch. A
    /// commit `from` is published by CAS only if the branch does not exist.
    pub fn workspace_create(
        self: &Arc<Self>,
        branch: &str,
        from: Option<Hash>,
        deployment: Deployment,
    ) -> io::Result<Workspace> {
        let _control = self.lock();
        let current = self.store().read_ref(branch).map_err(map_cas)?;
        if current.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: workspace branch '{branch}' already exists"),
            ));
        }
        let tree = Arc::new(WorkingTree::new());
        if let Some(from) = from {
            self.store().read_commit(&from).map_err(map_cas)?;
            let root = self.store().tree_root_for_ref(&from).map_err(map_cas)?;
            tree.attach_lazy(root, Arc::new(StorePageSource::new(self.store_arc())))?;
            if !self
                .store()
                .compare_and_swap_ref(branch, None, &from)
                .map_err(map_cas)?
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("agentvfs: workspace branch '{branch}' changed during creation"),
                ));
            }
        }
        let id = self.register_workspace(branch, &tree);
        Ok(Workspace::new(
            self.clone(),
            id,
            branch.to_string(),
            deployment,
            tree,
        ))
    }

    /// Attach to an existing commit or legacy tree ref without publishing a
    /// new ref or changing any other workspace.
    pub fn workspace_attach(
        self: &Arc<Self>,
        branch: &str,
        deployment: Deployment,
    ) -> io::Result<Workspace> {
        let _control = self.lock();
        let target = self
            .store()
            .read_ref(branch)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: workspace branch '{branch}' does not exist"),
                )
            })?;
        let root = self.store().tree_root_for_ref(&target).map_err(map_cas)?;
        let tree = Arc::new(WorkingTree::new());
        tree.attach_lazy(root, Arc::new(StorePageSource::new(self.store_arc())))?;
        let id = self.register_workspace(branch, &tree);
        Ok(Workspace::new(
            self.clone(),
            id,
            branch.to_string(),
            deployment,
            tree,
        ))
    }

    /// Atomically rebuild a workspace from its branch head. This discards the
    /// workspace's uncommitted delta; it is not a rebase or delta replay.
    pub fn workspace_refresh(&self, workspace: &Workspace) -> io::Result<Option<Hash>> {
        let _control = self.lock();
        let target = workspace.head()?;
        match target {
            Some(target) => {
                let root = self.store().tree_root_for_ref(&target).map_err(map_cas)?;
                workspace
                    .tree
                    .attach_lazy(root, Arc::new(StorePageSource::new(self.store_arc())))?;
                Ok(Some(target))
            }
            None => {
                workspace.tree.set_base(BTreeMap::new());
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod control_serialization_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&dir.path().join("store"));
        store.init_layout().unwrap();
        let repo = std::sync::Arc::new(Repository::new(store));
        let ws = repo
            .workspace_create("workspaces/serial/main", None, Deployment::Host)
            .unwrap();
        (dir, ws)
    }

    /// write_blob/remove must serialize against GC and harvest on the
    /// control lock: a caller holding `repo.lock()` (the daemon harvest
    /// path) blocks the public mutators until it releases.
    #[test]
    fn write_blob_waits_for_the_control_lock() {
        let (_dir, ws) = workspace();
        let repo = ws.repo.clone();
        let control = repo.lock();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            tx.send(()).unwrap();
            ws.write_blob(b"/f", b"x").unwrap();
            tx.send(()).unwrap();
        });
        rx.recv().unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(400)).is_err(),
            "write_blob must block while the repository control lock is held"
        );
        drop(control);
        rx.recv().unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn remove_waits_for_the_control_lock() {
        let (_dir, ws) = workspace();
        ws.write_blob(b"/f", b"x").unwrap();
        let repo = ws.repo.clone();
        let control = repo.lock();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            tx.send(()).unwrap();
            ws.remove(b"/f");
            tx.send(()).unwrap();
        });
        rx.recv().unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(400)).is_err(),
            "remove must block while the repository control lock is held"
        );
        drop(control);
        rx.recv().unwrap();
        handle.join().unwrap();
    }

    /// The control-held variants are the harvest-side entry points: they run
    /// under an already-held control lock WITHOUT re-taking it (a nested
    /// take would self-deadlock), and leave the same overlay state.
    #[test]
    fn control_held_variants_run_under_a_held_control_lock() {
        let (_dir, ws) = workspace();
        let repo = ws.repo.clone();
        let control = repo.lock();
        ws.write_blob_control_held(b"/d/f", b"x").unwrap();
        assert_eq!(ws.read(b"/d/f").unwrap(), b"x");
        ws.remove_control_held(b"/d/f").unwrap();
        assert!(ws.read(b"/d/f").is_err());
        drop(control);
        // The delta still carries the tombstone: one serialized mutation.
        assert!(ws.tree().has_pending_delta());
    }
}

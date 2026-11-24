//! Workspace identity, attachment, provenance, and inspection.
//! A Workspace owns its branch and WorkingTree; there is no global
//! branch_select and no implicit mounted runtime.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use crate::attrs::{derive_inode_id, write_attrs_block, AttrsBlock};
use crate::hash::Hash;
use crate::inspection::{CommitDetails, CommitSummary, RepositoryStatus};
use crate::object_store::ObjectStore;
use crate::repository::{map_cas, CommitProvenance, CommitPublication, Repository};
use crate::tree_delta::DeltaOp;
use crate::tree_serialize::rebuild_working_tree;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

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
    branch: String,
    deployment: Deployment,
    tree: WorkingTree,
}

impl Workspace {
    fn new(
        repo: Arc<Repository>,
        branch: String,
        deployment: Deployment,
        tree: WorkingTree,
    ) -> Self {
        Self {
            repo,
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

    pub fn write_blob(&self, path: &[u8], data: &[u8]) -> io::Result<()> {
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

    pub fn remove(&self, path: &[u8]) {
        self.tree.remove(path);
    }

    pub fn read(&self, path: &[u8]) -> io::Result<Vec<u8>> {
        let entry = self
            .tree
            .lookup(path)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        self.store().read_blob(&entry.hash).map_err(map_cas)
    }

    pub fn commit(&self, provenance: &CommitProvenance) -> io::Result<CommitPublication> {
        self.repo
            .commit_working_tree_with_provenance(&self.branch, &self.tree, provenance)
    }

    pub fn merge_plan(&self, source: &str) -> io::Result<crate::merge_state::MergePlan> {
        self.repo.merge_plan(source, &self.branch)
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

    /// Run store GC with the same quiesce contract as gc_store: any pending
    /// objects make it fail loudly. Commit and checkpoint every workspace on
    /// this store first; uncommitted blobs are never drained to make GC pass.
    pub fn gc(&self) -> io::Result<()> {
        let _control = self.repo.lock();
        self.store().gc(false).map_err(map_cas)?;
        Ok(())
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
        let tree = WorkingTree::new();
        if let Some(from) = from {
            self.store().read_commit(&from).map_err(map_cas)?;
            let root = self.store().tree_root_for_ref(&from).map_err(map_cas)?;
            rebuild_working_tree(&root, self.store(), &tree).map_err(map_cas)?;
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
        Ok(Workspace::new(
            self.clone(),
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
        let tree = WorkingTree::new();
        rebuild_working_tree(&root, self.store(), &tree).map_err(map_cas)?;
        Ok(Workspace::new(
            self.clone(),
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
                rebuild_working_tree(&root, self.store(), &workspace.tree).map_err(map_cas)?;
                Ok(Some(target))
            }
            None => {
                workspace.tree.set_base(BTreeMap::new());
                Ok(None)
            }
        }
    }
}

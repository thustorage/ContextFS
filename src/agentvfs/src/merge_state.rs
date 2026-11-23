//! Durable merge plans. The plan body is a CAS `mplan` object; a small
//! `merges/<id>` pointer makes the active plan discoverable by restart and GC.
//! Updating a resolution appends a new body and atomically replaces only the
//! pointer. Commit/abort removes the pointer, making old bodies collectable.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::commit::Commit;
use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash};
use crate::merge::{MergeConflict, MergeKind};
use crate::object_store::ObjectStore;
use crate::tree_serialize::{load_tree_entries, rebuild_working_tree, serialize_working_tree_v2};
use crate::working_tree::{Entry, EntryKind, WorkingTree};

pub const MERGE_PLAN_TAG: &[u8; 5] = b"mplan";
const MERGE_POINTER_MAGIC: &[u8; 8] = b"avmrg001";
const MERGES_DIR: &str = "merges";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum MergePlanStatus {
    Open = 0,
    Ready = 1,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MergePlan {
    pub id: Hash,
    pub target_branch: String,
    pub base: Hash,
    pub ours: Hash,
    pub theirs: Hash,
    pub kind: MergeKind,
    pub tree: Option<Hash>,
    /// The merge commit is named and fsynced before the ref CAS so a retry
    /// after publication cannot mint a different commit id.
    pub prepared_commit: Option<Hash>,
    pub status: MergePlanStatus,
    pub conflicts: Vec<MergeConflict>,
}

#[derive(Clone, Debug)]
pub struct StoredMergePlan {
    pub plan: MergePlan,
    pub object_hash: Hash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MergeResolution {
    Ours,
    Theirs,
    Base,
    Delete,
    Entry(Entry),
}

impl MergePlan {
    pub fn unresolved(&self) -> bool {
        self.conflicts
            .iter()
            .any(|conflict| conflict.resolution.is_none())
    }
}

pub(crate) fn validate_merge_resolution(
    store: &ObjectStore,
    resolution: &MergeResolution,
) -> Result<()> {
    let MergeResolution::Entry(entry) = resolution else {
        return Ok(());
    };
    let mut stack = vec![*entry];
    let mut seen_trees = BTreeSet::new();
    while let Some(entry) = stack.pop() {
        if entry.kind == EntryKind::Deleted {
            continue;
        }
        if let Some(attrs) = entry.attrs {
            crate::attrs::read_attrs_block(store, &attrs)?;
        }
        match entry.kind {
            EntryKind::Blob | EntryKind::Symlink => {
                let view = store.open_blob(&entry.hash)?;
                if let Some(chunks) = view.chunks {
                    for chunk in chunks {
                        store.chunk_len(&chunk)?;
                    }
                }
            }
            EntryKind::Tree if !entry.hash.is_zero() && seen_trees.insert(entry.hash) => {
                let (_, entries) = load_tree_entries(store, &entry.hash)?;
                stack.extend(entries.into_iter().map(|(_, entry)| entry));
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_state(tree: &WorkingTree, path: &[u8], state: Option<Entry>) {
    match state {
        Some(entry) if entry.kind != EntryKind::Deleted => tree.upsert(path, entry),
        _ => tree.remove(path),
    }
}

fn validate_resolution_structure(tree: &WorkingTree) -> Result<()> {
    let mut entries = BTreeMap::new();
    tree.for_each_including_deleted(&mut |path, entry| {
        if entry.kind != EntryKind::Deleted {
            entries.insert(path.to_vec(), *entry);
        }
    });
    for (path, entry) in &entries {
        if entry.kind == EntryKind::Tree {
            continue;
        }
        let mut prefix = path.clone();
        prefix.push(b'/');
        if entries
            .range(prefix.clone()..)
            .take_while(|(candidate, _)| candidate.starts_with(&prefix))
            .next()
            .is_some()
        {
            return Err(CasError::InvalidInput(format!(
                "merge resolution leaves live descendants under non-directory {:?}",
                String::from_utf8_lossy(path)
            )));
        }
    }
    Ok(())
}

fn flatten_custom_tree(
    store: &ObjectStore,
    path: &[u8],
    root: &Hash,
) -> Result<Vec<(Vec<u8>, Entry)>> {
    let mut flattened = Vec::new();
    let mut stack = vec![(*root, path.to_vec())];
    while let Some((hash, prefix)) = stack.pop() {
        let (_, entries) = load_tree_entries(store, &hash)?;
        for (name, entry) in entries {
            let mut child = if prefix == b"/" {
                b"/".to_vec()
            } else {
                let mut child = prefix.clone();
                child.push(b'/');
                child
            };
            child.extend_from_slice(&name);
            if entry.kind == EntryKind::Tree && !entry.hash.is_zero() {
                stack.push((entry.hash, child.clone()));
            }
            flattened.push((child, entry));
        }
    }
    Ok(flattened)
}

fn resolution_state(conflict: &MergeConflict) -> Result<Option<Entry>> {
    let resolution = conflict.resolution.ok_or_else(|| {
        CasError::InvalidInput(format!(
            "merge path {:?} is unresolved",
            String::from_utf8_lossy(&conflict.path)
        ))
    })?;
    Ok(match resolution {
        MergeResolution::Base => conflict.base,
        MergeResolution::Ours => conflict.ours,
        MergeResolution::Theirs => conflict.theirs,
        MergeResolution::Delete => None,
        MergeResolution::Entry(entry) => Some(entry),
    })
}

/// Apply every resolution to all three inputs, making each resolved path
/// identical across base/ours/theirs before the final structural merge pass.
/// Choosing a non-directory or deletion at a conflicted path also removes its
/// uncontested descendants. A custom Entry(Tree) replaces the whole subtree;
/// ours/theirs/base Tree selections keep per-path descendant merging.
/// Independently conflicted descendants must be resolved as deletions rather
/// than silently discarded.
pub fn apply_merge_resolutions(
    store: &ObjectStore,
    base: &WorkingTree,
    ours: &WorkingTree,
    theirs: &WorkingTree,
    conflicts: &[MergeConflict],
) -> Result<()> {
    for conflict in conflicts {
        let state = resolution_state(conflict)?;
        for tree in [base, ours, theirs] {
            apply_state(tree, &conflict.path, state);
        }
    }
    for conflict in conflicts {
        let state = resolution_state(conflict)?;
        let custom_entry = matches!(conflict.resolution, Some(MergeResolution::Entry(_)));
        if !custom_entry && matches!(state, Some(entry) if entry.kind == EntryKind::Tree) {
            continue;
        }
        let mut prefix = conflict.path.clone();
        prefix.push(b'/');
        for descendant in conflicts
            .iter()
            .filter(|candidate| candidate.path.starts_with(&prefix))
        {
            if resolution_state(descendant)?.is_some_and(|entry| entry.kind != EntryKind::Deleted) {
                return Err(CasError::InvalidInput(format!(
                    "merge resolution at {:?} requires descendant {:?} to be deleted",
                    String::from_utf8_lossy(&conflict.path),
                    String::from_utf8_lossy(&descendant.path)
                )));
            }
        }
        let custom_tree = match (conflict.resolution, state) {
            (Some(MergeResolution::Entry(_)), Some(entry))
                if entry.kind == EntryKind::Tree && !entry.hash.is_zero() =>
            {
                Some(flatten_custom_tree(store, &conflict.path, &entry.hash)?)
            }
            _ => None,
        };
        for tree in [base, ours, theirs] {
            let mut descendants = Vec::new();
            tree.for_each_including_deleted(&mut |path, _| {
                if path.starts_with(&prefix) {
                    descendants.push(path.to_vec());
                }
            });
            for path in descendants {
                tree.remove(&path);
            }
            if let Some(entries) = &custom_tree {
                for (path, entry) in entries {
                    apply_state(tree, path, Some(*entry));
                }
            }
            for descendant in conflicts
                .iter()
                .filter(|candidate| candidate.path.starts_with(&prefix))
            {
                apply_state(tree, &descendant.path, resolution_state(descendant)?);
            }
        }
    }
    for tree in [base, ours, theirs] {
        validate_resolution_structure(tree)?;
    }
    Ok(())
}

pub fn load_commit_tree(store: &ObjectStore, hash: &Hash) -> Result<WorkingTree> {
    let commit = store.read_commit(hash)?;
    let tree = WorkingTree::new();
    rebuild_working_tree(&commit.tree, store, &tree)?;
    Ok(tree)
}

pub fn serialize_merge_tree(tree: &WorkingTree, store: &ObjectStore) -> Result<Hash> {
    let mut written = Vec::new();
    serialize_working_tree_v2(tree, store, &mut written, None)
}

/// Give a resolution-adjusted WorkingTree a temporary commit identity for
/// the hash-based merge engine. The commit is unreferenced until the final
/// merge plan publishes it (or a later merge commit names the resulting tree).
pub fn commit_merge_tree(tree: &WorkingTree, store: &ObjectStore) -> Result<Hash> {
    let root = serialize_merge_tree(tree, store)?;
    store.write_commit(&Commit::new(root, Vec::new(), 0))
}

pub fn merge_plan_id(plan: &MergePlan) -> Result<Hash> {
    let body = bincode::serialize(plan).map_err(|e| CasError::InvalidInput(e.to_string()))?;
    Ok(object_hash(MERGE_PLAN_TAG, &body))
}

fn pointer_path(root: &Path, id: &Hash) -> PathBuf {
    root.join(MERGES_DIR).join(hash_to_hex(id))
}

fn read_pointer(root: &Path, id: &Hash) -> Result<Hash> {
    let bytes = std::fs::read(pointer_path(root, id))?;
    if bytes.len() != MERGE_POINTER_MAGIC.len() + 32
        || bytes[..MERGE_POINTER_MAGIC.len()] != MERGE_POINTER_MAGIC[..]
    {
        return Err(CasError::Corrupt(format!(
            "merge pointer {} is malformed",
            hash_to_hex(id)
        )));
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&bytes[MERGE_POINTER_MAGIC.len()..]);
    Ok(Hash(hash))
}

impl ObjectStore {
    pub fn write_merge_plan(&self, plan: &MergePlan) -> Result<StoredMergePlan> {
        let body = bincode::serialize(plan).map_err(|e| CasError::InvalidInput(e.to_string()))?;
        let object_hash = self.write_object(MERGE_PLAN_TAG, &body)?;
        let pending: Vec<Hash> = self.pending_snapshot().into_iter().collect();
        self.fsync_pending(&pending)?;

        let merges = self.root().join(MERGES_DIR);
        std::fs::create_dir_all(&merges)?;
        let target = pointer_path(self.root(), &plan.id);
        let tmp = merges.join(format!(
            ".{}.tmp.{}",
            hash_to_hex(&plan.id),
            std::process::id()
        ));
        let mut bytes = MERGE_POINTER_MAGIC.to_vec();
        bytes.extend_from_slice(&object_hash.0);
        std::fs::write(&tmp, bytes)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)?
            .sync_all()?;
        std::fs::rename(&tmp, &target)?;
        std::fs::File::open(&merges)?.sync_all()?;
        Ok(StoredMergePlan {
            plan: plan.clone(),
            object_hash,
        })
    }

    pub fn read_merge_plan(&self, id: &Hash) -> Result<StoredMergePlan> {
        let object_hash = read_pointer(self.root(), id)?;
        let body = self.read_object(MERGE_PLAN_TAG, &object_hash)?;
        let plan: MergePlan = bincode::deserialize(&body)
            .map_err(|e| CasError::Corrupt(format!("merge plan {}: {e}", hash_to_hex(id))))?;
        if plan.id != *id {
            return Err(CasError::Corrupt(format!(
                "merge pointer {} names a plan with id {}",
                hash_to_hex(id),
                hash_to_hex(&plan.id)
            )));
        }
        Ok(StoredMergePlan { plan, object_hash })
    }

    pub fn delete_merge_plan(&self, id: &Hash) -> Result<bool> {
        let target = pointer_path(self.root(), id);
        match std::fs::remove_file(&target) {
            Ok(()) => {
                std::fs::File::open(self.root().join(MERGES_DIR))?.sync_all()?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub fn list_merge_plans(&self) -> Result<Vec<StoredMergePlan>> {
        let dir = self.root().join(MERGES_DIR);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some(id) = hex_to_hash_strict(name) {
                ids.push(id);
            }
        }
        ids.sort();
        let mut plans = Vec::with_capacity(ids.len());
        for id in ids {
            plans.push(self.read_merge_plan(&id)?);
        }
        Ok(plans)
    }
}

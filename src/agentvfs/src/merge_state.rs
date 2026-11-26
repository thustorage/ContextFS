//! Durable merge plans. The plan body is a CAS `mplan` object; a small
//! `merges/<id>` pointer makes the active plan discoverable by restart and GC.
//! Updating a resolution appends a new body and atomically replaces only the
//! pointer. Commit/abort removes the pointer, making old bodies collectable.
//!
//! # Decision-report extras (P-rename task, compatibility contract)
//!
//! The upgrade work (rename mappings, JSON pointer conflict details, plugin
//! provenance) rides a SEPARATE sidecar file `merges/<id>.extras` — never a
//! field on [`MergePlan`] or [`MergeConflict`], so the bincode layout of
//! both is frozen and plans written by older builds stay readable (a body
//! without extras reads the same; `read_merge_plan_extras` yields `None`).
//! The sidecar is a plain file next to the pointer, deliberately NOT a CAS
//! object: pack compaction never scans or reclaims `merges/`, so active
//! extras survive GC as long as the plan does, and `delete_merge_plan`
//! removes pointer and sidecar together. Extra records only reference
//! hashes reachable from the pinned plan inputs (base/ours/theirs commits,
//! resolved trees); report hashes are identity provenance and stay valid
//! across GC for exactly those objects.
//!
//! Extras body format: `avmrgx01` magic + canonical JSON (a versioned
//! wrapper) — deterministic bytes for a deterministic report, readable
//! without bincode schema coupling.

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

pub fn merge_plan_id_with_options(plan: &MergePlan, options_digest: &Hash) -> Result<Hash> {
    let mut body = bincode::serialize(plan).map_err(|e| CasError::InvalidInput(e.to_string()))?;
    body.extend_from_slice(&options_digest.0);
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
        let removed = match std::fs::remove_file(&target) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        // Retire the pointer first: a crash can leave an orphan extras file,
        // but never an active plan that has silently lost its metadata.
        if let Err(e) = std::fs::remove_file(extras_path(self.root(), id)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
        if removed {
            std::fs::File::open(self.root().join(MERGES_DIR))?.sync_all()?;
        }
        Ok(removed)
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

// ---------------------------------------------------------------------------
// Decision-report extras sidecar (P-rename compatibility contract)
// ---------------------------------------------------------------------------

/// The only supported [`MergePlanExtras`] wire version.
pub const MERGE_EXTRAS_VERSION: u32 = 1;
const MERGE_EXTRAS_MAGIC: &[u8; 8] = b"avmrgx01";

fn extras_path(root: &Path, id: &Hash) -> PathBuf {
    root.join(MERGES_DIR).join(format!("{}.extras", hash_to_hex(id)))
}

/// Versioned extras wrapper for one active merge plan. `plan_id` must
/// match the plan the sidecar sits beside (checked on read, fail-closed).
/// The embedded [`MergeReport`](crate::merge::MergeReport) carries rename
/// identity and candidates, JSON pointer conflict details, plugin identity
/// and input/output hashes — everything a resolution pass or replan needs
/// after a restart, without re-running detection or plugins.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MergePlanExtras {
    pub version: u32,
    pub plan_id: Hash,
    pub report: crate::merge::MergeReport,
    #[serde(default)]
    pub options: Option<crate::merge::MergeOptions>,
}

impl MergePlanExtras {
    pub fn new(plan_id: Hash, report: crate::merge::MergeReport) -> Self {
        MergePlanExtras {
            version: MERGE_EXTRAS_VERSION,
            plan_id,
            report,
            options: None,
        }
    }

    pub fn with_options(
        plan_id: Hash,
        report: crate::merge::MergeReport,
        options: crate::merge::MergeOptions,
    ) -> Self {
        MergePlanExtras {
            version: MERGE_EXTRAS_VERSION,
            plan_id,
            report,
            options: Some(options),
        }
    }

    fn encode(&self) -> Result<Vec<u8>> {
        if self.version != MERGE_EXTRAS_VERSION {
            return Err(CasError::InvalidInput(format!(
                "merge extras version {} unsupported (expected {MERGE_EXTRAS_VERSION})",
                self.version
            )));
        }
        let mut bytes = MERGE_EXTRAS_MAGIC.to_vec();
        bytes.extend_from_slice(
            &serde_json::ser::to_vec(self)
                .map_err(|e| CasError::InvalidInput(e.to_string()))?,
        );
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let body = bytes
            .get(MERGE_EXTRAS_MAGIC.len()..)
            .ok_or_else(|| CasError::Corrupt("merge extras shorter than its magic".into()))?;
        if &bytes[..MERGE_EXTRAS_MAGIC.len()] != MERGE_EXTRAS_MAGIC {
            return Err(CasError::Corrupt("merge extras magic mismatch".into()));
        }
        let extras: MergePlanExtras = serde_json::de::from_slice(body)
            .map_err(|e| CasError::Corrupt(format!("merge extras: {e}")))?;
        if extras.version != MERGE_EXTRAS_VERSION {
            return Err(CasError::Corrupt(format!(
                "merge extras version {} unsupported",
                extras.version
            )));
        }
        if extras.report.version != crate::merge::MERGE_REPORT_VERSION {
            return Err(CasError::Corrupt(format!(
                "merge report version {} unsupported",
                extras.report.version
            )));
        }
        Ok(extras)
    }
}

impl ObjectStore {
    /// Persist the decision-report extras for `id` as the sidecar file
    /// `merges/<id>.extras` (tmp-then-rename, fsynced). Plain file, not a
    /// CAS object, so pack GC never reclaims it while the plan is active.
    pub fn write_merge_plan_extras(
        &self,
        id: &Hash,
        extras: &MergePlanExtras,
    ) -> Result<()> {
        if extras.plan_id != *id {
            return Err(CasError::InvalidInput(format!(
                "merge extras name plan {} but are filed under {}",
                hash_to_hex(&extras.plan_id),
                hash_to_hex(id)
            )));
        }
        let bytes = extras.encode()?;
        let merges = self.root().join(MERGES_DIR);
        std::fs::create_dir_all(&merges)?;
        let target = extras_path(self.root(), id);
        let tmp = merges.join(format!(
            ".{}.extras.tmp.{}",
            hash_to_hex(id),
            std::process::id()
        ));
        std::fs::write(&tmp, &bytes)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)?
            .sync_all()?;
        std::fs::rename(&tmp, &target)?;
        std::fs::File::open(&merges)?.sync_all()?;
        Ok(())
    }

    /// `Ok(None)` when the sidecar is absent (an old plan written before
    /// extras existed reads the same as ever). A plan whose active pointer
    /// is gone also reads `None`: commit/abort retires its extras too.
    /// Corrupt or foreign-versioned bodies fail closed.
    pub fn read_merge_plan_extras(&self, id: &Hash) -> Result<Option<MergePlanExtras>> {
        match read_pointer(self.root(), id) {
            Ok(_) => {}
            Err(CasError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(error) => return Err(error),
        }
        let bytes = match std::fs::read(extras_path(self.root(), id)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let extras = MergePlanExtras::decode(&bytes)?;
        if extras.plan_id != *id {
            return Err(CasError::Corrupt(format!(
                "merge extras file {} holds a report for plan {}",
                hash_to_hex(id),
                hash_to_hex(&extras.plan_id)
            )));
        }
        Ok(Some(extras))
    }
}

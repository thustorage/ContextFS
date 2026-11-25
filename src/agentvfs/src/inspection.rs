//! Read-only repository inspection: live/committed diffs and deterministic
//! DAG log/show. No inspection operation serializes a WorkingTree or writes an
//! object/ref.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use crate::commit::{encode_commit, Commit, COMMIT_TAG};
use crate::error::{CasError, Result};
use crate::hash::{object_hash, Hash};
use crate::object_store::ObjectStore;
use crate::tree_delta::{delta_of, effective, try_overlay_map, DeltaOp};
use crate::working_tree::{Entry, WorkingTree};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSummary {
    pub id: Hash,
    pub commit: Commit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitDetails {
    /// Commit identity for normal commits. For a bare-tree show this is a
    /// deterministic in-memory legacy placeholder; its id is not guaranteed to
    /// name a stored commit, so use the tree hash for subsequent tree lookups.
    pub summary: CommitSummary,
    /// Effective entries in raw-vpath order, including tombstones.
    pub entries: BTreeMap<Vec<u8>, Entry>,
    /// Changes from the first parent, or from an empty tree for a root commit.
    pub diff: Vec<DeltaOp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryStatus {
    pub branch: String,
    /// Raw ref target: a commit id for current histories, or a legacy tree hash.
    pub head: Option<Hash>,
    pub dirty: Vec<DeltaOp>,
}

fn io(error: std::io::Error) -> CasError {
    CasError::Io(error)
}

pub fn committed_diff(store: &ObjectStore, from: &Hash, to: &Hash) -> Result<Vec<DeltaOp>> {
    let from = store.tree_root_for_ref(from)?;
    let to = store.tree_root_for_ref(to)?;
    crate::tree_delta::tree_delta(store, &from, &to).map_err(io)
}

/// Return committed-to-live changes without writing objects or refs. DeltaOp
/// paths are UTF-8; a dirty non-UTF-8 path fails with InvalidData.
pub fn live_diff(store: &ObjectStore, branch: &str, tree: &WorkingTree) -> Result<Vec<DeltaOp>> {
    let committed = match store.read_ref(branch)? {
        Some(target) => effective(store, &store.tree_root_for_ref(&target)?).map_err(io)?,
        None => BTreeMap::new(),
    };
    let live = try_overlay_map(tree)?;
    delta_of(store, &committed, &live, &mut |_| Ok(None)).map_err(io)
}

pub fn status(store: &ObjectStore, branch: &str, tree: &WorkingTree) -> Result<RepositoryStatus> {
    Ok(RepositoryStatus {
        branch: branch.to_string(),
        head: store.read_ref(branch)?,
        dirty: live_diff(store, branch, tree)?,
    })
}

/// Deterministic ancestry walk: newest timestamp first, then ascending hash.
/// Enqueue-time dedup visits every reachable commit exactly once.
pub fn log_walk(
    store: &ObjectStore,
    head: Option<Hash>,
    limit: usize,
) -> Result<Vec<CommitSummary>> {
    let mut out = Vec::new();
    let Some(head) = head else {
        return Ok(out);
    };
    let first = store.read_commit(&head)?;
    let mut frontier = BTreeSet::new();
    let mut seen = BTreeSet::new();
    frontier.insert((Reverse(first.timestamp_ns), head));
    seen.insert(head);
    while let Some((_, hash)) = frontier.pop_first() {
        if out.len() == limit {
            break;
        }
        let commit = store.read_commit(&hash)?;
        for parent in &commit.parents {
            if seen.insert(*parent) {
                let parent_commit = store.read_commit(parent)?;
                frontier.insert((Reverse(parent_commit.timestamp_ns), *parent));
            }
        }
        out.push(CommitSummary { id: hash, commit });
    }
    Ok(out)
}

pub fn show(store: &ObjectStore, target: &Hash) -> Result<CommitDetails> {
    if store.object_tag(target)?.as_slice() == b"tree" {
        let mut commit = Commit::new(*target, Vec::new(), 0);
        commit.label = "legacy tree root".into();
        let id = object_hash(COMMIT_TAG, &encode_commit(&commit)?);
        let entries = effective(store, target).map_err(io)?;
        let diff = delta_of(store, &BTreeMap::new(), &entries, &mut |_| Ok(None)).map_err(io)?;
        return Ok(CommitDetails {
            summary: CommitSummary { id, commit },
            entries,
            diff,
        });
    }
    let commit = store.read_commit(target)?;
    let entries = effective(store, &commit.tree).map_err(io)?;
    let before = match commit.parents.first() {
        Some(parent) => {
            let parent = store.read_commit(parent)?;
            effective(store, &parent.tree).map_err(io)?
        }
        None => BTreeMap::new(),
    };
    let diff = delta_of(store, &before, &entries, &mut |_| Ok(None)).map_err(io)?;
    Ok(CommitDetails {
        summary: CommitSummary {
            id: *target,
            commit,
        },
        entries,
        diff,
    })
}

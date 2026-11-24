//! Retention refs: an equivalent of reflog roots for moved/deleted refs.
//! Retention is created before the corresponding ref mutation, so every crash
//! either loses no history or leaves an extra, harmless retention root.

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, Hash};
use crate::object_store::ObjectStore;

pub const HISTORY_PREFIX: &str = "history/";

pub fn is_history_ref(name: &str) -> bool {
    name.starts_with(HISTORY_PREFIX)
}

fn branch_prefix(branch: &str) -> String {
    let branch = blake3::hash(branch.as_bytes());
    format!("{HISTORY_PREFIX}{}/", &branch.to_hex().as_str()[..32])
}

pub fn retention_ref(branch: &str, head: &Hash) -> String {
    format!("{}{}", branch_prefix(branch), hash_to_hex(head))
}

pub fn list_history_refs(store: &ObjectStore, branch: &str) -> Result<Vec<(String, Hash)>> {
    let prefix = branch_prefix(branch);
    let mut refs: Vec<_> = store
        .list_refs()?
        .into_iter()
        .filter(|(name, _)| name.starts_with(&prefix))
        .collect();
    refs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(refs)
}

pub fn forget_branch_history(store: &ObjectStore, branch: &str) -> Result<usize> {
    let refs = list_history_refs(store, branch)?;
    let mut removed = 0;
    for (name, _) in refs {
        if store.delete_ref(&name)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Preserve `expected_old` with an idempotent retention ref. The target may be
/// a commit or a legacy tree root. The caller runs this before its own
/// CAS/delete; no history object is written on a no-op.
pub fn retain_ref_history(
    store: &ObjectStore,
    branch: &str,
    expected_old: Option<Hash>,
) -> Result<()> {
    let Some(head) = expected_old else {
        return Ok(());
    };
    let name = retention_ref(branch, &head);
    match store.read_ref(&name)? {
        Some(current) if current == head => return Ok(()),
        Some(current) => {
            return Err(CasError::Corrupt(format!(
                "retention ref '{name}' points to {current}, expected {head}"
            )));
        }
        None => {}
    }
    if store.compare_and_swap_ref(&name, None, &head)? {
        return Ok(());
    }
    if store.read_ref(&name)? == Some(head) {
        return Ok(());
    }
    Err(CasError::InvalidInput(format!(
        "retention ref '{name}' changed during creation"
    )))
}

/// Explicitly forget one retained head. No retention root is removed implicitly.
pub fn forget_ref_history(store: &ObjectStore, branch: &str, head: &Hash) -> Result<bool> {
    store.delete_ref(&retention_ref(branch, head))
}

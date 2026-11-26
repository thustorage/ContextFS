//! Durable linear-rebase progress. The original branch does not move until
//! every commit has replayed and the final expected-old CAS succeeds.

use std::path::{Path, PathBuf};

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash, ZERO_HASH};
use crate::merge_state::MergePlan;
use crate::object_store::ObjectStore;

pub const REBASE_PLAN_TAG: &[u8; 5] = b"rbase";
const REBASE_POINTER_MAGIC: &[u8; 8] = b"avrb0001";
const REBASES_DIR: &str = "rebases";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RebasePlan {
    pub id: Hash,
    pub merge: MergePlan,
    pub branch: String,
    pub original_head: Hash,
    pub onto: Hash,
    pub remaining: Vec<Hash>,
    pub replayed: usize,
    pub total: usize,
    pub prepared_commit: Option<Hash>,
}

#[derive(Clone, Debug)]
pub struct StoredRebasePlan {
    pub plan: RebasePlan,
    pub object_hash: Hash,
}

impl RebasePlan {
    pub fn unresolved(&self) -> bool {
        self.merge.unresolved()
    }
}

pub fn rebase_plan_id(plan: &RebasePlan) -> Result<Hash> {
    let mut canonical = plan.clone();
    canonical.id = ZERO_HASH;
    canonical.merge.id = ZERO_HASH;
    canonical.prepared_commit = None;
    let body = bincode::serialize(&canonical).map_err(|error| CasError::InvalidInput(error.to_string()))?;
    Ok(object_hash(REBASE_PLAN_TAG, &body))
}

fn pointer_path(root: &Path, id: &Hash) -> PathBuf {
    root.join(REBASES_DIR).join(hash_to_hex(id))
}

fn read_pointer(root: &Path, id: &Hash) -> Result<Hash> {
    let bytes = std::fs::read(pointer_path(root, id))?;
    if bytes.len() != REBASE_POINTER_MAGIC.len() + 32
        || bytes[..REBASE_POINTER_MAGIC.len()] != REBASE_POINTER_MAGIC[..]
    {
        return Err(CasError::Corrupt(format!(
            "rebase pointer {} is malformed",
            hash_to_hex(id)
        )));
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&bytes[REBASE_POINTER_MAGIC.len()..]);
    Ok(Hash(hash))
}

impl ObjectStore {
    pub fn write_rebase_plan(&self, plan: &RebasePlan) -> Result<StoredRebasePlan> {
        if plan.id != plan.merge.id || plan.branch != plan.merge.target_branch {
            return Err(CasError::InvalidInput(
                "rebase plan identity does not match its merge step".into(),
            ));
        }
        let body = bincode::serialize(plan).map_err(|error| CasError::InvalidInput(error.to_string()))?;
        let object_hash = self.write_object(REBASE_PLAN_TAG, &body)?;
        let pending: Vec<Hash> = self.pending_snapshot().into_iter().collect();
        self.fsync_pending(&pending)?;

        let rebases = self.root().join(REBASES_DIR);
        std::fs::create_dir_all(&rebases)?;
        let target = pointer_path(self.root(), &plan.id);
        let tmp = rebases.join(format!(".{}.tmp.{}", hash_to_hex(&plan.id), std::process::id()));
        let mut bytes = REBASE_POINTER_MAGIC.to_vec();
        bytes.extend_from_slice(&object_hash.0);
        std::fs::write(&tmp, bytes)?;
        std::fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
        std::fs::rename(&tmp, &target)?;
        std::fs::File::open(&rebases)?.sync_all()?;
        Ok(StoredRebasePlan {
            plan: plan.clone(),
            object_hash,
        })
    }

    pub fn read_rebase_plan(&self, id: &Hash) -> Result<StoredRebasePlan> {
        let object_hash = read_pointer(self.root(), id)?;
        let body = self.read_object(REBASE_PLAN_TAG, &object_hash)?;
        let plan: RebasePlan = bincode::deserialize(&body)
            .map_err(|error| CasError::Corrupt(format!("rebase plan {}: {error}", hash_to_hex(id))))?;
        if plan.id != *id || plan.merge.id != *id || plan.branch != plan.merge.target_branch {
            return Err(CasError::Corrupt(format!(
                "rebase pointer {} names an inconsistent plan",
                hash_to_hex(id)
            )));
        }
        Ok(StoredRebasePlan { plan, object_hash })
    }

    pub fn delete_rebase_plan(&self, id: &Hash) -> Result<bool> {
        let target = pointer_path(self.root(), id);
        match std::fs::remove_file(&target) {
            Ok(()) => {
                std::fs::File::open(self.root().join(REBASES_DIR))?.sync_all()?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn list_rebase_plans(&self) -> Result<Vec<StoredRebasePlan>> {
        let dir = self.root().join(REBASES_DIR);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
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
            plans.push(self.read_rebase_plan(&id)?);
        }
        Ok(plans)
    }

}

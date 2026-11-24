use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::object_store::ObjectStore;

pub const REMOTE_PREFIX: &str = "remotes/";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteRef {
    pub name: String,
    pub head: Hash,
}

pub fn validate_remote_ref(name: &str) -> Result<()> {
    if !name.starts_with(REMOTE_PREFIX) || name.len() == REMOTE_PREFIX.len() {
        return Err(CasError::InvalidInput(format!(
            "remote ref '{name}' must start with 'remotes/' and name a ref"
        )));
    }
    Ok(())
}

pub fn list_remote_refs(store: &ObjectStore, prefix: Option<&str>) -> Result<Vec<RemoteRef>> {
    if let Some(prefix) = prefix {
        if !prefix.starts_with(REMOTE_PREFIX) {
            return Err(CasError::InvalidInput(format!(
                "remote ref prefix '{prefix}' must start with 'remotes/'"
            )));
        }
    }
    Ok(store
        .list_refs()?
        .into_iter()
        .filter(|(name, _)| {
            name.starts_with(REMOTE_PREFIX) && prefix.is_none_or(|prefix| name.starts_with(prefix))
        })
        .map(|(name, head)| RemoteRef { name, head })
        .collect())
}

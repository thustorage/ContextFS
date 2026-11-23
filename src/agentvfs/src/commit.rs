//! Versioned filesystem commits. A commit names one tree and its ancestry;
//! optional links connect semantic agent state and sandbox runtime snapshots
//! without making either a requirement for a filesystem-only commit.

use crate::error::{CasError, Result};
use crate::hash::Hash;

pub const COMMIT_TAG: &[u8; 6] = b"commit";
const COMMIT_MAGIC: &[u8; 4] = b"AVC1";
const FLAG_AGENT_STATE: u32 = 1 << 0;
const FLAG_RUNTIME_SNAPSHOT: u32 = 1 << 1;
const KNOWN_FLAGS: u32 = FLAG_AGENT_STATE | FLAG_RUNTIME_SNAPSHOT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub tree: Hash,
    pub parents: Vec<Hash>,
    pub session_id: u64,
    pub timestamp_ns: u64,
    pub label: String,
    pub policy_version: u32,
    pub agent_id: String,
    pub task_id: String,
    pub agent_state_ref: Option<Hash>,
    pub runtime_snapshot_ref: Option<Hash>,
}

impl Commit {
    pub fn new(tree: Hash, parents: Vec<Hash>, timestamp_ns: u64) -> Self {
        Self {
            tree,
            parents,
            session_id: 0,
            timestamp_ns,
            label: String::new(),
            policy_version: 0,
            agent_id: String::new(),
            task_id: String::new(),
            agent_state_ref: None,
            runtime_snapshot_ref: None,
        }
    }
}

fn put_u32(out: &mut Vec<u8>, value: usize, field: &str) -> Result<()> {
    let value = u32::try_from(value)
        .map_err(|_| CasError::InvalidInput(format!("commit {field} exceeds u32")))?;
    out.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_string(out: &mut Vec<u8>, value: &str, field: &str) -> Result<()> {
    put_u32(out, value.len(), field)?;
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

pub fn encode_commit(commit: &Commit) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(COMMIT_MAGIC);
    out.extend_from_slice(&commit.tree.0);
    put_u32(&mut out, commit.parents.len(), "parent count")?;
    for parent in &commit.parents {
        out.extend_from_slice(&parent.0);
    }
    out.extend_from_slice(&commit.session_id.to_le_bytes());
    out.extend_from_slice(&commit.timestamp_ns.to_le_bytes());
    out.extend_from_slice(&commit.policy_version.to_le_bytes());
    put_string(&mut out, &commit.label, "label")?;
    put_string(&mut out, &commit.agent_id, "agent_id")?;
    put_string(&mut out, &commit.task_id, "task_id")?;

    let mut flags = 0;
    if commit.agent_state_ref.is_some() {
        flags |= FLAG_AGENT_STATE;
    }
    if commit.runtime_snapshot_ref.is_some() {
        flags |= FLAG_RUNTIME_SNAPSHOT;
    }
    out.extend_from_slice(&flags.to_le_bytes());
    if let Some(hash) = commit.agent_state_ref {
        out.extend_from_slice(&hash.0);
    }
    if let Some(hash) = commit.runtime_snapshot_ref {
        out.extend_from_slice(&hash.0);
    }
    Ok(out)
}

struct Decoder<'a> {
    body: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| CasError::Corrupt("commit length overflow".into()))?;
        if end > self.body.len() {
            return Err(CasError::Corrupt("truncated commit".into()));
        }
        let out = &self.body[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(
            |_| CasError::Corrupt("invalid u32 in commit".into()),
        )?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(
            |_| CasError::Corrupt("invalid u64 in commit".into()),
        )?))
    }

    fn hash(&mut self) -> Result<Hash> {
        let mut hash = [0u8; 32];
        hash.copy_from_slice(self.take(32)?);
        Ok(Hash(hash))
    }

    fn string(&mut self, field: &str) -> Result<String> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| CasError::Corrupt(format!("commit {field} is not UTF-8")))
    }

    fn remaining(&self) -> usize {
        self.body.len().saturating_sub(self.pos)
    }
}

pub fn decode_commit(body: &[u8]) -> Result<Commit> {
    let mut decoder = Decoder { body, pos: 0 };
    if decoder.take(4)? != COMMIT_MAGIC {
        return Err(CasError::Corrupt("unsupported commit version".into()));
    }
    let tree = decoder.hash()?;
    let parent_count = decoder.u32()? as usize;
    if parent_count > decoder.remaining() / 32 {
        return Err(CasError::Corrupt("commit parent count exceeds body".into()));
    }
    let mut parents = Vec::with_capacity(parent_count);
    for _ in 0..parent_count {
        parents.push(decoder.hash()?);
    }
    let session_id = decoder.u64()?;
    let timestamp_ns = decoder.u64()?;
    let policy_version = decoder.u32()?;
    let label = decoder.string("label")?;
    let agent_id = decoder.string("agent_id")?;
    let task_id = decoder.string("task_id")?;
    let flags = decoder.u32()?;
    if flags & !KNOWN_FLAGS != 0 {
        return Err(CasError::Corrupt(format!(
            "commit carries unknown flags {flags:#x}"
        )));
    }
    let agent_state_ref = if flags & FLAG_AGENT_STATE != 0 {
        Some(decoder.hash()?)
    } else {
        None
    };
    let runtime_snapshot_ref = if flags & FLAG_RUNTIME_SNAPSHOT != 0 {
        Some(decoder.hash()?)
    } else {
        None
    };
    if decoder.remaining() != 0 {
        return Err(CasError::Corrupt("trailing bytes in commit".into()));
    }
    Ok(Commit {
        tree,
        parents,
        session_id,
        timestamp_ns,
        label,
        policy_version,
        agent_id,
        task_id,
        agent_state_ref,
        runtime_snapshot_ref,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(tag: u8) -> Hash {
        Hash([tag; 32])
    }

    fn full_commit() -> Commit {
        Commit {
            tree: h(1),
            parents: vec![h(2), h(3)],
            session_id: 4,
            timestamp_ns: 5,
            label: "merge candidate".into(),
            policy_version: 6,
            agent_id: "agent-a".into(),
            task_id: "task-b".into(),
            agent_state_ref: Some(h(7)),
            runtime_snapshot_ref: Some(h(8)),
        }
    }

    #[test]
    fn roundtrip_with_ancestry_and_optional_links() {
        let commit = full_commit();
        let body = encode_commit(&commit).unwrap();
        assert_eq!(decode_commit(&body).unwrap(), commit);
        assert_eq!(
            body.len(),
            4 + 32 + 4 + 64 + 8 + 8 + 4 + 4 + 15 + 4 + 7 + 4 + 6 + 4 + 64
        );
    }

    #[test]
    fn minimal_commit_roundtrip() {
        let commit = Commit::new(h(9), Vec::new(), 10);
        let body = encode_commit(&commit).unwrap();
        assert_eq!(decode_commit(&body).unwrap(), commit);
    }

    #[test]
    fn malformed_inputs_fail_closed() {
        let body = encode_commit(&full_commit()).unwrap();
        assert!(decode_commit(&body[..3]).is_err());
        let mut bad_magic = body.clone();
        bad_magic[0] = b'X';
        assert!(decode_commit(&bad_magic).is_err());
        let mut trailing = body.clone();
        trailing.push(0);
        assert!(decode_commit(&trailing).is_err());

        let mut bad_count = body.clone();
        bad_count[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_commit(&bad_count).is_err());

        let mut unknown_flags = Commit::new(h(1), Vec::new(), 0);
        unknown_flags.agent_state_ref = Some(h(2));
        let mut unknown_flags = encode_commit(&unknown_flags).unwrap();
        let flags_pos = unknown_flags.len() - 36;
        unknown_flags[flags_pos..flags_pos + 4].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        assert!(decode_commit(&unknown_flags).is_err());
    }

    #[test]
    fn non_utf8_metadata_is_rejected() {
        let mut body = encode_commit(&full_commit()).unwrap();
        let label_pos = 4 + 32 + 4 + 64 + 8 + 8 + 4 + 4;
        body[label_pos] = 0xff;
        assert!(decode_commit(&body).is_err());
    }
}

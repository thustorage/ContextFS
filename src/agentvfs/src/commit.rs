//! Versioned filesystem commits. A commit names one tree and its ancestry;
//! optional links connect semantic agent state and sandbox runtime snapshots
//! without making either a requirement for a filesystem-only commit. AVC3 can
//! additionally carry bounded inline edit operations for verified merging.

use crate::error::{CasError, Result};
use crate::hash::Hash;

pub const COMMIT_TAG: &[u8; 6] = b"commit";
const COMMIT_MAGIC: &[u8; 4] = b"AVC1";
/// AVC2 = AVC1 plus optional structured `turn_id`/`tool_call_id` fields.
/// AVC3 additionally carries bounded, inline atomic edit operations.
/// Old readers reject either new magic outright, so upgrades are loud.
const COMMIT_MAGIC_V2: &[u8; 4] = b"AVC2";
const COMMIT_MAGIC_V3: &[u8; 4] = b"AVC3";
pub const MAX_EDIT_OPS: usize = 64;
pub const MAX_EDIT_REPLACEMENT_BYTES: usize = 256 * 1024;
pub const MAX_EDIT_TOTAL_BYTES: usize = 512 * 1024;
const FLAG_AGENT_STATE: u32 = 1 << 0;
const FLAG_RUNTIME_SNAPSHOT: u32 = 1 << 1;
const FLAG_TURN_ID: u32 = 1 << 2;
const FLAG_TOOL_CALL_ID: u32 = 1 << 3;
const KNOWN_FLAGS: u32 = FLAG_AGENT_STATE | FLAG_RUNTIME_SNAPSHOT;
const KNOWN_FLAGS_V2: u32 = KNOWN_FLAGS | FLAG_TURN_ID | FLAG_TOOL_CALL_ID;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditOp {
    pub path: Vec<u8>,
    pub start: u64,
    pub end: u64,
    pub replacement: Vec<u8>,
}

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
    /// Structured p139 turn/tool-call provenance. `None` fields keep the
    /// AVC1 encoding byte-identical (and the commit hash stable); any
    /// present field switches the encoding to AVC2.
    pub turn_id: Option<u64>,
    pub tool_call_id: Option<String>,
    /// Original-file byte-range replacements recorded at the editing boundary.
    /// Presence selects AVC3; absence preserves AVC1/AVC2 encoding.
    pub edit_ops: Vec<EditOp>,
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
            turn_id: None,
            tool_call_id: None,
            edit_ops: Vec::new(),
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
    put_bytes(out, value.as_bytes(), field)
}

fn put_bytes(out: &mut Vec<u8>, value: &[u8], field: &str) -> Result<()> {
    put_u32(out, value.len(), field)?;
    out.extend_from_slice(value);
    Ok(())
}

fn validate_edit_ops(ops: &[EditOp]) -> Result<()> {
    if ops.len() > MAX_EDIT_OPS {
        return Err(CasError::InvalidInput(format!(
            "edit operation count {} exceeds {MAX_EDIT_OPS}",
            ops.len()
        )));
    }
    let mut total = 0usize;
    for op in ops {
        crate::working_tree::validate_vpath(&op.path)
            .map_err(|error| CasError::InvalidInput(error.to_string()))?;
        if op.start > op.end {
            return Err(CasError::InvalidInput(
                "edit operation start exceeds end".into(),
            ));
        }
        if op.replacement.len() > MAX_EDIT_REPLACEMENT_BYTES {
            return Err(CasError::InvalidInput(format!(
                "edit replacement exceeds {MAX_EDIT_REPLACEMENT_BYTES} bytes"
            )));
        }
        total = total
            .checked_add(op.replacement.len())
            .ok_or_else(|| CasError::InvalidInput("edit replacement length overflow".into()))?;
    }
    if total > MAX_EDIT_TOTAL_BYTES {
        return Err(CasError::InvalidInput(format!(
            "edit replacements exceed {MAX_EDIT_TOTAL_BYTES} bytes"
        )));
    }
    Ok(())
}

pub fn encode_commit(commit: &Commit) -> Result<Vec<u8>> {
    validate_edit_ops(&commit.edit_ops)?;
    let structured = commit.turn_id.is_some() || commit.tool_call_id.is_some();
    let has_edit_ops = !commit.edit_ops.is_empty();
    let mut out = Vec::new();
    out.extend_from_slice(if has_edit_ops {
        COMMIT_MAGIC_V3
    } else if structured {
        COMMIT_MAGIC_V2
    } else {
        COMMIT_MAGIC
    });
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
    if structured {
        if commit.turn_id.is_some() {
            flags |= FLAG_TURN_ID;
        }
        if commit.tool_call_id.is_some() {
            flags |= FLAG_TOOL_CALL_ID;
        }
    }
    out.extend_from_slice(&flags.to_le_bytes());
    if let Some(hash) = commit.agent_state_ref {
        out.extend_from_slice(&hash.0);
    }
    if let Some(hash) = commit.runtime_snapshot_ref {
        out.extend_from_slice(&hash.0);
    }
    if let Some(turn_id) = commit.turn_id {
        out.extend_from_slice(&turn_id.to_le_bytes());
    }
    if let Some(tool_call_id) = &commit.tool_call_id {
        put_string(&mut out, tool_call_id, "tool_call_id")?;
    }
    if has_edit_ops {
        put_u32(&mut out, commit.edit_ops.len(), "edit operation count")?;
        for op in &commit.edit_ops {
            out.extend_from_slice(&op.start.to_le_bytes());
            out.extend_from_slice(&op.end.to_le_bytes());
            put_bytes(&mut out, &op.path, "edit path")?;
            put_bytes(&mut out, &op.replacement, "edit replacement")?;
        }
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
        String::from_utf8(self.bytes(field)?.to_vec())
            .map_err(|_| CasError::Corrupt(format!("commit {field} is not UTF-8")))
    }

    fn bytes(&mut self, field: &str) -> Result<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len).map_err(|error| match error {
            CasError::Corrupt(message) => CasError::Corrupt(format!("commit {field}: {message}")),
            other => other,
        })
    }

    fn remaining(&self) -> usize {
        self.body.len().saturating_sub(self.pos)
    }
}

/// Best-effort recovery of the structured turn/tool fields from the AVC1
/// provenance convention: the label — or, after a merge/revert label prefix,
/// its last `; `-separated segment — reads `turn=N tool_call=X` and
/// `session_id` carries the same turn. Partial or inconsistent evidence
/// yields `None`s: the derivation never guesses.
pub(crate) fn derive_turn_tool(session_id: u64, label: &str) -> (Option<u64>, Option<String>) {
    let segment = if parse_turn_label(label).is_some() {
        label
    } else if let Some((_, tail)) = label.rsplit_once("; ") {
        tail
    } else {
        return (None, None);
    };
    let Some((turn, tool_call_id)) = parse_turn_label(segment) else {
        return (None, None);
    };
    if turn != session_id {
        return (None, None);
    }
    (Some(turn), Some(tool_call_id.to_owned()))
}

/// Strictly parse one `turn=N tool_call=X` segment: unsigned decimal turn,
/// then a literal separator, then the tool-call id verbatim (it may be empty
/// or itself contain spaces).
fn parse_turn_label(segment: &str) -> Option<(u64, &str)> {
    let rest = segment.strip_prefix("turn=")?;
    let (turn, tool_call_id) = rest.split_once(" tool_call=")?;
    if turn.is_empty() || !turn.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let turn = turn.parse::<u64>().ok()?;
    Some((turn, tool_call_id))
}

pub fn decode_commit(body: &[u8]) -> Result<Commit> {
    let mut decoder = Decoder { body, pos: 0 };
    let magic = decoder.take(4)?;
    let (structured, has_edit_ops) = if magic == COMMIT_MAGIC {
        (false, false)
    } else if magic == COMMIT_MAGIC_V2 {
        (true, false)
    } else if magic == COMMIT_MAGIC_V3 {
        (true, true)
    } else {
        return Err(CasError::Corrupt("unsupported commit version".into()));
    };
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
    let known_flags = if structured {
        KNOWN_FLAGS_V2
    } else {
        KNOWN_FLAGS
    };
    if flags & !known_flags != 0 {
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
    let (turn_id, tool_call_id) = if structured {
        let turn_id = if flags & FLAG_TURN_ID != 0 {
            Some(decoder.u64()?)
        } else {
            None
        };
        let tool_call_id = if flags & FLAG_TOOL_CALL_ID != 0 {
            Some(decoder.string("tool_call_id")?)
        } else {
            None
        };
        (turn_id, tool_call_id)
    } else {
        // AVC1 carried no structured fields; promote the p135 encoded
        // provenance when the session_id/label pair reads cleanly.
        derive_turn_tool(session_id, &label)
    };
    let edit_ops = if has_edit_ops {
        let count = decoder.u32()? as usize;
        if count == 0 || count > MAX_EDIT_OPS {
            return Err(CasError::Corrupt(format!(
                "invalid edit operation count {count}"
            )));
        }
        let mut ops = Vec::with_capacity(count);
        for _ in 0..count {
            let start = decoder.u64()?;
            let end = decoder.u64()?;
            let path = decoder.bytes("edit path")?.to_vec();
            let replacement = decoder.bytes("edit replacement")?.to_vec();
            ops.push(EditOp {
                path,
                start,
                end,
                replacement,
            });
        }
        validate_edit_ops(&ops)
            .map_err(|error| CasError::Corrupt(format!("invalid AVC3 edit operations: {error}")))?;
        ops
    } else {
        Vec::new()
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
        turn_id,
        tool_call_id,
        edit_ops,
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
            turn_id: None,
            tool_call_id: None,
            edit_ops: Vec::new(),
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

    fn structured_commit() -> Commit {
        Commit {
            turn_id: Some(7),
            tool_call_id: Some("call-42".into()),
            ..full_commit()
        }
    }

    #[test]
    fn structured_fields_encode_avc2_and_roundtrip() {
        let commit = structured_commit();
        let body = encode_commit(&commit).unwrap();
        assert_eq!(&body[..4], b"AVC2");
        assert_eq!(decode_commit(&body).unwrap(), commit);
        // AVC1 shape plus the u64 turn and the length-prefixed tool-call id.
        assert_eq!(
            body.len(),
            encode_commit(&full_commit()).unwrap().len() + 8 + 4 + "call-42".len()
        );

        for partial in [Some(7u64), None] {
            let mut commit = full_commit();
            commit.turn_id = partial;
            commit.tool_call_id = Some("m-1".into());
            let body = encode_commit(&commit).unwrap();
            assert_eq!(&body[..4], b"AVC2");
            assert_eq!(decode_commit(&body).unwrap(), commit);
        }
        let mut only_turn = full_commit();
        only_turn.turn_id = Some(3);
        let body = encode_commit(&only_turn).unwrap();
        assert_eq!(&body[..4], b"AVC2");
        assert_eq!(decode_commit(&body).unwrap(), only_turn);
    }

    #[test]
    fn avc2_rejects_unknown_flags_truncation_and_trailing_bytes() {
        let body = encode_commit(&structured_commit()).unwrap();
        // flags(4) + state hash(32) + runtime hash(32) + turn(8)
        //      + tool length(4) + tool bytes(7)
        let flags_pos = body.len() - (4 + 32 + 32 + 8 + 4 + "call-42".len());

        let mut unknown_flags = body.clone();
        unknown_flags[flags_pos..flags_pos + 4].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        assert!(decode_commit(&unknown_flags).is_err());

        let mut trailing = body.clone();
        trailing.push(0);
        assert!(decode_commit(&trailing).is_err());

        assert!(decode_commit(&body[..body.len() - 1]).is_err());
        assert!(decode_commit(&body[..flags_pos + 4 + 4]).is_err());

        let mut non_utf8 = body.clone();
        let last = non_utf8.len() - 1;
        non_utf8[last] = 0xff;
        assert!(decode_commit(&non_utf8).is_err());

        // AVC1 readers fail closed on AVC2 content: under the AVC1 magic the
        // new flag bits are unknown, and with them cleared the structured
        // bytes become trailing garbage.
        let mut disguised = body.clone();
        disguised[..4].copy_from_slice(b"AVC1");
        assert!(decode_commit(&disguised).is_err());
        let mut disguised_plain = body.clone();
        disguised_plain[..4].copy_from_slice(b"AVC1");
        disguised_plain[flags_pos..flags_pos + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            decode_commit(&disguised_plain),
            Err(CasError::Corrupt(message)) if message.contains("trailing")
        ));
    }

    #[test]
    fn avc3_edit_operations_roundtrip_and_fail_closed() {
        let mut commit = structured_commit();
        commit.edit_ops = vec![EditOp {
            path: b"/raw/\xff".to_vec(),
            start: 12,
            end: 34,
            replacement: vec![0, 0xff, 42],
        }];
        let body = encode_commit(&commit).unwrap();
        assert_eq!(&body[..4], b"AVC3");
        assert_eq!(decode_commit(&body).unwrap(), commit);
        assert_eq!(
            body.len(),
            encode_commit(&structured_commit()).unwrap().len() + 4 + 16 + 4 + 6 + 4 + 3
        );
        assert!(decode_commit(&body[..body.len() - 1]).is_err());
        let mut trailing = body.clone();
        trailing.push(0);
        assert!(decode_commit(&trailing).is_err());

        let mut invalid = commit.clone();
        invalid.edit_ops[0].start = 35;
        assert!(encode_commit(&invalid).is_err());
        invalid = commit;
        invalid.edit_ops[0].replacement = vec![0; MAX_EDIT_REPLACEMENT_BYTES + 1];
        assert!(encode_commit(&invalid).is_err());
    }

    #[test]
    fn avc1_decode_promotes_p135_provenance_to_structured_fields() {
        let mut commit = Commit::new(h(1), Vec::new(), 0);
        commit.session_id = 7;
        commit.label = "turn=7 tool_call=call-42".into();
        let body = encode_commit(&commit).unwrap();
        assert_eq!(&body[..4], b"AVC1");
        let decoded = decode_commit(&body).unwrap();
        assert_eq!(decoded.turn_id, Some(7));
        assert_eq!(decoded.tool_call_id.as_deref(), Some("call-42"));

        // Re-encoding the promoted view upgrades to AVC2 losslessly.
        let upgraded = encode_commit(&decoded).unwrap();
        assert_eq!(&upgraded[..4], b"AVC2");
        assert_eq!(decode_commit(&upgraded).unwrap(), decoded);

        // Merge/revert label prefixes keep the encoded segment last.
        let mut merged = Commit::new(h(1), vec![h(2), h(3)], 0);
        merged.session_id = 9;
        merged.label = format!(
            "merge {} into main; turn=9 tool_call=m-1",
            crate::hash::hash_to_hex(&h(4))
        );
        let decoded = decode_commit(&encode_commit(&merged).unwrap()).unwrap();
        assert_eq!(decoded.turn_id, Some(9));
        assert_eq!(decoded.tool_call_id.as_deref(), Some("m-1"));
    }

    #[test]
    fn avc1_derivation_refuses_inconsistent_provenance() {
        let refuses = |session_id: u64, label: &str| {
            let mut commit = Commit::new(h(1), Vec::new(), 0);
            commit.session_id = session_id;
            commit.label = label.into();
            let decoded = decode_commit(&encode_commit(&commit).unwrap()).unwrap();
            assert_eq!(decoded.turn_id, None, "label {label:?}");
            assert_eq!(decoded.tool_call_id, None, "label {label:?}");
        };
        // Turn in the label but session_id disagrees.
        refuses(9, "turn=7 tool_call=call-42");
        // session_id alone proves nothing: it doubles as a plain session.
        refuses(7, "checkpoint");
        // Turn digits overflow u64.
        refuses(0, "turn=99999999999999999999 tool_call=call");
        // Signed or non-decimal turns are not the p135 encoding.
        refuses(7, "turn=+7 tool_call=call");
        // Merge label whose trailing segment carries no provenance.
        refuses(7, "merge abc into main; checkpoint");
        // Missing separator between the two fields.
        refuses(7, "turn=7tool_call=call");
        // Labels with no separators at all.
        refuses(0, "");
    }
}

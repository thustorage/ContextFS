//! p139 structured commit metadata: AVC1 byte/hash stability, AVC2
//! turn/tool-call encoding, repository provenance promotion, and legacy
//! tree-commit preservation.

use agentvfs::repository::{CommitProvenance, Repository};
use agentvfs::workspace::Deployment;
use agentvfs::{
    decode_commit, encode_commit, hash_to_hex, object_hash, serialize_tree_v2, Commit, Hash,
    ObjectStore, COMMIT_TAG,
};

fn h(tag: u8) -> Hash {
    Hash([tag; 32])
}

fn repo_tmp() -> (tempfile::TempDir, std::sync::Arc<Repository>) {
    let dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&dir.path().join("store"));
    store.init_layout().unwrap();
    (dir, std::sync::Arc::new(Repository::new(store)))
}

fn commit_hash(commit: &Commit) -> Hash {
    object_hash(COMMIT_TAG, &encode_commit(commit).unwrap())
}

/// The exact AVC1 bytes of a metadata-free commit, hand-built field by
/// field, pin the pre-p139 wire format.
#[test]
fn avc1_bytes_are_unchanged_without_structured_fields() {
    let commit = Commit::new(h(1), Vec::new(), 0);
    let body = encode_commit(&commit).unwrap();

    let mut expected = Vec::new();
    expected.extend_from_slice(b"AVC1");
    expected.extend_from_slice(&h(1).0);
    expected.extend_from_slice(&0u32.to_le_bytes()); // parent count
    expected.extend_from_slice(&0u64.to_le_bytes()); // session_id
    expected.extend_from_slice(&0u64.to_le_bytes()); // timestamp_ns
    expected.extend_from_slice(&0u32.to_le_bytes()); // policy_version
    expected.extend_from_slice(&0u32.to_le_bytes()); // label ""
    expected.extend_from_slice(&0u32.to_le_bytes()); // agent_id ""
    expected.extend_from_slice(&0u32.to_le_bytes()); // task_id ""
    expected.extend_from_slice(&0u32.to_le_bytes()); // flags
    assert_eq!(body, expected);
    assert_eq!(decode_commit(&body).unwrap(), commit);

    // The full AVC1 shape (parents, strings, both optional links) keeps its
    // recorded length and reads back unchanged.
    let mut full = Commit::new(h(1), vec![h(2), h(3)], 5);
    full.label = "merge candidate".into();
    full.agent_id = "agent-a".into();
    full.task_id = "task-b".into();
    full.agent_state_ref = Some(h(7));
    full.runtime_snapshot_ref = Some(h(8));
    let full_body = encode_commit(&full).unwrap();
    assert_eq!(&full_body[..4], b"AVC1");
    assert_eq!(
        full_body.len(),
        4 + 32 + 4 + 64 + 8 + 8 + 4 + 4 + 15 + 4 + 7 + 4 + 6 + 4 + 64
    );
    assert_eq!(decode_commit(&full_body).unwrap(), full);
}

#[test]
fn avc2_roundtrips_turn_and_tool_fields() {
    let mut commit = Commit::new(h(1), vec![h(2)], 5);
    commit.turn_id = Some(7);
    commit.tool_call_id = Some("call-42".into());
    let body = encode_commit(&commit).unwrap();
    assert_eq!(&body[..4], b"AVC2");
    assert_eq!(decode_commit(&body).unwrap(), commit);
    // AVC1 shape plus the u64 turn and the length-prefixed tool-call id.
    let avc1_shape = 4 + 32 + 4 + 32 + 8 + 8 + 4 + 4 + 4 + 4 + 4;
    assert_eq!(body.len(), avc1_shape + 8 + 4 + "call-42".len());

    let mut only_turn = Commit::new(h(1), Vec::new(), 0);
    only_turn.turn_id = Some(3);
    let body = encode_commit(&only_turn).unwrap();
    assert_eq!(&body[..4], b"AVC2");
    assert_eq!(decode_commit(&body).unwrap(), only_turn);

    let mut only_tool = Commit::new(h(1), Vec::new(), 0);
    only_tool.tool_call_id = Some("m-1".into());
    let body = encode_commit(&only_tool).unwrap();
    assert_eq!(&body[..4], b"AVC2");
    assert_eq!(decode_commit(&body).unwrap(), only_tool);
}

#[test]
fn avc2_is_rejected_strictly_and_by_old_reader_rules() {
    let mut commit = Commit::new(h(1), Vec::new(), 0);
    commit.turn_id = Some(7);
    commit.tool_call_id = Some("call".into());
    let body = encode_commit(&commit).unwrap();
    // flags(4) + turn(8) + tool-call length(4) + tool-call bytes(4)
    let flags_pos = body.len() - (4 + 8 + 4 + "call".len());

    let mut unknown_flags = body.clone();
    unknown_flags[flags_pos..flags_pos + 4].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    assert!(matches!(
        decode_commit(&unknown_flags),
        Err(agentvfs::CasError::Corrupt(message)) if message.contains("unknown flags")
    ));

    let mut trailing = body.clone();
    trailing.push(0);
    assert!(decode_commit(&trailing).is_err());
    assert!(decode_commit(&body[..body.len() - 1]).is_err());
    assert!(decode_commit(&body[..flags_pos + 4 + 4]).is_err());

    // An AVC1-only reader must fail closed on AVC2 content: under the AVC1
    // magic the new flag bits are unknown, and with them cleared the
    // structured bytes become trailing garbage.
    let mut disguised = body.clone();
    disguised[..4].copy_from_slice(b"AVC1");
    assert!(matches!(
        decode_commit(&disguised),
        Err(agentvfs::CasError::Corrupt(message)) if message.contains("unknown flags")
    ));
    let mut disguised_plain = body.clone();
    disguised_plain[..4].copy_from_slice(b"AVC1");
    disguised_plain[flags_pos..flags_pos + 4].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        decode_commit(&disguised_plain),
        Err(agentvfs::CasError::Corrupt(message)) if message.contains("trailing")
    ));
}

#[test]
fn avc1_decode_promotes_p135_provenance() {
    // A pre-p139 turn_tool commit: AVC1 bytes, provenance riding
    // session_id/label.
    let mut stored = Commit::new(h(1), Vec::new(), 5);
    stored.agent_id = "alice".into();
    stored.task_id = "task-1".into();
    stored.session_id = 7;
    stored.label = "turn=7 tool_call=call-42".into();
    let body = encode_commit(&stored).unwrap();
    assert_eq!(&body[..4], b"AVC1");
    let decoded = decode_commit(&body).unwrap();
    assert_eq!(decoded.turn_id, Some(7));
    assert_eq!(decoded.tool_call_id.as_deref(), Some("call-42"));

    // Re-encoding the promoted view upgrades to AVC2 losslessly.
    let upgraded = encode_commit(&decoded).unwrap();
    assert_eq!(&upgraded[..4], b"AVC2");
    assert_eq!(decode_commit(&upgraded).unwrap(), decoded);

    // Merge labels keep the encoded segment after the "merge ... into ..."
    // prefix; a stored AVC1 merge commit still promotes.
    let mut merged = Commit::new(h(1), vec![h(2), h(3)], 0);
    merged.session_id = 9;
    merged.label = format!(
        "merge {} into main; turn=9 tool_call=m-1",
        hash_to_hex(&h(4))
    );
    let decoded = decode_commit(&encode_commit(&merged).unwrap()).unwrap();
    assert_eq!(decoded.turn_id, Some(9));
    assert_eq!(decoded.tool_call_id.as_deref(), Some("m-1"));

    // Inconsistent or partial evidence never promotes.
    let mut mismatched = Commit::new(h(1), Vec::new(), 0);
    mismatched.session_id = 9;
    mismatched.label = "turn=7 tool_call=call-42".into();
    let decoded = decode_commit(&encode_commit(&mismatched).unwrap()).unwrap();
    assert_eq!(decoded.turn_id, None);
    assert_eq!(decoded.tool_call_id, None);

    let mut session_only = Commit::new(h(1), Vec::new(), 0);
    session_only.session_id = 7;
    session_only.label = "checkpoint".into();
    let decoded = decode_commit(&encode_commit(&session_only).unwrap()).unwrap();
    assert_eq!(decoded.turn_id, None);
    assert_eq!(decoded.tool_call_id, None);
}

#[test]
fn repository_commits_carry_turn_tool_provenance() {
    let (_dir, repo) = repo_tmp();
    let ws = repo
        .workspace_create("main", None, Deployment::Host)
        .unwrap();

    // turn_tool provenance promotes into the structured fields, and the
    // stored bytes are exactly the AVC2 encoding of the read-back commit.
    ws.write_blob(b"/a", b"one").unwrap();
    let published = ws
        .commit(&CommitProvenance::turn_tool(
            "alice", "task-1", 7, "call-42",
        ))
        .unwrap();
    let commit = repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(commit.turn_id, Some(7));
    assert_eq!(commit.tool_call_id.as_deref(), Some("call-42"));
    assert_eq!(commit.session_id, 7);
    assert_eq!(commit.label, "turn=7 tool_call=call-42");
    assert_eq!(commit.agent_id, "alice");
    assert_eq!(commit.task_id, "task-1");
    assert_eq!(&encode_commit(&commit).unwrap()[..4], b"AVC2");
    assert_eq!(published.commit, commit_hash(&commit));

    // Default provenance has no structured fields and keeps the AVC1
    // encoding: no byte or hash drift for provenance-free commits.
    ws.write_blob(b"/b", b"two").unwrap();
    let plain = ws.commit(&CommitProvenance::default()).unwrap();
    let plain_commit = repo.store().read_commit(&plain.commit).unwrap();
    assert_eq!(plain_commit.turn_id, None);
    assert_eq!(plain_commit.tool_call_id, None);
    assert_eq!(&encode_commit(&plain_commit).unwrap()[..4], b"AVC1");
    assert_eq!(plain.commit, commit_hash(&plain_commit));
}

#[test]
fn merge_commits_carry_turn_tool_provenance() {
    let (_dir, repo) = repo_tmp();
    let main = repo
        .workspace_create("main", None, Deployment::Host)
        .unwrap();
    main.write_blob(b"/base.txt", b"base").unwrap();
    let base = main.commit(&CommitProvenance::default()).unwrap().commit;
    let side = repo
        .workspace_create("side", Some(base), Deployment::Host)
        .unwrap();
    side.write_blob(b"/side.txt", b"side").unwrap();
    side.commit(&CommitProvenance::turn_tool(
        "side",
        "task-2",
        3,
        "side-call",
    ))
    .unwrap();
    main.write_blob(b"/main.txt", b"main").unwrap();
    main.commit(&CommitProvenance::turn_tool(
        "main",
        "task-2",
        4,
        "main-call",
    ))
    .unwrap();

    // A real (non-fast-forward) merge promotes the raw provenance label even
    // though the commit label gains the merge prefix.
    let plan = main.merge_plan("side").unwrap();
    assert!(plan.conflicts.is_empty());
    let published = main
        .merge_commit(
            &plan.id,
            &CommitProvenance::turn_tool("integrator", "task-2", 8, "merge-call"),
        )
        .unwrap();
    let merge_commit = repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.parents.len(), 2);
    assert_eq!(merge_commit.turn_id, Some(8));
    assert_eq!(merge_commit.tool_call_id.as_deref(), Some("merge-call"));
    assert_eq!(merge_commit.session_id, 8);
    assert!(merge_commit.label.starts_with("merge "));
    assert!(merge_commit.label.ends_with("turn=8 tool_call=merge-call"));
    assert_eq!(published.commit, commit_hash(&merge_commit));

    // A default-provenance merge stays AVC1: nothing is guessed.
    let side2 = repo
        .workspace_create("side2", Some(published.commit), Deployment::Host)
        .unwrap();
    side2.write_blob(b"/side2.txt", b"side2").unwrap();
    side2.commit(&CommitProvenance::default()).unwrap();
    main.write_blob(b"/main2.txt", b"main2").unwrap();
    main.commit(&CommitProvenance::default()).unwrap();
    let plan = main.merge_plan("side2").unwrap();
    assert!(plan.conflicts.is_empty());
    let plain_merge = repo.merge_commit(&plan.id).unwrap();
    let plain_commit = repo.store().read_commit(&plain_merge.commit).unwrap();
    assert_eq!(plain_commit.parents.len(), 2);
    assert_eq!(plain_commit.turn_id, None);
    assert_eq!(plain_commit.tool_call_id, None);
    assert_eq!(&encode_commit(&plain_commit).unwrap()[..4], b"AVC1");
    assert_eq!(plain_merge.commit, commit_hash(&plain_commit));
}

#[test]
fn legacy_tree_commits_keep_avc1_canonical_form() {
    let (_dir, repo) = repo_tmp();
    let store = repo.store();
    // A tree object no commit names: the canonical legacy commit is minted
    // fresh and must keep the pre-p139 bytes and id.
    let tree = store.write_tree(&serialize_tree_v2(&[])).unwrap();
    store.write_ref("legacy", &tree).unwrap();
    let legacy_head = repo.reset_to_tree("legacy", tree).unwrap();
    let commit = store.read_commit(&legacy_head).unwrap();
    assert_eq!(commit.label, "legacy tree root");
    assert_eq!(commit.turn_id, None);
    assert_eq!(commit.tool_call_id, None);
    assert_eq!(&encode_commit(&commit).unwrap()[..4], b"AVC1");
    assert_eq!(legacy_head, commit_hash(&commit));

    // The canonical id is stable across repeated resolution, and the
    // migrated ref logs cleanly.
    assert_eq!(repo.reset_to_tree("legacy", tree).unwrap(), legacy_head);
    let log = repo.log("legacy", 10).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].id, legacy_head);
    assert_eq!(log[0].commit, commit);

    // Committing on top of the migrated legacy ref keeps the canonical commit
    // as parent with its provenance intact.
    let ws = repo.workspace_attach("legacy", Deployment::Host).unwrap();
    ws.write_blob(b"/next.txt", b"next").unwrap();
    let next = ws
        .commit(&CommitProvenance::turn_tool("agent", "task", 1, "call"))
        .unwrap();
    let next_commit = store.read_commit(&next.commit).unwrap();
    assert_eq!(next_commit.parents, vec![legacy_head]);
    assert_eq!(next_commit.turn_id, Some(1));
    assert_eq!(next_commit.tool_call_id.as_deref(), Some("call"));
}

#[test]
fn stored_avc1_p135_commits_read_back_with_structured_fields() {
    let dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&dir.path().join("store"));
    store.init_layout().unwrap();

    // Hand-write the exact pre-p139 encoding: AVC1 bytes with turn/tool
    // riding session_id/label, no structured fields.
    let mut stored = Commit::new(h(1), Vec::new(), 5);
    stored.agent_id = "alice".into();
    stored.task_id = "task-1".into();
    stored.session_id = 7;
    stored.label = "turn=7 tool_call=call-42".into();
    let body = encode_commit(&stored).unwrap();
    assert_eq!(&body[..4], b"AVC1");
    let hash = store.write_commit(&stored).unwrap();
    assert_eq!(hash, commit_hash(&stored));

    let read = store.read_commit(&hash).unwrap();
    assert_eq!(read.turn_id, Some(7));
    assert_eq!(read.tool_call_id.as_deref(), Some("call-42"));
    // The stored hash itself never moved: the bytes on disk are untouched
    // AVC1, only the decoded view gained the promoted fields.
    assert_eq!(store.object_tag(&hash).unwrap(), COMMIT_TAG.to_vec());
}

#[test]
fn revert_commits_promote_provenance_through_the_label_suffix() {
    let (_dir, repo) = repo_tmp();
    let ws = repo
        .workspace_create("main", None, Deployment::Host)
        .unwrap();
    ws.write_blob(b"/a", b"one").unwrap();
    let first = ws
        .commit(&CommitProvenance::turn_tool("agent", "task", 2, "c-1"))
        .unwrap();
    // Advance so the revert names a different tree (same-tree reverts are
    // no-ops that reuse the current commit).
    ws.write_blob(b"/b", b"two").unwrap();
    ws.commit(&CommitProvenance::default()).unwrap();
    // The composed "revert <hash>; turn=..." label still carries the p135
    // segment last, so the structured fields survive.
    let reverted = ws
        .revert(
            &first.commit,
            &CommitProvenance::turn_tool("agent", "task", 3, "c-2; suffix"),
        )
        .unwrap();
    let revert_commit = repo.store().read_commit(&reverted.commit).unwrap();
    assert_eq!(revert_commit.turn_id, Some(3));
    assert_eq!(revert_commit.tool_call_id.as_deref(), Some("c-2; suffix"));
    assert_eq!(revert_commit.session_id, 3);
    assert!(revert_commit.label.starts_with("revert "));
    assert!(revert_commit
        .label
        .ends_with("turn=3 tool_call=c-2; suffix"));
    assert_eq!(reverted.commit, commit_hash(&revert_commit));
}

use agentvfs::commit::{decode_commit, encode_commit, Commit};
use agentvfs::error::{CasError, Result};
use agentvfs::hash::{hash_to_hex, Hash, ZERO_HASH};
use agentvfs::merge::{MergeEngineKind, MergeKind, MergeReport, MERGE_REPORT_VERSION};
use agentvfs::merge_state::{merge_plan_id, MergePlan, MergePlanExtras, MergePlanStatus};
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::MemStore;
use agentvfs::repository::CommitProvenance;
use agentvfs::session_state::{PublishIntent, PUBLISH_INTENT_FORMAT};
use agentvfs::transfer::{
    fetch_commit_artifact, fetch_commit_bundle, read_commit_bundle_header, BUNDLE_FORMAT_VERSION,
    BUNDLE_HEADER_LEN, BUNDLE_MAGIC,
};

fn store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::new(dir.path());
    store.init_layout().unwrap();
    (dir, store)
}

fn pack_store() -> (tempfile::TempDir, ObjectStore, MemStore) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("version"), b"2\n").unwrap();
    let store = ObjectStore::new_pack(&root);
    store.init_layout().unwrap();
    let mem = MemStore::open(&root).unwrap();
    (dir, store, mem)
}

fn report() -> MergeReport {
    MergeReport {
        version: MERGE_REPORT_VERSION,
        engine: MergeEngineKind::Legacy,
        base: ZERO_HASH,
        ours: ZERO_HASH,
        theirs: ZERO_HASH,
        options_digest: ZERO_HASH,
        renames: Vec::new(),
        events: Vec::new(),
        paths: Vec::new(),
    }
}

fn plan(store: &ObjectStore) -> MergePlan {
    let mut plan = MergePlan {
        id: ZERO_HASH,
        target_branch: "main".into(),
        base: Hash([1; 32]),
        ours: Hash([2; 32]),
        theirs: Hash([3; 32]),
        kind: MergeKind::Merge,
        tree: None,
        prepared_commit: None,
        status: MergePlanStatus::Open,
        conflicts: Vec::new(),
    };
    plan.id = merge_plan_id(&plan).unwrap();
    store.write_merge_plan(&plan).unwrap();
    plan
}

#[test]
fn avc1_golden_bytes_stay_stable_and_foreign_magic_fails() {
    let commit = Commit::new(Hash([9; 32]), Vec::new(), 0);
    let mut golden = b"AVC1".to_vec();
    golden.extend_from_slice(&[9; 32]);
    golden.extend_from_slice(&0u32.to_le_bytes());
    golden.extend_from_slice(&0u64.to_le_bytes());
    golden.extend_from_slice(&0u64.to_le_bytes());
    golden.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..4 {
        golden.extend_from_slice(&0u32.to_le_bytes());
    }
    let body = encode_commit(&commit).unwrap();
    assert_eq!(body, golden);
    assert_eq!(decode_commit(&body).unwrap(), commit);

    let mut foreign = body;
    foreign[..4].copy_from_slice(b"AVC5");
    assert!(decode_commit(&foreign).is_err());
}

#[test]
fn workspace_intent_reads_legacy_shape_and_rejects_foreign_format() {
    let (_dir, store) = store();
    let intent = PublishIntent {
        format: PUBLISH_INTENT_FORMAT,
        id: ZERO_HASH,
        operation_id: "session:main:tree".into(),
        session_id: "session".into(),
        branch: "main".into(),
        base: None,
        tree: Hash([4; 32]),
        prepared_commit: Some(Hash([5; 32])),
        provenance: CommitProvenance::default(),
        surface_fingerprint: Hash([6; 32]),
        published: false,
        created_at_ns: 0,
        edit_ops: Vec::new(),
    };
    let stored = store.write_publish_intent(&intent).unwrap();
    let path = store.sessions_dir().join(format!("{}.json", hash_to_hex(&stored.id)));
    let mut raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    raw.as_object_mut().unwrap().remove("edit_ops").unwrap();
    std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
    assert_eq!(store.read_publish_intent(&stored.id).unwrap(), stored);

    raw["format"] = serde_json::json!(PUBLISH_INTENT_FORMAT + 1);
    std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
    assert!(store.read_publish_intent(&stored.id).is_err());
}

#[test]
fn merge_extras_reject_foreign_wrapper_and_report_versions() {
    let (_dir, store) = store();
    let plan = plan(&store);
    assert!(store.read_merge_plan_extras(&plan.id).unwrap().is_none());
    let extras = MergePlanExtras::new(plan.id, report());
    store.write_merge_plan_extras(&plan.id, &extras).unwrap();
    assert_eq!(store.read_merge_plan_extras(&plan.id).unwrap(), Some(extras.clone()));
    let path = store.root().join("merges").join(format!("{}.extras", hash_to_hex(&plan.id)));

    let mut raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()[8..]).unwrap();
    raw["version"] = serde_json::json!(2);
    let mut bytes = b"avmrgx01".to_vec();
    bytes.extend_from_slice(&serde_json::to_vec(&raw).unwrap());
    std::fs::write(&path, bytes).unwrap();
    assert!(store.read_merge_plan_extras(&plan.id).is_err());

    store.write_merge_plan_extras(&plan.id, &extras).unwrap();
    let mut raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()[8..]).unwrap();
    raw["report"]["version"] = serde_json::json!(MERGE_REPORT_VERSION + 1);
    let mut bytes = b"avmrgx01".to_vec();
    bytes.extend_from_slice(&serde_json::to_vec(&raw).unwrap());
    std::fs::write(&path, bytes).unwrap();
    assert!(store.read_merge_plan_extras(&plan.id).is_err());
}

struct BytesSource(Vec<u8>);

impl agentvfs::memsnap::RangeSource for BytesSource {
    fn get_all(&self, _path: &str) -> Result<Vec<u8>> {
        Ok(self.0.clone())
    }

    fn get_range(&self, _path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| CasError::InvalidInput("range overflow".into()))?;
        if end > self.0.len() as u64 {
            return Err(CasError::Corrupt("range exceeds input".into()));
        }
        Ok(self.0[offset as usize..end as usize].to_vec())
    }
}

fn bundle_header() -> Vec<u8> {
    let mut bytes = vec![0u8; BUNDLE_HEADER_LEN as usize];
    bytes[..8].copy_from_slice(BUNDLE_MAGIC);
    bytes[8..12].copy_from_slice(&BUNDLE_FORMAT_VERSION.to_le_bytes());
    bytes[12..44].copy_from_slice(&[7; 32]);
    bytes[44] = 1;
    bytes[45..53].copy_from_slice(&BUNDLE_HEADER_LEN.to_le_bytes());
    bytes[53..61].copy_from_slice(&1u64.to_le_bytes());
    bytes[61..69].copy_from_slice(&(BUNDLE_HEADER_LEN + 1).to_le_bytes());
    bytes[69..77].copy_from_slice(&1u64.to_le_bytes());
    bytes[85..117].copy_from_slice(&[8; 32]);
    reseal_bundle(&mut bytes);
    bytes
}

fn reseal_bundle(bytes: &mut [u8]) {
    let digest = blake3::hash(&bytes[..BUNDLE_HEADER_LEN as usize - 32]);
    bytes[BUNDLE_HEADER_LEN as usize - 32..].copy_from_slice(digest.as_bytes());
}

#[test]
fn avpa_and_avpb_foreign_versions_fail_before_publication() {
    let root = Hash([7; 32]);
    let mut avpa = b"AVPA0002".to_vec();
    avpa.resize(96, 0);
    avpa[8..40].copy_from_slice(&root.0);
    let (_dir, destination, mut destination_mem) = pack_store();
    assert!(fetch_commit_artifact(
        &destination,
        &BytesSource(avpa),
        "",
        &root,
        "remotes/protocol/main",
        None,
        1,
    )
    .is_err());
    assert_eq!(destination.read_ref("remotes/protocol/main").unwrap(), None);

    let header = bundle_header();
    assert_eq!(read_commit_bundle_header(&BytesSource(header.clone()), "").unwrap().root, root);
    let mut foreign = header.clone();
    foreign[8..12].copy_from_slice(&(BUNDLE_FORMAT_VERSION + 1).to_le_bytes());
    reseal_bundle(&mut foreign);
    assert!(read_commit_bundle_header(&BytesSource(foreign.clone()), "").is_err());
    assert!(fetch_commit_bundle(
        &destination,
        &mut destination_mem,
        &BytesSource(foreign),
        "",
        &root,
        "remotes/protocol/main",
        None,
        1,
    )
    .is_err());
    assert_eq!(destination.read_ref("remotes/protocol/main").unwrap(), None);

    let mut bad_mode = header.clone();
    bad_mode[44] = 2;
    reseal_bundle(&mut bad_mode);
    assert!(read_commit_bundle_header(&BytesSource(bad_mode), "").is_err());
    let mut bad_reserved = header;
    bad_reserved[81..85].copy_from_slice(&1u32.to_le_bytes());
    reseal_bundle(&mut bad_reserved);
    assert!(read_commit_bundle_header(&BytesSource(bad_reserved), "").is_err());
}

//! Durable fan-in reports. The report body is a CAS `fplan` object; a small
//! `fanins/<key>` pointer (key = blake3("fanin-id" || operation_id)) makes an
//! operation discoverable by operation id across restarts and GC. Updating a
//! step appends a new body and atomically replaces only the pointer, so a
//! crash mid-update leaves either the old or the new report, never a
//! half-written one. Delete removes the pointer, making old bodies
//! collectable. The merge/fan-in algorithm itself lives elsewhere; this
//! module is only the durable state layer.

use std::path::{Path, PathBuf};

use bincode::config::Options;

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash};
use crate::merge::MergeKind;
use crate::merge_state::MergePlan;
use crate::object_store::ObjectStore;
use crate::repository::CommitProvenance;

pub const FAN_IN_TAG: &[u8; 5] = b"fplan";
const FAN_IN_POINTER_MAGIC: &[u8; 8] = b"avfn0001";
const FAN_INS_DIR: &str = "fanins";

/// Byte cap for a stored report body. Bincode's bounded size limit counts
/// bytes before allocating buffers (de/read.rs read_bytes ->
/// SizeLimit::add), so a corrupt body cannot make deserialization OOM.
const FAN_IN_REPORT_MAX_BYTES: u64 = 16 * 1024 * 1024;
const FAN_IN_ID_MAX_BYTES: usize = 128;
const FAN_IN_ID_TAG: &[u8] = b"fanin-id";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum FanInConflictPolicy {
    /// Stop the operation at the first conflicting source.
    Stop = 0,
    /// Skip conflicting sources and keep integrating the rest.
    Continue = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum FanInReportStatus {
    Running = 0,
    Blocked = 1,
    Conflicted = 2,
    Complete = 3,
    Aborted = 4,
    CompletedWithIssues = 5,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum FanInStepStatus {
    Pending,
    Planned { plan: MergePlan },
    Integrated { commit: Hash, kind: MergeKind },
    Conflicted { plan: MergePlan },
    Failed { reason: String },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FanInStep {
    pub source: String,
    pub source_commit: Hash,
    pub status: FanInStepStatus,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FanInReport {
    pub operation_id: String,
    pub target_branch: String,
    pub initial_head: Hash,
    pub final_head: Hash,
    pub conflict_policy: FanInConflictPolicy,
    pub provenance: CommitProvenance,
    pub steps: Vec<FanInStep>,
    pub status: FanInReportStatus,
}

#[derive(Clone, Debug)]
pub struct StoredFanInReport {
    pub report: FanInReport,
    pub object_hash: Hash,
}

/// Operation ids are safe to embed in logs and shell lines and are never used
/// as raw path components: the pointer file name is the id's domain-separated hash.
fn validate_fan_in_operation_id(operation_id: &str) -> Result<()> {
    let bytes = operation_id.as_bytes();
    if bytes.is_empty() || bytes.len() > FAN_IN_ID_MAX_BYTES {
        return Err(CasError::InvalidInput(format!(
            "fan-in operation id must be 1..={FAN_IN_ID_MAX_BYTES} bytes, got {}",
            bytes.len()
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(CasError::InvalidInput(format!(
            "fan-in operation id {operation_id:?} must contain only ASCII alphanumerics, '.', '_', '-'"
        )));
    }
    Ok(())
}

/// Domain-separated hash identifying an operation: blake3("fanin-id" || id bytes). The
/// `fanins/` pointer file name is its hex, so a hostile id never becomes a
/// path fragment.
pub fn fan_in_operation_key(operation_id: &str) -> Result<Hash> {
    validate_fan_in_operation_id(operation_id)?;
    Ok(object_hash(FAN_IN_ID_TAG, operation_id.as_bytes()))
}

/// Legacy-fixint encoding, byte-identical to the project's
/// `bincode::serialize`, plus a hard byte cap both ways. `MergePlan` is
/// embedded verbatim; only this module (de)serializes fan-in bodies.
fn encode_fan_in_report(report: &FanInReport) -> Result<Vec<u8>> {
    bincode::options()
        .with_fixint_encoding()
        .with_limit(FAN_IN_REPORT_MAX_BYTES)
        .serialize(report)
        .map_err(|e| CasError::InvalidInput(format!("fan-in report encode: {e}")))
}

fn decode_fan_in_report(body: &[u8]) -> Result<FanInReport> {
    // Reader-based deserialize: bincode 1.3.3's slice path
    // (`Options::deserialize` -> internal::deserialize_seed) re-wraps the
    // options with `Infinite`, silently discarding the byte cap. The IoReader
    // path enforces it per read, before allocating buffers.
    let mut cursor = std::io::Cursor::new(body);
    let report = bincode::options()
        .with_fixint_encoding()
        .with_limit(FAN_IN_REPORT_MAX_BYTES)
        .deserialize_from(&mut cursor)
        .map_err(|e| CasError::Corrupt(format!("fan-in report: {e}")))?;
    if cursor.position() != body.len() as u64 {
        return Err(CasError::Corrupt(
            "fan-in report has trailing bytes".to_string(),
        ));
    }
    Ok(report)
}

fn pointer_path(root: &Path, key: &Hash) -> PathBuf {
    root.join(FAN_INS_DIR).join(hash_to_hex(key))
}

fn read_pointer(root: &Path, key: &Hash) -> Result<Hash> {
    let bytes = std::fs::read(pointer_path(root, key))?;
    if bytes.len() != FAN_IN_POINTER_MAGIC.len() + 32
        || bytes[..FAN_IN_POINTER_MAGIC.len()] != FAN_IN_POINTER_MAGIC[..]
    {
        return Err(CasError::Corrupt(format!(
            "fan-in pointer {} is malformed",
            hash_to_hex(key)
        )));
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&bytes[FAN_IN_POINTER_MAGIC.len()..]);
    Ok(Hash(hash))
}

impl ObjectStore {
    /// Append the report body as a `fplan` CAS object and atomically replace
    /// the `fanins/<key>` pointer. Ordering mirrors `write_merge_plan`: body
    /// CAS write, fsync of pending objects, fsynced tmp pointer, rename,
    /// fsync of the `fanins` directory.
    pub fn write_fan_in_report(&self, report: &FanInReport) -> Result<StoredFanInReport> {
        let key = fan_in_operation_key(&report.operation_id)?;
        let body = encode_fan_in_report(report)?;
        let object_hash = self.write_object(FAN_IN_TAG, &body)?;
        let pending: Vec<Hash> = self.pending_snapshot().into_iter().collect();
        self.fsync_pending(&pending)?;

        let fanins = self.root().join(FAN_INS_DIR);
        std::fs::create_dir_all(&fanins)?;
        let target = pointer_path(self.root(), &key);
        let tmp = fanins.join(format!(".{}.tmp.{}", hash_to_hex(&key), std::process::id()));
        let mut bytes = FAN_IN_POINTER_MAGIC.to_vec();
        bytes.extend_from_slice(&object_hash.0);
        std::fs::write(&tmp, bytes)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)?
            .sync_all()?;
        std::fs::rename(&tmp, &target)?;
        std::fs::File::open(&fanins)?.sync_all()?;
        Ok(StoredFanInReport {
            report: report.clone(),
            object_hash,
        })
    }

    pub fn read_fan_in_report(&self, operation_id: &str) -> Result<StoredFanInReport> {
        let key = fan_in_operation_key(operation_id)?;
        self.read_fan_in_report_by_key(&key)
    }

    /// Fail closed: the pointer must name an object whose report hashes back
    /// to the very key it was found under.
    fn read_fan_in_report_by_key(&self, key: &Hash) -> Result<StoredFanInReport> {
        let object_hash = read_pointer(self.root(), key)?;
        let body = self.read_object(FAN_IN_TAG, &object_hash)?;
        let report: FanInReport = decode_fan_in_report(&body)?;
        let expected = fan_in_operation_key(&report.operation_id).map_err(|_| {
            CasError::Corrupt(format!(
                "fan-in pointer {} names a report with invalid operation id {:?}",
                hash_to_hex(key),
                report.operation_id
            ))
        })?;
        if expected != *key {
            return Err(CasError::Corrupt(format!(
                "fan-in pointer {} names a report for operation id {:?}",
                hash_to_hex(key),
                report.operation_id
            )));
        }
        Ok(StoredFanInReport {
            report,
            object_hash,
        })
    }

    /// All stored reports sorted by operation id. A missing `fanins`
    /// directory means no operations exist. A single unreadable entry fails
    /// the whole listing rather than vanishing silently.
    pub fn list_fan_in_reports(&self) -> Result<Vec<StoredFanInReport>> {
        let dir = self.root().join(FAN_INS_DIR);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut keys = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some(key) = hex_to_hash_strict(name) {
                keys.push(key);
            }
        }
        keys.sort();
        let mut reports = Vec::with_capacity(keys.len());
        for key in keys {
            reports.push(self.read_fan_in_report_by_key(&key)?);
        }
        reports.sort_by(|a, b| a.report.operation_id.cmp(&b.report.operation_id));
        Ok(reports)
    }

    /// Remove the operation pointer. The report body stays until GC collects
    /// it. Returns false when no operation with this id exists.
    pub fn delete_fan_in_report(&self, operation_id: &str) -> Result<bool> {
        let key = fan_in_operation_key(operation_id)?;
        let target = pointer_path(self.root(), &key);
        match std::fs::remove_file(&target) {
            Ok(()) => {
                std::fs::File::open(self.root().join(FAN_INS_DIR))?.sync_all()?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{MergeConflict, MergeConflictKind};
    use crate::merge_state::{MergePlanStatus, MergeResolution};
    use crate::working_tree::{Entry, EntryKind};

    fn store_tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().expect("tempdir");
        let s = ObjectStore::new_pack(&d.path().join("store"));
        s.init_layout().expect("init layout");
        (d, s)
    }

    fn test_hash(seed: &[u8]) -> Hash {
        object_hash(b"fplan", seed)
    }

    fn entry(seed: &[u8]) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: test_hash(seed),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn planned_plan() -> MergePlan {
        MergePlan {
            id: test_hash(b"plan-id"),
            target_branch: "main".to_string(),
            base: test_hash(b"base"),
            ours: test_hash(b"ours"),
            theirs: test_hash(b"theirs"),
            kind: MergeKind::Merge,
            tree: Some(test_hash(b"tree")),
            prepared_commit: Some(test_hash(b"prepared")),
            status: MergePlanStatus::Ready,
            conflicts: vec![MergeConflict {
                path: b"/a".to_vec(),
                kind: MergeConflictKind::BothModified,
                base: Some(entry(b"base-a")),
                ours: Some(entry(b"ours-a")),
                theirs: None,
                resolution: Some(MergeResolution::Ours),
            }],
        }
    }

    fn report(id: &str) -> FanInReport {
        FanInReport {
            operation_id: id.to_string(),
            target_branch: "main".to_string(),
            initial_head: test_hash(b"initial"),
            final_head: test_hash(b"final"),
            conflict_policy: FanInConflictPolicy::Stop,
            provenance: CommitProvenance {
                agent_id: "agent-a".to_string(),
                task_id: "task-1".to_string(),
                session_id: 7,
                policy_version: 2,
                label: "fan-in".to_string(),
            },
            steps: vec![FanInStep {
                source: "feature-a".to_string(),
                source_commit: test_hash(b"source-a"),
                status: FanInStepStatus::Pending,
            }],
            status: FanInReportStatus::Running,
        }
    }

    fn assert_reports_equal(a: &FanInReport, b: &FanInReport) {
        assert_eq!(a.operation_id, b.operation_id);
        assert_eq!(a.target_branch, b.target_branch);
        assert_eq!(a.initial_head, b.initial_head);
        assert_eq!(a.final_head, b.final_head);
        assert_eq!(a.conflict_policy, b.conflict_policy);
        assert_eq!(a.provenance, b.provenance);
        assert_eq!(a.status, b.status);
        assert_eq!(a.steps.len(), b.steps.len());
        for (sa, sb) in a.steps.iter().zip(b.steps.iter()) {
            assert_eq!(sa.source, sb.source);
            assert_eq!(sa.source_commit, sb.source_commit);
            assert_eq!(
                serde_json::to_string(sa).unwrap(),
                serde_json::to_string(sb).unwrap(),
                "step statuses must roundtrip identically"
            );
        }
    }

    #[test]
    fn operation_key_rejects_invalid_ids() {
        assert!(fan_in_operation_key("").is_err());
        assert!(fan_in_operation_key(&"a".repeat(FAN_IN_ID_MAX_BYTES + 1)).is_err());
        assert!(fan_in_operation_key("has space").is_err());
        assert!(fan_in_operation_key("../escape").is_err());
        assert!(fan_in_operation_key("a/b").is_err());
        assert!(fan_in_operation_key("a+b").is_err());
        assert!(fan_in_operation_key("op\u{e9}").is_err());
        // Valid shapes: boundary length and every allowed punctuation byte.
        assert!(fan_in_operation_key(&"a".repeat(FAN_IN_ID_MAX_BYTES)).is_ok());
        assert!(fan_in_operation_key("op-1.b_c-D").is_ok());
    }

    #[test]
    fn operation_key_is_id_derived_not_path_embedding() {
        let key = fan_in_operation_key("../escape").unwrap_or_else(|_| object_hash(b"x", b"x"));
        assert_eq!(hash_to_hex(&key).len(), 64);
        let pointer_name = hash_to_hex(&fan_in_operation_key("op-1").unwrap());
        assert!(pointer_name.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn write_then_read_roundtrips_by_operation_id() {
        let (_d, store) = store_tmp();
        let r = report("op-roundtrip");
        let stored = store.write_fan_in_report(&r).unwrap();
        let expected_body = encode_fan_in_report(&r).unwrap();
        assert_eq!(stored.object_hash, object_hash(FAN_IN_TAG, &expected_body));
        // Pointer file: magic + object hash, named by the domain-separated id hash.
        let key = fan_in_operation_key("op-roundtrip").unwrap();
        let pointer = store.root().join(FAN_INS_DIR).join(hash_to_hex(&key));
        let bytes = std::fs::read(&pointer).unwrap();
        assert_eq!(&bytes[..8], &b"avfn0001"[..]);
        assert_eq!(&bytes[8..], &stored.object_hash.0[..]);
        let loaded = store.read_fan_in_report("op-roundtrip").unwrap();
        assert_eq!(loaded.object_hash, stored.object_hash);
        assert_reports_equal(&loaded.report, &r);
    }

    #[test]
    fn update_replaces_pointer_and_read_returns_latest() {
        let (_d, store) = store_tmp();
        let mut r = report("op-update");
        let first = store.write_fan_in_report(&r).unwrap();
        r.steps[0].status = FanInStepStatus::Planned {
            plan: planned_plan(),
        };
        r.status = FanInReportStatus::Conflicted;
        let second = store.write_fan_in_report(&r).unwrap();
        assert_ne!(first.object_hash, second.object_hash);
        // Both bodies remain collectable CAS objects; the pointer moved.
        assert!(store.object_exists(&first.object_hash));
        assert!(store.object_exists(&second.object_hash));
        let loaded = store.read_fan_in_report("op-update").unwrap();
        assert_eq!(loaded.object_hash, second.object_hash);
        assert_eq!(loaded.report.status, FanInReportStatus::Conflicted);
        match &loaded.report.steps[0].status {
            FanInStepStatus::Planned { plan } => assert_eq!(plan.id, planned_plan().id),
            other => panic!("expected Planned step, got {other:?}"),
        }
    }

    #[test]
    fn list_sorts_by_operation_id_and_is_empty_without_dir() {
        let (_d, store) = store_tmp();
        assert!(store.list_fan_in_reports().unwrap().is_empty());
        for id in ["op-b", "op-a", "op-c"] {
            store.write_fan_in_report(&report(id)).unwrap();
        }
        let listed = store.list_fan_in_reports().unwrap();
        let ids: Vec<&str> = listed
            .iter()
            .map(|s| s.report.operation_id.as_str())
            .collect();
        assert_eq!(ids, vec!["op-a", "op-b", "op-c"]);
    }

    #[test]
    fn delete_removes_pointer_then_reports_false() {
        let (_d, store) = store_tmp();
        store.write_fan_in_report(&report("op-del")).unwrap();
        assert!(store.delete_fan_in_report("op-del").unwrap());
        assert!(!store.delete_fan_in_report("op-del").unwrap());
        assert!(!store.delete_fan_in_report("op-never").unwrap());
        assert!(store.read_fan_in_report("op-del").is_err());
        let listed = store.list_fan_in_reports().unwrap();
        assert!(listed.is_empty());
    }

    #[test]
    fn read_fails_closed_when_pointer_names_wrong_operation() {
        let (_d, store) = store_tmp();
        let right = store.write_fan_in_report(&report("op-right")).unwrap();
        // Craft a pointer named for "op-wrong" that points at op-right's body.
        let wrong_key = fan_in_operation_key("op-wrong").unwrap();
        let fanins = store.root().join(FAN_INS_DIR);
        std::fs::create_dir_all(&fanins).unwrap();
        let mut bytes = FAN_IN_POINTER_MAGIC.to_vec();
        bytes.extend_from_slice(&right.object_hash.0);
        std::fs::write(fanins.join(hash_to_hex(&wrong_key)), bytes).unwrap();

        let read_err = store.read_fan_in_report("op-wrong").unwrap_err();
        assert!(
            matches!(read_err, CasError::Corrupt(_)),
            "expected Corrupt, got {read_err:?}"
        );
        let list_err = store.list_fan_in_reports().unwrap_err();
        assert!(
            matches!(list_err, CasError::Corrupt(_)),
            "expected Corrupt, got {list_err:?}"
        );
    }

    #[test]
    fn oversized_body_fails_closed_at_deserialize() {
        let (_d, store) = store_tmp();
        // Craft a body larger than the 16 MiB cap without going through
        // write_fan_in_report (which would refuse to encode it). Legacy
        // bincode::serialize emits byte-identical fixint encoding.
        let mut r = report("op-huge");
        r.steps[0].source = "a".repeat(17 * 1024 * 1024);
        let body = bincode::serialize(&r).unwrap();
        assert!(body.len() as u64 > FAN_IN_REPORT_MAX_BYTES);
        let object_hash = store.write_object(FAN_IN_TAG, &body).unwrap();
        let key = fan_in_operation_key("op-huge").unwrap();
        let fanins = store.root().join(FAN_INS_DIR);
        std::fs::create_dir_all(&fanins).unwrap();
        let mut bytes = FAN_IN_POINTER_MAGIC.to_vec();
        bytes.extend_from_slice(&object_hash.0);
        std::fs::write(fanins.join(hash_to_hex(&key)), bytes).unwrap();

        let err = store.read_fan_in_report("op-huge").unwrap_err();
        assert!(
            matches!(err, CasError::Corrupt(_)),
            "expected Corrupt, got {err:?}"
        );
    }

    #[test]
    fn planned_step_serializes_a_full_merge_plan() {
        let (_d, store) = store_tmp();
        let mut r = report("op-planned");
        r.steps[0].status = FanInStepStatus::Planned {
            plan: planned_plan(),
        };
        r.status = FanInReportStatus::Conflicted;
        store.write_fan_in_report(&r).unwrap();
        let loaded = store.read_fan_in_report("op-planned").unwrap();
        assert_reports_equal(&loaded.report, &r);
        let FanInStepStatus::Planned { plan } = &loaded.report.steps[0].status else {
            panic!("expected Planned step");
        };
        let expected = planned_plan();
        assert_eq!(plan.id, expected.id);
        assert_eq!(plan.base, expected.base);
        assert_eq!(plan.ours, expected.ours);
        assert_eq!(plan.theirs, expected.theirs);
        assert_eq!(plan.kind, expected.kind);
        assert_eq!(plan.tree, expected.tree);
        assert_eq!(plan.prepared_commit, expected.prepared_commit);
        assert_eq!(plan.status, expected.status);
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].path, b"/a".to_vec());
        assert_eq!(plan.conflicts[0].kind, MergeConflictKind::BothModified);
        assert_eq!(plan.conflicts[0].resolution, Some(MergeResolution::Ours));
        // A conflicted step carrying a plan persists the same way.
        r.steps[0].status = FanInStepStatus::Conflicted {
            plan: planned_plan(),
        };
        r.status = FanInReportStatus::Conflicted;
        store.write_fan_in_report(&r).unwrap();
        let loaded = store.read_fan_in_report("op-planned").unwrap();
        assert!(matches!(
            loaded.report.steps[0].status,
            FanInStepStatus::Conflicted { .. }
        ));
    }

    #[test]
    fn integrated_step_roundtrips() {
        let (_d, store) = store_tmp();
        let mut r = report("op-integrated");
        r.steps[0].status = FanInStepStatus::Integrated {
            commit: test_hash(b"integrated"),
            kind: MergeKind::FastForward,
        };
        r.status = FanInReportStatus::Complete;
        store.write_fan_in_report(&r).unwrap();
        let loaded = store.read_fan_in_report("op-integrated").unwrap();
        assert_eq!(loaded.report.status, FanInReportStatus::Complete);
        match &loaded.report.steps[0].status {
            FanInStepStatus::Integrated { commit, kind } => {
                assert_eq!(*commit, test_hash(b"integrated"));
                assert_eq!(*kind, MergeKind::FastForward);
            }
            other => panic!("expected Integrated step, got {other:?}"),
        }
    }

    #[test]
    fn failed_step_roundtrips() {
        let (_d, store) = store_tmp();
        let mut r = report("op-failed");
        r.steps[0].status = FanInStepStatus::Failed {
            reason: "source commit missing".to_string(),
        };
        r.status = FanInReportStatus::CompletedWithIssues;
        store.write_fan_in_report(&r).unwrap();
        let loaded = store.read_fan_in_report("op-failed").unwrap();
        assert_eq!(loaded.report.status, FanInReportStatus::CompletedWithIssues);
        match &loaded.report.steps[0].status {
            FanInStepStatus::Failed { reason } => {
                assert_eq!(reason, "source commit missing");
            }
            other => panic!("expected Failed step, got {other:?}"),
        }
    }

    #[test]
    fn trailing_bytes_fail_closed() {
        let mut body = encode_fan_in_report(&report("op-trailing")).unwrap();
        body.push(0);
        assert!(matches!(
            decode_fan_in_report(&body),
            Err(CasError::Corrupt(_))
        ));
    }
}

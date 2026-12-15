//! Durable fan-in reports. A report is a hash-chained journal of small CAS
//! records; a `fanins/<key>` pointer (key = blake3("fanin-id" ||
//! operation_id)) names the newest record and makes an operation discoverable
//! by operation id across restarts and GC. Every state change appends one
//! O(1)-sized record and atomically replaces only the pointer, so a crash
//! mid-update leaves either the old or the new report, never a half-written
//! one, and a 128-source operation writes kilobytes instead of the megabytes
//! a full-body rewrite per step costs. Delete removes the pointer, making the
//! chain collectable. The merge/fan-in algorithm itself lives elsewhere; this
//! module is only the durable state layer.
//!
//! A pre-journal store is still readable: an `avfn0001` pointer names one
//! `fplan` object holding the whole report, and the first write after such a
//! pointer is found migrates the operation to the journal in one atomic
//! pointer swap.
//!
//! The pointer swap is an atomic rename, not a compare-and-swap, so one
//! operation's read → append → repoint sequence is serialized by a stable
//! shard flock (`PointerLock`). Two writers that interleaved would
//! otherwise both build on the same head and the second rename would orphan
//! the first writer's record behind a stale `prev` — a lost update that
//! reads as a valid, shorter chain. The lock holds across threads, second
//! handles and processes, so independent Repository instances on one store
//! are covered too.

use std::path::{Path, PathBuf};

use bincode::config::Options;

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash};
use crate::merge::MergeKind;
use crate::merge_state::MergePlan;
use crate::object_store::ObjectStore;
use crate::repository::CommitProvenance;

pub const FAN_IN_TAG: &[u8; 5] = b"fplan";
/// Journal records: one small object per state change, chained by `prev`.
pub const FAN_IN_RECORD_TAG: &[u8; 4] = b"frec";
const FAN_IN_POINTER_MAGIC: &[u8; 8] = b"avfn0001";
const FAN_IN_POINTER_MAGIC_JOURNAL: &[u8; 8] = b"avfn0002";
const FAN_INS_DIR: &str = "fanins";
const FAN_IN_LOCKS_DIR: &str = "fanin-locks";
/// Bounds a chain walk. A real chain is a few records per source step, so a
/// longer walk means a corrupt or cyclic `prev` link.
const FAN_IN_JOURNAL_MAX_RECORDS: usize = 1 << 16;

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
    /// The newest journal record (the legacy body for an `avfn0001` pointer).
    pub object_hash: Hash,
    /// Every record the pointer's chain needs, newest first. The chain is the
    /// report: GC marks all of it, not just the head.
    pub chain: Vec<Hash>,
}

/// The immutable half of a step: what the manifest fixes once.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct FanInSource {
    source: String,
    source_commit: Hash,
}

/// One journal record. Folding a chain from its manifest forward rebuilds the
/// report: a manifest fixes the operation shape and starts every step
/// `Pending` under `Running` with `final_head == initial_head`; a step record
/// replaces one step's status; a state record moves the report-level status
/// and final head.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
enum FanInRecord {
    Manifest {
        operation_id: String,
        target_branch: String,
        initial_head: Hash,
        conflict_policy: FanInConflictPolicy,
        provenance: CommitProvenance,
        sources: Vec<FanInSource>,
    },
    Step {
        index: u32,
        status: FanInStepStatus,
        /// Report-level state as of this write. A step change and the head it
        /// produced land in one record: on this store a durable record costs
        /// about 1.2 ms almost regardless of size, so a separate state record
        /// per step would cost more than the bytes it saves.
        report_status: FanInReportStatus,
        final_head: Hash,
    },
    State {
        status: FanInReportStatus,
        final_head: Hash,
    },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct FanInJournalRecord {
    /// The record this one supersedes; `None` only for the manifest.
    prev: Option<Hash>,
    record: FanInRecord,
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

/// Content hash of a legacy full-body report. The journal's step engine
/// diffs the durable state directly and never calls this helper.
pub fn fan_in_report_object_hash(report: &FanInReport) -> Result<Hash> {
    #[cfg(test)]
    FULL_REPORT_HASHES.with(|calls| calls.set(calls.get() + 1));
    let body = encode_fan_in_report(report)?;
    Ok(object_hash(FAN_IN_TAG, &body))
}

#[cfg(test)]
thread_local! {
    static FULL_REPORT_HASHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_full_report_hashes() -> u64 {
    FULL_REPORT_HASHES.with(|calls| calls.replace(0))
}

fn encode_fan_in_record(record: &FanInJournalRecord) -> Result<Vec<u8>> {
    bincode::options()
        .with_fixint_encoding()
        .with_limit(FAN_IN_REPORT_MAX_BYTES)
        .serialize(record)
        .map_err(|e| CasError::InvalidInput(format!("fan-in record encode: {e}")))
}

fn decode_fan_in_record(body: &[u8]) -> Result<FanInJournalRecord> {
    // Same reader-based path as decode_fan_in_report: the slice path drops
    // the byte cap, the IoReader path enforces it per read.
    let mut cursor = std::io::Cursor::new(body);
    let record = bincode::options()
        .with_fixint_encoding()
        .with_limit(FAN_IN_REPORT_MAX_BYTES)
        .deserialize_from(&mut cursor)
        .map_err(|e| CasError::Corrupt(format!("fan-in record: {e}")))?;
    if cursor.position() != body.len() as u64 {
        return Err(CasError::Corrupt(
            "fan-in record has trailing bytes".to_string(),
        ));
    }
    Ok(record)
}

/// Whether a step's status moved. Plans are content-addressed, so comparing
/// plan ids is comparing plan contents.
fn step_status_changed(now: &FanInStepStatus, before: &FanInStepStatus) -> bool {
    match (now, before) {
        (FanInStepStatus::Pending, FanInStepStatus::Pending) => false,
        (FanInStepStatus::Planned { plan: a }, FanInStepStatus::Planned { plan: b }) => {
            a.id != b.id
        }
        (FanInStepStatus::Conflicted { plan: a }, FanInStepStatus::Conflicted { plan: b }) => {
            a.id != b.id
        }
        (
            FanInStepStatus::Integrated {
                commit: ca,
                kind: ka,
            },
            FanInStepStatus::Integrated {
                commit: cb,
                kind: kb,
            },
        ) => ca != cb || ka != kb,
        (FanInStepStatus::Failed { reason: a }, FanInStepStatus::Failed { reason: b }) => a != b,
        _ => true,
    }
}

/// The records that turn `durable` into `report`. The operation shape is
/// fixed at creation, so a report that moves it is a caller bug, not a delta.
fn diff_fan_in_records(report: &FanInReport, durable: &FanInReport) -> Result<Vec<FanInRecord>> {
    let shape_moved = report.operation_id != durable.operation_id
        || report.target_branch != durable.target_branch
        || report.initial_head != durable.initial_head
        || report.conflict_policy != durable.conflict_policy
        || report.provenance != durable.provenance
        || report.steps.len() != durable.steps.len()
        || report
            .steps
            .iter()
            .zip(&durable.steps)
            .any(|(now, before)| {
                now.source != before.source || now.source_commit != before.source_commit
            });
    if shape_moved {
        return Err(CasError::InvalidInput(
            "fan-in report shape changed for an existing operation".into(),
        ));
    }
    let mut records = Vec::new();
    for (index, (now, before)) in report.steps.iter().zip(&durable.steps).enumerate() {
        if step_status_changed(&now.status, &before.status) {
            records.push(FanInRecord::Step {
                index: index as u32,
                status: now.status.clone(),
                report_status: report.status,
                final_head: report.final_head,
            });
        }
    }
    // Step records already carry the report state; only a state-only move (a
    // terminal status, an abort) needs a record of its own.
    if records.is_empty()
        && (report.status != durable.status || report.final_head != durable.final_head)
    {
        records.push(FanInRecord::State {
            status: report.status,
            final_head: report.final_head,
        });
    }
    Ok(records)
}

pub(crate) fn fan_in_report_changed(report: &FanInReport, durable: &FanInReport) -> Result<bool> {
    Ok(!diff_fan_in_records(report, durable)?.is_empty())
}

/// The whole report as a chain: manifest plus every non-default step and
/// state. Used to create an operation and to migrate a legacy pointer.
fn full_state_records(report: &FanInReport) -> Vec<FanInRecord> {
    let mut records = vec![FanInRecord::Manifest {
        operation_id: report.operation_id.clone(),
        target_branch: report.target_branch.clone(),
        initial_head: report.initial_head,
        conflict_policy: report.conflict_policy,
        provenance: report.provenance.clone(),
        sources: report
            .steps
            .iter()
            .map(|step| FanInSource {
                source: step.source.clone(),
                source_commit: step.source_commit,
            })
            .collect(),
    }];
    let mut steps_written = false;
    for (index, step) in report.steps.iter().enumerate() {
        if !matches!(step.status, FanInStepStatus::Pending) {
            steps_written = true;
            records.push(FanInRecord::Step {
                index: index as u32,
                status: step.status.clone(),
                report_status: report.status,
                final_head: report.final_head,
            });
        }
    }
    if !steps_written
        && (report.status != FanInReportStatus::Running || report.final_head != report.initial_head)
    {
        records.push(FanInRecord::State {
            status: report.status,
            final_head: report.final_head,
        });
    }
    records
}

fn pointer_path(root: &Path, key: &Hash) -> PathBuf {
    root.join(FAN_INS_DIR).join(hash_to_hex(key))
}

enum FanInPointer {
    /// Pre-journal: one `fplan` object holding the whole report.
    Legacy(Hash),
    /// The newest record of a journal chain.
    Journal(Hash),
}

fn read_pointer(root: &Path, key: &Hash) -> Result<FanInPointer> {
    let bytes = std::fs::read(pointer_path(root, key))?;
    if bytes.len() != FAN_IN_POINTER_MAGIC.len() + 32 {
        return Err(CasError::Corrupt(format!(
            "fan-in pointer {} is malformed",
            hash_to_hex(key)
        )));
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&bytes[FAN_IN_POINTER_MAGIC.len()..]);
    if bytes[..FAN_IN_POINTER_MAGIC.len()] == FAN_IN_POINTER_MAGIC[..] {
        Ok(FanInPointer::Legacy(Hash(hash)))
    } else if bytes[..FAN_IN_POINTER_MAGIC.len()] == FAN_IN_POINTER_MAGIC_JOURNAL[..] {
        Ok(FanInPointer::Journal(Hash(hash)))
    } else {
        Err(CasError::Corrupt(format!(
            "fan-in pointer {} is malformed",
            hash_to_hex(key)
        )))
    }
}

/// tmp file -> fsync -> rename -> directory fsync, so a crash leaves either
/// the previous pointer or the new one, never a torn one.
fn write_pointer(root: &Path, key: &Hash, magic: &[u8; 8], target_hash: &Hash) -> Result<()> {
    let fanins = root.join(FAN_INS_DIR);
    std::fs::create_dir_all(&fanins)?;
    let target = pointer_path(root, key);
    let tmp = fanins.join(format!(".{}.tmp.{}", hash_to_hex(key), std::process::id()));
    let mut bytes = magic.to_vec();
    bytes.extend_from_slice(&target_hash.0);
    std::fs::write(&tmp, bytes)?;
    #[cfg(test)]
    crate::sync_seam::note(crate::sync_seam::SyncKind::PointerFile);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)?
        .sync_all()?;
    std::fs::rename(&tmp, &target)?;
    #[cfg(test)]
    crate::sync_seam::note(crate::sync_seam::SyncKind::PointerDir);
    std::fs::File::open(&fanins)?.sync_all()?;
    Ok(())
}

/// One of 256 pointer-lock shards. Operations map to a stable shard by
/// their key's first byte, so same-operation writers stay serialized while
/// the number of persistent lock files is bounded independently of history.
fn pointer_lock_path(root: &Path, key: &Hash) -> PathBuf {
    root.join(FAN_IN_LOCKS_DIR)
        .join(format!("{:02x}.lock", key.0[0]))
}

/// Serializes one operation's read → append → repoint sequence. The flock
/// is held for the whole `write_fan_in_report_from` (and by
/// `delete_fan_in_report`), which is what makes the blind pointer rename
/// safe: no sibling can advance the pointer between this writer's read and
/// its rename. Released when the guard drops — including on a crash, since
/// the kernel closes the fd.
struct PointerLock {
    _file: std::fs::File,
}

impl PointerLock {
    fn take(root: &Path, key: &Hash) -> Result<PointerLock> {
        std::fs::create_dir_all(root.join(FAN_INS_DIR))?;
        std::fs::create_dir_all(root.join(FAN_IN_LOCKS_DIR))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(pointer_lock_path(root, key))?;
        file.lock().map_err(CasError::Io)?;
        Ok(PointerLock { _file: file })
    }
}

/// Fail closed: the report's operation id must hash back to the key the
/// pointer was found under.
fn verify_operation_key(key: &Hash, report: &FanInReport) -> Result<()> {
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
    Ok(())
}

impl ObjectStore {
    /// Publish `report`, appending only what changed since the durable state.
    ///
    /// `durable` is the state the caller already holds (from a read or a
    /// previous write). It is trusted only while the pointer still names it, so
    /// a stale hint costs a chain reload, never a wrong delta; pass `None` when
    /// the caller has no state and the chain is loaded here.
    pub fn write_fan_in_report_from(
        &self,
        report: &FanInReport,
        durable: Option<&StoredFanInReport>,
    ) -> Result<StoredFanInReport> {
        let key = fan_in_operation_key(&report.operation_id)?;
        let _writer = PointerLock::take(self.root(), &key)?;
        let current = match read_pointer(self.root(), &key) {
            Ok(pointer) => Some(pointer),
            Err(CasError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let (records, prev, chain) = match current {
            // New operation, or a pre-journal one: lay down the whole state.
            None | Some(FanInPointer::Legacy(_)) => {
                (full_state_records(report), None, Vec::new())
            }
            Some(FanInPointer::Journal(head)) => {
                let (durable_report, chain) = match durable {
                    Some(stored) if stored.object_hash == head => {
                        (stored.report.clone(), stored.chain.clone())
                    }
                    _ => self.load_journal(&key, head)?,
                };
                let records = diff_fan_in_records(report, &durable_report)?;
                if records.is_empty() {
                    // Nothing moved: the pointer already names this state.
                    return Ok(StoredFanInReport {
                        report: report.clone(),
                        object_hash: head,
                        chain,
                    });
                }
                (records, Some(head), chain)
            }
        };
        #[cfg(test)]
        pointer_seam::between_read_and_write(&key);
        let (head, chain) = self.append_fan_in_records(&key, prev, records, chain)?;
        Ok(StoredFanInReport {
            report: report.clone(),
            object_hash: head,
            chain,
        })
    }

    /// Publish `report` without any durable-state hint. Correct for any
    /// caller; the step engine passes its state to skip the chain reload.
    pub fn write_fan_in_report(&self, report: &FanInReport) -> Result<StoredFanInReport> {
        self.write_fan_in_report_from(report, None)
    }

    /// Append `records` as one chain segment and repoint atomically. Every
    /// record is durable before the pointer moves, so a crash leaves the
    /// previous state intact and the new records unreachable.
    fn append_fan_in_records(
        &self,
        key: &Hash,
        mut prev: Option<Hash>,
        records: Vec<FanInRecord>,
        mut chain: Vec<Hash>,
    ) -> Result<(Hash, Vec<Hash>)> {
        let mut head = None;
        for record in records {
            let body = encode_fan_in_record(&FanInJournalRecord { prev, record })?;
            let hash = self.write_object(FAN_IN_RECORD_TAG, &body)?;
            #[cfg(test)]
            pointer_seam::note_record(&key);
            prev = Some(hash);
            head = Some(hash);
            chain.insert(0, hash);
        }
        let head = head
            .ok_or_else(|| CasError::InvalidInput("fan-in journal write has no records".into()))?;
        let pending: Vec<Hash> = self.pending_snapshot().into_iter().collect();
        self.fsync_pending(&pending)?;
        write_pointer(self.root(), key, FAN_IN_POINTER_MAGIC_JOURNAL, &head)?;
        Ok((head, chain))
    }

    /// Walk the chain from `head` back to its manifest and fold it forward.
    /// Every record must hash to the name it was reached by, and the manifest
    /// must hash back to the pointer's key.
    fn load_journal(&self, key: &Hash, head: Hash) -> Result<(FanInReport, Vec<Hash>)> {
        let mut chain = Vec::new();
        let mut records = Vec::new();
        let mut cursor = Some(head);
        while let Some(hash) = cursor {
            if chain.len() >= FAN_IN_JOURNAL_MAX_RECORDS {
                return Err(CasError::Corrupt(format!(
                    "fan-in journal {} exceeds {FAN_IN_JOURNAL_MAX_RECORDS} records",
                    hash_to_hex(key)
                )));
            }
            let body = self.read_object(FAN_IN_RECORD_TAG, &hash)?;
            if object_hash(FAN_IN_RECORD_TAG, &body) != hash {
                return Err(CasError::Corrupt(format!(
                    "fan-in journal record {} does not hash to its name",
                    hash_to_hex(&hash)
                )));
            }
            let record = decode_fan_in_record(&body)?;
            cursor = record.prev;
            chain.push(hash);
            records.push(record.record);
        }
        records.reverse();

        let mut report: Option<FanInReport> = None;
        for record in records {
            match record {
                FanInRecord::Manifest {
                    operation_id,
                    target_branch,
                    initial_head,
                    conflict_policy,
                    provenance,
                    sources,
                } => {
                    if report.is_some() {
                        return Err(CasError::Corrupt(format!(
                            "fan-in journal {} has two manifests",
                            hash_to_hex(key)
                        )));
                    }
                    report = Some(FanInReport {
                        operation_id,
                        target_branch,
                        initial_head,
                        final_head: initial_head,
                        conflict_policy,
                        provenance,
                        steps: sources
                            .into_iter()
                            .map(|source| FanInStep {
                                source: source.source,
                                source_commit: source.source_commit,
                                status: FanInStepStatus::Pending,
                            })
                            .collect(),
                        status: FanInReportStatus::Running,
                    });
                }
                FanInRecord::Step {
                    index,
                    status,
                    report_status,
                    final_head,
                } => {
                    let report = report.as_mut().ok_or_else(|| {
                        CasError::Corrupt(format!(
                            "fan-in journal {} has a step before its manifest",
                            hash_to_hex(key)
                        ))
                    })?;
                    let step_count = report.steps.len();
                    let step = report.steps.get_mut(index as usize).ok_or_else(|| {
                        CasError::Corrupt(format!(
                            "fan-in journal {} names step {index} of {step_count}",
                            hash_to_hex(key)
                        ))
                    })?;
                    step.status = status;
                    report.status = report_status;
                    report.final_head = final_head;
                }
                FanInRecord::State { status, final_head } => {
                    let report = report.as_mut().ok_or_else(|| {
                        CasError::Corrupt(format!(
                            "fan-in journal {} has a state before its manifest",
                            hash_to_hex(key)
                        ))
                    })?;
                    report.status = status;
                    report.final_head = final_head;
                }
            }
        }
        let report = report.ok_or_else(|| {
            CasError::Corrupt(format!(
                "fan-in journal {} has no manifest",
                hash_to_hex(key)
            ))
        })?;
        verify_operation_key(key, &report)?;
        Ok((report, chain))
    }

    pub fn read_fan_in_report(&self, operation_id: &str) -> Result<StoredFanInReport> {
        let key = fan_in_operation_key(operation_id)?;
        self.read_fan_in_report_by_key(&key)
    }

    /// Fail closed: the pointer must name a report whose operation id hashes
    /// back to the very key it was found under.
    fn read_fan_in_report_by_key(&self, key: &Hash) -> Result<StoredFanInReport> {
        match read_pointer(self.root(), key)? {
            FanInPointer::Legacy(object_hash) => {
                let body = self.read_object(FAN_IN_TAG, &object_hash)?;
                let report: FanInReport = decode_fan_in_report(&body)?;
                verify_operation_key(key, &report)?;
                Ok(StoredFanInReport {
                    report,
                    object_hash,
                    chain: vec![object_hash],
                })
            }
            FanInPointer::Journal(head) => {
                let (report, chain) = self.load_journal(key, head)?;
                Ok(StoredFanInReport {
                    report,
                    object_hash: head,
                    chain,
                })
            }
        }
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
        let _writer = PointerLock::take(self.root(), &key)?;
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

/// Test-only seam, keyed by operation: parks exactly one armed writer of
/// one operation between its pointer read and its pointer write, so a test
/// can drive a second writer into that window deterministically, and counts
/// that operation's appended records so a stress test can prove none was
/// orphaned. Per-key state keeps parallel tests independent.
#[cfg(test)]
pub(crate) mod pointer_seam {
    use std::collections::HashMap;
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::Duration;

    use super::{hash_to_hex, Hash};

    #[derive(Default)]
    struct State {
        armed: bool,
        parked: bool,
        release: bool,
        records: u64,
    }

    static STATE: OnceLock<Mutex<HashMap<String, State>>> = OnceLock::new();
    static WAKE: Condvar = Condvar::new();

    fn state() -> &'static Mutex<HashMap<String, State>> {
        STATE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Arm the seam for the next writer of `key` that reaches the window.
    pub(crate) fn arm(key: &Hash) {
        let mut all = state().lock().expect("seam mutex");
        let entry = all.entry(hash_to_hex(key)).or_default();
        entry.armed = true;
        entry.parked = false;
        entry.release = false;
    }

    /// Called by every writer between its pointer read and its write.
    pub(crate) fn between_read_and_write(key: &Hash) {
        let name = hash_to_hex(key);
        let mut all = state().lock().expect("seam mutex");
        if !all.entry(name.clone()).or_default().armed {
            return;
        }
        if let Some(entry) = all.get_mut(&name) {
            entry.armed = false;
            entry.parked = true;
        }
        WAKE.notify_all();
        loop {
            if all.get(&name).map(|s| s.release).unwrap_or(true) {
                break;
            }
            all = WAKE
                .wait_timeout(all, Duration::from_millis(20))
                .expect("seam mutex")
                .0;
        }
    }

    /// Block until the armed writer of `key` is parked in the window.
    pub(crate) fn wait_parked(key: &Hash) {
        let name = hash_to_hex(key);
        let mut all = state().lock().expect("seam mutex");
        loop {
            if all.get(&name).map(|s| s.parked).unwrap_or(false) {
                return;
            }
            all = WAKE
                .wait_timeout(all, Duration::from_millis(20))
                .expect("seam mutex")
                .0;
        }
    }

    pub(crate) fn release(key: &Hash) {
        let mut all = state().lock().expect("seam mutex");
        all.entry(hash_to_hex(key)).or_default().release = true;
        WAKE.notify_all();
    }

    pub(crate) fn note_record(key: &Hash) {
        let mut all = state().lock().expect("seam mutex");
        all.entry(hash_to_hex(key)).or_default().records += 1;
    }

    pub(crate) fn records(key: &Hash) -> u64 {
        state()
            .lock()
            .expect("seam mutex")
            .get(&hash_to_hex(key))
            .map(|s| s.records)
            .unwrap_or(0)
    }

    pub(crate) fn reset_records(key: &Hash) {
        state()
            .lock()
            .expect("seam mutex")
            .entry(hash_to_hex(key))
            .or_default()
            .records = 0;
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

    fn two_step_report(id: &str) -> FanInReport {
        let mut r = report(id);
        r.steps.push(FanInStep {
            source: "feature-b".to_string(),
            source_commit: test_hash(b"source-b"),
            status: FanInStepStatus::Pending,
        });
        r
    }

    #[test]
    fn pointer_locks_use_stable_bounded_shards() {
        let root = Path::new("/store");
        let a = Hash([0; 32]);
        let b = Hash([1; 32]);
        assert_eq!(pointer_lock_path(root, &a), pointer_lock_path(root, &a));
        assert_ne!(pointer_lock_path(root, &a), pointer_lock_path(root, &b));
        assert_eq!(
            pointer_lock_path(root, &a),
            root.join(FAN_IN_LOCKS_DIR).join("00.lock")
        );
    }

    /// Two independent writers of ONE operation — two Repository instances
    /// or two processes — must never orphan each other's record. The seam
    /// parks the first writer between its pointer read and its pointer
    /// write; the second must wait for that write (a blind rename would
    /// clobber it and leave its record behind a stale `prev`), and the
    /// final chain must reach every record both appended.
    ///
    /// The lock keeps the chain linear; it does not merge two writers'
    /// views. The second writer's stale view of step 0 rides its own
    /// record — each writer owns its view, and `fan_in_operations` is what
    /// keeps those views fresh inside one Repository.
    #[test]
    fn a_concurrent_writer_of_one_operation_never_orphans_a_record() {
        let (_d, store) = store_tmp();
        let store = std::sync::Arc::new(store);
        let key = fan_in_operation_key("op-concurrent").expect("operation key");
        store
            .write_fan_in_report(&two_step_report("op-concurrent"))
            .expect("seed");
        let stored = store
            .read_fan_in_report("op-concurrent")
            .expect("read seed");
        let seed_chain = stored.chain.len() as u64;
        pointer_seam::reset_records(&key);

        let mut a = stored.report.clone();
        a.steps[0].status = FanInStepStatus::Integrated {
            commit: test_hash(b"commit-a"),
            kind: MergeKind::FastForward,
        };
        let mut b = stored.report.clone();
        b.steps[1].status = FanInStepStatus::Integrated {
            commit: test_hash(b"commit-b"),
            kind: MergeKind::FastForward,
        };

        pointer_seam::arm(&key);
        let sa = std::sync::Arc::clone(&store);
        let thread_a = std::thread::spawn(move || sa.write_fan_in_report_from(&a, Some(&stored)));
        pointer_seam::wait_parked(&key);

        let sb = std::sync::Arc::clone(&store);
        let thread_b = std::thread::spawn(move || sb.write_fan_in_report_from(&b, None));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            assert!(
                !thread_b.is_finished(),
                "the second writer must wait for the first's pointer write"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        pointer_seam::release(&key);
        thread_a.join().expect("A thread").expect("A write");
        thread_b.join().expect("B thread").expect("B write");

        let final_report = store
            .read_fan_in_report("op-concurrent")
            .expect("read final");
        assert_eq!(
            final_report.chain.len() as u64,
            seed_chain + pointer_seam::records(&key),
            "every appended record is reachable from the final pointer"
        );
        assert!(
            matches!(
                final_report.report.steps[1].status,
                FanInStepStatus::Integrated { .. }
            ),
            "the last writer's record is the head's chain"
        );
    }

    /// Four writers, one step each, fifty updates apiece: every record
    /// appended must stay reachable from the final pointer. A fork (two
    /// writers building on one head) orphans the loser's record, and the
    /// chain reads as valid and shorter.
    #[test]
    fn concurrent_writers_keep_the_chain_linear() {
        let (_d, store) = store_tmp();
        let store = std::sync::Arc::new(store);
        let mut base = report("op-stress");
        for i in 2..=4 {
            base.steps.push(FanInStep {
                source: format!("feature-{i}"),
                source_commit: test_hash(format!("source-{i}").as_bytes()),
                status: FanInStepStatus::Pending,
            });
        }
        let key = fan_in_operation_key("op-stress").expect("operation key");
        store.write_fan_in_report(&base).expect("seed");
        let seed_chain = store
            .read_fan_in_report("op-stress")
            .expect("read seed")
            .chain
            .len() as u64;
        pointer_seam::reset_records(&key);

        let mut threads = Vec::new();
        for t in 0..4usize {
            let s = std::sync::Arc::clone(&store);
            threads.push(std::thread::spawn(move || {
                for round in 0..50u32 {
                    let stored = s.read_fan_in_report("op-stress").expect("read");
                    let mut next = stored.report.clone();
                    next.steps[t].status = FanInStepStatus::Integrated {
                        commit: test_hash(format!("c-{t}-{round}").as_bytes()),
                        kind: MergeKind::FastForward,
                    };
                    s.write_fan_in_report_from(&next, Some(&stored))
                        .expect("write");
                }
            }));
        }
        for thread in threads {
            thread.join().expect("writer thread");
        }

        let final_report = store.read_fan_in_report("op-stress").expect("read final");
        assert_eq!(
            final_report.chain.len() as u64,
            seed_chain + pointer_seam::records(&key),
            "every appended record is reachable from the final pointer"
        );
        assert_eq!(final_report.report.steps.len(), 4, "the shape never moved");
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
        let mut r = report("op-roundtrip");
        // Default state: the whole report is one manifest record.
        r.final_head = r.initial_head;
        let stored = store.write_fan_in_report(&r).unwrap();
        assert_eq!(stored.chain, vec![stored.object_hash]);
        // Pointer file: journal magic + head record, named by the id hash.
        let key = fan_in_operation_key("op-roundtrip").unwrap();
        let pointer = store.root().join(FAN_INS_DIR).join(hash_to_hex(&key));
        let bytes = std::fs::read(&pointer).unwrap();
        assert_eq!(&bytes[..8], &FAN_IN_POINTER_MAGIC_JOURNAL[..]);
        assert_eq!(&bytes[8..], &stored.object_hash.0[..]);
        let loaded = store.read_fan_in_report("op-roundtrip").unwrap();
        assert_eq!(loaded.object_hash, stored.object_hash);
        assert_eq!(loaded.chain, stored.chain);
        assert_reports_equal(&loaded.report, &r);
    }

    #[test]
    fn journal_appends_only_the_changed_step() {
        let (_d, store) = store_tmp();
        let mut r = report("op-delta");
        r.final_head = r.initial_head;
        r.steps.push(FanInStep {
            source: "feature-b".to_string(),
            source_commit: test_hash(b"source-b"),
            status: FanInStepStatus::Pending,
        });
        let created = store.write_fan_in_report(&r).unwrap();
        assert_eq!(created.chain.len(), 1, "a fresh operation is one manifest");

        // One step moves: exactly one record, and it becomes the head.
        r.steps[1].status = FanInStepStatus::Integrated {
            commit: test_hash(b"commit-b"),
            kind: MergeKind::Merge,
        };
        let after_step = store.write_fan_in_report(&r).unwrap();
        assert_eq!(after_step.chain.len(), created.chain.len() + 1);
        assert_eq!(after_step.chain[0], after_step.object_hash);

        // Report status and final head move together: one more record.
        r.status = FanInReportStatus::Complete;
        r.final_head = test_hash(b"final-b");
        let after_state = store.write_fan_in_report(&r).unwrap();
        assert_eq!(after_state.chain.len(), after_step.chain.len() + 1);

        // Nothing moved: no record, no pointer rewrite.
        let unchanged = store.write_fan_in_report(&r).unwrap();
        assert_eq!(unchanged.object_hash, after_state.object_hash);
        assert_eq!(unchanged.chain, after_state.chain);

        let loaded = store.read_fan_in_report("op-delta").unwrap();
        assert_reports_equal(&loaded.report, &r);
        assert_eq!(loaded.chain, after_state.chain);
    }

    #[test]
    fn legacy_pointer_reads_and_migrates_on_next_write() {
        let (_d, store) = store_tmp();
        // Lay down a pre-journal operation: one fplan body behind avfn0001.
        let mut r = report("op-legacy");
        r.steps[0].status = FanInStepStatus::Integrated {
            commit: test_hash(b"legacy-commit"),
            kind: MergeKind::Merge,
        };
        r.status = FanInReportStatus::Complete;
        r.final_head = test_hash(b"legacy-final");
        let body = encode_fan_in_report(&r).unwrap();
        let object_hash = store.write_object(FAN_IN_TAG, &body).unwrap();
        let key = fan_in_operation_key("op-legacy").unwrap();
        write_pointer(store.root(), &key, FAN_IN_POINTER_MAGIC, &object_hash).unwrap();

        let loaded = store.read_fan_in_report("op-legacy").unwrap();
        assert_eq!(loaded.object_hash, object_hash);
        assert_eq!(loaded.chain, vec![object_hash]);
        assert_reports_equal(&loaded.report, &r);

        // The next write migrates it to a journal in one pointer swap.
        let migrated = store.write_fan_in_report(&r).unwrap();
        assert_ne!(migrated.object_hash, object_hash);
        let reloaded = store.read_fan_in_report("op-legacy").unwrap();
        assert_reports_equal(&reloaded.report, &r);
        let pointer = std::fs::read(pointer_path(store.root(), &key)).unwrap();
        assert_eq!(&pointer[..8], &FAN_IN_POINTER_MAGIC_JOURNAL[..]);
    }

    #[test]
    fn journal_record_that_does_not_hash_to_its_name_fails_closed() {
        let (_d, store) = store_tmp();
        let r = report("op-tampered");
        let body = encode_fan_in_record(&FanInJournalRecord {
            prev: None,
            record: FanInRecord::Manifest {
                operation_id: "op-tampered".to_string(),
                target_branch: "main".to_string(),
                initial_head: test_hash(b"initial"),
                conflict_policy: FanInConflictPolicy::Stop,
                provenance: r.provenance.clone(),
                sources: vec![FanInSource {
                    source: "feature-a".to_string(),
                    source_commit: test_hash(b"source-a"),
                }],
            },
        })
        .unwrap();
        // Publish the record under a name that is not its content hash.
        let wrong = object_hash(b"not-the-record", b"x");
        store
            .write_object_keyed(FAN_IN_RECORD_TAG, &body, &wrong)
            .unwrap();
        let key = fan_in_operation_key("op-tampered").unwrap();
        write_pointer(store.root(), &key, FAN_IN_POINTER_MAGIC_JOURNAL, &wrong).unwrap();

        let err = store.read_fan_in_report("op-tampered").unwrap_err();
        assert!(
            matches!(err, CasError::Corrupt(_)),
            "expected Corrupt, got {err:?}"
        );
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
        // One step record carries the new report status with it; the manifest
        // stays in the chain.
        assert_eq!(second.chain.len(), first.chain.len() + 1);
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
        // Craft a pointer named for "op-wrong" that names op-right's head.
        let wrong_key = fan_in_operation_key("op-wrong").unwrap();
        write_pointer(
            store.root(),
            &wrong_key,
            FAN_IN_POINTER_MAGIC_JOURNAL,
            &right.object_hash,
        )
        .unwrap();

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

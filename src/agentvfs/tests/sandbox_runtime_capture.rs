//! Phase 2 live-capture boundary tests: strict per-VM swap proof interval,
//! dirty union / prefault helpers, inherited-fd spawning, bounded I/O,
//! deferred memsnap child lifecycle (land / force-land / safe abort), manifest
//! validation, process-group cleanup and real memfd evidence.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agentvfs::hash::{hex_to_hash_strict, object_hash, Hash, ZERO_HASH};
use agentvfs::memsnap::{
    encode_manifest, encode_sparse_manifest, BlockManifest, Manifest, SparseBlock, SparseManifest,
    SparseRun, CHUNK_TAG, MANIFEST_VERSION_FC, MANIFEST_VERSION_FC_SPARSE, MMAN_TAG, MTAIL_TAG,
    PAGE_SIZE,
};
use agentvfs::memsnap_fc::join_firecracker;
use agentvfs::pack_store::MemStore;
use agentvfs::sandbox_runtime::{
    evaluate_root_guard, CaptureWindow, CapturedArtifactRef, DirtyMode, FcProcessIdentity,
    OperationId, PauseContext, ResumeFence, RootGuardVerdict, RootProofPhase, SwapCleanProof,
    SwapProofFailure, SwapProofSource,
};
use agentvfs::sandbox_runtime_capture::{
    apply_prefault_outcome, apply_prefault_plan, build_live_split_args, capture_diff_live,
    capture_root_live, ensure_root_absent_zero_allowed, fetch_guest_dirty_log, monotonic_now_ns,
    observe_guest_smaps_swap_proof, parse_guest_mem_maps_text, parse_guest_mem_maps_va_text,
    read_log_tail_bounded, run_prefault_plan, run_prefault_plan_with_clean_proof,
    validate_landed_manifest, validate_landed_manifest_for_publication_layered,
    validate_landed_manifest_layered, BoundedTail, BrokeredGuestMem,
    BrokeredProcFds, CaptureError, CaptureRole, CaptureState, CaptureTimeouts, DiffCaptureRequest,
    DiffManifestShape, DirtyUnionLog, LiveSplitArgsRequest, ManifestExpectation, ManifestShape,
    PrefaultOptions, PrefaultPlanOutcome, PrefaultPlanV1, PrefaultRangeV1, PrefaultRequest,
    RootCaptureError, RootProofTracker, SwapProofKind, MAPS_CHILD_FD, MAX_CAPTURE_STDERR_BYTES,
    MAX_LOG_TAIL_BYTES, MEMFD_CHILD_FD, PAGEMAP_CHILD_FD, SMAPS_CHILD_FD,
};
use agentvfs::sandbox_runtime_process::{
    observe_process, open_verified_pidfd, pidfd_getfd, ProcessError, ProcessObservation,
    ProcessSpec, ProcessSupervisor, ReadyPolicy, StdioSpec,
};

const DEFAULT_TEST_ROOT: &str = "/mnt/disk/pando-sandbox-runtime-phase2/capture2";
const MEMSNAP_BIN: &str = env!("CARGO_BIN_EXE_memsnap");

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn serial_guard() -> MutexGuard<'static, ()> {
    TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn test_root() -> PathBuf {
    match std::env::var_os("AGENTVFS_CAPTURE_TEST_ROOT") {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from(DEFAULT_TEST_ROOT),
    }
}

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let base = test_root().join("w");
        fs::create_dir_all(&base).expect("create test root");
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = base.join(format!("{name}-{:x}-{counter}", std::process::id()));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn write_file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(name);
        fs::write(&path, bytes).expect("write test file");
        path
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        path
    }

    fn init_store(&self, name: &str) -> PathBuf {
        let store = self.join(name);
        fs::create_dir_all(&store).expect("create store dir");
        fs::write(store.join("version"), b"2\n").expect("write store version");
        store
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("keeping failed test dir: {}", self.path.display());
            return;
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn identity() -> FcProcessIdentity {
    FcProcessIdentity {
        pid: 4242,
        start_time_ticks: 9001,
    }
}

fn pause_for(identity: FcProcessIdentity, pause_seq: u64, paused_at_ns: u64) -> PauseContext {
    PauseContext {
        identity,
        pause_seq,
        paused_at_ns,
        resumed_at_ns: None,
    }
}

fn synthetic_guest_smaps(mem_size: u64, swap_kib: u64) -> String {
    let vbase = 0x7f00_0000_0000u64;
    format!(
        "{:x}-{:x} rw-s 00000000 00:01 12345 /memfd:guest_mem (deleted)\nSwap: {swap_kib} kB\n",
        vbase,
        vbase + mem_size
    )
}

fn clean_guest_proof(
    identity: FcProcessIdentity,
    mem_size: u64,
    pause_seq: u64,
    observed_at_ns: u64,
) -> SwapCleanProof {
    SwapCleanProof::observe_guest_smaps(
        identity.pid,
        &synthetic_guest_smaps(mem_size, 0),
        mem_size,
        identity,
        pause_seq,
        observed_at_ns,
    )
    .expect("synthetic clean guest proof")
}

fn clean_global_proof(
    identity: FcProcessIdentity,
    pause_seq: u64,
    observed_at_ns: u64,
) -> SwapCleanProof {
    SwapCleanProof::observe_global_meminfo(
        "SwapTotal: 1024 kB\nSwapFree: 1024 kB\n",
        identity,
        pause_seq,
        observed_at_ns,
    )
    .expect("synthetic clean global proof")
}

fn failing_kind(failure: &SwapProofFailure) -> String {
    match failure {
        SwapProofFailure::NotClean { used_kib, .. } => format!("not_clean:{used_kib}"),
        SwapProofFailure::MalformedGrammar { reason } => format!("malformed_grammar:{reason}"),
        SwapProofFailure::MalformedEvidence { reason, .. } => {
            format!("malformed_evidence:{reason}")
        }
        SwapProofFailure::InvalidIdentity => "invalid_identity".into(),
        SwapProofFailure::InvalidProof { reason } => format!("invalid_proof:{reason}"),
        SwapProofFailure::GuestPidMismatch { .. } => "guest_pid_mismatch".into(),
        SwapProofFailure::MissingProof { phase } => format!("missing_proof:{phase:?}"),
        SwapProofFailure::SourceMismatch { .. } => "source_mismatch".into(),
        SwapProofFailure::PidMismatch { phase, .. } => format!("pid_mismatch:{phase:?}"),
        SwapProofFailure::StartTimeMismatch { phase, .. } => {
            format!("start_time_mismatch:{phase:?}")
        }
        SwapProofFailure::PauseSeqMismatch { phase, .. } => format!("pause_seq_mismatch:{phase:?}"),
        SwapProofFailure::ResumedBeforeVerification => "resumed_before_verification".into(),
        SwapProofFailure::ProofBeforePause { phase, .. } => format!("proof_before_pause:{phase:?}"),
        SwapProofFailure::ProofNotBeforeCapture { .. } => "proof_not_before_capture".into(),
        SwapProofFailure::ProofNotAfterCapture { .. } => "proof_not_after_capture".into(),
        SwapProofFailure::StaleProof { phase, .. } => format!("stale:{phase:?}"),
        SwapProofFailure::InvalidCaptureWindow { .. } => "invalid_capture_window".into(),
    }
}

fn assert_rejected(verdict: &RootGuardVerdict, dirty_fetch_issued: bool) -> &SwapProofFailure {
    match verdict {
        RootGuardVerdict::Rejected {
            failure,
            capture_discarded,
            root_manifest_allowed,
            land_allowed,
            publish_allowed,
            resume_fence,
            resume_allowed,
            root_retry_required,
        } => {
            assert!(*capture_discarded);
            assert!(!*root_manifest_allowed);
            assert!(!*land_allowed);
            assert!(!*publish_allowed);
            assert!(*root_retry_required);
            if dirty_fetch_issued {
                assert_eq!(*resume_fence, ResumeFence::StopRestoreRequired);
                assert!(!*resume_allowed);
            } else {
                assert_eq!(*resume_fence, ResumeFence::BestEffort);
                assert!(*resume_allowed);
            }
            failure
        }
        RootGuardVerdict::Verified { .. } => panic!("expected rejection, got verified"),
    }
}

// ---------------------------------------------------------------------------
// Pure proof-interval and argument-builder tests
// ---------------------------------------------------------------------------

#[test]
fn root_proof_tracker_strict_interval_matrix() {
    let id = identity();
    let mem_size = 2 * PAGE_SIZE;
    let pause = pause_for(id, 7, 1_000);
    let pre = clean_guest_proof(id, mem_size, 7, 1_100);
    let post = clean_guest_proof(id, mem_size, 7, 1_900);
    let window = CaptureWindow {
        started_ns: 1_200,
        finished_ns: 1_500,
    };

    let mut tracker = RootProofTracker::new(pause).unwrap();
    tracker.record_pre_proof(pre.clone()).unwrap();
    tracker.record_capture_window(window).unwrap();
    tracker.record_post_proof(post.clone()).unwrap();
    let verified = tracker.verify().expect("clean proof interval verified");
    assert_eq!(verified.started_ns, 1_100);
    assert_eq!(verified.finished_ns, 1_900);
    assert_eq!(verified.capture_started_ns, 1_200);
    assert_eq!(verified.capture_finished_ns, 1_500);
    assert!(verified.brackets_capture());
    assert!(verified.permits_absent_zero_at(1_200));
    assert!(verified.permits_absent_zero_at(1_500));
    assert!(!verified.permits_absent_zero_at(1_199));
    assert!(!verified.permits_absent_zero_at(1_501));
    ensure_root_absent_zero_allowed(&verified, 1_200).unwrap();
    ensure_root_absent_zero_allowed(&verified, 1_500).unwrap();
    let unsafe_err = ensure_root_absent_zero_allowed(&verified, 1_501).unwrap_err();
    assert!(matches!(
        unsafe_err,
        CaptureError::AbsentZeroingUnsafe { .. }
    ));
    assert!(tracker.ensure_absent_zero_at(1_200).is_ok());
    assert!(matches!(
        tracker.ensure_absent_zero_at(1_100).unwrap_err(),
        CaptureError::AbsentZeroingUnsafe { .. }
    ));
    match tracker.evaluate() {
        RootGuardVerdict::Verified {
            interval,
            dirty_baseline_settle_allowed,
            resume_allowed,
            land_allowed,
            publish_allowed,
        } => {
            assert_eq!(interval, verified);
            assert!(dirty_baseline_settle_allowed);
            assert!(resume_allowed);
            assert!(land_allowed);
            assert!(publish_allowed);
        }
        other => panic!("expected verified, got {other:?}"),
    }

    // Missing post proof fails closed; dirty fetch changes the resume fence.
    let mut missing_post = RootProofTracker::new(pause).unwrap();
    missing_post.record_pre_proof(pre.clone()).unwrap();
    missing_post.record_capture_window(window).unwrap();
    let rejected = missing_post.evaluate();
    let failure = assert_rejected(&rejected, false);
    assert!(matches!(
        failure,
        SwapProofFailure::MissingProof {
            phase: RootProofPhase::PostCapture
        }
    ));
    missing_post.set_dirty_fetch_issued(true);
    let post_fetch_rejected = missing_post.evaluate();
    let failure = assert_rejected(&post_fetch_rejected, true);
    assert!(matches!(
        failure,
        SwapProofFailure::MissingProof {
            phase: RootProofPhase::PostCapture
        }
    ));

    // Missing pre proof.
    let mut missing_pre = RootProofTracker::new(pause).unwrap();
    missing_pre.record_capture_window(window).unwrap();
    missing_pre.record_post_proof(post.clone()).unwrap();
    let failure = missing_pre.evaluate();
    assert!(matches!(
        assert_rejected(&failure, false),
        SwapProofFailure::MissingProof {
            phase: RootProofPhase::PreCapture
        }
    ));

    // Missing capture window.
    let mut no_window = RootProofTracker::new(pause).unwrap();
    no_window.record_pre_proof(pre.clone()).unwrap();
    no_window.record_post_proof(post.clone()).unwrap();
    let failure = no_window.evaluate();
    assert!(matches!(
        assert_rejected(&failure, false),
        SwapProofFailure::InvalidProof { .. }
    ));

    // Stale pre proof (age over the 5s bound).
    let stale_pre_time = 1_000 + 5_000_000_001u64;
    let stale_pre = clean_guest_proof(id, mem_size, 7, 1_000);
    let stale_post = clean_guest_proof(id, mem_size, 7, stale_pre_time + 10);
    let mut stale_tracker = RootProofTracker::new(pause).unwrap();
    stale_tracker.record_pre_proof(stale_pre).unwrap();
    stale_tracker
        .record_capture_window(CaptureWindow {
            started_ns: stale_pre_time,
            finished_ns: stale_pre_time + 10,
        })
        .unwrap();
    stale_tracker.record_post_proof(stale_post).unwrap();
    let failure = stale_tracker.evaluate();
    assert!(matches!(
        assert_rejected(&failure, false),
        SwapProofFailure::StaleProof {
            phase: RootProofPhase::PreCapture,
            ..
        }
    ));

    // Stale post proof.
    let stale_post_time = 1_500 + 5_000_000_001u64;
    let fresh_pre = clean_guest_proof(id, mem_size, 7, 1_000);
    let stale_post = clean_guest_proof(id, mem_size, 7, stale_post_time);
    let mut stale_tracker = RootProofTracker::new(pause).unwrap();
    stale_tracker.record_pre_proof(fresh_pre).unwrap();
    stale_tracker.record_capture_window(window).unwrap();
    stale_tracker.record_post_proof(stale_post).unwrap();
    let failure = stale_tracker.evaluate();
    assert!(matches!(
        assert_rejected(&failure, false),
        SwapProofFailure::StaleProof {
            phase: RootProofPhase::PostCapture,
            ..
        }
    ));

    // Pre proof after capture start.
    let late_pre = clean_guest_proof(id, mem_size, 7, 1_300);
    let late_post = clean_guest_proof(id, mem_size, 7, 1_900);
    let mut late_tracker = RootProofTracker::new(pause).unwrap();
    late_tracker.record_pre_proof(late_pre).unwrap();
    late_tracker.record_capture_window(window).unwrap();
    late_tracker.record_post_proof(late_post).unwrap();
    let failure = late_tracker.evaluate();
    assert!(matches!(
        assert_rejected(&failure, false),
        SwapProofFailure::ProofNotBeforeCapture { .. }
    ));

    // Post proof before capture finished.
    let early_post = clean_guest_proof(id, mem_size, 7, 1_400);
    let mut early_tracker = RootProofTracker::new(pause).unwrap();
    early_tracker.record_pre_proof(pre.clone()).unwrap();
    early_tracker.record_capture_window(window).unwrap();
    early_tracker.record_post_proof(early_post).unwrap();
    let failure = early_tracker.evaluate();
    assert!(matches!(
        assert_rejected(&failure, false),
        SwapProofFailure::ProofNotAfterCapture { .. }
    ));

    // Identity-changing post proof (pid / start time / pause seq).
    let mut other_pid = id;
    other_pid.pid += 1;
    let pid_proof = clean_guest_proof(other_pid, mem_size, 7, 1_900);
    let mut tracker = RootProofTracker::new(pause).unwrap();
    tracker.record_pre_proof(pre.clone()).unwrap();
    assert!(matches!(
        tracker.record_post_proof(pid_proof),
        Err(SwapProofFailure::PidMismatch {
            phase: RootProofPhase::PostCapture,
            ..
        })
    ));
    let mut other_start = id;
    other_start.start_time_ticks += 1;
    let start_proof = clean_guest_proof(other_start, mem_size, 7, 1_900);
    let mut tracker = RootProofTracker::new(pause).unwrap();
    tracker.record_pre_proof(pre.clone()).unwrap();
    assert!(matches!(
        tracker.record_post_proof(start_proof),
        Err(SwapProofFailure::StartTimeMismatch {
            phase: RootProofPhase::PostCapture,
            ..
        })
    ));
    let seq_proof = clean_guest_proof(id, mem_size, 8, 1_900);
    let mut tracker = RootProofTracker::new(pause).unwrap();
    tracker.record_pre_proof(pre.clone()).unwrap();
    assert!(matches!(
        tracker.record_post_proof(seq_proof),
        Err(SwapProofFailure::PauseSeqMismatch {
            phase: RootProofPhase::PostCapture,
            ..
        })
    ));

    // Proof before pause.
    let early_pre = clean_guest_proof(id, mem_size, 7, 900);
    let mut tracker = RootProofTracker::new(pause).unwrap();
    assert!(matches!(
        tracker.record_pre_proof(early_pre),
        Err(SwapProofFailure::ProofBeforePause {
            phase: RootProofPhase::PreCapture,
            ..
        })
    ));

    // Resumed pause cannot pass verification.
    let mut resumed_pause = pause;
    resumed_pause.resumed_at_ns = Some(1_850);
    let mut tracker = RootProofTracker::new(resumed_pause).unwrap();
    assert!(matches!(
        tracker.record_pre_proof(pre.clone()),
        Err(SwapProofFailure::ResumedBeforeVerification)
    ));

    // Global meminfo source is rejected for the per-VM root boundary, and
    // nonzero guest swap is rejected as NotClean.
    let global = clean_global_proof(id, 7, 1_100);
    let mut tracker = RootProofTracker::new(pause).unwrap();
    let failure = tracker.record_pre_proof(global).unwrap_err();
    assert!(matches!(failure, SwapProofFailure::InvalidProof { .. }));
    assert!(failing_kind(&failure).contains("per-VM guest_mem smaps"));

    let dirty = SwapCleanProof::observe_guest_smaps(
        id.pid,
        &synthetic_guest_smaps(mem_size, 4),
        mem_size,
        id,
        7,
        1_100,
    )
    .unwrap_err();
    assert!(matches!(
        dirty,
        SwapProofFailure::NotClean {
            source: SwapProofSource::GuestSmaps,
            used_kib: 4
        }
    ));
    let mut dirty_struct = pre.clone();
    dirty_struct.used_kib = 4;
    let mut tracker = RootProofTracker::new(pause).unwrap();
    tracker.record_pre_proof(pre.clone()).unwrap();
    assert!(matches!(
        tracker.record_post_proof(dirty_struct),
        Err(SwapProofFailure::NotClean { used_kib: 4, .. })
    ));

    // Invalid capture window and duplicate records fail closed.
    let mut tracker = RootProofTracker::new(pause).unwrap();
    assert!(matches!(
        tracker.record_capture_window(CaptureWindow {
            started_ns: 2_000,
            finished_ns: 1_000
        }),
        Err(SwapProofFailure::InvalidCaptureWindow { .. })
    ));
    tracker.record_pre_proof(pre.clone()).unwrap();
    assert!(tracker.record_pre_proof(pre.clone()).is_err());
    tracker.record_capture_window(window).unwrap();
    tracker.record_post_proof(post).unwrap();
    assert!(tracker
        .record_post_proof(clean_guest_proof(id, mem_size, 7, 1_900))
        .is_err());
}

#[test]
fn root_guard_matches_phase0_evaluate_root_guard() {
    let id = identity();
    let mem_size = PAGE_SIZE;
    let pause = pause_for(id, 3, 100);
    let pre = clean_guest_proof(id, mem_size, 3, 200);
    let post = clean_guest_proof(id, mem_size, 3, 500);
    let window = CaptureWindow {
        started_ns: 300,
        finished_ns: 400,
    };
    let mut tracker = RootProofTracker::new(pause).unwrap();
    tracker.record_pre_proof(pre.clone()).unwrap();
    tracker.record_capture_window(window).unwrap();
    tracker.record_post_proof(post.clone()).unwrap();
    for dirty_fetch in [false, true] {
        tracker.set_dirty_fetch_issued(dirty_fetch);
        let expected = evaluate_root_guard(Some(&pre), Some(&post), window, &pause, dirty_fetch);
        assert_eq!(tracker.evaluate(), expected);
    }
}

#[test]
fn live_split_args_root_rejects_parent_and_dirty_bitmap() {
    let base = LiveSplitArgsRequest {
        role: CaptureRole::Root,
        identity: identity(),
        mem_size: 4 * PAGE_SIZE,
        vmstate: PathBuf::from("/tmp/vmstate"),
        store: PathBuf::from("/tmp/store"),
        parent_stores: Vec::new(),
        fs_root: object_hash(b"tree", b"root"),
        parent_manifest: None,
        dirty_bitmap: None,
        incremental: true,
        defer_land: true,
        hash_threads: None,
        maps_fd: Some(11),
    };
    let args = build_live_split_args(&base).unwrap();
    let rendered: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    for required in [
        "split",
        "--firecracker",
        "--live",
        "--incremental",
        "--defer-land",
    ] {
        assert!(
            rendered.iter().any(|arg| arg == required),
            "missing {required}"
        );
    }
    assert!(rendered.iter().any(|arg| arg == "--maps-fd"));
    assert!(!rendered.iter().any(|arg| arg == "--parent-manifest"));
    assert!(!rendered.iter().any(|arg| arg == "--dirty-bitmap"));
    assert!(!rendered.iter().any(|arg| arg == "--mem-file"));

    let mut with_parent = base.clone();
    with_parent.parent_manifest = Some(object_hash(b"parent", b"x"));
    let error = build_live_split_args(&with_parent).unwrap_err();
    assert!(error.to_string().contains("--parent-manifest"));

    let mut with_dirty = base.clone();
    with_dirty.dirty_bitmap = Some(PathBuf::from("/tmp/dirty.json"));
    let error = build_live_split_args(&with_dirty).unwrap_err();
    assert!(error.to_string().contains("--dirty-bitmap"));

    let mut sync_land = base.clone();
    sync_land.defer_land = false;
    assert!(build_live_split_args(&sync_land).is_err());
    let mut non_incremental = base.clone();
    non_incremental.incremental = false;
    assert!(build_live_split_args(&non_incremental).is_err());

    let diff = LiveSplitArgsRequest {
        role: CaptureRole::Diff,
        parent_manifest: Some(object_hash(b"parent", b"y")),
        dirty_bitmap: Some(PathBuf::from("/tmp/dirty.json")),
        ..base.clone()
    };
    let diff_args: Vec<String> = build_live_split_args(&diff)
        .unwrap()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(diff_args.iter().any(|arg| arg == "--parent-manifest"));
    assert!(diff_args.iter().any(|arg| arg == "--dirty-bitmap"));

    let mut diff_missing_parent = diff.clone();
    diff_missing_parent.parent_manifest = None;
    assert!(build_live_split_args(&diff_missing_parent).is_err());

    let mut zero_threads = base;
    zero_threads.hash_threads = Some(0);
    assert!(build_live_split_args(&zero_threads).is_err());
}

#[test]
fn maps_text_parsers_use_memsnap_tiling_rules() {
    let mem_size = 2 * PAGE_SIZE;
    let maps = synthetic_guest_smaps(mem_size, 0)
        .lines()
        .next()
        .unwrap()
        .to_string();
    let regions = parse_guest_mem_maps_text(&maps, mem_size).unwrap();
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0].file_off, 0);
    assert_eq!(regions[0].len, mem_size);
    let va = parse_guest_mem_maps_va_text(&maps, mem_size).unwrap();
    assert_eq!(va.len(), 1);
    assert_eq!(va[0].vbase, 0x7f00_0000_0000);
    assert!(parse_guest_mem_maps_text(&maps, mem_size + PAGE_SIZE).is_err());
    assert!(parse_guest_mem_maps_text("not maps", mem_size).is_err());
}

#[test]
fn bounded_tail_and_log_read_helpers_are_bounded() {
    let dir = TestDir::new("logs");
    let path = dir.write_file("big.log", &[]);
    let mut content = Vec::new();
    for i in 0..10_000u32 {
        content.push((i % 251) as u8);
    }
    fs::write(&path, &content).unwrap();
    let tail = read_log_tail_bounded(&path, 128).unwrap();
    assert_eq!(tail, content[content.len() - 128..]);
    assert_eq!(read_log_tail_bounded(&path, 0).unwrap(), Vec::<u8>::new());
    assert!(read_log_tail_bounded(&dir.join("missing.log"), 16).is_err());
    assert!(read_log_tail_bounded(dir.path(), 16).is_err());

    let mut bounded = BoundedTail::new(8);
    bounded.push(b"abcdef");
    assert_eq!(bounded.bytes(), b"abcdef");
    assert!(!bounded.truncated());
    bounded.push(b"ghijkl");
    assert_eq!(bounded.bytes(), b"efghijkl");
    assert!(bounded.truncated());
    assert_eq!(bounded.total_bytes(), 12);
    bounded.push(b"0123456789");
    assert_eq!(bounded.bytes(), b"23456789");
    assert_eq!(bounded.total_bytes(), 22);
    assert_eq!(bounded.lossy_string(), "23456789");
    let zero = BoundedTail::new(0);
    assert!(zero.is_empty());
    assert_eq!(MAX_LOG_TAIL_BYTES, 64 * 1024);
}

// ---------------------------------------------------------------------------
// Inherited-fd / piped stdio process foundation
// ---------------------------------------------------------------------------

#[test]
fn inherited_fd_spawn_and_piped_stdio() {
    let _guard = serial_guard();
    let dir = TestDir::new("inherit");
    let source_path = dir.write_file("source.txt", b"hello-fd\n");
    let source = File::open(&source_path).unwrap();
    let script = dir.write_script(
        "reader.sh",
        "/bin/cat <&9\nread line\nprintf 'REPLY:%s\\n' \"$line\"\necho err >&2",
    );
    let spec = ProcessSpec::new("/bin/sh")
        .arg(&script)
        .stdin(StdioSpec::Pipe)
        .stdout(StdioSpec::Pipe)
        .stderr(StdioSpec::Pipe)
        .inherit_fd(source.as_raw_fd(), 9);
    assert!(fd_flags(9).is_none(), "target fd 9 unexpectedly open");
    let source_flags = fd_flags(source.as_raw_fd()).expect("source open");
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn inherited-fd child");
    let mut stdin = supervisor.take_stdin(handle).unwrap().expect("stdin pipe");
    let mut stdout = supervisor
        .take_stdout(handle)
        .unwrap()
        .expect("stdout pipe");
    let mut stderr = supervisor
        .take_stderr(handle)
        .unwrap()
        .expect("stderr pipe");
    stdin.write_all(b"ping\n").unwrap();
    drop(stdin);
    let exit = supervisor
        .wait_exit(handle, Duration::from_secs(5))
        .unwrap()
        .expect("child exit");
    assert!(exit.success(), "exit {exit:?}");
    let mut out = String::new();
    stdout.read_to_string(&mut out).unwrap();
    let mut err = String::new();
    stderr.read_to_string(&mut err).unwrap();
    assert_eq!(out, "hello-fd\nREPLY:ping\n");
    assert_eq!(err, "err\n");
    assert_eq!(supervisor.live_count(), 0);
    assert!(
        fd_flags(9).is_none(),
        "target reservation leaked in parent after spawn"
    );
    assert_eq!(fd_flags(source.as_raw_fd()), Some(source_flags));
    assert_eq!(pread_fd(source.as_raw_fd(), 64), b"hello-fd\n");

    // Validation refusals.
    let bad_target = ProcessSpec::new("/bin/true").inherit_fd(source.as_raw_fd(), 2);
    assert!(bad_target.validate().is_err());
    let dup_target = ProcessSpec::new("/bin/true")
        .inherit_fd(source.as_raw_fd(), 8)
        .inherit_fd(source.as_raw_fd(), 8);
    assert!(dup_target.validate().is_err());
    let collision = ProcessSpec::new("/bin/true")
        .inherit_fd(3, 8)
        .inherit_fd(8, 9);
    assert!(
        collision.validate().is_ok(),
        "source/target permutations are normalized instead of rejected"
    );
    let closed_source = ProcessSpec::new("/bin/true").inherit_fd(99_999, 8);
    assert!(closed_source.validate().is_ok());
    let mut supervisor = ProcessSupervisor::new();
    assert!(supervisor.spawn(&closed_source).is_err());
    assert_eq!(supervisor.live_count(), 0);
    drop(source);
}

fn fd_flags(fd: RawFd) -> Option<RawFd> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    (flags >= 0).then_some(flags)
}

fn open_fd_snapshot() -> BTreeSet<RawFd> {
    (0..512).filter(|&fd| fd_flags(fd).is_some()).collect()
}

fn pread_fd(fd: RawFd, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let read = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, len, 0) };
    assert!(
        read >= 0,
        "pread fd {fd} failed: {}",
        std::io::Error::last_os_error()
    );
    buf.truncate(read as usize);
    buf
}

fn rewind_fd(fd: RawFd) {
    let rc = unsafe { libc::lseek(fd, 0, libc::SEEK_SET) };
    assert_eq!(
        rc,
        0,
        "lseek fd {fd} failed: {}",
        std::io::Error::last_os_error()
    );
}

/// A test-process descriptor placed at an exact low fd number, mirroring a
/// broker-owned `FD_CLOEXEC` source that may collide with child targets.
struct FixedTestFd {
    fd: RawFd,
}

impl FixedTestFd {
    fn install(source: RawFd, target: RawFd) -> Self {
        let existing = unsafe { libc::fcntl(target, libc::F_GETFD) };
        assert!(
            existing < 0,
            "test fd {target} is already open: {}",
            std::io::Error::last_os_error()
        );
        let rc = unsafe { libc::dup2(source, target) };
        assert_eq!(
            rc,
            target,
            "dup2({source}, {target}) failed: {}",
            std::io::Error::last_os_error()
        );
        let flags = unsafe { libc::fcntl(target, libc::F_GETFD) };
        assert!(flags >= 0, "F_GETFD failed for fd {target}");
        let rc = unsafe { libc::fcntl(target, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        assert_eq!(rc, 0, "F_SETFD failed for fd {target}");
        Self { fd: target }
    }

    fn raw(&self) -> RawFd {
        self.fd
    }
}

impl Drop for FixedTestFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

fn create_test_memfd(name: &str, contents: &[u8]) -> File {
    let cname = CString::new(name).expect("memfd name");
    let fd = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            cname.as_ptr() as *const libc::c_char,
            0u32,
        )
    };
    assert!(
        fd >= 0,
        "memfd_create({name:?}) failed: {}",
        std::io::Error::last_os_error()
    );
    let mut file = unsafe { File::from_raw_fd(fd as RawFd) };
    file.write_all(contents).expect("write memfd contents");
    rewind_fd(file.as_raw_fd());
    file
}

fn spawn_capture_pipes(spec: &ProcessSpec) -> (String, String) {
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(spec).expect("spawn capture child");
    let mut stdout = supervisor
        .take_stdout(handle)
        .expect("take stdout")
        .expect("stdout pipe configured");
    let mut stderr = supervisor
        .take_stderr(handle)
        .expect("take stderr")
        .expect("stderr pipe configured");
    let exit = supervisor
        .wait_exit(handle, Duration::from_secs(10))
        .expect("wait child exit")
        .expect("child exited");
    let mut out = Vec::new();
    stdout.read_to_end(&mut out).expect("read child stdout");
    let mut err = Vec::new();
    stderr.read_to_end(&mut err).expect("read child stderr");
    let out = String::from_utf8_lossy(&out).into_owned();
    let err = String::from_utf8_lossy(&err).into_owned();
    assert!(
        exit.success(),
        "child failed: exit={exit:?} stdout={out:?} stderr={err:?}"
    );
    assert_eq!(supervisor.live_count(), 0);
    (out, err)
}

fn fd_scan_script_body() -> &'static str {
    "i=3\nwhile [ \"$i\" -le 64 ]; do\n  if [ -e \"/proc/self/fd/$i\" ]; then printf 'OPEN:%s\\n' \"$i\"; fi\n  i=$((i + 1))\ndone\n"
}

fn parse_open_fds(stdout: &str) -> BTreeSet<RawFd> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("OPEN:"))
        .map(|value| value.parse::<RawFd>().expect("fd number"))
        .collect()
}

fn baseline_child_open_fds() -> BTreeSet<RawFd> {
    let body = format!("set -e\n{}", fd_scan_script_body());
    let spec = ProcessSpec::new("/bin/bash")
        .arg("-c")
        .arg(body)
        .stdout(StdioSpec::Pipe)
        .stderr(StdioSpec::Pipe);
    let (stdout, stderr) = spawn_capture_pipes(&spec);
    assert_eq!(stderr, "");
    parse_open_fds(&stdout)
}

#[test]
fn inherited_fd_swap_collision_preserves_sources_and_parent_descriptors() {
    let _guard = serial_guard();
    let dir = TestDir::new("inherit-swap");
    let source10_path = dir.write_file("source10.txt", b"SRC10\n");
    let source11_path = dir.write_file("source11.txt", b"SRC11\n");
    let source10 = File::open(&source10_path).unwrap();
    let source11 = File::open(&source11_path).unwrap();
    let baseline = baseline_child_open_fds();
    let slot10 = FixedTestFd::install(source10.as_raw_fd(), 10);
    let slot11 = FixedTestFd::install(source11.as_raw_fd(), 11);

    let body = format!(
        "set -e\nprintf 'T10:'\ncat <&10\nprintf 'T11:'\ncat <&11\n{}",
        fd_scan_script_body()
    );
    let spec = ProcessSpec::new("/bin/bash")
        .arg("-c")
        .arg(body)
        .stdout(StdioSpec::Pipe)
        .stderr(StdioSpec::Pipe)
        .inherit_fd(slot10.raw(), 11)
        .inherit_fd(slot11.raw(), 10);
    let (stdout, stderr) = spawn_capture_pipes(&spec);
    assert_eq!(stderr, "");
    assert!(
        stdout.starts_with("T10:SRC11\nT11:SRC10\n"),
        "unexpected swap output: {stdout:?}"
    );
    let mut expected_open = baseline;
    expected_open.extend([10, 11]);
    assert_eq!(
        parse_open_fds(&stdout),
        expected_open,
        "normalized sources leaked into child: {stdout:?}"
    );
    for (slot, expected) in [
        (&slot10, b"SRC10\n".as_slice()),
        (&slot11, b"SRC11\n".as_slice()),
    ] {
        assert_eq!(pread_fd(slot.raw(), 64), expected);
        let flags = fd_flags(slot.raw()).expect("parent source still open");
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "parent source flags changed");
    }
}

#[test]
fn inherited_fd_four_pair_layouts_permute_without_clobbering() {
    let _guard = serial_guard();
    let dir = TestDir::new("inherit-perm");
    let memfd = create_test_memfd("guest_mem", b"MEMFD\n");
    let maps = File::open(dir.write_file("maps.txt", b"MAPS\n")).unwrap();
    let pagemap = File::open(dir.write_file("pagemap.bin", b"PAGEMAP\n")).unwrap();
    let smaps = File::open(dir.write_file("smaps.txt", b"SMAPS\n")).unwrap();
    let slot10 = FixedTestFd::install(memfd.as_raw_fd(), 10);
    let slot11 = FixedTestFd::install(maps.as_raw_fd(), 11);
    let slot12 = FixedTestFd::install(pagemap.as_raw_fd(), 12);
    let slot13 = FixedTestFd::install(smaps.as_raw_fd(), 13);
    let slots = [&slot10, &slot11, &slot12, &slot13];
    let payloads: [&[u8]; 4] = [b"MEMFD\n", b"MAPS\n", b"PAGEMAP\n", b"SMAPS\n"];

    let mut permutations = Vec::new();
    for a in 0..4 {
        for b in 0..4 {
            if b == a {
                continue;
            }
            for c in 0..4 {
                if c == a || c == b {
                    continue;
                }
                for d in 0..4 {
                    if d == a || d == b || d == c {
                        continue;
                    }
                    permutations.push([a, b, c, d]);
                }
            }
        }
    }
    assert_eq!(permutations.len(), 24);

    for permutation in permutations {
        for slot in slots {
            rewind_fd(slot.raw());
        }
        let targets = [10, 11, 12, 13];
        let mut spec = ProcessSpec::new("/bin/bash")
            .arg("-c")
            .arg(
                "set -e\nprintf 'T10:'\ncat <&10\nprintf 'T11:'\ncat <&11\n\
                 printf 'T12:'\ncat <&12\nprintf 'T13:'\ncat <&13",
            )
            .stdout(StdioSpec::Pipe)
            .stderr(StdioSpec::Pipe);
        let mut expected = String::new();
        for (target, &source_index) in targets.iter().zip(permutation.iter()) {
            spec = spec.inherit_fd(10 + source_index as RawFd, *target);
            expected.push_str(&format!(
                "T{target}:{}",
                String::from_utf8_lossy(payloads[source_index])
            ));
        }
        let (stdout, stderr) = spawn_capture_pipes(&spec);
        assert_eq!(stderr, "", "permutation {permutation:?}");
        assert_eq!(stdout, expected, "permutation {permutation:?}");
        for (index, slot) in slots.iter().enumerate() {
            assert_eq!(
                pread_fd(slot.raw(), 64),
                payloads[index],
                "parent source fd was modified for permutation {permutation:?}"
            );
            let flags = fd_flags(slot.raw()).expect("parent source still open");
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
        }
    }
}

#[test]
fn inherited_fd_multiple_and_duplicate_sources() {
    let _guard = serial_guard();
    let dir = TestDir::new("inherit-dup");
    let alpha = File::open(dir.write_file("alpha.txt", b"ALPHA\n")).unwrap();
    let beta = File::open(dir.write_file("beta.txt", b"BETA\n")).unwrap();
    let baseline = baseline_child_open_fds();
    let slot10 = FixedTestFd::install(alpha.as_raw_fd(), 10);
    let slot11 = FixedTestFd::install(beta.as_raw_fd(), 11);

    // fd 10 maps to its own target and is duplicated to target 11; fd 11 is
    // also another pair's target and is duplicated to targets 12 and 13.
    let mappings = [
        (slot10.raw(), 10, b"ALPHA\n".as_slice()),
        (slot10.raw(), 11, b"ALPHA\n".as_slice()),
        (slot11.raw(), 12, b"BETA\n".as_slice()),
        (slot11.raw(), 13, b"BETA\n".as_slice()),
    ];
    for &(_, target, expected) in &mappings {
        rewind_fd(slot10.raw());
        rewind_fd(slot11.raw());
        let body = format!("set -e\ncat <&{target}\n{}", fd_scan_script_body());
        let spec = ProcessSpec::new("/bin/bash")
            .arg("-c")
            .arg(body)
            .stdout(StdioSpec::Pipe)
            .stderr(StdioSpec::Pipe)
            .inherit_fd(mappings[0].0, mappings[0].1)
            .inherit_fd(mappings[1].0, mappings[1].1)
            .inherit_fd(mappings[2].0, mappings[2].1)
            .inherit_fd(mappings[3].0, mappings[3].1);
        let (stdout, stderr) = spawn_capture_pipes(&spec);
        assert_eq!(stderr, "");
        let expected_text = String::from_utf8_lossy(expected);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines.first().copied(), Some(expected_text.trim_end()));
        let mut expected_open = baseline.clone();
        expected_open.extend([10, 11, 12, 13]);
        assert_eq!(
            parse_open_fds(&stdout),
            expected_open,
            "target fd set mismatch: {stdout:?}"
        );
    }
    for (slot, expected) in [
        (&slot10, b"ALPHA\n".as_slice()),
        (&slot11, b"BETA\n".as_slice()),
    ] {
        assert_eq!(pread_fd(slot.raw(), 64), expected);
        let flags = fd_flags(slot.raw()).expect("parent source still open");
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }
}

#[test]
fn inherited_fd_invalid_targets_and_spawn_failure_cleanup() {
    let _guard = serial_guard();
    let dir = TestDir::new("inherit-fail");
    let source_path = dir.write_file("source.txt", b"PAYLOAD\n");
    let source = File::open(&source_path).unwrap();
    for bad_target in [2, 1, 0, -1] {
        assert!(ProcessSpec::new("/bin/true")
            .inherit_fd(source.as_raw_fd(), bad_target)
            .validate()
            .is_err());
    }
    assert!(ProcessSpec::new("/bin/true")
        .inherit_fd(-1, 8)
        .validate()
        .is_err());
    assert!(ProcessSpec::new("/bin/true")
        .inherit_fd(source.as_raw_fd(), 8)
        .inherit_fd(source.as_raw_fd(), 8)
        .validate()
        .is_err());
    assert!(ProcessSpec::new("/bin/true")
        .inherit_fd(source.as_raw_fd(), 10)
        .inherit_fd(source.as_raw_fd(), 11)
        .validate()
        .is_ok());
    assert!(ProcessSpec::new("/bin/true")
        .inherit_fd(source.as_raw_fd(), 10)
        .inherit_fd(10, 11)
        .validate()
        .is_ok());

    let mut supervisor = ProcessSupervisor::new();
    let before = open_fd_snapshot();
    let closed = ProcessSpec::new("/bin/true")
        .inherit_fd(99_999, 8)
        .stdout(StdioSpec::Pipe)
        .stderr(StdioSpec::Pipe);
    assert!(matches!(
        supervisor.spawn(&closed),
        Err(ProcessError::SpawnFailed { .. })
    ));
    assert_eq!(supervisor.live_count(), 0);
    assert_eq!(
        open_fd_snapshot(),
        before,
        "closed-source spawn failure leaked normalized fds"
    );

    let missing = ProcessSpec::new(dir.join("missing-program"))
        .inherit_fd(source.as_raw_fd(), 10)
        .inherit_fd(source.as_raw_fd(), 11)
        .stdout(StdioSpec::Pipe)
        .stderr(StdioSpec::Pipe);
    let before = open_fd_snapshot();
    let missing_result = supervisor.spawn(&missing);
    assert!(
        matches!(missing_result, Err(ProcessError::SpawnFailed { .. })),
        "unexpected missing-program spawn result: {missing_result:?}"
    );
    assert_eq!(supervisor.live_count(), 0);
    assert_eq!(
        open_fd_snapshot(),
        before,
        "exec failure leaked normalized fds"
    );
    assert_eq!(pread_fd(source.as_raw_fd(), 64), b"PAYLOAD\n");

    let mixed = ProcessSpec::new("/bin/true")
        .inherit_fd(source.as_raw_fd(), 10)
        .inherit_fd(99_998, 11);
    let before = open_fd_snapshot();
    assert!(matches!(
        supervisor.spawn(&mixed),
        Err(ProcessError::SpawnFailed { .. })
    ));
    assert_eq!(supervisor.live_count(), 0);
    assert_eq!(
        open_fd_snapshot(),
        before,
        "partial normalization failure leaked fds"
    );
    assert_eq!(pread_fd(source.as_raw_fd(), 64), b"PAYLOAD\n");
}

fn inflate_guest_smaps_swap(text: &str) -> String {
    let mut out = String::new();
    let mut in_guest = false;
    let mut changed = 0usize;
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        let is_header = first.split_once('-').is_some_and(|(lo, hi)| {
            !lo.is_empty()
                && !hi.is_empty()
                && lo.chars().all(|c| c.is_ascii_hexdigit())
                && hi.chars().all(|c| c.is_ascii_hexdigit())
        });
        if is_header {
            in_guest = line.contains("memfd:guest_mem");
        } else if in_guest && line.starts_with("Swap:") {
            out.push_str("Swap: 4 kB\n");
            changed += 1;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    assert!(changed > 0, "no guest_mem Swap line in smaps");
    out
}

#[test]
fn inherited_fd_real_prefault_four_fd_collision_layouts() {
    let _guard = serial_guard();
    let dir = TestDir::new("inherit-prefault");
    let mem_size = 16 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(
        &mut supervisor,
        &dir,
        mem_size,
        &[(0, 0x11), (3, 0x33), (9, 0x99)],
    );
    let guest = BrokeredGuestMem::broker(&helper_id, mem_size).expect("broker guest mem");
    let mut proc = BrokeredProcFds::broker(&helper_id).expect("broker proc fds");
    proc.rewind_smaps().expect("rewind broker smaps");
    let smaps_text = proc
        .read_smaps_bounded(4 * 1024 * 1024)
        .expect("read broker smaps");
    let inflated = inflate_guest_smaps_swap(&smaps_text);
    let smaps_path = dir.write_file("inflated.smaps", inflated.as_bytes());
    let smaps_file = File::open(&smaps_path).unwrap();
    let proc_root = dir.join("fake-proc");
    fs::create_dir_all(&proc_root).unwrap();
    fs::write(
        proc_root.join("meminfo"),
        b"SwapTotal: 1048576 kB\nSwapFree: 0 kB\n",
    )
    .unwrap();

    let role_fds = [
        guest.memfd_fd(),
        guest.maps_fd(),
        proc.pagemap_fd(),
        smaps_file.as_raw_fd(),
    ];
    let layouts: [([usize; 4], &str); 3] = [
        ([0, 1, 2, 3], "identity"),
        ([1, 2, 3, 0], "cyclic"),
        ([3, 2, 1, 0], "reversed"),
    ];
    for (slots_for_role, label) in layouts {
        for &role_fd in &role_fds {
            rewind_fd(role_fd);
        }
        let mut fixed = Vec::new();
        for (role_index, &slot) in slots_for_role.iter().enumerate() {
            fixed.push(FixedTestFd::install(
                role_fds[role_index],
                10 + slot as RawFd,
            ));
        }
        let source_for = |role: usize| 10 + slots_for_role[role] as RawFd;
        let spec = ProcessSpec::new(MEMSNAP_BIN)
            .args(["prefault-plan", "--firecracker"])
            .arg("--pid")
            .arg(helper_id.pid.to_string())
            .arg("--memfd-fd")
            .arg(MEMFD_CHILD_FD.to_string())
            .arg("--maps-fd")
            .arg(MAPS_CHILD_FD.to_string())
            .arg("--mem-size")
            .arg(mem_size.to_string())
            .arg("--pagemap-fd")
            .arg(PAGEMAP_CHILD_FD.to_string())
            .arg("--smaps-fd")
            .arg(SMAPS_CHILD_FD.to_string())
            .env("AGENTVFS_PREFAULT_PROC_ROOT", proc_root.as_os_str())
            .env("AGENTVFS_PREFAULT_MAX_MIB", "64")
            .env("AGENTVFS_PREFAULT_SWAP_FLOOR_MIB", "0")
            .stdin(StdioSpec::Null)
            .stdout(StdioSpec::Pipe)
            .stderr(StdioSpec::Pipe)
            .inherit_fd(source_for(0), MEMFD_CHILD_FD)
            .inherit_fd(source_for(1), MAPS_CHILD_FD)
            .inherit_fd(source_for(2), PAGEMAP_CHILD_FD)
            .inherit_fd(source_for(3), SMAPS_CHILD_FD);
        let (stdout, stderr) = spawn_capture_pipes(&spec);
        assert!(
            stderr.contains("proof=swap-in-use"),
            "layout {label} did not reach the four-fd census: stderr={stderr:?}"
        );
        let plan: PrefaultPlanV1 = serde_json::from_str(&stdout).unwrap_or_else(|error| {
            panic!("layout {label}: invalid prefault plan {stdout:?}: {error}")
        });
        plan.validate().expect("prefault plan validates");
        drop(fixed);
    }

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
}

// ---------------------------------------------------------------------------
// Test process / fake memsnap / mock FC API helpers
// ---------------------------------------------------------------------------

const FAKE_CAPTURED_HASH: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn fake_hash() -> Hash {
    hex_to_hash_strict(FAKE_CAPTURED_HASH).expect("fake hash")
}

fn assert_gone(identity: &FcProcessIdentity) {
    assert!(
        wait_until(Duration::from_secs(3), || {
            matches!(
                observe_process(identity),
                Ok(ProcessObservation::Gone | ProcessObservation::PidReused { .. })
            )
        }),
        "process leaked: {identity:?} observed {:?}",
        observe_process(identity)
    );
}

fn process_group_alive(pgid: u32) -> bool {
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn assert_script_pid_gone(pid: u32) {
    assert!(
        wait_until(Duration::from_secs(3), || {
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }),
        "background process {pid} leaked"
    );
}

struct MockHttpServer {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    handle: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(dir: &TestDir, name: &str, replies: Vec<(u16, Vec<u8>)>) -> Self {
        let socket = dir.join(name);
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind mock HTTP socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_thread = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut served = 0usize;
            while served < replies.len() && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        let mut header_end = None;
                        let mut content_length = 0usize;
                        loop {
                            if header_end.is_none() {
                                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos);
                                    let head = String::from_utf8_lossy(&raw[..pos]).to_string();
                                    for line in head.lines().skip(1) {
                                        if let Some((key, value)) = line.split_once(':') {
                                            if key.trim().eq_ignore_ascii_case("content-length") {
                                                content_length = value.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(pos) = header_end {
                                if raw.len() >= pos + 4 + content_length {
                                    break;
                                }
                            }
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => raw.extend_from_slice(&buf[..n]),
                                Err(_) => break,
                            }
                        }
                        requests_thread.lock().unwrap().push(raw);
                        let (status, body) = &replies[served];
                        let reason = match *status {
                            200 => "OK",
                            204 => "No Content",
                            500 => "Internal Server Error",
                            _ => "Status",
                        };
                        let head = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                        served += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            socket,
            requests,
            handle: Some(handle),
        }
    }

    fn path(&self) -> &Path {
        &self.socket
    }

    fn join(mut self) -> Vec<Vec<u8>> {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let out = self.requests.lock().unwrap().clone();
        out
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn dirty_log_json(mem_size: u64, base_gpa: u64, bitmap_hex: &str) -> Vec<u8> {
    format!(
        "{{\"slots\":[{{\"slot_id\":0,\"base_gpa\":{base_gpa},\"size\":{mem_size},\"bitmap_hex\":\"{bitmap_hex}\"}}],\"page_size\":4096}}"
    )
    .into_bytes()
}

fn spawn_memfd_helper(
    supervisor: &mut ProcessSupervisor,
    dir: &TestDir,
    mem_size: u64,
    pages: &[(usize, u8)],
) -> (
    agentvfs::sandbox_runtime_process::ProcessHandle,
    FcProcessIdentity,
) {
    let ready = dir.join("helper.ready");
    let _ = fs::remove_file(&ready);
    let pages_arg = pages
        .iter()
        .map(|(slot, byte)| format!("{slot}:{byte}"))
        .collect::<Vec<_>>()
        .join(",");
    let exe = std::env::current_exe().expect("current test binary");
    let spec = ProcessSpec::new(exe)
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "capture_memfd_helper",
        ])
        .env("AGENTVFS_CAPTURE_HELPER", "1")
        .env("AGENTVFS_CAPTURE_READY", &ready)
        .env("AGENTVFS_CAPTURE_MEM_SIZE", mem_size.to_string())
        .env("AGENTVFS_CAPTURE_PAGES", pages_arg)
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::File(dir.join("helper.out")))
        .stderr(StdioSpec::File(dir.join("helper.err")));
    let handle = supervisor.spawn(&spec).expect("spawn memfd helper");
    let ready_probe = ready.clone();
    let ready_result = supervisor.wait_ready(
        handle,
        &ReadyPolicy::new(10_000, "capture-memfd-helper").with_poll_interval_ms(5),
        move || ready_probe.exists(),
    );
    if let Err(error) = ready_result {
        let err = fs::read_to_string(dir.join("helper.err")).unwrap_or_default();
        let out = fs::read_to_string(dir.join("helper.out")).unwrap_or_default();
        panic!("memfd helper not ready: {error}; stdout={out:?} stderr={err:?}");
    }
    (handle, handle.identity)
}

/// Ignored helper test run in a child copy of this test binary: create a
/// `memfd:guest_mem` mapping tiled to `mem_size`, fill requested pages, write
/// the ready marker, and sleep until the parent kills the process group.
#[test]
#[ignore]
fn capture_memfd_helper() {
    if std::env::var_os("AGENTVFS_CAPTURE_HELPER").is_none() {
        return;
    }
    let size: u64 = std::env::var("AGENTVFS_CAPTURE_MEM_SIZE")
        .expect("mem size env")
        .parse()
        .expect("mem size");
    let ready = std::env::var("AGENTVFS_CAPTURE_READY").expect("ready env");
    let name = CString::new("guest_mem").unwrap();
    let fd = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            name.as_ptr() as *const libc::c_char,
            0u32,
        )
    };
    assert!(
        fd >= 0,
        "memfd_create failed: {}",
        std::io::Error::last_os_error()
    );
    let fd = fd as libc::c_int;
    let rc = unsafe { libc::ftruncate(fd, size as libc::off_t) };
    assert_eq!(rc, 0, "ftruncate failed");
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(addr, libc::MAP_FAILED, "mmap failed");
    let map = unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, size as usize) };
    if let Ok(spec) = std::env::var("AGENTVFS_CAPTURE_PAGES") {
        for item in spec.split(',').filter(|part| !part.is_empty()) {
            let (slot, byte) = item.split_once(':').expect("slot:byte");
            let slot: usize = slot.parse().expect("slot");
            let byte: u8 = byte.parse().expect("byte");
            let start = slot * PAGE_SIZE as usize;
            assert!(start + PAGE_SIZE as usize <= map.len(), "page out of range");
            map[start..start + PAGE_SIZE as usize].fill(byte);
        }
    }
    fs::write(&ready, b"ready").expect("write ready marker");
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

fn brewed_tail_hash(vmstate: &[u8]) -> Hash {
    let mut body = (vmstate.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(vmstate);
    object_hash(MTAIL_TAG, &body)
}

fn capture_timeouts_for_tests() -> CaptureTimeouts {
    CaptureTimeouts {
        capture_ms: 10_000,
        land_ms: 10_000,
        abort_ms: 2_000,
        prefault_ms: 10_000,
        dirty_fetch_ms: 5_000,
        kill_grace_ms: 2_000,
        poll_interval_ms: 5,
    }
}

#[allow(clippy::too_many_arguments)]
fn root_request(
    op_id: &str,
    identity: FcProcessIdentity,
    mem_size: u64,
    fs_root: Hash,
    vmstate: &Path,
    store: &Path,
    work_dir: &Path,
    dirty_mode: DirtyMode,
    timeouts: CaptureTimeouts,
    stderr_log: Option<PathBuf>,
) -> agentvfs::sandbox_runtime_capture::RootCaptureRequest {
    agentvfs::sandbox_runtime_capture::RootCaptureRequest {
        operation_id: OperationId::new(op_id).unwrap(),
        identity,
        pause_seq: 1,
        paused_at_ns: monotonic_now_ns(),
        mem_size,
        fs_root,
        vmstate: vmstate.to_path_buf(),
        store: store.to_path_buf(),
        memsnap_binary: PathBuf::from(MEMSNAP_BIN),
        work_dir: work_dir.to_path_buf(),
        dirty_mode,
        timeouts,
        hash_threads: Some(1),
        stderr_log,
    }
}

fn read_brokered_memfd(identity: FcProcessIdentity, mem_size: u64) -> Vec<u8> {
    let broker = BrokeredGuestMem::broker(&identity, mem_size).expect("broker guest mem");
    let mut bytes = vec![0u8; mem_size as usize];
    broker
        .memfd()
        .read_exact_at(&mut bytes, 0)
        .expect("read brokered memfd");
    bytes
}

fn join_manifest_bytes(store: &Path, manifest: &Hash) -> Vec<u8> {
    let dir = TestDir::new("join");
    let out_path = dir.join("joined.mem");
    let out = File::create(&out_path).expect("create join output");
    let mem = MemStore::open(store).expect("open store for join");
    join_firecracker(&mem, manifest, &out).expect("join firecracker memory");
    drop(out);
    fs::read(&out_path).expect("read joined memory")
}

// ---------------------------------------------------------------------------
// Real memfd broker / per-VM swap proof / root capture / diff capture
// ---------------------------------------------------------------------------

#[test]
fn real_memfd_broker_and_guest_smaps_proof() {
    let _guard = serial_guard();
    let dir = TestDir::new("broker");
    let mem_size = 8 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(
        &mut supervisor,
        &dir,
        mem_size,
        &[(0, 0x11), (1, 0x22), (5, 0x55), (7, 0x77)],
    );
    let broker = BrokeredGuestMem::broker(&helper_id, mem_size).expect("broker guest_mem");
    assert_eq!(broker.identity(), helper_id);
    assert_eq!(broker.mem_size(), mem_size);
    assert_eq!(broker.regions().len(), 1);
    assert_eq!(broker.regions()[0].file_off, 0);
    assert_eq!(broker.regions()[0].len, mem_size);
    assert_eq!(broker.regions_va().len(), 1);
    assert!(broker.maps_text().contains("/memfd:guest_mem (deleted)"));
    assert_eq!(broker.memfd().metadata().unwrap().len(), mem_size);
    assert_eq!(broker.memfd().metadata().unwrap().ino(), broker.inode());
    let bytes = read_brokered_memfd(helper_id, mem_size);
    for (slot, fill) in [(0usize, 0x11u8), (1, 0x22), (5, 0x55), (7, 0x77)] {
        let start = slot * PAGE_SIZE as usize;
        assert!(bytes[start..start + PAGE_SIZE as usize]
            .iter()
            .all(|byte| *byte == fill));
    }
    assert!(BrokeredGuestMem::broker(&helper_id, mem_size + PAGE_SIZE).is_err());

    // Identity-bound proc fds + per-VM guest_mem smaps swap proof.
    let mut proc_fds = BrokeredProcFds::broker(&helper_id).expect("broker proc fds");
    let smaps = proc_fds
        .read_smaps_bounded(16 * 1024 * 1024)
        .expect("read smaps");
    assert!(smaps.contains("/memfd:guest_mem (deleted)"));
    assert!(smaps.contains("Swap:"));
    drop(proc_fds);

    let observed = monotonic_now_ns();
    let proof = observe_guest_smaps_swap_proof(
        RootProofPhase::PreCapture,
        &helper_id,
        mem_size,
        3,
        observed,
    )
    .expect("guest smaps proof");
    assert_eq!(proof.source, SwapProofSource::GuestSmaps);
    assert_eq!(proof.identity, helper_id);
    assert_eq!(proof.pause_seq, 3);
    assert_eq!(proof.used_kib, 0);
    assert!(proof.vmas.unwrap_or(0) >= 1);
    assert_eq!(proof.observed_at_ns, observed);
    let global_swap_used_kib = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            let total = text
                .lines()
                .find(|line| line.starts_with("SwapTotal:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse::<u64>().ok())?;
            let free = text
                .lines()
                .find(|line| line.starts_with("SwapFree:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse::<u64>().ok())?;
            Some(total.saturating_sub(free))
        })
        .unwrap_or(0);
    eprintln!(
        "real swap evidence: global_swap_used_kib={global_swap_used_kib} guest_swap_used_kib={} guest_vmas={}",
        proof.used_kib,
        proof.vmas.unwrap_or(0)
    );

    // Invalid identity observation and zero pause seq fail closed.
    assert!(matches!(
        observe_guest_smaps_swap_proof(
            RootProofPhase::PreCapture,
            &helper_id,
            mem_size,
            0,
            observed
        ),
        Err(CaptureError::SwapProofUnavailable {
            failure: SwapProofFailure::InvalidProof { .. },
            ..
        })
    ));
    let bogus = FcProcessIdentity {
        pid: helper_id.pid,
        start_time_ticks: helper_id.start_time_ticks + 1,
    };
    let rejected =
        observe_guest_smaps_swap_proof(RootProofPhase::PreCapture, &bogus, mem_size, 3, observed)
            .unwrap_err();
    assert!(matches!(
        rejected,
        CaptureError::SwapProofUnavailable {
            failure: SwapProofFailure::StartTimeMismatch { .. },
            ..
        }
    ));

    // pidfd broker helpers: verified pidfd opens and duplicates the memfd.
    let pidfd = open_verified_pidfd(&helper_id).expect("verified pidfd");
    let mut fdno = None;
    for entry in fs::read_dir(format!("/proc/{}/fd", helper_id.pid)).unwrap() {
        let entry = entry.unwrap();
        if let Ok(target) = fs::read_link(entry.path()) {
            if target.to_string_lossy() == "/memfd:guest_mem (deleted)" {
                fdno = entry.file_name().to_string_lossy().parse::<i32>().ok();
                break;
            }
        }
    }
    let fdno = fdno.expect("helper memfd in /proc/fd");
    let dup = pidfd_getfd(pidfd.as_raw_fd(), fdno, helper_id.pid).expect("pidfd_getfd");
    let dup_file = File::from(dup);
    assert_eq!(dup_file.metadata().unwrap().len(), mem_size);
    drop(dup_file);
    drop(pidfd);

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn real_root_capture_dirty_settle_land_and_abort() {
    let _guard = serial_guard();
    let dir = TestDir::new("root");
    let mem_size = 16 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(
        &mut supervisor,
        &dir,
        mem_size,
        &[(0, 0xa1), (1, 0xb2), (5, 0xc3), (11, 0xd4), (15, 0xe5)],
    );
    let store = dir.init_store("store");
    let vmstate_bytes = b"firecracker-state-only-vmstate-root-test";
    let vmstate = dir.write_file("root.vmstate", vmstate_bytes);
    let fs_root = object_hash(b"tree", b"root-tree");
    let timeouts = capture_timeouts_for_tests();
    let request = root_request(
        "op-root-1",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Union,
        timeouts,
        Some(dir.join("root.stderr.log")),
    );

    // Dirty baseline fetch mock: one slot, pages 0 and 2 marked dirty.
    let dirty_mask = "0500000000000000";
    let server = MockHttpServer::start(
        &dir,
        "fc.sock",
        vec![(200, dirty_log_json(mem_size, 0, dirty_mask))],
    );
    let mut verified = capture_root_live(&request).expect("root capture verified");
    assert_eq!(verified.capture_state(), CaptureState::Captured);
    assert_eq!(verified.interval().identity, helper_id);
    assert_eq!(verified.interval().pause_seq, 1);
    assert_eq!(verified.meta().manifest_depth, 0);
    assert_eq!(verified.meta().shape, ManifestShape::RootDense);
    assert_eq!(verified.meta().fs_root, fs_root);
    assert_eq!(verified.meta().tail_hash, brewed_tail_hash(vmstate_bytes));
    assert!(verified.interval().brackets_capture());
    assert!(verified.meta().capture_started_ns <= verified.meta().capture_finished_ns);
    let child_id = verified.child_identity();

    // Dirty baseline is one-shot; second call fails before any HTTP request.
    let dirty_log = verified
        .settle_dirty_baseline(server.path(), None)
        .expect("settle dirty baseline");
    assert_eq!(dirty_log.slots.len(), 1);
    let broker = BrokeredGuestMem::broker(&helper_id, mem_size).unwrap();
    let present = dirty_log
        .decode_present(broker.regions(), mem_size)
        .expect("decode dirty log");
    assert!(present[0]);
    assert!(!present[1]);
    assert!(present[2]);
    assert_eq!(present.iter().filter(|present| **present).count(), 2);
    let second = verified
        .settle_dirty_baseline(server.path(), None)
        .unwrap_err();
    assert!(second.to_string().contains("one-shot"), "{second}");
    assert_eq!(
        verified.dirty_baseline_state(),
        &agentvfs::sandbox_runtime_capture::DirtyBaselineState::Settled
    );
    let requests = server.join();
    assert_eq!(requests.len(), 1);
    assert!(String::from_utf8_lossy(&requests[0]).starts_with("GET /vm/guest-dirty-log "));

    let gate = verified.resume_gate().expect("normal resume gate");
    assert!(!gate.retained_capture_only);
    assert!(!gate.blocked_subsequent_boundaries);
    let resumed_at = monotonic_now_ns();
    verified.mark_resumed(resumed_at).expect("mark resumed");
    assert!(verified.is_resumed());
    let expected = verified.artifact_ref();
    let receipt = verified.land(&expected, None).expect("root land");
    assert!(!receipt.forced);
    assert_eq!(receipt.manifest, expected.manifest);
    assert_eq!(receipt.manifest_depth, 0);
    assert_eq!(receipt.version, MANIFEST_VERSION_FC);
    assert_eq!(receipt.parent, None);
    assert_eq!(receipt.fs_root, fs_root);
    assert_eq!(receipt.tail_hash, brewed_tail_hash(vmstate_bytes));
    assert_eq!(receipt.page_count, mem_size / PAGE_SIZE);
    assert!(receipt.closure_records > 0);
    assert_eq!(receipt.root_interval.as_ref(), Some(verified.interval()));
    assert_eq!(verified.capture_state(), CaptureState::Landed);
    assert_gone(&child_id);
    assert!(!process_group_alive(child_id.pid));

    // Direct manifest validation agrees and the landed memory joins back to
    // the exact bytes of the brokered guest_mem memfd.
    let expectation = ManifestExpectation {
        manifest: expected.manifest,
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash: brewed_tail_hash(vmstate_bytes),
    };
    let validation = validate_landed_manifest(&store, &expectation).expect("validate manifest");
    assert_eq!(validation.version, MANIFEST_VERSION_FC);
    assert_eq!(validation.depth, 0);
    assert_eq!(validation.parent, None);
    assert!(validation.closure_records > 0);
    let landed = join_manifest_bytes(&store, &expected.manifest);
    assert_eq!(landed, read_brokered_memfd(helper_id, mem_size));

    // Safe pre-land abort of a second root capture: no manifest, no landed
    // line, no leaked child.
    let store2 = dir.init_store("store-abort");
    let vmstate2 = dir.write_file("abort.vmstate", b"root-abort-vmstate-bytes");
    let request2 = agentvfs::sandbox_runtime_capture::RootCaptureRequest {
        operation_id: OperationId::new("op-root-abort").unwrap(),
        identity: helper_id,
        pause_seq: 2,
        paused_at_ns: monotonic_now_ns(),
        mem_size,
        fs_root: object_hash(b"tree", b"root-abort-tree"),
        vmstate: vmstate2.clone(),
        store: store2.clone(),
        memsnap_binary: PathBuf::from(MEMSNAP_BIN),
        work_dir: dir.path().to_path_buf(),
        dirty_mode: DirtyMode::Mincore,
        timeouts,
        hash_threads: Some(1),
        stderr_log: None,
    };
    let mut verified2 = capture_root_live(&request2).expect("second root capture");
    let child2 = verified2.child_identity();
    let abort = verified2
        .abort_before_land(None)
        .expect("safe pre-land abort");
    assert!(!abort.already_exited);
    assert!(!abort.already_discarded);
    assert!(!abort.forced_kill);
    assert!(!abort.store_mutated);
    assert_eq!(abort.exit.map(|exit| exit.success()), Some(true));
    assert_eq!(verified2.capture_state(), CaptureState::Discarded);
    assert_gone(&child2);
    assert!(!process_group_alive(child2.pid));
    let expectation2 = ManifestExpectation {
        manifest: verified2.artifact_ref().manifest,
        fs_root: request2.fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash: brewed_tail_hash(b"root-abort-vmstate-bytes"),
    };
    assert!(validate_landed_manifest(&store2, &expectation2).is_err());
    let idempotent = verified2.abort_before_land(None).expect("idempotent abort");
    assert!(idempotent.already_discarded);
    assert!(!idempotent.store_mutated);

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn real_parented_diff_sparse_and_prefault_evidence() {
    let _guard = serial_guard();
    let dir = TestDir::new("diff");
    let mem_size = 16 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(
        &mut supervisor,
        &dir,
        mem_size,
        &[(0, 0x11), (3, 0x33), (9, 0x99)],
    );
    let store = dir.init_store("store");
    let timeouts = capture_timeouts_for_tests();
    let parent_vmstate_bytes = b"parent-vmstate";
    let parent_vmstate = dir.write_file("parent.vmstate", parent_vmstate_bytes);
    let parent_fs = object_hash(b"tree", b"parent-tree");
    let parent_request = root_request(
        "op-parent-root",
        helper_id,
        mem_size,
        parent_fs,
        &parent_vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        timeouts,
        None,
    );
    let mut parent_capture = capture_root_live(&parent_request).expect("parent root capture");
    let parent_gate = parent_capture.resume_gate().expect("parent resume gate");
    assert!(!parent_gate.retained_capture_only);
    parent_capture
        .mark_resumed(monotonic_now_ns())
        .expect("mark parent resumed");
    let parent_expected = parent_capture.artifact_ref();
    let parent_receipt = parent_capture
        .land(&parent_expected, None)
        .expect("parent land");
    assert_eq!(parent_receipt.manifest_depth, 0);
    let parent_manifest = parent_receipt.manifest;
    assert_gone(&parent_capture.child_identity());

    // Real memsnap prefault-plan over the paused helper: the per-VM guest
    // smaps proof is clean (global swap may be nonzero).
    let prefault_request = PrefaultRequest {
        operation_id: OperationId::new("op-prefault").unwrap(),
        identity: helper_id,
        mem_size,
        parent_manifest,
        store: store.clone(),
        parent_stores: Vec::new(),
        memsnap_binary: PathBuf::from(MEMSNAP_BIN),
        work_dir: dir.path().to_path_buf(),
        timeouts,
        options: PrefaultOptions::default(),
        stderr_log: Some(dir.join("prefault.stderr.log")),
    };
    let prefault = run_prefault_plan_with_clean_proof(&prefault_request)
        .expect("real in-process clean prefault proof");
    assert!(
        prefault.plan.ranges.is_empty(),
        "guest swap clean yields empty plan"
    );
    assert!(prefault.is_proven_clean());
    assert_eq!(prefault.proof, Some(SwapProofKind::CleanGuest));
    assert!(prefault
        .stderr_tail
        .contains("proof=swap-clean scope=guest"));
    assert!(prefault
        .stderr_tail
        .contains("Runtime in-process guest proof"));
    let proof_log = fs::read_to_string(dir.join("prefault.stderr.log")).unwrap();
    assert!(proof_log.contains("proof=swap-clean scope=guest"));
    prefault.validate_proof_rules().expect("clean proof rules");
    let applied_empty =
        apply_prefault_outcome(&dir.join("unused.sock"), &prefault, timeouts.prefault_ms).unwrap();
    assert!(!applied_empty.applied);
    assert!(matches!(
        apply_prefault_plan(
            &dir.join("unused.sock"),
            &prefault.plan,
            timeouts.prefault_ms
        ),
        Err(CaptureError::PrefaultUnsafe { .. })
    ));

    // Modify two pages through the brokered memfd, then capture a sparse Diff
    // whose dirty bitmap names exactly those pages.
    let broker = BrokeredGuestMem::broker(&helper_id, mem_size).unwrap();
    broker
        .memfd()
        .write_all_at(&[0x7a; PAGE_SIZE as usize], 2 * PAGE_SIZE)
        .unwrap();
    broker
        .memfd()
        .write_all_at(&[0x8b; PAGE_SIZE as usize], 7 * PAGE_SIZE)
        .unwrap();
    drop(broker);
    let dirty_body = dirty_log_json(mem_size, 0, "8400000000000000");
    let dirty_log = DirtyUnionLog::parse(&dirty_body, Some(mem_size)).expect("dirty log parse");
    let child_vmstate_bytes = b"diff-vmstate-new-device-state";
    let child_vmstate = dir.write_file("diff.vmstate", child_vmstate_bytes);
    let child_fs = object_hash(b"tree", b"diff-tree");
    let diff_request = DiffCaptureRequest {
        operation_id: OperationId::new("op-diff-1").unwrap(),
        identity: helper_id,
        pause_seq: 5,
        mem_size,
        fs_root: child_fs,
        vmstate: child_vmstate,
        store: store.clone(),
        parent_stores: Vec::new(),
        memsnap_binary: PathBuf::from(MEMSNAP_BIN),
        work_dir: dir.path().to_path_buf(),
        parent_manifest,
        shape: DiffManifestShape::Sparse,
        dirty_mode: DirtyMode::Union,
        dirty_log: Some(dirty_log),
        timeouts,
        hash_threads: Some(1),
        stderr_log: Some(dir.join("diff.stderr.log")),
    };
    let mut diff_capture = capture_diff_live(&diff_request).expect("diff capture");
    assert_eq!(diff_capture.state(), CaptureState::Captured);
    assert_eq!(diff_capture.meta().manifest_depth, 1);
    assert_eq!(
        diff_capture.meta().shape,
        ManifestShape::DiffSparse {
            parent: parent_manifest
        }
    );
    // Land requires an explicit resume marker.
    let expected = diff_capture.artifact_ref();
    assert!(diff_capture.land(&expected, None).is_err());
    diff_capture
        .mark_vm_resumed(monotonic_now_ns())
        .expect("mark diff resumed");
    let receipt = diff_capture.land(&expected, None).expect("diff land");
    assert_eq!(receipt.manifest, expected.manifest);
    assert_eq!(receipt.manifest_depth, 1);
    assert_eq!(receipt.version, MANIFEST_VERSION_FC_SPARSE);
    assert_eq!(receipt.parent, Some(parent_manifest));
    assert_eq!(receipt.fs_root, child_fs);
    assert_eq!(receipt.tail_hash, brewed_tail_hash(child_vmstate_bytes));
    assert!(receipt.closure_records > 0);
    assert_eq!(receipt.root_interval, None);
    assert_eq!(diff_capture.state(), CaptureState::Landed);
    assert_gone(&diff_capture.child_identity());

    // Full manifest validation passes; wrong fs_root/depth/parent fail closed.
    let expectation = ManifestExpectation {
        manifest: receipt.manifest,
        fs_root: child_fs,
        mem_size,
        shape: ManifestShape::DiffSparse {
            parent: parent_manifest,
        },
        expected_depth: 1,
        tail_hash: brewed_tail_hash(child_vmstate_bytes),
    };
    let validation = validate_landed_manifest(&store, &expectation).unwrap();
    assert_eq!(validation.version, MANIFEST_VERSION_FC_SPARSE);
    assert_eq!(validation.depth, 1);
    assert_eq!(validation.parent, Some(parent_manifest));

    let wrong_fs = ManifestExpectation {
        fs_root: object_hash(b"tree", b"wrong-tree"),
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &wrong_fs).unwrap_err();
    assert!(err.to_string().contains("fs_root"), "{err}");
    let wrong_depth = ManifestExpectation {
        expected_depth: 2,
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &wrong_depth).unwrap_err();
    assert!(err.to_string().contains("depth"), "{err}");
    let wrong_parent = ManifestExpectation {
        shape: ManifestShape::DiffSparse {
            parent: object_hash(b"parent", b"other"),
        },
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &wrong_parent).unwrap_err();
    assert!(err.to_string().contains("parent"), "{err}");
    let wrong_version = ManifestExpectation {
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &wrong_version).unwrap_err();
    assert!(err.to_string().contains("version"), "{err}");

    // Sparse Diff with dirty union must carry the dirty log; mincore must not.
    let mut union_without_log = diff_request.clone();
    union_without_log.dirty_log = None;
    assert!(capture_diff_live(&union_without_log).is_err());
    let mut mincore_with_log = diff_request.clone();
    mincore_with_log.dirty_mode = DirtyMode::Mincore;
    assert!(capture_diff_live(&mincore_with_log).is_err());

    // Joined sparse manifest reproduces the brokered memfd bytes exactly
    // (changed pages 2/7 + inherited parent pages + zero holes).
    let joined = join_manifest_bytes(&store, &receipt.manifest);
    assert_eq!(joined, read_brokered_memfd(helper_id, mem_size));

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn manifest_validation_rejects_bad_fs_root_tail_depth_and_missing_closure() {
    let _guard = serial_guard();
    let dir = TestDir::new("manifest");
    let mem_size = 4 * PAGE_SIZE;
    let store = dir.init_store("store");
    let vmstate = b"manifest-validation-vmstate";
    let fs_root = object_hash(b"tree", b"validation-tree");
    let tail_hash = brewed_tail_hash(vmstate);
    let mut mem = MemStore::open(&store).unwrap();
    // Write only mtail + mman + zero chunk; the page chunk is deliberately
    // absent so closure verification fails after the head checks pass.
    let mut mtail_body = (vmstate.len() as u64).to_le_bytes().to_vec();
    mtail_body.extend_from_slice(vmstate);
    let written_tail = mem.write_record(MTAIL_TAG, &mtail_body).unwrap();
    assert_eq!(written_tail, tail_hash);
    let mut zero_body = PAGE_SIZE.to_le_bytes().to_vec();
    zero_body.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
    mem.write_record(CHUNK_TAG, &zero_body).unwrap();
    let fake_chunk = object_hash(CHUNK_TAG, b"missing-chunk");
    assert_ne!(fake_chunk, agentvfs::memsnap::zero_chunk_hash());
    assert_ne!(fake_chunk, ZERO_HASH);
    let manifest = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: mem_size,
            page_hashes: vec![fake_chunk; (mem_size / PAGE_SIZE) as usize],
        }],
        tail_hash,
        branch: String::new(),
        fs_root,
    };
    let mbody = encode_manifest(&manifest).unwrap();
    let mhash = mem.write_record(MMAN_TAG, &mbody).unwrap();
    mem.commit().unwrap();
    drop(mem);
    let expectation = ManifestExpectation {
        manifest: mhash,
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
    };
    let err = validate_landed_manifest(&store, &expectation).unwrap_err();
    assert!(matches!(err, CaptureError::Manifest { .. }), "{err}");
    assert!(err.to_string().contains("closure"), "{err}");

    // Same store with wrong fs_root fails at fs_root before closure.
    let wrong_fs = ManifestExpectation {
        fs_root: object_hash(b"tree", b"wrong"),
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &wrong_fs).unwrap_err();
    assert!(err.to_string().contains("fs_root"), "{err}");
    // Wrong tail hash fails at tail.
    let wrong_tail = ManifestExpectation {
        tail_hash: object_hash(MTAIL_TAG, b"wrong-tail"),
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &wrong_tail).unwrap_err();
    assert!(err.to_string().contains("tail_hash"), "{err}");
    // Wrong page space fails geometry.
    let wrong_size = ManifestExpectation {
        mem_size: mem_size + PAGE_SIZE,
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &wrong_size).unwrap_err();
    assert!(err.to_string().contains("geometry"), "{err}");
    // Unknown manifest fails.
    let missing = ManifestExpectation {
        manifest: object_hash(MMAN_TAG, b"absent"),
        ..expectation.clone()
    };
    let err = validate_landed_manifest(&store, &missing).unwrap_err();
    assert!(matches!(err, CaptureError::Manifest { .. }), "{err}");
    // Store missing version file fails.
    let empty_dir = dir.join("empty-store");
    fs::create_dir_all(&empty_dir).unwrap();
    let err = validate_landed_manifest(&empty_dir, &expectation).unwrap_err();
    assert!(err.to_string().contains("version"), "{err}");

    let delegated =
        validate_landed_manifest_for_publication_layered(&store, &[], &expectation)
            .expect("publication head validation");
    assert_eq!(delegated.closure_records, 0);
    let err = validate_landed_manifest(&store, &expectation).unwrap_err();
    assert!(err.to_string().contains("closure"), "{err}");
    let err = validate_landed_manifest_for_publication_layered(&store, &[], &wrong_fs)
        .unwrap_err();
    assert!(err.to_string().contains("fs_root"), "{err}");
}

// ---------------------------------------------------------------------------
// Dirty union / prefault helper tests (HTTP + parsing)
// ---------------------------------------------------------------------------

#[test]
fn dirty_union_parse_decode_and_http_helpers() {
    let _guard = serial_guard();
    let dir = TestDir::new("dirty");
    let mem_size = 4 * PAGE_SIZE;
    let mask = "0500000000000000";
    let body = dirty_log_json(mem_size, 0, mask);
    let log = DirtyUnionLog::parse(&body, Some(mem_size)).expect("parse dirty log");
    assert_eq!(log.page_size, PAGE_SIZE);
    assert_eq!(log.slots.len(), 1);
    assert_eq!(log.slots[0].slot_id, 0);
    assert_eq!(log.slots[0].size, mem_size);
    let regions = [agentvfs::memsnap_fc::LiveRegion {
        file_off: 0,
        len: mem_size,
    }];
    let present = log
        .decode_present(&regions, mem_size)
        .expect("decode present");
    assert_eq!(present.len(), 4);
    assert!(present[0]);
    assert!(!present[1]);
    assert!(present[2]);
    assert!(!present[3]);

    let bad_cases: Vec<(Vec<u8>, Option<u64>)> = vec![
        (
            r#"{"slots":[{"slot_id":0,"base_gpa":0,"size":16384,"bitmap_hex":"0500000000000000"}],"page_size":8192}"#
                .as_bytes()
                .to_vec(),
            Some(mem_size),
        ),
        (
            r#"{"slots":[],"page_size":4096,"unknown":1}"#.as_bytes().to_vec(),
            Some(mem_size),
        ),
        (
            r#"{"slots":[],"page_size":4096}"#.as_bytes().to_vec(),
            Some(mem_size),
        ),
        (
            r#"{"slots":[{"slot_id":0,"base_gpa":0,"size":16384,"bitmap_hex":"05"}],"page_size":4096}"#
                .as_bytes()
                .to_vec(),
            Some(mem_size),
        ),
        (
            r#"{"slots":[{"slot_id":0,"base_gpa":0,"size":16384,"bitmap_hex":""}],"page_size":4096}"#
                .as_bytes()
                .to_vec(),
            Some(mem_size),
        ),
        (
            r#"{"slots":[{"slot_id":0,"base_gpa":1,"size":16384,"bitmap_hex":"0500000000000000"}],"page_size":4096}"#
                .as_bytes()
                .to_vec(),
            Some(mem_size),
        ),
        (
            r#"{"slots":[{"slot_id":0,"base_gpa":0,"size":4097,"bitmap_hex":"0500000000000000"}],"page_size":4096}"#
                .as_bytes()
                .to_vec(),
            Some(mem_size),
        ),
        (body.clone(), Some(2 * mem_size)),
        (
            r#"{"slots":[{"slot_id":0,"base_gpa":0,"size":8192,"bitmap_hex":"0500000000000000"},{"slot_id":0,"base_gpa":8192,"size":8192,"bitmap_hex":"0500000000000000"}],"page_size":4096}"#
                .as_bytes()
                .to_vec(),
            Some(mem_size),
        ),
        (
            r#"{"slots":[{"slot_id":0,"base_gpa":0,"size":16384,"bitmap_hex":"0500000000000000","x":1}],"page_size":4096}"#
                .as_bytes()
                .to_vec(),
            Some(mem_size),
        ),
    ];
    for (index, (bad, expected)) in bad_cases.iter().enumerate() {
        assert!(
            DirtyUnionLog::parse(bad, *expected).is_err(),
            "bad dirty-log case {index} must fail"
        );
    }
    // Wrong region tiling for decode_present fails closed.
    assert!(log.decode_present(&regions, mem_size + PAGE_SIZE).is_err());

    // HTTP 200 fetch.
    let server = MockHttpServer::start(&dir, "dirty.sock", vec![(200, body.clone())]);
    let fetched = fetch_guest_dirty_log(server.path(), mem_size, 2_000).expect("fetch dirty log");
    assert_eq!(fetched.body, body);
    let requests = server.join();
    assert_eq!(requests.len(), 1);
    assert!(String::from_utf8_lossy(&requests[0]).starts_with("GET /vm/guest-dirty-log HTTP/1.1"));

    // Connect refused is not uncertain (the fetch was never issued).
    let err = fetch_guest_dirty_log(&dir.join("no-such.sock"), mem_size, 500).unwrap_err();
    assert!(matches!(
        err,
        CaptureError::DirtyFetch {
            uncertain: false,
            ..
        }
    ));

    // HTTP error status is conservative uncertain.
    let server = MockHttpServer::start(&dir, "dirty500.sock", vec![(500, b"boom".to_vec())]);
    let err = fetch_guest_dirty_log(server.path(), mem_size, 2_000).unwrap_err();
    assert!(matches!(
        err,
        CaptureError::DirtyFetch {
            uncertain: true,
            ..
        }
    ));
    assert!(err.to_string().contains("500"));
    let _ = server.join();

    // Malformed body is uncertain.
    let server = MockHttpServer::start(&dir, "dirtybad.sock", vec![(200, b"not json".to_vec())]);
    let err = fetch_guest_dirty_log(server.path(), mem_size, 2_000).unwrap_err();
    assert!(matches!(
        err,
        CaptureError::DirtyFetch {
            uncertain: true,
            ..
        }
    ));
    let _ = server.join();

    // Wrong mem_size against a valid body is uncertain.
    let server = MockHttpServer::start(&dir, "dirty-size.sock", vec![(200, body.clone())]);
    let err = fetch_guest_dirty_log(server.path(), 2 * PAGE_SIZE, 2_000).unwrap_err();
    assert!(matches!(
        err,
        CaptureError::DirtyFetch {
            uncertain: true,
            ..
        }
    ));
    let _ = server.join();
}

#[test]
fn prefault_apply_and_fake_plan_helpers() {
    let _guard = serial_guard();
    let dir = TestDir::new("prefault");
    let plan = PrefaultPlanV1 {
        ranges: vec![
            PrefaultRangeV1 {
                gpa: 4096,
                size: 8192,
            },
            PrefaultRangeV1 {
                gpa: 16384,
                size: 4096,
            },
        ],
    };
    plan.validate().expect("valid plan");
    let invalid_plans = vec![
        PrefaultPlanV1 {
            ranges: vec![PrefaultRangeV1 { gpa: 1, size: 4096 }],
        },
        PrefaultPlanV1 {
            ranges: vec![PrefaultRangeV1 { gpa: 0, size: 0 }],
        },
        PrefaultPlanV1 {
            ranges: vec![
                PrefaultRangeV1 {
                    gpa: 4096,
                    size: 8192,
                },
                PrefaultRangeV1 {
                    gpa: 8192,
                    size: 4096,
                },
            ],
        },
    ];
    for bad in invalid_plans {
        assert!(matches!(
            bad.validate(),
            Err(CaptureError::PrefaultUnsafe { .. })
        ));
    }
    let empty = PrefaultPlanV1 { ranges: Vec::new() };
    assert!(matches!(
        apply_prefault_plan(&dir.join("unused.sock"), &empty, 500),
        Err(CaptureError::PrefaultUnsafe { .. })
    ));
    let clean_empty = PrefaultPlanOutcome {
        plan: empty.clone(),
        proof: Some(SwapProofKind::CleanGuest),
        stderr_tail: "PREFAULT-PLAN proof=swap-clean scope=guest".into(),
        elapsed_ms: 0,
    };
    assert!(clean_empty.validate_proof_rules().is_ok());
    let skipped = apply_prefault_outcome(&dir.join("unused.sock"), &clean_empty, 500).unwrap();
    assert!(!skipped.applied);
    for (label, bad_outcome) in [
        (
            "missing",
            PrefaultPlanOutcome {
                proof: None,
                ..clean_empty.clone()
            },
        ),
        (
            "in-use-empty",
            PrefaultPlanOutcome {
                proof: Some(SwapProofKind::InUse),
                ..clean_empty.clone()
            },
        ),
        (
            "clean-nonempty",
            PrefaultPlanOutcome {
                plan: plan.clone(),
                proof: Some(SwapProofKind::CleanGlobal),
                ..clean_empty.clone()
            },
        ),
        (
            "missing-nonempty",
            PrefaultPlanOutcome {
                plan: plan.clone(),
                proof: None,
                ..clean_empty.clone()
            },
        ),
    ] {
        assert!(
            bad_outcome.validate_proof_rules().is_err(),
            "{label} must fail proof rules"
        );
        assert!(
            matches!(
                apply_prefault_outcome(&dir.join("unused.sock"), &bad_outcome, 500),
                Err(CaptureError::PrefaultUnsafe { .. })
            ),
            "{label} must fail apply"
        );
    }
    let inuse_nonempty = PrefaultPlanOutcome {
        plan: plan.clone(),
        proof: Some(SwapProofKind::InUse),
        ..clean_empty.clone()
    };
    assert!(inuse_nonempty.validate_proof_rules().is_ok());

    // PUT /vm/pre-fault-memory 204 empty body.
    let server = MockHttpServer::start(&dir, "prefault.sock", vec![(204, Vec::new())]);
    let applied = apply_prefault_plan(server.path(), &plan, 2_000).expect("apply plan");
    assert!(applied.applied);
    assert_eq!(applied.ranges, 2);
    assert_eq!(applied.bytes, 8192 + 4096);
    let requests = server.join();
    assert_eq!(requests.len(), 1);
    let request = String::from_utf8_lossy(&requests[0]);
    let (head, body) = request.split_once("\r\n\r\n").expect("request split");
    assert!(head.starts_with("PUT /vm/pre-fault-memory HTTP/1.1"));
    let sent: PrefaultPlanV1 = serde_json::from_str(body).expect("request JSON");
    assert_eq!(sent, plan);

    // 204 with a non-empty body is treated as an error.
    let server = MockHttpServer::start(&dir, "prefault-body.sock", vec![(204, b"bad".to_vec())]);
    let err = apply_prefault_plan(server.path(), &plan, 2_000).unwrap_err();
    assert!(matches!(err, CaptureError::PrefaultUnsafe { .. }), "{err}");
    let _ = server.join();
    let server = MockHttpServer::start(&dir, "prefault200.sock", vec![(200, b"ok".to_vec())]);
    let err = apply_prefault_plan(server.path(), &plan, 2_000).unwrap_err();
    assert!(matches!(err, CaptureError::PrefaultUnsafe { .. }), "{err}");
    let _ = server.join();

    // Fake prefault-plan script with a non-empty plan and swap-in-use marker.
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) =
        spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 0x42)]);
    let store = dir.init_store("prefault-store");
    let script = dir.write_script(
        "prefault-plan-fake.sh",
        "printf '{\"ranges\":[{\"gpa\":4096,\"size\":8192}]}\\n'\nprintf 'PREFAULT-PLAN proof=swap-in-use swap-used=1KiB\\n' >&2\nexit 0",
    );
    let request = PrefaultRequest {
        operation_id: OperationId::new("op-pf-fake").unwrap(),
        identity: helper_id,
        mem_size,
        parent_manifest: object_hash(b"parent", b"prefault"),
        store: store.clone(),
        parent_stores: Vec::new(),
        memsnap_binary: script,
        work_dir: dir.path().to_path_buf(),
        timeouts: CaptureTimeouts {
            prefault_ms: 2_000,
            ..capture_timeouts_for_tests()
        },
        options: PrefaultOptions {
            max_mib: 8,
            swap_floor_mib: 0,
        },
        stderr_log: None,
    };
    let outcome = run_prefault_plan(&request).expect("fake prefault plan");
    assert_eq!(
        outcome.plan,
        PrefaultPlanV1 {
            ranges: vec![PrefaultRangeV1 {
                gpa: 4096,
                size: 8192
            }]
        }
    );
    assert_eq!(outcome.proof, Some(SwapProofKind::InUse));
    assert!(!outcome.is_proven_clean());

    // Empty-plan proof outcome rules: recognized clean proofs allow the
    // no-request abstention; missing/malformed markers and unproven
    // swap-in-use empty plans fail closed.
    let mut rules_request = request.clone();
    rules_request.timeouts = CaptureTimeouts {
        prefault_ms: 2_000,
        ..capture_timeouts_for_tests()
    };
    let mut run_fake_rules = |name: &str, stdout: &str, stderr: &str| {
        rules_request.memsnap_binary = dir.write_script(name, &format!("{stdout}\n{stderr}"));
        run_prefault_plan(&rules_request)
    };
    let clean_global = run_fake_rules(
        "pf-empty-global.sh",
        "printf '{\"ranges\":[]}\\n'",
        "printf 'PREFAULT-PLAN proof=swap-clean scope=global\\n' >&2",
    )
    .expect("clean global empty plan");
    assert!(clean_global.plan.ranges.is_empty());
    assert_eq!(clean_global.proof, Some(SwapProofKind::CleanGlobal));
    assert!(clean_global.is_proven_clean());
    let clean_guest = run_fake_rules(
        "pf-empty-guest.sh",
        "printf '{\"ranges\":[]}\\n'",
        "printf 'PREFAULT-PLAN proof=swap-clean scope=guest\\n' >&2",
    )
    .expect("clean guest empty plan");
    assert!(clean_guest.plan.ranges.is_empty());
    assert_eq!(clean_guest.proof, Some(SwapProofKind::CleanGuest));
    let empty_missing =
        run_fake_rules("pf-empty-missing.sh", "printf '{\"ranges\":[]}\\n'", "").unwrap_err();
    assert!(
        matches!(empty_missing, CaptureError::PrefaultUnsafe { .. }),
        "{empty_missing}"
    );
    assert!(
        empty_missing
            .to_string()
            .contains("no recognized proof marker"),
        "{empty_missing}"
    );
    let empty_malformed = run_fake_rules(
        "pf-empty-malformed.sh",
        "printf '{\"ranges\":[]}\\n'",
        "printf 'PREFAULT-PLAN proof=swap-clean\\n' >&2",
    )
    .unwrap_err();
    assert!(
        matches!(empty_malformed, CaptureError::PrefaultUnsafe { .. }),
        "{empty_malformed}"
    );
    let empty_bogus = run_fake_rules(
        "pf-empty-bogus.sh",
        "printf '{\"ranges\":[]}\\n'",
        "printf 'PREFAULT-PLAN proof=not-a-proof\\n' >&2",
    )
    .unwrap_err();
    assert!(
        matches!(empty_bogus, CaptureError::PrefaultUnsafe { .. }),
        "{empty_bogus}"
    );
    let empty_malformed_scope = run_fake_rules(
        "pf-empty-malformed-scope.sh",
        "printf '{\"ranges\":[]}\\n'",
        "printf 'PREFAULT-PLAN proof=swap-clean scope=guestX\\n' >&2",
    )
    .unwrap_err();
    assert!(
        matches!(empty_malformed_scope, CaptureError::PrefaultUnsafe { .. }),
        "{empty_malformed_scope}"
    );
    let empty_malformed_inuse = run_fake_rules(
        "pf-empty-malformed-inuse.sh",
        "printf '{\"ranges\":[]}\\n'",
        "printf 'PREFAULT-PLAN proof=swap-in-useX\\n' >&2",
    )
    .unwrap_err();
    assert!(
        matches!(empty_malformed_inuse, CaptureError::PrefaultUnsafe { .. }),
        "{empty_malformed_inuse}"
    );
    let empty_inuse = run_fake_rules(
        "pf-empty-inuse.sh",
        "printf '{\"ranges\":[]}\\n'",
        "printf 'PREFAULT-PLAN proof=swap-in-use\\n' >&2",
    )
    .unwrap_err();
    assert!(
        matches!(empty_inuse, CaptureError::PrefaultUnsafe { .. }),
        "{empty_inuse}"
    );
    assert!(
        empty_inuse.to_string().contains("empty plan requires"),
        "{empty_inuse}"
    );
    let nonempty_clean = run_fake_rules(
        "pf-nonempty-clean.sh",
        "printf '{\"ranges\":[{\"gpa\":4096,\"size\":8192}]}\\n'",
        "printf 'PREFAULT-PLAN proof=swap-clean scope=guest\\n' >&2",
    )
    .unwrap_err();
    assert!(
        matches!(nonempty_clean, CaptureError::PrefaultUnsafe { .. }),
        "{nonempty_clean}"
    );
    assert!(
        nonempty_clean.to_string().contains("non-empty"),
        "{nonempty_clean}"
    );
    let nonempty_missing = run_fake_rules(
        "pf-nonempty-missing.sh",
        "printf '{\"ranges\":[{\"gpa\":4096,\"size\":8192}]}\\n'",
        "",
    )
    .unwrap_err();
    assert!(
        matches!(nonempty_missing, CaptureError::PrefaultUnsafe { .. }),
        "{nonempty_missing}"
    );

    // Invalid plan JSON, nonzero exit, overflow and timeout are fail-closed.
    let bad_json = dir.write_script("pf-bad-json.sh", "printf 'not json\\n'\nexit 0");
    let mut bad_request = request.clone();
    bad_request.memsnap_binary = bad_json;
    assert!(matches!(
        run_prefault_plan(&bad_request),
        Err(CaptureError::PrefaultUnsafe { .. })
    ));
    let bad_exit = dir.write_script("pf-bad-exit.sh", "echo boom >&2\nexit 3");
    bad_request.memsnap_binary = bad_exit;
    let err = run_prefault_plan(&bad_request).unwrap_err();
    assert!(err.to_string().contains("boom"), "{err}");
    let overflow = dir.write_script(
        "pf-overflow.sh",
        "dd if=/dev/zero bs=9000000 count=1 2>/dev/null; sleep 2",
    );
    bad_request.memsnap_binary = overflow;
    assert!(matches!(
        run_prefault_plan(&bad_request),
        Err(CaptureError::PrefaultUnsafe { .. })
    ));
    let bg = dir.join("pf-bg.pid");
    let timeout_script = dir.write_script(
        "pf-timeout.sh",
        &format!("sleep 300 &\necho $! > '{}'\nsleep 300", bg.display()),
    );
    bad_request.memsnap_binary = timeout_script;
    bad_request.timeouts = CaptureTimeouts {
        prefault_ms: 150,
        kill_grace_ms: 1_000,
        ..capture_timeouts_for_tests()
    };
    let err = run_prefault_plan(&bad_request).unwrap_err();
    assert!(matches!(err, CaptureError::PrefaultUnsafe { .. }), "{err}");
    assert!(wait_until(Duration::from_secs(1), || bg.exists()));
    let bg_pid: u32 = fs::read_to_string(&bg).unwrap().trim().parse().unwrap();
    assert_script_pid_gone(bg_pid);
    // A prefault request for a parentless root (zero parent) is refused.
    bad_request.parent_manifest = ZERO_HASH;
    assert!(matches!(
        run_prefault_plan(&bad_request),
        Err(CaptureError::InvalidRequest { .. })
    ));

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

// ---------------------------------------------------------------------------
// Fake memsnap child fault tests
// ---------------------------------------------------------------------------

fn fake_memsnap(dir: &TestDir, name: &str, body: &str) -> PathBuf {
    dir.write_script(name, &body.replace("@HASH@", FAKE_CAPTURED_HASH))
}

#[test]
fn capture_timeout_and_stdout_overflow_kill_process_group() {
    let _guard = serial_guard();
    let dir = TestDir::new("timeout");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let store = dir.init_store("store");
    let vmstate_bytes = b"timeout-vmstate";
    let vmstate = dir.write_file("t.vmstate", vmstate_bytes);
    let fs_root = object_hash(b"tree", b"timeout-tree");

    // Capture timeout: kills the leader and its background process group.
    let bg = dir.join("timeout-bg.pid");
    let pidfile = dir.join("timeout-leader.pid");
    let script = fake_memsnap(
        &dir,
        "capture-timeout.sh",
        &format!(
            "echo $$ > '{}'\nsleep 300 &\necho $! > '{}'\nsleep 300",
            pidfile.display(),
            bg.display()
        ),
    );
    let mut request = root_request(
        "op-timeout",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        CaptureTimeouts {
            capture_ms: 150,
            kill_grace_ms: 1_000,
            ..capture_timeouts_for_tests()
        },
        None,
    );
    request.memsnap_binary = script;
    let err = match capture_root_live(&request) {
        Err(error) => error,
        Ok(_) => panic!("timeout capture must fail"),
    };
    match err {
        RootCaptureError::Capture(CaptureError::Timeout {
            phase, timeout_ms, ..
        }) => {
            assert_eq!(phase, "capture");
            assert_eq!(timeout_ms, 150);
        }
        other => panic!("expected capture timeout, got {other:?}"),
    }
    assert!(wait_until(Duration::from_secs(1), || pidfile.exists() && bg.exists()));
    let leader_pid: u32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let bg_pid: u32 = fs::read_to_string(&bg).unwrap().trim().parse().unwrap();
    assert_script_pid_gone(leader_pid);
    assert_script_pid_gone(bg_pid);
    assert!(!process_group_alive(leader_pid));

    // Stdout overflow is bounded and kills the child.
    let store2 = dir.init_store("store-overflow");
    let overflow = fake_memsnap(
        &dir,
        "capture-overflow.sh",
        "dd if=/dev/zero bs=70000 count=1 2>/dev/null\nsleep 300",
    );
    let mut request2 = root_request(
        "op-overflow",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store2,
        dir.path(),
        DirtyMode::Mincore,
        CaptureTimeouts {
            capture_ms: 3_000,
            kill_grace_ms: 1_000,
            ..capture_timeouts_for_tests()
        },
        None,
    );
    request2.memsnap_binary = overflow;
    let err = match capture_root_live(&request2) {
        Err(error) => error,
        Ok(_) => panic!("overflow capture must fail"),
    };
    match err {
        RootCaptureError::Capture(CaptureError::OutputOverflow { stream, .. }) => {
            assert!(stream.contains("capture stdout"), "{stream}");
        }
        other => panic!("expected output overflow, got {other:?}"),
    }

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn stderr_flood_bounded_log_and_graceful_abort() {
    let _guard = serial_guard();
    let dir = TestDir::new("stderrflood");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let store = dir.init_store("store");
    let vmstate = dir.write_file("s.vmstate", b"stderr-flood-vmstate");
    let fs_root = object_hash(b"tree", b"stderr-tree");
    let log = dir.join("capture.stderr.log");
    let script = fake_memsnap(
        &dir,
        "stderr-flood.sh",
        "yes E | head -c 200000 1>&2\n\
         printf 'captured @HASH@\\n'\n\
         while IFS= read -r line; do\n\
           case \"$line\" in\n\
             abort|discard) exit 0 ;;\n\
             land) exit 1 ;;\n\
           esac\n\
         done\n\
         exit 0",
    );
    let mut request = root_request(
        "op-stderrflood",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        Some(log.clone()),
    );
    request.memsnap_binary = script;
    let mut verified = match capture_root_live(&request) {
        Ok(verified) => verified,
        Err(error) => panic!("stderr flood capture failed: {error}"),
    };
    let tail = verified.stderr_tail();
    assert!(
        tail.len() <= MAX_CAPTURE_STDERR_BYTES,
        "tail {}",
        tail.len()
    );
    assert!(!tail.is_empty());
    let log_bytes = fs::read(&log).expect("stderr log exists");
    assert!(
        log_bytes.len() <= MAX_CAPTURE_STDERR_BYTES,
        "log {} bytes",
        log_bytes.len()
    );
    let log_tail = read_log_tail_bounded(&log, MAX_LOG_TAIL_BYTES).unwrap();
    assert!(log_tail.len() <= MAX_CAPTURE_STDERR_BYTES);
    let child_id = verified.child_identity();
    let abort = verified.abort_before_land(None).expect("graceful abort");
    assert!(!abort.forced_kill);
    assert!(!abort.store_mutated);
    assert!(!abort.already_discarded);
    assert_eq!(abort.exit.map(|exit| exit.success()), Some(true));
    assert_eq!(verified.capture_state(), CaptureState::Discarded);
    assert_gone(&child_id);
    assert!(!process_group_alive(child_id.pid));
    let expectation = ManifestExpectation {
        manifest: verified.artifact_ref().manifest,
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash: brewed_tail_hash(b"stderr-flood-vmstate"),
    };
    assert!(validate_landed_manifest(&store, &expectation).is_err());

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn post_proof_failure_discards_capture_and_forbids_publish() {
    let _guard = serial_guard();
    let dir = TestDir::new("postreject");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let store = dir.init_store("store");
    let vmstate = dir.write_file("p.vmstate", b"post-reject-vmstate");
    let fs_root = object_hash(b"tree", b"post-reject-tree");
    let pidfile = dir.join("child.pid");
    let script = fake_memsnap(
        &dir,
        "kill-helper.sh",
        &format!(
            "echo $$ > '{}'\n\
             pid=\"\"\n\
             prev=\"\"\n\
             for a in \"$@\"; do\n\
               if [ \"$prev\" = \"--pid\" ]; then pid=\"$a\"; fi\n\
               prev=\"$a\"\n\
             done\n\
             if [ -n \"$pid\" ]; then kill -9 \"$pid\" 2>/dev/null || true; fi\n\
             printf 'captured @HASH@\\n'\n\
             while IFS= read -r line; do\n\
               case \"$line\" in\n\
                 abort|discard) exit 0 ;;\n\
                 land) exit 1 ;;\n\
               esac\n\
             done\n\
             exit 0",
            pidfile.display()
        ),
    );
    let mut request = root_request(
        "op-postreject",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request.memsnap_binary = script;
    let err = match capture_root_live(&request) {
        Err(error) => error,
        Ok(_) => panic!("post-proof failure must reject the root capture"),
    };
    let rejection = match err {
        RootCaptureError::Rejected(rejection) => rejection,
        RootCaptureError::Capture(error) => panic!("expected rejection, got capture error {error}"),
    };
    assert_eq!(rejection.phase, RootProofPhase::PostCapture);
    assert!(
        matches!(
            rejection.failure,
            SwapProofFailure::InvalidProof { .. } | SwapProofFailure::MalformedEvidence { .. }
        ),
        "failure {:?}",
        rejection.failure
    );
    match &rejection.verdict {
        RootGuardVerdict::Rejected {
            capture_discarded,
            root_manifest_allowed,
            land_allowed,
            publish_allowed,
            resume_fence,
            resume_allowed,
            root_retry_required,
            ..
        } => {
            assert!(*capture_discarded);
            assert!(!*root_manifest_allowed);
            assert!(!*land_allowed);
            assert!(!*publish_allowed);
            assert_eq!(*resume_fence, ResumeFence::BestEffort);
            assert!(*resume_allowed);
            assert!(*root_retry_required);
        }
        other => panic!("expected rejected verdict, got {other:?}"),
    }
    assert_eq!(rejection.resume_fence(), ResumeFence::BestEffort);
    assert!(rejection.resume_allowed());
    assert!(matches!(
        rejection.to_runtime_error(),
        agentvfs::sandbox_runtime::RuntimeError::SwapProofUnavailable {
            phase: RootProofPhase::PostCapture,
            ..
        }
    ));
    assert!(wait_until(Duration::from_secs(1), || pidfile.exists()));
    let child_pid: u32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_script_pid_gone(child_pid);
    assert!(!process_group_alive(child_pid));
    let expectation = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash: brewed_tail_hash(b"post-reject-vmstate"),
    };
    assert!(validate_landed_manifest(&store, &expectation).is_err());

    // The helper was killed by the child; reaping the supervised handle must
    // observe the zombie/gone state cleanly.
    let _ = supervisor.kill(helper_handle, 2_000);
    assert_gone(&helper_id);
}

#[test]
fn deferred_child_dead_lost_land_timeout_and_fake_landed_fail_closed() {
    let _guard = serial_guard();
    let dir = TestDir::new("deferredfaults");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let vmstate_bytes = b"deferred-fault-vmstate";
    let vmstate = dir.write_file("f.vmstate", vmstate_bytes);
    let tail_hash = brewed_tail_hash(vmstate_bytes);
    let fs_root = object_hash(b"tree", b"deferred-tree");

    // (a) Child exits after captured, before land is requested.
    let store_a = dir.init_store("store-a");
    let script = fake_memsnap(
        &dir,
        "dead-after-captured.sh",
        "printf 'captured @HASH@\\n'\nsleep 0.4\nexit 7",
    );
    let mut request = root_request(
        "op-dead",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_a,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request.memsnap_binary = script;
    let mut verified = capture_root_live(&request).expect("capture before death");
    let child_id = verified.child_identity();
    let _gate = verified.resume_gate().unwrap();
    verified.mark_resumed(monotonic_now_ns()).unwrap();
    thread::sleep(Duration::from_millis(650));
    let expected = verified.artifact_ref();
    let err = verified.land(&expected, None).unwrap_err();
    assert!(
        matches!(err, CaptureError::ChildLost { .. }),
        "expected child lost, got {err:?}"
    );
    assert_eq!(verified.capture_state(), CaptureState::Failed);
    assert_gone(&child_id);
    let expectation_a = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
    };
    assert!(validate_landed_manifest(&store_a, &expectation_a).is_err());

    // (b) Land timeout kills the process group and reports uncertainty.
    let store_b = dir.init_store("store-b");
    let bg = dir.join("land-bg.pid");
    let script_b = fake_memsnap(
        &dir,
        "land-timeout.sh",
        &format!(
            "printf 'captured @HASH@\\n'\n\
             while IFS= read -r line; do\n\
               case \"$line\" in\n\
                 land)\n\
                   sleep 300 &\n\
                   echo $! > '{}'\n\
                   sleep 300\n\
                   ;;\n\
                 abort|discard) exit 0 ;;\n\
               esac\n\
             done",
            bg.display()
        ),
    );
    let mut request_b = root_request(
        "op-land-timeout",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_b,
        dir.path(),
        DirtyMode::Mincore,
        CaptureTimeouts {
            land_ms: 150,
            kill_grace_ms: 1_000,
            ..capture_timeouts_for_tests()
        },
        None,
    );
    request_b.memsnap_binary = script_b;
    let mut verified_b = capture_root_live(&request_b).expect("land timeout capture");
    let child_b = verified_b.child_identity();
    let _gate = verified_b.resume_gate().unwrap();
    verified_b.mark_resumed(monotonic_now_ns()).unwrap();
    let expected_b = verified_b.artifact_ref();
    let err = verified_b.land(&expected_b, None).unwrap_err();
    match &err {
        CaptureError::PostFetchUncertain { phase, .. } => assert_eq!(phase, "land"),
        other => panic!("expected post-fetch uncertain, got {other:?}"),
    }
    assert_eq!(verified_b.capture_state(), CaptureState::Uncertain);
    assert_gone(&child_b);
    assert!(!process_group_alive(child_b.pid));
    assert!(wait_until(Duration::from_secs(1), || bg.exists()));
    let bg_pid: u32 = fs::read_to_string(&bg).unwrap().trim().parse().unwrap();
    assert_script_pid_gone(bg_pid);
    let expectation_b = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
    };
    assert!(validate_landed_manifest(&store_b, &expectation_b).is_err());

    // (c) Fake child prints landed + exits 0, but no valid manifest exists.
    let store_c = dir.init_store("store-c");
    let script_c = fake_memsnap(
        &dir,
        "fake-landed.sh",
        "printf 'captured @HASH@\\n'\n\
         while IFS= read -r line; do\n\
           case \"$line\" in\n\
             land) printf 'landed @HASH@\\n'; exit 0 ;;\n\
             abort|discard) exit 0 ;;\n\
           esac\n\
         done",
    );
    let mut request_c = root_request(
        "op-fake-landed",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_c,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request_c.memsnap_binary = script_c;
    let mut verified_c = capture_root_live(&request_c).expect("fake landed capture");
    let child_c = verified_c.child_identity();
    let _gate = verified_c.resume_gate().unwrap();
    verified_c.mark_resumed(monotonic_now_ns()).unwrap();
    let expected_c = verified_c.artifact_ref();
    let err = verified_c.land(&expected_c, None).unwrap_err();
    assert!(matches!(err, CaptureError::Manifest { .. }), "{err:?}");
    assert_eq!(verified_c.capture_state(), CaptureState::Failed);
    assert_gone(&child_c);
    let expectation_c = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
    };
    assert!(validate_landed_manifest(&store_c, &expectation_c).is_err());

    // (d) Landed line with a different manifest hash fails closed.
    let store_d = dir.init_store("store-d");
    let script_d = fake_memsnap(
        &dir,
        "mismatched-landed.sh",
        "printf 'captured @HASH@\\n'\n\
         while IFS= read -r line; do\n\
           case \"$line\" in\n\
             land) printf 'landed 2222222222222222222222222222222222222222222222222222222222222222\\n'; exit 0 ;;\n\
             abort|discard) exit 0 ;;\n\
           esac\n\
         done",
    );
    let mut request_d = root_request(
        "op-mismatch",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_d,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request_d.memsnap_binary = script_d;
    let mut verified_d = capture_root_live(&request_d).expect("mismatch capture");
    let child_d = verified_d.child_identity();
    let _gate = verified_d.resume_gate().unwrap();
    verified_d.mark_resumed(monotonic_now_ns()).unwrap();
    let expected_d = verified_d.artifact_ref();
    let err = verified_d.land(&expected_d, None).unwrap_err();
    assert!(
        matches!(err, CaptureError::ManifestMismatch { .. }),
        "expected manifest mismatch, got {err:?}"
    );
    assert_eq!(verified_d.capture_state(), CaptureState::Uncertain);
    assert_gone(&child_d);

    // (e) Nonzero exit before captured.
    let store_e = dir.init_store("store-e");
    let script_e = fake_memsnap(&dir, "exit-before-captured.sh", "exit 9");
    let mut request_e = root_request(
        "op-exit",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_e,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request_e.memsnap_binary = script_e;
    let err = match capture_root_live(&request_e) {
        Err(error) => error,
        Ok(_) => panic!("exit before captured must fail"),
    };
    match err {
        RootCaptureError::Capture(CaptureError::ChildExited { phase, status, .. }) => {
            assert_eq!(phase, "capture");
            assert_eq!(status, 9);
        }
        other => panic!("expected child exited, got {other:?}"),
    }

    // (f) Malformed captured line.
    let store_f = dir.init_store("store-f");
    let script_f = fake_memsnap(&dir, "bad-line.sh", "printf 'captured nothex\\n'\nsleep 1");
    let mut request_f = root_request(
        "op-badline",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_f,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request_f.memsnap_binary = script_f;
    let err = match capture_root_live(&request_f) {
        Err(error) => error,
        Ok(_) => panic!("malformed captured line must fail"),
    };
    assert!(
        matches!(
            err,
            RootCaptureError::Capture(CaptureError::Protocol { .. })
        ),
        "{err:?}"
    );

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn safe_abort_never_eof_lands_against_legacy_like_child() {
    let _guard = serial_guard();
    let dir = TestDir::new("legacyabort");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let store = dir.init_store("store");
    let vmstate = dir.write_file("l.vmstate", b"legacy-abort-vmstate");
    let fs_root = object_hash(b"tree", b"legacy-abort-tree");
    let script = fake_memsnap(
        &dir,
        "legacy-eof-lands.sh",
        "printf 'captured @HASH@\\n'\n\
         while IFS= read -r line; do\n\
           case \"$line\" in\n\
             land) printf 'landed @HASH@\\n'; exit 0 ;;\n\
             *) ;;\n\
           esac\n\
         done\n\
         printf 'landed @HASH@\\n'",
    );
    let mut request = root_request(
        "op-legacy-abort",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request.memsnap_binary = script;
    let mut verified = capture_root_live(&request).expect("capture before legacy abort");
    let child_id = verified.child_identity();
    let abort = verified
        .abort_before_land(Some(120))
        .expect("safe pre-land abort");
    assert!(abort.forced_kill);
    assert!(!abort.store_mutated);
    assert!(!abort.already_discarded);
    assert_eq!(verified.capture_state(), CaptureState::Discarded);
    assert_gone(&child_id);
    assert!(!process_group_alive(child_id.pid));
    let expectation = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash: brewed_tail_hash(b"legacy-abort-vmstate"),
    };
    assert!(validate_landed_manifest(&store, &expectation).is_err());

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn root_pre_proof_failure_rejected_before_capture() {
    let _guard = serial_guard();
    let dir = TestDir::new("prereject");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let sleep_spec = ProcessSpec::new("/bin/sleep").arg("300");
    let sleep_handle = supervisor.spawn(&sleep_spec).expect("spawn sleep");
    let sleep_id = sleep_handle.identity;
    let store = dir.init_store("store");
    let vmstate = dir.write_file("r.vmstate", b"pre-reject-vmstate");
    let fs_root = object_hash(b"tree", b"pre-reject-tree");
    let request = root_request(
        "op-prereject",
        sleep_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    let err = match capture_root_live(&request) {
        Err(error) => error,
        Ok(_) => panic!("non-guest process must fail the pre capture proof"),
    };
    let rejection = match err {
        RootCaptureError::Rejected(rejection) => rejection,
        RootCaptureError::Capture(error) => panic!("expected rejection, got {error}"),
    };
    assert_eq!(rejection.phase, RootProofPhase::PreCapture);
    assert!(matches!(
        rejection.failure,
        SwapProofFailure::MalformedEvidence { .. }
    ));
    match &rejection.verdict {
        RootGuardVerdict::Rejected {
            capture_discarded,
            root_manifest_allowed,
            land_allowed,
            publish_allowed,
            resume_fence,
            resume_allowed,
            root_retry_required,
            ..
        } => {
            assert!(*capture_discarded);
            assert!(!*root_manifest_allowed);
            assert!(!*land_allowed);
            assert!(!*publish_allowed);
            assert_eq!(*resume_fence, ResumeFence::BestEffort);
            assert!(*resume_allowed);
            assert!(*root_retry_required);
        }
        other => panic!("expected rejected verdict, got {other:?}"),
    }
    let expectation = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash: brewed_tail_hash(b"pre-reject-vmstate"),
    };
    assert!(validate_landed_manifest(&store, &expectation).is_err());
    supervisor.kill(sleep_handle, 2_000).unwrap();
    assert_gone(&sleep_id);

    // Validation failures of the request itself are structured errors.
    let mut bad = request.clone();
    bad.fs_root = ZERO_HASH;
    assert!(matches!(
        capture_root_live(&bad),
        Err(RootCaptureError::Capture(
            CaptureError::InvalidRequest { .. }
        ))
    ));
    let mut bad = request.clone();
    bad.mem_size = PAGE_SIZE + 1;
    assert!(matches!(
        capture_root_live(&bad),
        Err(RootCaptureError::Capture(
            CaptureError::InvalidRequest { .. }
        ))
    ));
    let mut bad = request.clone();
    bad.vmstate = dir.join("missing.vmstate");
    assert!(matches!(
        capture_root_live(&bad),
        Err(RootCaptureError::Capture(CaptureError::Io { .. }))
    ));

    // Future paused_at_ns rejects the pre proof as ProofBeforePause before
    // any capture child could be spawned.
    let mut helper_supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) =
        spawn_memfd_helper(&mut helper_supervisor, &dir, mem_size, &[(0, 1)]);
    let future = monotonic_now_ns().saturating_add(1_000_000_000);
    let mut future_request = root_request(
        "op-future",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    future_request.paused_at_ns = future;
    let err = match capture_root_live(&future_request) {
        Err(error) => error,
        Ok(_) => panic!("future pause must be rejected"),
    };
    let rejection = match err {
        RootCaptureError::Rejected(rejection) => rejection,
        RootCaptureError::Capture(error) => panic!("expected rejection, got {error}"),
    };
    assert!(matches!(
        rejection.failure,
        SwapProofFailure::ProofBeforePause {
            phase: RootProofPhase::PreCapture,
            ..
        }
    ));
    helper_supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
}

// ---------------------------------------------------------------------------
// End-to-end proof that everything above compiles against the real interfaces
// ---------------------------------------------------------------------------

#[test]
fn fake_land_force_land_successful_boundary_uses_explicit_flag() {
    // Real memsnap capture -> force_land with an explicit boundary flag.
    let _guard = serial_guard();
    let dir = TestDir::new("forceland");
    let mem_size = 8 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) =
        spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 0x31), (4, 0x62)]);
    let store = dir.init_store("store");
    let vmstate_bytes = b"force-land-vmstate";
    let vmstate = dir.write_file("fl.vmstate", vmstate_bytes);
    let fs_root = object_hash(b"tree", b"force-land-tree");
    let request = root_request(
        "op-force-land",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    let mut verified = capture_root_live(&request).expect("force-land root capture");
    let child_id = verified.child_identity();
    let _gate = verified.resume_gate().unwrap();
    verified.mark_resumed(monotonic_now_ns()).unwrap();
    let expected = verified.artifact_ref();
    let receipt = verified.force_land(&expected, None).expect("force land");
    assert!(receipt.forced);
    assert_eq!(receipt.manifest_depth, 0);
    assert_eq!(receipt.version, MANIFEST_VERSION_FC);
    assert_eq!(receipt.parent, None);
    assert_eq!(receipt.fs_root, fs_root);
    assert_eq!(receipt.tail_hash, brewed_tail_hash(vmstate_bytes));
    assert!(receipt.closure_records > 0);
    assert_eq!(receipt.root_interval, Some(verified.interval().clone()));
    assert_eq!(verified.capture_state(), CaptureState::Landed);
    assert_gone(&child_id);
    // Same-op metadata mismatch is rejected before any child protocol write.
    let wrong_op = CapturedArtifactRef {
        operation_id: OperationId::new("other-op").unwrap(),
        manifest: expected.manifest,
        manifest_depth: expected.manifest_depth,
    };
    let mut second = capture_root_live(&agentvfs::sandbox_runtime_capture::RootCaptureRequest {
        operation_id: OperationId::new("op-force-land-2").unwrap(),
        identity: helper_id,
        pause_seq: 2,
        paused_at_ns: monotonic_now_ns(),
        mem_size,
        fs_root,
        vmstate: vmstate.clone(),
        store: store.clone(),
        memsnap_binary: PathBuf::from(MEMSNAP_BIN),
        work_dir: dir.path().to_path_buf(),
        dirty_mode: DirtyMode::Mincore,
        timeouts: capture_timeouts_for_tests(),
        hash_threads: Some(1),
        stderr_log: None,
    })
    .expect("second root capture");
    let child2 = second.child_identity();
    let _gate = second.resume_gate().unwrap();
    second.mark_resumed(monotonic_now_ns()).unwrap();
    let err = second.land(&wrong_op, None).unwrap_err();
    assert!(
        matches!(err, CaptureError::OperationIdMismatch { .. }),
        "{err:?}"
    );
    assert_eq!(second.capture_state(), CaptureState::Captured);
    let abort = second.abort_before_land(None).expect("abort second");
    assert!(!abort.store_mutated);
    assert_gone(&child2);

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn drop_unlanded_root_capture_discards_child_without_landing() {
    let _guard = serial_guard();
    let dir = TestDir::new("dropcleanup");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let store = dir.init_store("store");
    let vmstate = dir.write_file("d.vmstate", b"drop-vmstate");
    let fs_root = object_hash(b"tree", b"drop-tree");
    let request = root_request(
        "op-drop",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    let verified = capture_root_live(&request).expect("root capture before drop");
    let child_id = verified.child_identity();
    let manifest = verified.manifest();
    assert_eq!(verified.capture_state(), CaptureState::Captured);
    drop(verified);
    assert_gone(&child_id);
    assert!(!process_group_alive(child_id.pid));
    let expectation = ManifestExpectation {
        manifest,
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash: brewed_tail_hash(b"drop-vmstate"),
    };
    assert!(validate_landed_manifest(&store, &expectation).is_err());
    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn abort_fail_closed_on_dead_child_nonzero_exit_and_output_overflow() {
    let _guard = serial_guard();
    let dir = TestDir::new("abortfault");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let vmstate = dir.write_file("a.vmstate", b"abort-fault-vmstate");
    let tail_hash = brewed_tail_hash(b"abort-fault-vmstate");
    let fs_root = object_hash(b"tree", b"abort-fault-tree");

    // (a) Dead-before-abort must be ChildLost/Failed, never a clean discard.
    let store_a = dir.init_store("store-dead-abort");
    let dead_script = fake_memsnap(
        &dir,
        "dead-before-abort.sh",
        "printf 'captured @HASH@\\n'\nsleep 0.5\nexit 7",
    );
    let mut request_a = root_request(
        "op-dead-abort",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_a,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request_a.memsnap_binary = dead_script;
    let mut verified_a = capture_root_live(&request_a).expect("capture before death");
    let child_a = verified_a.child_identity();
    thread::sleep(Duration::from_millis(750));
    let err = verified_a.abort_before_land(None).unwrap_err();
    match &err {
        CaptureError::ChildLost { phase, .. } => assert_eq!(phase, "abort-before-request"),
        other => panic!("expected ChildLost for dead-before-abort, got {other:?}"),
    }
    assert_eq!(verified_a.capture_state(), CaptureState::Failed);
    assert_gone(&child_a);
    let expectation_a = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
    };
    assert!(validate_landed_manifest(&store_a, &expectation_a).is_err());

    // (b) Nonzero exit after an abort request fails closed as ChildLost.
    let store_b = dir.init_store("store-nonzero-abort");
    let nonzero_script = fake_memsnap(
        &dir,
        "nonzero-abort.sh",
        "printf 'captured @HASH@\\n'\n\
         while IFS= read -r line; do\n\
           case \"$line\" in\n\
             abort|discard) exit 3 ;;\n\
             land) exit 1 ;;\n\
           esac\n\
         done",
    );
    let mut request_b = root_request(
        "op-nonzero-abort",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_b,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request_b.memsnap_binary = nonzero_script;
    let mut verified_b = capture_root_live(&request_b).expect("capture before nonzero abort");
    let child_b = verified_b.child_identity();
    let err = verified_b.abort_before_land(None).unwrap_err();
    match &err {
        CaptureError::ChildLost { phase, .. } => assert_eq!(phase, "abort"),
        other => panic!("expected ChildLost for nonzero abort exit, got {other:?}"),
    }
    assert_eq!(verified_b.capture_state(), CaptureState::Failed);
    assert_gone(&child_b);
    let expectation_b = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
    };
    assert!(validate_landed_manifest(&store_b, &expectation_b).is_err());

    // (c) Abort-output overflow during abort fails closed as uncertain.
    let store_c = dir.init_store("store-overflow-abort");
    let overflow_script = fake_memsnap(
        &dir,
        "overflow-abort.sh",
        "printf 'captured @HASH@\\n'\n\
         while IFS= read -r line; do\n\
           case \"$line\" in\n\
             abort|discard)\n\
               dd if=/dev/zero bs=70000 count=1 2>/dev/null\n\
               sleep 1\n\
               exit 0\n\
               ;;\n\
             land) exit 1 ;;\n\
           esac\n\
         done",
    );
    let mut request_c = root_request(
        "op-overflow-abort",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_c,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    request_c.memsnap_binary = overflow_script;
    let mut verified_c = capture_root_live(&request_c).expect("capture before overflow abort");
    let child_c = verified_c.child_identity();
    let err = verified_c.abort_before_land(Some(500)).unwrap_err();
    match &err {
        CaptureError::PostFetchUncertain { phase, detail } => {
            assert_eq!(phase, "abort");
            assert!(detail.contains("overflow"), "{detail}");
        }
        other => panic!("expected PostFetchUncertain for abort overflow, got {other:?}"),
    }
    assert_eq!(verified_c.capture_state(), CaptureState::Uncertain);
    assert_gone(&child_c);
    assert!(!process_group_alive(child_c.pid));
    let expectation_c = ManifestExpectation {
        manifest: fake_hash(),
        fs_root,
        mem_size,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
    };
    assert!(validate_landed_manifest(&store_c, &expectation_c).is_err());

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn continuous_stderr_flood_is_bounded_for_capture_prefault_and_abort() {
    let _guard = serial_guard();
    let dir = TestDir::new("contflood");
    let mem_size = 4 * PAGE_SIZE;
    let mut supervisor = ProcessSupervisor::new();
    let (helper_handle, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 1)]);
    let vmstate = dir.write_file("c.vmstate", b"continuous-flood-vmstate");
    let fs_root = object_hash(b"tree", b"continuous-flood-tree");

    let flood_body = |pidfile: &Path| {
        format!(
            "echo $$ > '{}'\nwhile :; do yes E | head -c 32768 >&2; done",
            pidfile.display()
        )
    };

    // Capture timeout: continuous stderr must not postpone the timeout/kill.
    let store_cap = dir.init_store("store-cap-flood");
    let pid_cap = dir.join("cap-flood.pid");
    let cap_script = fake_memsnap(&dir, "cap-flood.sh", &flood_body(&pid_cap));
    let mut request_cap = root_request(
        "op-cap-flood",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_cap,
        dir.path(),
        DirtyMode::Mincore,
        CaptureTimeouts {
            capture_ms: 150,
            kill_grace_ms: 1_000,
            ..capture_timeouts_for_tests()
        },
        None,
    );
    request_cap.memsnap_binary = cap_script;
    let started = Instant::now();
    let err = match capture_root_live(&request_cap) {
        Err(error) => error,
        Ok(_) => panic!("continuous stderr capture must time out"),
    };
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "capture flood took {elapsed:?}"
    );
    assert!(
        matches!(
            err,
            RootCaptureError::Capture(CaptureError::Timeout { ref phase, .. }) if phase == "capture"
        ),
        "{err:?}"
    );
    assert!(wait_until(Duration::from_secs(1), || pid_cap.exists()));
    let pid: u32 = fs::read_to_string(&pid_cap)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_script_pid_gone(pid);
    assert!(!process_group_alive(pid));

    // Prefault timeout: same continuous stderr drain bound.
    let store_pf = dir.init_store("store-pf-flood");
    let pid_pf = dir.join("pf-flood.pid");
    let pf_script = fake_memsnap(&dir, "pf-flood.sh", &flood_body(&pid_pf));
    let pf_request = PrefaultRequest {
        operation_id: OperationId::new("op-pf-flood").unwrap(),
        identity: helper_id,
        mem_size,
        parent_manifest: object_hash(b"parent", b"pf-flood"),
        store: store_pf,
        parent_stores: Vec::new(),
        memsnap_binary: pf_script,
        work_dir: dir.path().to_path_buf(),
        timeouts: CaptureTimeouts {
            prefault_ms: 150,
            kill_grace_ms: 1_000,
            ..capture_timeouts_for_tests()
        },
        options: PrefaultOptions::default(),
        stderr_log: None,
    };
    let started = Instant::now();
    let err = run_prefault_plan(&pf_request).unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "prefault flood took {elapsed:?}"
    );
    assert!(
        matches!(err, CaptureError::PrefaultUnsafe { .. }),
        "{err:?}"
    );
    assert!(wait_until(Duration::from_secs(1), || pid_pf.exists()));
    let pid: u32 = fs::read_to_string(&pid_pf).unwrap().trim().parse().unwrap();
    assert_script_pid_gone(pid);
    assert!(!process_group_alive(pid));

    // Abort timeout with continuous stderr: forced kill is bounded and reaped.
    let store_abort = dir.init_store("store-abort-flood");
    let pid_abort = dir.join("abort-flood.pid");
    let abort_script = fake_memsnap(
        &dir,
        "abort-flood.sh",
        &format!(
            "printf 'captured @HASH@\\n'\necho $$ > '{}'\nwhile :; do yes E | head -c 32768 >&2; done",
            pid_abort.display()
        ),
    );
    let mut abort_request = root_request(
        "op-abort-flood",
        helper_id,
        mem_size,
        fs_root,
        &vmstate,
        &store_abort,
        dir.path(),
        DirtyMode::Mincore,
        capture_timeouts_for_tests(),
        None,
    );
    abort_request.memsnap_binary = abort_script;
    let mut verified_abort =
        capture_root_live(&abort_request).expect("capture before continuous stderr abort");
    let child_id = verified_abort.child_identity();
    let started = Instant::now();
    let outcome = verified_abort
        .abort_before_land(Some(150))
        .expect("bounded forced abort");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "abort flood took {elapsed:?}"
    );
    assert!(outcome.forced_kill);
    assert!(!outcome.store_mutated);
    assert_eq!(verified_abort.capture_state(), CaptureState::Discarded);
    assert_gone(&child_id);
    assert!(!process_group_alive(child_id.pid));
    assert!(wait_until(Duration::from_secs(1), || pid_abort.exists()));
    let pid: u32 = fs::read_to_string(&pid_abort)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_script_pid_gone(pid);
    assert!(!process_group_alive(pid));

    supervisor.kill(helper_handle, 2_000).unwrap();
    assert_gone(&helper_id);
    assert!(!process_group_alive(helper_id.pid));
}

#[test]
fn unix_http_connect_deadline_on_full_backlog() {
    let _guard = serial_guard();
    let dir = TestDir::new("connect");
    let socket_path = dir.join("backlog.sock");
    let path_bytes = socket_path.as_os_str().as_bytes();
    assert!(
        path_bytes.len() < 100,
        "test socket path too long: {} bytes",
        path_bytes.len()
    );
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in addr.sun_path.iter_mut().zip(path_bytes.iter()) {
        *dst = *src as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
        as libc::socklen_t;
    let listener =
        unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(listener >= 0);
    let rc = unsafe {
        libc::bind(
            listener,
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            addr_len,
        )
    };
    assert_eq!(rc, 0, "bind: {}", std::io::Error::last_os_error());
    let rc = unsafe { libc::listen(listener, 1) };
    assert_eq!(rc, 0, "listen: {}", std::io::Error::last_os_error());
    let mut clients = Vec::new();
    let mut queue_full = false;
    for _ in 0..16 {
        let client = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        assert!(client >= 0);
        let rc = unsafe {
            libc::connect(
                client,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                addr_len,
            )
        };
        if rc == 0 {
            clients.push(client);
            continue;
        }
        let errno = std::io::Error::last_os_error().raw_os_error();
        unsafe {
            libc::close(client);
        }
        if matches!(errno, Some(libc::EAGAIN) | Some(libc::EINPROGRESS)) {
            queue_full = true;
            break;
        }
        panic!("unexpected fill connect error {errno:?}");
    }
    assert!(queue_full, "could not fill AF_UNIX listen backlog");
    let started = Instant::now();
    let err = fetch_guest_dirty_log(&socket_path, 4 * PAGE_SIZE, 150).unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        matches!(
            err,
            CaptureError::DirtyFetch {
                uncertain: false,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(80),
        "connect did not wait for its deadline: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "connect exceeded its deadline: {elapsed:?}"
    );
    for client in clients {
        unsafe {
            libc::close(client);
        }
    }
    unsafe {
        libc::close(listener);
    }
    let _ = fs::remove_file(&socket_path);
}

fn layered_chunk_body(page: &[u8]) -> Vec<u8> {
    assert_eq!(page.len(), PAGE_SIZE as usize);
    let mut body = (PAGE_SIZE as u64).to_le_bytes().to_vec();
    body.extend_from_slice(page);
    body
}

fn layered_tail_body(vmstate: &[u8]) -> Vec<u8> {
    let mut body = (vmstate.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(vmstate);
    body
}

#[test]
fn layered_validate_landed_manifest_and_split_args_parent_store_chain() {
    let _guard = serial_guard();
    let dir = TestDir::new("layered-manifest");
    let parent_store = dir.init_store("parent-store");
    let child_store = dir.init_store("child-store");
    let pages = 3usize;
    let mem_size = (pages as u64) * PAGE_SIZE;

    let parent_tree = object_hash(b"tree", b"layered-parent-tree");
    let child_tree = object_hash(b"tree", b"layered-child-tree");
    let parent_vmstate = b"layered-parent-vmstate";
    let child_vmstate = b"layered-child-vmstate";

    let (parent_manifest, parent_tail) = {
        let mut mem = MemStore::open(&parent_store).unwrap();
        let zero = mem
            .write_record(CHUNK_TAG, &layered_chunk_body(&[0u8; PAGE_SIZE as usize]))
            .unwrap();
        let mut page_hashes = Vec::new();
        for (slot, fill) in [0x11u8, 0x00, 0x22].into_iter().enumerate() {
            let hash = if fill == 0 {
                zero
            } else {
                let mut page = vec![fill; PAGE_SIZE as usize];
                page[PAGE_SIZE as usize - 1] = slot as u8;
                mem.write_record(CHUNK_TAG, &layered_chunk_body(&page)).unwrap()
            };
            page_hashes.push(hash);
        }
        let tail_hash = mem
            .write_record(MTAIL_TAG, &layered_tail_body(parent_vmstate))
            .unwrap();
        let manifest = Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![BlockManifest {
                name: b"fc-mem".to_vec(),
                used_length: mem_size,
                page_hashes,
            }],
            tail_hash,
            branch: "main".into(),
            fs_root: parent_tree,
        };
        let manifest_hash = mem
            .write_record(MMAN_TAG, &encode_manifest(&manifest).unwrap())
            .unwrap();
        mem.note_mem_anchor(&parent_tree, &manifest_hash).unwrap();
        mem.commit().unwrap();
        (manifest_hash, tail_hash)
    };

    let (child_manifest, child_tail) = {
        let mut mem = MemStore::open(&child_store).unwrap();
        let _zero = mem
            .write_record(CHUNK_TAG, &layered_chunk_body(&[0u8; PAGE_SIZE as usize]))
            .unwrap();
        let mut page = vec![0x33u8; PAGE_SIZE as usize];
        page[PAGE_SIZE as usize - 1] = 1;
        let override_hash = mem
            .write_record(CHUNK_TAG, &layered_chunk_body(&page))
            .unwrap();
        let tail_hash = mem
            .write_record(MTAIL_TAG, &layered_tail_body(child_vmstate))
            .unwrap();
        let sparse = SparseManifest {
            depth: 1,
            parent: parent_manifest,
            section_id: 1,
            instance_id: 2,
            version_id: 3,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: mem_size,
                nonzero_runs: vec![SparseRun { start: 0, len: 1 }],
                hashes: vec![override_hash],
                zero_runs: Vec::new(),
            },
            tail_hash,
            branch: "main".into(),
            fs_root: child_tree,
        };
        let manifest_hash = mem
            .write_record(
                MMAN_TAG,
                &encode_sparse_manifest(&sparse).unwrap(),
            )
            .unwrap();
        mem.note_mem_anchor(&child_tree, &manifest_hash).unwrap();
        mem.commit().unwrap();
        (manifest_hash, tail_hash)
    };

    let expectation = ManifestExpectation {
        manifest: child_manifest,
        fs_root: child_tree,
        mem_size,
        shape: ManifestShape::DiffSparse {
            parent: parent_manifest,
        },
        expected_depth: 1,
        tail_hash: child_tail,
    };
    let validation =
        validate_landed_manifest_layered(&child_store, &[parent_store.clone()], &expectation)
            .expect("layered validation resolves parent manifest and parent chunks");
    assert_eq!(validation.depth, 1);
    assert_eq!(validation.parent, Some(parent_manifest));
    assert!(validation.closure_records > 0);
    assert_eq!(parent_tail, {
        let mem = MemStore::open(&parent_store).unwrap();
        agentvfs::memsnap::manifest_head(&mem, &parent_manifest)
            .unwrap()
            .tail_hash
    });

    // Single-store validation and a missing/duplicate parent layer fail
    // closed (the child store alone has no parent manifest).
    assert!(validate_landed_manifest(&child_store, &expectation).is_err());
    let missing_parent = dir.join("missing-parent");
    assert!(validate_landed_manifest_layered(
        &child_store,
        &[missing_parent],
        &expectation
    )
    .is_err());
    assert!(validate_landed_manifest_layered(
        &child_store,
        &[child_store.clone()],
        &expectation
    )
    .is_err());
    // A wrong parent manifest still fails the sparse parent pairing.
    let mut bad_expectation = expectation.clone();
    bad_expectation.shape = ManifestShape::DiffSparse {
        parent: Hash([0x44; 32]),
    };
    assert!(validate_landed_manifest_layered(
        &child_store,
        &[parent_store.clone()],
        &bad_expectation
    )
    .is_err());

    // Split argument builder emits the full nearest-first parent layer chain
    // and refuses a parent layer without a parent manifest.
    let grandparent_store = dir.join("grandparent-store");
    let diff_args_request = LiveSplitArgsRequest {
        role: CaptureRole::Diff,
        identity: FcProcessIdentity {
            pid: 4242,
            start_time_ticks: 99,
        },
        mem_size,
        vmstate: dir.join("diff.vmstate"),
        store: child_store.clone(),
        parent_stores: vec![parent_store.clone(), grandparent_store.clone()],
        fs_root: child_tree,
        parent_manifest: Some(parent_manifest),
        dirty_bitmap: None,
        incremental: true,
        defer_land: true,
        hash_threads: Some(1),
        maps_fd: None,
    };
    let rendered: Vec<String> = build_live_split_args(&diff_args_request)
        .expect("layered split args")
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let store_pos = rendered.iter().position(|a| a == "--store").unwrap();
    assert_eq!(rendered[store_pos + 1], child_store.display().to_string());
    assert_eq!(rendered[store_pos + 2], "--parent-store");
    assert_eq!(rendered[store_pos + 3], parent_store.display().to_string());
    assert_eq!(rendered[store_pos + 4], "--parent-store");
    assert_eq!(rendered[store_pos + 5], grandparent_store.display().to_string());
    let fs_pos = rendered.iter().position(|a| a == "--fs-root").unwrap();
    assert!(store_pos + 5 < fs_pos);
    let mut without_parent_manifest = diff_args_request.clone();
    without_parent_manifest.parent_manifest = None;
    assert!(build_live_split_args(&without_parent_manifest).is_err());
    let mut root_with_parent_store = diff_args_request.clone();
    root_with_parent_store.role = CaptureRole::Root;
    root_with_parent_store.parent_manifest = None;
    assert!(build_live_split_args(&root_with_parent_store).is_err());
}

#[test]
fn layered_prefault_request_emits_repeated_parent_store() {
    let _guard = serial_guard();
    let dir = TestDir::new("layered-prefault-args");
    let mut supervisor = ProcessSupervisor::new();
    let mem_size = 2 * PAGE_SIZE;
    let (helper, helper_id) = spawn_memfd_helper(&mut supervisor, &dir, mem_size, &[(0, 0x51)]);
    let store = dir.init_store("prefault-store");
    let parent_store = dir.join("prefault-parent");
    let grandparent_store = dir.join("prefault-grandparent");
    let args_file = dir.join("prefault-args.txt");
    let script = dir.write_script(
        "fake-prefault.sh",
        &format!("printf '%s\\n' \"$@\" > '{}'\nexit 7", args_file.display()),
    );
    let request = PrefaultRequest {
        operation_id: OperationId::new("op-layered-prefault").unwrap(),
        identity: helper_id,
        mem_size,
        parent_manifest: object_hash(b"parent", b"layered-prefault"),
        store: store.clone(),
        parent_stores: vec![parent_store.clone(), grandparent_store.clone()],
        memsnap_binary: script,
        work_dir: dir.path().to_path_buf(),
        timeouts: capture_timeouts_for_tests(),
        options: PrefaultOptions::default(),
        stderr_log: None,
    };
    let error = run_prefault_plan(&request).expect_err("fake prefault exits non-zero");
    assert!(matches!(error, CaptureError::PrefaultUnsafe { .. }), "{error:?}");
    let recorded = fs::read_to_string(&args_file).expect("fake prefault recorded args");
    let args: Vec<&str> = recorded.lines().collect();
    let store_pos = args.iter().position(|a| *a == "--store").expect("--store");
    assert_eq!(args[store_pos + 1], store.display().to_string());
    assert_eq!(args[store_pos + 2], "--parent-store");
    assert_eq!(args[store_pos + 3], parent_store.display().to_string());
    assert_eq!(args[store_pos + 4], "--parent-store");
    assert_eq!(args[store_pos + 5], grandparent_store.display().to_string());
    let _ = supervisor.kill(helper, 1_000);
}

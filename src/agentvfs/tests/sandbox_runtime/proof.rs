use agentvfs::sandbox_runtime::{
    evaluate_root_guard, verify_root_swap_proofs, CaptureWindow, FcProcessIdentity, PauseContext,
    RootGuardVerdict, RootProofPhase, SwapCleanProof, SwapProofFailure, SwapProofSource,
};
use serde_json::Value;

use crate::common::{json_fixture, read_fixture};

fn identity() -> FcProcessIdentity {
    FcProcessIdentity {
        pid: 4242,
        start_time_ticks: 9001,
    }
}

fn failing_phase_kind(failure: &SwapProofFailure) -> &'static str {
    match failure {
        SwapProofFailure::NotClean { .. } => "not_clean",
        SwapProofFailure::MalformedGrammar { .. } => "malformed_grammar",
        SwapProofFailure::MalformedEvidence { .. } => "malformed_evidence",
        SwapProofFailure::InvalidIdentity => "invalid_identity",
        SwapProofFailure::InvalidProof { .. } => "invalid_proof",
        SwapProofFailure::GuestPidMismatch { .. } => "guest_pid_mismatch",
        SwapProofFailure::MissingProof { .. } => "missing_proof",
        SwapProofFailure::SourceMismatch { .. } => "source_mismatch",
        SwapProofFailure::PidMismatch { .. } => "pid_mismatch",
        SwapProofFailure::StartTimeMismatch { .. } => "start_time_mismatch",
        SwapProofFailure::PauseSeqMismatch { .. } => "pause_seq_mismatch",
        SwapProofFailure::ResumedBeforeVerification => "resumed_before_verification",
        SwapProofFailure::ProofBeforePause { .. } => "proof_before_pause",
        SwapProofFailure::ProofNotBeforeCapture { .. } => "proof_not_before_capture",
        SwapProofFailure::ProofNotAfterCapture { .. } => "proof_not_after_capture",
        SwapProofFailure::StaleProof { .. } => "stale_proof",
        SwapProofFailure::InvalidCaptureWindow { .. } => "invalid_capture_window",
    }
}

#[test]
fn swap_clean_proof_grammar_golden() {
    let fixture = json_fixture("swap_proof_grammar.json");
    for case in fixture["valid"].as_array().unwrap() {
        let line = case["line"].as_str().unwrap();
        let expected: SwapCleanProof = serde_json::from_value(case["proof"].clone()).unwrap();
        let parsed = SwapCleanProof::parse_grammar_line(line).unwrap();
        assert_eq!(parsed, expected);
        assert_eq!(parsed.to_grammar_line(), line);
        assert!(parsed.is_valid_clean());
    }
    for case in fixture["invalid"].as_array().unwrap() {
        let line = case["line"].as_str().unwrap();
        let failure = SwapCleanProof::parse_grammar_line(line)
            .err()
            .unwrap_or_else(|| panic!("case {} must fail", case["name"]));
        assert_eq!(
            failing_phase_kind(&failure),
            case["failure_kind"].as_str().unwrap(),
            "case {}",
            case["name"]
        );
    }
}

#[test]
fn swap_clean_evidence_sources_golden() {
    let pause_seq = 7;
    let observed_at_ns = 1100;

    let clean = SwapCleanProof::observe_global_meminfo(
        &read_fixture("swap_proof/meminfo_clean.txt"),
        identity(),
        pause_seq,
        observed_at_ns,
    )
    .unwrap();
    assert_eq!(clean.source, SwapProofSource::GlobalMeminfo);
    assert_eq!(clean.used_kib, 0);
    assert_eq!(clean.vmas, None);
    assert!(clean.is_valid_clean());

    let dirty = SwapCleanProof::observe_global_meminfo(
        &read_fixture("swap_proof/meminfo_dirty.txt"),
        identity(),
        pause_seq,
        observed_at_ns,
    )
    .unwrap_err();
    assert_eq!(
        dirty,
        SwapProofFailure::NotClean {
            source: SwapProofSource::GlobalMeminfo,
            used_kib: 4_926_852,
        }
    );

    let malformed = SwapCleanProof::observe_global_meminfo(
        &read_fixture("swap_proof/meminfo_malformed.txt"),
        identity(),
        pause_seq,
        observed_at_ns,
    )
    .unwrap_err();
    assert!(matches!(
        malformed,
        SwapProofFailure::MalformedEvidence {
            source: SwapProofSource::GlobalMeminfo,
            ..
        }
    ));

    let mem_size = 4u64 << 30;
    let guest_clean = SwapCleanProof::observe_guest_smaps(
        4242,
        &read_fixture("swap_proof/smaps_guest_clean.txt"),
        mem_size,
        identity(),
        pause_seq,
        observed_at_ns,
    )
    .unwrap();
    assert_eq!(guest_clean.source, SwapProofSource::GuestSmaps);
    assert_eq!(guest_clean.used_kib, 0);
    assert_eq!(guest_clean.vmas, Some(2));

    let guest_dirty = SwapCleanProof::observe_guest_smaps(
        4242,
        &read_fixture("swap_proof/smaps_guest_dirty.txt"),
        mem_size,
        identity(),
        pause_seq,
        observed_at_ns,
    )
    .unwrap_err();
    assert_eq!(
        guest_dirty,
        SwapProofFailure::NotClean {
            source: SwapProofSource::GuestSmaps,
            used_kib: 860_160,
        }
    );

    let wrong_pid = SwapCleanProof::observe_guest_smaps(
        1111,
        &read_fixture("swap_proof/smaps_guest_clean.txt"),
        mem_size,
        identity(),
        pause_seq,
        observed_at_ns,
    )
    .unwrap_err();
    assert_eq!(
        wrong_pid,
        SwapProofFailure::GuestPidMismatch {
            expected_pid: 4242,
            actual_pid: 1111,
        }
    );

    let malformed_smaps = SwapCleanProof::observe_guest_smaps(
        4242,
        "",
        mem_size,
        identity(),
        pause_seq,
        observed_at_ns,
    )
    .unwrap_err();
    assert!(matches!(
        malformed_smaps,
        SwapProofFailure::MalformedEvidence {
            source: SwapProofSource::GuestSmaps,
            ..
        }
    ));
}

fn parse_optional_proof(case: &Value, key: &str) -> Option<SwapCleanProof> {
    let value = &case[key];
    if value.is_null() {
        None
    } else {
        Some(serde_json::from_value(value.clone()).unwrap())
    }
}

#[test]
fn root_guard_interval_cases_golden() {
    let fixture = json_fixture("root_guard_cases.json");
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let pre = parse_optional_proof(case, "pre");
        let post = parse_optional_proof(case, "post");
        let capture: CaptureWindow = serde_json::from_value(case["capture"].clone()).unwrap();
        let pause: PauseContext = serde_json::from_value(case["pause"].clone()).unwrap();
        let dirty_fetch_issued = case["dirty_fetch_issued"].as_bool().unwrap();
        let verdict = evaluate_root_guard(
            pre.as_ref(),
            post.as_ref(),
            capture,
            &pause,
            dirty_fetch_issued,
        );
        let actual = serde_json::to_value(&verdict).unwrap();
        assert_eq!(actual, case["expect"], "root guard case {name}");
    }
}

#[test]
fn root_proof_interval_brackets_and_zeroing_window() {
    let pre = SwapCleanProof::observe_global_meminfo(
        &read_fixture("swap_proof/meminfo_clean.txt"),
        identity(),
        7,
        1100,
    )
    .unwrap();
    let post = SwapCleanProof::observe_global_meminfo(
        &read_fixture("swap_proof/meminfo_clean.txt"),
        identity(),
        7,
        1900,
    )
    .unwrap();
    let capture = CaptureWindow {
        started_ns: 1200,
        finished_ns: 1800,
    };
    let pause = PauseContext {
        identity: identity(),
        pause_seq: 7,
        paused_at_ns: 1000,
        resumed_at_ns: None,
    };
    let interval = verify_root_swap_proofs(&pre, &post, capture, &pause).unwrap();
    assert!(interval.brackets_capture());
    assert!(interval.permits_absent_zero_at(1200));
    assert!(interval.permits_absent_zero_at(1800));
    assert!(!interval.permits_absent_zero_at(1199));
    assert!(!interval.permits_absent_zero_at(1801));

    let verdict = evaluate_root_guard(Some(&pre), Some(&post), capture, &pause, false);
    match verdict {
        RootGuardVerdict::Verified {
            dirty_baseline_settle_allowed,
            resume_allowed,
            land_allowed,
            publish_allowed,
            ..
        } => {
            assert!(dirty_baseline_settle_allowed);
            assert!(resume_allowed);
            assert!(land_allowed);
            assert!(publish_allowed);
        }
        RootGuardVerdict::Rejected { .. } => panic!("valid proofs must verify"),
    }
}

#[test]
fn root_proof_rejects_reversed_or_invalid_pause_context() {
    let pre = SwapCleanProof::observe_global_meminfo(
        &read_fixture("swap_proof/meminfo_clean.txt"),
        identity(),
        7,
        1100,
    )
    .unwrap();
    let post = SwapCleanProof::observe_global_meminfo(
        &read_fixture("swap_proof/meminfo_clean.txt"),
        identity(),
        7,
        1900,
    )
    .unwrap();
    let capture = CaptureWindow {
        started_ns: 1200,
        finished_ns: 1800,
    };
    let pause = PauseContext {
        identity: identity(),
        pause_seq: 7,
        paused_at_ns: 1000,
        resumed_at_ns: Some(900),
    };
    let failure = verify_root_swap_proofs(&pre, &post, capture, &pause).unwrap_err();
    assert!(matches!(failure, SwapProofFailure::InvalidProof { .. }));

    let pause = PauseContext {
        identity: identity(),
        pause_seq: 7,
        paused_at_ns: 1000,
        resumed_at_ns: Some(1950),
    };
    let failure = verify_root_swap_proofs(&pre, &post, capture, &pause).unwrap_err();
    assert_eq!(failure, SwapProofFailure::ResumedBeforeVerification);

    match evaluate_root_guard(None, Some(&post), capture, &pause_without_resume(), false) {
        RootGuardVerdict::Rejected {
            failure: SwapProofFailure::MissingProof { phase },
            capture_discarded,
            root_manifest_allowed,
            land_allowed,
            publish_allowed,
            root_retry_required,
            resume_allowed,
            resume_fence,
            ..
        } => {
            assert_eq!(phase, RootProofPhase::PreCapture);
            assert!(capture_discarded);
            assert!(!root_manifest_allowed);
            assert!(!land_allowed);
            assert!(!publish_allowed);
            assert!(root_retry_required);
            assert!(resume_allowed);
            assert_eq!(
                resume_fence,
                agentvfs::sandbox_runtime::ResumeFence::BestEffort
            );
        }
        other => panic!("missing pre proof must reject: {other:?}"),
    }
}

fn pause_without_resume() -> PauseContext {
    PauseContext {
        identity: identity(),
        pause_seq: 7,
        paused_at_ns: 1000,
        resumed_at_ns: None,
    }
}

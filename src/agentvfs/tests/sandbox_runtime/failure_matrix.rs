use agentvfs::sandbox_runtime::{
    evaluate_failure, pending_resolution, CapturedArtifactRef, CheckpointRef, FailureScenario,
    FetchState, OperationId, PendingAction, PendingCapture, PendingState, TruthAuthority,
};

use crate::common::{hash, json_fixture};

#[test]
fn post_fetch_failure_matrix_golden() {
    let fixture = json_fixture("post_fetch_failure_matrix.json");
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let scenario: FailureScenario = serde_json::from_value(case["scenario"].clone()).unwrap();
        let verdict = evaluate_failure(&scenario);
        verdict
            .validate()
            .unwrap_or_else(|error| panic!("{} verdict invalid: {error}", scenario.name));
        let actual = serde_json::to_value(&verdict).unwrap();
        assert_eq!(
            actual, case["expect"],
            "post-fetch failure matrix case {}",
            scenario.name
        );
        assert!(!verdict.invalidate_and_continue_allowed);
        assert_eq!(verdict.committed_truth, TruthAuthority::Cas);
        assert!(!verdict.lineage_advanced);
        assert!(!verdict.root_manifest_emitted);
    }
}

fn artifact(operation_id: &str) -> CapturedArtifactRef {
    CapturedArtifactRef {
        operation_id: OperationId::new(operation_id).unwrap(),
        manifest: hash(3),
        manifest_depth: 1,
    }
}

fn pending(state: PendingState, captured: Option<CapturedArtifactRef>) -> PendingCapture {
    PendingCapture {
        operation_id: OperationId::new("op-7").unwrap(),
        state,
        dirty_fetch: FetchState::Issued,
        captured,
        dirty_parent: Some(hash(2)),
    }
}

#[test]
fn pending_resolution_matches_same_operation_and_manifest_only() {
    let last = CheckpointRef {
        commit: hash(1),
        manifest: Some(hash(2)),
        generation: 1,
    };
    let good = pending(PendingState::Captured, Some(artifact("op-7")));
    assert_eq!(good.retained_capture(), Some(&artifact("op-7")));
    let resolution = pending_resolution(&good, Some(&last));
    assert!(!resolution.invalidate_and_continue_allowed);
    assert!(!resolution.resume_from_old_parent_allowed);
    assert_eq!(
        resolution.allowed_actions,
        vec![
            PendingAction::RetrySameArtifact {
                operation_id: OperationId::new("op-7").unwrap(),
                artifact: artifact("op-7"),
            },
            PendingAction::StopRestoreLastPublished { target: last },
            PendingAction::StopNewSwapSafeRoot,
        ]
    );

    let mismatch = pending(PendingState::Captured, Some(artifact("op-other")));
    assert!(mismatch.retained_capture().is_none());
    let resolution = pending_resolution(&mismatch, None);
    assert_eq!(
        resolution.allowed_actions,
        vec![PendingAction::StopNewSwapSafeRoot]
    );
    assert!(!resolution.invalidate_and_continue_allowed);
    assert!(!resolution.resume_from_old_parent_allowed);
}

#[test]
fn pending_invalidated_lost_or_uncertain_follows_dirty_safety() {
    let last = CheckpointRef {
        commit: hash(1),
        manifest: Some(hash(2)),
        generation: 1,
    };
    for state in [PendingState::Invalidated, PendingState::Lost] {
        let pending = pending(state, Some(artifact("op-7")));
        assert!(!pending.artifact_retryable());
        let resolution = pending_resolution(&pending, Some(&last));
        assert_eq!(
            resolution.allowed_actions,
            vec![
                PendingAction::StopRestoreLastPublished {
                    target: last.clone()
                },
                PendingAction::StopNewSwapSafeRoot,
            ]
        );
        assert!(!resolution.invalidate_and_continue_allowed);
    }
    let uncertain = pending(PendingState::Uncertain, Some(artifact("op-7")));
    assert!(uncertain.artifact_retryable());
    let resolution = pending_resolution(&uncertain, None);
    assert_eq!(
        resolution.allowed_actions,
        vec![
            PendingAction::RetrySameArtifact {
                operation_id: OperationId::new("op-7").unwrap(),
                artifact: artifact("op-7"),
            },
            PendingAction::StopNewSwapSafeRoot,
        ]
    );
    assert!(!resolution.invalidate_and_continue_allowed);
}

use agentvfs::commit::RuntimeCompat;
use agentvfs::sandbox_runtime::{
    reconcile_recovery, CapturedArtifactRef, CasTruth, CheckpointReceipt, CheckpointTimings,
    CheckpointWatermark, FetchState, OperationId, PendingArtifactState, PendingCapture,
    PendingLossReason, PendingRecoveryOutcome, PendingState, PublishedCheckpoint,
    RuntimeCacheState, SandboxHandle, SandboxId, SandboxState, TruthAuthority,
};

use crate::common::hash;

fn handle() -> SandboxHandle {
    SandboxHandle {
        sandbox_id: SandboxId::new("sb-1").unwrap(),
        generation: 1,
    }
}

fn published(commit: u8, manifest: u8) -> PublishedCheckpoint {
    PublishedCheckpoint {
        commit: hash(commit),
        tree: hash(commit + 10),
        manifest: Some(hash(manifest)),
        manifest_depth: Some(1),
        runtime_snapshot_ref: Some(hash(manifest)),
        runtime_compat: None,
    }
}

fn published_full(commit: u8, manifest: u8) -> PublishedCheckpoint {
    PublishedCheckpoint {
        commit: hash(commit),
        tree: hash(commit + 10),
        manifest: Some(hash(manifest)),
        manifest_depth: Some(1),
        runtime_snapshot_ref: Some(hash(manifest)),
        runtime_compat: Some(RuntimeCompat::new(
            "firecracker",
            "1.14.0",
            1 << 30,
            2,
            "machine-config",
        )),
    }
}

fn committed_receipt(published: &PublishedCheckpoint) -> CheckpointReceipt {
    CheckpointReceipt {
        op_id: OperationId::new("op-1").unwrap(),
        sandbox: handle(),
        state: SandboxState::CapturedLanded,
        commit: Some(published.commit),
        tree_root: published.tree,
        manifest: published.manifest,
        manifest_depth: published.manifest_depth,
        runtime_snapshot_ref: published.runtime_snapshot_ref,
        runtime_compat: published.runtime_compat.clone(),
        watermark: CheckpointWatermark::Published,
        timings: CheckpointTimings::default(),
        lineage_advanced: true,
    }
}

fn artifact(operation_id: &str, manifest: u8) -> CapturedArtifactRef {
    CapturedArtifactRef {
        operation_id: OperationId::new(operation_id).unwrap(),
        manifest: hash(manifest),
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

fn cache(pending: Option<PendingCapture>) -> RuntimeCacheState {
    RuntimeCacheState {
        sandbox: handle(),
        cached_head: None,
        cached_checkpoints: Vec::new(),
        cached_receipt: None,
        pending,
    }
}

#[test]
fn cas_truth_wins_over_stale_cache() {
    let cp1 = published(1, 2);
    let orphan = published(9, 9);
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![cp1.clone()],
        durable_manifests: vec![hash(2)],
    };
    let mut cache = cache(None);
    cache.cached_head = Some(hash(9));
    cache.cached_checkpoints = vec![cp1.clone(), orphan.clone()];

    let report = reconcile_recovery(&cas, &cache, None);
    assert_eq!(report.head, Some(hash(1)));
    assert_eq!(report.checkpoints, vec![cp1]);
    assert_eq!(report.orphaned_commits, vec![hash(9)]);
    assert!(report.cache_rebuilt);
    assert_eq!(report.cache_head_was, Some(hash(9)));
    assert_eq!(report.pending, PendingRecoveryOutcome::None);
    assert_eq!(report.committed_truth, TruthAuthority::Cas);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
}

#[test]
fn orphaned_cached_receipt_never_fabricates_publication() {
    let cas = CasTruth {
        branch: "main".into(),
        head: None,
        published: Vec::new(),
        durable_manifests: Vec::new(),
    };
    let mut cache = cache(None);
    cache.cached_head = Some(hash(9));
    cache.cached_receipt = Some(CheckpointReceipt {
        op_id: OperationId::new("op-9").unwrap(),
        sandbox: handle(),
        state: SandboxState::CapturedLanded,
        commit: Some(hash(9)),
        tree_root: hash(19),
        manifest: Some(hash(3)),
        manifest_depth: Some(0),
        runtime_snapshot_ref: Some(hash(3)),
        runtime_compat: None,
        watermark: CheckpointWatermark::Published,
        timings: CheckpointTimings::default(),
        lineage_advanced: true,
    });

    let report = reconcile_recovery(&cas, &cache, None);
    assert_eq!(report.head, None);
    assert!(report.checkpoints.is_empty());
    assert_eq!(report.orphaned_commits, vec![hash(9)]);
    assert!(report.cache_rebuilt);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
}

#[test]
fn pending_capture_already_committed_in_cas_is_committed_truth() {
    let cp = published(1, 3);
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![cp],
        durable_manifests: vec![hash(3)],
    };
    let mut cache = cache(Some(pending(
        PendingState::Captured,
        Some(artifact("op-7", 3)),
    )));
    cache.cached_head = Some(hash(9));

    let report = reconcile_recovery(&cas, &cache, None);
    assert_eq!(
        report.pending,
        PendingRecoveryOutcome::Committed {
            commit: hash(1),
            manifest: hash(3),
        }
    );
    assert_eq!(report.head, Some(hash(1)));
    assert!(report.cache_rebuilt);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
}

#[test]
fn pending_retryable_preserves_same_operation_and_manifest() {
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![published(1, 2)],
        durable_manifests: vec![hash(2)],
    };
    let cache = cache(Some(pending(
        PendingState::Uncertain,
        Some(artifact("op-7", 3)),
    )));
    let report = reconcile_recovery(
        &cas,
        &cache,
        Some(PendingArtifactState::ValidatedLandedManifest),
    );
    assert_eq!(
        report.pending,
        PendingRecoveryOutcome::Retryable {
            operation_id: OperationId::new("op-7").unwrap(),
            artifact: artifact("op-7", 3),
        }
    );
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
    assert_eq!(report.committed_truth, TruthAuthority::Cas);
}

#[test]
fn pending_invalidated_lost_or_mismatched_requires_stop_restore_new_root() {
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![published(1, 2)],
        durable_manifests: vec![hash(2)],
    };
    let cases = [
        (
            pending(PendingState::Invalidated, Some(artifact("op-7", 3))),
            PendingLossReason::Invalidated,
        ),
        (
            pending(PendingState::Lost, Some(artifact("op-7", 3))),
            PendingLossReason::Lost,
        ),
        (
            pending(PendingState::Captured, None),
            PendingLossReason::MissingArtifact,
        ),
        (
            pending(PendingState::Captured, Some(artifact("op-other", 3))),
            PendingLossReason::OperationMismatch,
        ),
    ];
    for (pending, reason) in cases {
        let report = reconcile_recovery(&cas, &cache(Some(pending)), None);
        assert_eq!(
            report.pending,
            PendingRecoveryOutcome::StopRestoreOrNewSafeRoot { reason }
        );
        assert_eq!(report.committed_truth, TruthAuthority::Cas);
        assert!(!report.lineage_advanced);
        assert!(!report.fabricated_publication);
    }
}

#[test]
fn no_pending_and_matching_cache_does_not_require_rebuild() {
    let cp = published(1, 2);
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![cp.clone()],
        durable_manifests: vec![hash(2)],
    };
    let mut cache = cache(None);
    cache.cached_head = Some(hash(1));
    cache.cached_checkpoints = vec![cp.clone()];
    let report = reconcile_recovery(&cas, &cache, None);
    assert!(!report.cache_rebuilt);
    assert_eq!(report.head, Some(hash(1)));
    assert_eq!(report.checkpoints, vec![cp]);
    assert_eq!(report.pending, PendingRecoveryOutcome::None);
}

#[test]
fn same_commit_different_manifest_rebuilds_cache_and_cas_wins() {
    let cas_record = published_full(1, 2);
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![cas_record.clone()],
        durable_manifests: vec![hash(2)],
    };
    let mut cached_record = cas_record.clone();
    cached_record.manifest = Some(hash(8));
    cached_record.runtime_snapshot_ref = Some(hash(8));
    let mut cache = cache(None);
    cache.cached_head = Some(hash(1));
    cache.cached_checkpoints = vec![cached_record];

    let report = reconcile_recovery(&cas, &cache, None);
    assert_eq!(report.head, Some(hash(1)));
    assert_eq!(report.checkpoints, vec![cas_record]);
    assert!(
        report.cache_rebuilt,
        "same commit with different manifest must rebuild"
    );
    assert!(report.orphaned_commits.is_empty());
    assert_eq!(report.pending, PendingRecoveryOutcome::None);
    assert_eq!(report.committed_truth, TruthAuthority::Cas);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
}

#[test]
fn same_commit_different_published_fields_rebuild_cache() {
    let cas_record = published_full(1, 2);
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![cas_record.clone()],
        durable_manifests: vec![hash(2)],
    };
    type Mutation = fn(&mut PublishedCheckpoint);
    let mutations: [(&str, Mutation); 5] = [
        ("tree", |record| record.tree = hash(99)),
        ("manifest", |record| record.manifest = Some(hash(8))),
        ("manifest_depth", |record| {
            record.manifest_depth = Some(2);
        }),
        ("runtime_snapshot_ref", |record| {
            record.runtime_snapshot_ref = Some(hash(8));
        }),
        ("runtime_compat", |record| {
            record.runtime_compat = Some(RuntimeCompat::new(
                "firecracker",
                "9.9.9",
                1 << 30,
                2,
                "other-machine",
            ));
        }),
    ];
    for (field, mutate) in mutations {
        let mut cached_record = cas_record.clone();
        mutate(&mut cached_record);
        let mut cache = cache(None);
        cache.cached_head = Some(hash(1));
        cache.cached_checkpoints = vec![cached_record];
        let report = reconcile_recovery(&cas, &cache, None);
        assert!(
            report.cache_rebuilt,
            "same commit with different {field} must rebuild"
        );
        assert_eq!(report.head, Some(hash(1)));
        assert_eq!(
            report.checkpoints,
            vec![cas_record.clone()],
            "CAS wins for {field}"
        );
    }
}

#[test]
fn cached_receipt_metadata_mismatch_rebuilds_cache() {
    let cas_record = published_full(1, 2);
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![cas_record.clone()],
        durable_manifests: vec![hash(2)],
    };
    let mut cache = cache(None);
    cache.cached_head = Some(hash(1));
    cache.cached_checkpoints = vec![cas_record.clone()];
    cache.cached_receipt = Some(committed_receipt(&cas_record));
    assert!(!reconcile_recovery(&cas, &cache, None).cache_rebuilt);

    let mut stale_manifest = cache.clone();
    stale_manifest.cached_receipt.as_mut().unwrap().manifest = Some(hash(8));
    assert!(reconcile_recovery(&cas, &stale_manifest, None).cache_rebuilt);

    let mut stale_tree = cache.clone();
    stale_tree.cached_receipt.as_mut().unwrap().tree_root = hash(99);
    assert!(reconcile_recovery(&cas, &stale_tree, None).cache_rebuilt);

    let mut stale_compat = cache;
    stale_compat.cached_receipt.as_mut().unwrap().runtime_compat = None;
    assert!(reconcile_recovery(&cas, &stale_compat, None).cache_rebuilt);
}

#[test]
fn pending_recovery_requires_backend_artifact_evidence() {
    let cas = CasTruth {
        branch: "main".into(),
        head: Some(hash(1)),
        published: vec![published(1, 2)],
        durable_manifests: vec![hash(2)],
    };
    let retryable_metadata = cache(Some(pending(
        PendingState::Uncertain,
        Some(artifact("op-7", 3)),
    )));
    // Cached metadata alone never proves the capture is recoverable.
    for evidence in [None, Some(PendingArtifactState::MissingArtifact)] {
        let report = reconcile_recovery(&cas, &retryable_metadata, evidence);
        assert_eq!(
            report.pending,
            PendingRecoveryOutcome::StopRestoreOrNewSafeRoot {
                reason: PendingLossReason::MissingArtifact,
            }
        );
    }
    let report = reconcile_recovery(
        &cas,
        &retryable_metadata,
        Some(PendingArtifactState::Lost),
    );
    assert_eq!(
        report.pending,
        PendingRecoveryOutcome::StopRestoreOrNewSafeRoot {
            reason: PendingLossReason::Lost,
        }
    );
    for evidence in [
        PendingArtifactState::LiveRetainedCapture,
        PendingArtifactState::ValidatedLandedManifest,
    ] {
        let report = reconcile_recovery(&cas, &retryable_metadata, Some(evidence));
        assert_eq!(
            report.pending,
            PendingRecoveryOutcome::Retryable {
                operation_id: OperationId::new("op-7").unwrap(),
                artifact: artifact("op-7", 3),
            }
        );
    }
}

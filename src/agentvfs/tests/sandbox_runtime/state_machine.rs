use agentvfs::commit::RuntimeCompat;
use agentvfs::sandbox_runtime::{
    complete_publish, plan_operation, CaptureMode, CapturedArtifactRef, CheckpointReceipt,
    CheckpointRef, CheckpointTimings, CheckpointWatermark, ChildForkOutcome, ChildForkResult,
    CleanupContext, CleanupPolicy, FamilyServeIdentity, FetchState, ForkReceipt, LandReceipt,
    OperationBody, OperationContext, OperationId, OperationKind, OperationPlan, PendingCapture,
    PendingState, PublishedCheckpoint, Receipt, RecordedOperation, RecoveryTimings, RestoreReceipt,
    ResumeMode, ResumeToken, RollbackReceipt, RuntimeError, RuntimeRequest, SandboxHandle,
    SandboxId, SandboxState, StateTransition, StoreConsistent, SwapProofFailure, SwapProofSource,
    MAX_PARENT_CHAIN_DEPTH, RUNTIME_PROTOCOL_VERSION,
};
use serde_json::json;

use crate::common::{hash, json_fixture, read_fixture};

fn handle(generation: u64) -> SandboxHandle {
    SandboxHandle {
        sandbox_id: SandboxId::new("sb-1").unwrap(),
        generation,
    }
}

fn operation_id() -> OperationId {
    OperationId::new("op-1").unwrap()
}

fn operation_id_named(name: &str) -> OperationId {
    OperationId::new(name).unwrap()
}

fn request_with_id(op_id: &str, body: OperationBody) -> RuntimeRequest {
    RuntimeRequest {
        protocol_version: RUNTIME_PROTOCOL_VERSION,
        op_id: operation_id_named(op_id),
        sandbox: handle(1),
        body,
    }
}

fn request(body: OperationBody) -> RuntimeRequest {
    request_with_id("op-1", body)
}

fn checkpoint_ref(commit: u8, manifest: Option<u8>) -> CheckpointRef {
    CheckpointRef {
        commit: hash(commit),
        manifest: manifest.map(hash),
        generation: 1,
    }
}

fn artifact(operation_id: &str, manifest: u8, depth: u32) -> CapturedArtifactRef {
    CapturedArtifactRef {
        operation_id: OperationId::new(operation_id).unwrap(),
        manifest: hash(manifest),
        manifest_depth: depth,
    }
}

fn pending_capture(state: PendingState, captured: Option<CapturedArtifactRef>) -> PendingCapture {
    PendingCapture {
        operation_id: OperationId::new("op-7").unwrap(),
        state,
        dirty_fetch: FetchState::Issued,
        captured,
        dirty_parent: Some(hash(2)),
    }
}

fn live_config() -> agentvfs::sandbox_runtime::RuntimeConfigV1 {
    agentvfs::sandbox_runtime::parse_v1_config_str(&read_fixture("config_v1_live_deferred.json"))
        .unwrap()
}

fn context<'a>(
    state: SandboxState,
    capture_mode: CaptureMode,
    pending: Option<&'a PendingCapture>,
    committed: &'a [CheckpointRef],
) -> OperationContext<'a> {
    OperationContext {
        state,
        capture_mode,
        pending,
        committed_checkpoints: committed,
        recorded_operations: &[],
        busy: false,
    }
}

fn expect_error_result(result: Result<OperationPlan, RuntimeError>) -> RuntimeError {
    match result {
        Err(error) => error,
        Ok(other) => panic!("expected error, got {other:?}"),
    }
}

fn expect_apply(plan: OperationPlan) -> StateTransition {
    match plan {
        OperationPlan::Apply(transition) => transition,
        OperationPlan::Replay { receipt, .. } => {
            panic!("expected Apply, got replay receipt: {receipt:?}")
        }
    }
}

fn apply_ok(result: Result<OperationPlan, RuntimeError>) -> StateTransition {
    expect_apply(result.unwrap())
}

#[test]
fn lifecycle_transitions_match_state_machine() {
    let committed = [checkpoint_ref(1, Some(2))];
    let ctx = context(SandboxState::Created, CaptureMode::LiveDeferred, None, &[]);
    assert_eq!(
        apply_ok(plan_operation(
            &ctx,
            &request(OperationBody::Create {
                config: Box::new(live_config())
            })
        )),
        StateTransition {
            kind: OperationKind::Create,
            from: SandboxState::Created,
            to: SandboxState::Preparing,
            mutates: true,
        }
    );

    let ctx = context(
        SandboxState::Preparing,
        CaptureMode::LiveDeferred,
        None,
        &[],
    );
    assert_eq!(
        apply_ok(plan_operation(&ctx, &request(OperationBody::Start))).to,
        SandboxState::Running
    );

    let ctx = context(SandboxState::Running, CaptureMode::LiveDeferred, None, &[]);
    assert_eq!(
        apply_ok(plan_operation(&ctx, &request(OperationBody::Checkpoint))).to,
        SandboxState::Checkpointing
    );

    let pending = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&pending),
        &[],
    );
    let land = apply_ok(plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    ));
    assert_eq!(land.from, SandboxState::CapturedPending);
    assert_eq!(
        land.to,
        SandboxState::CapturedPending,
        "land is landed-unpublished and must not enter committed CapturedLanded"
    );
    assert!(land.mutates);

    let ctx = context(
        SandboxState::Running,
        CaptureMode::LiveDeferred,
        None,
        &committed,
    );
    assert_eq!(
        apply_ok(plan_operation(
            &ctx,
            &request(OperationBody::Rollback {
                target: checkpoint_ref(1, Some(2)),
                mode: ResumeMode::Inplace,
            })
        ))
        .to,
        SandboxState::Restoring
    );
    assert_eq!(
        apply_ok(plan_operation(
            &ctx,
            &request(OperationBody::Restore {
                target: checkpoint_ref(1, Some(2)),
            })
        ))
        .to,
        SandboxState::Restoring
    );

    let forked = apply_ok(plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(1, Some(2)),
            children: vec![handle(1)],
        }),
    ));
    assert_eq!(forked.to, SandboxState::Forking);
    assert_eq!(forked.kind, OperationKind::Fork);

    assert_eq!(
        apply_ok(plan_operation(&ctx, &request(OperationBody::Stop))).to,
        SandboxState::Stopping
    );

    let ctx = context(
        SandboxState::Checkpointing,
        CaptureMode::LiveDeferred,
        None,
        &[],
    );
    assert_eq!(
        apply_ok(plan_operation(&ctx, &request(OperationBody::Kill))).to,
        SandboxState::Stopping
    );

    let ctx = context(SandboxState::Failed, CaptureMode::LiveDeferred, None, &[]);
    assert_eq!(
        apply_ok(plan_operation(&ctx, &request(OperationBody::Recover))).to,
        SandboxState::Stopped
    );
}

#[test]
fn cross_state_operations_are_rejected() {
    let committed = [checkpoint_ref(1, Some(2))];
    let cases: Vec<(SandboxState, OperationBody, CaptureMode)> = vec![
        (
            SandboxState::Created,
            OperationBody::Checkpoint,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Start,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Rollback {
                target: checkpoint_ref(9, Some(9)),
                mode: ResumeMode::Inplace,
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Fork {
                parent: checkpoint_ref(9, Some(9)),
                children: vec![handle(1)],
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Preparing,
            OperationBody::Fork {
                parent: checkpoint_ref(1, Some(2)),
                children: vec![handle(1)],
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Preparing,
            OperationBody::Create {
                config: Box::new(live_config()),
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Recover,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Created,
            OperationBody::Restore {
                target: checkpoint_ref(1, Some(2)),
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Created,
            OperationBody::Stop,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Stopped,
            OperationBody::Kill,
            CaptureMode::LiveDeferred,
        ),
    ];
    for (state, body, mode) in cases {
        let kind = body.kind();
        let committed_refs: &[CheckpointRef] = if matches!(
            kind,
            OperationKind::Fork | OperationKind::Rollback | OperationKind::Restore
        ) {
            &committed
        } else {
            &[]
        };
        let ctx = context(state, mode, None, committed_refs);
        let error = plan_operation(&ctx, &request(body)).unwrap_err();
        match error {
            RuntimeError::InvalidState {
                state: error_state,
                operation,
                ..
            } => {
                assert_eq!(error_state, state);
                assert_eq!(operation, kind);
            }
            other => panic!("unexpected error for {kind:?} in {state:?}: {other:?}"),
        }
    }
}

#[test]
fn busy_returns_busy_and_status_is_read_only() {
    let mut ctx = context(SandboxState::Running, CaptureMode::LiveDeferred, None, &[]);
    ctx.busy = true;
    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Checkpoint)).unwrap_err(),
        RuntimeError::Busy {
            state: SandboxState::Running
        }
    );
    let status = apply_ok(plan_operation(&ctx, &request(OperationBody::Status)));
    assert_eq!(status.to, SandboxState::Running);
    assert!(!status.mutates);
}

#[test]
fn pending_capture_blocks_continue_and_allows_only_retry_or_stop_restore_new_root() {
    let committed = [checkpoint_ref(1, Some(2))];
    let captured = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::Running,
        CaptureMode::LiveDeferred,
        Some(&captured),
        &committed,
    );
    for body in [
        OperationBody::Checkpoint,
        OperationBody::Rollback {
            target: checkpoint_ref(1, Some(2)),
            mode: ResumeMode::Inplace,
        },
        OperationBody::Fork {
            parent: checkpoint_ref(1, Some(2)),
            children: vec![handle(1)],
        },
    ] {
        let error = plan_operation(&ctx, &request(body)).unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::InvalidState { ref reason, .. }
                if reason.contains("invalidate-and-continue is forbidden")
        ));
    }

    // Restore is the dirty-safety "stop and restore last published" action.
    assert_eq!(
        apply_ok(plan_operation(
            &ctx,
            &request(OperationBody::Restore {
                target: checkpoint_ref(1, Some(2)),
            })
        ))
        .to,
        SandboxState::Restoring
    );

    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&captured),
        &[],
    );
    let error = plan_operation(&ctx, &request(OperationBody::Stop)).unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let wrong = artifact("op-7", 4, 1);
    let error = plan_operation(
        &ctx,
        &request_with_id("op-7", OperationBody::Land { artifact: wrong }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));

    let invalidated = pending_capture(PendingState::Invalidated, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&invalidated),
        &[],
    );
    assert_eq!(
        apply_ok(plan_operation(&ctx, &request(OperationBody::Stop))).to,
        SandboxState::Stopping
    );
    let error = plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));

    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        None,
        &[],
    );
    let error = plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
}

#[test]
fn land_requires_matching_request_pending_and_artifact_operation_ids() {
    let pending = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&pending),
        &[],
    );

    let error = plan_operation(
        &ctx,
        &request_with_id(
            "op-1",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    )
    .unwrap_err();
    assert_eq!(
        error,
        RuntimeError::OperationIdMismatch {
            expected: operation_id_named("op-7"),
            actual: operation_id_named("op-1"),
        }
    );

    let error = plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-9", 3, 1),
            },
        ),
    )
    .unwrap_err();
    assert_eq!(
        error,
        RuntimeError::OperationIdMismatch {
            expected: operation_id_named("op-7"),
            actual: operation_id_named("op-9"),
        }
    );

    let transition = apply_ok(plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    ));
    assert_eq!(transition.to, SandboxState::CapturedPending);
}

#[test]
fn idempotent_mutating_replay_and_operation_id_conflicts() {
    let recorded_request = request_with_id("op-c", OperationBody::Checkpoint);
    let recorded_receipt = Receipt::Checkpoint(CheckpointReceipt {
        op_id: operation_id_named("op-c"),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        commit: None,
        tree_root: hash(10),
        manifest: Some(hash(3)),
        manifest_depth: Some(0),
        runtime_snapshot_ref: None,
        runtime_compat: None,
        watermark: CheckpointWatermark::Captured,
        timings: CheckpointTimings::default(),
        lineage_advanced: false,
    });
    let recorded = vec![RecordedOperation {
        request: recorded_request.clone(),
        receipt: recorded_receipt.clone(),
    }];
    let mut ctx = OperationContext {
        state: SandboxState::Stopped,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &[],
        recorded_operations: &recorded,
        busy: true,
    };
    let replay = match plan_operation(&ctx, &recorded_request).unwrap() {
        OperationPlan::Replay { op_id, receipt } => (op_id, *receipt),
        other => panic!("expected replay, got {other:?}"),
    };
    assert_eq!(replay.0, operation_id_named("op-c"));
    assert_eq!(replay.1, recorded_receipt);

    // Same operation id with a different body is a structured conflict.
    let conflict = plan_operation(&ctx, &request_with_id("op-c", OperationBody::Stop)).unwrap_err();
    assert!(matches!(
        conflict,
        RuntimeError::OperationIdConflict { ref op_id, .. } if op_id == &operation_id_named("op-c")
    ));

    // Same operation id and body but a different sandbox handle is also a conflict.
    let mut changed_sandbox = recorded_request.clone();
    changed_sandbox.sandbox = handle(2);
    let conflict = plan_operation(&ctx, &changed_sandbox).unwrap_err();
    assert!(matches!(conflict, RuntimeError::OperationIdConflict { .. }));

    // Same body with a fresh operation id applies normally.
    ctx.state = SandboxState::Running;
    ctx.busy = false;
    let transition = apply_ok(plan_operation(
        &ctx,
        &request_with_id("op-d", OperationBody::Checkpoint),
    ));
    assert_eq!(transition.to, SandboxState::Checkpointing);
}

#[test]
fn fs_only_rejects_fork_restore_restore_mode_rollback_and_memory_land() {
    let committed = [checkpoint_ref(1, None)];
    let ctx = context(SandboxState::Running, CaptureMode::FsOnly, None, &committed);
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(1, None),
            children: vec![handle(1)],
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::NotImplemented { .. }));

    let error = plan_operation(
        &ctx,
        &request(OperationBody::Restore {
            target: checkpoint_ref(1, None),
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::NotImplemented { .. }));

    let error = plan_operation(
        &ctx,
        &request(OperationBody::Rollback {
            target: checkpoint_ref(1, None),
            mode: ResumeMode::Restore,
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::NotImplemented { .. }));

    assert_eq!(
        apply_ok(plan_operation(
            &ctx,
            &request(OperationBody::Rollback {
                target: checkpoint_ref(1, None),
                mode: ResumeMode::Inplace,
            })
        ))
        .to,
        SandboxState::Restoring
    );

    let pending = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::FsOnly,
        Some(&pending),
        &[],
    );
    let error = plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        RuntimeError::NotImplemented { ref feature, .. } if feature.contains("memory land in fs_only")
    ));
}

#[test]
fn live_fork_and_restore_require_landed_committed_checkpoint() {
    let committed = [checkpoint_ref(1, Some(2)), checkpoint_ref(3, None)];
    let ctx = context(
        SandboxState::Running,
        CaptureMode::LiveDeferred,
        None,
        &committed,
    );
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(3, None),
            children: vec![handle(1)],
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Restore {
            target: checkpoint_ref(3, None),
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Rollback {
            target: checkpoint_ref(3, None),
            mode: ResumeMode::Restore,
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(9, Some(9)),
            children: vec![handle(1)],
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
}

#[test]
fn request_validation_rejects_malformed_requests() {
    let ctx = context(SandboxState::Running, CaptureMode::LiveDeferred, None, &[]);
    let mut req = request(OperationBody::Checkpoint);
    req.protocol_version = 0;
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let mut req = request(OperationBody::Checkpoint);
    req.sandbox = handle(0);
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let deep = artifact("op-7", 3, MAX_PARENT_CHAIN_DEPTH + 1);
    let req = request(OperationBody::Land { artifact: deep });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let req = request(OperationBody::Rollback {
        target: CheckpointRef {
            commit: hash(0),
            manifest: Some(hash(2)),
            generation: 1,
        },
        mode: ResumeMode::Inplace,
    });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let req = request(OperationBody::Fork {
        parent: checkpoint_ref(1, Some(2)),
        children: Vec::new(),
    });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let mut bad = live_config();
    bad.mem.root_guard = None;
    let req = request(OperationBody::Create {
        config: Box::new(bad),
    });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));
}

#[test]
fn checkpoint_land_rollback_restore_and_fork_receipts_validate() {
    let compat = RuntimeCompat::new("firecracker", "1.14.0", 1 << 30, 2, "machine");
    let pending_receipt = CheckpointReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        commit: None,
        tree_root: hash(10),
        manifest: Some(hash(3)),
        manifest_depth: Some(0),
        runtime_snapshot_ref: None,
        runtime_compat: None,
        watermark: CheckpointWatermark::Captured,
        timings: CheckpointTimings::default(),
        lineage_advanced: false,
    };
    pending_receipt.validate(CaptureMode::LiveDeferred).unwrap();

    let published = CheckpointReceipt {
        commit: Some(hash(4)),
        state: SandboxState::CapturedLanded,
        manifest_depth: Some(1),
        runtime_snapshot_ref: Some(hash(3)),
        runtime_compat: Some(compat.clone()),
        watermark: CheckpointWatermark::Published,
        lineage_advanced: true,
        ..pending_receipt.clone()
    };
    published.validate(CaptureMode::LiveDeferred).unwrap();

    let mut bad = published.clone();
    bad.runtime_snapshot_ref = Some(hash(9));
    assert!(bad.validate(CaptureMode::LiveDeferred).is_err());

    let mut bad = published.clone();
    bad.lineage_advanced = true;
    bad.commit = None;
    bad.watermark = CheckpointWatermark::Captured;
    assert!(bad.validate(CaptureMode::LiveDeferred).is_err());

    let fs_only = CheckpointReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        commit: Some(hash(4)),
        tree_root: hash(10),
        manifest: None,
        manifest_depth: None,
        runtime_snapshot_ref: None,
        runtime_compat: None,
        watermark: CheckpointWatermark::Published,
        timings: CheckpointTimings::default(),
        lineage_advanced: true,
    };
    fs_only.validate(CaptureMode::FsOnly).unwrap();
    let mut bad = fs_only.clone();
    bad.manifest = Some(hash(3));
    assert!(bad.validate(CaptureMode::FsOnly).is_err());

    let land = LandReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        captured_manifest: hash(3),
        landed_manifest: hash(3),
        manifest_depth: 1,
        watermark: CheckpointWatermark::Landed,
    };
    land.validate().unwrap();
    let mut bad = land;
    bad.landed_manifest = hash(9);
    assert!(bad.validate().is_err());

    let token = ResumeToken::new("resume-1").unwrap();
    let rollback = RollbackReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        target_commit: hash(4),
        target_manifest: Some(hash(3)),
        mode: ResumeMode::Inplace,
        generation: 1,
        resume_token: token.clone(),
        timings: RecoveryTimings::default(),
    };
    rollback.validate().unwrap();

    let restore = RestoreReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        target_commit: hash(4),
        target_manifest: Some(hash(3)),
        mode: ResumeMode::Restore,
        generation: 2,
        resume_token: token,
        timings: RecoveryTimings::default(),
    };
    restore.validate().unwrap();
    let mut bad = restore;
    bad.mode = ResumeMode::Inplace;
    assert!(bad.validate().is_err());
    bad.mode = ResumeMode::Restore;
    bad.target_manifest = None;
    assert!(bad.validate().is_err());

    let fork = ForkReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        parent_checkpoint: checkpoint_ref(1, Some(2)),
        children: vec![
            ChildForkResult {
                handle: handle(1),
                outcome: ChildForkOutcome::Loaded {
                    resume_token: ResumeToken::new("child-1").unwrap(),
                },
                load_us: 100,
                timings: agentvfs::sandbox_runtime::ForkChildTimings::default(),
            },
            ChildForkResult {
                handle: handle(2),
                outcome: ChildForkOutcome::Failed {
                    error: Box::new(RuntimeError::ChildExited {
                        child: 2,
                        status: 137,
                    }),
                },
                load_us: 0,
                timings: agentvfs::sandbox_runtime::ForkChildTimings::default(),
            },
        ],
        family_serve: Some(FamilyServeIdentity {
            serve_id: "serve-1".into(),
            manifest: hash(2),
        }),
        timings_us: 500,
        timings: agentvfs::sandbox_runtime::ForkTimings::default(),
    };
    fork.validate().unwrap();
    let mut bad = fork;
    bad.children.clear();
    assert!(bad.validate().is_err());
}

#[test]
fn land_only_receipt_cannot_occupy_committed_state() {
    let landed_pending_receipt = CheckpointReceipt {
        op_id: operation_id_named("op-7"),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        commit: None,
        tree_root: hash(10),
        manifest: Some(hash(3)),
        manifest_depth: Some(0),
        runtime_snapshot_ref: None,
        runtime_compat: None,
        watermark: CheckpointWatermark::Landed,
        timings: CheckpointTimings::default(),
        lineage_advanced: false,
    };
    landed_pending_receipt
        .validate(CaptureMode::LiveDeferred)
        .unwrap();

    let mut committed_without_publish = landed_pending_receipt.clone();
    committed_without_publish.state = SandboxState::CapturedLanded;
    assert!(committed_without_publish
        .validate(CaptureMode::LiveDeferred)
        .is_err());

    let land = LandReceipt {
        op_id: operation_id_named("op-7"),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        captured_manifest: hash(3),
        landed_manifest: hash(3),
        manifest_depth: 1,
        watermark: CheckpointWatermark::Landed,
    };
    land.validate().unwrap();
    let mut committed = land;
    committed.state = SandboxState::CapturedLanded;
    assert!(committed.validate().is_err());
}

#[test]
fn landed_unpublished_stays_pending_until_cas_publish_commits() {
    let captured = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&captured),
        &[],
    );
    let land = apply_ok(plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    ));
    assert_eq!(land.to, SandboxState::CapturedPending);

    let landed = pending_capture(PendingState::Landed, Some(artifact("op-7", 3, 1)));
    let compat = RuntimeCompat::new("firecracker", "1.14.0", 1 << 30, 2, "machine");
    let published = PublishedCheckpoint {
        commit: hash(4),
        tree: hash(10),
        manifest: Some(hash(3)),
        manifest_depth: Some(1),
        runtime_snapshot_ref: Some(hash(3)),
        runtime_compat: Some(compat),
    };
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&landed),
        &[],
    );
    let publish = complete_publish(&ctx, &landed, &published).unwrap();
    assert_eq!(publish.from, SandboxState::CapturedPending);
    assert_eq!(publish.to, SandboxState::CapturedLanded);
    assert!(publish.mutates);

    // Publish cannot skip land, mismatch the captured manifest/depth, or omit compat.
    let not_landed = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    assert!(complete_publish(&ctx, &not_landed, &published).is_err());

    let mut wrong_manifest = published.clone();
    wrong_manifest.manifest = Some(hash(9));
    wrong_manifest.runtime_snapshot_ref = Some(hash(9));
    assert!(matches!(
        complete_publish(&ctx, &landed, &wrong_manifest).unwrap_err(),
        RuntimeError::PublishConflict { .. }
    ));

    let mut wrong_depth = published.clone();
    wrong_depth.manifest_depth = Some(2);
    assert!(matches!(
        complete_publish(&ctx, &landed, &wrong_depth).unwrap_err(),
        RuntimeError::InvalidState { .. }
    ));

    let mut no_compat = published.clone();
    no_compat.runtime_compat = None;
    assert!(matches!(
        complete_publish(&ctx, &landed, &no_compat).unwrap_err(),
        RuntimeError::InvalidState { .. }
    ));

    let ctx_fs_only = context(
        SandboxState::CapturedPending,
        CaptureMode::FsOnly,
        Some(&landed),
        &[],
    );
    assert!(matches!(
        complete_publish(&ctx_fs_only, &landed, &published).unwrap_err(),
        RuntimeError::NotImplemented { .. }
    ));
}

#[test]
fn cleanup_depends_on_fetch_state_and_retained_artifact() {
    let fixture = json_fixture("cleanup_matrix.json");
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let error: RuntimeError = serde_json::from_value(case["error"].clone()).unwrap();
        let context: CleanupContext = serde_json::from_value(case["context"].clone()).unwrap();
        let policy = error.cleanup(&context);
        assert_eq!(
            serde_json::to_value(policy).unwrap(),
            case["expect"],
            "cleanup matrix case {}",
            case["name"]
        );
        assert!(!error.committed());
        assert!(!error.lineage_advanced());
    }
}

#[test]
fn structured_errors_never_report_commitment_and_define_cleanup() {
    let pre = CleanupContext::pre_fetch();
    let post_retained = CleanupContext::post_fetch(true);
    let cases: Vec<(RuntimeError, &str, CleanupContext, CleanupPolicy)> = vec![
        (
            RuntimeError::Busy {
                state: SandboxState::Running,
            },
            "busy",
            pre,
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::InvalidState {
                state: SandboxState::Running,
                operation: OperationKind::Checkpoint,
                reason: "x".into(),
            },
            "invalid_state",
            pre,
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::WriterLeaseHeld {
                detail: "held".into(),
            },
            "writer_lease_held",
            pre,
            CleanupPolicy::ConfirmLeaseRelease,
        ),
        (
            RuntimeError::GuestQuiesceFailed {
                detail: "quiesce".into(),
            },
            "guest_quiesce_failed",
            pre,
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::DirtyTrackingUnavailable {
                detail: "dirty".into(),
            },
            "dirty_tracking_unavailable",
            pre,
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::PrefaultUnsafe {
                detail: "prefault".into(),
            },
            "prefault_unsafe",
            pre,
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::SwapProofUnavailable {
                phase: agentvfs::sandbox_runtime::RootProofPhase::PreCapture,
                failure: SwapProofFailure::MissingProof {
                    phase: agentvfs::sandbox_runtime::RootProofPhase::PreCapture,
                },
            },
            "swap_proof_unavailable",
            pre,
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::SwapProofUnavailable {
                phase: agentvfs::sandbox_runtime::RootProofPhase::PostCapture,
                failure: SwapProofFailure::NotClean {
                    source: SwapProofSource::GlobalMeminfo,
                    used_kib: 1,
                },
            },
            "swap_proof_unavailable",
            pre,
            CleanupPolicy::DiscardRootCaptureResumeFence,
        ),
        (
            RuntimeError::PostFetchUncertain {
                detail: "uncertain".into(),
            },
            "post_fetch_uncertain",
            post_retained,
            CleanupPolicy::RetainPendingSameArtifactOrStopRestore,
        ),
        (
            RuntimeError::LandFailed {
                store_consistent: StoreConsistent,
            },
            "land_failed",
            post_retained,
            CleanupPolicy::RetainPendingSameArtifactOrStopRestore,
        ),
        (
            RuntimeError::PublishConflict {
                expected_old: None,
                current: Some(hash(1)),
            },
            "publish_conflict",
            post_retained,
            CleanupPolicy::RetainPendingSameArtifactOrStopRestore,
        ),
        (
            RuntimeError::UffdRegistrationFailed {
                detail: "uffd".into(),
            },
            "uffd_registration_failed",
            pre,
            CleanupPolicy::AbortRestoreKeepPublished,
        ),
        (
            RuntimeError::ChildExited {
                child: 1,
                status: 137,
            },
            "child_exited",
            pre,
            CleanupPolicy::IsolateAndReapChild,
        ),
        (
            RuntimeError::Timeout {
                phase: "ready".into(),
                timeout_ms: 1000,
            },
            "timeout",
            pre,
            CleanupPolicy::FenceAndReport,
        ),
        (
            RuntimeError::NotImplemented {
                feature: "fork".into(),
            },
            "not_implemented",
            pre,
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::InvalidRequest { reason: "x".into() },
            "invalid_request",
            pre,
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::OperationIdConflict {
                op_id: operation_id(),
                reason: "x".into(),
            },
            "operation_id_conflict",
            pre,
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::OperationIdMismatch {
                expected: operation_id(),
                actual: operation_id_named("op-2"),
            },
            "operation_id_mismatch",
            pre,
            CleanupPolicy::NoStateChange,
        ),
    ];
    for (error, kind, context, cleanup) in cases {
        assert!(!error.committed());
        assert!(!error.lineage_advanced());
        assert_eq!(error.cleanup(&context), cleanup);
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["kind"], json!(kind));
        assert!(value.get("lineage_advanced").is_none());
    }
}

#[test]
fn recorded_pending_checkpoint_allows_same_id_land_and_publish() {
    let compat = RuntimeCompat::new("firecracker", "1.14.0", 1 << 30, 2, "machine");
    let checkpoint_request = request_with_id("op-7", OperationBody::Checkpoint);
    let checkpoint_receipt = CheckpointReceipt {
        op_id: operation_id_named("op-7"),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        commit: None,
        tree_root: hash(10),
        manifest: Some(hash(3)),
        manifest_depth: Some(1),
        runtime_snapshot_ref: None,
        runtime_compat: None,
        watermark: CheckpointWatermark::Captured,
        timings: CheckpointTimings::default(),
        lineage_advanced: false,
    };
    checkpoint_receipt
        .validate(CaptureMode::LiveDeferred)
        .unwrap();
    let recorded_checkpoint = RecordedOperation {
        request: checkpoint_request.clone(),
        receipt: Receipt::Checkpoint(checkpoint_receipt.clone()),
    };

    // Start exactly from the recorded pending Checkpoint state.
    let pending = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let land_request = request_with_id(
        "op-7",
        OperationBody::Land {
            artifact: artifact("op-7", 3, 1),
        },
    );
    let recorded_checkpoint_history = [recorded_checkpoint.clone()];
    let ctx_land = OperationContext {
        state: SandboxState::CapturedPending,
        capture_mode: CaptureMode::LiveDeferred,
        pending: Some(&pending),
        committed_checkpoints: &[],
        recorded_operations: &recorded_checkpoint_history,
        busy: false,
    };
    let land = apply_ok(plan_operation(&ctx_land, &land_request));
    assert_eq!(land.from, SandboxState::CapturedPending);
    assert_eq!(land.to, SandboxState::CapturedPending);
    assert!(land.mutates);

    // Publish the landed artifact directly with the recorded pending Checkpoint.
    let landed_pending = pending_capture(PendingState::Landed, Some(artifact("op-7", 3, 1)));
    let published = PublishedCheckpoint {
        commit: hash(4),
        tree: hash(10),
        manifest: Some(hash(3)),
        manifest_depth: Some(1),
        runtime_snapshot_ref: Some(hash(3)),
        runtime_compat: Some(compat),
    };
    let ctx_publish_checkpoint_only = OperationContext {
        state: SandboxState::CapturedPending,
        capture_mode: CaptureMode::LiveDeferred,
        pending: Some(&landed_pending),
        committed_checkpoints: &[],
        recorded_operations: &recorded_checkpoint_history,
        busy: false,
    };
    let publish =
        complete_publish(&ctx_publish_checkpoint_only, &landed_pending, &published).unwrap();
    assert_eq!(publish.from, SandboxState::CapturedPending);
    assert_eq!(publish.to, SandboxState::CapturedLanded);

    // Multi-stage history: pending Checkpoint + same-id Land receipt.
    let land_receipt = LandReceipt {
        op_id: operation_id_named("op-7"),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        captured_manifest: hash(3),
        landed_manifest: hash(3),
        manifest_depth: 1,
        watermark: CheckpointWatermark::Landed,
    };
    land_receipt.validate().unwrap();
    let recorded_land = RecordedOperation {
        request: land_request.clone(),
        receipt: Receipt::Land(land_receipt.clone()),
    };
    let recorded_history = [recorded_checkpoint.clone(), recorded_land.clone()];
    let ctx_publish = OperationContext {
        state: SandboxState::CapturedPending,
        capture_mode: CaptureMode::LiveDeferred,
        pending: Some(&landed_pending),
        committed_checkpoints: &[],
        recorded_operations: &recorded_history,
        busy: false,
    };
    assert_eq!(
        complete_publish(&ctx_publish, &landed_pending, &published)
            .unwrap()
            .to,
        SandboxState::CapturedLanded
    );

    // Identical full-request retries still replay their recorded stage receipts.
    let ctx_replay = OperationContext {
        state: SandboxState::Stopped,
        capture_mode: CaptureMode::LiveDeferred,
        pending: Some(&landed_pending),
        committed_checkpoints: &[],
        recorded_operations: &recorded_history,
        busy: true,
    };
    match plan_operation(&ctx_replay, &checkpoint_request).unwrap() {
        OperationPlan::Replay { receipt, .. } => {
            assert_eq!(*receipt, Receipt::Checkpoint(checkpoint_receipt));
        }
        other => panic!("expected Checkpoint replay, got {other:?}"),
    }
    match plan_operation(&ctx_replay, &land_request).unwrap() {
        OperationPlan::Replay { receipt, .. } => {
            assert_eq!(*receipt, Receipt::Land(land_receipt));
        }
        other => panic!("expected Land replay, got {other:?}"),
    }

    // Unrelated same-id bodies/sandboxes/artifacts remain conflicts.
    let error =
        plan_operation(&ctx_land, &request_with_id("op-7", OperationBody::Stop)).unwrap_err();
    assert!(matches!(error, RuntimeError::OperationIdConflict { .. }));

    let mut changed_sandbox = land_request.clone();
    changed_sandbox.sandbox = handle(2);
    let error = plan_operation(&ctx_land, &changed_sandbox).unwrap_err();
    assert!(matches!(error, RuntimeError::OperationIdConflict { .. }));

    let pending_other_manifest =
        pending_capture(PendingState::Captured, Some(artifact("op-7", 4, 1)));
    let ctx_other_manifest = OperationContext {
        state: SandboxState::CapturedPending,
        capture_mode: CaptureMode::LiveDeferred,
        pending: Some(&pending_other_manifest),
        committed_checkpoints: &[],
        recorded_operations: &recorded_checkpoint_history,
        busy: false,
    };
    let error = plan_operation(
        &ctx_other_manifest,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 4, 1),
            },
        ),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::OperationIdConflict { .. }));

    let error = plan_operation(
        &ctx_land,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-9", 3, 1),
            },
        ),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::OperationIdConflict { .. }));

    // op-1 still cannot land the op-7 pending artifact.
    let error = plan_operation(
        &ctx_land,
        &request_with_id(
            "op-1",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::OperationIdMismatch { .. }));

    // Publish rejects unrelated same-id operation history.
    let conflicting_history = [
        recorded_checkpoint,
        RecordedOperation {
            request: request_with_id("op-7", OperationBody::Stop),
            receipt: Receipt::Lifecycle(agentvfs::sandbox_runtime::LifecycleReceipt {
                op_id: operation_id_named("op-7"),
                sandbox: handle(1),
                operation: OperationKind::Stop,
                state: SandboxState::Stopped,
                timings: agentvfs::sandbox_runtime::LifecycleTimings::default(),
            }),
        },
    ];
    let ctx_publish_conflict = OperationContext {
        state: SandboxState::CapturedPending,
        capture_mode: CaptureMode::LiveDeferred,
        pending: Some(&landed_pending),
        committed_checkpoints: &[],
        recorded_operations: &conflicting_history,
        busy: false,
    };
    let error = complete_publish(&ctx_publish_conflict, &landed_pending, &published).unwrap_err();
    assert!(matches!(error, RuntimeError::OperationIdConflict { .. }));
}

#[test]
fn runtime_response_contains_receipt_or_structured_error() {
    let lifecycle = Receipt::Lifecycle(agentvfs::sandbox_runtime::LifecycleReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        operation: OperationKind::Start,
        state: SandboxState::Running,
        timings: agentvfs::sandbox_runtime::LifecycleTimings::default(),
    });
    let ok = agentvfs::sandbox_runtime::RuntimeResponse::Ok {
        op_id: operation_id(),
        receipt: Box::new(lifecycle),
    };
    let ok_value = serde_json::to_value(&ok).unwrap();
    assert_eq!(ok_value["status"], json!("ok"));
    let error = agentvfs::sandbox_runtime::RuntimeResponse::Error {
        op_id: operation_id(),
        error: RuntimeError::Busy {
            state: SandboxState::Running,
        },
    };
    let error_value = serde_json::to_value(&error).unwrap();
    assert_eq!(error_value["status"], json!("error"));
    assert_eq!(error_value["error"]["kind"], json!("busy"));
}

#[test]
fn force_land_planning_and_pending_record_validation() {
    use agentvfs::sandbox_runtime::{PendingCheckpointRecord, PendingManifestShape, PendingState};
    let pending = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&pending),
        &[],
    );
    let transition = apply_ok(plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::ForceLand {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    ));
    assert_eq!(transition.kind, OperationKind::Land);
    assert_eq!(transition.from, SandboxState::CapturedPending);
    assert_eq!(transition.to, SandboxState::CapturedPending);

    let wrong = expect_error_result(plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::ForceLand {
                artifact: artifact("op-7", 4, 1),
            },
        ),
    ));
    assert!(matches!(wrong, RuntimeError::InvalidState { .. }));

    let fs_ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::FsOnly,
        Some(&pending),
        &[],
    );
    let fs_err = expect_error_result(plan_operation(
        &fs_ctx,
        &request_with_id(
            "op-7",
            OperationBody::ForceLand {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    ));
    assert!(matches!(fs_err, RuntimeError::NotImplemented { .. }));

    // PendingCheckpointRecord validates dense/sparse shapes and roundtrips.
    let record = PendingCheckpointRecord {
        operation_id: OperationId::new("op-7").unwrap(),
        is_root: true,
        tree: hash(10),
        expected_old: Some(hash(1)),
        manifest: hash(3),
        manifest_depth: 0,
        shape: PendingManifestShape::RootDense,
        mem_size: 4096,
        tail_hash: hash(9),
        vmstate: std::path::PathBuf::from("/mnt/disk/vmstate.bin"),
        store: std::path::PathBuf::from("/mnt/disk/store"),
        dirty_parent: None,
        dirty_fetch: FetchState::Issued,
        state: PendingState::Captured,
        vm_paused: true,
        resumed_at_ns: None,
        blocked_subsequent_boundaries: false,
        capture_retained: true,
        quiesce: None,
        vm_resumed: false,
        guest_released: false,
        detail: None,
    };
    record.validate().unwrap();
    let value = serde_json::to_value(&record).unwrap();
    let decoded: PendingCheckpointRecord = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, record);
    assert_eq!(
        decoded.to_pending_capture().captured.unwrap().manifest,
        hash(3)
    );
    let mut bad = record.clone();
    bad.manifest_depth = 1;
    assert!(bad.validate().is_err());
}

#[test]
fn land_from_stopped_with_retryable_pending_keeps_stopped() {
    let pending = pending_capture(PendingState::Uncertain, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::Stopped,
        CaptureMode::LiveDeferred,
        Some(&pending),
        &[],
    );
    let transition = apply_ok(plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    ));
    assert_eq!(transition.from, SandboxState::Stopped);
    assert_eq!(transition.to, SandboxState::Stopped);
    assert!(transition.mutates);

    let lost = pending_capture(PendingState::Lost, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::Stopped,
        CaptureMode::LiveDeferred,
        Some(&lost),
        &[],
    );
    let error = expect_error_result(plan_operation(
        &ctx,
        &request_with_id(
            "op-7",
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
        ),
    ));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
}

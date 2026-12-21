use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agentvfs::sandbox_runtime::sandbox_runtime_service::{RuntimeService, RuntimeServiceConfig};
use agentvfs::sandbox_runtime::{
    CheckpointRef, ChildForkOutcome, FirecrackerSettings, ForkChildTimings, ForkReceipt,
    ForkServeMode, ForkTimings, OperationBody, PendingState, Receipt, ResumeToken, RuntimeConfigV1,
    RuntimeError, SandboxState,
};
use serde_json::{json, Value};

use crate::common::{
    create_request, expect_checkpoint, expect_error, expect_lifecycle, expect_ok, expect_recovery,
    expect_status, find_single_process_state_file, handle, live_deferred_config, request,
    serial_guard, CallKind, LiveInjection, TestBackend, TestDir,
};

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> RuntimeService {
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: dir.join("state"),
        backend,
    })
    .expect("open runtime service")
}

fn live_parent_config(dir: &TestDir) -> RuntimeConfigV1 {
    let mut config = live_deferred_config(dir);
    config.firecracker = Some(FirecrackerSettings {
        binary: dir.join("fc-bin"),
        kernel_image: dir.join("vmlinux"),
        initrd: None,
        vcpu_count: 1,
        mem_size_mib: 512,
        boot_args: None,
    });
    config.validate().expect("live parent config validates");
    config
}

fn child_config(parent: &RuntimeConfigV1, base: &Path, index: u32) -> RuntimeConfigV1 {
    let mut config = parent.clone();
    config.sandbox_dir = base.join(format!("c{index}-sb"));
    config.socket_dir = base.join(format!("c{index}-s"));
    config.store = base.join(format!("c{index}-store"));
    config.parent_store = Some(parent.store.clone());
    config.branch = parent.branch.clone();
    config.nydusd.cache_dir = Some(base.join(format!("c{index}-cache")));
    config.validate().expect("child config validates");
    config
}

fn checkpoint_ref(commit: agentvfs::hash::Hash, manifest: agentvfs::hash::Hash) -> CheckpointRef {
    CheckpointRef {
        commit,
        manifest: Some(manifest),
        generation: 1,
    }
}

fn expect_fork(receipt: Receipt) -> ForkReceipt {
    match receipt {
        Receipt::Fork(receipt) => receipt,
        other => panic!("expected fork receipt, got {other:?}"),
    }
}

#[test]
fn fork_refuses_pending_fs_only_boundary_and_invalid_children() {
    let _guard = serial_guard();
    let dir = TestDir::new("fork-refuse");
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());

    // fs_only is never forkable.
    let fs_config = crate::common::fs_only_config(&dir);
    let fs_sb = handle("sb-fs-fork", 1);
    expect_ok(service.handle_request(create_request("fs-create", &fs_sb, &fs_config)));
    expect_ok(service.handle_request(request("fs-start", &fs_sb, OperationBody::Start)));
    let fs_ckpt = expect_checkpoint(expect_ok(service.handle_request(request(
        "fs-ckpt",
        &fs_sb,
        OperationBody::Checkpoint,
    ))));
    let fs_target = CheckpointRef {
        commit: fs_ckpt.commit.unwrap(),
        manifest: None,
        generation: 1,
    };
    let error = expect_error(service.handle_request(request(
        "fs-fork",
        &fs_sb,
        OperationBody::Fork {
            parent: fs_target,
            children: vec![handle("fs-child", 1)],
        },
    )));
    assert!(
        matches!(error, RuntimeError::NotImplemented { ref feature } if feature.contains("fork in fs_only")),
        "{error:?}"
    );

    // Live parent with root and Diff checkpoints.
    let live = live_parent_config(&dir);
    let parent = handle("sb-fork-parent", 1);
    expect_ok(service.handle_request(create_request("p-create", &parent, &live)));
    expect_ok(service.handle_request(request("p-start", &parent, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "p-root",
        &parent,
        OperationBody::Checkpoint,
    ))));
    let root_target = checkpoint_ref(root.commit.unwrap(), root.manifest.unwrap());
    let diff = expect_checkpoint(expect_ok(service.handle_request(request(
        "p-diff",
        &parent,
        OperationBody::Checkpoint,
    ))));
    let diff_target = checkpoint_ref(diff.commit.unwrap(), diff.manifest.unwrap());

    // Unknown child, missing Created config, and a prepared child with wrong
    // parent_store/store are rejected without touching the backend.
    let unknown = expect_error(service.handle_request(request(
        "p-fork-unknown",
        &parent,
        OperationBody::Fork {
            parent: diff_target.clone(),
            children: vec![handle("never-created", 1)],
        },
    )));
    assert!(
        matches!(unknown, RuntimeError::InvalidState { .. }),
        "{unknown:?}"
    );

    let child = handle("sb-fork-child", 1);
    let wrong_config = {
        let mut config = child_config(&live, dir.path(), 9);
        config.parent_store = None;
        config
    };
    expect_ok(service.handle_request(create_request("c-wrong", &child, &wrong_config)));
    let wrong_parent = expect_error(service.handle_request(request(
        "p-fork-wrong-parent",
        &parent,
        OperationBody::Fork {
            parent: diff_target.clone(),
            children: vec![child.clone()],
        },
    )));
    assert!(
        matches!(wrong_parent, RuntimeError::InvalidRequest { ref reason } if reason.contains("parent_store")),
        "{wrong_parent:?}"
    );

    let child2 = handle("sb-fork-child2", 1);
    let mut same_store = child_config(&live, dir.path(), 10);
    same_store.store = live.store.clone();
    // Bypass parse validation by mutating after parse to exercise the fork
    // boundary (store duplication is rejected at fork).
    expect_ok(service.handle_request(create_request("c-same", &child2, &same_store)));
    let dup_error = expect_error(service.handle_request(request(
        "p-fork-same-store",
        &parent,
        OperationBody::Fork {
            parent: diff_target.clone(),
            children: vec![child2, handle("sb-fork-child2", 1)],
        },
    )));
    assert!(
        matches!(dup_error, RuntimeError::InvalidRequest { .. }),
        "{dup_error:?}"
    );

    // A Running child is not a pre-created Preparing child.
    let started_child = handle("sb-started-child", 1);
    let started_config = child_config(&live, dir.path(), 11);
    expect_ok(service.handle_request(create_request("c-started", &started_child, &started_config)));
    expect_ok(service.handle_request(request(
        "c-started-start",
        &started_child,
        OperationBody::Start,
    )));
    let not_preparing = expect_error(service.handle_request(request(
        "p-fork-running-child",
        &parent,
        OperationBody::Fork {
            parent: diff_target.clone(),
            children: vec![started_child],
        },
    )));
    assert!(
        matches!(not_preparing, RuntimeError::InvalidState { ref state, .. } if *state == SandboxState::Running),
        "{not_preparing:?}"
    );

    // Pending/uncertain capture refuses fork.
    backend.inject_live(LiveInjection::PostFetchPending { blocked: false });
    let pending_error = expect_error(service.handle_request(request(
        "p-ckpt-pending",
        &parent,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(
        pending_error,
        RuntimeError::PostFetchUncertain { .. }
    ));
    let pending_status = expect_status(expect_ok(service.handle_request(request(
        "p-status-pending",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(pending_status.state, SandboxState::CapturedPending);
    assert_eq!(
        pending_status.pending.as_ref().unwrap().state,
        PendingState::Captured
    );
    let good_child = handle("sb-good-child", 1);
    let good_config = child_config(&live, dir.path(), 12);
    expect_ok(service.handle_request(create_request("c-good", &good_child, &good_config)));
    let pending_fork = expect_error(service.handle_request(request(
        "p-fork-pending",
        &parent,
        OperationBody::Fork {
            parent: diff_target.clone(),
            children: vec![good_child.clone()],
        },
    )));
    assert!(
        matches!(pending_fork, RuntimeError::InvalidState { ref reason, .. } if reason.contains("CapturedPending")),
        "{pending_fork:?}"
    );
    // Resolve the pending capture by retrying the same artifact.
    let artifact = pending_status
        .pending
        .as_ref()
        .unwrap()
        .captured
        .clone()
        .unwrap();
    let landed = expect_checkpoint(expect_ok(service.handle_request(request(
        "p-ckpt-pending",
        &parent,
        OperationBody::Land { artifact },
    ))));
    assert_eq!(
        landed.watermark,
        agentvfs::sandbox_runtime::CheckpointWatermark::Published
    );
    let landed_target = checkpoint_ref(landed.commit.unwrap(), landed.manifest.unwrap());

    // A retained-capture dirty-failure blocks subsequent fork boundaries
    // even after the same artifact is landed and published.
    backend.inject_live(LiveInjection::PostFetchPending { blocked: true });
    let blocked_error = expect_error(service.handle_request(request(
        "p-ckpt-blocked",
        &parent,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(
        blocked_error,
        RuntimeError::PostFetchUncertain { .. }
    ));
    let blocked_artifact = expect_status(expect_ok(service.handle_request(request(
        "p-status-blocked",
        &parent,
        OperationBody::Status,
    ))))
    .pending
    .unwrap()
    .captured
    .unwrap();
    let blocked_landed = expect_checkpoint(expect_ok(service.handle_request(request(
        "p-ckpt-blocked",
        &parent,
        OperationBody::Land {
            artifact: blocked_artifact,
        },
    ))));
    assert_eq!(blocked_landed.state, SandboxState::CapturedLanded);
    let blocked_target = checkpoint_ref(
        blocked_landed.commit.unwrap(),
        blocked_landed.manifest.unwrap(),
    );
    let fork_blocked = expect_error(service.handle_request(request(
        "p-fork-blocked",
        &parent,
        OperationBody::Fork {
            parent: blocked_target,
            children: vec![good_child],
        },
    )));
    assert!(
        matches!(fork_blocked, RuntimeError::InvalidState { ref reason, .. } if reason.contains("fork boundaries are blocked")),
        "{fork_blocked:?}"
    );
    assert_eq!(backend.call_count(CallKind::Fork), 0);
    // Unblock via restore so the fixture can be reused.
    let restore = expect_ok(service.handle_request(request(
        "p-restore-unblock",
        &parent,
        OperationBody::Restore {
            target: landed_target,
        },
    )));
    assert_eq!(restore_restore_state(&restore), SandboxState::Running);
    assert!(root_target.manifest.is_some());
}

fn restore_restore_state(receipt: &Receipt) -> SandboxState {
    match receipt {
        Receipt::Restore(receipt) => receipt.state,
        other => panic!("expected restore receipt, got {other:?}"),
    }
}

fn loaded_token(index: usize) -> ResumeToken {
    ResumeToken::new(format!("resume-test-fork-{index}")).expect("token")
}

#[test]
fn fork_updates_child_slots_receipt_idempotency_and_busy() {
    let _guard = serial_guard();
    let dir = TestDir::new("fork-flow");
    let backend = Arc::new(TestBackend::new());
    let service = Arc::new(open_service(&dir, backend.clone()));
    let live = live_parent_config(&dir);
    let parent = handle("sb-fork-flow", 1);
    expect_ok(service.handle_request(create_request("f-create", &parent, &live)));
    expect_ok(service.handle_request(request("f-start", &parent, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "f-root",
        &parent,
        OperationBody::Checkpoint,
    ))));
    let root_target = checkpoint_ref(root.commit.unwrap(), root.manifest.unwrap());
    let root_manifest = root_target.manifest.unwrap();

    let child_a = handle("sb-child-a", 2);
    let child_b = handle("sb-child-b", 3);
    expect_ok(service.handle_request(create_request(
        "fa-create",
        &child_a,
        &child_config(&live, dir.path(), 1),
    )));
    expect_ok(service.handle_request(create_request(
        "fb-create",
        &child_b,
        &child_config(&live, dir.path(), 2),
    )));
    backend.set_fork_children(vec![
        ChildForkOutcome::Loaded {
            resume_token: loaded_token(0),
        },
        ChildForkOutcome::Failed {
            error: Box::new(RuntimeError::InvalidRequest {
                reason: "injected child failure".into(),
            }),
        },
    ]);
    let fork_request = request(
        "f-fork",
        &parent,
        OperationBody::Fork {
            parent: root_target.clone(),
            children: vec![child_a.clone(), child_b.clone()],
        },
    );
    let fork_receipt = expect_fork(expect_ok(service.handle_request(fork_request.clone())));
    fork_receipt.validate().expect("fork receipt validates");
    assert_eq!(fork_receipt.state, SandboxState::Running);
    assert_eq!(fork_receipt.parent_checkpoint, root_target);
    assert_eq!(fork_receipt.children.len(), 2);
    assert_eq!(fork_receipt.children[0].handle, child_a);
    assert_eq!(
        fork_receipt.children[0].outcome,
        ChildForkOutcome::Loaded {
            resume_token: loaded_token(0)
        }
    );
    assert_eq!(fork_receipt.children[0].load_us, 10);
    assert_eq!(
        fork_receipt.children[0].timings,
        ForkChildTimings {
            vmstate_us: 1,
            fc_prepare_us: 2,
            nydusd_us: 3,
            snapshot_load_us: 2,
            repin_us: 1,
            resume_us: 1,
            total_us: 10,
            ..ForkChildTimings::default()
        }
    );
    assert_eq!(
        fork_receipt.timings,
        ForkTimings {
            validate_us: 1,
            pins_us: 2,
            family_us: 3,
            stop_precreated_us: 4,
            load_us: 5,
            seed_wait_us: 7,
            seed_build_us: 8,
            total_us: 42,
        }
    );
    assert_eq!(fork_receipt.children[1].handle, child_b);
    assert!(matches!(
        fork_receipt.children[1].outcome,
        ChildForkOutcome::Failed { .. }
    ));
    assert_eq!(
        fork_receipt
            .family_serve
            .as_ref()
            .expect("family serve identity")
            .manifest,
        root_manifest
    );
    assert_eq!(fork_receipt.timings_us, 42);
    assert_eq!(backend.call_count(CallKind::Fork), 1);

    // Parent keeps Running; loaded child Running with the parent checkpoint
    // as published base; failed child Failed with no publication.
    let parent_status = expect_status(expect_ok(service.handle_request(request(
        "f-parent-status",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(parent_status.state, SandboxState::Running);
    let child_a_status = expect_status(expect_ok(service.handle_request(request(
        "fa-status",
        &child_a,
        OperationBody::Status,
    ))));
    assert_eq!(child_a_status.state, SandboxState::Running);
    let published = child_a_status.last_published.expect("child published");
    assert_eq!(published.commit, root_target.commit);
    assert_eq!(published.manifest, Some(root_manifest));
    assert_eq!(published.generation, 2);
    assert!(child_a_status.pending.is_none());
    let child_b_status = expect_status(expect_ok(service.handle_request(request(
        "fb-status",
        &child_b,
        OperationBody::Status,
    ))));
    assert_eq!(child_b_status.state, SandboxState::Failed);
    assert!(child_b_status.last_published.is_none());

    // Same operation id and request replays the exact receipt without a
    // second backend fork.
    let replay = expect_fork(expect_ok(service.handle_request(fork_request)));
    assert_eq!(replay, fork_receipt);
    assert_eq!(backend.call_count(CallKind::Fork), 1);

    // Forking the already-forked failed child reuses the parent id check:
    // a new op id with a different body (second child now Failed) is
    // rejected by state, not silently re-executed.
    let child_c = handle("sb-child-c", 1);
    expect_ok(service.handle_request(create_request(
        "fc-create",
        &child_c,
        &child_config(&live, dir.path(), 3),
    )));
    let gate = backend.block_next(CallKind::Fork, Some("sb-fork-flow"));
    let service_thread = Arc::clone(&service);
    let request_thread = request(
        "f-fork-busy",
        &parent,
        OperationBody::Fork {
            parent: root_target.clone(),
            children: vec![child_c.clone()],
        },
    );
    let handle_thread = std::thread::spawn(move || service_thread.handle_request(request_thread));
    assert!(gate.wait_entered(Duration::from_secs(5)));
    let child_busy = expect_error(service.handle_request(request(
        "fc-status-busy",
        &child_c,
        OperationBody::Status,
    )));
    assert!(
        matches!(
            child_busy,
            RuntimeError::Busy {
                state: SandboxState::Forking
            }
        ),
        "{child_busy:?}"
    );
    let parent_busy = expect_error(service.handle_request(request(
        "f-parent-busy",
        &parent,
        OperationBody::Status,
    )));
    assert!(
        matches!(
            parent_busy,
            RuntimeError::Busy {
                state: SandboxState::Forking
            }
        ),
        "{parent_busy:?}"
    );
    gate.release();
    let busy_fork = expect_fork(expect_ok(handle_thread.join().expect("fork thread")));
    assert_eq!(busy_fork.children.len(), 1);
    assert_eq!(busy_fork.children[0].handle, child_c);
    let child_c_status = expect_status(expect_ok(service.handle_request(request(
        "fc-status-loaded",
        &child_c,
        OperationBody::Status,
    ))));
    assert_eq!(child_c_status.state, SandboxState::Running);
    let parent_after = expect_status(expect_ok(service.handle_request(request(
        "f-parent-after",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(parent_after.state, SandboxState::Running);

    // Child stop isolates the parent/siblings; parent remains Running.
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "fa-stop",
        &child_a,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    let parent_still = expect_status(expect_ok(service.handle_request(request(
        "f-parent-still",
        &parent,
        OperationBody::Status,
    ))));
    assert_eq!(parent_still.state, SandboxState::Running);
    let sibling_still = expect_status(expect_ok(service.handle_request(request(
        "fc-still",
        &child_c,
        OperationBody::Status,
    ))));
    assert_eq!(sibling_still.state, SandboxState::Running);
}

#[test]
fn pool_fc_warm_live_deferred_allowed_fs_only_rejected() {
    let _guard = serial_guard();
    let dir = TestDir::new("fork-pool");
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());

    let mut fs_config = crate::common::fs_only_config(&dir);
    fs_config.pool.fc_warm = 2;
    let error = expect_error(service.handle_request(create_request(
        "pool-fs-create",
        &handle("sb-pool-fs", 1),
        &fs_config,
    )));
    assert!(
        matches!(error, RuntimeError::NotImplemented { ref feature } if feature.contains("warm pool in fs_only")),
        "{error:?}"
    );
    assert_eq!(backend.call_count(CallKind::Create), 0);

    let mut live = live_parent_config(&dir);
    live.pool.fc_warm = 2;
    let live_sb = handle("sb-pool-live", 1);
    let created = expect_lifecycle(expect_ok(service.handle_request(create_request(
        "pool-live-create",
        &live_sb,
        &live,
    ))));
    assert_eq!(created.state, SandboxState::Preparing);
    assert_eq!(backend.call_count(CallKind::Create), 1);

    let mut too_big = live_deferred_config(&dir);
    too_big.pool.fc_warm = 33;
    assert!(too_big.validate().is_err());

    // fork_serve selector defaults to family and preserves existing config
    // JSON when default; per_child round-trips.
    let default_live = live_deferred_config(&dir);
    assert_eq!(default_live.fork_serve, ForkServeMode::Family);
    let serialized = serde_json::to_value(&default_live).expect("serialize config");
    assert!(serialized.get("fork_serve").is_none());
    let mut json_value = serialized;
    json_value["fork_serve"] = json!("per_child");
    let parsed = agentvfs::sandbox_runtime::parse_v1_config_value(json_value)
        .expect("fork_serve per_child parses");
    assert_eq!(parsed.fork_serve, ForkServeMode::PerChild);
    let mut bad_value = serde_json::to_value(&default_live).unwrap();
    bad_value["fork_serve"] = json!("bogus");
    assert!(agentvfs::sandbox_runtime::parse_v1_config_value(bad_value).is_err());

    // Per-child serve fork reports no shared family identity.
    let mut per_child = live_parent_config(&dir);
    per_child.fork_serve = ForkServeMode::PerChild;
    let parent = handle("sb-perchild", 1);
    expect_ok(service.handle_request(create_request("pc-create", &parent, &per_child)));
    expect_ok(service.handle_request(request("pc-start", &parent, OperationBody::Start)));
    let ckpt = expect_checkpoint(expect_ok(service.handle_request(request(
        "pc-ckpt",
        &parent,
        OperationBody::Checkpoint,
    ))));
    let target = checkpoint_ref(ckpt.commit.unwrap(), ckpt.manifest.unwrap());
    let child = handle("sb-perchild-c", 1);
    expect_ok(service.handle_request(create_request(
        "pcc-create",
        &child,
        &child_config(&per_child, dir.path(), 1),
    )));
    let receipt = expect_fork(expect_ok(service.handle_request(request(
        "pc-fork",
        &parent,
        OperationBody::Fork {
            parent: target,
            children: vec![child],
        },
    ))));
    assert!(receipt.family_serve.is_none());
    assert_eq!(receipt.children.len(), 1);
}

#[test]
fn fork_child_recover_preserves_layered_chain_and_family_release() {
    let _guard = serial_guard();
    let dir = TestDir::new("fork-recover");
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let mut parent_config = live_parent_config(&dir);
    let grandparent_store = dir.join("grandparent-store");
    parent_config.parent_store = Some(grandparent_store.clone());
    let parent = handle("sb-nested-parent", 1);
    expect_ok(service.handle_request(create_request("nr-create", &parent, &parent_config)));
    expect_ok(service.handle_request(request("nr-start", &parent, OperationBody::Start)));
    let ckpt = expect_checkpoint(expect_ok(service.handle_request(request(
        "nr-ckpt",
        &parent,
        OperationBody::Checkpoint,
    ))));
    let target = checkpoint_ref(ckpt.commit.unwrap(), ckpt.manifest.unwrap());
    let child = handle("sb-nested-child", 1);
    let mut child_cfg = child_config(&parent_config, dir.path(), 1);
    child_cfg.parent_store = Some(parent_config.store.clone());
    expect_ok(service.handle_request(create_request("nc-create", &child, &child_cfg)));
    let fork = expect_fork(expect_ok(service.handle_request(request(
        "nr-fork",
        &parent,
        OperationBody::Fork {
            parent: target.clone(),
            children: vec![child.clone()],
        },
    ))));
    assert!(fork.family_serve.is_some());
    let expected_chain = vec![parent_config.store.clone(), grandparent_store.clone()];

    // Persisted child cache carries the recursive parent layer chain; a
    // running child's parent_store_layers survives restart and drives its
    // layered recovery.
    drop(service);
    let backend2 = Arc::new(TestBackend::new());
    let service2 = open_service(&dir, backend2.clone());
    let state_files = crate::common::find_process_state_files(&dir.join("state"));
    assert_eq!(state_files.len(), 2, "parent + child state files");
    let mut found_child_chain = false;
    for path in &state_files {
        let value: Value =
            serde_json::from_slice(&std::fs::read(path).expect("read state")).expect("json");
        if value["sandbox_id"] == json!("sb-nested-child") {
            assert_eq!(value["cache"]["state"], json!("failed"));
            assert_eq!(
                value["cache"]["parent_store_layers"],
                json!(expected_chain
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>())
            );
            found_child_chain = true;
        }
    }
    assert!(found_child_chain);

    let child_recover = expect_recovery(expect_ok(service2.handle_request(request(
        "nc-recover",
        &child,
        OperationBody::Recover,
    ))));
    assert_eq!(child_recover.sandbox, child);
    assert_eq!(backend2.call_count(CallKind::Recover), 1);
    let child_status = expect_status(expect_ok(service2.handle_request(request(
        "nc-status",
        &child,
        OperationBody::Status,
    ))));
    assert_eq!(child_status.state, SandboxState::Stopped);

    // Parent recover is independent: recovers the parent slot and leaves
    // the child slot/state untouched.
    let parent_recover = expect_recovery(expect_ok(service2.handle_request(request(
        "nr-recover",
        &parent,
        OperationBody::Recover,
    ))));
    assert_eq!(parent_recover.sandbox, parent);
    let child_after = expect_status(expect_ok(service2.handle_request(request(
        "nc-status-after",
        &child,
        OperationBody::Status,
    ))));
    assert_eq!(child_after.state, SandboxState::Stopped);
    let _ = find_single_process_state_file;
}

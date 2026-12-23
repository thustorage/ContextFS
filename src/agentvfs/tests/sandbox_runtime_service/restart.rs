use std::path::PathBuf;
use std::sync::Arc;

use agentvfs::hash::Hash;
use agentvfs::sandbox_runtime::sandbox_runtime_service::{RuntimeService, RuntimeServiceConfig};
use agentvfs::sandbox_runtime::{
    CasTruth, CheckpointRef, OperationBody, PublishedCheckpoint, ResumeMode, RuntimeError,
    SandboxState,
};
use agentvfs::sandbox_runtime_process::{
    ProcessError, ProcessStateRecord, ProcessStateStore, RuntimeLease,
};

use crate::common::{
    create_request, expect_checkpoint, expect_error, expect_ok, expect_recovery, expect_rollback,
    expect_status, fs_only_config, handle, request, serial_guard, CallKind, TestBackend, TestDir,
};

fn service_dir(dir: &TestDir) -> PathBuf {
    dir.join("state")
}

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> RuntimeService {
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: service_dir(dir),
        backend,
    })
    .expect("open runtime service")
}

fn state_store_paths(state_dir: &std::path::Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(state_dir).expect("read state dir") {
        let entry = entry.expect("entry");
        if entry.file_type().unwrap().is_dir() {
            let candidate = entry.path().join("process-state.json");
            if candidate.exists() {
                paths.push(candidate);
            }
        }
    }
    paths
}

#[test]
fn restart_retains_replayable_receipts_and_status() {
    let _guard = serial_guard();
    let dir = TestDir::new("rest");
    let config = fs_only_config(&dir);
    let backend1 = Arc::new(TestBackend::new());
    let service1 = open_service(&dir, backend1.clone());
    let sb = handle("sb-rest", 1);
    expect_ok(service1.handle_request(create_request("r-create", &sb, &config)));
    expect_ok(service1.handle_request(request("r-start", &sb, OperationBody::Start)));
    let checkpoint = expect_checkpoint(expect_ok(service1.handle_request(request(
        "r-checkpoint",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let commit = checkpoint.commit.unwrap();
    let stop_receipt =
        expect_ok(service1.handle_request(request("r-stop", &sb, OperationBody::Stop)));
    drop(service1);

    let backend2 = Arc::new(TestBackend::new());
    let service2 = open_service(&dir, backend2.clone());
    let status = expect_status(expect_ok(service2.handle_request(request(
        "r-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit);

    let replayed_stop =
        expect_ok(service2.handle_request(request("r-stop", &sb, OperationBody::Stop)));
    assert_eq!(replayed_stop, stop_receipt);
    assert_eq!(backend2.call_count(CallKind::Stop), 0);
    let replayed_checkpoint =
        expect_ok(service2.handle_request(request("r-checkpoint", &sb, OperationBody::Checkpoint)));
    assert_eq!(
        replayed_checkpoint,
        agentvfs::sandbox_runtime::Receipt::Checkpoint(checkpoint)
    );
    assert_eq!(backend2.call_count(CallKind::Checkpoint), 0);

    let conflict =
        expect_error(service2.handle_request(request("r-start", &sb, OperationBody::Stop)));
    assert!(matches!(
        conflict,
        RuntimeError::OperationIdConflict { ref op_id, .. } if op_id.as_str() == "r-start"
    ));
}

#[test]
fn restart_classifies_active_state_failed_and_recovers_from_cas() {
    let _guard = serial_guard();
    let dir = TestDir::new("crash");
    let config = fs_only_config(&dir);
    let processes = vec![
        TestBackend::self_process_record("nydusd", "nydusd"),
        TestBackend::self_process_record("firecracker", "firecracker"),
    ];
    let backend1 = Arc::new(TestBackend::with_processes(processes));
    let service1 = open_service(&dir, backend1.clone());
    let sb = handle("sb-crash", 1);
    expect_ok(service1.handle_request(create_request("c-create", &sb, &config)));
    expect_ok(service1.handle_request(request("c-start", &sb, OperationBody::Start)));
    let checkpoint = expect_checkpoint(expect_ok(service1.handle_request(request(
        "c-checkpoint",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let commit = checkpoint.commit.unwrap();
    let tree_root = checkpoint.tree_root;

    // Process records returned by the backend are persisted through M19's
    // rebuildable ProcessStateStore.
    let state_dir = service_dir(&dir);
    let stores = state_store_paths(&state_dir);
    assert_eq!(stores.len(), 1);
    let record: ProcessStateRecord = ProcessStateStore::new(stores[0].clone())
        .read()
        .expect("read state file")
        .expect("state record present");
    assert_eq!(record.sandbox_id, "sb-crash");
    assert_eq!(record.generation, Some(1));
    assert_eq!(record.processes.len(), 2);
    assert!(record.process("nydusd").is_some());
    assert!(record.process("firecracker").is_some());
    drop(service1);

    let backend2 = Arc::new(TestBackend::new());
    backend2.set_cas_truth(CasTruth {
        branch: "main".into(),
        head: Some(commit),
        published: vec![PublishedCheckpoint {
            commit,
            tree: tree_root,
            manifest: None,
            manifest_depth: None,
            runtime_snapshot_ref: None,
            runtime_compat: None,
        }],
        durable_manifests: Vec::new(),
    });
    let service2 = open_service(&dir, backend2.clone());
    let status = expect_status(expect_ok(service2.handle_request(request(
        "c-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    assert_eq!(status.last_published.clone().unwrap().commit, commit);

    let report = expect_recovery(expect_ok(service2.handle_request(request(
        "c-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert_eq!(report.head, Some(commit));
    assert_eq!(report.checkpoints.len(), 1);
    assert_eq!(report.checkpoints[0].commit, commit);
    assert!(
        report.cache_rebuilt,
        "checkpoint catalog is rebuilt from CAS after restart, not persisted in the capped record"
    );
    assert!(report.orphaned_commits.is_empty());
    assert!(matches!(
        report.pending,
        agentvfs::sandbox_runtime::PendingRecoveryOutcome::None
    ));
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
    assert_eq!(backend2.call_count(CallKind::Recover), 1);

    let status = expect_status(expect_ok(service2.handle_request(request(
        "c-status-2",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit);

    // A new generation can create/start after the old generation is stopped.
    let next = handle("sb-crash", 2);
    expect_ok(service2.handle_request(create_request("c2-create", &next, &config)));
    expect_ok(service2.handle_request(request("c2-start", &next, OperationBody::Start)));
    let next_status = expect_status(expect_ok(service2.handle_request(request(
        "c2-status",
        &next,
        OperationBody::Status,
    ))));
    assert_eq!(next_status.state, SandboxState::Running);
}

#[test]
fn recover_cas_truth_wins_over_stale_cache() {
    let _guard = serial_guard();
    let dir = TestDir::new("caswin");
    let config = fs_only_config(&dir);
    let backend1 = Arc::new(TestBackend::new());
    let service1 = open_service(&dir, backend1.clone());
    let sb = handle("sb-cas", 1);
    expect_ok(service1.handle_request(create_request("w-create", &sb, &config)));
    expect_ok(service1.handle_request(request("w-start", &sb, OperationBody::Start)));
    let checkpoint = expect_checkpoint(expect_ok(service1.handle_request(request(
        "w-checkpoint",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let stale_commit = checkpoint.commit.unwrap();
    expect_ok(service1.handle_request(request("w-stop", &sb, OperationBody::Stop)));
    drop(service1);

    let backend2 = Arc::new(TestBackend::new());
    backend2.set_cas_truth(CasTruth {
        branch: "main".into(),
        head: None,
        published: Vec::new(),
        durable_manifests: Vec::new(),
    });
    let service2 = open_service(&dir, backend2.clone());
    let before = expect_status(expect_ok(service2.handle_request(request(
        "w-status-before",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(before.last_published.clone().unwrap().commit, stale_commit);

    let report = expect_recovery(expect_ok(service2.handle_request(request(
        "w-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert!(report.cache_rebuilt);
    assert!(report.head.is_none());
    assert!(report.checkpoints.is_empty());
    assert_eq!(report.orphaned_commits, vec![stale_commit]);
    assert!(matches!(
        report.pending,
        agentvfs::sandbox_runtime::PendingRecoveryOutcome::None
    ));
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
    assert_eq!(
        report.committed_truth,
        agentvfs::sandbox_runtime::TruthAuthority::Cas
    );

    let after = expect_status(expect_ok(service2.handle_request(request(
        "w-status-after",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(after.state, SandboxState::Stopped);
    assert!(after.last_published.is_none());

    // CAS head/records differing from the cache are adopted without
    // fabricating publication.
    let sb2 = handle("sb-cas2", 1);
    expect_ok(service2.handle_request(create_request("w2-create", &sb2, &config)));
    expect_ok(service2.handle_request(request("w2-start", &sb2, OperationBody::Start)));
    let checkpoint2 = expect_checkpoint(expect_ok(service2.handle_request(request(
        "w2-checkpoint",
        &sb2,
        OperationBody::Checkpoint,
    ))));
    expect_ok(service2.handle_request(request("w2-stop", &sb2, OperationBody::Stop)));
    drop(service2);

    let cas_head = Hash([0xcd; 32]);
    let cas_tree = Hash([0xee; 32]);
    let backend3 = Arc::new(TestBackend::new());
    backend3.set_cas_truth(CasTruth {
        branch: "main".into(),
        head: Some(cas_head),
        published: vec![PublishedCheckpoint {
            commit: cas_head,
            tree: cas_tree,
            manifest: None,
            manifest_depth: None,
            runtime_snapshot_ref: None,
            runtime_compat: None,
        }],
        durable_manifests: Vec::new(),
    });
    let service3 = open_service(&dir, backend3.clone());
    let report = expect_recovery(expect_ok(service3.handle_request(request(
        "w2-recover",
        &sb2,
        OperationBody::Recover,
    ))));
    assert!(report.cache_rebuilt);
    assert_eq!(report.head, Some(cas_head));
    assert_eq!(report.checkpoints.len(), 1);
    assert_eq!(report.checkpoints[0].tree, cas_tree);
    assert_eq!(report.orphaned_commits, vec![checkpoint2.commit.unwrap()]);
    let status = expect_status(expect_ok(service3.handle_request(request(
        "w2-status",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.last_published.unwrap().commit, cas_head);
}

#[test]
fn corrupt_state_files_do_not_prevent_service_start() {
    let _guard = serial_guard();
    let dir = TestDir::new("corr");
    let config = fs_only_config(&dir);
    let state_dir = service_dir(&dir);
    std::fs::create_dir_all(state_dir.join("sb-deadbeef-1")).unwrap();
    std::fs::write(
        state_dir.join("sb-deadbeef-1").join("process-state.json"),
        b"{not valid json",
    )
    .unwrap();
    let bad_cache_dir = state_dir.join("sb-feedface-1");
    std::fs::create_dir_all(&bad_cache_dir).unwrap();
    let mut record = ProcessStateRecord::new("sb-badcache").with_generation(1);
    record = record.with_cache(serde_json::json!({"format": 99, "bogus": true}));
    ProcessStateStore::in_dir(&bad_cache_dir)
        .write(&record)
        .unwrap();

    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-fresh", 1);
    expect_ok(service.handle_request(create_request("corr-create", &sb, &config)));
    expect_ok(service.handle_request(request("corr-start", &sb, OperationBody::Start)));
    let status = expect_status(expect_ok(service.handle_request(request(
        "corr-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    let error = expect_error(service.handle_request(request(
        "corr-dead-status",
        &handle("sb-badcache", 1),
        OperationBody::Status,
    )));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
}

#[test]
fn runtime_service_lease_refuses_a_second_live_instance() {
    let _guard = serial_guard();
    let dir = TestDir::new("lease");
    let backend = Arc::new(TestBackend::new());
    let state_dir = service_dir(&dir);
    let service = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: Arc::new(TestBackend::new()),
    })
    .expect("first service opens");
    let lease_path = service.lease_path().to_path_buf();
    assert_eq!(lease_path, state_dir.join("runtime.lease"));
    assert!(lease_path.exists());

    let error = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: Arc::new(TestBackend::new()),
    })
    .err()
    .expect("second live instance is refused");
    assert!(
        matches!(error, ProcessError::WriterLeaseHeld { .. }),
        "unexpected lease error: {error:?}"
    );
    drop(service);
    let again = RuntimeService::open(RuntimeServiceConfig { state_dir, backend });
    assert!(
        again.is_ok(),
        "lease is released after the first service drops"
    );
    let direct_lease = RuntimeLease::acquire_in_dir(&dir.join("lease-dir"), "probe");
    assert!(direct_lease.is_ok());
}

#[test]
fn restart_replays_inplace_rollback_before_cas_recovery() {
    let _guard = serial_guard();
    let dir = TestDir::new("rb-replay");
    let config = fs_only_config(&dir);
    let backend1 = Arc::new(TestBackend::new());
    let service1 = open_service(&dir, backend1);
    let sb = handle("sb-rb-replay", 1);
    expect_ok(service1.handle_request(create_request("j-create", &sb, &config)));
    expect_ok(service1.handle_request(request("j-start", &sb, OperationBody::Start)));
    let checkpoint_a = expect_checkpoint(expect_ok(service1.handle_request(request(
        "j-checkpoint-a",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let commit_a = checkpoint_a.commit.unwrap();
    let checkpoint_b = expect_checkpoint(expect_ok(service1.handle_request(request(
        "j-checkpoint-b",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let commit_b = checkpoint_b.commit.unwrap();
    let target_a = CheckpointRef {
        commit: commit_a,
        manifest: None,
        generation: 1,
    };
    let rollback_request = request(
        "j-rollback-a",
        &sb,
        OperationBody::Rollback {
            target: target_a,
            mode: ResumeMode::Inplace,
        },
    );
    let rollback = expect_rollback(expect_ok(service1.handle_request(rollback_request.clone())));
    drop(service1);

    let backend2 = Arc::new(TestBackend::new());
    backend2.set_cas_truth(CasTruth {
        branch: "main".into(),
        head: Some(commit_a),
        published: vec![PublishedCheckpoint {
            commit: commit_a,
            tree: checkpoint_a.tree_root,
            manifest: None,
            manifest_depth: None,
            runtime_snapshot_ref: None,
            runtime_compat: None,
        }],
        durable_manifests: Vec::new(),
    });
    let service2 = open_service(&dir, backend2.clone());
    let replayed = expect_rollback(expect_ok(service2.handle_request(rollback_request)));
    assert_eq!(replayed, rollback);
    assert_eq!(backend2.call_count(CallKind::Rollback), 0);

    let report = expect_recovery(expect_ok(service2.handle_request(request(
        "j-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert_eq!(report.head, Some(commit_a));
    assert_eq!(report.orphaned_commits, vec![commit_b]);
    let status = expect_status(expect_ok(service2.handle_request(request(
        "j-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.last_published.unwrap().commit, commit_a);
}

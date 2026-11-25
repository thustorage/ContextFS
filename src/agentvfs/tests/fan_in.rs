use std::sync::Arc;

use agentvfs::fan_in::{
    FanInConflictPolicy, FanInReport, FanInReportStatus, FanInStep, FanInStepStatus,
};
use agentvfs::merge::MergeKind;
use agentvfs::merge_state::MergeResolution;
use agentvfs::repository::{CommitProvenance, FanInRequest, Repository};
use agentvfs::workspace::{Deployment, Workspace};
use agentvfs::{Commit, Entry, EntryKind, Hash, ObjectStore, ZERO_HASH};

fn repo(path: &std::path::Path) -> Arc<Repository> {
    let store = ObjectStore::new_pack(path);
    store.init_layout().unwrap();
    Arc::new(Repository::new(store))
}

fn workspace(repo: &Arc<Repository>, branch: &str, from: Option<Hash>) -> Workspace {
    repo.workspace_create(branch, from, Deployment::Host)
        .unwrap()
}

fn commit(ws: &Workspace, path: &[u8], value: &[u8]) -> Hash {
    ws.write_blob(path, value).unwrap();
    ws.commit(&CommitProvenance::default()).unwrap().commit
}

fn request(
    operation_id: &str,
    sources: &[&str],
    conflict_policy: FanInConflictPolicy,
) -> FanInRequest {
    FanInRequest {
        operation_id: operation_id.to_string(),
        target_branch: "main".to_string(),
        sources: sources.iter().map(|source| source.to_string()).collect(),
        conflict_policy,
        provenance: CommitProvenance::turn_tool("integrator", "fan-in-test", 1, operation_id),
    }
}

fn checkpoint(repo: &Repository) {
    let pending: Vec<_> = repo.store().drain_pending().into_iter().collect();
    repo.store().fsync_pending(&pending).unwrap();
}

fn integrated(step: &FanInStep) -> Hash {
    match &step.status {
        FanInStepStatus::Integrated { commit, .. } => *commit,
        other => panic!("expected integrated step, got {other:?}"),
    }
}

#[test]
fn clean_fan_in_is_ordered_and_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/base.txt", b"base");
    let a = workspace(&repo, "remotes/a/main", Some(base));
    let b = workspace(&repo, "remotes/b/main", Some(base));
    let c = workspace(&repo, "remotes/c/main", Some(base));
    let a_head = commit(&a, b"/a.txt", b"a");
    let b_head = commit(&b, b"/b.txt", b"b");
    let c_head = commit(&c, b"/c.txt", b"c");
    let parent = commit(&main, b"/parent.txt", b"parent");
    let request = request(
        "clean-three",
        &["remotes/a/main", "remotes/b/main", "remotes/c/main"],
        FanInConflictPolicy::Stop,
    );

    let report = repo.fan_in(&request).unwrap();
    assert_eq!(report.status, FanInReportStatus::Complete);
    assert_eq!(report.steps.len(), 3);
    let merges: Vec<_> = report.steps.iter().map(integrated).collect();
    assert_eq!(
        repo.store().read_commit(&merges[0]).unwrap().parents,
        vec![parent, a_head]
    );
    assert_eq!(
        repo.store().read_commit(&merges[1]).unwrap().parents,
        vec![merges[0], b_head]
    );
    assert_eq!(
        repo.store().read_commit(&merges[2]).unwrap().parents,
        vec![merges[1], c_head]
    );
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(merges[2]));
    main.refresh().unwrap();
    for path in [
        b"/base.txt".as_slice(),
        b"/parent.txt",
        b"/a.txt",
        b"/b.txt",
        b"/c.txt",
    ] {
        assert!(
            main.read(path).is_ok(),
            "missing {}",
            String::from_utf8_lossy(path)
        );
    }

    let again = repo.fan_in(&request).unwrap();
    assert_eq!(again.status, FanInReportStatus::Complete);
    assert_eq!(again.final_head, report.final_head);
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(merges[2]));
    assert!(repo.fan_in_forget("clean-three").unwrap());
    assert!(repo.fan_in_status("clean-three").is_err());
}

#[test]
fn continue_reports_conflict_and_integrates_later_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let a = workspace(&repo, "remotes/a/main", Some(base));
    let b = workspace(&repo, "remotes/b/main", Some(base));
    commit(&a, b"/shared.txt", b"a");
    let b_head = commit(&b, b"/b.txt", b"b");
    let parent = commit(&main, b"/shared.txt", b"main");

    let report = repo
        .fan_in(&request(
            "conflict-continue",
            &["remotes/a/main", "remotes/b/main"],
            FanInConflictPolicy::Continue,
        ))
        .unwrap();
    assert_eq!(report.status, FanInReportStatus::CompletedWithIssues);
    let plan = match &report.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    assert_eq!(plan.ours, parent);
    let merged_b = integrated(&report.steps[1]);
    assert_eq!(
        repo.store().read_commit(&merged_b).unwrap().parents,
        vec![parent, b_head]
    );
    main.refresh().unwrap();
    assert_eq!(main.read(b"/shared.txt").unwrap(), b"main");
    assert_eq!(main.read(b"/b.txt").unwrap(), b"b");

    let ready = repo
        .merge_resolve(&plan.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    let error = repo.merge_commit(&ready.id).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    assert!(repo.fan_in_forget("conflict-continue").is_err());
    let aborted = repo.fan_in_abort("conflict-continue").unwrap();
    assert_eq!(aborted.status, FanInReportStatus::Aborted);
    assert!(repo.store().read_merge_plan(&plan.id).is_err());
    assert!(repo.fan_in_forget("conflict-continue").unwrap());
}

#[test]
fn stop_preserves_partial_success_and_failure_does_not_block_later_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let clean = workspace(&repo, "remotes/clean/main", Some(base));
    let conflict = workspace(&repo, "remotes/conflict/main", Some(base));
    let pending = workspace(&repo, "remotes/pending/main", Some(base));
    let clean_head = commit(&clean, b"/clean.txt", b"clean");
    commit(&conflict, b"/shared.txt", b"conflict");
    commit(&pending, b"/pending.txt", b"pending");
    let parent = commit(&main, b"/shared.txt", b"main");

    let stopped = repo
        .fan_in(&request(
            "conflict-stop",
            &[
                "remotes/clean/main",
                "remotes/conflict/main",
                "remotes/pending/main",
            ],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(stopped.status, FanInReportStatus::Conflicted);
    let first = integrated(&stopped.steps[0]);
    assert_eq!(
        repo.store().read_commit(&first).unwrap().parents,
        vec![parent, clean_head]
    );
    assert!(matches!(
        stopped.steps[1].status,
        FanInStepStatus::Conflicted { .. }
    ));
    assert!(matches!(stopped.steps[2].status, FanInStepStatus::Pending));
    main.refresh().unwrap();
    assert!(main.read(b"/pending.txt").is_err());
    repo.fan_in_abort("conflict-stop").unwrap();
    assert!(repo.fan_in_forget("conflict-stop").unwrap());

    let unrelated = workspace(&repo, "remotes/unrelated/main", None);
    commit(&unrelated, b"/unrelated.txt", b"unrelated");
    let later = workspace(&repo, "remotes/later/main", Some(first));
    let later_head = commit(&later, b"/later.txt", b"later");
    let report = repo
        .fan_in(&request(
            "failure-continue",
            &["remotes/unrelated/main", "remotes/later/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(report.status, FanInReportStatus::CompletedWithIssues);
    assert!(matches!(
        report.steps[0].status,
        FanInStepStatus::Failed { .. }
    ));
    let merged = integrated(&report.steps[1]);
    assert_eq!(merged, later_head);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![first]
    );
}

#[test]
fn restart_recovers_publication_before_report_update() {
    let tmp = tempfile::tempdir().unwrap();
    let store_path = tmp.path().join("store");
    let request = request(
        "published-before-report",
        &["remotes/a/main"],
        FanInConflictPolicy::Stop,
    );
    let (ours, published) = {
        let repo = repo(&store_path);
        let main = workspace(&repo, "main", None);
        let base = commit(&main, b"/base.txt", b"base");
        let source = workspace(&repo, "remotes/a/main", Some(base));
        let theirs = commit(&source, b"/a.txt", b"a");
        let ours = commit(&main, b"/main.txt", b"main");
        let plan = repo.merge_plan("remotes/a/main", "main").unwrap();
        assert_eq!(plan.theirs, theirs);
        let report = FanInReport {
            operation_id: request.operation_id.clone(),
            target_branch: "main".to_string(),
            initial_head: ours,
            final_head: ours,
            conflict_policy: request.conflict_policy,
            provenance: request.provenance.clone(),
            steps: vec![FanInStep {
                source: "remotes/a/main".to_string(),
                source_commit: theirs,
                status: FanInStepStatus::Planned { plan: plan.clone() },
            }],
            status: FanInReportStatus::Running,
        };
        repo.store().write_fan_in_report(&report).unwrap();
        let published = repo
            .merge_commit_with_provenance(&plan.id, &request.provenance)
            .unwrap();
        assert!(repo.store().read_merge_plan(&plan.id).is_err());
        (ours, published.commit)
    };
    assert_ne!(ours, published);

    let repo = repo(&store_path);
    let recovered = repo.fan_in(&request).unwrap();
    assert_eq!(recovered.status, FanInReportStatus::Complete);
    assert_eq!(integrated(&recovered.steps[0]), published);
    assert_eq!(recovered.final_head, published);
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(published));
}

#[test]
fn resume_uses_source_snapshot_and_report_pins_it_for_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/base.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let old = commit(&source, b"/old.txt", b"old");
    let ours = commit(&main, b"/main.txt", b"main");
    let request = request(
        "source-snapshot",
        &["remotes/a/main"],
        FanInConflictPolicy::Stop,
    );
    let report = FanInReport {
        operation_id: request.operation_id.clone(),
        target_branch: "main".to_string(),
        initial_head: ours,
        final_head: ours,
        conflict_policy: request.conflict_policy,
        provenance: request.provenance.clone(),
        steps: vec![FanInStep {
            source: "remotes/a/main".to_string(),
            source_commit: old,
            status: FanInStepStatus::Pending,
        }],
        status: FanInReportStatus::Running,
    };
    repo.store().write_fan_in_report(&report).unwrap();
    let new = commit(&source, b"/new.txt", b"new");
    assert_ne!(old, new);
    drop(source);
    assert!(repo.remote_prune("remotes/a/main", new).unwrap());
    assert!(agentvfs::retention::forget_ref_history(repo.store(), "remotes/a/main", &new).unwrap());
    checkpoint(&repo);
    repo.gc().unwrap();
    assert!(repo.store().read_commit(&old).is_ok());

    let resumed = repo.fan_in(&request).unwrap();
    assert_eq!(resumed.status, FanInReportStatus::Complete);
    main.refresh().unwrap();
    assert_eq!(main.read(b"/old.txt").unwrap(), b"old");
    assert!(main.read(b"/new.txt").is_err());
}

#[test]
fn remote_lifecycle_checks_expected_head_and_live_workspaces() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let remote = workspace(&repo, "remotes/a/main", None);
    let head = commit(&remote, b"/a.txt", b"a");
    assert_eq!(
        repo.remote_refs(Some("remotes/a/")).unwrap(),
        vec![agentvfs::remote::RemoteRef {
            name: "remotes/a/main".to_string(),
            head,
        }]
    );
    let error = repo.remote_prune("remotes/a/main", head).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    drop(remote);
    let error = repo.remote_prune("remotes/a/main", ZERO_HASH).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    assert!(repo.remote_prune("remotes/a/main", head).unwrap());
    assert!(repo.remote_refs(None).unwrap().is_empty());
    assert!(
        agentvfs::retention::forget_ref_history(repo.store(), "remotes/a/main", &head).unwrap()
    );
    checkpoint(&repo);
    repo.gc().unwrap();
    assert!(repo.store().read_commit(&head).is_err());
}

#[test]
fn compare_and_delete_ref_checks_the_expected_head_on_both_backends() {
    for pack in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("store");
        let store = if pack {
            ObjectStore::new_pack(&root)
        } else {
            ObjectStore::new(&root)
        };
        store.init_layout().unwrap();
        let commit = store
            .write_commit(&Commit::new(ZERO_HASH, Vec::new(), 0))
            .unwrap();
        store.write_ref("remotes/a/main", &commit).unwrap();
        assert!(!store
            .compare_and_delete_ref("remotes/a/main", &ZERO_HASH)
            .unwrap());
        assert_eq!(store.read_ref("remotes/a/main").unwrap(), Some(commit));
        assert!(store
            .compare_and_delete_ref("remotes/a/main", &commit)
            .unwrap());
        assert!(!store
            .compare_and_delete_ref("remotes/a/main", &commit)
            .unwrap());
    }
}

#[test]
fn integrated_steps_record_merge_kind() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/base.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let source_head = commit(&source, b"/a.txt", b"a");
    let report = repo
        .fan_in(&request(
            "fast-forward",
            &["remotes/a/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert!(matches!(
        report.steps[0].status,
        FanInStepStatus::Integrated {
            commit,
            kind: MergeKind::FastForward,
        } if commit == source_head
    ));
}

#[test]
fn stale_plan_is_recomputed_against_the_new_target_head() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/base.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let theirs = commit(&source, b"/a.txt", b"a");
    let stale_ours = commit(&main, b"/stale.txt", b"stale");
    let plan = repo.merge_plan("remotes/a/main", "main").unwrap();
    let request = request(
        "replan-after-race",
        &["remotes/a/main"],
        FanInConflictPolicy::Stop,
    );
    let report = FanInReport {
        operation_id: request.operation_id.clone(),
        target_branch: "main".to_string(),
        initial_head: stale_ours,
        final_head: stale_ours,
        conflict_policy: request.conflict_policy,
        provenance: request.provenance.clone(),
        steps: vec![FanInStep {
            source: "remotes/a/main".to_string(),
            source_commit: theirs,
            status: FanInStepStatus::Planned { plan: plan.clone() },
        }],
        status: FanInReportStatus::Running,
    };
    repo.store().write_fan_in_report(&report).unwrap();
    let current = commit(&main, b"/current.txt", b"current");
    assert_ne!(current, plan.ours);

    let recovered = repo.fan_in(&request).unwrap();
    assert_eq!(recovered.status, FanInReportStatus::Complete);
    let merged = integrated(&recovered.steps[0]);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![current, theirs]
    );
    main.refresh().unwrap();
    assert_eq!(main.read(b"/stale.txt").unwrap(), b"stale");
    assert_eq!(main.read(b"/current.txt").unwrap(), b"current");
    assert_eq!(main.read(b"/a.txt").unwrap(), b"a");
}

#[test]
fn dirty_target_and_operation_id_reuse_fail_before_mutation() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/base.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    commit(&source, b"/a.txt", b"a");
    main.write_blob(b"/dirty.txt", b"dirty").unwrap();
    let request = request(
        "dirty-target",
        &["remotes/a/main"],
        FanInConflictPolicy::Stop,
    );
    let error = repo.fan_in(&request).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(base));
    assert!(repo.fan_in_status("dirty-target").is_err());
    main.refresh().unwrap();

    let first = repo.fan_in(&request).unwrap();
    assert_eq!(first.status, FanInReportStatus::Complete);
    let mut different = request.clone();
    different.sources = Vec::new();
    let error = repo.fan_in(&different).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        repo.store().read_ref("main").unwrap(),
        Some(first.final_head)
    );
}

#[test]
fn conflict_report_recreates_a_missing_merge_plan_before_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let theirs = commit(&source, b"/shared.txt", b"source");
    let ours = commit(&main, b"/shared.txt", b"main");
    let plan = repo.merge_plan("remotes/a/main", "main").unwrap();
    assert!(plan.unresolved());
    assert!(repo.merge_abort(&plan.id).unwrap());
    let request = request(
        "missing-conflict-plan",
        &["remotes/a/main"],
        FanInConflictPolicy::Stop,
    );
    let report = FanInReport {
        operation_id: request.operation_id.clone(),
        target_branch: "main".to_string(),
        initial_head: ours,
        final_head: ours,
        conflict_policy: request.conflict_policy,
        provenance: request.provenance.clone(),
        steps: vec![FanInStep {
            source: "remotes/a/main".to_string(),
            source_commit: theirs,
            status: FanInStepStatus::Planned { plan: plan.clone() },
        }],
        status: FanInReportStatus::Running,
    };
    repo.store().write_fan_in_report(&report).unwrap();

    let conflicted = repo.fan_in(&request).unwrap();
    assert_eq!(conflicted.status, FanInReportStatus::Conflicted);
    assert!(repo.store().read_merge_plan(&plan.id).is_ok());
    let ready = repo
        .merge_resolve(&plan.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    let published = repo.merge_commit(&ready.id).unwrap();
    assert_eq!(
        repo.store().read_commit(&published.commit).unwrap().parents,
        vec![ours, theirs]
    );

    let recovered = repo.fan_in(&request).unwrap();
    assert!(matches!(
        recovered.steps[0].status,
        FanInStepStatus::Integrated { commit, .. } if commit == published.commit
    ));
    assert!(repo.store().read_merge_plan(&plan.id).is_err());
}

#[test]
fn repeated_publication_races_block_then_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/base.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    commit(&source, b"/a.txt", b"a");
    commit(&main, b"/main.txt", b"main");
    let hook_main = repo.workspace_attach("main", Deployment::Host).unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook_calls = Arc::clone(&calls);
    repo.set_fan_in_replan_hook_for_test(Some(Box::new(move || {
        let attempt = hook_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        hook_main
            .write_blob(format!("/race-{attempt}.txt").as_bytes(), b"race")
            .unwrap();
        hook_main.commit(&CommitProvenance::default()).unwrap();
        Ok(())
    })));
    let request = request(
        "blocked-after-four-races",
        &["remotes/a/main"],
        FanInConflictPolicy::Stop,
    );
    let blocked = repo.fan_in(&request).unwrap();
    assert_eq!(blocked.status, FanInReportStatus::Blocked);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert!(matches!(blocked.steps[0].status, FanInStepStatus::Pending));
    assert_eq!(
        repo.store().read_ref("main").unwrap(),
        Some(blocked.final_head)
    );

    repo.set_fan_in_replan_hook_for_test(None);
    let resumed = repo.fan_in(&request).unwrap();
    assert_eq!(resumed.status, FanInReportStatus::Complete);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    main.refresh().unwrap();
    for attempt in 0..4 {
        assert_eq!(
            main.read(format!("/race-{attempt}.txt").as_bytes())
                .unwrap(),
            b"race"
        );
    }
    assert_eq!(main.read(b"/a.txt").unwrap(), b"a");
}

#[test]
fn replanning_adopts_an_existing_resolution_instead_of_overwriting_it() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let theirs = commit(&source, b"/shared.txt", b"source");
    let ours = commit(&main, b"/shared.txt", b"main");
    let plan = repo.merge_plan("remotes/a/main", "main").unwrap();
    let ready = repo
        .merge_resolve(&plan.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    let request = request(
        "preserve-resolution",
        &["remotes/a/main"],
        FanInConflictPolicy::Stop,
    );
    let report = FanInReport {
        operation_id: request.operation_id.clone(),
        target_branch: "main".to_string(),
        initial_head: ours,
        final_head: ours,
        conflict_policy: request.conflict_policy,
        provenance: request.provenance.clone(),
        steps: vec![FanInStep {
            source: "remotes/a/main".to_string(),
            source_commit: theirs,
            status: FanInStepStatus::Pending,
        }],
        status: FanInReportStatus::Running,
    };
    repo.store().write_fan_in_report(&report).unwrap();

    let completed = repo.fan_in(&request).unwrap();
    assert_eq!(completed.status, FanInReportStatus::Complete);
    let merged = integrated(&completed.steps[0]);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![ours, theirs]
    );
    assert_eq!(ready.id, plan.id);
    main.refresh().unwrap();
    assert_eq!(main.read(b"/shared.txt").unwrap(), b"source");
}

#[test]
fn replan_preserves_only_unchanged_conflict_resolutions() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    main.write_blob(b"/reuse.txt", b"base").unwrap();
    main.write_blob(b"/changed.txt", b"base").unwrap();
    let base = main.commit(&CommitProvenance::default()).unwrap().commit;
    let source = workspace(&repo, "remotes/a/main", Some(base));
    source.write_blob(b"/reuse.txt", b"source-reuse").unwrap();
    source
        .write_blob(b"/changed.txt", b"source-changed")
        .unwrap();
    let theirs = source.commit(&CommitProvenance::default()).unwrap().commit;
    main.write_blob(b"/reuse.txt", b"main-reuse").unwrap();
    main.write_blob(b"/changed.txt", b"main-changed").unwrap();
    let stale_ours = main.commit(&CommitProvenance::default()).unwrap().commit;

    let plan = repo.merge_plan("remotes/a/main", "main").unwrap();
    assert_eq!(plan.conflicts.len(), 2);
    repo.merge_resolve(&plan.id, b"/reuse.txt", MergeResolution::Theirs)
        .unwrap();
    let ready = repo
        .merge_resolve(&plan.id, b"/changed.txt", MergeResolution::Ours)
        .unwrap();
    assert_eq!(ready.status, agentvfs::merge_state::MergePlanStatus::Ready);
    source
        .write_blob(b"/source-later.txt", b"not-in-this-merge")
        .unwrap();
    source.commit(&CommitProvenance::default()).unwrap();

    main.write_blob(b"/changed.txt", b"main-current").unwrap();
    main.write_blob(b"/concurrent.txt", b"concurrent").unwrap();
    let current = main.commit(&CommitProvenance::default()).unwrap().commit;
    let stale = repo.merge_commit(&plan.id).unwrap_err();
    assert_eq!(stale.kind(), std::io::ErrorKind::WouldBlock);
    assert!(repo
        .merge_status(&plan.id)
        .unwrap()
        .prepared_commit
        .is_some());
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(current));

    let replanned = repo.merge_replan(&plan.id).unwrap();
    assert_ne!(replanned.id, plan.id);
    assert_eq!(replanned.base, plan.base);
    assert_eq!(replanned.ours, current);
    assert_eq!(replanned.theirs, theirs);
    assert!(replanned.tree.is_none());
    assert!(replanned.prepared_commit.is_none());
    assert!(replanned.unresolved());
    let resolution = |plan: &agentvfs::merge_state::MergePlan, path: &[u8]| {
        plan.conflicts
            .iter()
            .find(|conflict| conflict.path == path)
            .unwrap()
            .resolution
    };
    assert_eq!(
        resolution(&replanned, b"/reuse.txt"),
        Some(MergeResolution::Theirs)
    );
    assert_eq!(resolution(&replanned, b"/changed.txt"), None);

    let again = repo.merge_replan(&replanned.id).unwrap();
    assert_eq!(again.id, replanned.id);
    assert_eq!(
        resolution(&again, b"/reuse.txt"),
        Some(MergeResolution::Theirs)
    );
    assert_eq!(resolution(&again, b"/changed.txt"), None);
    let unresolved = repo.merge_commit(&replanned.id).unwrap_err();
    assert_eq!(unresolved.kind(), std::io::ErrorKind::WouldBlock);

    let ready = repo
        .merge_resolve(&replanned.id, b"/changed.txt", MergeResolution::Theirs)
        .unwrap();
    assert!(!ready.unresolved());
    let published = repo.merge_commit(&ready.id).unwrap();
    assert_eq!(
        repo.store().read_commit(&published.commit).unwrap().parents,
        vec![current, theirs]
    );
    assert_ne!(stale_ours, current);
    main.refresh().unwrap();
    assert_eq!(main.read(b"/reuse.txt").unwrap(), b"source-reuse");
    assert_eq!(main.read(b"/changed.txt").unwrap(), b"source-changed");
    assert_eq!(main.read(b"/concurrent.txt").unwrap(), b"concurrent");
    assert!(main.read(b"/source-later.txt").is_err());
    assert_eq!(
        repo.merge_commit(&plan.id).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(repo.merge_abort(&plan.id).unwrap());
}

#[test]
fn compare_delete_and_ref_cas_are_linearized() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(ObjectStore::new_pack(&tmp.path().join("store")));
    store.init_layout().unwrap();
    let old = store
        .write_commit(&Commit::new(ZERO_HASH, Vec::new(), 1))
        .unwrap();
    let new = store
        .write_commit(&Commit::new(ZERO_HASH, Vec::new(), 2))
        .unwrap();

    for _ in 0..100 {
        store.write_ref("remotes/race/main", &old).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (deleted, advanced) = std::thread::scope(|scope| {
            let deleter = {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    store
                        .compare_and_delete_ref("remotes/race/main", &old)
                        .unwrap()
                })
            };
            let publisher = {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    store
                        .compare_and_swap_ref("remotes/race/main", Some(old), &new)
                        .unwrap()
                })
            };
            (deleter.join().unwrap(), publisher.join().unwrap())
        });
        assert_ne!(deleted, advanced, "exactly one expected-old operation wins");
        let current = store.read_ref("remotes/race/main").unwrap();
        if deleted {
            assert_eq!(current, None);
        } else {
            assert_eq!(current, Some(new));
        }
    }
}

#[test]
fn continue_publishes_a_resolved_plan_and_repeats_are_noops() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let theirs = commit(&source, b"/shared.txt", b"source");
    let ours = commit(&main, b"/shared.txt", b"main");

    let stopped = repo
        .fan_in(&request(
            "resolve-then-continue",
            &["remotes/a/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(stopped.status, FanInReportStatus::Conflicted);
    let plan = match &stopped.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    let ready = repo
        .merge_resolve(&plan.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    assert!(!ready.unresolved());

    let resumed = repo.fan_in_continue("resolve-then-continue").unwrap();
    assert_eq!(resumed.status, FanInReportStatus::Complete);
    let merged = integrated(&resumed.steps[0]);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![ours, theirs]
    );
    assert_eq!(resumed.final_head, merged);
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(merged));
    main.refresh().unwrap();
    assert_eq!(main.read(b"/shared.txt").unwrap(), b"source");
    assert!(repo.store().read_merge_plan(&plan.id).is_err());

    // Repeated continues on a terminal report are no-ops.
    let again = repo.fan_in_continue("resolve-then-continue").unwrap();
    assert_eq!(again.status, FanInReportStatus::Complete);
    assert_eq!(again.final_head, merged);
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(merged));
}

#[test]
fn continue_rejects_unknown_ids_and_noops_terminal_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let error = repo.fan_in_continue("no-such-operation").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);

    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    commit(&source, b"/shared.txt", b"source");
    commit(&main, b"/shared.txt", b"main");
    let stopped = repo
        .fan_in(&request(
            "aborted-operation",
            &["remotes/a/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(stopped.status, FanInReportStatus::Conflicted);
    let aborted = repo.fan_in_abort("aborted-operation").unwrap();
    assert_eq!(aborted.status, FanInReportStatus::Aborted);
    let head = repo.store().read_ref("main").unwrap();

    let again = repo.fan_in_continue("aborted-operation").unwrap();
    assert_eq!(again.status, FanInReportStatus::Aborted);
    assert!(matches!(again.steps[0].status, FanInStepStatus::Pending));
    assert_eq!(repo.store().read_ref("main").unwrap(), head);
}

#[test]
fn continue_keeps_unresolved_conflicts_waiting() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let a = workspace(&repo, "remotes/a/main", Some(base));
    let _b = workspace(&repo, "remotes/b/main", Some(base));
    commit(&a, b"/shared.txt", b"a");
    let parent = commit(&main, b"/shared.txt", b"main");

    let issues = repo
        .fan_in(&request(
            "waiting-conflict",
            &["remotes/a/main", "remotes/b/main"],
            FanInConflictPolicy::Continue,
        ))
        .unwrap();
    assert_eq!(issues.status, FanInReportStatus::CompletedWithIssues);
    let plan = match &issues.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    assert!(matches!(
        issues.steps[1].status,
        FanInStepStatus::Integrated { .. }
    ));
    let head = repo.store().read_ref("main").unwrap();

    // Nothing resolved yet: continue must not advance anything.
    let waiting = repo.fan_in_continue("waiting-conflict").unwrap();
    assert_eq!(waiting.status, FanInReportStatus::CompletedWithIssues);
    assert!(matches!(
        waiting.steps[0].status,
        FanInStepStatus::Conflicted { .. }
    ));
    assert_eq!(repo.store().read_ref("main").unwrap(), head);
    let durable = repo.store().read_merge_plan(&plan.id).unwrap().plan;
    assert!(durable.unresolved());
    assert_eq!(durable.ours, parent);

    let again = repo.fan_in_continue("waiting-conflict").unwrap();
    assert_eq!(again.status, FanInReportStatus::CompletedWithIssues);
    assert_eq!(repo.store().read_ref("main").unwrap(), head);
}

#[test]
fn continue_replans_a_stale_resolved_plan_and_keeps_the_custom_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let theirs = commit(&source, b"/shared.txt", b"source");
    commit(&main, b"/shared.txt", b"main");

    let stopped = repo
        .fan_in(&request(
            "stale-custom-entry",
            &["remotes/a/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(stopped.status, FanInReportStatus::Conflicted);
    let stale = match &stopped.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    let custom = Entry {
        kind: EntryKind::Blob,
        hash: repo.store().write_blob(b"custom-content").unwrap(),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    repo.merge_resolve(&stale.id, b"/shared.txt", MergeResolution::Entry(custom))
        .unwrap();

    // Advance the target so the resolved plan goes stale.
    let current = commit(&main, b"/main-new.txt", b"new");
    assert_ne!(current, stale.ours);

    let resumed = repo.fan_in_continue("stale-custom-entry").unwrap();
    assert_eq!(resumed.status, FanInReportStatus::Complete);
    let merged = integrated(&resumed.steps[0]);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![current, theirs]
    );
    main.refresh().unwrap();
    assert_eq!(main.read(b"/shared.txt").unwrap(), b"custom-content");
    assert_eq!(main.read(b"/main-new.txt").unwrap(), b"new");
    // The stale plan was replaced and aborted, not published.
    assert!(repo.store().read_merge_plan(&stale.id).is_err());
}

#[test]
fn continue_drops_resolutions_of_changed_conflicts_and_waits_again() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    main.write_blob(b"/reuse.txt", b"base").unwrap();
    main.write_blob(b"/changed.txt", b"base").unwrap();
    let base = main.commit(&CommitProvenance::default()).unwrap().commit;
    let source = workspace(&repo, "remotes/a/main", Some(base));
    source.write_blob(b"/reuse.txt", b"source-reuse").unwrap();
    source
        .write_blob(b"/changed.txt", b"source-changed")
        .unwrap();
    let theirs = source.commit(&CommitProvenance::default()).unwrap().commit;
    main.write_blob(b"/reuse.txt", b"main-reuse").unwrap();
    main.write_blob(b"/changed.txt", b"main-changed").unwrap();
    main.commit(&CommitProvenance::default()).unwrap();

    let stopped = repo
        .fan_in(&request(
            "changed-conflict",
            &["remotes/a/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(stopped.status, FanInReportStatus::Conflicted);
    let stale = match &stopped.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    assert_eq!(stale.conflicts.len(), 2);
    repo.merge_resolve(&stale.id, b"/reuse.txt", MergeResolution::Theirs)
        .unwrap();
    repo.merge_resolve(&stale.id, b"/changed.txt", MergeResolution::Ours)
        .unwrap();
    assert!(!repo.merge_status(&stale.id).unwrap().unresolved());

    // /changed.txt's ours side moves; /reuse.txt stays put.
    main.write_blob(b"/changed.txt", b"main-current").unwrap();
    main.write_blob(b"/concurrent.txt", b"concurrent").unwrap();
    let current = main.commit(&CommitProvenance::default()).unwrap().commit;

    let waiting = repo.fan_in_continue("changed-conflict").unwrap();
    assert_eq!(waiting.status, FanInReportStatus::Conflicted);
    let replanned = match &waiting.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    assert_ne!(replanned.id, stale.id);
    assert_eq!(replanned.ours, current);
    let resolution = |plan: &agentvfs::merge_state::MergePlan, path: &[u8]| {
        plan.conflicts
            .iter()
            .find(|conflict| conflict.path == path)
            .unwrap()
            .resolution
    };
    assert_eq!(
        resolution(&replanned, b"/reuse.txt"),
        Some(MergeResolution::Theirs)
    );
    assert_eq!(resolution(&replanned, b"/changed.txt"), None);
    assert!(repo.store().read_merge_plan(&stale.id).is_err());

    // Second resolution, then continue publishes with both choices applied.
    repo.merge_resolve(&replanned.id, b"/changed.txt", MergeResolution::Ours)
        .unwrap();
    let resumed = repo.fan_in_continue("changed-conflict").unwrap();
    assert_eq!(resumed.status, FanInReportStatus::Complete);
    let merged = integrated(&resumed.steps[0]);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![current, theirs]
    );
    main.refresh().unwrap();
    assert_eq!(main.read(b"/reuse.txt").unwrap(), b"source-reuse");
    assert_eq!(main.read(b"/changed.txt").unwrap(), b"main-current");
    assert_eq!(main.read(b"/concurrent.txt").unwrap(), b"concurrent");
}

#[test]
fn blocked_replan_resume_keeps_the_resolved_conflicted_plan() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let theirs = commit(&source, b"/shared.txt", b"source");
    commit(&main, b"/shared.txt", b"main");

    let stopped = repo
        .fan_in(&request(
            "racy-resolutions",
            &["remotes/a/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(stopped.status, FanInReportStatus::Conflicted);
    let original = match &stopped.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    repo.merge_resolve(&original.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();

    let hook_main = repo.workspace_attach("main", Deployment::Host).unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook_calls = Arc::clone(&calls);
    repo.set_fan_in_replan_hook_for_test(Some(Box::new(move || {
        let attempt = hook_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        hook_main
            .write_blob(format!("/race-{attempt}.txt").as_bytes(), b"race")
            .unwrap();
        hook_main.commit(&CommitProvenance::default()).unwrap();
        Ok(())
    })));

    let blocked = repo.fan_in_continue("racy-resolutions").unwrap();
    assert_eq!(blocked.status, FanInReportStatus::Blocked);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    let kept = match &blocked.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected the resolved plan to survive, got {other:?}"),
    };
    assert_ne!(kept.id, original.id);
    assert!(!kept.unresolved(), "Blocked must keep the resolutions");
    assert!(repo.store().read_merge_plan(&kept.id).is_ok());
    assert_eq!(
        repo.store().read_ref("main").unwrap(),
        Some(blocked.final_head)
    );

    repo.set_fan_in_replan_hook_for_test(None);
    let resumed = repo.fan_in_continue("racy-resolutions").unwrap();
    assert_eq!(resumed.status, FanInReportStatus::Complete);
    let merged = integrated(&resumed.steps[0]);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![blocked.final_head, theirs]
    );
    main.refresh().unwrap();
    for attempt in 0..4 {
        assert_eq!(
            main.read(format!("/race-{attempt}.txt").as_bytes())
                .unwrap(),
            b"race"
        );
    }
    assert_eq!(main.read(b"/shared.txt").unwrap(), b"source");
}

#[test]
fn replan_crash_before_report_write_converges_to_the_same_plan() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/shared.txt", b"base");
    let source = workspace(&repo, "remotes/a/main", Some(base));
    let theirs = commit(&source, b"/shared.txt", b"source");
    commit(&main, b"/shared.txt", b"main");

    let stopped = repo
        .fan_in(&request(
            "crash-window",
            &["remotes/a/main"],
            FanInConflictPolicy::Stop,
        ))
        .unwrap();
    assert_eq!(stopped.status, FanInReportStatus::Conflicted);
    let stale = match &stopped.steps[0].status {
        FanInStepStatus::Conflicted { plan } => plan.clone(),
        other => panic!("expected conflict, got {other:?}"),
    };
    repo.merge_resolve(&stale.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    let current = commit(&main, b"/main-new.txt", b"new");

    // Simulate a continue that replanned but crashed before writing the
    // report: the replacement plan is durable while the report still names
    // the stale one. Replanning is deterministic, so the replacement id
    // converges and the carried resolution survives.
    let crashed = repo.merge_replan(&stale.id).unwrap();
    let replayed = repo.merge_replan(&stale.id).unwrap();
    assert_eq!(replayed.id, crashed.id);
    assert!(!replayed.unresolved());

    let resumed = repo.fan_in_continue("crash-window").unwrap();
    assert_eq!(resumed.status, FanInReportStatus::Complete);
    let merged = integrated(&resumed.steps[0]);
    assert_eq!(
        repo.store().read_commit(&merged).unwrap().parents,
        vec![current, theirs]
    );
    main.refresh().unwrap();
    assert_eq!(main.read(b"/shared.txt").unwrap(), b"source");
    assert_eq!(main.read(b"/main-new.txt").unwrap(), b"new");
    assert!(repo.store().read_merge_plan(&stale.id).is_err());
    assert!(repo.store().read_merge_plan(&crashed.id).is_err());
}

//! Reproduction for the fan-in retention finding: every fan-in operation
//! leaves a durable report journal that GC treats as a root, and nothing
//! expires it — only an explicit `fan_in_forget` reclaims it.

use std::sync::Arc;

use agentvfs::fan_in::{FanInConflictPolicy, FanInReportStatus};
use agentvfs::repository::{CommitProvenance, FanInRequest, Repository};
use agentvfs::workspace::{Deployment, Workspace};
use agentvfs::{Hash, ObjectStore};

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

fn request(operation_id: &str, sources: &[&str]) -> FanInRequest {
    FanInRequest {
        operation_id: operation_id.to_string(),
        target_branch: "main".to_string(),
        sources: sources.iter().map(|source| source.to_string()).collect(),
        conflict_policy: FanInConflictPolicy::Stop,
        provenance: CommitProvenance::turn_tool("integrator", "fan-in-retention", 1, operation_id),
    }
}

fn checkpoint(repo: &Repository) {
    let pending: Vec<_> = repo.store().drain_pending().into_iter().collect();
    repo.store().fsync_pending(&pending).unwrap();
}

fn store_bytes(root: &std::path::Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

#[test]
fn fan_in_reports_are_permanent_gc_roots_until_explicit_forget() {
    let tmp = tempfile::tempdir().unwrap();
    let store_path = tmp.path().join("store");
    let repo = repo(&store_path);
    let main = workspace(&repo, "main", None);
    let base = commit(&main, b"/base.txt", b"base");

    for index in 0..3 {
        let branch = format!("remotes/s{index}/main");
        let source = workspace(&repo, &branch, Some(base));
        commit(&source, format!("/s{index}.txt").as_bytes(), b"source");
        let report = repo
            .fan_in(&request(&format!("op-{index}"), &[branch.as_str()]))
            .unwrap();
        assert_eq!(report.status, FanInReportStatus::Complete);
        main.refresh().unwrap();
    }
    checkpoint(&repo);

    // One pointer file per operation, and nothing ever removes them.
    let pointers = std::fs::read_dir(store_path.join("fanins")).unwrap().count();
    assert_eq!(pointers, 3, "every operation leaves a pointer file");

    // GC keeps every report readable: the journal chain is a GC root.
    repo.gc().unwrap();
    for index in 0..3 {
        let status = repo.fan_in_status(&format!("op-{index}")).unwrap();
        assert_eq!(status.status, FanInReportStatus::Complete);
    }
    let retained = store_bytes(&store_path);

    // Only an explicit forget reclaims them.
    for index in 0..3 {
        assert!(repo.fan_in_forget(&format!("op-{index}")).unwrap());
    }
    checkpoint(&repo);
    repo.gc().unwrap();
    let reclaimed = store_bytes(&store_path);
    println!("store bytes: retained_after_gc={retained} after_forget_gc={reclaimed}");
    assert!(
        reclaimed < retained,
        "forget + gc should reclaim the journals: {reclaimed} !< {retained}"
    );
}

/// The same retention measured at the paper's fan-in scale: a 256-file base
/// workspace and 128 single-file source branches merged by one operation.
#[test]
fn retention_cost_at_paper_scale() {
    let tmp = tempfile::tempdir().unwrap();
    let store_path = tmp.path().join("store");
    let repo = repo(&store_path);
    let main = workspace(&repo, "main", None);

    for index in 0..256 {
        main.write_blob(
            format!("/base/dir-{}/file-{index}.txt", index % 16).as_bytes(),
            format!("base-{index}:").as_bytes(),
        )
        .unwrap();
    }
    let base = main.commit(&CommitProvenance::default()).unwrap().commit;

    let mut sources = Vec::new();
    for index in 0..128 {
        let branch = format!("remotes/s{index}/main");
        let source = workspace(&repo, &branch, Some(base));
        commit(
            &source,
            format!("/source-files/source-{index:03}.txt").as_bytes(),
            b"source payload",
        );
        sources.push(branch);
    }
    let refs: Vec<&str> = sources.iter().map(String::as_str).collect();
    let report = repo.fan_in(&request("op-paper", &refs)).unwrap();
    assert_eq!(report.status, FanInReportStatus::Complete);
    assert_eq!(report.steps.len(), 128);
    main.refresh().unwrap();
    checkpoint(&repo);

    repo.gc().unwrap();
    let retained = store_bytes(&store_path);

    assert!(repo.fan_in_forget("op-paper").unwrap());
    checkpoint(&repo);
    repo.gc().unwrap();
    let reclaimed = store_bytes(&store_path);

    let journal = retained - reclaimed;
    println!(
        "paper-scale store bytes: after_fan_in_gc={retained} after_forget_gc={reclaimed} \
         retained_collaboration_state={journal} ({:.1}% of the store)",
        100.0 * journal as f64 / retained as f64
    );
    assert!(reclaimed < retained, "the report journal is only reclaimable by forget");
}

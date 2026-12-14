//! Sync-call accounting (test seam). Every durable sync on the store,
//! report and workspace-metadata paths notes its kind, so a test can
//! decompose an operation's fsync/fdatasync calls directly instead of
//! inferring them from strace. Counters are thread-local: an operation
//! runs on its caller's thread, and parallel tests stay independent.

use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub(crate) enum SyncKind {
    /// data.pack fdatasync (the group commit's data leg).
    PackData,
    /// meta.log fdatasync (the group commit's metadata leg).
    PackMeta,
    /// mem.pack fdatasync.
    MemPack,
    /// data.pack fdatasync from the mem half's commit.
    MemData,
    /// meta.log fdatasync from the mem half's commit.
    MemMeta,
    /// mem-anchors fsync.
    MemAnchor,
    /// The fan-in pointer's tmp file fsync.
    PointerFile,
    /// The fan-ins/ directory fsync after the pointer rename.
    PointerDir,
    /// workspace.json / workspace.cache.json fdatasync.
    WorkspaceFile,
    /// The .agentvfs directory fsync after a metadata rename.
    WorkspaceDir,
    /// Directory-backend object or shard fsync.
    DirObject,
    /// Directory-backend ref tmp fsync.
    DirRefFile,
    /// Directory-backend refs directory fsync.
    DirRefDir,
    /// The .idx table (a validated cache: it must never sync).
    IdxTable,
}

const KINDS: usize = 15;

thread_local! {
    static COUNTS: Cell<[u64; KINDS]> = const { Cell::new([0; KINDS]) };
}

#[inline]
pub(crate) fn note(kind: SyncKind) {
    COUNTS.with(|counts| {
        let mut all = counts.get();
        all[kind as usize] += 1;
        counts.set(all);
    });
}

#[cfg(test)]
pub(crate) fn reset() {
    COUNTS.with(|counts| counts.set([0; KINDS]));
}

#[cfg(test)]
pub(crate) fn snapshot() -> Vec<(SyncKind, u64)> {
    let all = COUNTS.with(|counts| counts.get());
    [
        SyncKind::PackData,
        SyncKind::PackMeta,
        SyncKind::MemPack,
        SyncKind::MemData,
        SyncKind::MemMeta,
        SyncKind::MemAnchor,
        SyncKind::PointerFile,
        SyncKind::PointerDir,
        SyncKind::WorkspaceFile,
        SyncKind::WorkspaceDir,
        SyncKind::DirObject,
        SyncKind::DirRefFile,
        SyncKind::DirRefDir,
        SyncKind::IdxTable,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, kind)| (kind, all[index]))
    .filter(|(_, count)| *count > 0)
    .collect()
}

#[cfg(test)]
pub(crate) fn total() -> u64 {
    COUNTS.with(|counts| counts.get().iter().sum())
}

#[cfg(test)]
pub(crate) fn count(kind: SyncKind) -> u64 {
    COUNTS.with(|counts| counts.get()[kind as usize])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fan_in::{
        FanInConflictPolicy, FanInReport, FanInReportStatus, FanInStep, FanInStepStatus,
    };
    use crate::hash::ZERO_HASH;
    use crate::host_workspace::HostWorkspace;
    use crate::object_store::ObjectStore;
    use crate::repository::{CommitProvenance, Repository};
    use std::sync::Arc;

    fn workspace(files: usize) -> (tempfile::TempDir, HostWorkspace) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new_pack(&dir.path().join("store"));
        store.init_layout().expect("init layout");
        let repo = Arc::new(Repository::new(store));
        let root = dir.path().join("ws");
        let mut ws = HostWorkspace::create(repo, "main", &root, None).expect("create");
        for index in 0..files {
            std::fs::write(
                root.join(format!("file-{index}.txt")),
                format!("body-{index}"),
            )
            .expect("write");
        }
        ws.harvest().expect("harvest");
        ws.commit(&CommitProvenance::default()).expect("commit");
        (dir, ws)
    }

    fn decompose(label: &str, run: impl FnOnce()) {
        reset();
        run();
        eprintln!("SYNC {label}: total={} {:?}", total(), snapshot());
    }

    /// The commit path's sync budget: an unchanged harvest + commit writes
    /// nothing and syncs nothing (the publisher returns the head when the
    /// tree is the head's tree), and a real commit costs one group commit
    /// (data then meta) plus the two workspace metadata halves — five
    /// calls, however many objects the commit appended.
    #[test]
    fn a_commit_costs_five_sync_calls_and_an_unchanged_one_costs_none() {
        let (dir, mut ws) = workspace(32);
        decompose("unchanged harvest + commit", || {
            ws.harvest().expect("harvest");
            ws.commit(&CommitProvenance::default()).expect("commit");
        });
        assert_eq!(
            total(),
            0,
            "nothing changed: no object, no ref, no metadata"
        );

        std::fs::write(dir.path().join("ws/file-0.txt"), b"changed").expect("write");
        decompose("one-file commit", || {
            ws.harvest().expect("harvest");
            ws.commit(&CommitProvenance::default()).expect("commit");
        });
        assert_eq!(count(SyncKind::PackData), 1, "group commit data leg");
        assert_eq!(count(SyncKind::PackMeta), 1, "group commit metadata leg");
        assert_eq!(
            count(SyncKind::WorkspaceFile),
            2,
            "one per store_meta: the apply's cache half, the commit's heads half"
        );
        assert_eq!(
            count(SyncKind::WorkspaceDir),
            2,
            "each store_meta renames and syncs the directory"
        );
        assert_eq!(count(SyncKind::IdxTable), 0, "the table is a cache");
        assert_eq!(total(), 6, "object appends add no sync call");

        // The folded apply+commit path the authority uses writes both
        // halves once: one directory fsync fewer.
        std::fs::write(dir.path().join("ws/file-1.txt"), b"changed too").expect("write");
        decompose("folded apply+commit", || {
            let snapshot = ws.harvest_prepare().expect("prepare");
            let scan = HostWorkspace::harvest_scan(snapshot).expect("scan");
            ws.harvest_apply_and_commit(scan, None, &CommitProvenance::default(), &[])
                .expect("commit");
        });
        assert_eq!(count(SyncKind::WorkspaceFile), 2);
        assert_eq!(count(SyncKind::WorkspaceDir), 1);
        assert_eq!(total(), 5);
    }

    /// A fan-in report write: the appended records ride the group commit,
    /// then the pointer's tmp file and directory are synced.
    #[test]
    fn a_report_write_costs_the_group_commit_and_two_pointer_syncs() {
        let (_dir, ws) = workspace(8);
        let report = FanInReport {
            operation_id: "op-sync".to_string(),
            target_branch: "main".to_string(),
            initial_head: ZERO_HASH,
            final_head: ZERO_HASH,
            conflict_policy: FanInConflictPolicy::Stop,
            provenance: CommitProvenance::default(),
            steps: vec![FanInStep {
                source: "feature".to_string(),
                source_commit: ZERO_HASH,
                status: FanInStepStatus::Pending,
            }],
            status: FanInReportStatus::Running,
        };
        let store = ws.workspace().repository().store();
        decompose("report write", || {
            store.write_fan_in_report(&report).expect("write");
        });
        assert_eq!(count(SyncKind::PackData), 1);
        assert_eq!(count(SyncKind::PackMeta), 1);
        assert_eq!(count(SyncKind::PointerFile), 1);
        assert_eq!(count(SyncKind::PointerDir), 1);
        assert_eq!(total(), 4);
    }
}

//! Host directory workspace: materialize → shell-style edit → harvest →
//! commit roundtrips against a plain directory, plus the guard rails (stale
//! attach, malicious paths, special files, hardlink identity, metadata
//! hygiene).

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentvfs::attrs::{
    attrs_shared, derive_inode_id, derive_special_inode_id, read_attrs_block, read_inode_id,
    write_attrs_block, AttrsBlock,
};
use agentvfs::host_workspace::{HostWorkspace, WorkspaceMeta, WORKSPACE_FORMAT};
use agentvfs::repository::{CommitProvenance, Repository};
use agentvfs::tree_delta::DeltaOp;
use agentvfs::working_tree::{Entry, EntryKind};
use agentvfs::workspace::{Deployment, Workspace};
use agentvfs::{link_count, Hash, ObjectStore, ZERO_HASH};

fn repo(path: &Path) -> Arc<Repository> {
    let store = ObjectStore::new_pack(path);
    store.init_layout().unwrap();
    Arc::new(Repository::new(store))
}

fn create_in(tmp: &Path, name: &str, branch: &str) -> (Arc<Repository>, HostWorkspace) {
    let repo = repo(&tmp.join(format!("{name}.store")));
    let ws = HostWorkspace::create(repo.clone(), branch, &tmp.join(name), None).unwrap();
    (repo, ws)
}

fn root_of(ws: &HostWorkspace) -> PathBuf {
    ws.root().to_path_buf()
}

fn tree_lookup(ws: &HostWorkspace, vpath: &[u8]) -> Option<Entry> {
    ws.workspace().tree().lookup(vpath)
}

fn expect_err<T>(result: io::Result<T>) -> io::Error {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

fn write_disk(root: &Path, rel: &str, data: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, data).unwrap();
}

fn read_disk(root: &Path, rel: &str) -> Vec<u8> {
    std::fs::read(root.join(rel)).unwrap()
}

fn symlink_metadata_mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
}

fn set_mtime_disk(path: &Path, sec: i64, nsec: u32) {
    let times = [
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec as libc::c_long,
        },
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec as libc::c_long,
        },
    ];
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        },
        0,
        "utimensat {path:?}"
    );
}

fn read_mtime_disk(path: &Path) -> (i64, i64) {
    let md = std::fs::symlink_metadata(path).unwrap();
    (md.mtime(), md.mtime_nsec())
}

#[test]
fn harvest_apply_rejects_host_and_workspace_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "host", "main");
    write_disk(&root_of(&ws), "base.txt", b"base");
    ws.commit(&CommitProvenance::default()).unwrap();

    let snapshot = ws.harvest_prepare().unwrap();
    let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
    write_disk(&root_of(&ws), "base.txt", b"changed-after-scan");
    assert_eq!(
        ws.harvest_apply(scan).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    let snapshot = ws.harvest_prepare().unwrap();
    let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
    ws.workspace()
        .write_blob(b"/other.txt", b"overlay")
        .unwrap();
    assert_eq!(
        ws.harvest_apply(scan).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    ws.harvest().unwrap();
}

#[test]
fn harvest_apply_rejects_unborn_delta_change() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "host", "main");
    write_disk(&root_of(&ws), "base.txt", b"base");
    let snapshot = ws.harvest_prepare().unwrap();
    let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
    ws.workspace()
        .write_blob(b"/other.txt", b"overlay")
        .unwrap();
    assert_eq!(
        ws.harvest_apply(scan).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn harvest_apply_rejects_branch_advance() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "host", "main");
    write_disk(&root_of(&ws), "base.txt", b"base");
    ws.commit(&CommitProvenance::default()).unwrap();
    let snapshot = ws.harvest_prepare().unwrap();
    let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
    let other = repo.workspace_attach("main", Deployment::Host).unwrap();
    other.write_blob(b"/advanced.txt", b"advanced").unwrap();
    other.commit(&CommitProvenance::default()).unwrap();
    assert_eq!(
        ws.harvest_apply(scan).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn harvest_apply_rejects_reclaimed_staging_and_retries() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "host", "main");
    write_disk(&root_of(&ws), "base.txt", b"base");
    ws.commit(&CommitProvenance::default()).unwrap();

    let snapshot = ws.harvest_prepare().unwrap();
    let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
    let pending: Vec<_> = repo.store().drain_pending().into_iter().collect();
    repo.store().fsync_pending(&pending).unwrap();
    repo.store().gc(false).unwrap();
    assert_eq!(
        ws.harvest_apply(scan).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    ws.harvest().unwrap();
}

fn op_paths(ops: &[DeltaOp]) -> Vec<String> {
    let mut paths: Vec<String> = ops
        .iter()
        .map(|op| match op {
            DeltaOp::Mkdir { path, .. }
            | DeltaOp::File { path, .. }
            | DeltaOp::Symlink { path, .. }
            | DeltaOp::Delete { path } => path.clone(),
        })
        .collect();
    paths.sort();
    paths
}

fn put_symlink_api(ws: &Workspace, vpath: &[u8], target: &[u8]) {
    let store = ws.store();
    let hash = store.write_blob(target).unwrap();
    let attrs = write_attrs_block(
        store,
        &AttrsBlock {
            xattrs: vec![],
            device: None,
            inode_id: Some(derive_inode_id(&hash, vpath)),
        },
    )
    .unwrap();
    ws.tree().upsert(
        vpath,
        Entry {
            kind: EntryKind::Symlink,
            hash,
            mode: 0o120777,
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            attrs: Some(attrs),
        },
    );
}

/// API-side regular file with the runner's ownership — the entry harvest
/// would capture for a runner-owned file (`Workspace::write_blob` stamps
/// uid/gid 0, which an unprivileged materialize must refuse loudly).
fn put_file_api(ws: &Workspace, vpath: &[u8], data: &[u8]) {
    let store = ws.store();
    let hash = store.write_blob(data).unwrap();
    let attrs = write_attrs_block(
        store,
        &AttrsBlock {
            xattrs: vec![],
            device: None,
            inode_id: Some(derive_inode_id(&hash, vpath)),
        },
    )
    .unwrap();
    ws.tree().upsert(
        vpath,
        Entry {
            kind: EntryKind::Blob,
            hash,
            mode: 0o100644,
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            attrs: Some(attrs),
        },
    );
}

/// Seed a committed base by writing files into the directory directly (the
/// shell-style path), so harvested entries carry the test runner's real
/// uid/gid and materialize→harvest stays churn-free.
fn seed_committed(ws: &mut HostWorkspace, files: &[(&str, &[u8])]) -> Hash {
    for (rel, data) in files {
        write_disk(&root_of(ws), rel, data);
    }
    ws.harvest().unwrap();
    ws.commit(&CommitProvenance::default()).unwrap().commit
}

#[test]
fn roundtrip_shell_edit_harvest_commit_and_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let branch = "workspaces/host/main";
    let (repo_arc, mut ws) = create_in(tmp.path(), "roundtrip", branch);
    let root = root_of(&ws);
    assert_eq!(ws.branch(), branch);
    assert_eq!(ws.root(), root);
    assert_eq!(
        ws.metadata(),
        &WorkspaceMeta {
            format: WORKSPACE_FORMAT,
            branch: branch.to_string(),
            materialized_head: None,
            committed_head: None,
            inode_origins: Vec::new(),
            fingerprints: Vec::new(),
        }
    );
    let st = ws.status().unwrap();
    assert_eq!(st.head, None);
    assert!(!st.stale);
    assert!(st.tree.dirty.is_empty());

    // Plain shell-style edits: nested dirs, arbitrary bytes, an executable.
    write_disk(&root, "hello.txt", b"hello dir");
    write_disk(&root, "sub/nested.bin", &[0u8, 255, 1, 254]);
    std::fs::set_permissions(root.join("hello.txt"), PermissionsExt::from_mode(0o755)).unwrap();

    let report = ws.harvest().unwrap();
    assert_eq!(report.upserted, 3, "{report:?}");
    assert_eq!(report.removed, 0);
    assert_eq!(ws.workspace().read(b"/hello.txt").unwrap(), b"hello dir");
    assert_eq!(
        ws.workspace().read(b"/sub/nested.bin").unwrap(),
        &[0u8, 255, 1, 254]
    );
    assert_eq!(
        op_paths(&ws.workspace().live_diff().unwrap()),
        vec!["/hello.txt", "/sub", "/sub/nested.bin"]
    );

    let published = ws
        .commit(&CommitProvenance::turn_tool("agent", "t", 1, "c1"))
        .unwrap();
    assert_eq!(ws.workspace().head().unwrap(), Some(published.commit));
    assert_eq!(ws.metadata().committed_head, Some(published.commit));
    assert_eq!(ws.metadata().materialized_head, Some(published.commit));

    // Restart: drop every handle, reopen the store, attach the directory.
    drop(ws);
    drop(repo_arc);
    let reopened = repo(&tmp.path().join("roundtrip.store"));
    let mut ws2 = HostWorkspace::attach(reopened.clone(), &root).unwrap();
    assert_eq!(ws2.metadata().committed_head, Some(published.commit));
    assert_eq!(ws2.workspace().read(b"/hello.txt").unwrap(), b"hello dir");
    assert_eq!(
        ws2.workspace().read(b"/sub/nested.bin").unwrap(),
        &[0u8, 255, 1, 254]
    );

    // API-side edit flows back to the directory through materialize.
    put_file_api(ws2.workspace(), b"/api.txt", b"from api");
    ws2.materialize().unwrap();
    assert_eq!(read_disk(&root, "api.txt"), b"from api");
    assert_eq!(
        symlink_metadata_mode(&root.join("api.txt")) & 0o777,
        0o644,
        "materialize applies the entry mode"
    );
    assert_eq!(
        ws2.metadata().materialized_head,
        reopened.store().read_ref(branch).unwrap()
    );
}

#[test]
fn harvest_detects_deletions_and_preserves_base_root() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "deletions", "main");
    seed_committed(
        &mut ws,
        &[
            ("a.txt", b"one"),
            ("b.txt", b"two"),
            ("dir/keep.txt", b"keep"),
        ],
    );
    let root = root_of(&ws);
    let base_root_before = ws.workspace().tree().base_root();

    std::fs::remove_file(root.join("a.txt")).unwrap();
    std::fs::remove_file(root.join("dir/keep.txt")).unwrap();
    write_disk(&root, "b.txt", b"two-edited");

    let report = ws.harvest().unwrap();
    assert_eq!(report.removed, 2, "{report:?}");
    assert_eq!(
        op_paths(&ws.workspace().live_diff().unwrap()),
        vec!["/a.txt", "/b.txt", "/dir/keep.txt"]
    );
    assert!(tree_lookup(&ws, b"/a.txt").is_none());
    assert!(tree_lookup(&ws, b"/dir/keep.txt").is_none());
    assert_eq!(ws.workspace().read(b"/b.txt").unwrap(), b"two-edited");
    assert_eq!(
        ws.workspace().tree().base_root(),
        base_root_before,
        "harvest must never disturb the base identity (commit CAS depends on it)"
    );

    ws.commit(&CommitProvenance::default()).unwrap();
    ws.materialize().unwrap();
    assert!(!root.join("a.txt").exists());
    assert!(!root.join("dir/keep.txt").exists());
    assert!(root.join("dir").is_dir());
    assert_eq!(read_disk(&root, "b.txt"), b"two-edited");
}

#[test]
fn symlink_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "symlink", "main");
    let root = root_of(&ws);
    write_disk(&root, "hello.txt", b"target");
    std::os::unix::fs::symlink("hello.txt", root.join("link")).unwrap();

    ws.harvest().unwrap();
    let entry = tree_lookup(&ws, b"/link").unwrap();
    assert_eq!(entry.kind, EntryKind::Symlink);
    assert_eq!(
        ws.workspace().store().read_blob(&entry.hash).unwrap(),
        b"hello.txt"
    );

    ws.commit(&CommitProvenance::default()).unwrap();

    // A fresh empty directory created against the now-existing branch
    // materializes the head, symlinks included.
    let dir2 = tmp.path().join("symlink-2");
    HostWorkspace::create(repo, "main", &dir2, None).unwrap();
    let md = std::fs::symlink_metadata(dir2.join("link")).unwrap();
    assert!(md.is_symlink());
    assert_eq!(
        std::fs::read_link(dir2.join("link"))
            .unwrap()
            .as_os_str()
            .as_bytes(),
        b"hello.txt"
    );
    assert_eq!(read_disk(&dir2, "hello.txt"), b"target");
}

#[test]
fn non_utf8_paths_survive_the_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "nonutf8", "main");
    let root = root_of(&ws);
    let name = b"bad-\xff\xfe.bin";
    let vpath = b"/bad-\xff\xfe.bin";
    std::fs::write(root.join(std::ffi::OsStr::from_bytes(name)), b"payload").unwrap();

    ws.harvest().unwrap();
    let entry = tree_lookup(&ws, vpath).expect("raw-byte vpath lookup");
    assert_eq!(entry.kind, EntryKind::Blob);
    assert_eq!(ws.workspace().read(vpath).unwrap(), b"payload");

    ws.commit(&CommitProvenance::default()).unwrap();

    let dir2 = tmp.path().join("nonutf8-2");
    HostWorkspace::create(repo, "main", &dir2, None).unwrap();
    let names: Vec<Vec<u8>> = std::fs::read_dir(&dir2)
        .unwrap()
        .map(|e| e.unwrap().file_name().as_bytes().to_vec())
        .collect();
    assert!(
        names.iter().any(|n| n.as_slice() == name),
        "non-UTF-8 name must survive materialization: {names:?}"
    );
    assert_eq!(
        std::fs::read(dir2.join(std::ffi::OsStr::from_bytes(name))).unwrap(),
        b"payload"
    );
}

#[test]
fn harvest_keeps_untouched_paths_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "clean", "main");
    seed_committed(&mut ws, &[("keep/a.txt", b"a"), ("keep/b.txt", b"b")]);
    let root = root_of(&ws);

    write_disk(&root, "keep/a.txt", b"a-edited");
    let report = ws.harvest().unwrap();

    assert_eq!(report.upserted, 1, "{report:?}");
    assert_eq!(report.removed, 0);
    assert_eq!(
        op_paths(&ws.workspace().live_diff().unwrap()),
        vec!["/keep/a.txt"],
        "an untouched sibling must not enter the delta"
    );
    // The untouched sibling still resolves through the base overlay.
    assert_eq!(ws.workspace().read(b"/keep/b.txt").unwrap(), b"b");
}

#[test]
fn stale_attach_wouldblocks_and_refresh_adopts_explicitly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("stale");
    let (repo, mut ws) = create_in(tmp.path(), "stale", "main");
    let h1 = seed_committed(&mut ws, &[("a.txt", b"a")]);

    // Directory-side edit that has NOT been harvested.
    write_disk(&root, "local-edit.txt", b"unharvested");

    // The branch advances through a different workspace handle.
    let other = repo.workspace_attach("main", Deployment::Host).unwrap();
    put_file_api(&other, b"/other.txt", b"advanced");
    let h2 = other.commit(&CommitProvenance::default()).unwrap().commit;
    assert_ne!(h1, h2);

    let err = expect_err(HostWorkspace::attach(repo.clone(), &root));
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
    assert!(
        root.join("local-edit.txt").exists(),
        "a failed attach must not touch the directory"
    );

    // The live (now stale) handle reports the divergence without writing.
    let pending_before = ws.workspace().store().pending_snapshot().len();
    let st = ws.status().unwrap();
    assert!(st.stale);
    assert_eq!(st.head, Some(h2));
    assert_eq!(st.materialized_head, Some(h1));
    assert_eq!(
        ws.workspace().store().pending_snapshot().len(),
        pending_before
    );

    // A stale tree must not materialize, and must not record the advanced
    // head as materialized: refuse before touching the host.
    let err = expect_err(ws.materialize());
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
    assert_eq!(ws.metadata().materialized_head, Some(h1));
    assert!(
        root.join("local-edit.txt").exists(),
        "a refused materialize must not touch the directory"
    );

    // Explicit refresh adopts the new head and discards the directory edit.
    let adopted = ws.refresh().unwrap();
    assert_eq!(adopted, Some(h2));
    assert!(!root.join("local-edit.txt").exists());
    assert_eq!(read_disk(&root, "other.txt"), b"advanced");
    assert_eq!(read_disk(&root, "a.txt"), b"a");
    assert_eq!(ws.metadata().materialized_head, Some(h2));

    // Attach is healthy again.
    let ws2 = HostWorkspace::attach(repo, &root).unwrap();
    assert_eq!(ws2.workspace().read(b"/other.txt").unwrap(), b"advanced");
}

#[test]
fn attach_stale_preserves_directory_until_explicit_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("stale-restart");
    let (repo, mut ws) = create_in(tmp.path(), "stale-restart", "main");
    seed_committed(&mut ws, &[("base.txt", b"base")]);
    write_disk(&root, "local.txt", b"unharvested");

    let other_root = tmp.path().join("other-host");
    let mut other = HostWorkspace::create(repo.clone(), "main", &other_root, None).unwrap();
    write_disk(&other_root, "other.txt", b"advanced");
    other.harvest().unwrap();
    other.commit(&CommitProvenance::default()).unwrap();

    assert_eq!(
        expect_err(HostWorkspace::attach(repo.clone(), &root)).kind(),
        io::ErrorKind::WouldBlock
    );
    let mut stale = HostWorkspace::attach_stale(repo, &root).unwrap();
    assert!(stale.status().unwrap().stale);
    assert!(root.join("local.txt").exists());
    assert!(!root.join("other.txt").exists());
    let advanced_head = stale.workspace().head().unwrap();
    let err = expect_err(stale.harvest_commit(&CommitProvenance::default()));
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
    assert_eq!(stale.workspace().head().unwrap(), advanced_head);
    assert!(root.join("local.txt").exists());

    stale.refresh().unwrap();
    assert!(!root.join("local.txt").exists());
    assert_eq!(read_disk(&root, "other.txt"), b"advanced");
    assert!(!stale.status().unwrap().stale);
}

#[test]
fn discard_drops_uncommitted_tree_and_directory_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "discard", "main");
    let head = seed_committed(&mut ws, &[("a.txt", b"a")]);
    let root = root_of(&ws);

    put_file_api(ws.workspace(), b"/api-draft.txt", b"draft");
    write_disk(&root, "disk-draft.txt", b"draft");

    ws.discard().unwrap();
    assert!(ws.workspace().live_diff().unwrap().is_empty());
    assert!(tree_lookup(&ws, b"/api-draft.txt").is_none());
    assert!(!root.join("api-draft.txt").exists());
    assert!(!root.join("disk-draft.txt").exists());
    assert_eq!(read_disk(&root, "a.txt"), b"a");
    assert_eq!(ws.metadata().materialized_head, Some(head));
}

#[test]
fn malicious_paths_are_rejected_without_touching_the_host() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_root = tmp.path().to_path_buf();
    let (repo, mut ws) = create_in(tmp.path(), "malicious", "main");
    let root = root_of(&ws);
    seed_committed(&mut ws, &[("a.txt", b"a")]);

    let evils: &[&[u8]] = &[
        b"/../evil",
        b"/a/../../evil2",
        b"relative",
        b"/nul\0byte",
        b"/sub/.agentvfs/steal",
    ];
    for vpath in evils {
        // Workspace::write_blob now rejects unsafe vpaths itself; the
        // entries are injected through the tree so the materialize
        // pre-check is what stands between them and the host.
        put_file_api(ws.workspace(), vpath, b"x");
        let err = expect_err(ws.materialize());
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{vpath:?}: {err}");
        assert!(
            !tmp_root.join("evil").exists() && !tmp_root.join("evil2").exists(),
            "no file may appear outside the workspace root"
        );
    }
    assert!(!root.join("sub").exists());
    for vpath in evils {
        ws.workspace().tree().remove(vpath);
    }
    assert!(ws.workspace().live_diff().unwrap().is_empty());

    // Symlink escape on the materialize side: /out is a directory symlink,
    // /out/secret would be written THROUGH it.
    put_symlink_api(ws.workspace(), b"/out", b"../outside");
    put_file_api(ws.workspace(), b"/out/secret", b"x");
    let err = expect_err(ws.materialize());
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(
        err.to_string().contains("file entry /out is an ancestor"),
        "a symlink entry with a child is refused structurally: {err}"
    );
    assert!(!tmp_root.join("outside").exists());
    ws.workspace().tree().remove(b"/out");
    ws.workspace().tree().remove(b"/out/secret");

    // Symlink escape on the harvest side: directory symlinks are recorded
    // but never descended, so files behind them stay outside the tree.
    std::fs::create_dir(tmp_root.join("outside")).unwrap();
    std::os::unix::fs::symlink("..", root.join("out")).unwrap();
    std::fs::write(tmp_root.join("outside/escape.txt"), b"escaped").unwrap();
    std::fs::write(root.join("out/escape2.txt"), b"escaped2").unwrap();
    let report = ws.harvest().unwrap();
    assert!(report.upserted >= 1, "{report:?}");
    let link = tree_lookup(&ws, b"/out").unwrap();
    assert_eq!(link.kind, EntryKind::Symlink);
    assert!(tree_lookup(&ws, b"/out/escape.txt").is_none());
    assert!(tree_lookup(&ws, b"/out/escape2.txt").is_none());
    assert!(
        ws.workspace().read(b"/out/escape2.txt").is_err(),
        "the harvest must not ingest through a directory symlink"
    );

    ws.commit(&CommitProvenance::default()).unwrap();
    let dir2 = tmp.path().join("malicious-2");
    HostWorkspace::create(repo, "main", &dir2, None).unwrap();
    assert!(std::fs::symlink_metadata(dir2.join("out"))
        .unwrap()
        .is_symlink());
}

#[test]
fn special_files_fail_loudly_in_both_directions() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "special", "main");
    let root = root_of(&ws);

    // A fifo on disk is a loud harvest failure.
    let fifo = root.join("pipe");
    let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
    let err = expect_err(ws.harvest());
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("fifo"), "{err}");

    // A device node in the tree is a loud materialize failure.
    let store = ws.workspace().store();
    let attrs = write_attrs_block(
        store,
        &AttrsBlock {
            xattrs: vec![],
            device: Some((1, 3)),
            inode_id: Some(derive_special_inode_id(libc::S_IFCHR, b"/devnode")),
        },
    )
    .unwrap();
    ws.workspace().tree().upsert(
        b"/devnode",
        Entry {
            kind: EntryKind::Device,
            hash: ZERO_HASH,
            mode: 0o020600,
            uid: 0,
            gid: 0,
            attrs: Some(attrs),
        },
    );
    let err = expect_err(ws.materialize());
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("special file"), "{err}");
    assert!(!root.join("devnode").exists());
}

#[test]
fn unix_socket_nodes_roundtrip_without_listener_state() {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "socket", "main");
    let root = root_of(&ws);
    let socket = root.join("agent.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o640)).unwrap();
    set_mtime_disk(&socket, 123456, 789);
    ws.harvest().unwrap();
    ws.commit(&CommitProvenance::default()).unwrap();
    drop(listener);

    ws.refresh().unwrap();
    let metadata = std::fs::symlink_metadata(&socket).unwrap();
    assert!(metadata.file_type().is_socket());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
    assert_eq!(read_mtime_disk(&socket), (123456, 789));
    assert!(UnixStream::connect(&socket).is_err());
    ws.harvest().unwrap();
}

#[test]
fn hardlink_identity_is_preserved_not_split() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "hardlink", "main");
    let root = root_of(&ws);

    write_disk(&root, "group-a", b"shared content");
    std::fs::hard_link(root.join("group-a"), root.join("group-b")).unwrap();
    // Two independent files with identical content must stay independent.
    write_disk(&root, "solo-a", b"solo content");
    write_disk(&root, "solo-b", b"solo content");

    ws.harvest().unwrap();
    let store = ws.workspace().store();
    assert_eq!(
        link_count(ws.workspace().tree(), store, b"/group-a").unwrap(),
        2
    );
    assert_eq!(
        link_count(ws.workspace().tree(), store, b"/solo-a").unwrap(),
        1
    );
    let a = tree_lookup(&ws, b"/group-a").unwrap();
    let b = tree_lookup(&ws, b"/group-b").unwrap();
    let id_a = read_inode_id(store, &a).unwrap().expect("minted id");
    assert_eq!(read_inode_id(store, &b).unwrap(), Some(id_a));
    let block_a = read_attrs_block(store, &a.attrs.unwrap()).unwrap();
    assert!(
        attrs_shared(&block_a),
        "multi-member groups carry the shared marker"
    );
    let solo_a = tree_lookup(&ws, b"/solo-a").unwrap();
    let solo_b = tree_lookup(&ws, b"/solo-b").unwrap();
    assert_ne!(
        read_inode_id(store, &solo_a).unwrap(),
        read_inode_id(store, &solo_b).unwrap(),
        "identical content must not be conflated into one identity"
    );

    ws.commit(&CommitProvenance::default()).unwrap();

    // Materialize re-links the group: one inode, two names.
    let dir2 = tmp.path().join("hardlink-2");
    let mut ws2 = HostWorkspace::create(repo, "main", &dir2, None).unwrap();
    let ino_a = std::fs::symlink_metadata(dir2.join("group-a"))
        .unwrap()
        .ino();
    let md_b = std::fs::symlink_metadata(dir2.join("group-b")).unwrap();
    assert_eq!(md_b.ino(), ino_a, "materialize must hardlink the group");
    assert_eq!(md_b.nlink(), 2);

    // Shell-style edit of the group (one write through one name), then a
    // re-harvest keeps the group whole under a fresh shared identity.
    write_disk(&dir2, "group-a", b"edited through a");
    let report = ws2.harvest().unwrap();
    assert_eq!(report.upserted, 2, "{report:?}");
    assert_eq!(
        ws2.workspace().read(b"/group-b").unwrap(),
        b"edited through a"
    );
    let store2 = ws2.workspace().store();
    let a2 = tree_lookup(&ws2, b"/group-a").unwrap();
    let b2 = tree_lookup(&ws2, b"/group-b").unwrap();
    assert_eq!(a2, b2, "both members must carry the group entry");
    let id2 = read_inode_id(store2, &a2).unwrap().expect("minted id");
    assert_eq!(read_inode_id(store2, &b2).unwrap(), Some(id2));
    assert_eq!(
        link_count(ws2.workspace().tree(), store2, b"/group-a").unwrap(),
        2
    );
}

#[test]
fn mode_uid_gid_and_xattrs_survive_the_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "attrs", "main");
    let root = root_of(&ws);

    write_disk(&root, "script.sh", b"#!/bin/sh\n");
    std::fs::set_permissions(root.join("script.sh"), PermissionsExt::from_mode(0o750)).unwrap();
    xattr::set(root.join("script.sh"), "user.test", b"value-1").unwrap();
    std::fs::create_dir(root.join("docs")).unwrap();
    std::fs::set_permissions(root.join("docs"), PermissionsExt::from_mode(0o700)).unwrap();

    ws.harvest().unwrap();
    let entry = tree_lookup(&ws, b"/script.sh").unwrap();
    assert_eq!(entry.mode, 0o100750);
    assert_eq!(entry.uid, unsafe { libc::geteuid() });
    assert_eq!(entry.gid, unsafe { libc::getegid() });
    let block = read_attrs_block(ws.workspace().store(), &entry.attrs.unwrap()).unwrap();
    assert_eq!(
        block
            .xattrs
            .iter()
            .find(|(n, _)| n.as_slice() == b"user.test")
            .map(|(_, v)| v.as_slice()),
        Some(b"value-1".as_slice()),
        "user xattrs survive harvest"
    );
    let mtime = block
        .xattrs
        .iter()
        .find(|(n, _)| n.as_slice() == b"agentvfs.mtime")
        .map(|(_, v)| v.as_slice())
        .expect("harvest stamps agentvfs.mtime");
    assert_eq!(mtime.len(), 12, "sec i64 LE || nsec u32 LE");
    let docs = tree_lookup(&ws, b"/docs").unwrap();
    assert_eq!(docs.kind, EntryKind::Tree);
    assert_eq!(docs.mode, 0o040700);

    ws.commit(&CommitProvenance::default()).unwrap();

    let dir2 = tmp.path().join("attrs-2");
    let mut ws2 = HostWorkspace::create(repo, "main", &dir2, None).unwrap();
    assert_eq!(
        symlink_metadata_mode(&dir2.join("script.sh")) & 0o7777,
        0o750
    );
    assert_eq!(
        xattr::get(dir2.join("script.sh"), "user.test")
            .unwrap()
            .unwrap(),
        b"value-1"
    );
    assert_eq!(symlink_metadata_mode(&dir2.join("docs")) & 0o7777, 0o700);
    // Reserved agentvfs.* names never materialize as on-disk xattrs.
    let names: Vec<Vec<u8>> = xattr::list(dir2.join("script.sh"))
        .unwrap()
        .map(|n| n.as_bytes().to_vec())
        .collect();
    assert!(
        names.iter().all(|n| !n.starts_with(b"agentvfs.")),
        "reserved names must stay off disk: {names:?}"
    );
    assert!(names.contains(&b"user.test".to_vec()), "{names:?}");

    let entry = tree_lookup(&ws2, b"/script.sh").unwrap();
    let mut block = read_attrs_block(ws2.workspace().store(), &entry.attrs.unwrap()).unwrap();
    block
        .xattrs
        .retain(|(name, _)| name.as_slice() != b"user.test");
    let attrs = write_attrs_block(ws2.workspace().store(), &block).unwrap();
    ws2.workspace().tree().upsert(
        b"/script.sh",
        Entry {
            attrs: Some(attrs),
            ..entry
        },
    );
    ws2.materialize().unwrap();
    assert!(
        xattr::get(dir2.join("script.sh"), "user.test")
            .unwrap()
            .is_none(),
        "materialize must remove xattrs absent from the target entry"
    );
}

#[test]
fn mtime_roundtrip_and_stable_reharvest() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "mtime", "main");
    let root = root_of(&ws);
    write_disk(&root, "f.txt", b"file");
    write_disk(&root, "d/inner.txt", b"inner");
    std::os::unix::fs::symlink("f.txt", root.join("s")).unwrap();
    set_mtime_disk(&root.join("f.txt"), 1_600_000_000, 123_456_789);
    set_mtime_disk(&root.join("d"), 1_700_000_001, 42);
    set_mtime_disk(&root.join("d/inner.txt"), 1_555_555_555, 999);
    set_mtime_disk(&root.join("s"), 1_500_000_002, 987_654_321);

    let report = ws.harvest().unwrap();
    assert_eq!(report.upserted, 4, "{report:?}");
    for (vpath, sec, nsec) in [
        (b"/f.txt".as_slice(), 1_600_000_000i64, 123_456_789u32),
        (b"/d", 1_700_000_001, 42),
        (b"/d/inner.txt", 1_555_555_555, 999),
        (b"/s", 1_500_000_002, 987_654_321),
    ] {
        let entry = tree_lookup(&ws, vpath).unwrap();
        let block = read_attrs_block(ws.workspace().store(), &entry.attrs.unwrap()).unwrap();
        let raw = block
            .xattrs
            .iter()
            .find(|(n, _)| n.as_slice() == b"agentvfs.mtime")
            .map(|(_, v)| v.as_slice())
            .unwrap_or_else(|| panic!("{vpath:?} carries no mtime record"));
        assert_eq!(raw.len(), 12, "{vpath:?}");
        assert_eq!(
            i64::from_le_bytes(raw[..8].try_into().unwrap()),
            sec,
            "{vpath:?}"
        );
        assert_eq!(
            u32::from_le_bytes(raw[8..].try_into().unwrap()),
            nsec,
            "{vpath:?}"
        );
    }
    ws.commit(&CommitProvenance::default()).unwrap();

    // The directory was never materialized: its mtimes are untouched.
    assert_eq!(
        read_mtime_disk(&root.join("f.txt")),
        (1_600_000_000, 123_456_789)
    );
    // A re-harvest over unchanged disk state (mtimes included) merges nothing.
    let report = ws.harvest().unwrap();
    assert_eq!((report.upserted, report.removed), (0, 0), "{report:?}");

    // Materialize restores sec AND nsec for files, symlinks, and dirs —
    // dirs last, so the children writes do not win.
    let dir2 = tmp.path().join("mtime-2");
    let mut ws2 = HostWorkspace::create(repo, "main", &dir2, None).unwrap();
    assert_eq!(
        read_mtime_disk(&dir2.join("f.txt")),
        (1_600_000_000, 123_456_789)
    );
    assert_eq!(read_mtime_disk(&dir2.join("d")), (1_700_000_001, 42));
    assert_eq!(
        read_mtime_disk(&dir2.join("d/inner.txt")),
        (1_555_555_555, 999)
    );
    assert_eq!(
        read_mtime_disk(&dir2.join("s")),
        (1_500_000_002, 987_654_321)
    );

    // And the restored state re-harvests clean: mtime round-trips exactly.
    let report = ws2.harvest().unwrap();
    assert_eq!((report.upserted, report.removed), (0, 0), "{report:?}");
}

#[test]
fn harvest_commit_publishes_and_records_both_heads() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "hcommit", "main");
    let root = root_of(&ws);
    write_disk(&root, "a.txt", b"a");
    write_disk(&root, "b.txt", b"b");

    let (report, published) = ws
        .harvest_commit(&CommitProvenance::turn_tool("agent", "t", 2, "c"))
        .unwrap();
    assert_eq!(report.upserted, 2, "{report:?}");
    assert_eq!(report.removed, 0);
    assert_eq!(ws.workspace().head().unwrap(), Some(published.commit));
    assert_eq!(ws.metadata().materialized_head, Some(published.commit));
    assert_eq!(ws.metadata().committed_head, Some(published.commit));
    assert!(ws.workspace().live_diff().unwrap().is_empty());
    assert_eq!(read_disk(&root, "a.txt"), b"a");
}

#[test]
fn materialize_fails_loudly_when_ownership_cannot_be_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "rootless", "main");
    seed_committed(&mut ws, &[("a.txt", b"a")]);

    // Workspace::write_blob stamps uid/gid 0 — an ownership an
    // unprivileged caller cannot put on a file. Materialize must refuse
    // loudly instead of silently writing it with the caller's own ids.
    ws.workspace().write_blob(b"/rootless.txt", b"x").unwrap();
    let err = expect_err(ws.materialize());
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    assert!(
        err.to_string().contains("cannot preserve ownership"),
        "{err}"
    );
}

#[test]
fn create_guards_reject_unusable_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("guards.store"));

    // A non-empty directory without metadata.
    let plain = tmp.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(plain.join("junk"), b"x").unwrap();
    let err = expect_err(HostWorkspace::create(repo.clone(), "main", &plain, None));
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");

    // Corrupt metadata is refused, never clobbered.
    let corrupt = tmp.path().join("corrupt");
    std::fs::create_dir_all(corrupt.join(".agentvfs")).unwrap();
    std::fs::write(corrupt.join(".agentvfs/workspace.json"), b"{not json").unwrap();
    let err = expect_err(HostWorkspace::attach(repo.clone(), &corrupt));
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    let err = expect_err(HostWorkspace::create(repo.clone(), "main", &corrupt, None));
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert_eq!(
        std::fs::read(corrupt.join(".agentvfs/workspace.json")).unwrap(),
        b"{not json",
        "the corrupt file must not be overwritten"
    );

    // Valid metadata + a different branch argument.
    let seeded = tmp.path().join("seeded");
    let mut ws = HostWorkspace::create(repo.clone(), "main", &seeded, None).unwrap();
    seed_committed(&mut ws, &[("seeded.txt", b"seeded")]);
    let err = expect_err(HostWorkspace::create(repo.clone(), "other", &seeded, None));
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    // …and valid metadata with the SAME branch behaves like attach.
    let again = HostWorkspace::create(repo.clone(), "main", &seeded, None).unwrap();
    assert_eq!(again.workspace().read(b"/seeded.txt").unwrap(), b"seeded");

    // `from` must match an existing branch head.
    let from_dir = tmp.path().join("from-dir");
    let err = expect_err(HostWorkspace::create(
        repo.clone(),
        "main",
        &from_dir,
        Some(Hash([9; 32])),
    ));
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

    // Deleting the branch leaves the metadata pointing at a missing ref.
    repo.branch_delete("main").unwrap();
    let err = expect_err(HostWorkspace::attach(repo, &seeded));
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
}

#[test]
fn checkout_moves_the_branch_and_the_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "checkout", "main");
    let root = root_of(&ws);
    let h1 = seed_committed(&mut ws, &[("a.txt", b"a")]);

    let other = repo.workspace_attach("main", Deployment::Host).unwrap();
    put_file_api(&other, b"/other.txt", b"advanced");
    let h2 = other.commit(&CommitProvenance::default()).unwrap().commit;
    assert_ne!(h1, h2);

    // The directory is stale; checkout explicitly re-points everything.
    ws.checkout(&h1).unwrap();
    assert_eq!(ws.workspace().head().unwrap(), Some(h1));
    assert_eq!(ws.metadata().committed_head, Some(h1));
    assert_eq!(ws.metadata().materialized_head, Some(h1));
    assert_eq!(read_disk(&root, "a.txt"), b"a");
    assert!(!root.join("other.txt").exists());
    let st = ws.status().unwrap();
    assert!(!st.stale);

    // Work continues normally: the commit CAS accepts the checked-out base.
    write_disk(&root, "next.txt", b"next");
    ws.harvest().unwrap();
    let h3 = ws.commit(&CommitProvenance::default()).unwrap().commit;
    assert_ne!(h3, h1);
    assert_eq!(ws.metadata().committed_head, Some(h3));
}

#[test]
fn status_is_read_only_and_harvest_status_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "status", "main");
    seed_committed(&mut ws, &[("a.txt", b"a")]);
    let root = root_of(&ws);
    let meta_path = root.join(".agentvfs/workspace.json");
    let meta_before = std::fs::read(&meta_path).unwrap();
    let pending_before = ws.workspace().store().pending_snapshot().len();

    ws.status().unwrap();
    ws.status().unwrap();
    assert_eq!(
        ws.workspace().store().pending_snapshot().len(),
        pending_before,
        "status must not write objects"
    );
    assert_eq!(std::fs::read(&meta_path).unwrap(), meta_before);

    // Directory-side changes are invisible to the read-only status.
    write_disk(&root, "b.txt", b"b");
    let st = ws.status().unwrap();
    assert!(st.tree.dirty.is_empty(), "{st:?}");

    // The honestly named variant harvests (writes) first, then reports.
    let st = ws.harvest_status().unwrap();
    assert_eq!(op_paths(&st.tree.dirty), vec!["/b.txt"]);
    assert!(
        ws.workspace().store().pending_snapshot().len() > pending_before,
        "harvest_status wrote new objects (it is not a zero-write status)"
    );
}

#[test]
fn same_path_replacement_and_new_hardlink_share_one_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "replace-and-link", "main");
    let root = root_of(&ws);
    write_disk(&root, "a.txt", b"before");
    ws.harvest_commit(&CommitProvenance::default()).unwrap();
    let old_inode = read_inode_id(
        ws.workspace().store(),
        &tree_lookup(&ws, b"/a.txt").unwrap(),
    )
    .unwrap()
    .unwrap();

    write_disk(&root, "a.txt", b"after");
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    ws.harvest().unwrap();
    let store = ws.workspace().store();
    let a = tree_lookup(&ws, b"/a.txt").unwrap();
    let b = tree_lookup(&ws, b"/b.txt").unwrap();
    let new_inode = read_inode_id(store, &a).unwrap().unwrap();
    assert_eq!(new_inode, old_inode);
    assert_eq!(read_inode_id(store, &b).unwrap(), Some(old_inode));
}

#[test]
fn first_harvest_after_materialize_preserves_rename_and_independent_inodes() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "cold-rename", "main");
    let head = {
        let root = root_of(&ws);
        write_disk(&root, "old.txt", b"before");
        write_disk(&root, "other.txt", b"independent");
        seed_committed(&mut ws, &[])
    };
    let old_inode = read_inode_id(
        ws.workspace().store(),
        &tree_lookup(&ws, b"/old.txt").unwrap(),
    )
    .unwrap()
    .unwrap();
    let other_inode = read_inode_id(
        ws.workspace().store(),
        &tree_lookup(&ws, b"/other.txt").unwrap(),
    )
    .unwrap()
    .unwrap();
    assert_ne!(old_inode, other_inode);

    let root = tmp.path().join("cold-rename-restored");
    let mut restored = HostWorkspace::create(repo, "main", &root, Some(head)).unwrap();
    // materialize records the post-write fingerprints, so the first harvest
    // after it reuses the tree entries instead of re-reading every file.
    assert!(!restored.metadata().fingerprints.is_empty());
    std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
    restored.harvest().unwrap();
    let store = restored.workspace().store();
    assert_eq!(
        read_inode_id(store, &tree_lookup(&restored, b"/new.txt").unwrap()).unwrap(),
        Some(old_inode)
    );
    assert_eq!(
        read_inode_id(store, &tree_lookup(&restored, b"/other.txt").unwrap()).unwrap(),
        Some(other_inode)
    );
    restored.materialize().unwrap();
    assert_eq!(std::fs::symlink_metadata(root.join("new.txt")).unwrap().nlink(), 1);
    assert_eq!(std::fs::symlink_metadata(root.join("other.txt")).unwrap().nlink(), 1);
}

#[test]
fn rename_and_edit_preserves_inode_identity_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "rename-identity", "main");
    let root = root_of(&ws);
    write_disk(&root, "old.txt", b"before");
    ws.harvest_commit(&CommitProvenance::default()).unwrap();
    let old_entry = tree_lookup(&ws, b"/old.txt").unwrap();
    let old_inode = read_inode_id(ws.workspace().store(), &old_entry)
        .unwrap()
        .unwrap();
    drop(ws);

    let mut ws = HostWorkspace::attach(repo.clone(), &root).unwrap();
    std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
    write_disk(&root, "new.txt", b"after");
    ws.harvest().unwrap();
    let new_entry = tree_lookup(&ws, b"/new.txt").unwrap();
    let new_inode = read_inode_id(ws.workspace().store(), &new_entry)
        .unwrap()
        .unwrap();
    assert_eq!(new_inode, old_inode);
    assert!(!ws.metadata().inode_origins.is_empty());
    let origins = ws.metadata().inode_origins.clone();
    drop(ws);

    let ws = HostWorkspace::attach(repo, &root).unwrap();
    assert_eq!(ws.metadata().inode_origins, origins);
}

// ---------------------------------------------------------------------------
// Harvest content cache (persisted per-path stat fingerprints)
// ---------------------------------------------------------------------------

/// The cache's central trust boundary: a rewrite that preserves size and
/// restores the old mtime must still be captured (ctime moves), across a
/// drop+attach restart where the cache comes from the persisted metadata.
#[test]
fn harvest_cache_catches_same_size_same_mtime_rewrite_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "cache-ctime", "main");
    let root = root_of(&ws);
    write_disk(&root, "f.txt", b"aaaa");
    ws.harvest_commit(&CommitProvenance::default()).unwrap();
    let (old_sec, old_nsec) = read_mtime_disk(&root.join("f.txt"));
    drop(ws);

    // Restart: the cache attaches from the persisted metadata.
    let mut ws = HostWorkspace::attach(repo.clone(), &root).unwrap();
    assert!(
        !ws.metadata().fingerprints.is_empty(),
        "the commit must persist harvest fingerprints"
    );

    // Land the rewrite in a later kernel timestamp tick than the recorded
    // ctime, then restore the old mtime — the classic same-size stealth edit.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_disk(&root, "f.txt", b"bbbb");
    set_mtime_disk(&root.join("f.txt"), old_sec, old_nsec as u32);

    let report = ws.harvest().unwrap();
    assert_eq!(
        report.upserted, 1,
        "same-size, restored-mtime rewrite must be caught: {report:?}"
    );
    assert_eq!(ws.workspace().read(b"/f.txt").unwrap(), b"bbbb");

    // The re-recorded cache is coherent: an immediate re-harvest is clean.
    let report = ws.harvest().unwrap();
    assert_eq!((report.upserted, report.removed), (0, 0), "{report:?}");
}

/// No-modification restart: the warm harvest upserts nothing, and the
/// fingerprints survive the restart boundary in
/// `.agentvfs/workspace.cache.json`.
#[test]
fn harvest_cache_persists_across_restart_and_stays_clean_without_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "cache-restart", "main");
    let root = root_of(&ws);
    seed_committed(
        &mut ws,
        &[("a.txt", b"one"), ("sub/c.txt", b"two")],
    );
    drop(ws);

    let mut ws = HostWorkspace::attach(repo.clone(), &root).unwrap();
    assert!(!ws.metadata().fingerprints.is_empty());
    let report = ws.harvest().unwrap();
    assert_eq!((report.upserted, report.removed), (0, 0), "{report:?}");
    let fingerprints = ws.metadata().fingerprints.clone();
    let heads = std::fs::read_to_string(root.join(".agentvfs/workspace.json")).unwrap();
    assert!(
        !heads.contains("\"fingerprints\"") && !heads.contains("\"inode_origins\""),
        "the per-path cache must stay out of the heads file: {heads}"
    );
    assert!(
        std::fs::read_to_string(root.join(".agentvfs/workspace.cache.json"))
            .unwrap()
            .contains("\"fingerprints\""),
        "the fingerprints must be persisted, not just in-memory"
    );
    drop(ws);

    let mut ws = HostWorkspace::attach(repo, &root).unwrap();
    assert_eq!(ws.metadata().fingerprints, fingerprints);
    let report = ws.harvest().unwrap();
    assert_eq!((report.upserted, report.removed), (0, 0), "{report:?}");
}

/// A commit moves only the two heads, so it must rewrite `workspace.json`
/// and leave the per-path cache file exactly as it was — same inode, same
/// bytes. Before the split a commit rewrote every fingerprint with it.
#[test]
fn a_heads_only_commit_leaves_the_per_path_cache_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "heads-only", "main");
    let root = root_of(&ws);
    for i in 0..20u32 {
        write_disk(&root, &format!("f{i}.txt"), format!("body {i}").as_bytes());
    }
    ws.harvest().unwrap();
    ws.commit(&CommitProvenance::default()).unwrap();

    let heads = root.join(".agentvfs/workspace.json");
    let cache = root.join(".agentvfs/workspace.cache.json");
    let before = std::fs::metadata(&cache).unwrap();
    let bytes_before = std::fs::read(&cache).unwrap();
    assert!(
        bytes_before.len() > 1024,
        "the cache must carry 20 fingerprints, got {} bytes",
        bytes_before.len()
    );
    assert!(
        std::fs::metadata(&heads).unwrap().len() < 512,
        "the heads file must stay tiny"
    );

    // An API-only edit: the directory, and so every fingerprint, is untouched.
    put_file_api(ws.workspace(), b"/api.txt", b"api");
    let published = ws.commit(&CommitProvenance::default()).unwrap();
    assert_eq!(ws.metadata().committed_head, Some(published.commit));

    let after = std::fs::metadata(&cache).unwrap();
    assert_eq!(
        after.ino(),
        before.ino(),
        "a heads-only commit must not rewrite the cache"
    );
    assert_eq!(std::fs::read(&cache).unwrap(), bytes_before);
}

/// Metadata written before the split carries the arrays inline in
/// `workspace.json`; it must still load, and the next metadata write moves
/// them into the cache file.
#[test]
fn inline_metadata_from_before_the_split_still_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "inline-meta", "main");
    let root = root_of(&ws);
    seed_committed(&mut ws, &[("a.txt", b"one"), ("sub/c.txt", b"two")]);
    let fingerprints = ws.metadata().fingerprints.clone();
    assert!(!fingerprints.is_empty());
    drop(ws);

    // Rebuild the pre-split single file: the heads plus the arrays inline.
    let heads = std::fs::read_to_string(root.join(".agentvfs/workspace.json")).unwrap();
    let cache = std::fs::read_to_string(root.join(".agentvfs/workspace.cache.json")).unwrap();
    let inline = format!(
        "{},{}",
        heads.trim_end().trim_end_matches('}'),
        cache.trim_start().trim_start_matches('{')
    );
    std::fs::write(root.join(".agentvfs/workspace.json"), &inline).unwrap();
    std::fs::remove_file(root.join(".agentvfs/workspace.cache.json")).unwrap();

    let mut ws = HostWorkspace::attach(repo, &root).unwrap();
    assert_eq!(ws.metadata().fingerprints, fingerprints);
    let report = ws.harvest().unwrap();
    assert_eq!(
        (report.upserted, report.removed),
        (0, 0),
        "the inline cache must still hit: {report:?}"
    );
    let heads = std::fs::read_to_string(root.join(".agentvfs/workspace.json")).unwrap();
    assert!(!heads.contains("\"fingerprints\""), "{heads}");
    assert!(
        std::fs::read_to_string(root.join(".agentvfs/workspace.cache.json"))
            .unwrap()
            .contains("\"fingerprints\"")
    );
}

/// chmod, xattr changes, hardlink creation, and rename must each take the
/// full path (fingerprint mismatch) without breaking inode identity.
#[test]
fn harvest_cache_preserves_inode_identity_across_chmod_xattr_hardlink_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "cache-identity", "main");
    let root = root_of(&ws);
    write_disk(&root, "a.txt", b"payload");
    ws.harvest_commit(&CommitProvenance::default()).unwrap();
    let id_before = read_inode_id(ws.workspace().store(), &tree_lookup(&ws, b"/a.txt").unwrap())
        .unwrap()
        .expect("minted id");
    drop(ws);

    let mut ws = HostWorkspace::attach(repo, &root).unwrap();

    // chmod: mode is part of the fingerprint.
    std::fs::set_permissions(root.join("a.txt"), PermissionsExt::from_mode(0o600)).unwrap();
    let report = ws.harvest().unwrap();
    assert_eq!(report.upserted, 1, "{report:?}");
    let store = ws.workspace().store();
    let entry = tree_lookup(&ws, b"/a.txt").unwrap();
    assert_eq!(entry.mode, 0o100600);
    assert_eq!(read_inode_id(store, &entry).unwrap(), Some(id_before));

    // xattr: ctime moves even though size/mtime stay.
    xattr::set(root.join("a.txt"), "user.cache", b"1").unwrap();
    let report = ws.harvest().unwrap();
    assert_eq!(report.upserted, 1, "{report:?}");
    let store = ws.workspace().store();
    let entry = tree_lookup(&ws, b"/a.txt").unwrap();
    let block = read_attrs_block(store, &entry.attrs.unwrap()).unwrap();
    assert_eq!(
        block
            .xattrs
            .iter()
            .find(|(n, _)| n.as_slice() == b"user.cache")
            .map(|(_, v)| v.as_slice()),
        Some(b"1".as_slice()),
        "the xattr change must be captured"
    );
    assert_eq!(read_inode_id(store, &entry).unwrap(), Some(id_before));

    // Hardlink: the new path has no fingerprint and the old one's nlink
    // moved; the group must stay one identity with the shared marker.
    std::fs::hard_link(root.join("a.txt"), root.join("a-link")).unwrap();
    let report = ws.harvest().unwrap();
    assert_eq!(
        report.upserted, 3,
        "a-link plus the shared-marker restamp: {report:?}"
    );
    let store = ws.workspace().store();
    let a = tree_lookup(&ws, b"/a.txt").unwrap();
    let b = tree_lookup(&ws, b"/a-link").unwrap();
    assert_eq!(read_inode_id(store, &a).unwrap(), Some(id_before));
    assert_eq!(read_inode_id(store, &b).unwrap(), Some(id_before));
    assert!(
        attrs_shared(&read_attrs_block(store, &a.attrs.unwrap()).unwrap()),
        "the group must carry the shared marker"
    );
    assert_eq!(link_count(ws.workspace().tree(), store, b"/a.txt").unwrap(), 2);

    // Rename: the id travels with the inode, not the path.
    std::fs::rename(root.join("a.txt"), root.join("a-moved")).unwrap();
    let report = ws.harvest().unwrap();
    assert_eq!((report.upserted, report.removed), (1, 1), "{report:?}");
    let store = ws.workspace().store();
    assert!(tree_lookup(&ws, b"/a.txt").is_none());
    let moved = tree_lookup(&ws, b"/a-moved").unwrap();
    assert_eq!(read_inode_id(store, &moved).unwrap(), Some(id_before));
}

/// A fingerprint whose stat still matches but whose tree entry is gone (or
/// unusable) must take the FULL read path and re-ingest the real bytes —
/// never fabricate a zero-length blob from the skipped read.
#[test]
fn harvest_cache_without_tree_entry_full_scans_instead_of_empty_blob() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "cache-missing-entry", "main");
    let root = root_of(&ws);
    write_disk(&root, "a.txt", b"payload");
    ws.harvest_commit(&CommitProvenance::default()).unwrap();
    drop(ws);

    let mut ws = HostWorkspace::attach(repo, &root).unwrap();
    assert!(!ws.metadata().fingerprints.is_empty());
    // Out-of-band overlay removal: disk and fingerprint stay in sync, but
    // there is no live tree entry to reuse for this path.
    ws.workspace().tree().remove(b"/a.txt");

    let report = ws.harvest().unwrap();
    assert_eq!((report.upserted, report.removed), (1, 0), "{report:?}");
    assert_eq!(ws.workspace().read(b"/a.txt").unwrap(), b"payload");
    let entry = tree_lookup(&ws, b"/a.txt").unwrap();
    assert_eq!(entry.kind, EntryKind::Blob);
    assert_eq!(
        ws.workspace().store().read_blob(&entry.hash).unwrap(),
        b"payload",
        "the re-harvested entry must hash the real bytes, not an empty blob"
    );
}

// ---------------------------------------------------------------------------
// Bounded-parallel apply revalidation (AGENTVFS_HARVEST_VALIDATE_THREADS)
// ---------------------------------------------------------------------------

/// The apply revalidation reads only the filesystem, so its worker count must
/// not change the outcome. Restores the variable on drop so a failing assert
/// cannot leak a thread count into sibling tests.
struct ValidateThreadsGuard(&'static str);

impl ValidateThreadsGuard {
    fn set(value: &str) -> Self {
        std::env::set_var("AGENTVFS_HARVEST_VALIDATE_THREADS", value);
        Self("AGENTVFS_HARVEST_VALIDATE_THREADS")
    }
}

impl Drop for ValidateThreadsGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.0);
    }
}

/// Seeds `count` files at the root (>32 so the apply revalidation takes the
/// parallel path at its default) and commits them.
fn seed_many_committed(ws: &mut HostWorkspace, count: usize) -> Hash {
    for index in 0..count {
        write_disk(
            &root_of(ws),
            &format!("f{index:03}.txt"),
            format!("content-{index}").as_bytes(),
        );
    }
    ws.harvest_commit(&CommitProvenance::default()).unwrap().1.commit
}

/// Content identity of the live tree: kind/hash/mode per path. The mtime
/// attrs record is deliberately excluded — it differs across directories by
/// construction (separate inodes, separate mtimes).
fn content_entries(ws: &HostWorkspace) -> BTreeMap<String, (EntryKind, Hash, u32)> {
    let mut out = BTreeMap::new();
    ws.workspace()
        .tree()
        .try_for_each(&mut |path, entry| {
            if entry.kind != EntryKind::Tree {
                out.insert(
                    String::from_utf8_lossy(path).into_owned(),
                    (entry.kind, entry.hash, entry.mode),
                );
            }
        })
        .unwrap();
    out
}

fn apply_identical_edits(root: &Path) {
    std::fs::write(root.join("f000.txt"), b"edited-000").unwrap();
    std::fs::write(root.join("f039.txt"), b"edited-039").unwrap();
    std::fs::write(root.join("new.txt"), b"added").unwrap();
    std::fs::remove_file(root.join("f017.txt")).unwrap();
}

/// A 40-path harvest applied under 16 workers must produce exactly the same
/// content-level result as the same edit stream applied under 1 worker.
#[test]
fn harvest_parallel_revalidation_matches_single_threaded() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, mut ws) = create_in(tmp.path(), "parallel-match", "main");
    let root = root_of(&ws);
    seed_many_committed(&mut ws, 40);
    drop(ws);

    ValidateThreadsGuard::set("16");
    let mut ws = HostWorkspace::attach(repo.clone(), &root).unwrap();
    apply_identical_edits(&root);
    let report_wide = ws.harvest().unwrap();
    let entries_wide = content_entries(&ws);
    drop(ws);

    ValidateThreadsGuard::set("1");
    let mut ws = HostWorkspace::create(repo, "main", &tmp.path().join("parallel-match-1t"), None)
        .unwrap();
    apply_identical_edits(&root_of(&ws));
    let report_narrow = ws.harvest().unwrap();
    let entries_narrow = content_entries(&ws);
    drop(ws);

    assert_eq!(
        (report_wide.upserted, report_wide.removed),
        (report_narrow.upserted, report_narrow.removed),
        "wide={report_wide:?} narrow={report_narrow:?}"
    );
    assert_eq!((report_wide.upserted, report_wide.removed), (3, 1));
    assert_eq!(entries_wide, entries_narrow);
}

/// A file modified after scan must WouldBlock under the parallel revalidation
/// too, with the deterministic retry error, and a fresh harvest captures it.
#[test]
fn harvest_parallel_apply_rejects_change_after_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "parallel-race", "main");
    let root = root_of(&ws);
    seed_many_committed(&mut ws, 40);

    let _guard = ValidateThreadsGuard::set("8");
    let snapshot = ws.harvest_prepare().unwrap();
    let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
    write_disk(&root, "f005.txt", b"changed after scan");

    let error = expect_err(ws.harvest_apply(scan));
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    assert!(
        error.to_string().contains("changed during harvest; retry"),
        "{error}"
    );

    let report = ws.harvest().unwrap();
    assert_eq!(report.upserted, 1, "{report:?}");
    assert_eq!(ws.workspace().read(b"/f005.txt").unwrap(), b"changed after scan");
}

/// Valid extremes and garbage values for the worker-count variable must all
/// harvest cleanly (invalid ones silently fall back to the default 8).
#[test]
fn harvest_revalidation_thread_env_fallbacks_do_not_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let (_repo, mut ws) = create_in(tmp.path(), "parallel-env", "main");
    seed_many_committed(&mut ws, 40);

    for value in ["1", "8", "32", "0", "abc", "33", "", "-3", "8x"] {
        let _guard = ValidateThreadsGuard::set(value);
        let report = ws.harvest().unwrap();
        assert_eq!(
            (report.upserted, report.removed),
            (0, 0),
            "threads={value:?} {report:?}"
        );
    }
}

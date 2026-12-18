//! Phase 5 control-plane matrix for `AgentVfs` (spec:
//! `docs/superpowers/specs/2026-07-30-agentvfs-phase5-control-rollback-design.md`).
//! Rollback, branch-create/select, status, and the commit↔rollback race —
//! exercised through the `FileSystem` trait and the new control methods
//! directly; nothing is mounted, no API socket involved (the HTTP plumbing
//! has its own parsing tests in the vendored api crate). Fixture pattern
//! mirrors `tests/vfs.rs`: a source tree packed by `nydus-image`, per-test
//! pack store in a tempdir.

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use agentvfs::inode_table::ROOT_ID;
use agentvfs::pack_store::{DATA_PACK_FILE, META_LOG_FILE};
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use agentvfs::{hash_to_hex, Hash};
use fuse_backend_rs::abi::fuse_abi::{stat64, CreateIn, SetattrValid};
use fuse_backend_rs::api::filesystem::{
    Context, Entry, FileSystem, GetxattrReply, ZeroCopyReader, ZeroCopyWriter,
};
use nydus_api::ConfigV2;

// ---------------------------------------------------------------------------
// Fixture: build the RAFS image once, share it across tests (read-only)
// ---------------------------------------------------------------------------

struct Fixture {
    _tmp: tempfile::TempDir,
    bootstrap: PathBuf,
    blobs: PathBuf,
}

static FIXTURE: OnceLock<Fixture> = OnceLock::new();

fn nydus_image() -> PathBuf {
    std::env::var("NYDUS_IMAGE").map(PathBuf::from).unwrap_or_else(|_| {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest
            .ancestors()
            .nth(2)
            .unwrap_or_else(|| manifest.parent().unwrap())
            .join("thirdparty/nydus/target/debug/nydus-image")
    })
}

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(|| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src = root.join("src");
        std::fs::create_dir_all(src.join("etc")).expect("mkdir etc");
        std::fs::create_dir_all(src.join("bin")).expect("mkdir bin");
        std::fs::write(src.join("hello.txt"), b"hello, agentvfs\n").expect("write hello");
        std::fs::write(src.join("etc/issue"), b"issue file\n").expect("write issue");
        std::fs::write(src.join("etc/motd"), b"motd\n").expect("write motd");
        std::fs::write(src.join("bin/tool"), b"tool-binary\n").expect("write tool");
        xattr::set(src.join("hello.txt"), "user.agentvfs", b"phase3").expect("set xattr");

        let blobs = root.join("blobs");
        std::fs::create_dir_all(&blobs).expect("mkdir blobs");
        let bootstrap = root.join("boot.rafs");
        let out = Command::new(nydus_image())
            .arg("create")
            .arg("-t")
            .arg("dir-rafs")
            .arg("-B")
            .arg(&bootstrap)
            .arg("-D")
            .arg(&blobs)
            .arg(&src)
            .output()
            .expect("run nydus-image (build it: scripts/vendor/build-nydus-tools.sh)");
        assert!(
            out.status.success(),
            "nydus-image failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Fixture {
            _tmp: tmp,
            bootstrap,
            blobs,
        }
    })
}

fn config_json(blobs: &Path, cache: &Path, store: &Path, branch: &str) -> String {
    format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "{}" }}
}}"#,
        blobs.display(),
        cache.display(),
        store.display(),
        branch
    )
}

/// A fresh mount: per-test pack store and blob cache under one tempdir.
fn mount(branch: &str) -> (tempfile::TempDir, AgentVfs) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = tmp.path().join("store");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, &cache, &store, branch);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    let fs = AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new");
    (tmp, fs)
}

fn mount_at(store: &Path, cache: &Path, branch: &str) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, cache, store, branch);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

fn layered_config_json(
    blobs: &Path,
    cache: &Path,
    store: &Path,
    branch: &str,
    parent_store: Option<&Path>,
    parent_stores: &[PathBuf],
) -> String {
    let mut agentvfs = serde_json::Map::new();
    agentvfs.insert("store".into(), serde_json::json!(store.display().to_string()));
    agentvfs.insert("branch".into(), serde_json::json!(branch));
    if let Some(parent) = parent_store {
        agentvfs.insert(
            "parent_store".into(),
            serde_json::json!(parent.display().to_string()),
        );
    }
    if !parent_stores.is_empty() {
        agentvfs.insert(
            "parent_stores".into(),
            serde_json::json!(
                parent_stores
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
            ),
        );
    }
    serde_json::json!({
        "version": 2,
        "backend": { "type": "localfs", "localfs": { "dir": blobs.display().to_string() } },
        "cache": { "type": "blobcache", "compressed": false, "validate": false, "filecache": { "work_dir": cache.display().to_string() } },
        "rafs": { "mode": "direct", "validate": false, "enable_xattr": true },
        "agentvfs": serde_json::Value::Object(agentvfs),
    })
    .to_string()
}

fn mount_layered_with(
    store: &Path,
    cache: &Path,
    branch: &str,
    parent_store: Option<&Path>,
    parent_stores: &[PathBuf],
) -> io::Result<AgentVfs> {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = layered_config_json(
        &f.blobs,
        cache,
        store,
        branch,
        parent_store,
        parent_stores,
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap)
}

fn pack_file_bytes(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(dir.join(DATA_PACK_FILE)).expect("read data.pack"),
        std::fs::read(dir.join(META_LOG_FILE)).expect("read meta.log"),
    )
}

// ---------------------------------------------------------------------------
// ZeroCopyReader/Writer test doubles (same as tests/vfs.rs)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct VecWriter(Vec<u8>);

impl io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ZeroCopyWriter for VecWriter {
    fn available_bytes(&self) -> usize {
        usize::MAX
    }

    fn write_from(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let start = self.0.len();
        self.0.resize(start + count, 0);
        // SAFETY: the FileVolatileSlice borrows the Vec tail for the duration
        // of the read only; read_exact_at_volatile fills it or errors.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.0[start..start + count],
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        Ok(count)
    }
}

struct SliceReader {
    data: Vec<u8>,
    pos: usize,
}

impl SliceReader {
    fn new(data: &[u8]) -> Self {
        Self {
            data: data.to_vec(),
            pos: 0,
        }
    }
}

impl io::Read for SliceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = std::cmp::min(buf.len(), self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl ZeroCopyReader for SliceReader {
    fn read_to(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let n = std::cmp::min(count, self.data.len() - self.pos);
        // SAFETY: the FileVolatileSlice borrows our bytes for the duration of
        // the write only.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.data[self.pos..self.pos + n],
            )
        };
        let mut written = 0;
        while written < n {
            let s = slice
                .offset(written)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let k = f.write_at_volatile(s, off + written as u64)?;
            if k == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "volatile write"));
            }
            written += k;
        }
        self.pos += n;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// Trait-call helpers
// ---------------------------------------------------------------------------

fn ctx() -> Context {
    Context::default()
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// Lookup every component of `path` from the root, forgetting intermediate
/// refs. The CALLER owns one lookup ref on the returned entry and must
/// `fs.forget` it when done.
fn lp(fs: &AgentVfs, path: &str) -> io::Result<Entry> {
    let c = ctx();
    let comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() {
        return fs.lookup(&c, ROOT_ID, &cstr("."));
    }
    let mut ino = ROOT_ID;
    let mut entry = None;
    for comp in comps {
        let e = fs.lookup(&c, ino, &cstr(comp))?;
        // The guest's path walk stops at a negative entry: a zero-inode
        // lookup reply (the armed negative-dentry cache) renders as ENOENT
        // to the caller, and the kernel never queries nodeid 0's children.
        if e.inode == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        if ino != ROOT_ID {
            fs.forget(&c, ino, 1);
        }
        ino = e.inode;
        entry = Some(e);
    }
    Ok(entry.expect("non-empty component list"))
}

fn read_file(fs: &AgentVfs, path: &str) -> io::Result<Vec<u8>> {
    let c = ctx();
    let e = lp(fs, path)?;
    let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0)?;
    let h = h.expect("handle");
    let mut out = Vec::new();
    loop {
        let mut w = VecWriter::default();
        let n = fs.read(&c, e.inode, h, &mut w, 1 << 20, out.len() as u64, None, 0)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&w.0[..n]);
        if n < (1 << 20) {
            break;
        }
    }
    fs.release(&c, e.inode, 0, h, false, false, None)?;
    fs.forget(&c, e.inode, 1);
    Ok(out)
}

fn write_file(fs: &AgentVfs, path: &str, data: &[u8]) -> io::Result<()> {
    let c = ctx();
    match lp(fs, path) {
        Ok(e) => {
            let (h, _, _) = fs.open(&c, e.inode, (libc::O_WRONLY | libc::O_TRUNC) as u32, 0)?;
            let h = h.expect("handle");
            if !data.is_empty() {
                let mut r = SliceReader::new(data);
                fs.write(&c, e.inode, h, &mut r, data.len() as u32, 0, None, false, 0, 0)?;
            }
            fs.flush(&c, e.inode, h, 0)?;
            fs.release(&c, e.inode, 0, h, false, false, None)?;
            fs.forget(&c, e.inode, 1);
            Ok(())
        }
        // A miss reaches here as ENOENT either way (lp renders the armed
        // cache's zero-inode negatives as ENOENT).
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
            let (parent, name) = split_parent(path);
            let pino = lp(fs, &parent)?.inode;
            let args = CreateIn {
                flags: 0,
                mode: 0o644,
                umask: 0,
                fuse_flags: 0,
            };
            let (e, h, _, _) = fs.create(&c, pino, &cstr(name), args)?;
            let h = h.expect("handle");
            if !data.is_empty() {
                let mut r = SliceReader::new(data);
                fs.write(&c, e.inode, h, &mut r, data.len() as u32, 0, None, false, 0, 0)?;
            }
            fs.flush(&c, e.inode, h, 0)?;
            fs.release(&c, e.inode, 0, h, false, false, None)?;
            fs.forget(&c, pino, 1);
            fs.forget(&c, e.inode, 1);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn split_parent(path: &str) -> (String, &str) {
    match path.rfind('/') {
        Some(0) => ("/".to_string(), &path[1..]),
        Some(i) => (path[..i].to_string(), &path[i + 1..]),
        None => ("/".to_string(), path),
    }
}

fn getattr(fs: &AgentVfs, path: &str) -> io::Result<stat64> {
    let c = ctx();
    let e = lp(fs, path)?;
    let (st, _) = fs.getattr(&c, e.inode, None)?;
    fs.forget(&c, e.inode, 1);
    Ok(st)
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().expect("errno")
}

fn zeroed_stat() -> stat64 {
    // Safe: stat64 is POD.
    unsafe { std::mem::zeroed() }
}

fn read_ref(fs: &AgentVfs, branch: &str) -> Option<Hash> {
    let target = fs.object_store().read_ref(branch).expect("read_ref")?;
    Some(
        fs.object_store()
            .tree_root_for_ref(&target)
            .expect("resolve ref target to tree"),
    )
}

/// v1/v2 revision pair on /etc/issue, committed; returns (v1_root, v2_root).
fn two_revisions(fs: &AgentVfs) -> (Hash, Hash) {
    write_file(fs, "/etc/issue", b"AAAA").unwrap();
    let r1 = fs.commit().expect("commit v1");
    write_file(fs, "/etc/issue", b"BBBBBB").unwrap();
    let r2 = fs.commit().expect("commit v2");
    assert_ne!(r1, r2);
    (r1, r2)
}

#[test]
fn commit_dag_links_parents_and_reset_preserves_commit_ids() {
    let (_t, fs) = mount("main");
    let (r1, r2) = two_revisions(&fs);
    let c2 = fs.object_store().read_ref("main").unwrap().unwrap();
    let c1 = fs.object_store().read_commit(&c2).unwrap().parents[0];
    assert_eq!(fs.object_store().read_commit(&c1).unwrap().tree, r1);
    assert_eq!(fs.object_store().read_commit(&c2).unwrap().tree, r2);
    assert_eq!(fs.object_store().read_commit(&c1).unwrap().parents, Vec::new());
    assert_eq!(fs.object_store().read_commit(&c2).unwrap().parents, vec![c1]);

    let noop = fs.checkpoint_handle().commit().unwrap();
    assert_eq!(noop.commit, c2, "same-tree checkpoint reuses the commit");
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(c2));

    fs.rollback(&c1).unwrap();
    write_file(&fs, "/etc/motd", b"new lineage").unwrap();
    let c3 = fs.checkpoint_handle().commit().unwrap().commit;
    assert_eq!(fs.object_store().read_commit(&c3).unwrap().parents, vec![c1]);

    // c2 is no longer an ancestor of c3. An exact commit reset must still
    // select c2 rather than minting a different commit for the same tree.
    fs.rollback(&c2).unwrap();
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(c2));
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"BBBBBB");
}

#[test]
fn legacy_tree_head_migrates_before_new_ancestry() {
    let (_t, fs) = mount("main");
    let r1 = fs.commit().unwrap();
    fs.object_store().write_ref("main", &r1).unwrap();

    let migrated = fs.checkpoint_handle().commit().unwrap();
    assert_eq!(migrated.root, r1);
    let base = fs.object_store().read_commit(&migrated.commit).unwrap();
    assert_eq!(base.tree, r1);
    assert_eq!(base.parents, Vec::new());
    assert_eq!(base.label, "legacy tree root");
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(migrated.commit));

    write_file(&fs, "/etc/motd", b"after migration").unwrap();
    let next = fs.checkpoint_handle().commit().unwrap();
    assert_eq!(
        fs.object_store().read_commit(&next.commit).unwrap().parents,
        vec![migrated.commit]
    );
}

#[test]
fn legacy_branch_commit_reuses_the_existing_tree_commit() {
    let (_t, fs) = mount("main");
    let base = fs.checkpoint_handle().commit().unwrap();
    fs.branch_create("alt", Some(&base.root)).unwrap();
    fs.branch_select("alt").unwrap();
    write_file(&fs, "/etc/issue", b"canonical legacy parent").unwrap();
    let next = fs.checkpoint_handle().commit().unwrap();
    let commit = fs.object_store().read_commit(&next.commit).unwrap();
    assert_eq!(commit.parents, vec![base.commit]);
}

fn branched_commits(
    fs: &AgentVfs,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
) -> (Hash, Hash, Hash) {
    write_file(fs, "/shared.txt", base).unwrap();
    let base = fs.commit().unwrap();
    fs.branch_create("feature", None).unwrap();
    write_file(fs, "/shared.txt", ours).unwrap();
    write_file(fs, "/ours.txt", b"ours").unwrap();
    fs.commit().unwrap();
    let ours = fs.object_store().read_ref("main").unwrap().unwrap();
    fs.branch_select("feature").unwrap();
    write_file(fs, "/shared.txt", theirs).unwrap();
    write_file(fs, "/theirs.txt", b"theirs").unwrap();
    fs.commit().unwrap();
    let theirs = fs.object_store().read_ref("feature").unwrap().unwrap();
    fs.branch_select("main").unwrap();
    (base, ours, theirs)
}

#[test]
fn merge_clean_fast_forward_and_up_to_date() {
    let (_t, fs) = mount("main");
    assert_eq!(
        fs.merge_plan("main", "main").unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let (base, ours, theirs) = branched_commits(&fs, b"base", b"base", b"base");

    let plan = fs.merge_plan("feature", "main").unwrap();
    assert!(matches!(plan.kind, agentvfs::merge::MergeKind::Merge));
    assert!(plan.conflicts.is_empty());
    let outcome = fs.merge_commit(&plan.id).unwrap();
    let merged = fs.object_store().read_commit(&outcome.commit).unwrap();
    assert_eq!(merged.parents, vec![ours, theirs]);
    assert_eq!(read_file(&fs, "/shared.txt").unwrap(), b"base");
    assert_eq!(read_file(&fs, "/ours.txt").unwrap(), b"ours");
    assert_eq!(read_file(&fs, "/theirs.txt").unwrap(), b"theirs");

    let up = fs.merge_plan("feature", "main").unwrap();
    assert!(matches!(up.kind, agentvfs::merge::MergeKind::UpToDate));
    let before = fs.object_store().read_ref("main").unwrap();
    let noop = fs.merge_commit(&up.id).unwrap();
    assert_eq!(noop.commit, outcome.commit);
    assert_eq!(fs.object_store().read_ref("main").unwrap(), before);

    fs.branch_create("same", None).unwrap();
    let same = fs.merge_plan("main", "same").unwrap();
    assert!(matches!(same.kind, agentvfs::merge::MergeKind::UpToDate));
    let same_outcome = fs.merge_commit(&same.id).unwrap();
    assert_eq!(same_outcome.commit, outcome.commit);

    fs.branch_create("ff", Some(&base)).unwrap();
    let ff = fs.merge_plan("feature", "ff").unwrap();
    assert!(matches!(ff.kind, agentvfs::merge::MergeKind::FastForward));
    let forwarded = fs.merge_commit(&ff.id).unwrap();
    assert_eq!(forwarded.commit, theirs);
    assert_eq!(fs.object_store().read_ref("ff").unwrap(), Some(theirs));
}

#[test]
fn merge_conflict_resolution_and_abort() {
    let (_t, fs) = mount("main");
    let (_base, ours, _theirs) = branched_commits(&fs, b"base", b"ours", b"theirs");
    let plan = fs.merge_plan("feature", "main").unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].path, b"/shared.txt");
    let before = fs.object_store().read_ref("main").unwrap();
    assert_eq!(fs.merge_commit(&plan.id).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fs.object_store().read_ref("main").unwrap(), before);

    let ready = fs
        .merge_resolve(
            &plan.id,
            b"/shared.txt",
            agentvfs::merge_state::MergeResolution::Theirs,
        )
        .unwrap();
    assert!(ready.tree.is_some());
    let merged = fs.merge_commit(&ready.id).unwrap();
    assert_eq!(fs.object_store().read_commit(&merged.commit).unwrap().parents, vec![ours, ready.theirs]);
    assert_eq!(read_file(&fs, "/shared.txt").unwrap(), b"theirs");
    assert!(fs.merge_status(&ready.id).is_err(), "published plan is closed");

    let aborted = fs.merge_plan("feature", "main").unwrap();
    assert!(fs.merge_abort(&aborted.id).unwrap());
    assert!(!fs.merge_abort(&aborted.id).unwrap());
    assert!(fs.merge_status(&aborted.id).is_err());
}

#[test]
fn merge_file_resolution_replaces_an_added_directory() {
    let (_t, fs) = mount("main");
    fs.commit().unwrap();
    fs.branch_create("feature", None).unwrap();
    fs.mkdir(&ctx(), ROOT_ID, &cstr("p"), 0o755, 0).unwrap();
    write_file(&fs, "/p/x", b"ours child").unwrap();
    fs.commit().unwrap();
    fs.branch_select("feature").unwrap();
    write_file(&fs, "/p", b"theirs file").unwrap();
    fs.commit().unwrap();
    fs.branch_select("main").unwrap();

    let plan = fs.merge_plan("feature", "main").unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].path, b"/p");
    let ready = fs
        .merge_resolve(&plan.id, b"/p", agentvfs::merge_state::MergeResolution::Theirs)
        .expect("a file resolution replaces the uncontested directory contents");
    fs.merge_commit(&ready.id).unwrap();
    assert_eq!(read_file(&fs, "/p").unwrap(), b"theirs file");
    assert!(lp(&fs, "/p/x").is_err());
}

#[test]
fn merge_custom_tree_resolution_replaces_the_whole_subtree() {
    let (_t, fs) = mount("main");
    fs.commit().unwrap();
    fs.branch_create("feature", None).unwrap();
    fs.mkdir(&ctx(), ROOT_ID, &cstr("p"), 0o755, 0).unwrap();
    write_file(&fs, "/p/old", b"old child").unwrap();
    fs.commit().unwrap();
    fs.branch_select("feature").unwrap();
    write_file(&fs, "/p", b"theirs file").unwrap();
    fs.commit().unwrap();
    fs.branch_select("main").unwrap();

    let replacement = agentvfs::working_tree::WorkingTree::new();
    replacement.upsert(
        b"/new",
        agentvfs::working_tree::Entry {
            kind: agentvfs::working_tree::EntryKind::Blob,
            hash: fs.object_store().write_blob(b"new child").unwrap(),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let replacement_root = agentvfs::tree_serialize::serialize_working_tree_v2(
        &replacement,
        fs.object_store(),
        &mut Vec::new(),
        None,
    )
    .unwrap();
    let plan = fs.merge_plan("feature", "main").unwrap();
    let ready = fs
        .merge_resolve(
            &plan.id,
            b"/p",
            agentvfs::merge_state::MergeResolution::Entry(agentvfs::working_tree::Entry {
                kind: agentvfs::working_tree::EntryKind::Tree,
                hash: replacement_root,
                mode: 0o40755,
                uid: 0,
                gid: 0,
                attrs: None,
            }),
        )
        .unwrap();
    fs.merge_commit(&ready.id).unwrap();
    assert_eq!(read_file(&fs, "/p/new").unwrap(), b"new child");
    assert!(lp(&fs, "/p/old").is_err());
}

#[test]
fn merge_resolution_preserves_progress_after_structural_failure() {
    let (_t, fs) = mount("main");
    let store = fs.object_store();
    let blob = |body: &[u8]| agentvfs::working_tree::Entry {
        kind: agentvfs::working_tree::EntryKind::Blob,
        hash: store.write_blob(body).unwrap(),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let dir = agentvfs::working_tree::Entry {
        kind: agentvfs::working_tree::EntryKind::Tree,
        hash: agentvfs::hash::ZERO_HASH,
        mode: 0o40755,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let commit_tree = |entries: &[(&[u8], agentvfs::working_tree::Entry)], parents: Vec<agentvfs::Hash>| {
        let wt = agentvfs::working_tree::WorkingTree::new();
        for (path, entry) in entries {
            wt.upsert(path, *entry);
        }
        let root = agentvfs::tree_serialize::serialize_working_tree_v2(&wt, store, &mut Vec::new(), None)
            .unwrap();
        store.write_commit(&agentvfs::commit::Commit::new(root, parents, 0)).unwrap()
    };
    let base = commit_tree(&[(b"/p", dir), (b"/p/x", blob(b"base"))], Vec::new());
    assert!(store.compare_and_swap_ref("main", None, &base).unwrap());
    assert!(store.compare_and_swap_ref("feature", None, &base).unwrap());
    let ours = commit_tree(&[(b"/p", blob(b"ours-file"))], vec![base]);
    assert!(store.compare_and_swap_ref("main", Some(base), &ours).unwrap());
    let theirs = commit_tree(&[(b"/p", dir), (b"/p/x", blob(b"theirs"))], vec![base]);
    assert!(store.compare_and_swap_ref("feature", Some(base), &theirs).unwrap());

    let plan = fs.merge_plan("feature", "main").unwrap();
    assert_eq!(plan.conflicts.len(), 2);
    fs.merge_resolve(
        &plan.id,
        b"/p/x",
        agentvfs::merge_state::MergeResolution::Theirs,
    )
    .unwrap();
    let file_entry = agentvfs::working_tree::Entry {
        kind: agentvfs::working_tree::EntryKind::Blob,
        hash: fs.object_store().write_blob(b"replacement").unwrap(),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let err = fs
        .merge_resolve(
            &plan.id,
            b"/p",
            agentvfs::merge_state::MergeResolution::Entry(file_entry),
        )
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    let loaded = fs.merge_status(&plan.id).unwrap();
    let ancestor = loaded.conflicts.iter().find(|c| c.path == b"/p").unwrap();
    let child = loaded.conflicts.iter().find(|c| c.path == b"/p/x").unwrap();
    assert_eq!(ancestor.resolution, None);
    assert_eq!(child.resolution, Some(agentvfs::merge_state::MergeResolution::Theirs));
    assert!(loaded.unresolved());
    assert!(fs.merge_abort(&plan.id).unwrap());
}

#[test]
fn merge_publication_race_keeps_loser_plan_and_target() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/shared.txt", b"base").unwrap();
    let base = fs.commit().unwrap();
    fs.branch_create("a", None).unwrap();
    fs.branch_create("b", None).unwrap();
    write_file(&fs, "/target.txt", b"target").unwrap();
    fs.commit().unwrap();
    let target = fs.object_store().read_ref("main").unwrap().unwrap();
    fs.branch_select("a").unwrap();
    write_file(&fs, "/a.txt", b"a").unwrap();
    fs.commit().unwrap();
    let a = fs.object_store().read_ref("a").unwrap().unwrap();
    fs.branch_select("b").unwrap();
    write_file(&fs, "/b.txt", b"b").unwrap();
    fs.commit().unwrap();
    let b = fs.object_store().read_ref("b").unwrap().unwrap();
    fs.branch_select("main").unwrap();

    let pa = fs.merge_plan("a", "main").unwrap();
    let pb = fs.merge_plan("b", "main").unwrap();
    let published = fs.merge_commit(&pa.id).unwrap();
    assert_eq!(fs.object_store().read_commit(&published.commit).unwrap().parents, vec![target, a]);
    let err = fs.merge_commit(&pb.id).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(published.commit));
    let loser = fs.merge_status(&pb.id).unwrap();
    assert_eq!(loser.theirs, b);
    let prepared = loser.prepared_commit.expect("the failed CAS persists its prepared commit");
    let pending: Vec<_> = fs.object_store().drain_pending().into_iter().collect();
    fs.object_store().fsync_pending(&pending).unwrap();
    fs.object_store().gc(false).unwrap();
    assert!(fs.object_store().read_commit(&prepared).is_ok());
    assert!(fs.merge_abort(&pb.id).unwrap());
    fs.object_store().gc(false).unwrap();
    assert!(fs.object_store().read_commit(&prepared).is_err());
    assert_eq!(read_file(&fs, "/a.txt").unwrap(), b"a");
    assert_eq!(read_file(&fs, "/target.txt").unwrap(), b"target");
    let _ = base;
}

#[test]
fn merge_commit_retries_the_same_publication_after_swap_failure() {
    let (_t, mut fs) = mount("main");
    let (_base, ours, theirs) = branched_commits(&fs, b"base", b"base", b"base");
    let plan = fs.merge_plan("feature", "main").unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_from_hook = calls.clone();
    fs.set_merge_post_publish_hook_for_test(Some(Box::new(move || {
        if calls_from_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Err(io::Error::other("injected post-publish failure"))
        } else {
            Ok(())
        }
    })));

    let err = fs.merge_commit(&plan.id).unwrap_err();
    assert_eq!(err.to_string(), "injected post-publish failure");
    let published = fs.object_store().read_ref("main").unwrap().unwrap();
    assert_ne!(published, ours);
    let first = fs.object_store().read_commit(&published).unwrap();
    assert_eq!(first.parents, vec![ours, theirs]);
    assert_eq!(Some(first.tree), plan.tree);
    assert!(read_file(&fs, "/theirs.txt").is_err(), "the old view is still mounted");
    assert!(fs.merge_status(&plan.id).is_ok());

    let completed = fs.merge_commit(&plan.id).expect("retry completes the published merge");
    fs.set_merge_post_publish_hook_for_test(None);
    assert_eq!(completed.commit, published);
    assert_eq!(completed.root, first.tree);
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(published));
    assert_eq!(read_file(&fs, "/theirs.txt").unwrap(), b"theirs");
    assert!(fs.merge_status(&plan.id).is_err());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn active_merge_plan_pins_history_until_abort() {
    let (_t, fs) = mount("main");
    let (_base, _ours, theirs) = branched_commits(&fs, b"base", b"ours", b"theirs");
    let plan = fs.merge_plan("feature", "main").unwrap();
    fs.branch_delete("feature").unwrap();
    let pending: Vec<_> = fs.object_store().drain_pending().into_iter().collect();
    fs.object_store().fsync_pending(&pending).unwrap();
    fs.object_store().gc(false).unwrap();
    assert!(
        fs.object_store().read_commit(&theirs).is_ok(),
        "active plan retains the source commit after its branch ref is deleted"
    );

    assert!(fs.merge_abort(&plan.id).unwrap());
    assert_eq!(
        fs.object_store()
            .read_ref(&agentvfs::retention::retention_ref("feature", &theirs))
            .unwrap(),
        Some(theirs),
        "branch deletion leaves an explicit retention root after the plan closes"
    );
    assert!(
        agentvfs::retention::forget_ref_history(fs.object_store(), "feature", &theirs).unwrap(),
        "aborted plan no longer needs retention; deleting it is an explicit operation"
    );
    fs.object_store().gc(false).unwrap();
    assert!(
        fs.object_store().read_commit(&theirs).is_err(),
        "after explicit retention cleanup, the otherwise unreachable source history is reclaimed"
    );
}

#[test]
fn merge_plan_and_custom_resolution_survive_restart_and_gc() {
    let (tmp, fs) = mount("main");
    let (_base, _ours, _theirs) = branched_commits(&fs, b"base", b"ours", b"theirs");
    let plan = fs.merge_plan("feature", "main").unwrap();
    let custom = fs.object_store().write_blob(b"custom resolution").unwrap();
    drop(fs);

    let store = tmp.path().join("store");
    let fs = mount_at(&store, &tmp.path().join("cache2"), "main");
    let loaded = fs.merge_status(&plan.id).unwrap();
    assert_eq!(loaded.conflicts.len(), 1);
    assert_eq!(loaded.conflicts[0].resolution, None);
    let missing_blob = agentvfs::working_tree::Entry {
        kind: agentvfs::working_tree::EntryKind::Blob,
        hash: Hash([0x5a; 32]),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let err = fs
        .merge_resolve(
            &loaded.id,
            &loaded.conflicts[0].path,
            agentvfs::merge_state::MergeResolution::Entry(missing_blob),
        )
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
    let missing_attrs = agentvfs::working_tree::Entry {
        hash: custom,
        attrs: Some(Hash([0x5b; 32])),
        ..missing_blob
    };
    let err = fs
        .merge_resolve(
            &loaded.id,
            &loaded.conflicts[0].path,
            agentvfs::merge_state::MergeResolution::Entry(missing_attrs),
        )
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
    assert_eq!(fs.merge_status(&loaded.id).unwrap().conflicts[0].resolution, None);
    let entry = agentvfs::working_tree::Entry {
        kind: agentvfs::working_tree::EntryKind::Blob,
        hash: custom,
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let ready = fs
        .merge_resolve(
            &loaded.id,
            &loaded.conflicts[0].path,
            agentvfs::merge_state::MergeResolution::Entry(entry),
        )
        .unwrap();
    assert!(ready.tree.is_some());

    let pending: Vec<_> = fs.object_store().drain_pending().into_iter().collect();
    fs.object_store().fsync_pending(&pending).unwrap();
    fs.object_store().gc(false).unwrap();
    assert_eq!(
        fs.object_store().read_blob(&custom).unwrap(),
        b"custom resolution",
        "active custom resolution retains its new blob"
    );
    assert!(fs.merge_abort(&ready.id).unwrap());
    fs.object_store().gc(false).unwrap();
    assert!(fs.object_store().read_blob(&custom).is_err());
}

#[test]
fn revert_roundtrip_and_gc() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/value.txt", b"a").unwrap();
    let r1 = fs.commit().unwrap();
    let c1 = fs.object_store().read_ref("main").unwrap().unwrap();
    write_file(&fs, "/value.txt", b"b").unwrap();
    let r2 = fs.commit().unwrap();
    let c2 = fs.object_store().read_ref("main").unwrap().unwrap();

    let r3 = fs.revert(&c1).unwrap();
    assert_eq!(r3.root, r1);
    assert_eq!(fs.object_store().read_commit(&r3.commit).unwrap().parents, vec![c2]);
    assert_eq!(read_file(&fs, "/value.txt").unwrap(), b"a");
    let r4 = fs.revert(&c2).unwrap();
    assert_eq!(r4.root, r2);
    assert_eq!(fs.object_store().read_commit(&r4.commit).unwrap().parents, vec![r3.commit]);
    assert_eq!(read_file(&fs, "/value.txt").unwrap(), b"b");
    let noop = fs.revert(&c2).unwrap();
    assert_eq!(noop.commit, r4.commit);

    let pending: Vec<_> = fs.object_store().drain_pending().into_iter().collect();
    fs.object_store().fsync_pending(&pending).unwrap();
    fs.object_store().gc(false).unwrap();
    for commit in [c1, c2, r3.commit, r4.commit] {
        assert!(fs.object_store().read_commit(&commit).is_ok());
    }
}

#[test]
fn inspection_log_show_and_live_diff() {
    let (_t, fs) = mount("main");
    assert!(fs.log(10).unwrap().is_empty());
    write_file(&fs, "/shared.txt", b"base").unwrap();
    let pending = fs.object_store().pending_snapshot().len();
    assert_eq!(fs.live_diff().unwrap().len(), 1);
    assert_eq!(fs.object_store().pending_snapshot().len(), pending);

    let r1 = fs.commit().unwrap();
    let head1 = fs.object_store().read_ref("main").unwrap().unwrap();
    assert_eq!(fs.show(&head1).unwrap().diff.len(), 1);
    assert!(fs.live_diff().unwrap().is_empty());
    write_file(&fs, "/shared.txt", b"changed").unwrap();
    write_file(&fs, "/new.txt", b"new").unwrap();
    let r2 = fs.commit().unwrap();
    let head2 = fs.object_store().read_ref("main").unwrap().unwrap();
    assert_eq!(fs.committed_diff(&r1, &r2).unwrap().len(), 2);
    assert_eq!(fs.show(&head2).unwrap().diff.len(), 2);
    let log = fs.log(2).unwrap();
    assert_eq!(log.len(), 2);
    assert!(log.iter().any(|entry| entry.id == head1));
    assert!(log.iter().any(|entry| entry.id == head2));
    assert!(fs.live_diff().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Rollback
// ---------------------------------------------------------------------------

#[test]
fn rollback_roundtrip_and_restart() {
    let (tmp, fs) = mount("main");
    let (r1, _r2) = two_revisions(&fs);
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"BBBBBB");

    fs.rollback(&r1).expect("rollback");
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"AAAA");
    assert_eq!(read_ref(&fs, "main"), Some(r1));

    // Restart durability: drop (= crash) and remount the same store.
    let store = tmp.path().join("store");
    let cache2 = tmp.path().join("cache2");
    drop(fs);
    let fs2 = mount_at(&store, &cache2, "main");
    assert_eq!(read_file(&fs2, "/etc/issue").unwrap(), b"AAAA");
    assert_eq!(read_ref(&fs2, "main"), Some(r1));
}

#[test]
fn rollback_unknown_root_is_atomic_noop() {
    let (_t, fs) = mount("main");
    let (_r1, r2) = two_revisions(&fs);

    let bogus: Hash = Hash([0x42; 32]);
    let err = fs.rollback(&bogus).expect_err("unknown root must fail");
    assert_eq!(errno(&err), libc::ENOENT, "CasError::Missing -> ENOENT");
    // Nothing moved: ref, tree, and lookups all still at v2.
    assert_eq!(read_ref(&fs, "main"), Some(r2));
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"BBBBBB");
}

#[test]
fn rollback_discards_uncommitted_delta() {
    let (_t, fs) = mount("main");
    let (_r1, r2) = two_revisions(&fs);
    write_file(&fs, "/etc/issue", b"uncommitted").unwrap();

    fs.rollback(&r2).expect("rollback");
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"BBBBBB");
    assert_eq!(read_ref(&fs, "main"), Some(r2));
}

#[test]
fn rollback_bumps_all_live_generations() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let (r1, _r2) = two_revisions(&fs);

    // /hello.txt: untouched by both revisions (base node). /etc/issue:
    // copied up (overlay node), differs between revisions.
    let hello = lp(&fs, "/hello.txt").unwrap();
    let issue = lp(&fs, "/etc/issue").unwrap();
    let root = lp(&fs, "/").unwrap();

    fs.rollback(&r1).expect("rollback");

    let hello2 = lp(&fs, "/hello.txt").unwrap();
    assert_eq!(hello2.inode, hello.inode, "unchanged base node identity");
    assert!(
        hello2.generation > hello.generation,
        "unchanged node revalidates (conservative bump): {} -> {}",
        hello.generation,
        hello2.generation
    );

    let issue2 = lp(&fs, "/etc/issue").unwrap();
    assert_eq!(issue2.inode, issue.inode, "overlay node identity by key");
    assert!(issue2.generation > issue.generation);
    assert_eq!(
        issue2.attr.st_size,
        4,
        "attrs come from the rolled-back revision"
    );

    let root2 = lp(&fs, "/").unwrap();
    assert_eq!(root2.inode, ROOT_ID);
    assert!(root2.generation > root.generation, "root bumps too");

    fs.forget(&c, hello.inode, 1);
    fs.forget(&c, hello2.inode, 1);
    fs.forget(&c, issue.inode, 1);
    fs.forget(&c, issue2.inode, 1);
    fs.forget(&c, ROOT_ID, 2);
}

#[test]
fn rollback_swap_probes_skip_hardlink_group_scans() {
    // 023-scale regression (the OSWorld 023 reset hang, 2026-09-06): the
    // swap's pre/post-rebuild probes run once per LIVE NODE and consume only
    // mode+size. Routed through attr_for's st_nlink, every marked
    // hardlink-group member paid link_count's O(tree) member scan — one
    // unmemoized attrs store read per tree entry per marked node — H x T
    // reads per rollback (023's conda setup: ~14.6k marked files over a
    // ~50k-entry tree -> an hour-scale 100%-CPU spin inside the verb).
    // The shrink window never reads nlink, so the probes must not either.
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("g"), 0o755, 0).unwrap();
    let g = lp(&fs, "/g").unwrap();
    const PLAIN: usize = 4000;
    const MARKED: usize = 900;
    for i in 0..PLAIN {
        write_file(&fs, &format!("/g/p{i}"), b"x").unwrap();
    }
    for i in 0..MARKED {
        let src = format!("/g/m{i}");
        write_file(&fs, &src, b"shared").unwrap();
        let e = lp(&fs, &src).unwrap();
        fs.link(&c, e.inode, g.inode, &cstr(&format!("l{i}")))
            .unwrap();
        fs.forget(&c, e.inode, 1);
    }
    let r1 = fs.commit().expect("commit");
    write_file(&fs, "/g/post", b"v2").unwrap();

    let t0 = std::time::Instant::now();
    fs.rollback(&r1).expect("rollback");
    let elapsed = t0.elapsed();
    eprintln!("rollback over {PLAIN} plain + {MARKED} marked nodes: {elapsed:?}");
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "swap probes must be per-node cheap (pre-fix: H x T attrs reads): {elapsed:?}"
    );
    // The swap landed: the post-commit write is gone, group content and
    // st_nlink survive on the guest-visible path (real link_count there).
    assert!(lp(&fs, "/g/post").is_err());
    assert_eq!(read_file(&fs, "/g/m0").unwrap(), b"shared");
    assert_eq!(read_file(&fs, "/g/l0").unwrap(), b"shared");
    assert_eq!(getattr(&fs, "/g/m0").unwrap().st_nlink, 2);
    fs.forget(&c, g.inode, 1);
}

#[test]
fn rollback_with_delta_invalidates_precisely_and_sweeps_orphans() {
    // Phase 38: the delta rollback's invalidation is PRECISE — generations
    // bump only for the delta's paths (an unchanged path keeps the guest's
    // cached dentry/attrs/pages valid — the fs-arm in-place swap runs under
    // a live guest); swap-orphaned nodes (a path the rollback deletes) are
    // swept to deleted-and-draining so the table stays bounded.
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/etc/issue", b"AAAA").unwrap();
    let r1 = fs.commit().expect("commit v1");
    write_file(&fs, "/etc/issue", b"BBBBBB").unwrap();
    write_file(&fs, "/newfile.txt", b"new in v2\n").unwrap();
    let r2 = fs.commit().expect("commit v2");
    assert_ne!(r1, r2);

    let hello = lp(&fs, "/hello.txt").unwrap();
    let issue = lp(&fs, "/etc/issue").unwrap();
    let newfile = lp(&fs, "/newfile.txt").unwrap();
    let root = lp(&fs, "/").unwrap();

    let ops = fs.rollback_with_delta(&r1).expect("rollback_with_delta");
    assert!(ops.iter().any(|op| matches!(
        op,
        agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/etc/issue"
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        agentvfs::tree_delta::DeltaOp::Delete { path } if path == "/newfile.txt"
    )));

    // unchanged paths: identity AND generation intact (no revalidation
    // storm for unchanged content)
    let hello2 = lp(&fs, "/hello.txt").unwrap();
    assert_eq!(hello2.inode, hello.inode, "unchanged base node identity");
    assert_eq!(
        hello2.generation, hello.generation,
        "unchanged path keeps its generation (precise invalidation)"
    );
    // the changed path bumps (same nodeid — identity by key)
    let issue2 = lp(&fs, "/etc/issue").unwrap();
    assert_eq!(issue2.inode, issue.inode, "overlay node identity by key");
    assert!(
        issue2.generation > issue.generation,
        "changed path bumps: {} -> {}",
        issue.generation, issue2.generation
    );
    assert_eq!(issue2.attr.st_size, 4, "attrs from the rolled-back revision");
    // the root is not in the delta: no bump
    let root2 = lp(&fs, "/").unwrap();
    assert_eq!(
        root2.generation, root.generation,
        "root keeps its generation when the delta never touches it"
    );

    // the swap-orphan: gone from the served tree, and its node swept to
    // deleted-and-draining — the last reference's forget evicts it
    // outright (getattr by nodeid is ESTALE, never a forever-orphan).
    let err = lp(&fs, "/newfile.txt").expect_err("deleted by the rollback");
    assert_eq!(errno(&err), libc::ENOENT);
    fs.forget(&c, newfile.inode, 1);
    let err = fs
        .getattr(&c, newfile.inode, None)
        .expect_err("swept orphan drains on forget");
    assert_eq!(errno(&err), libc::ESTALE);

    fs.forget(&c, hello.inode, 1);
    fs.forget(&c, hello2.inode, 1);
    fs.forget(&c, issue.inode, 1);
    fs.forget(&c, issue2.inode, 1);
    fs.forget(&c, root.inode, 1);
    fs.forget(&c, root2.inode, 1);
}

#[test]
fn rollback_vanished_path_goes_stale() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/etc/issue", b"AAAA").unwrap();
    let r1 = fs.commit().expect("commit v1");
    write_file(&fs, "/newfile", b"new in v2").unwrap();
    fs.commit().expect("commit v2");

    // Hold a lookup ref on the v2-only file across the rollback.
    let e = lp(&fs, "/newfile").unwrap();
    fs.getattr(&c, e.inode, None).expect("getattr pre-rollback");

    fs.rollback(&r1).expect("rollback");

    // The node is not force-deleted: resolution fails naturally (lp
    // renders the armed cache's zero-inode negative as ENOENT).
    let err = fs.getattr(&c, e.inode, None).expect_err("stale after rollback");
    assert_eq!(errno(&err), libc::ESTALE);
    let err = lp(&fs, "/newfile").expect_err("fresh lookup is ENOENT");
    assert_eq!(errno(&err), libc::ENOENT);
    fs.forget(&c, e.inode, 1);
}

#[test]
fn open_handle_across_rollback() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let (r1, _r2) = two_revisions(&fs);

    // Open RDWR, read two bytes of v2, stage an unflushed write.
    let e = lp(&fs, "/etc/issue").unwrap();
    let (h, _, _) = fs
        .open(&c, e.inode, libc::O_RDWR as u32, 0)
        .expect("open");
    let h = h.expect("handle");
    let mut w = VecWriter::default();
    fs.read(&c, e.inode, h, &mut w, 2, 0, None, 0).unwrap();
    assert_eq!(&w.0, b"BB");
    let mut r = SliceReader::new(b"CCCC");
    fs.write(&c, e.inode, h, &mut r, 4, 0, None, false, 0, 0)
        .unwrap();

    fs.rollback(&r1).expect("rollback");

    // The staged write is dropped: reads on the same handle resolve against
    // the rolled-back tree.
    let mut w = VecWriter::default();
    let n = fs.read(&c, e.inode, h, &mut w, 64, 0, None, 0).unwrap();
    assert_eq!(&w.0[..n], b"AAAA");

    // A write on the same handle re-stages from the new tree and commits.
    let mut r = SliceReader::new(b"ZZ");
    fs.write(&c, e.inode, h, &mut r, 2, 0, None, false, 0, 0)
        .unwrap();
    fs.flush(&c, e.inode, h, 0).unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"ZZAA");
    fs.commit().expect("commit v3");
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"ZZAA");
}

#[test]
fn rollback_preserves_reserved_attrs() {
    let (_t, fs) = mount("main");
    let c = ctx();

    // v1: content + a user xattr + an explicit mtime (agentvfs.mtime is a
    // reserved attrs-block key; the xattr rides the same block).
    write_file(&fs, "/etc/motd", b"v1-mdata").unwrap();
    let e = lp(&fs, "/etc/motd").unwrap();
    fs.setxattr(&c, e.inode, &cstr("user.keep"), b"k1", 0).unwrap();
    let mut st = zeroed_stat();
    st.st_mtime = 1_700_000_000;
    fs.setattr(&c, e.inode, st, None, SetattrValid::MTIME).unwrap();
    fs.forget(&c, e.inode, 1);
    let r1 = fs.commit().expect("commit v1");

    // v2: new content, xattr removed, different mtime.
    write_file(&fs, "/etc/motd", b"v2-different-content").unwrap();
    let e = lp(&fs, "/etc/motd").unwrap();
    fs.removexattr(&c, e.inode, &cstr("user.keep")).unwrap();
    let mut st = zeroed_stat();
    st.st_mtime = 1_800_000_000;
    fs.setattr(&c, e.inode, st, None, SetattrValid::MTIME).unwrap();
    fs.forget(&c, e.inode, 1);
    fs.commit().expect("commit v2");

    fs.rollback(&r1).expect("rollback");

    assert_eq!(read_file(&fs, "/etc/motd").unwrap(), b"v1-mdata");
    let st = getattr(&fs, "/etc/motd").unwrap();
    assert_eq!(st.st_mtime, 1_700_000_000, "reserved mtime key restored");
    let e = lp(&fs, "/etc/motd").unwrap();
    match fs.getxattr(&c, e.inode, &cstr("user.keep"), 64).unwrap() {
        GetxattrReply::Value(v) => assert_eq!(v, b"k1"),
        _ => panic!("expected Value"),
    }
    fs.forget(&c, e.inode, 1);
}

#[test]
fn commit_rollback_concurrent_consistent() {
    let (_t, fs) = mount("main");
    let (r1, r2) = two_revisions(&fs);
    let fs = Arc::new(fs);

    // Two bounded writers commit while the main thread rolls back. The start
    // barrier preserves interleaving, while the bound prevents scheduler
    // starvation from keeping the gate alive forever.
    let start = Arc::new(std::sync::Barrier::new(3));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut joins = Vec::new();
    for name in ["w1", "w2"] {
        let fs = Arc::clone(&fs);
        let start = Arc::clone(&start);
        let stop = Arc::clone(&stop);
        joins.push(std::thread::spawn(move || {
            let path = format!("/etc/{name}.txt");
            start.wait();
            for i in 0..1_000u32 {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                write_file(&fs, &path, format!("{name}-{i}").as_bytes()).unwrap();
                fs.commit().expect("writer commit");
            }
        }));
    }
    start.wait();
    for _ in 0..20 {
        fs.rollback(&r1).expect("rollback r1");
        fs.rollback(&r2).expect("rollback r2");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for j in joins {
        j.join().expect("writer join");
    }

    // Final rollback lands cleanly: ref and content are exactly r1, and the
    // writers' files are gone (they postdate r1).
    fs.rollback(&r1).expect("final rollback");
    assert_eq!(read_ref(&fs, "main"), Some(r1));
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"AAAA");
    let err = lp(&fs, "/etc/w1.txt").expect_err("writer file absent");
    assert_eq!(errno(&err), libc::ENOENT);
}

// ---------------------------------------------------------------------------
// Branch verbs and status
// ---------------------------------------------------------------------------

#[test]
fn branch_create_select_and_status() {
    let (tmp, fs) = mount("main");

    // Fresh mount: no head yet.
    let st = fs.status().expect("status");
    assert_eq!(st.branch, "main");
    assert_eq!(st.head, None);
    assert!(st.refs.is_empty());
    assert_eq!(st.entry_timeout_secs, 1.0);
    assert_eq!(st.attr_timeout_secs, 1.0);

    write_file(&fs, "/etc/issue", b"AAAA").unwrap();
    let r1 = fs.commit().expect("commit v1");
    assert_eq!(fs.status().unwrap().head, Some(hash_to_hex(&r1)));

    // branch-create defaults to the mounted branch's current head.
    let head = fs.branch_create("exp", None).expect("branch_create");
    assert_eq!(head, r1);
    assert_eq!(read_ref(&fs, "exp"), Some(r1));

    // main advances; exp stays.
    write_file(&fs, "/etc/issue", b"BBBBBB").unwrap();
    let r2 = fs.commit().expect("commit v2");
    let st = fs.status().expect("status");
    assert_eq!(
        st.refs,
        vec![
            ("exp".to_string(), hash_to_hex(&r1)),
            ("main".to_string(), hash_to_hex(&r2))
        ]
    );

    // Select swaps tree + branch; subsequent commits advance exp only.
    let head = fs.branch_select("exp").expect("branch_select");
    assert_eq!(head, r1);
    assert_eq!(fs.branch(), "exp");
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"AAAA");
    write_file(&fs, "/etc/motd", b"exp-only").unwrap();
    let r3 = fs.commit().expect("commit on exp");
    assert_eq!(read_ref(&fs, "exp"), Some(r3));
    assert_eq!(read_ref(&fs, "main"), Some(r2), "main ref untouched");

    // The checkpoint handle (auto-thread / signal-hook path) follows select.
    let handle = fs.checkpoint_handle();
    assert_eq!(handle.branch(), "exp");
    let outcome = handle.commit().expect("handle commit");
    assert_eq!(read_ref(&fs, "exp"), Some(outcome.root));
    assert_eq!(read_ref(&fs, "main"), Some(r2));

    // Restart on the selected branch reads its own state. The handle drops
    // with the daemon (it holds the store — one live writer per store).
    let store = tmp.path().join("store");
    let cache2 = tmp.path().join("cache2");
    drop(handle);
    drop(fs);
    let fs2 = mount_at(&store, &cache2, "exp");
    assert_eq!(fs2.branch(), "exp");
    assert_eq!(read_file(&fs2, "/etc/issue").unwrap(), b"AAAA");
    assert_eq!(read_file(&fs2, "/etc/motd").unwrap(), b"exp-only");
}

#[test]
fn branch_create_from_explicit_root() {
    let (_t, fs) = mount("main");
    let (r1, r2) = two_revisions(&fs);

    let head = fs
        .branch_create("at-v1", Some(&r1))
        .expect("branch_create from hash");
    assert_eq!(head, r1);
    assert_eq!(read_ref(&fs, "at-v1"), Some(r1));
    // The mounted branch is unchanged.
    assert_eq!(fs.branch(), "main");
    assert_eq!(read_ref(&fs, "main"), Some(r2));
}

#[test]
fn branch_errors() {
    let (_t, fs) = mount("main");

    // Select of an unknown ref.
    let err = fs.branch_select("nope").expect_err("unknown branch");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert_eq!(fs.branch(), "main", "failed select leaves branch mounted");

    // branch-create on a never-committed branch has no head to copy.
    let err = fs.branch_create("exp", None).expect_err("no head");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    // branch-create from an object the store does not hold.
    let bogus: Hash = Hash([0x24; 32]);
    let err = fs
        .branch_create("exp", Some(&bogus))
        .expect_err("unknown object");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Ref-name validation happens in the store.
    fs.commit().expect("commit");
    fs.branch_create("dup", None).unwrap();
    let err = fs.branch_create("dup", None).expect_err("duplicate branch");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    for bad in ["", "has space", "has/slash/../dots", "exclaim!"] {
        assert!(
            fs.branch_create(bad, None).is_err(),
            "invalid ref name accepted: {bad:?}"
        );
    }
}

#[test]
fn status_tracks_mutation() {
    let (_t, fs) = mount("main");
    let before = fs.status().expect("status");
    assert_eq!(before.live_nodes, 1, "root only");

    write_file(&fs, "/etc/issue", b"AAAA").unwrap();
    let e = lp(&fs, "/etc/issue").unwrap();
    let st = fs.status().expect("status");
    assert!(st.live_nodes > before.live_nodes, "lookup allocated nodes");
    assert!(st.allocated_nodes >= st.live_nodes as _);
    fs.forget(&ctx(), e.inode, 1);
}

// ---------------------------------------------------------------------------
// Rebuild reuse rebirth: rollback/commit no longer pays a full walk
// ---------------------------------------------------------------------------

#[test]
fn rollback_to_head_zero_change_commit_writes_zero_trees() {
    let (_t, fs) = mount("main");
    let (_r1, r2) = two_revisions(&fs);

    // Rollback to the CURRENT head: the swap rebuilds r2's tree and the
    // rebuild reinstalls the dir->hash reuse cache from it.
    fs.rollback(&r2).expect("rollback to head");
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"BBBBBB");
    assert_eq!(read_ref(&fs, "main"), Some(r2));

    // The zero-change commit must ride the reborn cache: same root, zero
    // tree writes (pre-rebirth the cache-less swap forced the full walk).
    let out = fs.checkpoint_handle().commit().expect("zero-change commit");
    assert_eq!(out.root, r2, "zero-change commit keeps the root");
    assert_eq!(out.objects, 0, "reborn cache: zero tree writes");
    assert_eq!(read_ref(&fs, "main"), Some(r2));
}

#[test]
fn commit_after_rollback_lands_consistent_tree_and_restart_reuses() {
    let (tmp, fs) = mount("main");
    let (_r1, r2) = two_revisions(&fs);

    // Rollback to head, then a small change: the commit rides the reborn
    // cache (only the touched dirs re-encode) and lands a consistent tree.
    fs.rollback(&r2).expect("rollback to head");
    write_file(&fs, "/etc/motd", b"after the rollback\n").unwrap();
    let r3 = fs.commit().expect("commit after rollback");
    assert_eq!(read_file(&fs, "/etc/motd").unwrap(), b"after the rollback\n");
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"BBBBBB");
    assert_eq!(read_ref(&fs, "main"), Some(r3));

    // The rebirth cycle closes: the restart rebuilds r3 (mount-time reborn
    // cache) and the next zero-change commit writes nothing.
    let store = tmp.path().join("store");
    let cache2 = tmp.path().join("cache2");
    drop(fs);
    let fs2 = mount_at(&store, &cache2, "main");
    assert_eq!(read_file(&fs2, "/etc/motd").unwrap(), b"after the rollback\n");
    let out = fs2
        .checkpoint_handle()
        .commit()
        .expect("zero-change commit after restart");
    assert_eq!(out.root, r3, "restart keeps the root");
    assert_eq!(out.objects, 0, "mount-time rebirth: zero tree writes");
}

// ---------------------------------------------------------------------------
// Live-Merkle no-pack rollback (AGENTVFS_ROLLBACK_MERKLE)
// ---------------------------------------------------------------------------

/// The no-pack rollback's live-Merkle fast path against the legacy arm,
/// twin-mount byte-for-byte: the identical scenario run with the knob ON
/// and OFF yields identical ops and identical terminal state, and the fast
/// mount PROVES engagement (used advances, fallback stays zero — a "passed
/// but everything fell back" run fails here).
#[test]
fn rollback_merkle_no_pack_matches_legacy_and_engages() {
    // The scenario mirrors the production shape: a plain head-swap first
    // (a fresh branch mounts ROOTLESS — set_base publishes no root
    // identity — and the swap's rebuild is what roots the base), then a
    // pending edit, then the no-pack delta rollback.
    let scenario = |fs: &AgentVfs| {
        let (r1, r2) = two_revisions(fs);
        fs.rollback(&r2).expect("head swap roots the base");
        write_file(fs, "/late.txt", b"after v2\n").unwrap();
        let ops = fs.rollback_with_delta_opts(&r1, false).expect("no-pack rollback");
        (r1, ops)
    };

    let (_t, mut fast) = mount("main");
    fast.set_rollback_merkle_for_test(true);
    let (r1_fast, fast_ops) = scenario(&fast);
    assert_eq!(
        fast.rb_merkle_used_for_test(),
        1,
        "the sparse diff served the ops"
    );
    assert_eq!(
        fast.rb_merkle_fallback_for_test(),
        0,
        "no fallback on the happy path"
    );

    let (_t2, mut legacy) = mount("main");
    legacy.set_rollback_merkle_for_test(false);
    let (r1_legacy, legacy_ops) = scenario(&legacy);
    assert_eq!(legacy.rb_merkle_used_for_test(), 0, "knob off never attempts");
    assert_eq!(
        legacy.rb_merkle_fallback_for_test(),
        0,
        "knob off is a decline, not a fallback"
    );

    // Ops carry no timestamps, so the twin runs compare directly. Both
    // deltas: the /etc/issue rewind plus the uncommitted late file's
    // delete.
    assert_eq!(
        fast_ops, legacy_ops,
        "sparse and full-map pipelines agree op-for-op"
    );
    assert!(fast_ops.iter().any(|op| matches!(
        op,
        agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/etc/issue"
    )));
    assert!(fast_ops.iter().any(|op| matches!(
        op,
        agentvfs::tree_delta::DeltaOp::Delete { path } if path == "/late.txt"
    )));

    // Terminal state identical on both arms.
    for (fs, r1) in [(&fast, r1_fast), (&legacy, r1_legacy)] {
        assert_eq!(read_file(fs, "/etc/issue").unwrap(), b"AAAA");
        assert_eq!(errno(&lp(fs, "/late.txt").unwrap_err()), libc::ENOENT);
        assert_eq!(read_ref(fs, "main"), Some(r1));
    }
}

/// pack_rb=true never attempts the Merkle walk: the packing arm keeps the
/// full-map pipeline (both counters stay zero) and still assembles the
/// pack.
#[test]
fn rollback_merkle_pack_path_never_attempts() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    let (r1, _r2) = two_revisions(&fs);

    let ops = fs.rollback_with_delta(&r1).expect("packing rollback");
    assert!(ops
        .iter()
        .any(|op| matches!(op, agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/etc/issue")));
    assert_eq!(fs.rb_merkle_used_for_test(), 0, "pack_rb=true never walks");
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
    assert!(
        fs.rb_pack_snapshot_for_test().is_some(),
        "the pack still assembles on the packing arm"
    );
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"AAAA");
}

/// Opt-out (`AGENTVFS_ROLLBACK_MERKLE=0` shape, via the per-mount test
/// override): the verb is the legacy full-map pipeline and the engagement
/// counters never move — a decline is not a fallback.
#[test]
fn rollback_merkle_opt_out_runs_legacy() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(false);
    let (r1, _r2) = two_revisions(&fs);

    let ops = fs.rollback_with_delta_opts(&r1, false).expect("rollback");
    assert_eq!(fs.rb_merkle_used_for_test(), 0);
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
    assert!(ops
        .iter()
        .any(|op| matches!(op, agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/etc/issue")));
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"AAAA");
    assert_eq!(read_ref(&fs, "main"), Some(r1));
}

/// An unsupported (malformed) overlay key — the p111 harness shape `//f0`,
/// planted straight into the WorkingTree delta — makes `sparse_delta_live`
/// refuse the walk outright. The verb must count the fallback AND produce
/// the legacy arm's exact ops: never a silently-reduced or failed delta.
#[test]
fn rollback_merkle_unsupported_delta_falls_back_and_stays_correct() {
    let malformed = agentvfs::working_tree::Entry {
        kind: agentvfs::working_tree::EntryKind::Blob,
        hash: Hash([0xab; 32]),
        mode: 0o644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let scenario = |fs: &AgentVfs| {
        let (r1, r2) = two_revisions(fs);
        fs.rollback(&r2).expect("head swap roots the base");
        fs.working_tree().upsert(b"//f0", malformed);
        let ops = fs.rollback_with_delta_opts(&r1, false).expect("rollback");
        (r1, ops)
    };

    let (_t, mut fast) = mount("main");
    fast.set_rollback_merkle_for_test(true);
    let (r1_fast, fast_ops) = scenario(&fast);
    assert_eq!(
        fast.rb_merkle_fallback_for_test(),
        1,
        "the malformed key refused the walk"
    );
    assert_eq!(
        fast.rb_merkle_used_for_test(),
        0,
        "a refused walk is never a success"
    );

    let (_t2, mut legacy) = mount("main");
    legacy.set_rollback_merkle_for_test(false);
    let (r1_legacy, legacy_ops) = scenario(&legacy);
    assert_eq!(legacy.rb_merkle_used_for_test(), 0);
    assert_eq!(legacy.rb_merkle_fallback_for_test(), 0);

    assert_eq!(
        fast_ops, legacy_ops,
        "the fallback produced the full-map ops verbatim"
    );
    assert!(fast_ops.iter().any(|op| matches!(
        op,
        agentvfs::tree_delta::DeltaOp::Delete { path } if path == "//f0"
    )));
    // Terminal state: the swap discarded the malformed key with the rest
    // of the pending delta and landed r1.
    assert_eq!(read_file(&fast, "/etc/issue").unwrap(), b"AAAA");
    assert_eq!(read_ref(&fast, "main"), Some(r1_fast));
    assert_eq!(read_ref(&legacy, "main"), Some(r1_legacy));
}

/// A base published WITHOUT a root identity (`fold_into_base` — the
/// set_base/fold republish shape) makes `merkle_snapshot` answer None: the
/// verb falls back and lands the same result.
#[test]
fn rollback_merkle_rootless_base_falls_back() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    let (r1, r2) = two_revisions(&fs);
    // Root the base first (a plain swap's rebuild publishes the root
    // identity), then fold it away: fold_into_base republishes WITHOUT a
    // root identity, which is exactly the shape merkle_snapshot must
    // refuse — the verb falls back, never fails.
    fs.rollback(&r2).expect("head swap roots the base");
    fs.working_tree().fold_into_base();
    let ops = fs.rollback_with_delta_opts(&r1, false).expect("rollback");
    assert_eq!(
        fs.rb_merkle_fallback_for_test(),
        1,
        "no root identity: fallback"
    );
    assert_eq!(fs.rb_merkle_used_for_test(), 0);
    assert!(ops
        .iter()
        .any(|op| matches!(op, agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/etc/issue")));
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), b"AAAA");
    assert_eq!(read_ref(&fs, "main"), Some(r1));
}

// ---------------------------------------------------------------------------
// Narrowed pre-swap size probe (live-Merkle arm only)
// ---------------------------------------------------------------------------

/// The narrowed pre-swap size probe (live-Merkle arm only): several live
/// files, exactly ONE pending committed change — the initial probe touches
/// just that one node; an empty delta with no staged handles touches
/// nothing. Deltas are taken across a full-probe baseline head-swap so the
/// assertion measures exactly the one no-pack rollback.
#[test]
fn rollback_merkle_pre_swap_probe_narrowed_to_changed_paths() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        write_file(&fs, &format!("/{name}"), b"seed\n").unwrap();
    }
    let r1 = fs.commit().unwrap();
    // The plain head-swap roots the base for the Merkle snapshot AND sets
    // the full-scan baseline (the plain swap never narrows).
    fs.rollback(&r1).expect("head swap");
    assert_eq!(
        fs.rb_merkle_used_for_test(),
        0,
        "the plain swap is not the Merkle arm"
    );
    let full_probe = fs.pre_swap_size_probe_count_for_test();
    assert!(
        full_probe >= 5,
        "the full scan probes the root + every live file: {full_probe}"
    );

    // One pending committed change among four live files: exactly one
    // initial probe (the sparse diff names /b.txt and nothing else — the
    // unchanged siblings and the pruned dirs never reach attr_for).
    write_file(&fs, "/b.txt", b"changed\n").unwrap();
    let before = fs.pre_swap_size_probe_count_for_test();
    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("no-pack rollback");
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        1,
        "only the changed file probed"
    );
    assert_eq!(fs.rb_merkle_used_for_test(), 1);
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
    assert!(ops.iter().any(|op| matches!(
        op,
        agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/b.txt"
    )));
    assert_eq!(read_file(&fs, "/b.txt").unwrap(), b"seed\n");

    // Empty delta, no staged handles: the sparse diff is the same-root
    // shortcut — zero initial probes, correct (empty) ops.
    let before = fs.pre_swap_size_probe_count_for_test();
    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("empty-delta rollback");
    assert!(ops.is_empty());
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        0,
        "an empty delta with no staged writers probes nothing"
    );
    assert_eq!(fs.rb_merkle_used_for_test(), 2);
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
}

/// A committed change AND a staged-only writer (open + write, never
/// flushed — the WT delta never sees it): both reach the initial probe
/// (the swap drops the staged state, and attr_for overlays the staged
/// length, so the staged file can shrink even though the sparse diff
/// never named it), while the other live files stay unprobed. The staged
/// writer's stale offset then collapses to the rewound end — the shrink
/// window survives the narrowing.
#[test]
fn rollback_merkle_probe_includes_staged_only_writer() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    let c = ctx();
    write_file(&fs, "/a.txt", b"seed\n").unwrap();
    write_file(&fs, "/b.txt", b"seed\n").unwrap();
    write_file(&fs, "/c.txt", b"seed\n").unwrap();
    let r1 = fs.commit().unwrap();
    fs.rollback(&r1).expect("head swap");

    // The committed change (flushed — in the WT delta)...
    write_file(&fs, "/a.txt", b"changed\n").unwrap();
    // ...and the staged-only writer: open + write past EOF, NO flush —
    // the staged view grows to 5 + 14 = 19 bytes; the tree still says 5.
    let e = lp(&fs, "/b.txt").unwrap();
    let (h, _, _) = fs
        .open(&c, e.inode, libc::O_WRONLY as u32, 0)
        .expect("open b");
    let h = h.expect("handle");
    let mut r = SliceReader::new(b"staged-grown\n\n".as_slice());
    fs.write(&c, e.inode, h, &mut r, 14, 5, None, false, 0, 0)
        .expect("staged write");

    let before = fs.pre_swap_size_probe_count_for_test();
    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("no-pack rollback");
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        2,
        "the changed path AND the staged-only writer probed; /c.txt not"
    );
    // The staged bytes never reached the tree: only /a.txt is in the delta.
    assert_eq!(ops.len(), 1, "staged-only writes are not delta ops: {ops:?}");
    assert!(ops.iter().any(|op| matches!(
        op,
        agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/a.txt"
    )));

    // The staged state rode the swap: a fresh read shows the committed
    // content, and the kept-open handle's stale offset (guest i_size 19)
    // collapses to the rewound end (5) instead of zero-extending.
    assert_eq!(read_file(&fs, "/a.txt").unwrap(), b"seed\n");
    let mut r = SliceReader::new(b"t10\n".as_slice());
    fs.write(&c, e.inode, h, &mut r, 4, 19, None, false, 0, 0)
        .expect("stale-offset write");
    fs.flush(&c, e.inode, h, 0).expect("flush");
    fs.release(&c, e.inode, 0, h, false, false, None).expect("release");
    fs.forget(&c, e.inode, 1);
    assert_eq!(
        read_file(&fs, "/b.txt").unwrap(),
        b"seed\nt10\n",
        "the stale offset collapsed to the rewound end"
    );
}

/// The legacy and pack arms keep the FULL pre-swap probe (behavior
/// unchanged): with the same shape as the narrowed test, both probe every
/// live node — measured as exactly the baseline head-swap's count (same
/// table, same full scan).
#[test]
fn rollback_pre_swap_probe_full_on_pack_and_legacy_arms() {
    let run = |fs: &mut AgentVfs, pack: bool| -> (Hash, u64) {
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            write_file(fs, &format!("/{name}"), b"seed\n").unwrap();
        }
        let r1 = fs.commit().unwrap();
        fs.rollback(&r1).expect("head swap");
        let baseline = fs.pre_swap_size_probe_count_for_test();
        assert!(
            baseline >= 5,
            "the full scan probes the root + every live file: {baseline}"
        );
        write_file(fs, "/b.txt", b"changed\n").unwrap();
        let before = fs.pre_swap_size_probe_count_for_test();
        if pack {
            fs.rollback_with_delta(&r1).expect("pack rollback");
        } else {
            fs.rollback_with_delta_opts(&r1, false).expect("legacy rollback");
        }
        (r1, fs.pre_swap_size_probe_count_for_test() - before)
    };

    // pack_rb=true with the knob ON: the packing arm never narrows.
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    let (r1, pack_probes) = run(&mut fs, true);
    assert_eq!(fs.rb_merkle_used_for_test(), 0, "pack never attempts");
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
    assert!(fs.rb_pack_snapshot_for_test().is_some());
    assert_eq!(read_file(&fs, "/b.txt").unwrap(), b"seed\n", "{r1:?}");

    // knob OFF (legacy arm): full scan too.
    let (_t2, mut legacy) = mount("main");
    legacy.set_rollback_merkle_for_test(false);
    let (_r1, legacy_probes) = run(&mut legacy, false);
    assert_eq!(legacy.rb_merkle_used_for_test(), 0);
    assert_eq!(pack_probes, legacy_probes, "both arms scan everything");
}

struct MergeBackFixture {
    child_tmp: tempfile::TempDir,
    _source_tmp: tempfile::TempDir,
    child: AgentVfs,
    source: AgentVfs,
    c1: Hash,
    c2: Hash,
    cg: Hash,
    merged: Hash,
}

fn merge_back_fixture() -> MergeBackFixture {
    let (child_tmp, child) = mount("main");
    write_file(&child, "/base.txt", b"base").unwrap();
    let c1 = child.checkpoint_handle().commit().unwrap().commit;
    write_file(&child, "/guest.txt", b"from guest").unwrap();
    let cg = child.checkpoint_handle().commit().unwrap().commit;
    assert!(child
        .object_store()
        .compare_and_swap_ref("remotes/integration/main", None, &c1)
        .unwrap());

    let (source_tmp, source) = mount("main");
    source
        .fetch_ref(
            child.object_store(),
            "main",
            "remotes/child/main",
            None,
        )
        .unwrap();
    source.branch_create("main", Some(&c1)).unwrap();
    source.branch_select("main").unwrap();
    write_file(&source, "/host.txt", b"from host").unwrap();
    let c2 = source.checkpoint_handle().commit().unwrap().commit;
    let plan = source.merge_plan("remotes/child/main", "main").unwrap();
    assert!(matches!(plan.kind, agentvfs::merge::MergeKind::Merge));
    let merged = source.merge_commit(&plan.id).unwrap().commit;
    assert_eq!(
        source.object_store().read_commit(&merged).unwrap().parents,
        vec![c2, cg]
    );
    MergeBackFixture {
        child_tmp,
        _source_tmp: source_tmp,
        child,
        source,
        c1,
        c2,
        cg,
        merged,
    }
}

#[test]
fn merge_back_applies_exact_commit_retries_and_survives_gc_restart() {
    let fixture = merge_back_fixture();
    let MergeBackFixture {
        child_tmp,
        _source_tmp: _,
        child,
        source,
        c1,
        c2,
        cg,
        merged,
    } = fixture;
    let outcome = child
        .merge_back(
            source.object_store(),
            &merged,
            "remotes/integration/main",
            &cg,
        )
        .unwrap();
    assert_eq!(outcome.commit, merged);
    assert!(!outcome.already_applied);
    assert!(agentvfs::merge::is_ancestor(child.object_store(), &c1, &merged).unwrap());
    assert_eq!(child.object_store().read_ref("main").unwrap(), Some(merged));
    assert_eq!(read_file(&child, "/guest.txt").unwrap(), b"from guest");
    assert_eq!(read_file(&child, "/host.txt").unwrap(), b"from host");
    assert_eq!(
        child.object_store().read_commit(&merged).unwrap().parents,
        vec![c2, cg]
    );

    let retry = child
        .merge_back(
            source.object_store(),
            &merged,
            "remotes/integration/main",
            &cg,
        )
        .unwrap();
    assert!(retry.already_applied);
    assert!(retry.transfer.objects_present > 0);

    let store = child_tmp.path().join("store");
    let cache = child_tmp.path().join("cache");
    drop(child);
    drop(source);
    let reopened = mount_at(&store, &cache, "main");
    reopened.gc_store(false).unwrap();
    assert_eq!(reopened.status().unwrap().commit.as_deref(), Some(hash_to_hex(&merged).as_str()));
    assert_eq!(read_file(&reopened, "/guest.txt").unwrap(), b"from guest");
    assert_eq!(read_file(&reopened, "/host.txt").unwrap(), b"from host");
}

#[test]
fn merge_back_rejects_stale_head_and_preserves_dirty_content() {
    let fixture = merge_back_fixture();
    write_file(&fixture.child, "/later.txt", b"later").unwrap();
    let later = fixture.child.checkpoint_handle().commit().unwrap().commit;
    let error = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fixture.child.object_store().read_ref("main").unwrap(), Some(later));
    assert_eq!(
        fixture
            .child
            .object_store()
            .read_ref("remotes/integration/main")
            .unwrap(),
        Some(fixture.c1),
        "a stale branch must fail before the existing C1 tracking ref changes"
    );
    assert_eq!(read_file(&fixture.child, "/later.txt").unwrap(), b"later");

    let fixture = merge_back_fixture();
    write_file(&fixture.child, "/dirty.txt", b"keep dirty").unwrap();
    let error = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fixture.child.object_store().read_ref("main").unwrap(), Some(fixture.cg));
    assert_eq!(read_file(&fixture.child, "/dirty.txt").unwrap(), b"keep dirty");
    assert_eq!(
        fixture
            .child
            .object_store()
            .read_ref("remotes/integration/main")
            .unwrap(),
        Some(fixture.merged),
        "the independently durable fetch phase may complete before the clean check"
    );
}

#[test]
fn merge_back_rejects_writable_handles_and_preserves_read_only_handles() {
    let fixture = merge_back_fixture();
    let c = ctx();
    let writable_entry = lp(&fixture.child, "/etc/issue").unwrap();
    let (writable, _, _) = fixture
        .child
        .open(&c, writable_entry.inode, libc::O_WRONLY as u32, 0)
        .unwrap();
    let writable = writable.unwrap();
    let error = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fixture.child.object_store().read_ref("main").unwrap(), Some(fixture.cg));
    fixture
        .child
        .release(&c, writable_entry.inode, 0, writable, false, false, None)
        .unwrap();
    fixture.child.forget(&c, writable_entry.inode, 1);
    let error = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    fixture.child.rollback(&fixture.cg).unwrap();

    let read_entry = lp(&fixture.child, "/etc/issue").unwrap();
    let (read_handle, _, _) = fixture
        .child
        .open(&c, read_entry.inode, libc::O_RDONLY as u32, 0)
        .unwrap();
    let read_handle = read_handle.unwrap();
    fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap();
    let mut out = VecWriter::default();
    fixture
        .child
        .read(&c, read_entry.inode, read_handle, &mut out, 1024, 0, None, 0)
        .unwrap();
    assert_eq!(out.0, b"issue file\n");
    fixture
        .child
        .release(&c, read_entry.inode, 0, read_handle, false, false, None)
        .unwrap();
    fixture.child.forget(&c, read_entry.inode, 1);
}

#[test]
fn merge_back_final_barrier_rejects_a_racing_write() {
    let mut fixture = merge_back_fixture();
    fixture.child.set_final_probe_hook_for_test(Some(Box::new(|fs| {
        write_file(fs, "/racing.txt", b"racing write").unwrap();
    })));
    let error = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap_err();
    fixture.child.set_final_probe_hook_for_test(None);
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fixture.child.object_store().read_ref("main").unwrap(), Some(fixture.cg));
    assert_eq!(read_file(&fixture.child, "/racing.txt").unwrap(), b"racing write");
    assert!(read_file(&fixture.child, "/host.txt").is_err());
}

#[test]
fn merge_back_resumes_after_fetch_and_rejects_non_descendants() {
    let fixture = merge_back_fixture();
    agentvfs::transfer::fetch_commit(
        fixture.source.object_store(),
        &fixture.merged,
        fixture.child.object_store(),
        "remotes/integration/main",
        Some(fixture.c1),
    )
    .unwrap();
    let outcome = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap();
    assert!(!outcome.already_applied);
    assert!(outcome.transfer.objects_present > 0);
    assert_eq!(fixture.child.object_store().read_ref("main").unwrap(), Some(fixture.merged));

    let fixture = merge_back_fixture();
    let error = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.c2,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fixture.child.object_store().read_ref("main").unwrap(), Some(fixture.cg));
}

#[test]
fn merge_back_retries_a_tree_applied_before_ref_publication() {
    let fixture = merge_back_fixture();
    fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap();
    assert!(fixture
        .child
        .object_store()
        .compare_and_swap_ref("main", Some(fixture.merged), &fixture.cg)
        .unwrap());
    let outcome = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap();
    assert!(!outcome.already_applied);
    assert_eq!(fixture.child.object_store().read_ref("main").unwrap(), Some(fixture.merged));
    assert_eq!(read_file(&fixture.child, "/guest.txt").unwrap(), b"from guest");
    assert_eq!(read_file(&fixture.child, "/host.txt").unwrap(), b"from host");
}

#[derive(Default)]
struct MergeBackNotifyCapture {
    batches: std::sync::Mutex<Vec<agentvfs::notify::NotifyBatch>>,
    waits: std::sync::atomic::AtomicUsize,
}

impl agentvfs::notify::NotifySink for MergeBackNotifyCapture {
    fn push(&self, batch: agentvfs::notify::NotifyBatch) {
        self.batches.lock().unwrap().push(batch);
    }

    fn wait_applied(&self, _timeout: std::time::Duration) -> bool {
        self.waits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
}

#[test]
fn merge_back_pushes_invalidation_and_waits_for_apply_ack() {
    let mut fixture = merge_back_fixture();
    fixture.child.set_notify_for_test(true);
    fixture.child.set_notify_early_for_test(false);
    let sink = Arc::new(MergeBackNotifyCapture::default());
    fixture.child.install_notify_sink(
        sink.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
    );
    fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap();
    assert_eq!(sink.batches.lock().unwrap().len(), 1);
    assert!(sink.batches.lock().unwrap()[0].is_invalidate_all());
    assert_eq!(sink.waits.load(std::sync::atomic::Ordering::Relaxed), 1);

    fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &fixture.merged,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap();
    assert_eq!(
        sink.batches.lock().unwrap().len(),
        1,
        "an idempotent retry has no view change and needs no invalidation"
    );
    assert_eq!(sink.waits.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn runtime_prepare_publish_and_recapture_use_exact_commit_pairing() {
    use agentvfs::commit::RuntimeCompat;
    use agentvfs::memsnap::{
        encode_manifest, load_manifest, BlockManifest, Manifest, CHUNK_TAG, MANIFEST_VERSION_FC,
        MMAN_TAG, MTAIL_TAG, PAGE_SIZE,
    };
    use agentvfs::pack_store::MemStore;
    use agentvfs::repository::CommitProvenance;

    fn land_snapshot(store: &Path, tree: Hash, fill: u8) -> Hash {
        let mut mem = MemStore::open(store).unwrap();
        let mut zero = PAGE_SIZE.to_le_bytes().to_vec();
        zero.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
        mem.write_record(CHUNK_TAG, &zero).unwrap();
        let mut body = PAGE_SIZE.to_le_bytes().to_vec();
        body.extend_from_slice(&[fill; PAGE_SIZE as usize]);
        let page = mem.write_record(CHUNK_TAG, &body).unwrap();
        let tail = mem
            .write_record(MTAIL_TAG, &4u64.to_le_bytes().into_iter().chain(*b"tail").collect::<Vec<_>>())
            .unwrap();
        let manifest = Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 1,
            instance_id: 2,
            version_id: 3,
            blocks: vec![BlockManifest {
                name: b"fc-mem".to_vec(),
                used_length: PAGE_SIZE,
                page_hashes: vec![page],
            }],
            tail_hash: tail,
            branch: "main".into(),
            fs_root: tree,
        };
        let body = encode_manifest(&manifest).unwrap();
        let mman = agentvfs::object_hash(MMAN_TAG, &body);
        mem.note_mem_anchor(&tree, &mman).unwrap();
        mem.write_record(MMAN_TAG, &body).unwrap();
        mem.commit().unwrap();
        mman
    }

    let (tmp, fs) = mount("main");
    write_file(&fs, "/runtime.txt", b"one").unwrap();
    let before = fs.checkpoint_handle().commit().unwrap().commit;
    write_file(&fs, "/runtime.txt", b"two").unwrap();
    let prepared = fs.checkpoint_handle().prepare_runtime_checkpoint().unwrap();
    assert_eq!(fs.status().unwrap().commit, Some(hash_to_hex(&before)));
    let mman = land_snapshot(&tmp.path().join("store"), prepared.tree, 7);
    let compat = RuntimeCompat::new("firecracker", "1.8.0", 4096, 1, "test");
    let published = fs
        .checkpoint_handle()
        .publish_runtime_checkpoint(&prepared, mman, &compat, &CommitProvenance::default())
        .unwrap();
    let commit = fs.object_store().read_commit(&published.commit).unwrap();
    assert_eq!(commit.runtime_snapshot_ref, Some(mman));
    assert_eq!(commit.runtime_compat, Some(compat.clone()));
    assert_eq!(commit.parents, vec![before]);
    let status = fs.status().unwrap();
    assert_eq!(status.runtime_snapshot_ref, Some(hash_to_hex(&mman)));
    assert_eq!(status.runtime_compat, Some(compat.clone()));
    assert_eq!(load_manifest(&MemStore::open(&tmp.path().join("store")).unwrap(), &mman)
        .unwrap()
        .fs_root, prepared.tree);

    let prepared_again = fs.checkpoint_handle().prepare_runtime_checkpoint().unwrap();
    assert_eq!(prepared_again.tree, prepared.tree);
    let mman2 = land_snapshot(&tmp.path().join("store"), prepared_again.tree, 8);
    let recaptured = fs
        .checkpoint_handle()
        .publish_runtime_checkpoint(&prepared_again, mman2, &compat, &CommitProvenance::default())
        .unwrap();
    assert_ne!(recaptured.commit, published.commit);
    assert_eq!(recaptured.root, published.root);
    assert_eq!(fs.object_store().read_commit(&recaptured.commit).unwrap().parents, vec![published.commit]);
    let pending: Vec<_> = fs.object_store().drain_pending().into_iter().collect();
    fs.object_store().fsync_pending(&pending).unwrap();
    fs.gc_store(true).unwrap();
    let mem = MemStore::open(&tmp.path().join("store")).unwrap();
    assert_eq!(load_manifest(&mem, &mman2).unwrap().fs_root, recaptured.root);

    let prepared_mismatch = fs.checkpoint_handle().prepare_runtime_checkpoint().unwrap();
    fs.branch_create("other", Some(&recaptured.commit)).unwrap();
    fs.branch_select("other").unwrap();
    let error = fs
        .checkpoint_handle()
        .publish_runtime_checkpoint(&prepared_mismatch, mman2, &compat, &CommitProvenance::default())
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

fn land_merge_back_snapshot(store: &agentvfs::ObjectStore, tree: Hash, fill: u8) -> Hash {
    use agentvfs::memsnap::{
        encode_manifest, BlockManifest, Manifest, CHUNK_TAG, MANIFEST_VERSION_FC, MMAN_TAG,
        MTAIL_TAG, PAGE_SIZE,
    };
    use agentvfs::pack_store::MemStore;

    let mut mem = MemStore::open(store.root()).unwrap();
    let mut zero = PAGE_SIZE.to_le_bytes().to_vec();
    zero.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
    mem.write_record(CHUNK_TAG, &zero).unwrap();
    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
    body.extend_from_slice(&[fill; PAGE_SIZE as usize]);
    let page = mem.write_record(CHUNK_TAG, &body).unwrap();
    let tail = mem
        .write_record(MTAIL_TAG, &4u64.to_le_bytes().into_iter().chain(*b"tail").collect::<Vec<_>>())
        .unwrap();
    let manifest = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 1,
        instance_id: 2,
        version_id: 3,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: PAGE_SIZE,
            page_hashes: vec![page],
        }],
        tail_hash: tail,
        branch: "main".into(),
        fs_root: tree,
    };
    let body = encode_manifest(&manifest).unwrap();
    let mman = agentvfs::object_hash(MMAN_TAG, &body);
    mem.note_mem_anchor(&tree, &mman).unwrap();
    mem.write_record(MMAN_TAG, &body).unwrap();
    mem.commit().unwrap();
    mman
}

#[test]
fn merge_back_reuses_an_exact_compatible_runtime_snapshot() {
    use agentvfs::commit::RuntimeCompat;
    use agentvfs::vfs::RuntimeMergeBack;

    let fixture = merge_back_fixture();
    let compat = RuntimeCompat::new("firecracker", "1.8.0", 4096, 1, "test");
    let mut old = fixture.source.object_store().read_commit(&fixture.cg).unwrap();
    old.runtime_compat = Some(compat.clone());
    let expected = fixture.source.object_store().write_commit(&old).unwrap();
    let mut target = fixture.source.object_store().read_commit(&fixture.merged).unwrap();
    let mman = land_merge_back_snapshot(fixture.source.object_store(), target.tree, 9);
    target.parents = target
        .parents
        .into_iter()
        .map(|parent| if parent == fixture.cg { expected } else { parent })
        .collect();
    target.runtime_snapshot_ref = Some(mman);
    target.runtime_compat = Some(compat.clone());
    let linked = fixture.source.object_store().write_commit(&target).unwrap();
    fixture
        .child
        .object_store()
        .compare_and_swap_ref("main", Some(fixture.cg), &expected)
        .unwrap();

    let outcome = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &linked,
            "remotes/integration/main",
            &expected,
        )
        .unwrap();
    match outcome.runtime {
        RuntimeMergeBack::Reused { manifest, compat: actual } => {
            assert_eq!(manifest, mman);
            assert_eq!(actual, compat);
        }
        other => panic!("expected exact runtime reuse, got {other:?}"),
    }
    assert_eq!(
        fixture.child.object_store().read_commit(&linked).unwrap().runtime_snapshot_ref,
        Some(mman)
    );
    assert!(std::fs::read_dir(fixture.child_tmp.path().join("store"))
        .unwrap()
        .all(|entry| entry.unwrap().path().extension().is_none_or(|ext| ext != "avpb")));
}

#[test]
fn merge_back_requires_recapture_when_runtime_compat_is_missing() {
    use agentvfs::commit::RuntimeCompat;
    use agentvfs::vfs::RuntimeMergeBack;

    let fixture = merge_back_fixture();
    let compat = RuntimeCompat::new("firecracker", "1.8.0", 4096, 1, "test");
    let mut target = fixture.source.object_store().read_commit(&fixture.merged).unwrap();
    let mman = land_merge_back_snapshot(fixture.source.object_store(), target.tree, 10);
    target.runtime_snapshot_ref = Some(mman);
    target.runtime_compat = Some(compat);
    let linked = fixture.source.object_store().write_commit(&target).unwrap();
    let outcome = fixture
        .child
        .merge_back(
            fixture.source.object_store(),
            &linked,
            "remotes/integration/main",
            &fixture.cg,
        )
        .unwrap();
    match outcome.runtime {
        RuntimeMergeBack::RecaptureRequired { reason } => {
            assert!(reason.contains("CompatMissing"), "{reason}");
        }
        other => panic!("expected recapture requirement, got {other:?}"),
    }
}


// ---------------------------------------------------------------------------
// Phase 3 nested fork: control/ref semantics over recursive parent layers
// ---------------------------------------------------------------------------

/// Rollback, commit, branch create/select and status on a grandchild mounted
/// over the [middle, grandparent] chain: control refs stay child-local, the
/// chain resolves every layer, and the read-only parents stay untouched.
#[test]
fn layered_parent_chain_rollback_commit_branch_and_status() {
    let tmp = tempfile::tempdir().unwrap();
    let gp_dir = tmp.path().join("gp");
    let mid_dir = tmp.path().join("mid");
    let child_dir = tmp.path().join("child");

    let gp = mount_at(&gp_dir, &tmp.path().join("cache-gp"), "main");
    write_file(&gp, "/root.txt", b"gp-root").unwrap();
    write_file(&gp, "/etc/issue", b"gp-issue").unwrap();
    let root_gp = gp.commit().unwrap();

    let mid = mount_layered_with(
        &mid_dir,
        &tmp.path().join("cache-mid"),
        "main",
        Some(&gp_dir),
        &[],
    )
    .expect("middle mount");
    mid.rollback(&root_gp).unwrap();
    write_file(&mid, "/mid.txt", b"mid-file").unwrap();
    write_file(&mid, "/etc/issue", b"mid-issue").unwrap();
    let root_mid = mid.commit().unwrap();

    let gp_bytes = pack_file_bytes(&gp_dir);
    let mid_bytes = pack_file_bytes(&mid_dir);
    let chain = vec![mid_dir.clone(), gp_dir.clone()];
    let child = mount_layered_with(
        &child_dir,
        &tmp.path().join("cache-child"),
        "main",
        Some(&mid_dir),
        &chain,
    )
    .expect("grandchild mount");
    child.rollback(&root_mid).unwrap();
    assert_eq!(read_file(&child, "/root.txt").unwrap(), b"gp-root");
    assert_eq!(read_file(&child, "/mid.txt").unwrap(), b"mid-file");
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"mid-issue");

    write_file(&child, "/ctl.txt", b"child-ctl").unwrap();
    let root_child = child.commit().unwrap();
    assert_eq!(read_ref(&child, "main"), Some(root_child));
    assert_eq!(read_ref(&mid, "main"), Some(root_mid));
    assert_eq!(read_ref(&gp, "main"), Some(root_gp));
    assert_eq!(read_file(&child, "/root.txt").unwrap(), b"gp-root");
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"mid-issue");

    // Control branches are child-local and still read through the full chain.
    let head = child.branch_create("exp", None).expect("branch_create");
    assert_eq!(head, root_child);
    let selected = child.branch_select("exp").expect("branch_select");
    assert_eq!(selected, root_child);
    assert_eq!(read_ref(&child, "main"), Some(root_child));
    assert_eq!(read_ref(&child, "exp"), Some(root_child));
    let st = child.status().expect("status");
    assert_eq!(st.branch, "exp");
    let root_hex = hash_to_hex(&root_child);
    assert_eq!(
        st.refs,
        vec![
            ("exp".to_string(), root_hex.clone()),
            ("main".to_string(), root_hex)
        ]
    );
    assert_eq!(read_ref(&gp, "main"), Some(root_gp));
    assert_eq!(read_ref(&mid, "main"), Some(root_mid));

    write_file(&child, "/exp.txt", b"exp-only").unwrap();
    let exp_root = child.commit().unwrap();
    assert_eq!(read_ref(&child, "exp"), Some(exp_root));
    assert_eq!(read_ref(&child, "main"), Some(root_child));
    assert_eq!(read_file(&child, "/root.txt").unwrap(), b"gp-root");

    drop(child);
    // Restart on the child branch resolves every layer again from the chain.
    let child2 = mount_layered_with(
        &child_dir,
        &tmp.path().join("cache-child2"),
        "exp",
        Some(&mid_dir),
        &chain,
    )
    .expect("grandchild remount");
    assert_eq!(child2.branch(), "exp");
    assert_eq!(read_file(&child2, "/exp.txt").unwrap(), b"exp-only");
    assert_eq!(read_file(&child2, "/ctl.txt").unwrap(), b"child-ctl");
    assert_eq!(read_file(&child2, "/mid.txt").unwrap(), b"mid-file");
    assert_eq!(read_file(&child2, "/root.txt").unwrap(), b"gp-root");
    assert_eq!(read_file(&child2, "/etc/issue").unwrap(), b"mid-issue");

    assert_eq!(pack_file_bytes(&gp_dir), gp_bytes, "grandparent untouched");
    assert_eq!(pack_file_bytes(&mid_dir), mid_bytes, "middle untouched");
    assert_eq!(read_ref(&gp, "main"), Some(root_gp));
    assert_eq!(read_ref(&mid, "main"), Some(root_mid));
    assert_eq!(read_ref(&child2, "main"), Some(root_child));
    assert_eq!(read_ref(&child2, "exp"), Some(exp_root));
}

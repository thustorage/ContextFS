//! Phase 6 sandbox-fork matrix for `AgentVfs` (spec:
//! `docs/superpowers/specs/2026-07-30-agentvfs-phase6-sandbox-fork-design.md`).
//! Backend state serde (`save_state`/`restore_state`/`flush_all_dirty`) and
//! the layered pack store (`parent_store` config, read-only parent layer).
//! Exercised in-process through the `FileSystem` trait and the new methods
//! directly; fixture pattern mirrors `tests/control.rs` (integration tests
//! are separate crates, so the mount/doubles helpers are copied).

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use agentvfs::inode_table::ROOT_ID;
use agentvfs::pack_store::{DATA_PACK_FILE, META_LOG_FILE};
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use agentvfs::{rebuild_working_tree, Hash, ObjectStore, WorkingTree};
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, GetxattrReply, ZeroCopyReader, ZeroCopyWriter,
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

fn read_ref_tree(fs: &AgentVfs, branch: &str) -> Option<Hash> {
    let target = fs.object_store().read_ref(branch).unwrap()?;
    Some(fs.object_store().tree_root_for_ref(&target).unwrap())
}

fn list_ref_trees(fs: &AgentVfs) -> Vec<(String, Hash)> {
    fs.object_store()
        .list_refs()
        .unwrap()
        .into_iter()
        .filter(|(name, _)| !agentvfs::retention::is_history_ref(name))
        .map(|(name, target)| {
            let root = fs.object_store().tree_root_for_ref(&target).unwrap();
            (name, root)
        })
        .collect()
}

fn config_json(blobs: &Path, cache: &Path, store: &Path, parent: Option<&Path>, branch: &str) -> String {
    let parent_line = match parent {
        Some(p) => format!(r#", "parent_store": "{}""#, p.display()),
        None => String::new(),
    };
    format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "{}"{} }}
}}"#,
        blobs.display(),
        cache.display(),
        store.display(),
        branch,
        parent_line
    )
}

fn mount_with(store: &Path, parent: Option<&Path>, cache: &Path, branch: &str) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, cache, store, parent, branch);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// A fresh single-level mount: per-test pack store and blob cache under one
/// tempdir.
fn mount(branch: &str) -> (tempfile::TempDir, AgentVfs) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = tmp.path().join("store");
    let cache = tmp.path().join("cache");
    let fs = mount_with(&store, None, &cache, branch);
    (tmp, fs)
}

fn mount_at(store: &Path, cache: &Path, branch: &str) -> AgentVfs {
    mount_with(store, None, cache, branch)
}

/// A Phase 6 child mount: own (initially empty) pack store, parent store as
/// the read-only lower layer.
fn mount_layered(store: &Path, parent: &Path, cache: &Path, branch: &str) -> AgentVfs {
    mount_with(store, Some(parent), cache, branch)
}

// ---------------------------------------------------------------------------
// ZeroCopyReader/Writer test doubles (same as tests/control.rs)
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
// Trait-call helpers (same shape as tests/control.rs)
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

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().expect("errno")
}

/// data.pack and meta.log sizes of a pack store dir.
fn pack_sizes(store: &Path) -> (u64, u64) {
    let d = std::fs::metadata(store.join(DATA_PACK_FILE)).unwrap().len();
    let m = std::fs::metadata(store.join(META_LOG_FILE)).unwrap().len();
    (d, m)
}

// ---------------------------------------------------------------------------
// State serde (save_state / restore_state / flush_all_dirty)
// ---------------------------------------------------------------------------

#[test]
fn mount_and_restore_materialize_cas_base_only_on_demand() {
    let (tmp, fs) = mount("main");
    write_file(&fs, "/etc/issue", b"lazy base").unwrap();
    let root = fs.commit().unwrap();
    let blob = fs.save_state().unwrap();
    drop(fs);

    let store = tmp.path().join("store");
    let fs2 = mount_at(&store, &tmp.path().join("cache-lazy"), "main");
    assert!(!fs2.working_tree().lazy_is_materialized_for_test());
    fs2.restore_state(&blob).unwrap();
    assert!(!fs2.working_tree().lazy_is_materialized_for_test());
    assert_eq!(read_file(&fs2, "/etc/issue").unwrap(), b"lazy base");
    assert!(!fs2.working_tree().lazy_is_materialized_for_test());
    let no_op = fs2.checkpoint_handle().commit().unwrap();
    assert_eq!(no_op.objects, 0);
    assert!(!fs2.working_tree().lazy_is_materialized_for_test());

    let restored = agentvfs::serialize_working_tree_v2(
        fs2.working_tree(),
        fs2.object_store(),
        &mut Vec::new(),
        None,
    )
    .unwrap();
    assert_eq!(restored, root);
    assert!(fs2.working_tree().lazy_is_materialized_for_test());
}

#[test]
fn lazy_mount_propagates_missing_child_tree_errors() {
    use agentvfs::working_tree::{Entry as WtEntry, EntryKind};

    let tmp = tempfile::tempdir().unwrap();
    let store_path = tmp.path().join("store");
    let missing = Hash([0x77; 32]);
    let root = {
        let store = ObjectStore::new_pack(&store_path);
        store.init_layout().unwrap();
        let attrs = agentvfs::attrs::write_attrs_block(
            &store,
            &agentvfs::attrs::AttrsBlock {
                xattrs: Vec::new(),
                device: None,
                inode_id: Some(Hash([0x42; 32])),
            },
        )
        .unwrap();
        let body = agentvfs::serialize_tree_v2(&[(
            b"etc".to_vec(),
            WtEntry {
                kind: EntryKind::Tree,
                hash: missing,
                mode: 0o040755,
                uid: 0,
                gid: 0,
                attrs: Some(attrs),
            },
        )]);
        let root = store.write_tree(&body).unwrap();
        store.write_ref("main", &root).unwrap();
        std::fs::write(store_path.join("format"), b"3\n").unwrap();
        root
    };
    assert_ne!(root, missing);

    let fs = mount_at(&store_path, &tmp.path().join("cache-missing"), "main");
    assert!(!fs.working_tree().lazy_is_materialized_for_test());
    let error = lp(&fs, "/etc/issue").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn state_roundtrip_byte_exact() {
    let (tmp, fs) = mount("main");
    let c = ctx();

    // Mutate: a copy-up write, a rename of a base file (carries an xattr),
    // and an explicit xattr.
    write_file(&fs, "/etc/issue", b"AAAA").unwrap();
    fs.rename(&c, ROOT_ID, &cstr("hello.txt"), ROOT_ID, &cstr("greeting.txt"), 0)
        .unwrap();
    let motd = lp(&fs, "/etc/motd").unwrap();
    fs.setxattr(&c, motd.inode, &cstr("user.keep"), b"k1", 0).unwrap();
    // Lookups allocate nodes (and take the refs that ride the blob).
    let issue = lp(&fs, "/etc/issue").unwrap();
    let etc = lp(&fs, "/etc").unwrap();

    // Open a file handle and leave a write staged-dirty, then quiesce:
    // flush_all_dirty persists it (exactly one dirty handle) and commit()
    // pins the merged view.
    let (fh, _, _) = fs.open(&c, issue.inode, libc::O_RDWR as u32, 0).unwrap();
    let fh = fh.expect("file handle");
    let mut r = SliceReader::new(b"BBBB");
    fs.write(&c, issue.inode, fh, &mut r, 4, 0, None, false, 0, 0)
        .unwrap();
    assert_eq!(fs.flush_all_dirty().unwrap(), 1, "one dirty handle flushed");
    assert_eq!(fs.flush_all_dirty().unwrap(), 0, "quiesced: no-op now");
    // Open a dir handle (the kernel would hold readdir cookies into it).
    let (dh, _) = fs.opendir(&c, etc.inode, 0).unwrap();
    let dh = dh.expect("dir handle");

    let root = fs.commit().unwrap();
    let blob = fs.save_state().unwrap();
    assert!(blob.starts_with(b"AVFSST01"), "blob magic");
    assert_eq!(read_ref_tree(&fs, "main"), Some(root));
    let target = fs.object_store().read_ref("main").unwrap().unwrap();
    let state_json = agentvfs::vfs::state_blob_to_json(&blob).unwrap();
    assert_eq!(state_json["version"], 5);
    assert_eq!(state_json["root"], agentvfs::hash_to_hex(&root));
    assert_eq!(state_json["commit"], agentvfs::hash_to_hex(&target));

    // Pre-fork reference state (save_state does not mutate the parent).
    let mut nodes1 = fs.inode_table().snapshot_all();
    nodes1.sort_by_key(|n| n.id);
    let next1 = fs.inode_table().next_id();
    let alloc1 = fs.inode_table().allocated_count();
    let mt1 = fs.mount_time();
    let issue_gen1 = fs.inode_table().get(issue.inode).unwrap().generation;

    // The child: a fresh AgentVfs on the SAME store, restored from the blob.
    // The parent mount drops first: one live writer per store (the pre-fork
    // snapshots above already froze everything this test compares).
    drop(fs);
    let store = tmp.path().join("store");
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    fs2.restore_state(&blob).expect("restore_state");

    // Inode table, verbatim: every node field equal, counters equal.
    let mut nodes2 = fs2.inode_table().snapshot_all();
    nodes2.sort_by_key(|n| n.id);
    assert_eq!(nodes1, nodes2, "inode table byte-exact across the fork");
    assert_eq!(fs2.inode_table().next_id(), next1);
    assert_eq!(fs2.inode_table().allocated_count(), alloc1);
    assert_eq!(fs2.branch(), "main");
    assert_eq!(fs2.mount_time(), mt1, "mount_time restored verbatim");

    // Read via the RESTORED handle returns the quiesced content.
    let mut w = VecWriter::default();
    let n = fs2.read(&c, issue.inode, fh, &mut w, 64, 0, None, 0).unwrap();
    assert_eq!(&w.0[..n], b"BBBB");

    // Readdir via the restored dir handle: the snapshot survived verbatim.
    let mut names = Vec::new();
    fs2.readdir(&c, etc.inode, dh, 0, 0, &mut |de: DirEntry| {
        names.push(de.name.to_vec());
        Ok(1)
    })
    .unwrap();
    assert!(names.contains(&b"issue".to_vec()));
    assert!(names.contains(&b"motd".to_vec()));

    // A fresh lookup of the same path returns the SAME nodeid and generation
    // (restored, not bumped: the tree is byte-identical at the boundary).
    let issue2 = lp(&fs2, "/etc/issue").unwrap();
    assert_eq!(issue2.inode, issue.inode);
    assert_eq!(issue2.generation, issue_gen1);

    // Commit after restore works and round-trips through a remount.
    fs2.commit().expect("commit after restore");
    drop(fs2);
    let fs3 = mount_at(&store, &tmp.path().join("cache3"), "main");
    assert_eq!(read_file(&fs3, "/etc/issue").unwrap(), b"BBBB");
    assert_eq!(read_file(&fs3, "/greeting.txt").unwrap(), b"hello, agentvfs\n");
    let err = lp(&fs3, "/hello.txt").expect_err("renamed-away source stays hidden");
    assert_eq!(errno(&err), libc::ENOENT);
    let e = lp(&fs3, "/etc/motd").unwrap();
    match fs3.getxattr(&c, e.inode, &cstr("user.keep"), 64).unwrap() {
        GetxattrReply::Value(v) => assert_eq!(v, b"k1"),
        _ => panic!("expected Value"),
    }
    let g = lp(&fs3, "/greeting.txt").unwrap();
    match fs3.getxattr(&c, g.inode, &cstr("user.agentvfs"), 64).unwrap() {
        GetxattrReply::Value(v) => assert_eq!(v, b"phase3", "xattr rode the rename"),
        _ => panic!("expected Value"),
    }
}

#[test]
fn restore_rejects_bad_blob() {
    let (tmp, fs) = mount("main");
    write_file(&fs, "/etc/issue", b"AAAA").unwrap();
    fs.commit().unwrap();
    let blob = fs.save_state().unwrap();
    write_file(&fs, "/etc/motd", b"other lineage").unwrap();
    let other_commit = fs.checkpoint_handle().commit().unwrap().commit;
    // The ref this test asserts stays untouched, captured before the store
    // handle drops (one live writer per store: fs drops before fs2 mounts).
    let expected_ref = fs.object_store().read_ref("main").unwrap();
    drop(fs);

    let store = tmp.path().join("store");
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    let assert_untouched = |fs2: &AgentVfs| {
        assert_eq!(fs2.branch(), "main");
        assert_eq!(fs2.inode_table().len(), 1, "fresh table (root only)");
        assert_eq!(
            fs2.object_store().read_ref("main").unwrap(),
            expected_ref,
            "ref untouched"
        );
    };
    assert_untouched(&fs2);

    // Garbage (too short for the magic, and not JSON).
    let err = fs2.restore_state(b"not a state blob").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "garbage");
    assert_untouched(&fs2);

    // Wrong magic, valid JSON body.
    let mut bad_magic = blob.clone();
    bad_magic[..8].copy_from_slice(b"XXXXXXXX");
    let err = fs2.restore_state(&bad_magic).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "wrong magic");
    assert_untouched(&fs2);

    // Right magic, corrupt payload.
    let mut bad_json = b"AVFSST01".to_vec();
    bad_json.extend_from_slice(b"{not json");
    let err = fs2.restore_state(&bad_json).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "corrupt payload");
    assert_untouched(&fs2);

    // Right magic, valid payload, wrong version (a version this build does
    // not know — the current version must restore cleanly, checked below).
    let mut doc = agentvfs::vfs::state_blob_to_json(&blob).unwrap();
    doc["version"] = 99u32.into();
    let bad_version = agentvfs::vfs::state_blob_from_json(&doc).unwrap();
    let err = fs2.restore_state(&bad_version).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "wrong version");
    assert_untouched(&fs2);

    doc["version"] = 5u32.into();
    doc["commit"] = agentvfs::hash_to_hex(&other_commit).into();
    let mismatched = agentvfs::vfs::state_blob_from_json(&doc).unwrap();
    let err = fs2.restore_state(&mismatched).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "commit/root mismatch");
    assert_untouched(&fs2);

    // The valid blob still restores cleanly afterwards.
    fs2.restore_state(&blob).expect("valid blob restores");
    assert_eq!(read_file(&fs2, "/etc/issue").unwrap(), b"AAAA");
}

#[test]
fn forget_accounting_after_restore() {
    let (tmp, fs) = mount("main");
    write_file(&fs, "/etc/issue", b"AAAA").unwrap();
    let e = lp(&fs, "/etc/issue").unwrap(); // caller's ref rides the blob
    fs.commit().unwrap();
    let blob = fs.save_state().unwrap();

    // One live writer per store: the parent mount drops before the restore
    // side opens (everything fs contributed is durable above).
    drop(fs);
    let store = tmp.path().join("store");
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    fs2.restore_state(&blob).expect("restore_state");

    // Refcounts restored verbatim: forgetting exactly the restored count
    // drains the counters — but the node is LIVE, so it lingers (st_ino
    // stability: only deleted nodes evict on drain).
    let node = fs2.inode_table().get(e.inode).expect("restored node");
    assert_eq!(node.nlookup, 1);
    fs2.forget(&ctx(), e.inode, 1);
    assert!(
        fs2.inode_table().get(e.inode).is_some(),
        "live node lingers at zero refs post-restore"
    );
    // A forget for an unknown nodeid is log-only, never a panic.
    fs2.forget(&ctx(), 999_999, 1);
    // The re-lookup reuses the SAME nodeid — the whole point of the
    // live-node-lingers rule (a fresh id here is the gate14 v8rel git
    // stash/pop failure: st_ino churn reads as a phantom local change).
    let e2 = lp(&fs2, "/etc/issue").unwrap();
    assert_eq!(e2.inode, e.inode);
    fs2.forget(&ctx(), e2.inode, 1);
}

// ---------------------------------------------------------------------------
// Layered store
// ---------------------------------------------------------------------------

/// A parent store with a committed tree: /etc/issue copied up, one
/// parent-created overlay file. Returns (parent fs, committed root).
fn parent_with_tree(pstore: &Path, pcache: &Path) -> (AgentVfs, agentvfs::Hash) {
    let parent = mount_at(pstore, pcache, "main");
    write_file(&parent, "/etc/issue", b"parent-v1").unwrap();
    write_file(&parent, "/parent-file", b"np").unwrap();
    let root = parent.commit().expect("parent commit");
    (parent, root)
}

#[test]
fn layered_parent_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let pstore = tmp.path().join("parent");
    let cstore = tmp.path().join("child");
    let (_parent, root) = parent_with_tree(&pstore, &tmp.path().join("cache-p"));

    let child = mount_layered(&cstore, &pstore, &tmp.path().join("cache-c"), "main");
    // The child's empty pack has no ref: seed it child-locally and swap to
    // the parent's committed tree (objects resolve through the parent layer).
    child.rollback(&root).expect("child adopts parent root");

    // Base (RAFS image) files AND parent overlay files both read.
    assert_eq!(read_file(&child, "/bin/tool").unwrap(), b"tool-binary\n");
    assert_eq!(read_file(&child, "/hello.txt").unwrap(), b"hello, agentvfs\n");
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"parent-v1");
    assert_eq!(read_file(&child, "/parent-file").unwrap(), b"np");

    // object_exists sees parent-layer objects: the root tree object and the
    // parent-created blob are NOT in the child's pack, yet resolve.
    assert!(child.object_store().object_exists(&root));
    let e = child.working_tree().lookup(b"/parent-file").unwrap();
    assert!(child.object_store().object_exists(&e.hash));
    // And blob payload reads cross the layer as owned bytes.
    assert_eq!(child.object_store().read_blob(&e.hash).unwrap(), b"np");
    assert_eq!(child.object_store().blob_payload_size(&e.hash).unwrap(), 2);
}

#[test]
fn layered_child_appends_private() {
    let tmp = tempfile::tempdir().unwrap();
    let pstore = tmp.path().join("parent");
    let cstore = tmp.path().join("child");
    let (parent, root) = parent_with_tree(&pstore, &tmp.path().join("cache-p"));
    let sizes0 = pack_sizes(&pstore);

    let child = mount_layered(&cstore, &pstore, &tmp.path().join("cache-c"), "main");
    child.rollback(&root).unwrap();
    write_file(&child, "/etc/issue", b"child-v2").unwrap();
    let child_root = child.commit().expect("child commit");
    assert_ne!(child_root, root);

    // The parent's files did not move: child appends are private.
    assert_eq!(pack_sizes(&pstore), sizes0, "parent store untouched");

    // Refs are child-local; the parent's head is unchanged.
    assert_eq!(
        list_ref_trees(&child),
        vec![("main".to_string(), child_root)]
    );
    assert_eq!(
        list_ref_trees(&parent),
        vec![("main".to_string(), root)]
    );

    // The child's tree is correct after a remount (own ref, parent layer).
    drop(child);
    let child2 = mount_layered(&cstore, &pstore, &tmp.path().join("cache-c2"), "main");
    assert_eq!(read_file(&child2, "/etc/issue").unwrap(), b"child-v2");
    assert_eq!(read_file(&child2, "/parent-file").unwrap(), b"np");
}

#[test]
fn layered_dedup() {
    let tmp = tempfile::tempdir().unwrap();
    let pdir = tmp.path().join("parent");
    let cdir = tmp.path().join("child");

    let parent = ObjectStore::new_pack(&pdir);
    parent.init_layout().unwrap();
    let content = b"duplicated payload across layers: exactly the same bytes";
    let h = parent.write_blob(content).unwrap();

    let child = ObjectStore::new_pack_layered(
        &cdir,
        ObjectStore::new_pack_read_only(&pdir).expect("read-only parent open"),
    );
    child.init_layout().unwrap();

    // A write of parent-held content appends NOTHING to the child pack.
    let d0 = std::fs::metadata(cdir.join(DATA_PACK_FILE)).unwrap().len();
    let h2 = child.write_blob(content).unwrap();
    assert_eq!(h, h2, "same content, same hash");
    let d1 = std::fs::metadata(cdir.join(DATA_PACK_FILE)).unwrap().len();
    assert_eq!(d0, d1, "parent hit: no child append for the duplicate");
    assert!(child.object_exists(&h));

    // Control: genuinely new content does append, and both read back.
    let h3 = child.write_blob(b"child-private").unwrap();
    let d2 = std::fs::metadata(cdir.join(DATA_PACK_FILE)).unwrap().len();
    assert!(d2 > d1, "child-private content appends");
    assert_eq!(child.read_blob(&h).unwrap(), content);
    assert_eq!(child.read_blob(&h3).unwrap(), b"child-private");

    // The read-only parent layer rejects every mutation...
    let ro = ObjectStore::new_pack_read_only(&pdir).unwrap();
    assert!(ro.write_blob(b"nope").is_err());
    assert!(ro.write_ref("main", &h).is_err());
    assert!(ro.compact().is_err());
    // ...compact on a layered child is refused (documented caveat)...
    assert!(child.compact().is_err());
    // ...and a read-only open of a missing store fails cleanly.
    assert!(ObjectStore::new_pack_read_only(&tmp.path().join("no-such-store")).is_err());
}

#[test]
fn layered_two_children_diverge() {
    let tmp = tempfile::tempdir().unwrap();
    let pstore = tmp.path().join("parent");
    let s1 = tmp.path().join("child1");
    let s2 = tmp.path().join("child2");
    let (parent, root) = parent_with_tree(&pstore, &tmp.path().join("cache-p"));

    let c1 = mount_layered(&s1, &pstore, &tmp.path().join("cache-c1"), "main");
    c1.rollback(&root).unwrap();
    let c2 = mount_layered(&s2, &pstore, &tmp.path().join("cache-c2"), "main");
    c2.rollback(&root).unwrap();

    // Same path, different content, committed per child.
    write_file(&c1, "/etc/issue", b"child-one").unwrap();
    let r1 = c1.commit().unwrap();
    write_file(&c2, "/etc/issue", b"child-two").unwrap();
    let r2 = c2.commit().unwrap();
    assert_ne!(r1, r2);

    // Each child reads only its own; the parent's refs and content are
    // untouched.
    assert_eq!(read_file(&c1, "/etc/issue").unwrap(), b"child-one");
    assert_eq!(read_file(&c2, "/etc/issue").unwrap(), b"child-two");
    assert_eq!(read_file(&parent, "/etc/issue").unwrap(), b"parent-v1");
    assert_eq!(read_ref_tree(&parent, "main"), Some(root));

    // Both children reopen cleanly on their own packs + the shared parent.
    drop(c1);
    drop(c2);
    let c1b = mount_layered(&s1, &pstore, &tmp.path().join("cache-c1b"), "main");
    let c2b = mount_layered(&s2, &pstore, &tmp.path().join("cache-c2b"), "main");
    assert_eq!(read_file(&c1b, "/etc/issue").unwrap(), b"child-one");
    assert_eq!(read_file(&c2b, "/etc/issue").unwrap(), b"child-two");
    assert_eq!(read_ref_tree(&c1b, "main"), Some(r1));
    assert_eq!(read_ref_tree(&c2b, "main"), Some(r2));
}

#[test]
fn layered_frozen_view() {
    let tmp = tempfile::tempdir().unwrap();
    let pstore = tmp.path().join("parent");
    let cstore = tmp.path().join("child");
    let (parent, root1) = parent_with_tree(&pstore, &tmp.path().join("cache-p"));

    let child = mount_layered(&cstore, &pstore, &tmp.path().join("cache-c"), "main");
    child.rollback(&root1).unwrap();
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"parent-v1");

    // The parent keeps appending and moves its own ref AFTER the child open.
    write_file(&parent, "/etc/issue", b"parent-v2").unwrap();
    write_file(&parent, "/post-fork", b"new").unwrap();
    let root2 = parent.commit().unwrap();
    assert_ne!(root1, root2);

    // The child's view is frozen: same bytes (no torn reads), no new paths,
    // its own ref untouched.
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"parent-v1");
    assert_eq!(read_file(&child, "/parent-file").unwrap(), b"np");
    let err = lp(&child, "/post-fork").expect_err("post-fork paths stay absent");
    assert_eq!(errno(&err), libc::ENOENT);
    assert_eq!(read_ref_tree(&child, "main"), Some(root1));
}

// ---------------------------------------------------------------------------
// Full in-process fork simulation
// ---------------------------------------------------------------------------

/// store_dump-style consistency check: open the store (layered when a parent
/// is given), rebuild EVERY ref's tree from scratch, and verify the expected
/// file contents read back through the object layer.
fn verify_store(store: &Path, parent: Option<&Path>, expect: &[(&str, &[u8])]) {
    let os = match parent {
        Some(p) => ObjectStore::new_pack_layered(
            store,
            ObjectStore::new_pack_read_only(p).expect("read-only parent open"),
        ),
        None => ObjectStore::new_pack(store),
    };
    os.init_layout().expect("verify open");
    let refs: Vec<_> = os
        .list_refs()
        .unwrap()
        .into_iter()
        .filter(|(name, _)| !agentvfs::retention::is_history_ref(name))
        .collect();
    assert_eq!(refs.len(), 1, "one ref per store in this scenario");
    for (name, target) in refs {
        assert_eq!(name, "main");
        let root = os.tree_root_for_ref(&target).expect("resolve commit target");
        let wt = WorkingTree::new();
        rebuild_working_tree(&root, &os, &wt).expect("ref rebuilds cleanly");
        for (path, content) in expect {
            let e = wt
                .lookup(path.as_bytes())
                .unwrap_or_else(|| panic!("{path} present in rebuilt tree"));
            assert_eq!(
                os.read_blob(&e.hash).expect("blob reads").as_slice(),
                *content,
                "{path} content"
            );
        }
    }
}

#[test]
fn inprocess_fork_simulation() {
    let tmp = tempfile::tempdir().unwrap();
    let pstore = tmp.path().join("parent");
    let s1 = tmp.path().join("child1");
    let s2 = tmp.path().join("child2");

    // Parent sandbox: a workload, then the boundary — quiesce, commit,
    // capture.
    let parent = mount_at(&pstore, &tmp.path().join("cache-p"), "main");
    write_file(&parent, "/etc/issue", b"fork-point").unwrap();
    write_file(&parent, "/shared.txt", b"shared").unwrap();
    assert_eq!(parent.flush_all_dirty().unwrap(), 0, "true boundary: no-op");
    let root = parent.commit().unwrap();
    let blob = parent.save_state().unwrap();

    // Two children, each on its own layered store (parent read-only),
    // restored from the same blob — fork by reference.
    let c1 = mount_layered(&s1, &pstore, &tmp.path().join("cache-c1"), "main");
    c1.restore_state(&blob).expect("child 1 restore");
    let c2 = mount_layered(&s2, &pstore, &tmp.path().join("cache-c2"), "main");
    c2.restore_state(&blob).expect("child 2 restore");

    // Both children read the pre-fork file identically; the child-local ref
    // names the parent's root (branching by reference).
    assert_eq!(read_file(&c1, "/etc/issue").unwrap(), b"fork-point");
    assert_eq!(read_file(&c2, "/etc/issue").unwrap(), b"fork-point");
    assert_eq!(read_ref_tree(&c1, "main"), Some(root));

    // The children diverge independently and commit; the parent (still the
    // single writer of its own store) continues and commits.
    write_file(&c1, "/etc/issue", b"child-1").unwrap();
    let r1 = c1.commit().unwrap();
    write_file(&c2, "/etc/issue", b"child-2").unwrap();
    let r2 = c2.commit().unwrap();
    write_file(&parent, "/etc/issue", b"parent-continues").unwrap();
    write_file(&parent, "/post-fork", b"parent-only").unwrap();
    parent.commit().unwrap();

    assert_eq!(read_file(&c1, "/etc/issue").unwrap(), b"child-1");
    assert_eq!(read_file(&c2, "/etc/issue").unwrap(), b"child-2");
    assert_eq!(read_file(&parent, "/etc/issue").unwrap(), b"parent-continues");
    assert_eq!(read_ref_tree(&c1, "main"), Some(r1));
    assert_eq!(read_ref_tree(&c2, "main"), Some(r2));

    drop(c1);
    drop(c2);
    drop(parent);

    // No corruption anywhere: every store's refs rebuild from scratch and
    // serve the expected bytes (children verified through the parent layer).
    verify_store(
        &pstore,
        None,
        &[
            ("/etc/issue", b"parent-continues"),
            ("/post-fork", b"parent-only"),
            ("/shared.txt", b"shared"),
        ],
    );
    verify_store(
        &s1,
        Some(&pstore),
        &[("/etc/issue", b"child-1"), ("/shared.txt", b"shared")],
    );
    verify_store(
        &s2,
        Some(&pstore),
        &[("/etc/issue", b"child-2"), ("/shared.txt", b"shared")],
    );

    // The dedup claim in miniature: each child pack holds only its
    // divergence, strictly less than the parent's full store.
    let (p_data, _) = pack_sizes(&pstore);
    let (c1_data, _) = pack_sizes(&s1);
    let (c2_data, _) = pack_sizes(&s2);
    assert!(
        c1_data < p_data && c2_data < p_data,
        "child packs hold only divergence: {c1_data}, {c2_data} vs parent {p_data}"
    );
}


#[test]
fn sandbox_children_fetch_and_merge_into_advanced_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let pstore = tmp.path().join("parent");
    let s1 = tmp.path().join("child1");
    let s2 = tmp.path().join("child2");
    let parent = mount_at(&pstore, &tmp.path().join("cache-p"), "main");
    write_file(&parent, "/shared.txt", b"fork-point").unwrap();
    parent.commit().unwrap();
    let state = parent.save_state().unwrap();

    let c1 = mount_layered(&s1, &pstore, &tmp.path().join("cache-c1"), "main");
    c1.restore_state(&state).unwrap();
    let c2 = mount_layered(&s2, &pstore, &tmp.path().join("cache-c2"), "main");
    c2.restore_state(&state).unwrap();
    write_file(&c1, "/child1.txt", b"child one").unwrap();
    c1.commit().unwrap();
    let c1_head = c1.object_store().read_ref("main").unwrap().unwrap();
    write_file(&c2, "/child2.txt", b"child two").unwrap();
    c2.commit().unwrap();
    let c2_head = c2.object_store().read_ref("main").unwrap().unwrap();

    write_file(&parent, "/parent-later.txt", b"parent after fork").unwrap();
    parent.commit().unwrap();
    let parent_head = parent.object_store().read_ref("main").unwrap().unwrap();
    let err = parent
        .fetch_ref(c1.object_store(), "main", "main", Some(parent_head))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(parent.object_store().read_ref("main").unwrap(), Some(parent_head));

    let fetched = parent
        .fetch_ref(c1.object_store(), "main", "remotes/child1/main", None)
        .unwrap();
    assert_eq!(fetched.commit, c1_head);
    assert!(fetched.stats.objects_present > 0);
    assert_eq!(c1.object_store().read_ref("main").unwrap(), Some(c1_head));
    let plan = parent.merge_plan("remotes/child1/main", "main").unwrap();
    assert!(matches!(plan.kind, agentvfs::merge::MergeKind::Merge));
    assert!(plan.conflicts.is_empty());
    let merged1 = parent.merge_commit(&plan.id).unwrap();
    assert_eq!(
        parent.object_store().read_commit(&merged1.commit).unwrap().parents,
        vec![parent_head, c1_head]
    );
    assert_eq!(read_file(&parent, "/child1.txt").unwrap(), b"child one");
    assert_eq!(read_file(&parent, "/parent-later.txt").unwrap(), b"parent after fork");

    parent
        .fetch_ref(c2.object_store(), "main", "remotes/child2/main", None)
        .unwrap();
    let plan = parent.merge_plan("remotes/child2/main", "main").unwrap();
    assert!(matches!(plan.kind, agentvfs::merge::MergeKind::Merge));
    assert!(plan.conflicts.is_empty());
    let merged2 = parent.merge_commit(&plan.id).unwrap();
    assert_eq!(
        parent.object_store().read_commit(&merged2.commit).unwrap().parents,
        vec![merged1.commit, c2_head]
    );
    assert_eq!(
        parent
            .object_store()
            .list_refs()
            .unwrap()
            .into_iter()
            .filter(|(name, _)| !agentvfs::retention::is_history_ref(name))
            .count(),
        3
    );

    drop(c1);
    drop(c2);
    let pending: Vec<_> = parent.object_store().drain_pending().into_iter().collect();
    parent.object_store().fsync_pending(&pending).unwrap();
    parent.gc_store(false).unwrap();
    assert_eq!(
        parent.object_store().read_commit(&merged2.commit).unwrap().parents,
        vec![merged1.commit, c2_head]
    );
    drop(parent);

    let parent = mount_at(&pstore, &tmp.path().join("cache-p-reopen"), "main");
    for (path, content) in [
        ("/shared.txt", b"fork-point".as_slice()),
        ("/child1.txt", b"child one".as_slice()),
        ("/child2.txt", b"child two".as_slice()),
        ("/parent-later.txt", b"parent after fork".as_slice()),
    ] {
        assert_eq!(read_file(&parent, path).unwrap(), content, "{path}");
    }
    assert_eq!(
        parent.object_store().read_ref("remotes/child1/main").unwrap(),
        Some(c1_head)
    );
    assert_eq!(
        parent.object_store().read_ref("remotes/child2/main").unwrap(),
        Some(c2_head)
    );
}

//! Phase 4 durability contract: the in-process restart matrix (spec: Crash
//! / restart matrix rows 1–4; drop-without-commit = crash, `AgentVfs::new`
//! again = restart). The QEMU rows live in scripts/gate4-durability.sh;
//! these pin the same semantics in CI.
//!
//!   (a) write, drop, reopen                 → absent; store opens clean
//!   (b) write + Tier-2 fsync, drop, reopen  → absent from tree; blob still
//!       present in the store (Tier 2 ≠ Tier 3)
//!   (c) write, commit, drop, reopen         → present
//!   (d) write A, commit, write B, drop      → A present, B absent
//!   (e) commit during concurrent writers    → every checkpoint root is a
//!       consistent prefix state, never torn
//!
//! The fixture mirrors tests/vfs.rs (integration test files are separate
//! crates, so the helpers are duplicated here).

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use agentvfs::inode_table::ROOT_ID;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use agentvfs::{rebuild_working_tree, Hash, WorkingTree};
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::api::filesystem::{
    Context, Entry, FileSystem, ZeroCopyReader, ZeroCopyWriter,
};
use nydus_api::ConfigV2;

// ---------------------------------------------------------------------------
// Fixture: same RAFS image as tests/vfs.rs, built once, shared read-only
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

const HELLO_CONTENT: &[u8] = b"hello, agentvfs\n";
const PROBE_V1: &[u8] = b"PROBE_V1\n";
const PROBE_V2: &[u8] = b"PROBE_V2\n";
const DEEP_CONTENT: &[u8] = b"deep base file\n";

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(|| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src = root.join("src");
        std::fs::create_dir_all(src.join("etc")).expect("mkdir etc");
        std::fs::write(src.join("hello.txt"), HELLO_CONTENT).expect("write hello");
        std::fs::write(src.join("etc/issue"), b"issue file\n").expect("write issue");
        // Deep base subtrees for the chain-completeness regression tests
        // below: a mutation under a base directory must be linked into the
        // committed root chain (Phase 4 gate-4 rung 2 regression).
        std::fs::create_dir_all(src.join("usr/local/bin")).expect("mkdir usr/local/bin");
        std::fs::write(src.join("usr/local/bin/probe"), PROBE_V1).expect("write probe");
        std::fs::create_dir_all(src.join("a/b/c")).expect("mkdir a/b/c");
        std::fs::write(src.join("a/b/c/deep.txt"), DEEP_CONTENT).expect("write deep");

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

/// Mount (or "restart": a fresh `AgentVfs::new` over the same store).
fn mount_at(store: &Path, cache: &Path, branch: &str) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, cache, store, branch);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// Mount with a nonzero auto-checkpoint interval (Phase 4 tuning knob).
fn mount_with_interval(store: &Path, cache: &Path, branch: &str, interval_secs: u64) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, cache, store, branch);
    let mut doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    doc.agentvfs.checkpoint_interval_secs = interval_secs;
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

// ---------------------------------------------------------------------------
// ZeroCopyReader/Writer test doubles (tests/vfs.rs pattern)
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
        // of the read; read_exact_at_volatile fills exactly `count` bytes.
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

/// Lookup every component of `path` from the root (tests/vfs.rs lp()).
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

fn split_parent(path: &str) -> (String, &str) {
    match path.rfind('/') {
        Some(0) => ("/".to_string(), &path[1..]),
        Some(i) => (path[..i].to_string(), &path[i + 1..]),
        None => ("/".to_string(), path),
    }
}

/// Create (or truncate) a file and write `data` to it through the trait.
/// `open_flags` are OR'd into the open/create flags (O_SYNC tests).
/// `tier2` issues an fsync before release.
fn write_file_opts(
    fs: &AgentVfs,
    path: &str,
    data: &[u8],
    open_flags: i32,
    tier2: bool,
) -> io::Result<()> {
    let c = ctx();
    let (ino, h, created_parent) = match lp(fs, path) {
        Ok(e) => {
            let (h, _, _) = fs.open(
                &c,
                e.inode,
                (libc::O_WRONLY | libc::O_TRUNC | open_flags) as u32,
                0,
            )?;
            (e.inode, h.expect("handle"), None)
        }
        // A miss reaches here as ENOENT either way (lp renders the armed
        // cache's zero-inode negatives as ENOENT).
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
            let (parent, name) = split_parent(path);
            let pino = lp(fs, &parent)?.inode;
            let args = CreateIn {
                flags: open_flags as u32,
                mode: 0o644,
                umask: 0,
                fuse_flags: 0,
            };
            let (e, h, _, _) = fs.create(&c, pino, &cstr(name), args)?;
            (e.inode, h.expect("handle"), Some(pino))
        }
        Err(e) => return Err(e),
    };
    if !data.is_empty() {
        let mut r = SliceReader::new(data);
        fs.write(&c, ino, h, &mut r, data.len() as u32, 0, None, false, 0, 0)?;
    }
    if tier2 {
        fs.fsync(&c, ino, false, h)?;
    }
    fs.flush(&c, ino, h, 0)?;
    fs.release(&c, ino, 0, h, false, false, None)?;
    if let Some(pino) = created_parent {
        fs.forget(&c, pino, 1);
    }
    fs.forget(&c, ino, 1);
    Ok(())
}

fn write_file(fs: &AgentVfs, path: &str, data: &[u8]) -> io::Result<()> {
    write_file_opts(fs, path, data, 0, false)
}

// ---------------------------------------------------------------------------
// (a) crash without commit: the write is gone; the store opens clean
// ---------------------------------------------------------------------------

#[test]
fn crash_without_commit_loses_write() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    {
        let fs = mount_at(&store, &tmp.path().join("cache"), "main");
        write_file(&fs, "/crash.txt", b"v1").unwrap();
        // drop without commit = crash.
    }
    // Restart: the store opens clean (pack recovery), the tree is the last
    // committed ref (none: empty over the base), the write is ABSENT — not
    // partial, not corrupt.
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    assert!(lp(&fs2, "/crash.txt").is_err());
    assert_eq!(read_file(&fs2, "/hello.txt").unwrap(), HELLO_CONTENT);
}

// ---------------------------------------------------------------------------
// (b) Tier 2: fsync orders bytes into the store; it is NOT a checkpoint
// ---------------------------------------------------------------------------

#[test]
fn tier2_fsync_persists_bytes_not_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let blob = {
        let mut fs = mount_at(&store, &tmp.path().join("cache"), "main");
        // §4bn flip: the deferred window is the default; this test verifies
        // the SYNCHRONOUS Tier-2 contract — pin the opt-out posture.
        fs.set_defer_fsync_ms_for_test(0);
        write_file_opts(&fs, "/durable.txt", b"tier2", 0, true).unwrap();
        let e = fs
            .working_tree()
            .lookup(b"/durable.txt")
            .expect("written file in the working tree");
        // The Tier-2 fsync drained the pending set: the blob is in the
        // fsynced prefix of the pack files.
        assert!(!fs.object_store().pending_snapshot().contains(&e.hash));
        // fsyncdir takes the same Tier-2 path (directory metadata).
        let c = ctx();
        let root = lp(&fs, "/").unwrap();
        let (dh, _) = fs.opendir(&c, root.inode, 0).unwrap();
        fs.fsyncdir(&c, root.inode, false, dh.expect("dir handle")).unwrap();
        e.hash
        // drop without commit = crash (fsync or not).
    };
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    // Tier 2 ≠ Tier 3: the file is absent from the tree...
    assert!(lp(&fs2, "/durable.txt").is_err());
    // ...but the blob survived as a pack record (compaction would reclaim
    // it; a checkpoint would have made it reachable).
    assert!(fs2.object_store().object_exists(&blob));
    assert_eq!(fs2.object_store().read_blob(&blob).unwrap(), b"tier2");
}

#[test]
fn osync_write_persists_and_fsyncs_per_write() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let mut fs = mount_at(&store, &tmp.path().join("cache"), "main");
    // §4bn flip: pin the synchronous posture (the deferred window is the
    // default now; this test verifies the sync path).
    fs.set_defer_fsync_ms_for_test(0);
    write_file_opts(&fs, "/sync.txt", b"osync", libc::O_SYNC, false).unwrap();
    // Every write on an O_SYNC handle persisted AND fsynced inline: nothing
    // left pending even though no fsync/flush-level Tier 2 was requested.
    assert!(fs.object_store().pending_snapshot().is_empty());
    let e = fs
        .working_tree()
        .lookup(b"/sync.txt")
        .expect("written file in the working tree");
    assert!(fs.object_store().object_exists(&e.hash));
}

fn ref_tree(fs: &AgentVfs, branch: &str) -> Option<Hash> {
    let target = fs.object_store().read_ref(branch).unwrap()?;
    Some(fs.object_store().tree_root_for_ref(&target).unwrap())
}

// ---------------------------------------------------------------------------
// (c) commit: restart state equals checkpoint state, exactly
// ---------------------------------------------------------------------------

#[test]
fn commit_survives_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let root = {
        let fs = mount_at(&store, &tmp.path().join("cache"), "main");
        write_file(&fs, "/committed.txt", b"v1").unwrap();
        let root = fs.commit().expect("commit");
        // The branch ref advanced to the returned root.
        assert_eq!(
            ref_tree(&fs, "main"),
            Some(root),
            "branch ref advanced to the commit root"
        );
        root
    };
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    assert_eq!(
        ref_tree(&fs2, "main"),
        Some(root),
        "ref survives restart"
    );
    assert_eq!(read_file(&fs2, "/committed.txt").unwrap(), b"v1");
    assert_eq!(read_file(&fs2, "/hello.txt").unwrap(), HELLO_CONTENT);
}

// ---------------------------------------------------------------------------
// (d) the checkpoint boundary is exact: A in, B out
// ---------------------------------------------------------------------------

#[test]
fn commit_boundary_is_exact() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    {
        let fs = mount_at(&store, &tmp.path().join("cache"), "main");
        write_file(&fs, "/a.txt", b"A").unwrap();
        fs.commit().expect("commit");
        write_file(&fs, "/b.txt", b"B").unwrap();
        // drop = crash: B is after the boundary.
    }
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    assert_eq!(read_file(&fs2, "/a.txt").unwrap(), b"A");
    assert!(lp(&fs2, "/b.txt").is_err());
}

// ---------------------------------------------------------------------------
// Auto-checkpoint (checkpoint_interval_secs): background commits until
// destroy()/drop stops the thread
// ---------------------------------------------------------------------------

#[test]
fn auto_checkpoint_thread_commits_and_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let fs = mount_with_interval(&store, &tmp.path().join("cache"), "main", 1);
    write_file(&fs, "/auto.txt", b"v1").unwrap();

    // No explicit commit: the background thread must advance the ref within
    // a couple of intervals.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let head = loop {
        if let Some(h) = fs.object_store().read_ref("main").unwrap() {
            break h;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "auto-checkpoint did not advance the ref"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };

    // destroy() stops the thread (joins it): the head cannot move after
    // destroy returns, and Drop afterwards is a no-op stop.
    fs.destroy();
    std::thread::sleep(std::time::Duration::from_millis(1300));
    assert_eq!(
        fs.object_store().read_ref("main").unwrap(),
        Some(head),
        "no checkpoint after destroy()"
    );
    drop(fs);

    // The auto-committed state is a real checkpoint: restart sees the file.
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    assert_eq!(read_file(&fs2, "/auto.txt").unwrap(), b"v1");
}

// ---------------------------------------------------------------------------
// (e) commit during concurrent writers: consistent prefix, never torn
// ---------------------------------------------------------------------------

#[test]
fn concurrent_writers_commit_consistent() {
    const WRITERS: usize = 4;
    const VERSIONS: usize = 50;

    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let fs = Arc::new(mount_at(&store, &tmp.path().join("cache"), "main"));

    // completed[i] = the newest version of /w{i}.txt whose write_file call
    // has fully returned (flush + release included).
    let completed: Arc<Vec<AtomicUsize>> =
        Arc::new((0..WRITERS).map(|_| AtomicUsize::new(usize::MAX)).collect());
    let mut writers = Vec::new();
    for i in 0..WRITERS {
        let fs = fs.clone();
        let completed = completed.clone();
        writers.push(std::thread::spawn(move || {
            for v in 0..VERSIONS {
                let content = format!("{i}:{v}");
                write_file(&fs, &format!("/w{i}.txt"), content.as_bytes()).unwrap();
                completed[i].store(v, Ordering::SeqCst);
            }
        }));
    }

    // Checkpoint in a loop until every writer finished; keep every root.
    let mut roots = Vec::new();
    loop {
        let done = (0..WRITERS).all(|i| completed[i].load(Ordering::SeqCst) == VERSIONS - 1);
        if done {
            break;
        }
        roots.push(fs.commit().expect("commit"));
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    for w in writers {
        w.join().expect("writer panicked");
    }
    // Final checkpoint captures the quiesced state.
    roots.push(fs.commit().expect("final commit"));
    let finals: Vec<usize> = (0..WRITERS).map(|_| VERSIONS - 1).collect();
    drop(fs);

    // Restart: every file present with its last completed content.
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    for (i, &last) in finals.iter().enumerate() {
        assert_eq!(
            read_file(&fs2, &format!("/w{i}.txt")).unwrap(),
            format!("{i}:{last}").into_bytes(),
        );
    }

    // Every intermediate checkpoint root rebuilds to a consistent prefix
    // state: a file is absent or carries a version its writer actually
    // completed — never torn, never a content that never existed.
    assert!(roots.len() >= 2, "checkpoint loop produced roots");
    for root in &roots {
        let wt = WorkingTree::new();
        rebuild_working_tree(root, fs2.object_store(), &wt)
            .expect("every checkpoint root rebuilds clean");
        for (i, &final_v) in finals.iter().enumerate() {
            let path = format!("/w{i}.txt").into_bytes();
            let Some(e) = wt.lookup(&path) else {
                continue; // not yet written at this checkpoint: fine
            };
            let content = fs2.object_store().read_blob(&e.hash).unwrap();
            // The empty blob is a consistent boundary state: create and the
            // ATOMIC_O_TRUNC open both persist an empty file before the
            // first flush lands ("a write lands entirely before or entirely
            // after the serialization boundary").
            if content.is_empty() {
                continue;
            }
            let text = String::from_utf8(content).expect("blob is the written utf8");
            let (wi, v) = text
                .split_once(':')
                .expect("content keeps the writer:version shape");
            assert_eq!(wi.parse::<usize>().unwrap(), i, "no cross-file mixup");
            let v = v.parse::<usize>().expect("version parses");
            assert!(
                v <= final_v,
                "checkpoint shows a version never completed: {text}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Chain-completeness regression tests (Phase 4 gate-4 rung 2): a sparse
// mutation under a base directory must be linked into the committed root
// chain — before the fix, the subtree tree object was written but never
// linked, so the mutation was silently lost at commit. `ensure_ancestors`
// synthesizes the missing ancestor dirs as `agentvfs.virtual` entries at
// mutation time; reads on them fall through to the RAFS base.
// ---------------------------------------------------------------------------

#[test]
fn copyup_under_base_dir_survives_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    // Pristine base attrs for the ancestor dirs, from an unmutated mount.
    let pristine = {
        let fs0 = mount_at(&store, &tmp.path().join("cache0"), "main");
        let e = lp(&fs0, "/usr/local").unwrap();
        (e.attr.st_mode, e.attr.st_nlink, e.attr.st_uid, e.attr.st_gid)
    };
    {
        let fs = mount_at(&store, &tmp.path().join("cache"), "main");
        assert_eq!(read_file(&fs, "/usr/local/bin/probe").unwrap(), PROBE_V1);
        // Overwrite the base file: whole-file copy-up under base dirs with
        // no WorkingTree entries yet.
        write_file(&fs, "/usr/local/bin/probe", PROBE_V2).unwrap();
        // Same mount, pre-commit: the synthesized ancestor serves the live
        // base attributes, identical to the pristine mount.
        let e = lp(&fs, "/usr/local").unwrap();
        assert_eq!(
            (e.attr.st_mode, e.attr.st_nlink, e.attr.st_uid, e.attr.st_gid),
            pristine,
            "virtual /usr/local must serve RAFS attrs pre-commit"
        );
        fs.commit().expect("commit");
    }
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    // The copied-up file is present in the committed tree with the new
    // content (the rung-2 regression).
    assert_eq!(read_file(&fs2, "/usr/local/bin/probe").unwrap(), PROBE_V2);
    // The ancestor dirs still report the base (RAFS) attributes after
    // restart, not overlay defaults.
    let e = lp(&fs2, "/usr/local").unwrap();
    assert_eq!(
        (e.attr.st_mode, e.attr.st_nlink, e.attr.st_uid, e.attr.st_gid),
        pristine,
        "virtual /usr/local must serve RAFS attrs after remount"
    );
    let e = lp(&fs2, "/usr").unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFDIR);
    // Base content elsewhere still resolves through the synthesized chain.
    assert_eq!(read_file(&fs2, "/hello.txt").unwrap(), HELLO_CONTENT);
    assert_eq!(read_file(&fs2, "/etc/issue").unwrap(), b"issue file\n");
    assert_eq!(read_file(&fs2, "/a/b/c/deep.txt").unwrap(), DEEP_CONTENT);
}

#[test]
fn create_under_deep_base_path_survives_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    {
        let fs = mount_at(&store, &tmp.path().join("cache"), "main");
        // Create at a 3-level base path (/a/b/c are all base-only dirs).
        write_file(&fs, "/a/b/c/new.txt", b"new under 3-level base").unwrap();
        fs.commit().expect("commit");
    }
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    assert_eq!(
        read_file(&fs2, "/a/b/c/new.txt").unwrap(),
        b"new under 3-level base"
    );
    // The base sibling is still visible through the synthesized chain.
    assert_eq!(read_file(&fs2, "/a/b/c/deep.txt").unwrap(), DEEP_CONTENT);
    let e = lp(&fs2, "/a/b").unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFDIR);
}

#[test]
fn tombstone_under_base_dir_survives_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    {
        let fs = mount_at(&store, &tmp.path().join("cache"), "main");
        let c = ctx();
        let parent = lp(&fs, "/a/b/c").unwrap();
        fs.unlink(&c, parent.inode, &cstr("deep.txt")).unwrap();
        fs.forget(&c, parent.inode, 1);
        assert!(lp(&fs, "/a/b/c/deep.txt").is_err());
        fs.commit().expect("commit");
    }
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    // The whiteout survived the commit: the base file stays unlinked.
    assert!(lp(&fs2, "/a/b/c/deep.txt").is_err());
    // The rest of the base is untouched.
    assert_eq!(read_file(&fs2, "/hello.txt").unwrap(), HELLO_CONTENT);
    assert_eq!(read_file(&fs2, "/etc/issue").unwrap(), b"issue file\n");
    lp(&fs2, "/a/b/c").expect("the base dir itself survives");
}

#[test]
fn pure_overlay_deep_path_survives_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    {
        let fs = mount_at(&store, &tmp.path().join("cache"), "main");
        let c = ctx();
        // /x and /x/y are overlay-only dirs (no RAFS ancestors anywhere).
        let ex = fs.mkdir(&c, ROOT_ID, &cstr("x"), 0o755, 0).unwrap();
        let ey = fs.mkdir(&c, ex.inode, &cstr("y"), 0o755, 0).unwrap();
        write_file(&fs, "/x/y/z.txt", b"pure overlay deep").unwrap();
        fs.forget(&c, ex.inode, 1);
        fs.forget(&c, ey.inode, 1);
        fs.commit().expect("commit");
    }
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    assert_eq!(read_file(&fs2, "/x/y/z.txt").unwrap(), b"pure overlay deep");
    // Overlay-only synthesized/real dirs report as directories and survive.
    let e = lp(&fs2, "/x/y").unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFDIR);
}

// ---------------------------------------------------------------------------
// Phase 17-F2: deferred Tier 2 (AGENTVFS_DEFER_FSYNC_MS mechanics)
// ---------------------------------------------------------------------------

#[test]
fn deferred_fsync_returns_before_sync_and_destroy_closes_window() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let (h_d, h_s) = {
        let mut fs = mount_at(&store, &tmp.path().join("cache"), "main");
        // A 60 s window: the flusher cannot fire in-test, so anything still
        // pending after an fsync-class op PROVES the op returned early.
        fs.set_defer_fsync_ms_for_test(60_000);
        write_file_opts(&fs, "/d.txt", b"defer", 0, true).unwrap();
        assert!(
            !fs.object_store().pending_snapshot().is_empty(),
            "deferred fsync returned only after the pack sync"
        );
        // O_SYNC writes take the same deferred path.
        write_file_opts(&fs, "/s.txt", b"osync", libc::O_SYNC, false).unwrap();
        assert!(
            !fs.object_store().pending_snapshot().is_empty(),
            "deferred O_SYNC write still fsynced inline"
        );
        let h_d = fs.working_tree().lookup(b"/d.txt").unwrap().hash;
        let h_s = fs.working_tree().lookup(b"/s.txt").unwrap().hash;
        (h_d, h_s)
        // drop => destroy: flusher stop + one final synchronous tier2_fsync.
    };
    // The destroy-time sync made the acknowledged bytes durable pack records
    // (uncommitted — they join no tree, the Tier-2-at-destroy shape).
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    assert!(fs2.object_store().object_exists(&h_d));
    assert!(fs2.object_store().object_exists(&h_s));
    assert!(lp(&fs2, "/d.txt").is_err());
}

#[test]
fn deferred_flusher_drains_within_window() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let mut fs = mount_at(&store, &tmp.path().join("cache"), "main");
    fs.set_defer_fsync_ms_for_test(20);
    write_file_opts(&fs, "/w.txt", b"flushme", 0, true).unwrap();
    // The flusher drains the pending set within ~one window; poll generously.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !fs.object_store().pending_snapshot().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "flusher never drained the pending set"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let e = fs.working_tree().lookup(b"/w.txt").unwrap();
    assert!(fs.object_store().object_exists(&e.hash));
    // A Tier-3 commit stays synchronously durable in deferred mode: after
    // restart the tree is exactly the checkpoint.
    let root = fs.commit().unwrap();
    drop(fs);
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), "main");
    let e2 = lp(&fs2, "/w.txt").expect("committed file present after restart");
    assert_eq!(e2.generation, 1);
    let head = ref_tree(&fs2, "main");
    assert_eq!(head, Some(root));
}

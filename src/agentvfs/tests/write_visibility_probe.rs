//! Write-visibility characterization probes (live-view bug diagnosis).
//!
//! These tests document CURRENT behavior of the mounted `AgentVfs` around
//! two suspects in the "pip installed but `ls site-packages` stays stale"
//! live-view bug class:
//!
//! T1 — parent-dir mtime/ctime across child-list mutations (base-backed
//!      and delta parents), plus the setattr/utimens restamp path that
//!      the mutators never invoke.
//! T2 — pip-shape merge exactness into a base-backed dir (pkg dir +
//!      `__init__.py` + dist-info + a rename-in), checked through three
//!      independent readdir shapes and direct lookups.
//! T3 — staged-write read-back through a SECOND handle (getattr size vs
//!      what a fresh O_RDONLY open can see, before and after flush).
//!
//! Characterization rules: correct-by-design behavior is ASSERTed; behavior
//! that is the suspected bug prints its values and asserts the CORRECT
//! behavior (so the test is RED if the bug is real), under a
//! `// CHARACTERIZATION:` marker.

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use agentvfs::inode_table::ROOT_ID;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use agentvfs::serialize_working_tree_v2;
use fuse_backend_rs::abi::fuse_abi::{stat64, CreateIn, SetattrValid};
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, ZeroCopyReader, ZeroCopyWriter,
};
use nydus_api::ConfigV2;

// ---------------------------------------------------------------------------
// Fixture: a minimal RAFS image with a POPULATED base-backed dir (/etc)
// ---------------------------------------------------------------------------

struct Fixture {
    _tmp: tempfile::TempDir,
    bootstrap: PathBuf,
    blobs: PathBuf,
}

static FIXTURE: OnceLock<Fixture> = OnceLock::new();

const ISSUE_CONTENT: &[u8] = b"issue file\n";
const MOTD_CONTENT: &[u8] = b"motd\n";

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
        // The shape under probe: a populated base-backed directory (/etc),
        // plus /bin with a BASE HARDLINK PAIR and /dev (the model_proptest
        // fixture's shape — the rename+hardlink regression replays it).
        let src = root.join("src");
        std::fs::create_dir_all(src.join("etc")).expect("mkdir etc");
        std::fs::create_dir_all(src.join("bin")).expect("mkdir bin");
        std::fs::create_dir_all(src.join("dev")).expect("mkdir dev");
        std::fs::create_dir_all(src.join("tmp")).expect("mkdir tmp");
        std::fs::write(src.join("etc/issue"), ISSUE_CONTENT).expect("write issue");
        std::fs::write(src.join("etc/motd"), MOTD_CONTENT).expect("write motd");
        std::fs::write(src.join("bin/tool"), b"tool-binary\n").expect("write tool");
        std::fs::hard_link(src.join("bin/tool"), src.join("bin/tool-link"))
            .expect("hardlink tool-link");
        std::fs::write(src.join("tmp/base.txt"), b"base\n").expect("write tmp base");
        std::fs::write(src.join("hello.txt"), b"hello\n").expect("write hello");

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

// ---------------------------------------------------------------------------
// Trait-call helpers (the vfs.rs harness idioms)
// ---------------------------------------------------------------------------

fn ctx() -> Context {
    Context::default()
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// Lookup every component of `path` from the root, forgetting intermediate
/// refs. The CALLER owns one lookup ref on the returned entry.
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

/// getattr, printing the time fields (the probe's raw material).
fn getattr_times(fs: &AgentVfs, ino: u64, label: &str) -> (i64, i64, i64, i64, i64) {
    let (st, _) = fs.getattr(&ctx(), ino, None).unwrap();
    eprintln!(
        "[{label}] ino={ino} mtime={}.{:09} ctime={}.{:09} size={} mode={:#o} nlink={}",
        st.st_mtime,
        st.st_mtime_nsec,
        st.st_ctime,
        st.st_ctime_nsec,
        st.st_size,
        st.st_mode,
        st.st_nlink
    );
    (
        st.st_mtime,
        st.st_mtime_nsec,
        st.st_ctime,
        st.st_ctime_nsec,
        st.st_size,
    )
}

/// Fresh opendir + readdir, names sorted (the `dir_entries` idiom, names only).
fn dir_names_opendir(fs: &AgentVfs, dino: u64) -> io::Result<Vec<Vec<u8>>> {
    let c = ctx();
    let (h, _) = fs.opendir(&c, dino, 0)?;
    let h = h.expect("dir handle");
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdir(&c, dino, h, 0, offset, &mut |de: DirEntry| {
            batch.push(de.name.to_vec());
            Ok(1)
        })?;
        if batch.is_empty() {
            break;
        }
        offset += batch.len() as u64;
        out.extend(batch);
    }
    fs.releasedir(&c, dino, 0, h)?;
    out.sort();
    Ok(out)
}

/// fh0 readdir (handle == 0): the p72 A2 shape.
fn dir_names_fh0(fs: &AgentVfs, dino: u64) -> io::Result<Vec<Vec<u8>>> {
    let c = ctx();
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdir(&c, dino, 0, 0, offset, &mut |de: DirEntry| {
            batch.push(de.name.to_vec());
            Ok(1)
        })?;
        if batch.is_empty() {
            break;
        }
        offset += batch.len() as u64;
        out.extend(batch);
    }
    out.sort();
    Ok(out)
}

/// fh0 readdirplus, names sorted; repays the plus-ref per consumed entry.
fn dir_names_readdirplus(fs: &AgentVfs, dino: u64) -> io::Result<Vec<Vec<u8>>> {
    let c = ctx();
    let mut out = Vec::new();
    let mut plus_refs = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdirplus(&c, dino, 0, 0, offset, &mut |de: DirEntry, e: Entry| {
            batch.push((de.name.to_vec(), de.offset));
            plus_refs.push(e.inode);
            Ok(1)
        })?;
        if batch.is_empty() {
            break;
        }
        offset = batch.last().unwrap().1;
        out.extend(batch.into_iter().map(|(n, _)| n));
    }
    out.sort();
    for ino in plus_refs {
        fs.forget(&c, ino, 1);
    }
    Ok(out)
}

/// create + write + flush under `parent` (the `write_file` create arm).
fn create_write_flush(fs: &AgentVfs, parent: u64, name: &str, data: &[u8]) -> io::Result<Entry> {
    let c = ctx();
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (e, h, _, _) = fs.create(&c, parent, &cstr(name), args)?;
    let h = h.expect("create handle");
    if !data.is_empty() {
        let mut r = SliceReader::new(data);
        fs.write(&c, e.inode, h, &mut r, data.len() as u32, 0, None, false, 0, 0)?;
    }
    fs.flush(&c, e.inode, h, 0)?;
    fs.release(&c, e.inode, 0, h, false, false, None)?;
    Ok(e)
}

/// Fresh lookup + O_RDONLY open + read-to-end; repays its refs.
fn read_through_fresh_open(fs: &AgentVfs, path: &str) -> io::Result<Vec<u8>> {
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

fn names_of(v: &[Vec<u8>]) -> Vec<&str> {
    v.iter().map(|n| std::str::from_utf8(n).unwrap()).collect()
}

/// One child-list mutation step: sleep a tick (so a correct restamp is
/// observable at nanosecond granularity), then print before/after.
fn tick() {
    std::thread::sleep(std::time::Duration::from_millis(10));
}

// ---------------------------------------------------------------------------
// T1 — parent dir mtime/ctime across child mutations
// ---------------------------------------------------------------------------

/// Steps through mkdir → create/write/flush → unlink/rmdir on a parent and
/// records the parent's mtime/ctime after each. On a POSIX filesystem every
/// one of these restamps the parent. The daemon's child-list mutators
/// (vfs.rs create/mkdir/mknod/symlink/link/unlink/rmdir/rename) bump the
/// dir cache and offer the attr to the notify coalescer, but restamp
/// nothing — a base-backed parent's attrs come from base_stat and stay
/// frozen at the image's values.
#[test]
fn t1_parent_dir_times_across_child_mutations() {
    let (_t, fs) = mount("main");
    let c = ctx();

    // --- base-backed parent: /etc from the fixture image -----------------
    let etc = lp(&fs, "/etc").unwrap();
    let (m0s, m0n, c0s, c0n, _) = getattr_times(&fs, etc.inode, "base /etc before");
    tick();
    fs.mkdir(&c, etc.inode, &cstr("probe-d"), 0o755, 0).unwrap();
    let (m1s, m1n, c1s, c1n, _) = getattr_times(&fs, etc.inode, "base /etc after mkdir");
    tick();
    let f = create_write_flush(&fs, etc.inode, "probe-f", b"pkg bytes\n").unwrap();
    let (m2s, m2n, c2s, c2n, _) = getattr_times(&fs, etc.inode, "base /etc after create+flush");
    tick();
    fs.unlink(&c, etc.inode, &cstr("probe-f")).unwrap();
    fs.rmdir(&c, etc.inode, &cstr("probe-d")).unwrap();
    let (m3s, m3n, c3s, c3n, _) = getattr_times(&fs, etc.inode, "base /etc after unlink+rmdir");
    fs.forget(&c, f.inode, 1);
    fs.forget(&c, etc.inode, 1);

    // The children themselves landed and left correctly (the merged view
    // works — this is the correct-by-design half of the story).
    // (Verified implicitly via T2's reader battery; here the listing after
    // cleanup is sanity-checked to be the pristine base set.)
    let etc2 = lp(&fs, "/etc").unwrap();
    let names = dir_names_opendir(&fs, etc2.inode).unwrap();
    fs.forget(&c, etc2.inode, 1);
    assert_eq!(names_of(&names), vec!["issue", "motd"], "cleanup restored the base listing");

    // PINNED CONTRACT (p123 fix): every child-list mutation restamps the
    // parent — the assertions express the CORRECT behavior and the fix
    // makes them green (they were RED against the pre-p123 code, where
    // the mtime never moved and a guest readdir cache keyed on it served
    // a stale listing forever).

    // --- delta-created parent (same battery) ------------------------------
    fs.mkdir(&c, ROOT_ID, &cstr("t1-delta"), 0o755, 0).unwrap();
    let d = lp(&fs, "/t1-delta").unwrap();
    let (dm0s, dm0n, dc0s, dc0n, _) = getattr_times(&fs, d.inode, "delta /t1-delta before");
    tick();
    fs.mkdir(&c, d.inode, &cstr("probe-d"), 0o755, 0).unwrap();
    let (dm1s, dm1n, dc1s, dc1n, _) = getattr_times(&fs, d.inode, "delta /t1-delta after mkdir");
    tick();
    let df = create_write_flush(&fs, d.inode, "probe-f", b"x\n").unwrap();
    let (dm2s, dm2n, dc2s, dc2n, _) =
        getattr_times(&fs, d.inode, "delta /t1-delta after create+flush");
    tick();
    fs.unlink(&c, d.inode, &cstr("probe-f")).unwrap();
    fs.rmdir(&c, d.inode, &cstr("probe-d")).unwrap();
    let (dm3s, dm3n, dc3s, dc3n, _) = getattr_times(&fs, d.inode, "delta /t1-delta after unlink+rmdir");
    fs.forget(&c, df.inode, 1);
    fs.forget(&c, d.inode, 1);

    // --- the restamp mechanism EXISTS and works when invoked --------------
    // setattr(utimens) on the base-backed /etc copy-ups the dir and stores
    // the override; afterwards getattr serves the new time. The child-list
    // mutators simply never call it.
    let etc3 = lp(&fs, "/etc").unwrap();
    let (sm0s, sm0n, _, _, _) = getattr_times(&fs, etc3.inode, "base /etc before utimens");
    let want = (sm0s + 1000, 123_456_789i64);
    let mut attr: stat64 = unsafe { std::mem::zeroed() };
    attr.st_mtime = want.0;
    attr.st_mtime_nsec = want.1;
    let (st, _) = fs
        .setattr(
            &c,
            etc3.inode,
            attr,
            None,
            SetattrValid::MTIME,
        )
        .unwrap();
    eprintln!(
        "[utimens /etc] setattr reply mtime={}.{:09} ctime={}.{:09}",
        st.st_mtime, st.st_mtime_nsec, st.st_ctime, st.st_ctime_nsec
    );
    let (sm1s, sm1n, sc1s, sc1n, _) = getattr_times(&fs, etc3.inode, "base /etc after utimens");
    fs.forget(&c, etc3.inode, 1);

    // --- asserts (everything above already printed) -----------------------

    // Base-backed /etc: POSIX restamp semantics, asserted as CORRECT
    // behavior — RED under the current code on purpose.
    assert!(
        (m1s, m1n) != (m0s, m0n),
        "BUG: mkdir did not restamp the base-backed parent's mtime ({}.{:09} -> {}.{:09})",
        m0s,
        m0n,
        m1s,
        m1n
    );
    assert!(
        (c1s, c1n) != (c0s, c0n),
        "BUG: mkdir did not restamp the base-backed parent's ctime"
    );
    assert!(
        (m2s, m2n) != (m1s, m1n),
        "BUG: create+flush did not restamp the base-backed parent's mtime"
    );
    assert!(
        (m3s, m3n) != (m2s, m2n),
        "BUG: unlink did not restamp the base-backed parent's mtime"
    );
    assert!(
        (c3s, c3n) != (c2s, c2n),
        "BUG: unlink/rmdir did not restamp the base-backed parent's ctime"
    );

    // PINNED CONTRACT (p123 fix): same restamp story on a delta dir —
    // the p120 premise (frozen dir attrs) was intentionally inverted.
    assert!(
        (dm1s, dm1n) != (dm0s, dm0n),
        "BUG: mkdir did not restamp the delta parent's mtime"
    );
    assert!(
        (dc1s, dc1n) != (dc0s, dc0n),
        "BUG: mkdir did not restamp the delta parent's ctime"
    );
    assert!(
        (dm3s, dm3n) != (dm2s, dm2n),
        "BUG: unlink did not restamp the delta parent's mtime"
    );
    assert!(
        (dc3s, dc3n) != (dc2s, dc2n),
        "BUG: unlink/rmdir did not restamp the delta parent's ctime"
    );

    // The restamp mechanism: correct-by-design, asserted green.
    assert_eq!((sm1s, sm1n), want, "setattr(utimens) override is served (mechanism exists)");
    assert_ne!((sm0s, sm0n), (sm1s, sm1n));
    // The utimens'd dir now serves the SAME stamp for mtime and ctime
    // (overlay_stat's single-stamp model) — a fact the restamp fix inherits.
    eprintln!(
        "[utimens /etc note] post-stamp mtime={}.{:09} ctime={}.{:09} (single-stamp model: {})",
        sm1s,
        sm1n,
        sc1s,
        sc1n,
        (sm1s, sm1n) == (sc1s, sc1n)
    );
}

// ---------------------------------------------------------------------------
// T2 — pip-shape merge exactness into a base-backed dir
// ---------------------------------------------------------------------------

/// Builds the pip shape under a base-backed parent (/etc) — a package dir
/// with `__init__.py`, a dist-info dir with a file, and a staging dir
/// renamed INTO the parent — then cross-checks the merge through THREE
/// readers (fresh opendir+readdir, fh0 readdir, fh0 readdirplus) and a
/// direct lookup of every new path.
#[test]
fn t2_pip_shape_merge_exactness_into_base_backed_dir() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let etc = lp(&fs, "/etc").unwrap();

    // The pip shape, on the base-backed parent:
    fs.mkdir(&c, etc.inode, &cstr("pkg"), 0o755, 0).unwrap();
    let pkg = lp(&fs, "/etc/pkg").unwrap();
    let init = create_write_flush(&fs, pkg.inode, "__init__.py", b"__version__ = '1.0'\n").unwrap();
    fs.mkdir(&c, etc.inode, &cstr("pkg-1.0.dist-info"), 0o755, 0).unwrap();
    let dist = lp(&fs, "/etc/pkg-1.0.dist-info").unwrap();
    let meta = create_write_flush(
        &fs,
        dist.inode,
        "METADATA",
        b"Name: pkg\nVersion: 1.0\n",
    )
    .unwrap();
    // The staging shape: build elsewhere, rename INTO the base-backed dir.
    fs.mkdir(&c, ROOT_ID, &cstr("t2-stage"), 0o755, 0).unwrap();
    let stage = lp(&fs, "/t2-stage").unwrap();
    fs.mkdir(&c, stage.inode, &cstr("p2"), 0o755, 0).unwrap();
    let p2src = lp(&fs, "/t2-stage/p2").unwrap();
    let p2f = create_write_flush(&fs, p2src.inode, "f.bin", b"staged-payload\n").unwrap();
    fs.rename(&c, stage.inode, &cstr("p2"), etc.inode, &cstr("p2"), 0)
        .unwrap();

    // Refs taken above that we keep until the end.
    let keep = [
        pkg.inode,
        init.inode,
        dist.inode,
        meta.inode,
        stage.inode,
        p2src.inode,
        p2f.inode,
    ];

    // The full expected listing of /etc after the merge.
    let want = vec![
        "issue",
        "motd",
        "p2",
        "pkg",
        "pkg-1.0.dist-info",
    ];

    // Reader A: fresh opendir + readdir.
    let a = dir_names_opendir(&fs, etc.inode).unwrap();
    eprintln!("[T2 reader A opendir+readdir /etc] {:?}", names_of(&a));
    assert_eq!(names_of(&a), want, "reader A (fresh opendir+readdir)");

    // Reader B: fh0 readdir (handle == 0).
    let b = dir_names_fh0(&fs, etc.inode).unwrap();
    eprintln!("[T2 reader B fh0 readdir /etc]        {:?}", names_of(&b));
    assert_eq!(names_of(&b), want, "reader B (fh0 readdir)");

    // Reader C: fh0 readdirplus.
    let cc = dir_names_readdirplus(&fs, etc.inode).unwrap();
    eprintln!("[T2 reader C fh0 readdirplus /etc]    {:?}", names_of(&cc));
    assert_eq!(names_of(&cc), want, "reader C (fh0 readdirplus)");

    // Every new path resolves via lookup, and staged/overlay content reads
    // back byte-for-byte.
    for p in [
        "/etc/pkg",
        "/etc/pkg/__init__.py",
        "/etc/pkg-1.0.dist-info",
        "/etc/pkg-1.0.dist-info/METADATA",
        "/etc/p2",
        "/etc/p2/f.bin",
    ] {
        let e = lp(&fs, p).unwrap_or_else(|err| panic!("lookup {p} failed: {err}"));
        eprintln!("[T2 lookup] {p} -> ino {}", e.inode);
        fs.forget(&c, e.inode, 1);
    }
    assert_eq!(
        read_through_fresh_open(&fs, "/etc/pkg/__init__.py").unwrap(),
        b"__version__ = '1.0'\n",
        "init content"
    );
    assert_eq!(
        read_through_fresh_open(&fs, "/etc/pkg-1.0.dist-info/METADATA").unwrap(),
        b"Name: pkg\nVersion: 1.0\n",
        "METADATA content"
    );
    assert_eq!(
        read_through_fresh_open(&fs, "/etc/p2/f.bin").unwrap(),
        b"staged-payload\n",
        "renamed-in content"
    );

    // The base files are untouched and readable alongside.
    assert_eq!(
        read_through_fresh_open(&fs, "/etc/issue").unwrap(),
        ISSUE_CONTENT,
        "base issue content survives the merge"
    );

    for ino in keep {
        fs.forget(&c, ino, 1);
    }
    fs.forget(&c, etc.inode, 1);
}

// ---------------------------------------------------------------------------
// T3 — staged-write read-back through a second signature
// ---------------------------------------------------------------------------

/// create → write (NO flush) → getattr size → fresh lookup+open(O_RDONLY)
/// read-back → flush → fresh open read-back. p80 (§4br) overlays the max
/// staged length across open handles onto GETATTR's size; since p123-sig2
/// the READ diverts to the exactly-one dirty staged sibling, so the fresh
/// reader sees the staged bytes too — stat and read agree across fds.
#[test]
fn t3_staged_write_read_back_second_handle() {
    let (_t, fs) = mount("main");
    let c = ctx();

    // H1: create + write 6 bytes at offset 0, NO flush.
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (e, h1, _, _) = fs.create(&c, ROOT_ID, &cstr("log.txt"), args).unwrap();
    let h1 = h1.expect("create handle");
    let payload: &[u8] = b"LOGGED";
    let mut r = SliceReader::new(payload);
    let w = fs
        .write(&c, e.inode, h1, &mut r, payload.len() as u32, 0, None, false, 0, 0)
        .unwrap();
    assert_eq!(w, payload.len(), "write accepted all 6 bytes");

    // getattr BEFORE flush: p80 overlays the staged length.
    let (st, _) = fs.getattr(&c, e.inode, None).unwrap();
    eprintln!(
        "[T3 getattr pre-flush] st_size={} (staged write of {} bytes, unflushed)",
        st.st_size,
        payload.len()
    );
    assert_eq!(
        st.st_size as usize,
        payload.len(),
        "getattr sees the staged size (p80 §4br — documented, correct-by-design)"
    );

    // H2: a fresh reader — lookup again, open O_RDONLY, read.
    let e2 = lp(&fs, "/log.txt").unwrap();
    eprintln!("[T3 fresh lookup] ino {} (same node: {})", e2.inode, e2.inode == e.inode);
    assert_eq!(e2.inode, e.inode, "the fresh lookup resolves the same node");
    let (h2, _, _) = fs.open(&c, e2.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h2 = h2.expect("read handle");
    let d0 = fs.read_sibling_diverts_for_test();
    let mut wv = VecWriter::default();
    let n2 = fs
        .read(&c, e2.inode, h2, &mut wv, 1 << 20, 0, None, 0)
        .unwrap();
    eprintln!(
        "[T3 H2 read] {n2} bytes, content={:?} (getattr said {})",
        &wv.0[..n2],
        st.st_size
    );
    fs.release(&c, e2.inode, 0, h2, false, false, None).unwrap();
    fs.forget(&c, e2.inode, 1);

    // flush H1, then a THIRD fresh open must see everything. (Run and
    // printed BEFORE the characterization assert so one run shows the full
    // fact set.)
    fs.flush(&c, e.inode, h1, 0).unwrap();
    let e3 = lp(&fs, "/log.txt").unwrap();
    let (h3, _, _) = fs.open(&c, e3.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h3 = h3.expect("read handle 3");
    let mut wv3 = VecWriter::default();
    let n3 = fs
        .read(&c, e3.inode, h3, &mut wv3, 1 << 20, 0, None, 0)
        .unwrap();
    eprintln!("[T3 H3 read post-flush] {n3} bytes, content={:?}", &wv3.0[..n3]);
    fs.release(&c, e3.inode, 0, h3, false, false, None).unwrap();
    fs.forget(&c, e3.inode, 1);
    assert_eq!(n3 as usize, payload.len(), "post-flush read length");
    assert_eq!(&wv3.0[..n3], payload, "post-flush content");

    let (st2, _) = fs.getattr(&c, e.inode, None).unwrap();
    eprintln!("[T3 getattr post-flush] st_size={}", st2.st_size);
    assert_eq!(st2.st_size as usize, payload.len(), "post-flush getattr size");

    // FIXED (p123-sig2): the fresh O_RDONLY handle read the dirty staged
    // sibling's bytes — read-your-writes across fds (the exactly-one
    // divert); getattr and read now agree on the staged view.
    assert_eq!(
        n2 as usize,
        payload.len(),
        "a fresh O_RDONLY handle serves the staged bytes via the sibling divert (getattr says {})",
        st.st_size
    );
    assert_eq!(&wv.0[..n2], payload, "second-handle read content exact");
    assert_eq!(
        fs.read_sibling_diverts_for_test(),
        d0 + 1,
        "the divert count moved exactly once"
    );

    fs.release(&c, e.inode, 0, h1, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
}

// ---------------------------------------------------------------------------
// p123 pins — the restamp fix's contract, one pin per reviewed clause
// ---------------------------------------------------------------------------

/// Remount a committed store (the `remount_reads_committed_tree` idiom,
/// tests/vfs.rs:135): per-test store/cache dirs the CALLER keeps alive.
fn mount_at_probe(store: &Path, cache: &Path, branch: &str) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, cache, store, branch);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// Fake sink capturing every pushed batch (the tests/vfs.rs NotifyCapture
/// idiom, copied so this file stays self-contained).
#[derive(Default)]
struct NotifyCapture {
    batches: std::sync::Mutex<Vec<agentvfs::notify::NotifyBatch>>,
    /// p124-sig4: how many times the swap path asked this sink to drop
    /// its queued attr-only batches (the wiring pin).
    drop_calls: std::sync::atomic::AtomicUsize,
    /// p124-ack: how many times the swap path waited for the guest's
    /// apply-ack, and what the last wait reported (the wiring + timeout
    /// path pin; the wait is instantaneous here — no delivery queue).
    wait_calls: std::sync::atomic::AtomicUsize,
    wait_applied_result: std::sync::atomic::AtomicBool,
}

impl NotifyCapture {
    fn set_wait_applied_result(&self, v: bool) {
        self.wait_applied_result
            .store(v, std::sync::atomic::Ordering::Relaxed);
    }
}

impl agentvfs::notify::NotifySink for NotifyCapture {
    fn push(&self, batch: agentvfs::notify::NotifyBatch) {
        self.batches.lock().expect("capture mutex").push(batch);
    }

    fn drop_pending_attr_updates(&self) -> usize {
        self.drop_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        0 // the capture holds no queue; the count is the pin
    }

    fn wait_applied(&self, timeout: std::time::Duration) -> bool {
        let _ = timeout;
        self.wait_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.wait_applied_result
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Install a capture sink with a liveness flag the test controls (the
/// `install_flagged_sink` idiom, tests/vfs.rs:3866).
fn install_flagged_sink(
    fs: &AgentVfs,
    sink: &Arc<NotifyCapture>,
) -> Arc<std::sync::atomic::AtomicBool> {
    let live = Arc::new(std::sync::atomic::AtomicBool::new(false));
    fs.install_notify_sink(sink.clone(), live.clone());
    live
}

/// Bounded kick-and-poll: repeat the flusher kick until `want` batches
/// land or the deadline passes. The first kick can race the freshly-
/// spawned flusher thread's own park (a lost notify_all), so a single
/// kick is not deterministic — the loop is (the p120 suite's fixed-cadence
/// tests never hit this because they mutate dozens of times before
/// kicking, giving the thread time to park).
fn wait_for_batches_kicked(fs: &AgentVfs, sink: &NotifyCapture, want: usize, deadline_ms: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(deadline_ms);
    loop {
        if sink.batches.lock().expect("capture mutex").len() >= want {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "flusher never delivered {want} batch(es)"
        );
        fs.notify_attr_flush_kick_for_test();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
/// p123 pin (a): create-over-existing does NOT restamp the parent — the
/// truncate arm keeps the child set unchanged, and POSIX leaves the
/// directory's mtime alone (only the FILE's stamp moves).
fn p123_pin_create_over_does_not_restamp_parent() {
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("p123-co"), 0o755, 0).unwrap();
    let d = lp(&fs, "/p123-co").unwrap();
    let f1 = create_write_flush(&fs, d.inode, "f", b"v1\n").unwrap();
    let f1_st = fs.getattr(&c, f1.inode, None).unwrap().0;
    let p1 = fs.getattr(&c, d.inode, None).unwrap().0;
    // Create over the SAME path (no O_EXCL): the truncate arm.
    let f2 = create_write_flush(&fs, d.inode, "f", b"second-version\n").unwrap();
    assert_eq!(f2.inode, f1.inode, "create-over keeps the occupant's nodeid");
    let f2_st = fs.getattr(&c, f2.inode, None).unwrap().0;
    let p2 = fs.getattr(&c, d.inode, None).unwrap().0;
    assert_eq!(
        (p2.st_mtime, p2.st_mtime_nsec),
        (p1.st_mtime, p1.st_mtime_nsec),
        "create-over must NOT restamp the parent (child set unchanged)"
    );
    assert!(
        (f2_st.st_mtime, f2_st.st_mtime_nsec) > (f1_st.st_mtime, f1_st.st_mtime_nsec),
        "the FILE's own stamp moves through the truncate arm"
    );
    assert_eq!(
        read_through_fresh_open(&fs, "/p123-co/f").unwrap(),
        b"second-version\n",
        "create-over replaced the content"
    );
    fs.forget(&c, f1.inode, 1);
    fs.forget(&c, d.inode, 1);
}

#[test]
/// p123 pin (b): a cross-dir rename restamps BOTH parents; a same-dir
/// rename restamps the one parent. Covers delta↔delta and delta→base.
fn p123_pin_rename_restamps_both_and_one_parents() {
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("p123-r-a"), 0o755, 0).unwrap();
    fs.mkdir(&c, ROOT_ID, &cstr("p123-r-b"), 0o755, 0).unwrap();
    let a = lp(&fs, "/p123-r-a").unwrap();
    let b = lp(&fs, "/p123-r-b").unwrap();
    let f = create_write_flush(&fs, a.inode, "f", b"move me\n").unwrap();
    let a0 = fs.getattr(&c, a.inode, None).unwrap().0;
    let b0 = fs.getattr(&c, b.inode, None).unwrap().0;

    // Cross-dir (delta → delta): both restamp.
    fs.rename(&c, a.inode, &cstr("f"), b.inode, &cstr("g"), 0).unwrap();
    let a1 = fs.getattr(&c, a.inode, None).unwrap().0;
    let b1 = fs.getattr(&c, b.inode, None).unwrap().0;
    assert!(
        (a1.st_mtime, a1.st_mtime_nsec) > (a0.st_mtime, a0.st_mtime_nsec),
        "the moved-OUT parent restamps"
    );
    assert!(
        (b1.st_mtime, b1.st_mtime_nsec) > (b0.st_mtime, b0.st_mtime_nsec),
        "the moved-IN parent restamps"
    );

    // Same-dir: exactly one parent to stamp.
    let b2 = fs.getattr(&c, b.inode, None).unwrap().0;
    fs.rename(&c, b.inode, &cstr("g"), b.inode, &cstr("h"), 0).unwrap();
    let b3 = fs.getattr(&c, b.inode, None).unwrap().0;
    assert!(
        (b3.st_mtime, b3.st_mtime_nsec) > (b2.st_mtime, b2.st_mtime_nsec),
        "the same-dir rename restamps its one parent"
    );

    // Cross into a BASE-BACKED parent: /etc restamps too.
    let etc = lp(&fs, "/etc").unwrap();
    let e0 = fs.getattr(&c, etc.inode, None).unwrap().0;
    fs.rename(&c, b.inode, &cstr("h"), etc.inode, &cstr("h"), 0).unwrap();
    let e1 = fs.getattr(&c, etc.inode, None).unwrap().0;
    let b4 = fs.getattr(&c, b.inode, None).unwrap().0;
    assert!(
        (e1.st_mtime, e1.st_mtime_nsec) > (e0.st_mtime, e0.st_mtime_nsec),
        "the base-backed moved-IN parent restamps"
    );
    assert!(
        (b4.st_mtime, b4.st_mtime_nsec) > (b3.st_mtime, b3.st_mtime_nsec),
        "the delta moved-OUT parent restamps again"
    );
    assert_eq!(
        read_through_fresh_open(&fs, "/etc/h").unwrap(),
        b"move me\n",
        "the moved file rides along"
    );
    for ino in [f.inode, a.inode, b.inode, etc.inode] {
        fs.forget(&c, ino, 1);
    }
}

#[test]
/// p123 pin (c): the ATTR_UPDATE push carries the MOVED stamp — with a
/// live flagged sink, a mkdir under the base-backed /etc offers the
/// parent's attr; the captured record's mtime equals the post-mutation
/// getattr (and exceeds the pre-mutation one), so the push re-arms the
/// guest's mtime-keyed readdir cache with the fresh listing generation.
fn p123_pin_notify_attr_update_carries_moved_stamp() {
    use agentvfs::notify::NotifyRecord;
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, std::sync::atomic::Ordering::Release);
    // Pin the cadence beyond the test's timescale: the ONLY flush is the
    // explicit kick (the p120 dedup test's pattern).
    fs.set_notify_flush_ms_for_test(3_600_000);
    let c = ctx();

    let etc = lp(&fs, "/etc").unwrap();
    let pre = fs.getattr(&c, etc.inode, None).unwrap().0;
    fs.mkdir(&c, etc.inode, &cstr("httpbin"), 0o755, 0).unwrap();
    let post = fs.getattr(&c, etc.inode, None).unwrap().0;
    assert!(
        (post.st_mtime, post.st_mtime_nsec) > (pre.st_mtime, pre.st_mtime_nsec),
        "precondition: the mkdir moved the base-backed parent's stamp"
    );
    assert_eq!(
        fs.attr_update_offer_count_for_test(),
        1,
        "the mutator offered the parent's attr"
    );
    wait_for_batches_kicked(&fs, &sink, 1, 2000);
    let batches = sink.batches.lock().unwrap();
    assert_eq!(batches.len(), 1);
    let records = batches[0].records();
    assert_eq!(records.len(), 1, "one ATTR_UPDATE for the one parent");
    match &records[0] {
        NotifyRecord::AttrUpdate {
            nodeid,
            attr,
            ..
        } => {
            assert_eq!(*nodeid, etc.inode);
            eprintln!(
                "[pin c] pushed mtime={}.{:09} vs getattr mtime={}.{:09}",
                attr.mtime, attr.mtimensec, post.st_mtime, post.st_mtime_nsec
            );
            assert_eq!(
                attr.mtime as i64, post.st_mtime,
                "the push carries the post-restamp mtime"
            );
            assert_eq!(
                attr.mtimensec as i64, post.st_mtime_nsec,
                "the push carries the post-restamp nanoseconds"
            );
            assert_ne!(
                (attr.mtime as i64, attr.mtimensec as i64),
                (pre.st_mtime, pre.st_mtime_nsec),
                "the push is NOT the frozen pre-fix stamp"
            );
        }
        other => panic!("expected ATTR_UPDATE, got {other:?}"),
    }
    fs.forget(&c, etc.inode, 1);
}

#[test]
/// p123 pin (d): the restamp is INSIDE the commit boundary — the committed
/// tree serves the moved mtime after the branch ref is rewritten and the
/// store is reopened fresh (the `remount_reads_committed_tree` idiom:
/// serialize_working_tree_v2 + write_ref + remount; tests/vfs.rs:1554).
/// Chosen seam: a real reopen (cheap here — one extra AgentVfs::new), so
/// the assertion exercises the full commit/restore path rather than a
/// serialize-only probe.
fn p123_pin_restamp_survives_checkpoint_roundtrip() {
    let (tmp, fs) = mount("main");
    let c = ctx();
    let etc = lp(&fs, "/etc").unwrap();
    let pre = fs.getattr(&c, etc.inode, None).unwrap().0;
    fs.mkdir(&c, etc.inode, &cstr("pkg"), 0o755, 0).unwrap();
    let post = fs.getattr(&c, etc.inode, None).unwrap().0;
    assert!(
        (post.st_mtime, post.st_mtime_nsec) > (pre.st_mtime, pre.st_mtime_nsec),
        "precondition: the mkdir moved /etc's stamp"
    );

    // Checkpoint: serialize the tree, write objects, advance the ref.
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(fs.working_tree(), fs.object_store(), &mut written, None)
        .expect("serialize");
    fs.object_store().write_ref("main", &root).expect("write_ref");
    drop(fs);

    // Reopen the SAME store on a fresh blob cache.
    let fs2 = mount_at_probe(
        &tmp.path().join("store"),
        &tmp.path().join("cache2"),
        "main",
    );
    let etc2 = lp(&fs2, "/etc").unwrap();
    let reopened = fs2.getattr(&c, etc2.inode, None).unwrap().0;
    eprintln!(
        "[pin d] served mtime after reopen={}.{:09} (committed pre-drop={}.{:09})",
        reopened.st_mtime, reopened.st_mtime_nsec, post.st_mtime, post.st_mtime_nsec
    );
    assert_eq!(
        (reopened.st_mtime, reopened.st_mtime_nsec),
        (post.st_mtime, post.st_mtime_nsec),
        "the reopened store serves the moved mtime (restamp inside the commit)"
    );
    // The child rode along, and a FRESH mutation on the reopened mount
    // restamps monotonically on top of the committed stamp.
    let pkg = lp(&fs2, "/etc/pkg").unwrap();
    fs2.forget(&c, pkg.inode, 1);
    create_write_flush(&fs2, etc2.inode, "more", b"x\n").unwrap();
    let bumped = fs2.getattr(&c, etc2.inode, None).unwrap().0;
    assert!(
        (bumped.st_mtime, bumped.st_mtime_nsec) > (reopened.st_mtime, reopened.st_mtime_nsec),
        "post-reopen mutations keep moving the stamp forward"
    );
    fs2.forget(&c, etc2.inode, 1);
}

// ---------------------------------------------------------------------------
// p123-sig2 pins — the cross-fd staged-write visibility contract
// ---------------------------------------------------------------------------

#[test]
/// sig-2: TWO dirty staged writers on one node — reachable, not prevented
/// (H2's create-over keeps the occupant's nodeid, and both handles then
/// write unflushed). Concurrent unsynchronized writers have no POSIX read
/// ordering to honor: the reader falls through to the COMMITTED view and
/// the divert count does NOT move (no arbitration is invented).
fn t4_two_dirty_writers_fall_through_to_committed() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    // H1: create + unflushed write (dirty staged).
    let (e1, h1, _, _) = fs.create(&c, ROOT_ID, &cstr("t4.log"), args).unwrap();
    let h1 = h1.expect("h1");
    let first: &[u8] = b"first-writer\n";
    let mut r = SliceReader::new(first);
    fs.write(&c, e1.inode, h1, &mut r, first.len() as u32, 0, None, false, 0, 0)
        .unwrap();
    // H2: create-over the SAME path — same node, second unflushed write.
    let (e2, h2, _, _) = fs.create(&c, ROOT_ID, &cstr("t4.log"), args).unwrap();
    let h2 = h2.expect("h2");
    assert_eq!(e2.inode, e1.inode, "create-over keeps the occupant's nodeid");
    let second: &[u8] = b"second-writer!\n";
    let mut r2 = SliceReader::new(second);
    fs.write(&c, e2.inode, h2, &mut r2, second.len() as u32, 0, None, false, 0, 0)
        .unwrap();
    // The committed view is the create blob (empty): neither write flushed.
    let d0 = fs.read_sibling_diverts_for_test();
    let (h3, _, _) = fs.open(&c, e1.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h3 = h3.expect("reader");
    let mut wv = VecWriter::default();
    let n = fs
        .read(&c, e1.inode, h3, &mut wv, 1 << 20, 0, None, 0)
        .unwrap();
    eprintln!(
        "[t4 two-dirty-writers read] {n} bytes (both writers staged, committed empty)"
    );
    assert_eq!(
        fs.read_sibling_diverts_for_test(),
        d0,
        ">1 dirty staged siblings: no divert, no arbitration"
    );
    assert_eq!(n, 0, "the reader sees the committed (empty) view");
    fs.release(&c, e1.inode, 0, h3, false, false, None).unwrap();
    for (ino, h) in [(e1.inode, h1), (e2.inode, h2)] {
        fs.release(&c, ino, 0, h, false, false, None).unwrap();
        fs.forget(&c, ino, 1);
    }
}

#[test]
/// sig-2: compound-RO declines while a dirty staged writer exists (the
/// reply would land KEEP_CACHE folios from a moving target), and the
/// stock open+read that follows diverts to the staged bytes instead.
fn t5_compound_ro_declines_dirty_stage_then_stock_read_diverts() {
    let (_t, mut fs) = mount("main");
    fs.set_compound_ro_for_test(true);
    let c = ctx();
    // A committed small file: the compound path serves it normally.
    let e = create_write_flush(&fs, ROOT_ID, "t5.txt", b"committed-bytes\n").unwrap();
    let (out, content) = fs.compound_ro(&c, e.inode, 128 * 1024).unwrap();
    assert_eq!(content, b"committed-bytes\n", "baseline: clean file serves");
    assert_eq!(out.content_size, content.len() as u64);
    fs.forget(&c, e.inode, 1);
    // Dirty staged sibling: create-over + unflushed write on the same node.
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (e1, h1, _, _) = fs.create(&c, ROOT_ID, &cstr("t5.txt"), args).unwrap();
    let h1 = h1.expect("h1");
    let staged: &[u8] = b"DIRTY-STAGED\n";
    let mut r = SliceReader::new(staged);
    fs.write(&c, e1.inode, h1, &mut r, staged.len() as u32, 0, None, false, 0, 0)
        .unwrap();
    // Decline: empty reply (the existing per-file decline shape).
    let (out2, content2) = fs.compound_ro(&c, e1.inode, 128 * 1024).unwrap();
    assert_eq!(out2.content_size, 0, "decline on the dirty staged sibling");
    assert!(content2.is_empty());
    // The stock open+read that replaces the compound fill diverts.
    let d0 = fs.read_sibling_diverts_for_test();
    let (h2, _, _) = fs.open(&c, e1.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h2 = h2.expect("stock reader");
    let mut wv = VecWriter::default();
    let n = fs
        .read(&c, e1.inode, h2, &mut wv, 1 << 20, 0, None, 0)
        .unwrap();
    assert_eq!(fs.read_sibling_diverts_for_test(), d0 + 1, "stock read diverts");
    assert_eq!(&wv.0[..n], staged, "the diverted bytes are the staged view");
    fs.release(&c, e1.inode, 0, h2, false, false, None).unwrap();
    fs.release(&c, e1.inode, 0, h1, false, false, None).unwrap();
    fs.forget(&c, e1.inode, 1);
}

#[test]
/// sig-2: a CLEAN staged sibling (flushed handle, stage kept as a clean
/// mirror) is NOT a divert — the committed tree holds the bytes, and the
/// divert count stays put while the read returns them.
fn t6_clean_staged_sibling_serves_committed_without_divert() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (e1, h1, _, _) = fs.create(&c, ROOT_ID, &cstr("t6.txt"), args).unwrap();
    let h1 = h1.expect("h1");
    let flushed: &[u8] = b"flushed-bytes\n";
    let mut r = SliceReader::new(flushed);
    fs.write(&c, e1.inode, h1, &mut r, flushed.len() as u32, 0, None, false, 0, 0)
        .unwrap();
    // The flush drains the stage into the tree and flips the handle CLEAN
    // (the staged mirror stays, the dirty mark does not).
    fs.flush(&c, e1.inode, h1, 0).unwrap();
    let d0 = fs.read_sibling_diverts_for_test();
    let (h2, _, _) = fs.open(&c, e1.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h2 = h2.expect("reader");
    let mut wv = VecWriter::default();
    let n = fs
        .read(&c, e1.inode, h2, &mut wv, 1 << 20, 0, None, 0)
        .unwrap();
    assert_eq!(
        fs.read_sibling_diverts_for_test(),
        d0,
        "clean staged sibling: committed serve, no divert"
    );
    assert_eq!(&wv.0[..n], flushed, "the committed bytes come back");
    fs.release(&c, e1.inode, 0, h2, false, false, None).unwrap();
    fs.release(&c, e1.inode, 0, h1, false, false, None).unwrap();
    fs.forget(&c, e1.inode, 1);
}

// ---------------------------------------------------------------------------
// p123 regression: model_proptest random case — rename of a base dir
// holding a base hardlink group, then a create inside the moved dir.
// ---------------------------------------------------------------------------

/// write `data` at `off` through a fresh open (the model harness's
/// write_at: open O_WRONLY, write, FLUSH, release — the bytes land in
/// the tree, no dirty sibling is left behind).
fn write_at_probe(fs: &AgentVfs, path: &str, off: u64, data: &[u8]) {
    let c = ctx();
    let e = lp(fs, path).expect("write_at lookup");
    let (h, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let h = h.expect("write handle");
    let mut r = SliceReader::new(data);
    fs.write(&c, e.inode, h, &mut r, data.len() as u32, off, None, false, 0, 0)
        .unwrap();
    fs.flush(&c, e.inode, h, 0).unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
}

#[test]
/// The model_proptest random case, replayed exactly: a base dir (/bin)
/// holding a base hardlink pair (tool + tool-link) sees a member write
/// (copy-up), gets RENAMED into /dev, then takes a create — whose p123
/// restamp touches the moved dir. The merged listing of the moved dir
/// must still include BOTH group members plus the new child.
fn rename_dir_with_base_hardlink_group_restamped_listing_stays_exact() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let dev = lp(&fs, "/dev").unwrap();
    let etc = lp(&fs, "/etc").unwrap();

    // The exact op stream from the failing proptest case:
    create_write_flush(&fs, dev.inode, "b", b"one").unwrap(); // #0 CreateFile(/dev/b)
    write_at_probe(&fs, "/hello.txt", 13, b"XYZ"); // #1 Write(/hello.txt @13)
    write_at_probe(&fs, "/bin/tool", 10, b"PQ"); // #2 Write(/bin/tool @10)
    fs.symlink(&c, &cstr("/hello.txt"), dev.inode, &cstr("d"))
        .unwrap(); // #3 Symlink(/dev/d)
    fs.forget(&c, dev.inode, 1);
    let dev = lp(&fs, "/dev").unwrap();
    create_write_flush(&fs, dev.inode, "c", b"z").unwrap(); // #5 CreateFile(/dev/c)
    write_at_probe(&fs, "/dev/c", 4, b"WXYZ"); // #6 Write(/dev/c @16)
    let motd = lp(&fs, "/etc/motd").unwrap(); // #7 Rename(/etc/motd -> /etc/e)
    fs.rename(&c, etc.inode, &cstr("motd"), etc.inode, &cstr("e"), 0)
        .unwrap();
    fs.forget(&c, motd.inode, 1);
    fs.forget(&c, etc.inode, 1);
    // #9 Rename(/bin -> /dev/a) — the base dir with the hardlink pair.
    fs.rename(&c, ROOT_ID, &cstr("bin"), dev.inode, &cstr("a"), 0)
        .unwrap();
    // #12 CreateFile(/dev/a/e) — the create whose p123 restamp used to
    // materialize the moved dir's VIRTUAL anchor entry and drop its
    // agentvfs.base_prefix (the copy_up rebuild read only the image
    // xattrs), orphaning the base-children projection.
    let dev_a = lp(&fs, "/dev/a").unwrap();
    create_write_flush(&fs, dev_a.inode, "e", b"q").unwrap();

    // The merged listing of the moved dir: BOTH hardlink members (tool
    // overlay via the copy-up, tool-link still base) plus the new child.
    let want = vec!["e", "tool", "tool-link"];
    let a = dir_names_opendir(&fs, dev_a.inode).unwrap();
    eprintln!("[repro opendir+readdir /dev/a] {:?}", names_of(&a));
    assert_eq!(names_of(&a), want, "reader A (fresh opendir+readdir)");
    let b = dir_names_fh0(&fs, dev_a.inode).unwrap();
    eprintln!("[repro fh0 readdir /dev/a]        {:?}", names_of(&b));
    assert_eq!(names_of(&b), want, "reader B (fh0 readdir)");
    // lookup resolves each member; content intact through the new names.
    let link = lp(&fs, "/dev/a/tool-link").unwrap_or_else(|err| {
        panic!("lookup /dev/a/tool-link failed: {err}");
    });
    fs.forget(&c, link.inode, 1);
    let tool = lp(&fs, "/dev/a/tool").unwrap();
    fs.forget(&c, tool.inode, 1);
    // A FRESH resolve of the moved dir (the get_or_alloc rafs_path
    // refresh on a key hit) must not disturb the base merge: re-list.
    let dev_a2 = lp(&fs, "/dev/a").unwrap();
    assert_eq!(dev_a2.inode, dev_a.inode, "the anchor identity is stable");
    let a2 = dir_names_opendir(&fs, dev_a2.inode).unwrap();
    assert_eq!(names_of(&a2), want, "listing exact after a fresh resolve");
    let link2 = lp(&fs, "/dev/a/tool-link").unwrap();
    fs.forget(&c, link2.inode, 1);
    assert_eq!(
        read_through_fresh_open(&fs, "/dev/a/tool").unwrap(),
        b"tool-binarPQ", // the @10 write overwrote the trailing "y\n"
        "the copy-up'd member's content rides the rename"
    );
    fs.forget(&c, dev_a2.inode, 1);
    fs.forget(&c, dev.inode, 1);
}


// ---------------------------------------------------------------------------
// p124 — reset-cell probe regression: the /tmp coverage probe stays PRESENT
// in the guest after an in-place drained rollback. Reproduce the notify
// surface in-process, variant matrix.
// ---------------------------------------------------------------------------

/// One matrix cell: build the c1/pre/post shape, roll back with the delta,
/// report the notify surface. `delta_tmp` = /tmp created as a delta dir
/// instead of the fixture's base dir; `pre_before_c1` = the pre file (and
/// its /tmp restamp) happen BEFORE c1; `open_dirty` = a /tmp file held
/// OPEN+DIRTY across the swap (the live-server log shape).
fn p124_cell(label: &str, delta_tmp: bool, pre_before_c1: bool, open_dirty: bool) {
    let (_t, mut fs) = mount("main");
    // The notify surface: armed by default; a LIVE flagged sink lifts the
    // TTLs (the production post-LISTEN posture). Pin the cadence beyond the
    // test's timescale so the coalescer NEVER tick-flushes: the only pushes
    // are the swap's own INVAL batch (direct) and the explicit kick below.
    // p125: pin the verb-head early push OFF — this cell's subject is the
    // p124 post-swap contract (exactly one batch); the early push's own
    // pins live in tests/vfs.rs's p125 cells.
    fs.set_notify_early_for_test(false);
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, std::sync::atomic::Ordering::Release);
    fs.set_notify_flush_ms_for_test(3_600_000);
    let c = ctx();

    // /tmp: base (fixture) or delta (mkdir), per the variant.
    let tmp_ino = if delta_tmp {
        fs.mkdir(&c, ROOT_ID, &cstr("tmpd"), 0o755, 0).unwrap();
        lp(&fs, "/tmpd").unwrap().inode
    } else {
        lp(&fs, "/tmp").unwrap().inode
    };
    let tmp = |fs: &AgentVfs| {
        if delta_tmp {
            lp(fs, "/tmpd").unwrap()
        } else {
            lp(fs, "/tmp").unwrap()
        }
    };
    let tmp_path = if delta_tmp { "/tmpd" } else { "/tmp" };
    let (dir, tag) = if delta_tmp { ("tmpd", "tmpd") } else { ("tmp", "tmp") };
    let _ = (dir, tag);

    let n0 = fs.inode_table().get(tmp_ino).unwrap().generation;
    eprintln!("[{label}] /{dir} ino={tmp_ino} gen(pre)={n0}");

    // c1: the pre file committed (this restamps /tmp via sig-1 when it
    // happens before c1).
    if pre_before_c1 {
        create_write_flush(&fs, tmp_ino, "agentstate-cov-c1-pre.bin", b"pre\n").unwrap();
    }
    let root1 = fs.commit().unwrap();
    let g1 = fs.inode_table().get(tmp_ino).unwrap().generation;
    eprintln!("[{label}] /{dir} gen(post-c1)={g1}");

    // Post-c1 mutations: the probe file (created AFTER c1), and the
    // open-dirty log shape.
    let tmp_now = tmp(&fs);
    create_write_flush(
        &fs,
        tmp_now.inode,
        "agentstate-cov-c1-post.bin",
        b"post\n",
    )
    .unwrap();
    let mut keep: Option<(u64, u64)> = None;
    if open_dirty {
        let args = CreateIn {
            flags: 0,
            mode: 0o644,
            umask: 0,
            fuse_flags: 0,
        };
        let (se, sh, _, _) = fs.create(&c, tmp_now.inode, &cstr("asrun-srv.log"), args).unwrap();
        let sh = sh.expect("srv handle");
        let mut r = SliceReader::new(b"serving\n");
        fs.write(&c, se.inode, sh, &mut r, 8, 0, None, false, 0, 0).unwrap();
        keep = Some((se.inode, sh)); // held OPEN + DIRTY across the swap
    }
    let g2 = fs.inode_table().get(tmp_ino).unwrap().generation;
    eprintln!("[{label}] /{dir} gen(pre-swap)={g2}");

    // The swap, exactly as the verb runs it.
    let ops = fs.rollback_with_delta(&root1).unwrap();
    let batches = sink.batches.lock().unwrap();
    eprintln!("[{label}] ops={ops:?}");
    for (bi, b) in batches.iter().enumerate() {
        for r in b.records() {
            eprintln!("[{label}] batch[{bi}] record={r:?}");
        }
    }

    // The invariants under test.
    let post = tmp(&fs);
    let g3 = fs.inode_table().get(tmp_ino).unwrap().generation;
    eprintln!("[{label}] /{dir} gen(post-swap)={g3}");
    let probe = format!("{tmp_path}/agentstate-cov-c1-post.bin");
    let lookup = lp(&fs, &probe);
    eprintln!("[{label}] post-swap lookup({probe}) = {:?}", lookup.as_ref().map(|e| e.inode));
    assert!(
        lookup.is_err(),
        "daemon-side: the post-c1 probe file must be gone after the swap"
    );

    // The sympy opposite-direction shape: committed paths must STILL
    // resolve post-swap, and the batch must carry no records for them.
    let pre = format!("{tmp_path}/agentstate-cov-c1-pre.bin");
    if pre_before_c1 {
        let e = lp(&fs, &pre).unwrap_or_else(|err| {
            panic!("committed {pre} must resolve post-swap: {err}");
        });
        fs.forget(&c, e.inode, 1);
        if !delta_tmp {
            // base.txt exists only under the fixture's BASE /tmp.
            let base = format!("{tmp_path}/base.txt");
            let eb = lp(&fs, &base).unwrap_or_else(|err| {
                panic!("base {base} must resolve post-swap: {err}");
            });
            fs.forget(&c, eb.inode, 1);
        }
        for b in batches.iter() {
            for r in b.records() {
                if let agentvfs::notify::NotifyRecord::InvalEntry { name, .. } = r {
                    let n = String::from_utf8_lossy(name);
                    assert!(
                        n != "agentstate-cov-c1-pre.bin" && n != "base.txt",
                        "bogus INVAL for a committed/base path: {n}"
                    );
                }
            }
        }
    }

    // p124 coarse flip: the swap pushes exactly one INVALIDATE_ALL batch
    // (the precise per-path INVAL proved guest-side-fragile — the apply's
    // fuse_ilookup misses hot parents wholesale, 103/105 on the probe
    // kernel). The coarse escape is the one invalidation that provably
    // works for collapsed/forgotten parents.
    assert_eq!(batches.len(), 1, "one swap batch: {batches:?}");
    assert!(
        batches[0].is_invalidate_all(),
        "the swap batch is the INVALIDATE_ALL coarse escape: {batches:?}"
    );
    assert!(batches[0].records().is_empty());
    eprintln!("[{label}] swap batch = INVALIDATE_ALL (coarse escape)");

    // The stale-offer check (p124 fix): the coalescer's pre-swap offers
    // are DROPPED at the swap point — the kick must produce NO post-swap
    // batch (a stale ATTR_UPDATE re-arming pre-swap attrs is the torn
    // stale-view shape).
    drop(batches);
    fs.notify_attr_flush_kick_for_test();
    std::thread::sleep(std::time::Duration::from_millis(300));
    fs.notify_attr_flush_kick_for_test();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let batches = sink.batches.lock().unwrap();
    eprintln!("[{label}] post-swap batches total={}", batches.len());
    assert_eq!(
        batches.len(),
        1,
        "no post-swap ATTR_UPDATE may flush (pre-swap offers are dropped at the swap point)"
    );

    // Hygiene: the open-dirty handle rides the swap (staged cleared).
    if let Some((ino, h)) = keep {
        fs.release(&c, ino, 0, h, false, false, None).unwrap();
        fs.forget(&c, ino, 1);
    }
    fs.forget(&c, post.inode, 1);
    fs.forget(&c, tmp_ino, 1);
}

#[test]
fn p124_matrix_open_dirty_base_tmp() {
    p124_cell("i-base+pre+open-dirty", false, true, true);
}

#[test]
fn p124_matrix_no_open_dirty() {
    p124_cell("ii-base+pre+no-open", false, true, false);
}

#[test]
fn p124_matrix_no_pre_restamp() {
    p124_cell("iii-base+nopre+open-dirty", false, false, true);
}

#[test]
fn p124_matrix_delta_tmp() {
    p124_cell("iv-delta+pre+open-dirty", true, true, true);
}

#[test]
/// p124-sig4 wiring pin: the swap path asks the notify sink to drop its
/// queued attr-only batches exactly once per rollback (the drained-
/// rollback SIGSTOP freezes the guest's notify worker; queued pre-swap
/// attr refreshes must not replay ahead of the swap's INVAL batch at
/// GO). The queue-side semantics live in the vendored channel's unit
/// test (nydusd virtiofs notify_tests).
fn p124_sig4_swap_drops_queued_attr_batches() {
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, std::sync::atomic::Ordering::Release);
    fs.set_notify_flush_ms_for_test(3_600_000);
    let c = ctx();

    let tmp = lp(&fs, "/tmp").unwrap();
    create_write_flush(&fs, tmp.inode, "agentstate-cov-c1-pre.bin", b"pre\n").unwrap();
    let root1 = fs.commit().unwrap();
    create_write_flush(&fs, tmp.inode, "agentstate-cov-c1-post.bin", b"post\n").unwrap();

    assert_eq!(
        sink.drop_calls.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "no drop before the swap"
    );
    fs.rollback_with_delta(&root1).unwrap();
    assert_eq!(
        sink.drop_calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the swap asked the sink to drop queued attr batches exactly once"
    );
    fs.forget(&c, tmp.inode, 1);
}

#[test]
/// p124-ack wiring pins: a swap with a non-empty INVAL batch on a LIVE
/// channel waits for the guest's apply-ack exactly once; a DARK channel
/// never waits; a timeout (the capture reporting not-applied) does not
/// fail the verb — the TTL backstop owns correctness and the census
/// gauge counts it (not observable in-process; the behavior pinned here
/// is that the rollback completes with the correct post-state either
/// way).
fn p124_ack_wait_wiring() {
    let c = ctx();

    // Live channel, non-empty swap: one wait, applied (instant capture).
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, std::sync::atomic::Ordering::Release);
    fs.set_notify_flush_ms_for_test(3_600_000);
    let tmp = lp(&fs, "/tmp").unwrap();
    create_write_flush(&fs, tmp.inode, "ack-pre.bin", b"pre\n").unwrap();
    let root1 = fs.commit().unwrap();
    create_write_flush(&fs, tmp.inode, "ack-post.bin", b"post\n").unwrap();
    sink.set_wait_applied_result(true);
    fs.rollback_with_delta(&root1).unwrap();
    assert_eq!(
        sink.wait_calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the live swap waited for the apply-ack exactly once"
    );
    let probe = lp(&fs, "/tmp/ack-post.bin");
    assert!(probe.is_err(), "post-swap daemon view correct after the ack");
    fs.forget(&c, tmp.inode, 1);

    // Dark channel: no wait at all.
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(false, std::sync::atomic::Ordering::Release);
    fs.set_notify_for_test(false);
    fs.set_notify_flush_ms_for_test(3_600_000);
    let tmp = lp(&fs, "/tmp").unwrap();
    create_write_flush(&fs, tmp.inode, "ack-dark-pre.bin", b"pre\n").unwrap();
    let root1 = fs.commit().unwrap();
    create_write_flush(&fs, tmp.inode, "ack-dark-post.bin", b"post\n").unwrap();
    fs.rollback_with_delta(&root1).unwrap();
    assert_eq!(
        sink.wait_calls.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "a dark channel never waits"
    );
    fs.forget(&c, tmp.inode, 1);

    // Timeout path: the capture reports not-applied; the verb proceeds
    // and the post-state is still correct (the TTL backstop's contract).
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, std::sync::atomic::Ordering::Release);
    fs.set_notify_flush_ms_for_test(3_600_000);
    sink.set_wait_applied_result(false);
    let tmp = lp(&fs, "/tmp").unwrap();
    create_write_flush(&fs, tmp.inode, "ack-to-pre.bin", b"pre\n").unwrap();
    let root1 = fs.commit().unwrap();
    create_write_flush(&fs, tmp.inode, "ack-to-post.bin", b"post\n").unwrap();
    let ops = fs.rollback_with_delta(&root1).unwrap();
    assert!(!ops.is_empty(), "the timeout path still swaps");
    assert!(lp(&fs, "/tmp/ack-to-post.bin").is_err());
    assert_eq!(
        sink.wait_calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the timeout path waited once"
    );
    fs.forget(&c, tmp.inode, 1);
}

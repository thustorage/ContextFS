//! Phase 25 block-hybrid integration tests (spec:
//! docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md
//! §4): the same op battery runs (a) through the fs arm's FileSystem trait
//! and (b) as a replayed overlayfs UPPER image on the block arm; the
//! committed CAS trees must match with inode ids normalized (the harvest
//! mints ids from final content while the fs arm's create/copy-up mint from
//! empty/copy-time content — the spec §6 cell-1 amendment; guest-invisible
//! within a lineage). Plus: two-checkpoint upper accumulation with stale
//! reconciliation, and the image-builder round-trip oracle.
//!
//! Upper images are built unprivileged: staging dir + `mke2fs -d` (preserves
//! modes, sec-mtimes, xattrs, hardlinks — all probe-verified), then a
//! `debugfs -w` fixup pass for what -d cannot express (whiteout char 0:0
//! devices via `cd`+`mknod`, ns mtime pins via i_mtime_extra, uid/gid pins).

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use agentvfs::inode_table::ROOT_ID;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use agentvfs::working_tree::{Entry as WtEntry, EntryKind};
use agentvfs::{hash_to_hex, ObjectStore};
use fuse_backend_rs::abi::fuse_abi::{stat64, CreateIn, SetattrValid};
use fuse_backend_rs::api::filesystem::{
    Context, Entry, FileSystem, ZeroCopyReader, ZeroCopyWriter,
};
use nydus_api::ConfigV2;

// ---------------------------------------------------------------------------
// Fixture (same shape as tests/vfs.rs): small RAFS image + per-test stores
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
const MOTD_CONTENT: &[u8] = b"motd\n";

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(|| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src = root.join("src");
        std::fs::create_dir_all(src.join("etc")).expect("mkdir etc");
        std::fs::create_dir_all(src.join("bin")).expect("mkdir bin");
        std::fs::write(src.join("hello.txt"), HELLO_CONTENT).expect("write hello");
        std::fs::write(src.join("etc/motd"), MOTD_CONTENT).expect("write motd");
        std::fs::write(src.join("bin/tool"), b"tool-binary\n").expect("write tool");
        std::fs::hard_link(src.join("bin/tool"), src.join("bin/tool-link")).expect("hardlink");
        std::os::unix::fs::symlink("../hello.txt", src.join("etc/hello-link")).expect("symlink");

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
            .expect("run nydus-image");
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

fn have_tools() -> bool {
    ["debugfs", "mke2fs"].iter().all(|t| {
        Command::new(t)
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

fn config_json(blobs: &Path, cache: &Path, store: &Path, block: Option<(&Path, u64)>) -> String {
    let block_json = match block {
        Some((dir, mb)) => format!(
            r#", "block": {{ "images_dir": "{}", "upper_mb": {} }}"#,
            dir.display(),
            mb
        ),
        None => String::new(),
    };
    format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main"{} }}
}}"#,
        blobs.display(),
        cache.display(),
        store.display(),
        block_json
    )
}

fn mount_at(store: &Path, cache: &Path, block: Option<(&Path, u64)>) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, cache, store, block);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// p59c: mount with the block `capture_dir` knob set — the harvest copy +
/// scratch relocate onto `capture`. Same double-parse as `mount_at`.
fn mount_at_capture(
    store: &Path,
    cache: &Path,
    images: &Path,
    upper_mb: u64,
    capture: &Path,
) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main", "block": {{ "images_dir": "{}", "upper_mb": {}, "capture_dir": "{}" }} }}
}}"#,
        f.blobs.display(),
        cache.display(),
        store.display(),
        images.display(),
        upper_mb,
        capture.display()
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// p60a: mount with the block `build_pacer` knob set — the builder paces
/// its staging/image writeback (`sync_file_range` front-load + post-mke2fs
/// staging DONTNEED). Same double-parse as `mount_at`.
fn mount_at_pacer(store: &Path, cache: &Path, images: &Path, upper_mb: u64) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main", "block": {{ "images_dir": "{}", "upper_mb": {}, "build_pacer": true }} }}
}}"#,
        f.blobs.display(),
        cache.display(),
        store.display(),
        images.display(),
        upper_mb
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// p60b: mount with the block `build_debounce_ms` knob set — the async
/// builder holds each speculative kick for the quiesce window (a kick
/// landing inside the hold replaces the root and resets the quiet clock);
/// the synchronous ensure-image path is never debounced. Same double-parse
/// as `mount_at`.
fn mount_at_debounce(
    store: &Path,
    cache: &Path,
    images: &Path,
    upper_mb: u64,
    debounce_ms: u64,
) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main", "block": {{ "images_dir": "{}", "upper_mb": {}, "build_debounce_ms": {} }} }}
}}"#,
        f.blobs.display(),
        cache.display(),
        store.display(),
        images.display(),
        upper_mb,
        debounce_ms
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// p61: mount with the block `lazy_build` knob set — the per-commit async
/// builder kick is suppressed at `finish_checkpoint` (the worker stays
/// alive and idle; the synchronous ensure-image path still builds on
/// demand). Same double-parse as `mount_at`.
fn mount_at_lazy(store: &Path, cache: &Path, images: &Path, upper_mb: u64) -> AgentVfs {
    std::fs::create_dir_all(cache).expect("mkdir cache");
    let f = fixture();
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main", "block": {{ "images_dir": "{}", "upper_mb": {}, "lazy_build": true }} }}
}}"#,
        f.blobs.display(),
        cache.display(),
        store.display(),
        images.display(),
        upper_mb
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new")
}

/// `.copy-*` staging files under a dir (a missing dir counts 0 — the
/// capture root's uppers/ always exists once mounted, so leniency hides
/// nothing here).
fn staging_copies(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with(".copy-"))
                .count()
        })
        .unwrap_or(0)
}

/// The daemon's per-run capture root (`<capture_dir>/agentvfs-<pid>`); the
/// in-test mount IS the daemon, so the pid is the test process's.
fn capture_run_root(capture: &Path) -> PathBuf {
    capture.join(format!("agentvfs-{}", std::process::id()))
}

// ---------------------------------------------------------------------------
// Trait-call helpers (tests/vfs.rs shapes)
// ---------------------------------------------------------------------------

fn ctx() -> Context {
    Context::default()
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn zeroed_stat() -> stat64 {
    unsafe { std::mem::zeroed() }
}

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
    struct W(Vec<u8>);
    impl io::Write for W {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl ZeroCopyWriter for W {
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
            // SAFETY: borrows the Vec tail for the read's duration only.
            let slice = unsafe {
                fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                    &mut self.0[start..start + count],
                )
            };
            f.read_exact_at_volatile(slice, off)?;
            Ok(count)
        }
    }
    let c = ctx();
    let e = lp(fs, path)?;
    let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0)?;
    let h = h.expect("handle");
    let mut out = W(Vec::new());
    loop {
        let mut w = W(Vec::new());
        let n = fs.read(&c, e.inode, h, &mut w, 1 << 20, out.0.len() as u64, None, 0)?;
        if n == 0 {
            break;
        }
        out.0.extend_from_slice(&w.0[..n]);
        if n < (1 << 20) {
            break;
        }
    }
    fs.release(&c, e.inode, 0, h, false, false, None)?;
    fs.forget(&c, e.inode, 1);
    Ok(out.0)
}

fn write_file(fs: &AgentVfs, path: &str, data: &[u8]) -> io::Result<()> {
    struct R {
        data: Vec<u8>,
        pos: usize,
    }
    impl io::Read for R {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = std::cmp::min(buf.len(), self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }
    impl ZeroCopyReader for R {
        fn read_to(
            &mut self,
            f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
            count: usize,
            off: u64,
        ) -> io::Result<usize> {
            let n = std::cmp::min(count, self.data.len() - self.pos);
            // SAFETY: borrows our bytes for the write's duration only.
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
    let c = ctx();
    match lp(fs, path) {
        Ok(e) => {
            let (h, _, _) = fs.open(&c, e.inode, (libc::O_WRONLY | libc::O_TRUNC) as u32, 0)?;
            let h = h.expect("handle");
            if !data.is_empty() {
                let mut r = R {
                    data: data.to_vec(),
                    pos: 0,
                };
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
                let mut r = R {
                    data: data.to_vec(),
                    pos: 0,
                };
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

fn pin_mtime(fs: &AgentVfs, path: &str, sec: i64, nsec: i64) {
    let c = ctx();
    let e = lp(fs, path).expect("lp for mtime pin");
    let mut st = zeroed_stat();
    st.st_mtime = sec;
    st.st_mtime_nsec = nsec;
    fs.setattr(&c, e.inode, st, None, SetattrValid::MTIME)
        .unwrap_or_else(|e| panic!("setattr mtime {path}: {e}"));
    fs.forget(&c, e.inode, 1);
}

fn chmod(fs: &AgentVfs, path: &str, mode: u32) {
    let c = ctx();
    let e = lp(fs, path).expect("lp for chmod");
    let mut st = zeroed_stat();
    st.st_mode = (libc::S_IFREG | mode) as u32;
    fs.setattr(&c, e.inode, st, None, SetattrValid::MODE)
        .unwrap_or_else(|e| panic!("chmod {path}: {e}"));
    fs.forget(&c, e.inode, 1);
}

// ---------------------------------------------------------------------------
// Committed-tree reader with inode-id normalization
// ---------------------------------------------------------------------------

/// One committed-tree entry, normalized for cross-arm comparison: inode ids
/// become per-tree group indices (first-seen order over the path-sorted
/// walk is deterministic), so the arms' different mint inputs (empty blob
/// on create / final content on harvest) don't mask real divergence.
#[derive(Debug, PartialEq, Eq)]
struct NormEntry {
    kind: EntryKind,
    mode: u32,
    uid: u32,
    gid: u32,
    hash: String,
    mtime: Option<(i64, u32)>,
    /// Guest-visible xattrs (agentvfs.* reserved names lifted/hidden).
    xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
    device: Option<(u32, u32)>,
    opaque: bool,
    virtual_dir: bool,
    shared: bool,
    group: Option<usize>,
}

fn ref_tree(store: &ObjectStore, branch: &str) -> agentvfs::Hash {
    let target = store
        .read_ref(branch)
        .expect("read ref")
        .unwrap_or_else(|| panic!("branch {branch} never committed"));
    store.tree_root_for_ref(&target).expect("resolve commit target")
}

fn committed(store: &Path, branch: &str) -> BTreeMap<Vec<u8>, NormEntry> {
    let s = ObjectStore::new_pack_read_only(store).expect("open store ro");
    let root = ref_tree(&s, branch);
    let mut raw: BTreeMap<Vec<u8>, WtEntry> = BTreeMap::new();
    let mut stack: Vec<(agentvfs::Hash, Vec<u8>)> = vec![(root, b"/".to_vec())];
    while let Some((hash, prefix)) = stack.pop() {
        let body = s.read_tree(&hash).expect("read tree");
        let entries = agentvfs::deserialize_tree_entries(&body).expect("deserialize");
        for (name, entry) in entries {
            let mut path = prefix.clone();
            if path != b"/" {
                path.push(b'/');
            }
            path.extend_from_slice(&name);
            if entry.kind == EntryKind::Tree {
                stack.push((entry.hash, path.clone()));
            }
            raw.insert(path, entry);
        }
    }
    let mut groups: BTreeMap<agentvfs::Hash, usize> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for (path, e) in raw {
        let mut xattrs = BTreeMap::new();
        let mut mtime = None;
        let mut device = None;
        let mut opaque = false;
        let mut virtual_dir = false;
        let mut shared = false;
        let mut group = None;
        if let Some(ah) = e.attrs {
            let block = agentvfs::read_attrs_block(&s, &ah).expect("attrs block");
            for (n, v) in &block.xattrs {
                match n.as_slice() {
                    b"agentvfs.mtime" => {
                        assert_eq!(v.len(), 12, "mtime xattr shape");
                        mtime = Some((
                            i64::from_le_bytes(v[..8].try_into().unwrap()),
                            u32::from_le_bytes(v[8..12].try_into().unwrap()),
                        ));
                    }
                    b"agentvfs.opaque" => opaque = true,
                    b"agentvfs.virtual" => virtual_dir = true,
                    b"agentvfs.shared" => shared = true,
                    _ => {
                        xattrs.insert(n.clone(), v.clone());
                    }
                }
            }
            device = block.device;
            if let Some(id) = block.inode_id {
                let next = groups.len();
                group = Some(*groups.entry(id).or_insert(next));
            }
        }
        out.insert(
            path,
            NormEntry {
                kind: e.kind,
                mode: e.mode,
                uid: e.uid,
                gid: e.gid,
                // Tree entries carry the patched tree-OBJECT hash, which
                // absorbs the children's attrs blocks verbatim — including
                // the un-normalized inode ids. The children are compared
                // directly as entries, so the dir hash adds only id noise.
                hash: if e.kind == EntryKind::Tree {
                    "<tree>".to_string()
                } else {
                    hash_to_hex(&e.hash)
                },
                mtime,
                xattrs,
                device,
                opaque,
                virtual_dir,
                shared,
                group,
            },
        );
    }
    out
}

// ---------------------------------------------------------------------------
// The upper-image replay (staging + mke2fs -d + debugfs -w fixups)
// ---------------------------------------------------------------------------

/// The parity battery, block-arm side: staging content for /upper plus the
/// debugfs fixup commands. Returns (staging tmp, fixup cmds) so tests can
/// extend between checkpoints.
fn battery_upper_staging() -> (tempfile::TempDir, Vec<String>) {
    let tmp = tempfile::tempdir().expect("staging");
    let u = tmp.path().join("upper");
    std::fs::create_dir_all(u.join("newdir")).expect("mkdir newdir");
    std::fs::write(u.join("newdir/f1"), b"p25 f1 content\n").expect("f1");
    std::fs::write(u.join("rep.txt"), b"rep v2 final\n").expect("rep");
    std::fs::write(u.join("newdir/hl-a"), b"shared hl\n").expect("hl-a");
    std::fs::hard_link(u.join("newdir/hl-a"), u.join("newdir/hl-b")).expect("hl-b");
    std::os::unix::fs::symlink("/hello.txt", u.join("newdir/l1")).expect("l1");
    // Sec-precision pins ride mke2fs -d; ns pins are restored by the fixup.
    pin_host_mtime(&u.join("newdir"), 1700000001, 7);
    pin_host_mtime(&u.join("newdir/f1"), 1700000000, 123456789);
    pin_host_mtime(&u.join("newdir/l1"), 1700000011, 987654321);
    pin_host_mtime(&u.join("newdir/hl-a"), 1700000022, 0);
    pin_host_mtime(&u.join("rep.txt"), 1700000033, 55);
    let mut cmds = vec![
        "sif /upper/newdir i_mtime_extra 28".to_string(), // 7 << 2
        "sif /upper/newdir/f1 i_mtime_extra 493827156".to_string(), // 123456789 << 2
        "sif /upper/newdir/l1 i_mtime_extra 3950617284".to_string(), // 987654321 << 2
        "sif /upper/rep.txt i_mtime_extra 220".to_string(),          // 55 << 2
        "sif /upper/newdir/f1 i_mode 0100640".to_string(),
        "ea_set /upper/newdir/f1 user.p25 \"one\"".to_string(),
        // The battery's guest identities are 0:0 (Context::default).
    ];
    for p in [
        "/upper/newdir",
        "/upper/newdir/f1",
        "/upper/newdir/l1",
        "/upper/newdir/hl-a",
        "/upper/newdir/hl-b",
        "/upper/rep.txt",
    ] {
        cmds.push(format!("sif {p} i_uid 0"));
        cmds.push(format!("sif {p} i_gid 0"));
    }
    // The whiteout for the deleted base file (bare-name mknod after cd).
    cmds.push("cd /upper".to_string());
    cmds.push("mknod hello.txt c 0 0".to_string());
    cmds.push("cd /".to_string());
    (tmp, cmds)
}

fn pin_host_mtime(path: &Path, sec: i64, nsec: i64) {
    let times = [
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
    ];
    let c = CString::new(path.as_os_str().as_encoded_bytes()).expect("cstring");
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

/// Build (or rebuild) the upper image at `images_dir/upper.img` from a
/// staging dir + debugfs fixups.
fn build_upper_image(staging: &Path, fixups: &[String], images_dir: &Path) {
    let img = images_dir.join("upper.img");
    let _ = std::fs::remove_file(&img);
    std::fs::File::create(&img)
        .expect("create upper")
        .set_len(64 << 20)
        .expect("set_len");
    let out = Command::new("mke2fs")
        .args(["-q", "-t", "ext4", "-F", "-d"])
        .arg(staging)
        .arg(&img)
        .output()
        .expect("mke2fs");
    assert!(
        out.status.success(),
        "mke2fs upper: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The overlay workdir skeleton.
    let mut cmds = vec!["mkdir /work".to_string()];
    cmds.extend_from_slice(fixups);
    let cf = images_dir.join("upper-fixups.cmds");
    std::fs::write(&cf, cmds.join("\n") + "\n").expect("cmdfile");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(&img)
        .output()
        .expect("debugfs fixups");
    assert!(
        out.status.success(),
        "upper fixups: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The parity battery, fs-arm side (identical logical ops, pinned mtimes).
fn battery_fs_arm(fs: &AgentVfs) {
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("newdir"), 0o755, 0).expect("mkdir");
    pin_mtime(fs, "/newdir", 1700000001, 7);
    write_file(fs, "/newdir/f1", b"p25 f1 content\n").expect("f1");
    chmod(fs, "/newdir/f1", 0o640);
    pin_mtime(fs, "/newdir/f1", 1700000000, 123456789);
    let f1 = lp(fs, "/newdir/f1").expect("lp f1");
    fs.setxattr(&c, f1.inode, &cstr("user.p25"), b"one", 0).expect("xattr");
    fs.forget(&c, f1.inode, 1);
    // create + delete in one window: nets to nothing.
    write_file(fs, "/newdir/f2", b"transient\n").expect("f2");
    let nd = lp(fs, "/newdir").expect("lp newdir");
    fs.unlink(&c, nd.inode, &cstr("f2")).expect("unlink f2");
    {
        let f2 = lp(fs, "/newdir/f2");
        assert!(f2.is_err(), "f2 must be gone");
    }
    // symlink with a pinned mtime (setattr on the symlink node).
    fs.symlink(&c, &cstr("/hello.txt"), nd.inode, &cstr("l1"))
        .expect("symlink");
    pin_mtime(fs, "/newdir/l1", 1700000011, 987654321);
    // hardlink pair (create byte-sorted first, pin, then link).
    write_file(fs, "/newdir/hl-a", b"shared hl\n").expect("hl-a");
    pin_mtime(fs, "/newdir/hl-a", 1700000022, 0);
    let hla = lp(fs, "/newdir/hl-a").expect("hl-a");
    fs.link(&c, hla.inode, nd.inode, &cstr("hl-b")).expect("link");
    fs.forget(&c, hla.inode, 1);
    fs.forget(&c, nd.inode, 1);
    // p123: child mutations restamp the parent dir (POSIX create/unlink/
    // link semantics). The battery's pinned /newdir stamp must survive into
    // the commit — re-pin after the LAST child op (the block arm's upper
    // keeps the offline staging pin, so parity needs the fs arm's final
    // dir stamp to match it).
    pin_mtime(fs, "/newdir", 1700000001, 7);
    // delete a base file (root level: no synthesized ancestors).
    let h = lp(fs, "/hello.txt").expect("hello");
    fs.unlink(&c, ROOT_ID, &cstr("hello.txt")).expect("unlink hello");
    fs.forget(&c, h.inode, 1);
    // replace via rm+create (parity-safe overwrite shape).
    write_file(fs, "/rep.txt", b"rep v1\n").expect("rep v1");
    fs.unlink(&c, ROOT_ID, &cstr("rep.txt")).expect("unlink rep");
    write_file(fs, "/rep.txt", b"rep v2 final\n").expect("rep v2");
    pin_mtime(fs, "/rep.txt", 1700000033, 55);
}

/// Both arms run the battery; the committed trees must agree (normalized).
#[test]
fn parity_battery_block_vs_fs() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    // fs arm.
    let store_fs = tmp.path().join("store-fs");
    let fs_a = mount_at(&store_fs, &tmp.path().join("cache-fs"), None);
    battery_fs_arm(&fs_a);
    let root_fs = fs_a.checkpoint_handle().commit().expect("fs commit");
    drop(fs_a);

    // block arm.
    let store_blk = tmp.path().join("store-blk");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs_b = mount_at(
        &store_blk,
        &tmp.path().join("cache-blk"),
        Some((&images, 64)),
    );
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let outcome = fs_b.checkpoint_handle().commit().expect("block commit");
    let h = outcome.harvest.expect("harvest stats present");
    assert_eq!(h.whiteouts, 1);
    assert!(h.files >= 3, "harvest files: {}", h.files);

    let t_fs = committed(&store_fs, "main");
    let t_blk = committed(&store_blk, "main");
    assert_eq!(t_fs, t_blk);
    let _ = root_fs;
}

/// Phase 28: a lower-dir rename (the 6.17.13-dax kernel's
/// CONFIG_OVERLAY_FS_REDIRECT_DIR) harvests as a CAS rename — the fs arm's
/// rename() vs the block arm's whiteout+redirect upper (the kernel's
/// same-parent bare-name redirect form, verified on the p27 residue). The
/// committed trees must agree (normalized, as ever). Covered: the base-
/// prefix anchor, the origin whiteout, a post-rename write into the moved
/// dir, and the moved dir's preserved mtime.
#[test]
fn parity_redirect_rename_block_vs_fs() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");

    // fs arm: rename(2) the base dir, then a post-rename write into it.
    let store_fs = tmp.path().join("store-fs");
    let fs_a = mount_at(&store_fs, &tmp.path().join("cache-fs"), None);
    let c = ctx();
    // The kernel preserves timestamps across the rename; both arms pin the
    // moved dir to the base's mtime (the committed-attrs asymmetry — fs
    // anchor: mtime absent → base fallback; block: explicit same value — is
    // the inode-id class of normalization).
    let etc_attr = lp(&fs_a, "/etc").expect("lp /etc").attr;
    let (etc_sec, etc_nsec) = (etc_attr.st_mtime, etc_attr.st_mtime_nsec);
    fs_a
        .rename(&c, ROOT_ID, &cstr("etc"), ROOT_ID, &cstr("etc-moved"), 0)
        .expect("rename /etc");
    pin_mtime(&fs_a, "/etc-moved", etc_sec, etc_nsec);
    write_file(&fs_a, "/etc-moved/newfile", b"post-rename write\n").expect("newfile");
    pin_mtime(&fs_a, "/etc-moved/newfile", 1700000044, 77);
    // a post-rename DELETE of an origin-side child (the whiteout resolves
    // through the anchor's prefix, not the identity path)
    let moved = lp(&fs_a, "/etc-moved").expect("lp etc-moved");
    fs_a
        .unlink(&c, moved.inode, &cstr("motd"))
        .expect("unlink moved motd");
    fs_a.forget(&c, moved.inode, 1);
    // p123: the newfile write + motd unlink restamped the moved dir; the
    // block arm's upper keeps the pinned pre-rename stamp — re-pin after
    // the last /etc-moved child op so the committed trees agree.
    pin_mtime(&fs_a, "/etc-moved", etc_sec, etc_nsec);
    fs_a.checkpoint_handle().commit().expect("fs commit");
    drop(fs_a);

    // block arm: whiteout /etc (the kernel's origin whiteout) +
    // /etc-moved carrying trusted.overlay.redirect="etc" + the write.
    let store_blk = tmp.path().join("store-blk");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs_b = mount_at(
        &store_blk,
        &tmp.path().join("cache-blk"),
        Some((&images, 64)),
    );
    let staging = tempfile::tempdir().expect("staging");
    let u = staging.path().join("upper");
    std::fs::create_dir_all(u.join("etc-moved")).expect("mkdir etc-moved");
    std::fs::write(u.join("etc-moved/newfile"), b"post-rename write\n").expect("newfile");
    pin_host_mtime(&u.join("etc-moved"), etc_sec, etc_nsec);
    pin_host_mtime(&u.join("etc-moved/newfile"), 1700000044, 77);
    let cmds = vec![
        format!("sif /upper/etc-moved i_mtime_extra {}", etc_nsec << 2),
        "sif /upper/etc-moved/newfile i_mtime_extra 308".to_string(), // 77 << 2
        "cd /upper".to_string(),
        "mknod etc c 0 0".to_string(),
        "cd /upper/etc-moved".to_string(),
        // the post-rename delete: a whiteout UNDER the redirect target
        "mknod motd c 0 0".to_string(),
        "cd /".to_string(),
        "ea_set /upper/etc-moved trusted.overlay.redirect \"etc\"".to_string(),
        // the fs arm creates with the guest identity 0:0
        "sif /upper/etc-moved/newfile i_uid 0".to_string(),
        "sif /upper/etc-moved/newfile i_gid 0".to_string(),
    ];
    build_upper_image(staging.path(), &cmds, &images);
    let outcome = fs_b.checkpoint_handle().commit().expect("block commit");
    assert!(outcome.harvest.is_some(), "harvest stats present");
    drop(fs_b);

    let t_fs = committed(&store_fs, "main");
    let t_blk = committed(&store_blk, "main");
    assert_eq!(t_fs, t_blk);
}

/// Phase 28: file-granular restore on the block arm — the inverse harvest
/// (upper_restore): files/symlinks from generation A's committed root are
/// written back into the OFFLINE current upper (the generation-boundary
/// shape), and the recommitted tree equals generation A's (normalized).
/// Cases: an upper-created file + symlink deleted upper-internally (absent
/// from the upper — no whiteout), a nested file whose ancestor dir must be
/// re-materialized, and a BASE file hidden by a real whiteout.
#[test]
fn restore_path_into_offline_upper() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));

    // generation A
    let sta = tempfile::tempdir().expect("staging A");
    let u = sta.path().join("upper");
    std::fs::create_dir_all(u.join("sub")).expect("mkdir sub");
    std::fs::write(u.join("victim.txt"), b"victim v1\n").expect("victim");
    std::fs::write(u.join("keep.txt"), b"keep\n").expect("keep");
    std::fs::write(u.join("sub/deep.txt"), b"deep\n").expect("deep");
    std::os::unix::fs::symlink("/hello.txt", u.join("alink")).expect("alink");
    let fixups_a = vec![
        "sif /upper/victim.txt i_mtime 1700000055".to_string(),
        "sif /upper/victim.txt i_mtime_extra 264".to_string(), // 66 << 2
        "ea_set /upper/victim.txt user.vic \"v1\"".to_string(),
        "ea_set /upper/victim.txt user.vicbin \\x00\\xff".to_string(),
        "sif /upper/alink i_mtime 1700000066".to_string(),
        "sif /upper/alink i_mtime_extra 396".to_string(), // 99 << 2
        "sif /upper/keep.txt i_mtime 1700000077".to_string(),
        "sif /upper/sub/deep.txt i_mtime 1700000088".to_string(),
    ];
    build_upper_image(sta.path(), &fixups_a, &images);
    let root_a = fs.checkpoint_handle().commit().expect("commit A").root;
    let t_a = committed(&store, "main");
    assert!(t_a.contains_key(b"/victim.txt".as_slice()));

    // generation B: the victim/symlink/subtree are deleted upper-internally
    // (absent — they never were in the LOWER); the base /hello.txt gets a
    // real whiteout. keep.txt stays.
    let stb = tempfile::tempdir().expect("staging B");
    let ub = stb.path().join("upper");
    std::fs::create_dir_all(&ub).expect("mkdir upper");
    std::fs::write(ub.join("keep.txt"), b"keep\n").expect("keep");
    let fixups_b = vec![
        "sif /upper/keep.txt i_mtime 1700000077".to_string(),
        "cd /upper".to_string(),
        "mknod hello.txt c 0 0".to_string(),
        "cd /".to_string(),
    ];
    build_upper_image(stb.path(), &fixups_b, &images);
    fs.checkpoint_handle().commit().expect("commit B");
    let t_b = committed(&store, "main");
    assert!(!t_b.contains_key(b"/victim.txt".as_slice()));
    // a base file's whiteout harvests to a Deleted TOMBSTONE — listed, kind
    // deleted (not absent: absence would resurrect the base entry)
    assert_eq!(
        t_b.get(b"/hello.txt".as_slice()).map(|e| &e.kind),
        Some(&EntryKind::Deleted),
        "hello.txt must be tombstoned at B"
    );

    // the restore: a pinned view at root A into the OFFLINE current upper
    let view = {
        let f = fixture();
        let json = config_json(&f.blobs, &tmp.path().join("cache-view"), &store, None);
        std::fs::create_dir_all(tmp.path().join("cache-view")).expect("cache-view");
        let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("doc");
        let cfg: ConfigV2 = serde_json::from_str(&json).expect("cfg");
        AgentVfs::new_view(&doc.agentvfs, Arc::new(cfg), &f.bootstrap, &root_a).expect("new_view")
    };
    let upper = images.join("upper.img");
    let r1 = view
        .restore_path_into_upper(b"/victim.txt", &upper)
        .expect("restore victim.txt");
    let r2 = view
        .restore_path_into_upper(b"/alink", &upper)
        .expect("restore alink");
    let r3 = view
        .restore_path_into_upper(b"/sub/deep.txt", &upper)
        .expect("restore deep.txt");
    let r4 = view
        .restore_path_into_upper(b"/hello.txt", &upper)
        .expect("restore hello.txt");
    assert_eq!((r1.kind, r1.whiteout_removed), ("file", false));
    assert_eq!((r2.kind, r2.whiteout_removed), ("symlink", false));
    assert_eq!(r3.dirs_minted, 1, "the /sub ancestor re-materialized");
    assert!(r4.whiteout_removed, "the base file's whiteout was removed");
    // a dir target refuses loudly (a dir restore is a subtree restore)
    assert!(view.restore_path_into_upper(b"/etc", &upper).is_err());
    drop(view);

    // generation C: recommit the restored upper — the tree equals A's, with
    // one recorded difference: the restored BASE file (/hello.txt) becomes a
    // real CAS delta entry at C (the inverse harvest must land it
    // SOMEWHERE; guest-visible content is identical — checked through the
    // serve path below). Inode-id groups are stripped: the restore mints
    // fresh ids and hello.txt's extra entry shifts the first-seen order
    // (the id-normalization class, as ever).
    let outc = fs.checkpoint_handle().commit().expect("commit C");
    let hc = outc.harvest.expect("harvest C");
    assert!(hc.files >= 3, "restored files harvested: {}", hc.files);
    let t_c = committed(&store, "main");
    let sans_group = |m: BTreeMap<Vec<u8>, NormEntry>| {
        m.into_iter()
            .map(|(k, mut v)| {
                v.group = None;
                (k, v)
            })
            .collect::<BTreeMap<_, _>>()
    };
    let mut t_c = sans_group(t_c);
    let hello = t_c
        .remove(b"/hello.txt".as_slice())
        .expect("hello.txt restored into CAS");
    assert_eq!(hello.kind, EntryKind::Blob);
    assert_eq!((hello.mode, hello.uid, hello.gid), (0o100644, 1000, 1000));
    assert_eq!(sans_group(t_a), t_c);
    // the serve path: the current view reads the restored content back
    assert_eq!(read_file(&fs, "/hello.txt").expect("read hello"), HELLO_CONTENT);
}

/// The WIRED restore-path verb (the adapter's generation-boundary call):
/// `AgentVfs::block_restore_path` on the block-mounted daemon itself — the
/// same flow as `restore_path_into_offline_upper` but through the
/// BlockShared → builder-view path (no manual `new_view`), plus the loud
/// rejections (dir target, unknown root, fs-arm mount).
#[test]
fn block_restore_path_wired_verb() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));

    // generation A: one upper file.
    let sta = tempfile::tempdir().expect("staging A");
    let u = sta.path().join("upper");
    std::fs::create_dir_all(&u).expect("mkdir upper");
    std::fs::write(u.join("victim.txt"), b"victim v1\n").expect("victim");
    let fixups = vec!["sif /upper/victim.txt i_mtime 1700000055".to_string()];
    build_upper_image(sta.path(), &fixups, &images);
    let root_a = fs.checkpoint_handle().commit().expect("commit A").root;

    // generation B: the file deleted upper-internally (absent, no whiteout).
    let stb = tempfile::tempdir().expect("staging B");
    std::fs::create_dir_all(stb.path().join("upper")).expect("mkdir upper");
    build_upper_image(stb.path(), &[], &images);
    fs.checkpoint_handle().commit().expect("commit B");
    assert!(!committed(&store, "main").contains_key(b"/victim.txt".as_slice()));

    // the wired verb: no manual new_view — the daemon's BlockShared pins
    // the view at root A and restores into the OFFLINE live upper.
    let upper = images.join("upper.img");
    let rep = fs
        .block_restore_path(&root_a, b"/victim.txt", &upper)
        .expect("block_restore_path");
    assert_eq!((rep.kind, rep.whiteout_removed), ("file", false));
    // the journal-replay step runs FIRST and is loud: a non-ext4 target
    // must fail at e2fsck, never reach the debugfs write pass (the p30
    // lesson — an unreplayed journal clobbers the restore's edits at the
    // next kernel mount; the real needs_recovery mechanics are the p30
    // spike's e2e proof).
    let junk = tmp.path().join("junk.img");
    std::fs::write(&junk, b"not an ext4 image").expect("junk");
    let e = fs
        .block_restore_path(&root_a, b"/victim.txt", &junk)
        .expect_err("a non-ext4 upper must fail");
    assert!(
        format!("{e}").contains("e2fsck"),
        "the replay step is the loud gate: {e}"
    );
    // a dir target refuses loudly; an unknown root fails loudly.
    assert!(fs.block_restore_path(&root_a, b"/etc", &upper).is_err());
    assert!(
        fs.block_restore_path(&agentvfs::hash::ZERO_HASH, b"/victim.txt", &upper)
            .is_err()
    );

    // generation C: the restored file is back in the committed tree.
    fs.checkpoint_handle().commit().expect("commit C");
    assert!(committed(&store, "main").contains_key(b"/victim.txt".as_slice()));

    // the fs arm rejects the verb.
    let fs_plain = mount_at(
        &tmp.path().join("store-fs"),
        &tmp.path().join("cache-fs"),
        None,
    );
    let e = fs_plain
        .block_restore_path(&root_a, b"/victim.txt", &upper)
        .expect_err("the fs arm must reject block_restore_path");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
}

/// Phase 31: the image-GC sweep. Content-keyed images of the live ref head
/// are kept; dead-key stand-ins are swept (CAS is the truth — they rebuild
/// on demand); the caller's keep list pins a dead key (the lineage birth
/// anchor); and every non-content-keyed name (upper.img, upper-fresh-*,
/// in-flight .build-*) is left alone by construction. The fs arm rejects.
#[test]
fn block_gc_images_sweep() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));

    // One real commit: root_a is the live head "main"; its upper image is
    // written synchronously by finish_checkpoint, its base image by the
    // ensure (which also waits out the racing async builder).
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let root_a = fs.checkpoint_handle().commit().expect("commit A").root;
    let _ = fs.block_ensure_image(&root_a, false).expect("ensure A");
    let a_hex = hash_to_hex(&root_a);
    let base_a = images.join(format!("base-{a_hex}.img"));
    let upper_a = images.join("uppers").join(format!("upper-{a_hex}.img"));
    assert!(base_a.exists() && upper_a.exists());

    // Dead-key stand-ins (ZERO_HASH is never a live head) + the names the
    // sweep must never touch.
    let dead_hex = hash_to_hex(&agentvfs::hash::ZERO_HASH);
    let base_dead = images.join(format!("base-{dead_hex}.img"));
    let upper_dead = images.join("uppers").join(format!("upper-{dead_hex}.img"));
    std::fs::write(&base_dead, vec![1u8; 1 << 20]).expect("base dead");
    std::fs::write(&upper_dead, vec![1u8; 1 << 20]).expect("upper dead");
    let fresh = images.join("upper-fresh-1-0.img");
    let inflight = images.join(format!(".build-{dead_hex}.img"));
    std::fs::write(&fresh, b"adapter-minted fresh upper\n").expect("fresh");
    std::fs::write(&inflight, b"in-flight build\n").expect("inflight");
    let live_upper = images.join("upper.img");
    assert!(live_upper.exists());

    // Sweep with no keep list: the live head's pair kept, the dead pair
    // swept, every other name untouched.
    let rep = fs.block_gc_images(&[]).expect("gc");
    assert_eq!((rep.kept, rep.swept), (2, 2), "{rep:?}");
    assert!(rep.bytes_freed > 0, "swept stand-ins carried blocks: {rep:?}");
    assert!(base_a.exists() && upper_a.exists(), "live head images kept");
    assert!(!base_dead.exists() && !upper_dead.exists(), "dead images swept");
    assert!(
        fresh.exists() && inflight.exists() && live_upper.exists(),
        "non-content-keyed names untouched"
    );

    // The keep list pins a dead key (the lineage birth anchor): the same
    // dead pair is now kept.
    std::fs::write(&base_dead, vec![1u8; 1 << 20]).expect("base dead 2");
    std::fs::write(&upper_dead, vec![1u8; 1 << 20]).expect("upper dead 2");
    let rep2 = fs
        .block_gc_images(&[agentvfs::hash::ZERO_HASH])
        .expect("gc keep");
    assert_eq!((rep2.kept, rep2.swept), (4, 0), "{rep2:?}");
    assert!(base_dead.exists() && upper_dead.exists(), "keep list pins a dead key");

    // The fs arm rejects the verb.
    let fs_plain = mount_at(
        &tmp.path().join("store-fs"),
        &tmp.path().join("cache-fs"),
        None,
    );
    let e = fs_plain
        .block_gc_images(&[])
        .expect_err("the fs arm must reject block_gc_images");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
}

/// Two checkpoints on one upper: content edit, upper-internal delete (stale
/// reconcile), pure add — plus inode-id stability of the edited file.
#[test]
fn two_checkpoint_accumulation() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store_blk = tmp.path().join("store-blk");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs_b = mount_at(
        &store_blk,
        &tmp.path().join("cache-blk"),
        Some((&images, 64)),
    );

    // checkpoint k1: the parity battery.
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = fs_b.checkpoint_handle().commit().expect("commit k1");
    let h1 = o1.harvest.expect("harvest k1");
    assert_eq!(h1.reused, 0, "the first harvest has no baseline: {h1:?}");
    let id_k1 = committed(&store_blk, "main")
        .get(b"/newdir/f1".as_slice())
        .and_then(|e| e.group);
    assert!(id_k1.is_some());

    // Upper edits for k2 (guest semantics, replayed via debugfs):
    //  - f1 edited (upper file replaced; content v2, same pins)
    //  - l1 deleted upper-internally (no whiteout — stale reconcile's case)
    //  - f3 created fresh
    let host_v2 = tmp.path().join("f1v2");
    std::fs::write(&host_v2, b"p25 f1 content v2\n").expect("v2");
    let host_f3 = tmp.path().join("f3");
    std::fs::write(&host_f3, b"f3 fresh\n").expect("f3");
    let k2cmds = vec![
        "rm /upper/newdir/f1".to_string(),
        format!("write {} /upper/newdir/f1", host_v2.display()),
        "sif /upper/newdir/f1 i_mode 0100640".to_string(),
        "sif /upper/newdir/f1 i_uid 0".to_string(),
        "sif /upper/newdir/f1 i_gid 0".to_string(),
        "sif /upper/newdir/f1 i_mtime 1700000000".to_string(),
        "sif /upper/newdir/f1 i_mtime_extra 493827156".to_string(),
        "ea_set /upper/newdir/f1 user.p25 \"one\"".to_string(),
        "rm /upper/newdir/l1".to_string(),
        format!("write {} /upper/newdir/f3", host_f3.display()),
        "sif /upper/newdir/f3 i_uid 0".to_string(),
        "sif /upper/newdir/f3 i_gid 0".to_string(),
        "sif /upper/newdir/f3 i_mtime 1700000044".to_string(),
        "sif /upper/newdir/f3 i_mtime_extra 396".to_string(), // 99 << 2
    ];
    let cf = tmp.path().join("k2.cmds");
    std::fs::write(&cf, k2cmds.join("\n") + "\n").expect("cmdfile");
    let img = images.join("upper.img");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(&img)
        .output()
        .expect("k2 edits");
    assert!(
        out.status.success(),
        "k2 edits: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let o2 = fs_b.checkpoint_handle().commit().expect("commit k2");
    let h2 = o2.harvest.expect("harvest k2");
    assert_eq!(h2.stale_erased, 1, "l1 erased by reconcile: {h2:?}");
    // Phase 36: the unchanged files (rep.txt + the hl-a/hl-b group inode)
    // reused the k1 baseline's content hash — no dump, no re-hash; f1 was
    // re-created under a fresh inode (generation leg) and f3 is new.
    assert_eq!(h2.reused, 2, "unchanged files reuse the baseline: {h2:?}");

    // inode-id stability across the content edit (the reuse rule).
    let id_k2 = committed(&store_blk, "main")
        .get(b"/newdir/f1".as_slice())
        .and_then(|e| e.group);
    assert_eq!(id_k1, id_k2, "f1 identity must survive a content edit");

    // Oracle: the fs arm's equivalent two-commit sequence.
    let store_fs = tmp.path().join("store-fs");
    let fs_a = mount_at(&store_fs, &tmp.path().join("cache-fs"), None);
    battery_fs_arm(&fs_a);
    fs_a.checkpoint_handle().commit().expect("fs k1");
    write_file(&fs_a, "/newdir/f1", b"p25 f1 content v2\n").expect("f1 v2");
    pin_mtime(&fs_a, "/newdir/f1", 1700000000, 123456789);
    let (l1, nd) = (lp(&fs_a, "/newdir/l1").expect("l1"), lp(&fs_a, "/newdir").expect("nd"));
    fs_a.unlink(&ctx(), nd.inode, &cstr("l1")).expect("unlink l1");
    fs_a.forget(&ctx(), l1.inode, 1);
    fs_a.forget(&ctx(), nd.inode, 1);
    write_file(&fs_a, "/newdir/f3", b"f3 fresh\n").expect("f3");
    pin_mtime(&fs_a, "/newdir/f3", 1700000044, 99);
    // p123: the f1 rewrite, l1 unlink, and f3 create restamped /newdir;
    // the block arm's upper keeps the staging pin — re-pin before the k2
    // commit so both committed trees agree on the dir's stamp.
    pin_mtime(&fs_a, "/newdir", 1700000001, 7);
    fs_a.checkpoint_handle().commit().expect("fs k2");

    let t_fs = committed(&store_fs, "main");
    let t_blk = committed(&store_blk, "main");
    assert_eq!(t_fs, t_blk);
}

/// The builder round-trip: build the image for the committed root, then a
/// debugfs oracle over content, metadata, links, and the fix pass.
#[test]
fn builder_roundtrip_oracle() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store_blk = tmp.path().join("store-blk");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs_b = mount_at(
        &store_blk,
        &tmp.path().join("cache-blk"),
        Some((&images, 64)),
    );
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o = fs_b.checkpoint_handle().commit().expect("commit");
    let root_hex = hash_to_hex(&o.root);

    let rep = fs_b
        .block_ensure_image(&o.root, true)
        .expect("ensure_image");
    let img = images.join(format!("base-{root_hex}.img"));
    // The commit already kicked the async builder: whether THIS call built
    // or the racing async build did, the content-keyed artifact is the same
    // (the oracle below checks content). Exposed under -j contention by the
    // Phase 28 restore test.
    assert!(
        rep.build.built || img.exists(),
        "first build (or the async builder won the race)"
    );
    assert!(rep.upper.is_some(), "fresh upper minted");
    assert_eq!(rep.build.image, img.display().to_string());

    // debugfs oracle.
    let stat = |p: &str| -> String {
        let out = Command::new("debugfs")
            .arg("-R")
            .arg(format!("stat {p}"))
            .arg(&img)
            .output()
            .expect("debugfs stat");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let f1 = stat("/newdir/f1");
    assert!(f1.contains("Type: regular"), "{f1}");
    assert!(f1.contains("Mode:  0640"), "{f1}");
    assert!(f1.contains("User:     0   Group:     0"), "{f1}");
    assert!(f1.contains("mtime: 0x6553f100"), "sec pin (ns dropped): {f1}");
    assert!(f1.contains("user.p25 (3) = \"one\""), "{f1}");
    // content.
    let dumped = tmp.path().join("f1.dump");
    let out = Command::new("debugfs")
        .arg("-R")
        .arg(format!("dump /newdir/f1 {}", dumped.display()))
        .arg(&img)
        .output()
        .expect("dump");
    assert!(out.status.success());
    assert_eq!(std::fs::read(&dumped).expect("read dump"), b"p25 f1 content\n");
    // whiteouted base file absent.
    let hello = stat("/hello.txt");
    assert!(!hello.contains("Inode:"), "hello.txt must be absent: {hello}");
    // hardlink pair shares one inode.
    let (sa, sb) = (stat("/newdir/hl-a"), stat("/newdir/hl-b"));
    let ino_of = |s: &str| s.split_whitespace().nth(1).unwrap_or("?").to_string();
    assert_eq!(ino_of(&sa), ino_of(&sb), "hardlink pair shares an inode");
    assert!(sa.contains("Links: 2"), "{sa}");
    // symlink target.
    let l1 = stat("/newdir/l1");
    assert!(l1.contains("Fast link dest: \"/hello.txt\""), "{l1}");
    // base content passes through.
    let motd = stat("/etc/motd");
    assert!(motd.contains("Type: regular"), "{motd}");
    // rep.txt carries the v2 content.
    let dumped2 = tmp.path().join("rep.dump");
    Command::new("debugfs")
        .arg("-R")
        .arg(format!("dump /rep.txt {}", dumped2.display()))
        .arg(&img)
        .output()
        .expect("dump rep");
    assert_eq!(std::fs::read(&dumped2).expect("read"), b"rep v2 final\n");

    // Dedup: the same root reports cached.
    let rep2 = fs_b.block_ensure_image(&o.root, false).expect("ensure 2");
    assert!(!rep2.build.built, "content-keyed reuse");
}

/// Mount-time rejections: block+DAX, block+auto-checkpoint.
#[test]
fn block_mode_rejections() {
    let tmp = tempfile::tempdir().expect("tmp");
    let f = fixture();
    let cache = tmp.path().join("cache");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&cache).expect("cache");
    // block + dax.
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main", "dax": true, "block": {{ "images_dir": "{}", "upper_mb": 64 }} }}
}}"#,
        f.blobs.display(),
        cache.display(),
        store.display(),
        images.display()
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("doc");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("cfg");
    let e = AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap)
        .err()
        .expect("block+dax must fail");
    assert!(format!("{e}").contains("mutually exclusive"), "{e}");
}

// ---------------------------------------------------------------------------
// Phase 57: async harvest — capture/land split, watermark, force-land,
// crash-window detection (spec:
// docs/superpowers/specs/2026-08-21-agentvfs-phase56-capture-arc-design.md
// Leg 2 §"The split"/§Hazards)
// ---------------------------------------------------------------------------

/// The p57-val regression, pinned: the checkpoint pipeline's OWN internal
/// commit — the vhost `SET_DEVICE_STATE_FD` save inside FC's synchronous
/// `snapshot/create`, which always follows `/block/capture` in the
/// adapter's pause window — must COEXIST with the pending capture. The
/// internal commit (`commit_internal`) neither force-lands (the land would
/// ride the pause window again — the deterministic verb-tax failure) nor
/// harvests nor names the staging copy; it serializes the working tree as
/// it stands, which re-derives the LAST LANDED root (the store-ref ==
/// last-landed-root invariant the adapter's `--fs-root` pairing check
/// reads). The post-verb land then happens exactly once, AFTER the
/// internal commit, producing the R_k that includes the capture. Also
/// pins: `commit_internal` with nothing pending is the sync commit (the
/// knob-off block arm's in-create harvest — today's behavior).
#[test]
fn async_harvest_internal_commit_coexists() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();

    // Nothing-pending leg FIRST: commit_internal == the sync commit (the
    // knob-off block arm's DEVICE_STATE-save shape — harvest + tail).
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = h.commit_internal().expect("commit_internal (no pending)");
    let h1 = o1.harvest.expect("the no-pending internal commit harvests");
    assert_eq!(h1.reused, 0, "first harvest: {h1:?}");
    let tree_k1 = committed(&store, "main");
    assert!(tree_k1.contains_key(b"/newdir/f1".as_slice()));

    // Guest delta for k2 (the capture's content): a fresh upper file.
    let host_f5 = tmp.path().join("f5");
    std::fs::write(&host_f5, b"the async capture payload\n").expect("f5");
    let cmds = [format!("write {} /upper/payload.txt", host_f5.display())];
    let cf = tmp.path().join("k2.cmds");
    std::fs::write(&cf, cmds.join("\n") + "\n").expect("cmdfile");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(images.join("upper.img"))
        .output()
        .expect("k2 edit");
    assert!(out.status.success(), "k2 edit failed");

    // CAPTURED, then the pipeline's internal commit (snapshot/create).
    let receipt = h.capture().expect("capture k2");
    let oi = h
        .commit_internal()
        .expect("the internal commit coexists with the pending capture");
    // (a) no force-land: the capture SURVIVED the internal commit
    assert_eq!(
        serde_json::to_value(fs.status().expect("status"))
            .expect("status json")
            .get("pending_capture")
            .and_then(|v| v.as_u64()),
        Some(receipt.seq),
        "the internal commit must not land the pending capture"
    );
    // (b) no harvest: the outcome carries no harvest stats
    assert!(
        oi.harvest.is_none(),
        "the internal commit with pending harvests nothing: {oi:?}"
    );
    // (c) the ref re-derives the LAST LANDED root (the WT is unchanged
    // since land k1 — content-addressed identity), and the committed tree
    // still LACKS the capture's payload: this is the root the adapter
    // pairs the RAM split's --fs-root with.
    assert_eq!(
        oi.root, o1.root,
        "the internal commit's ref == the last landed root (pairing invariant)"
    );
    let tree_mid = committed(&store, "main");
    assert_eq!(tree_mid, tree_k1);
    assert!(
        !tree_mid.contains_key(b"/payload.txt".as_slice()),
        "the capture's content must NOT be in the tree before the land"
    );
    // (d) no naming: the staging copy is still a .copy-*, no
    // upper-<internal-root>.img was minted for it
    let staging_copies = |dir: &Path| -> usize {
        std::fs::read_dir(dir.join("uppers"))
            .expect("read uppers")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".copy-"))
            .count()
    };
    assert_eq!(staging_copies(&images), 1, "the pending copy stays staged");

    // The post-verb land: exactly once, AFTER the internal commit, and it
    // produces the R_k that includes the capture (the label's root — the
    // adapter's ckpt_root[c_k]). Also pins the round-3 disambiguator: the
    // land's completion is recorded (seq + root) in the status verb —
    // what a transport-failed land's probe matches against — while the
    // earlier SYNC commit (o1) recorded nothing (no probe reads it).
    let st_json = |fs: &AgentVfs| {
        serde_json::to_value(fs.status().expect("status")).expect("status json")
    };
    assert!(
        st_json(&fs).get("last_landed_seq").is_none(),
        "the sync commit must not record a land (no seq to match)"
    );
    let o2 = h.land().expect("land k2");
    assert_ne!(o2.root, o1.root, "the land advances past the pairing root");
    let st = st_json(&fs);
    assert_eq!(
        st.get("last_landed_seq").and_then(|v| v.as_u64()),
        Some(receipt.seq),
        "the completed land records its capture seq (the probe's match key)"
    );
    let hex_land = hash_to_hex(&o2.root);
    assert_eq!(
        st.get("last_landed_root").and_then(|v| v.as_str()),
        Some(hex_land.as_str()),
        "the completed land records its root (the probe's re-base value)"
    );
    let tree_k2 = committed(&store, "main");
    assert!(
        tree_k2.contains_key(b"/payload.txt".as_slice()),
        "the landed tree includes the capture's content"
    );
    assert_eq!(
        serde_json::to_value(fs.status().expect("status"))
            .expect("status json")
            .get("pending_capture"),
        None,
        "LANDED: no pending capture remains"
    );
    assert_eq!(staging_copies(&images), 0, "the copy was named at land");
    let hex_k2 = hash_to_hex(&o2.root);
    assert!(
        images.join("uppers").join(format!("upper-{hex_k2}.img")).exists(),
        "the LANDED triple's upper leg is named by R_k"
    );
    // exactly once: a second land refuses loudly, never fabricates
    let e = h.land().expect_err("land must refuse when nothing is pending");
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");

    // Steady state: the NEXT checkpoint's internal commit re-derives the
    // last landed root (R_k), so the pairing invariant holds at every k.
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-R")
        .arg(format!("write {} /upper/payload2.txt", host_f5.display()))
        .arg(images.join("upper.img"))
        .output()
        .expect("k3 edit");
    assert!(out.status.success());
    let r3c = h.capture().expect("capture k3");
    let oi3 = h.commit_internal().expect("internal commit k3");
    assert_eq!(oi3.root, o2.root, "pairing invariant at k3: ref == last landed root");
    let r3 = h.land().expect("land k3");
    assert_ne!(r3.root, o2.root);
    // the recording tracks the LATEST completed land's own capture (the
    // exact seq, not an arithmetic guess — the counter is process-global
    // and parallel tests race it)
    let st3 = st_json(&fs);
    assert_eq!(
        st3.get("last_landed_seq").and_then(|v| v.as_u64()),
        Some(r3c.seq),
        "the recording names the latest land's own capture seq"
    );
    assert_eq!(
        st3.get("last_landed_root").and_then(|v| v.as_str()),
        Some(hash_to_hex(&r3.root).as_str()),
        "the recording's root is the latest land's"
    );
    assert!(
        committed(&store, "main").contains_key(b"/payload2.txt".as_slice()),
        "k3's payload landed"
    );
}

/// The p57-val2 regression, pinned: a rollback between two async
/// checkpoints heads the branch ref at the ROLLBACK TARGET root
/// (swap_tree's write_ref) — "the tree is unchanged since the last land"
/// is FALSE across a rollback by design, so the pairing invariant is "ref
/// == the root the last tree-mutating verb left" and the adapter's
/// pre-pause check re-bases across rollbacks. This pins the daemon side
/// of the dig's verb-3 composition: the rollback's tail pre-capture lands
/// synchronously (its root briefly heads the ref), the swap then heads
/// the ref at the target, and the NEXT checkpoint's internal commit
/// (with its own capture pending) re-derives the TARGET root — never the
/// tail land root (the miscompare that killed verb 3 of every reset dig).
/// The land then happens exactly once and names the triple by R_k; the
/// plain-rollback (restore-envelope fs half) variant rides the same
/// asserts.
#[test]
fn async_harvest_rollback_moved_pairing_ref() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();
    let head = || {
        ref_tree(
            &ObjectStore::new_pack_read_only(&store).expect("store ro"),
            "main",
        )
    };
    let edit_upper = |cmdsfile: &str, cmds: &[String]| {
        let cf = tmp.path().join(cmdsfile);
        std::fs::write(&cf, cmds.join("\n") + "\n").expect("cmdfile");
        let out = Command::new("debugfs")
            .arg("-w")
            .arg("-f")
            .arg(&cf)
            .arg(images.join("upper.img"))
            .output()
            .expect("upper edit");
        assert!(out.status.success(), "{} failed", cmdsfile);
    };

    // The baseline Full (the harness prepare): sync commit, the ref's
    // starting point.
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o0 = h.commit().expect("baseline commit");

    // Verb 1 — async checkpoint c1: CAPTURED, internal commit (pairs the
    // split at the standing ref), LANDED at R_1 (the rollback target).
    let host_f5 = tmp.path().join("f5");
    std::fs::write(&host_f5, b"the async capture payload\n").expect("f5");
    edit_upper(
        "c1.cmds",
        &[format!("write {} /upper/payload.txt", host_f5.display())],
    );
    h.capture().expect("capture c1");
    let oi1 = h.commit_internal().expect("internal commit c1 (pending)");
    assert_eq!(
        oi1.root, o0.root,
        "the internal commit re-derives the standing ref (idempotent write_ref)"
    );
    let o1 = h.land().expect("land c1");
    assert_ne!(o1.root, o0.root);
    let tree_c1 = committed(&store, "main");
    assert!(tree_c1.contains_key(b"/payload.txt".as_slice()));

    // Verb 2 — in-place rollback: the tail pre-capture lands SYNCHRONOUSLY
    // in-verb (spec hazard 8), so its root briefly heads the ref; the swap
    // then heads the ref at the TARGET root c1 — the rollback-moved ref.
    let host_tail = tmp.path().join("tail");
    std::fs::write(&host_tail, b"the dirty tail\n").expect("tail");
    edit_upper(
        "tail.cmds",
        &[format!("write {} /upper/tail.txt", host_tail.display())],
    );
    h.capture().expect("tail pre-capture");
    let o_tail = h.land().expect("the tail land is synchronous, in-verb");
    assert_eq!(head(), o_tail.root, "the tail land heads the ref (briefly)");
    assert_ne!(o_tail.root, o1.root);
    fs.rollback_with_delta(&o1.root)
        .expect("in-place rollback to c1");
    assert_eq!(
        head(),
        o1.root,
        "the swap heads the ref at the ROLLBACK TARGET root"
    );
    assert_eq!(committed(&store, "main"), tree_c1);

    // Verb 3 — async checkpoint c2: the guest replayed the pack (tail.txt
    // is gone from the upper) and wrote fresh content. The internal
    // commit, with c2's capture pending, must re-derive the TARGET root —
    // NOT the tail land root (the p57-val2 miscompare).
    edit_upper(
        "c2.cmds",
        &[
            "rm /upper/tail.txt".to_string(),
            format!("write {} /upper/payload2.txt", host_f5.display()),
        ],
    );
    let receipt = h.capture().expect("capture c2");
    let oi2 = h.commit_internal().expect("internal commit c2 (pending)");
    assert_eq!(
        oi2.root, o1.root,
        "the internal commit re-derives the ROLLBACK TARGET root (the \
         re-based pairing invariant), never the tail land root {}",
        hash_to_hex(&o_tail.root)
    );
    assert_eq!(
        serde_json::to_value(fs.status().expect("status"))
            .expect("status json")
            .get("pending_capture")
            .and_then(|v| v.as_u64()),
        Some(receipt.seq),
        "the internal commit must not land the pending capture"
    );

    // The land: exactly once, R_k naming, the rolled-back file stays
    // rolled back in the landed tree.
    let o2 = h.land().expect("land c2");
    assert_ne!(o2.root, o1.root, "the land advances past the pairing root");
    assert_ne!(o2.root, o_tail.root);
    let tree_c2 = committed(&store, "main");
    assert!(tree_c2.contains_key(b"/payload2.txt".as_slice()));
    assert!(
        !tree_c2.contains_key(b"/tail.txt".as_slice()),
        "the rolled-back tail must stay rolled back after c2's land"
    );
    let hex_c2 = hash_to_hex(&o2.root);
    assert!(
        images.join("uppers").join(format!("upper-{hex_c2}.img")).exists(),
        "the LANDED triple's upper leg is named by R_c2"
    );
    let e = h.land().expect_err("land must refuse when nothing is pending");
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");

    // The restore-envelope variant (plain rollback — the fs half of a
    // VM-restore rollback): the ref moves to the target the same way and
    // the live upper is REBOUND to the target's triple artifact (the
    // fresh copy of uppers/upper-<target>.img the restore envelope
    // makes); the next armed checkpoint's internal commit re-derives the
    // target root identically.
    fs.rollback(&o1.root).expect("plain rollback (restore flavor)");
    assert_eq!(head(), o1.root, "the restore-flavor swap heads at the target");
    let hex_o1 = hash_to_hex(&o1.root);
    std::fs::copy(
        images.join("uppers").join(format!("upper-{hex_o1}.img")),
        images.join("upper.img"),
    )
    .expect("rebind the live upper to the target's artifact");
    h.capture().expect("capture c3 (pending)");
    let oi3 = h.commit_internal().expect("internal commit c3 (pending)");
    assert_eq!(
        oi3.root, o1.root,
        "the restore-flavor rollback's target root is re-derived too"
    );
    let o3 = h.land().expect("land c3");
    assert_eq!(
        o3.root, o1.root,
        "no net tree change: the content-addressed identity re-derives R_c1"
    );
}

/// The fs arm is untouched by p57 (the knob is block-only): the capture
/// verb rejects InvalidInput, and the DEVICE_STATE commit shape (flush +
/// commit) is the plain idempotent commit — the same root twice, no
/// watermark machinery anywhere.
#[test]
fn async_harvest_fs_arm_untouched() {
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store-fs");
    let fs = mount_at(&store, &tmp.path().join("cache-fs"), None);
    // the split verbs reject on the fs arm
    let e = fs
        .checkpoint_handle()
        .capture()
        .expect_err("capture must reject on the fs arm");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
    let e = fs
        .checkpoint_handle()
        .land()
        .expect_err("land must reject on the fs arm");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
    // the DEVICE_STATE-save shape: flush + commit — byte-identical to the
    // plain commit, and idempotent (same content, same root).
    fs.flush_all_dirty().expect("flush");
    let r1 = fs.commit_internal().expect("internal commit (fs arm)");
    fs.flush_all_dirty().expect("flush 2");
    let r2 = fs.commit().expect("plain commit (fs arm)");
    assert_eq!(r1, r2, "fs arm: internal == plain commit, idempotent");
    // no watermark state exists to observe
    let st = serde_json::to_value(fs.status().expect("status")).expect("status json");
    assert!(st.get("pending_capture").is_none(), "{st}");
}

/// The sync (default) path and the split path produce BYTE-IDENTICAL roots
/// and identical committed trees from the same upper: the split must be a
/// pure re-timing of the same operations. Also checks the watermark
/// transitions (CAPTURED: root absent from the ref; LANDED: ref advanced,
/// upper named) and the baseline continuity (the split run's reused count
/// matches the sync run's).
#[test]
fn async_harvest_split_matches_sync() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let sync = one_lineage_two_checkpoints(None);
    let split = one_lineage_two_checkpoints(Some(()));

    // byte-identical roots, checkpoint by checkpoint
    assert_eq!(sync.roots, split.roots, "split roots must equal sync roots");
    // identical committed trees (normalized)
    assert_eq!(sync.tree_k1, split.tree_k1, "k1 trees must match");
    assert_eq!(sync.tree_k2, split.tree_k2, "k2 trees must match");
    // baseline continuity: reused counts match the sync run (the async land
    // consults the same baseline the sync harvest would)
    assert_eq!(sync.reused_k2, split.reused_k2);
    // watermark semantics: both arms end with the state triple named
    for r in &split.roots {
        let hex = hash_to_hex(r);
        assert!(
            split.images.join("uppers").join(format!("upper-{hex}.img")).exists(),
            "the LANDED triple's upper leg must exist for {hex}"
        );
    }
}

/// One block-arm lineage of two checkpoints, sync or split (p57's capture/
/// land pair). Returns the roots, the committed trees after each, and the
/// second checkpoint's reused count.
fn one_lineage_two_checkpoints(split: Option<()>) -> LineageResult {
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));

    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let h = fs.checkpoint_handle();
    let (o1, h1) = match split {
        None => {
            let o = h.commit().expect("sync commit k1");
            (o, o.harvest.expect("harvest k1"))
        }
        Some(()) => {
            // CAPTURED: durable copy exists, CAS not advanced
            let receipt = h.capture().expect("capture k1");
            assert!(receipt.seq > 0, "capture seq");
            let pre = ObjectStore::new_pack_read_only(&store)
                .expect("store ro")
                .read_ref("main")
                .expect("read ref");
            assert!(
                pre.is_none(),
                "CAPTURED must not advance the ref (crash window = the checkpoint never existed)"
            );
            let o = h.land().expect("land k1");
            (o, o.harvest.expect("land harvest k1"))
        }
    };
    assert_eq!(h1.reused, 0, "first harvest has no baseline: {h1:?}");
    let tree_k1 = committed(&store, "main");

    // upper edits for k2 (same shape as two_checkpoint_accumulation)
    let host_v2 = tmp.path().join("f1v2");
    std::fs::write(&host_v2, b"p25 f1 content v2\n").expect("v2");
    let host_f3 = tmp.path().join("f3");
    std::fs::write(&host_f3, b"f3 fresh\n").expect("f3");
    let k2cmds = vec![
        "rm /upper/newdir/f1".to_string(),
        format!("write {} /upper/newdir/f1", host_v2.display()),
        "sif /upper/newdir/f1 i_mode 0100640".to_string(),
        "sif /upper/newdir/f1 i_uid 0".to_string(),
        "sif /upper/newdir/f1 i_gid 0".to_string(),
        "sif /upper/newdir/f1 i_mtime 1700000000".to_string(),
        "sif /upper/newdir/f1 i_mtime_extra 493827156".to_string(),
        "ea_set /upper/newdir/f1 user.p25 \"one\"".to_string(),
        "rm /upper/newdir/l1".to_string(),
        format!("write {} /upper/newdir/f3", host_f3.display()),
        "sif /upper/newdir/f3 i_uid 0".to_string(),
        "sif /upper/newdir/f3 i_gid 0".to_string(),
        "sif /upper/newdir/f3 i_mtime 1700000044".to_string(),
        "sif /upper/newdir/f3 i_mtime_extra 396".to_string(),
    ];
    let cf = tmp.path().join("k2.cmds");
    std::fs::write(&cf, k2cmds.join("\n") + "\n").expect("cmdfile");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(images.join("upper.img"))
        .output()
        .expect("k2 edits");
    assert!(
        out.status.success(),
        "k2 edits: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let (o2, h2) = match split {
        None => {
            let o = h.commit().expect("sync commit k2");
            (o, o.harvest.expect("harvest k2"))
        }
        Some(()) => {
            h.capture().expect("capture k2");
            let o = h.land().expect("land k2");
            (o, o.harvest.expect("land harvest k2"))
        }
    };
    assert_eq!(h2.stale_erased, 1, "l1 erased by reconcile: {h2:?}");
    let tree_k2 = committed(&store, "main");
    LineageResult {
        roots: vec![o1.root, o2.root],
        tree_k1,
        tree_k2,
        reused_k2: h2.reused,
        images: images.clone(),
        _store: store,
        _tmp: tmp,
    }
}

struct LineageResult {
    roots: Vec<agentvfs::Hash>,
    tree_k1: BTreeMap<Vec<u8>, NormEntry>,
    tree_k2: BTreeMap<Vec<u8>, NormEntry>,
    reused_k2: u64,
    images: PathBuf,
    _store: PathBuf,
    _tmp: tempfile::TempDir,
}

/// The force-land protocol (spec hazard 2/3): every tree-mutating verb
/// lands a pending capture FIRST, synchronously, under the control mutex —
/// the rollback's before-map must see the LANDED tree. Verified on all
/// three surfaces: `rollback_with_delta` (the in-place rollback), plain
/// `rollback`, and `branch_select`; plus the next-commit site and the
/// latest-only guard (a second capture force-lands the first).
#[test]
fn async_harvest_force_land_ordering() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();

    // k1 LANDED (the rollback target), then a k2 CAPTURED-but-unlanded
    // guest delta (fresh file in the upper).
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = h.commit().expect("commit k1");
    let tree_k1 = committed(&store, "main");

    let host_f4 = tmp.path().join("f4");
    std::fs::write(&host_f4, b"the dirty tail\n").expect("f4");
    let cmds = [format!("write {} /upper/tail.txt", host_f4.display())];
    let cf = tmp.path().join("tail.cmds");
    std::fs::write(&cf, cmds.join("\n") + "\n").expect("cmdfile");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(images.join("upper.img"))
        .output()
        .expect("tail edit");
    assert!(out.status.success(), "tail edit failed");
    let receipt = h.capture().expect("capture k2 (pending)");
    assert!(receipt.seq > 0);

    // FORCE-LAND site 1: rollback_with_delta — the pending capture must
    // land BEFORE the swap (the before-map sees the tail), so the delta
    // from the LANDED tail tree back to k1 names tail.txt as a delete.
    let ops = fs.rollback_with_delta(&o1.root).expect("rollback_with_delta");
    let tail_ops: Vec<&str> = ops
        .iter()
        .filter_map(|op| match op {
            agentvfs::tree_delta::DeltaOp::Delete { path } => {
                Some(path.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        tail_ops.iter().any(|p| p.contains("tail.txt")),
        "the force-landed tail must be in the delta's deletes: {tail_ops:?}"
    );
    // the rollback moved the ref to k1 and the committed tree equals k1's
    // (a fresh commit would re-harvest the untouched live upper — not the
    // check here; the ref and the tree are the truth)
    let sro = ObjectStore::new_pack_read_only(&store).expect("store ro");
    assert_eq!(
        ref_tree(&sro, "main"),
        o1.root,
        "rollback_with_delta must head at the target"
    );
    assert_eq!(committed(&store, "main"), tree_k1);

    // FORCE-LAND site 2: the next commit. Re-capture a delta and commit —
    // the commit's force-land absorbs it, the tree reflects it.
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-R")
        .arg(format!("write {} /upper/next.txt", host_f4.display()))
        .arg(images.join("upper.img"))
        .output()
        .expect("next edit");
    assert!(out.status.success());
    let _r2 = h.capture().expect("capture k3 (pending)");
    let o3 = h.commit().expect("commit k3 force-lands k3's capture");
    let tree_k3 = committed(&store, "main");
    assert!(tree_k3.contains_key(b"/next.txt".as_slice()));
    assert_ne!(o3.root, o1.root);

    // FORCE-LAND site 3: the latest-only guard — a second capture while
    // one is pending force-lands the first (capture k+1 must never
    // overwrite an unlanded k).
    h.capture().expect("capture k4 (pending)");
    let store_ro = || ObjectStore::new_pack_read_only(&store).expect("store ro");
    assert_eq!(
        ref_tree(&store_ro(), "main"),
        o3.root,
        "precondition: the ref still heads at o3 (the k4 capture is unlanded)"
    );
    // plain rollback to o1 now: force-lands the k4 capture first, then
    // swaps — the end state is o1's tree.
    fs.rollback(&o1.root).expect("plain rollback force-lands first");
    assert_eq!(
        ref_tree(&store_ro(), "main"),
        o1.root
    );
    assert_eq!(committed(&store, "main"), tree_k1);

    // FORCE-LAND site 4: branch_select.
    fs.branch_create("alt", Some(&o1.root)).expect("branch alt");
    h.capture().expect("capture k5 (pending)");
    let sel = fs.branch_select("alt").expect("branch_select force-lands");
    assert_eq!(sel, o1.root);
    assert_eq!(fs.branch(), "alt");
    assert_eq!(
        ref_tree(
            &ObjectStore::new_pack_read_only(&store).expect("store ro"),
            "alt",
        ),
        o1.root
    );
}

#[test]
fn async_harvest_merge_force_lands_and_rejects_stale_target() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = h.commit().expect("commit k1");
    fs.branch_create("alt", Some(&o1.root)).unwrap();
    fs.branch_create("source", Some(&o1.root)).unwrap();

    let edit = |upper: &str, body: &[u8]| {
        let host = tmp.path().join("payload");
        std::fs::write(&host, body).unwrap();
        let out = Command::new("debugfs")
            .arg("-w")
            .arg("-R")
            .arg(format!("write {} {upper}", host.display()))
            .arg(images.join("upper.img"))
            .output()
            .expect("debugfs edit");
        assert!(out.status.success(), "debugfs edit failed: {out:?}");
    };

    fs.branch_select("source").unwrap();
    edit("/upper/source.txt", b"from source");
    let _o2 = h.commit().expect("source commit");
    fs.branch_select("alt").unwrap();

    // merge_plan must force-land plan-tail before reading the target.
    edit("/upper/plan-tail.txt", b"plan tail");
    h.capture().expect("capture plan-tail");
    let plan = fs.merge_plan("source", "alt").unwrap_or_else(|err| {
        for (branch, head) in fs.object_store().list_refs().unwrap() {
            eprintln!("merge failure ref {branch}={head}: {:?}", fs.object_store().read_commit(&head));
        }
        panic!("merge plan failed: {err:?}");
    });
    assert!(plan.tree.is_some());
    assert!(matches!(plan.kind, agentvfs::merge::MergeKind::Merge));
    let landed = committed(&store, "alt");
    assert!(landed.contains_key(b"/plan-tail.txt".as_slice()));

    // merge_commit must force-land commit-tail, then reject the stale plan
    // instead of publishing over the newly advanced target.
    edit("/upper/commit-tail.txt", b"commit tail");
    h.capture().expect("capture commit-tail");
    let err = fs.merge_commit(&plan.id).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert!(committed(&store, "alt").contains_key(b"/commit-tail.txt".as_slice()));
    assert_ne!(fs.object_store().read_ref("alt").unwrap(), Some(plan.ours));
    assert!(fs.merge_status(&plan.id).is_ok());
    assert!(fs.merge_abort(&plan.id).unwrap());

    // With no pending capture, the same source can be merged and all three
    // landed contributions survive publication.
    let plan = fs.merge_plan("source", "alt").unwrap();
    let outcome = fs.merge_commit(&plan.id).unwrap();
    assert_eq!(outcome.root, plan.tree.unwrap());
    let final_tree = committed(&store, "alt");
    for path in [b"/source.txt".as_slice(), b"/plan-tail.txt", b"/commit-tail.txt"] {
        assert!(final_tree.contains_key(path), "missing {path:?}");
    }
}

#[test]
fn async_harvest_merge_does_not_land_mounted_capture_into_other_branch() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    h.commit().expect("commit base");
    let base = fs.object_store().read_ref("main").unwrap().unwrap();
    fs.branch_create("alt", None).unwrap();
    let plan = fs.merge_plan("main", "alt").unwrap();

    let host = tmp.path().join("payload");
    std::fs::write(&host, b"mounted main only").unwrap();
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-R")
        .arg(format!("write {} /upper/main-only.txt", host.display()))
        .arg(images.join("upper.img"))
        .output()
        .expect("debugfs edit");
    assert!(out.status.success(), "debugfs edit failed: {out:?}");
    h.capture().expect("capture mounted main");

    fs.merge_commit(&plan.id).expect("non-mounted up-to-date merge");
    assert_eq!(fs.object_store().read_ref("alt").unwrap(), Some(base));
    assert!(!committed(&store, "alt").contains_key(b"/main-only.txt".as_slice()));

    let plan = fs.merge_plan("main", "alt").expect("plan for non-mounted target");
    assert_eq!(plan.ours, base);
    assert_eq!(fs.object_store().read_ref("alt").unwrap(), Some(base));
    assert!(fs.merge_abort(&plan.id).unwrap());
    h.commit().expect("land mounted main capture");
    assert!(committed(&store, "main").contains_key(b"/main-only.txt".as_slice()));
    assert!(!committed(&store, "alt").contains_key(b"/main-only.txt".as_slice()));
}

#[test]
fn async_harvest_revert_force_lands_before_forward_publication() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let base = h.commit().expect("commit base");
    let base_commit = fs.object_store().read_ref("main").unwrap().unwrap();

    let host = tmp.path().join("payload");
    std::fs::write(&host, b"capture before revert").unwrap();
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-R")
        .arg(format!("write {} /upper/revert-tail.txt", host.display()))
        .arg(images.join("upper.img"))
        .output()
        .expect("debugfs edit");
    assert!(out.status.success(), "debugfs edit failed: {out:?}");
    h.capture().expect("capture revert tail");

    let reverted = fs.revert(&base_commit).unwrap();
    assert_eq!(reverted.root, base.root);
    assert_ne!(reverted.commit, base_commit);
    let commit = fs.object_store().read_commit(&reverted.commit).unwrap();
    assert_eq!(commit.parents.len(), 1);
    let landed = commit.parents[0];
    assert_ne!(landed, base_commit);
    let landed_root = fs.object_store().read_commit(&landed).unwrap().tree;
    let landed_tree = agentvfs::working_tree::WorkingTree::new();
    agentvfs::tree_serialize::rebuild_working_tree(&landed_root, fs.object_store(), &landed_tree)
        .unwrap();
    assert!(landed_tree.lookup(b"/revert-tail.txt").is_some());
    assert!(!committed(&store, "main").contains_key(b"/revert-tail.txt".as_slice()));
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(reverted.commit));
}

/// The crash window (spec hazard 4 + validation item 1's "drop between
/// capture and land"): with a capture unlanded, the CAS ref is unchanged
/// (the checkpoint never existed), a restart discards the orphaned
/// `.copy-*` loudly, and the land verb after the drop fails loudly (never
/// fabricates a LANDED watermark).
#[test]
fn async_harvest_crash_window_detection() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();

    // k1 LANDED (its ref is the comparison anchor).
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = h.commit().expect("commit k1");

    // k2 captured, then the daemon "crashes" (drop the daemon object; the
    // images dir keeps the orphaned staging copy, as a SIGKILL would).
    let host_f4 = tmp.path().join("f4");
    std::fs::write(&host_f4, b"lost in the crash window\n").expect("f4");
    let cmds = [format!("write {} /upper/lost.txt", host_f4.display())];
    let cf = tmp.path().join("lost.cmds");
    std::fs::write(&cf, cmds.join("\n") + "\n").expect("cmdfile");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(images.join("upper.img"))
        .output()
        .expect("lost edit");
    assert!(out.status.success());
    let _receipt = h.capture().expect("capture k2");

    // CAPTURED: the ref still heads at k1 — crash here = the checkpoint
    // never existed.
    let store_ro = ObjectStore::new_pack_read_only(&store).expect("store ro");
    assert_eq!(
        ref_tree(&store_ro, "main"),
        o1.root,
        "CAPTURED must not advance the ref"
    );

    // The orphaned staging copy exists under uppers/ (the .copy- name the
    // sweep never touches, and the restart discards loudly).
    let uppers = images.join("uppers");
    let orphan: Vec<_> = std::fs::read_dir(&uppers)
        .expect("read uppers")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".copy-"))
        .collect();
    assert_eq!(orphan.len(), 1, "the capture's staging copy: {orphan:?}");

    // A restart (a fresh daemon over the same images dir) discards it and
    // the store stays consistent (the ref is unchanged). The stale handle
    // drops before the daemon: it holds the store (one live writer).
    drop(h);
    drop(fs);
    let fs2 = mount_at(&store, &tmp.path().join("cache2"), Some((&images, 64)));
    // p57 round-3: the last-landed recording is process state — absent on
    // the fresh daemon, so a transport-failed land's probe against a
    // RESTARTED daemon cannot seq-match and falls to the honest
    // "vanished" classification (never a false landed-by-daemon).
    let st2 = serde_json::to_value(fs2.status().expect("status"))
        .expect("status json");
    assert!(st2.get("last_landed_seq").is_none(), "{st2}");
    assert!(st2.get("last_landed_root").is_none(), "{st2}");
    let after: Vec<_> = std::fs::read_dir(&uppers)
        .expect("read uppers")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".copy-"))
        .collect();
    assert!(after.is_empty(), "restart discards the orphan: {after:?}");
    assert_eq!(
        ref_tree(
            &ObjectStore::new_pack_read_only(&store).expect("store ro"),
            "main",
        ),
        o1.root,
        "the store must remain consistent across the crash + restart"
    );

    // The land verb on the restarted daemon fails LOUDLY (NotFound) — it
    // never fabricates a LANDED watermark for a capture it does not hold.
    let e = fs2
        .checkpoint_handle()
        .land()
        .expect_err("land after restart must fail");
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
    // and the fs arm rejects the split outright.
    let fs_plain = mount_at(&tmp.path().join("store-fs"), &tmp.path().join("cache-fs"), None);
    assert_eq!(
        fs_plain
            .checkpoint_handle()
            .capture()
            .expect_err("capture on fs arm")
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

/// Knob-off is byte-identical BY CONSTRUCTION (the sync verb composes the
/// same two halves) — asserted as: the sync commit's ref equals the
/// split's, the pending slot is empty after every sync verb, and gc_images
/// refuses while a capture is pending (hazard 6) but sweeps after.
#[test]
fn async_harvest_knob_off_identity_and_gc_guard() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at(&store, &tmp.path().join("cache"), Some((&images, 64)));
    let h = fs.checkpoint_handle();

    // sync commit (the knob-off path): composes capture+land internally.
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = h.commit().expect("sync commit");
    assert!(o1.harvest.is_some(), "the sync verb still reports harvest");
    // no watermark residue: the pending slot is empty
    let st = serde_json::to_value(fs.status().expect("status")).expect("status json");
    assert!(
        st.get("pending_capture").is_none(),
        "status must not carry an unlanded capture after a sync commit: {st}"
    );
    // the same inputs through the split produce the same root (the
    // byte-identity claim, at the root level)
    let store2 = tmp.path().join("store2");
    let images2 = tmp.path().join("images2");
    std::fs::create_dir_all(&images2).expect("mkdir images2");
    let fs2 = mount_at(&store2, &tmp.path().join("cache2"), Some((&images2, 64)));
    let (staging2, fixups2) = battery_upper_staging();
    build_upper_image(staging2.path(), &fixups2, &images2);
    let h2 = fs2.checkpoint_handle();
    h2.capture().expect("capture");
    let o2 = h2.land().expect("land");
    assert_eq!(o1.root, o2.root, "knob-off and split must be byte-identical");
    drop(fs2);

    // gc guard: a pending capture makes the sweep refuse (WouldBlock);
    // after the land it proceeds.
    let host_f4 = tmp.path().join("f4");
    std::fs::write(&host_f4, b"gc guard\n").expect("f4");
    let cmds = [format!("write {} /upper/gc.txt", host_f4.display())];
    let cf = tmp.path().join("gc.cmds");
    std::fs::write(&cf, cmds.join("\n") + "\n").expect("cmdfile");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(images.join("upper.img"))
        .output()
        .expect("gc edit");
    assert!(out.status.success());
    h.capture().expect("capture (pending)");
    let e = fs
        .block_gc_images(&[])
        .expect_err("gc must refuse while a capture is pending");
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}");
    h.land().expect("land");
    fs.block_gc_images(&[]).expect("gc proceeds after the land");
}

// ---------------------------------------------------------------------------
// p59c: capture_dir relocation — off-device harvest staging (default off;
// knob-off identity is the existing suite above, unweakened)
// ---------------------------------------------------------------------------

/// A capture dir on a DIFFERENT filesystem than the images dir (tmpfs
/// /dev/shm when its st_dev differs), or None when the host offers no
/// second device — the EXDEV fallback cannot be constructed there.
fn cross_device_capture_dir(images: &Path) -> Option<tempfile::TempDir> {
    use std::os::unix::fs::MetadataExt;
    let img_dev = std::fs::metadata(images).ok()?.dev();
    let shm = Path::new("/dev/shm");
    let meta = std::fs::metadata(shm).ok()?;
    if !meta.is_dir() || meta.dev() == img_dev {
        return None;
    }
    tempfile::tempdir_in(shm).ok()
}

/// Relocation: with capture_dir set, the capture stages `.copy-*` under
/// the per-run capture root (never images_dir/uppers), the harvest scratch
/// rides the capture root, the land still names the state triple's upper
/// leg under images_dir/uppers, no `.copy-*` residue remains anywhere —
/// and the landed root/tree are byte-identical to a knob-off run over the
/// same upper content (relocation is a pure re-placement).
#[test]
fn capture_dir_relocation_and_identity() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let capture = tempfile::tempdir().expect("capture dir");
    let fs = mount_at_capture(&store, &tmp.path().join("cache"), &images, 64, capture.path());
    let h = fs.checkpoint_handle();

    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    h.capture().expect("capture");
    let run = capture_run_root(capture.path());
    assert_eq!(
        staging_copies(&run.join("uppers")),
        1,
        "the staging copy lives under the capture root"
    );
    assert_eq!(
        staging_copies(&images.join("uppers")),
        0,
        "nothing stages under images_dir/uppers while the knob is on"
    );
    let o = h.land().expect("land");
    let hex = hash_to_hex(&o.root);
    assert!(
        images.join("uppers").join(format!("upper-{hex}.img")).exists(),
        "the LANDED triple's upper leg stays under images_dir"
    );
    assert_eq!(
        staging_copies(&run.join("uppers")),
        0,
        "no .copy-* residue in the capture root"
    );
    assert_eq!(
        staging_copies(&images.join("uppers")),
        0,
        "no .copy-* residue under images_dir"
    );
    assert!(
        run.join(".harvest-work").exists(),
        "the harvest scratch rode the capture root"
    );

    // Knob-off identity: the same upper content through the plain split
    // path lands the SAME root and tree (the same cross-mount invariant
    // async_harvest_knob_off_identity pins for sync vs split).
    let store2 = tmp.path().join("store2");
    let images2 = tmp.path().join("images2");
    std::fs::create_dir_all(&images2).expect("mkdir images2");
    let fs2 = mount_at(&store2, &tmp.path().join("cache2"), Some((&images2, 64)));
    let (staging2, fixups2) = battery_upper_staging();
    build_upper_image(staging2.path(), &fixups2, &images2);
    let h2 = fs2.checkpoint_handle();
    h2.capture().expect("capture (knob off)");
    let o2 = h2.land().expect("land (knob off)");
    assert_eq!(o.root, o2.root, "relocation must not change the landed root");
    assert_eq!(committed(&store, "main"), committed(&store2, "main"));
}

/// Cross-device finish: the capture staged on another filesystem makes
/// finish_checkpoint's rename fail EXDEV; the copy-back fallback lands the
/// triple leg ON-DEVICE (same st_dev as images_dir), byte-faithful (debugfs
/// content oracle), with the capture-root staging cleaned up. Skips loudly
/// when the host offers no capture filesystem on a second device.
#[test]
fn capture_dir_cross_device_exdev_copy_back() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let Some(capture) = cross_device_capture_dir(&images) else {
        eprintln!(
            "skip: no capture filesystem on a second device \
             (need /dev/shm on a different st_dev than {})",
            images.display()
        );
        return;
    };
    let fs = mount_at_capture(&store, &tmp.path().join("cache"), &images, 64, capture.path());
    let h = fs.checkpoint_handle();
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    h.capture().expect("capture");
    let run = capture_run_root(capture.path());
    assert_eq!(staging_copies(&run.join("uppers")), 1);
    let o = h.land().expect("land across the EXDEV boundary");
    let hex = hash_to_hex(&o.root);
    let leg = images.join("uppers").join(format!("upper-{hex}.img"));
    assert!(leg.exists(), "the EXDEV copy-back landed the triple leg");
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| std::fs::metadata(p).expect("stat").dev();
    assert_eq!(
        dev(&leg),
        dev(&images),
        "the triple leg lives on the images_dir device"
    );
    assert_eq!(
        staging_copies(&run.join("uppers")),
        0,
        "the off-device staging was unlinked after the copy-back"
    );
    // Content oracle: the copied-back leg carries the harvested upper's
    // bytes, not just its length.
    let dumped = tmp.path().join("leg-f1.dump");
    let out = Command::new("debugfs")
        .arg("-R")
        .arg(format!("dump /upper/newdir/f1 {}", dumped.display()))
        .arg(&leg)
        .output()
        .expect("debugfs dump");
    assert!(
        out.status.success(),
        "dump: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(&dumped).expect("read dump"),
        b"p25 f1 content\n",
        "the copied-back leg is byte-faithful"
    );
}

/// The p59c crash window: an orphaned `.copy-*` under the capture root is
/// loudly discarded at restart (the sweep covers BOTH staging dirs), the
/// store stays consistent, and the restarted daemon's land verb refuses
/// loudly — the same watermark semantics as on-device staging.
#[test]
fn capture_dir_restart_sweep() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let capture = tempfile::tempdir().expect("capture dir");
    let fs = mount_at_capture(&store, &tmp.path().join("cache"), &images, 64, capture.path());
    let h = fs.checkpoint_handle();

    // k1 LANDED (the comparison anchor) — even the sync path stages through
    // the capture root and finishes back on-device.
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = h.commit().expect("commit k1");

    // k2 captured, then the daemon "crashes" (drop the daemon object; the
    // capture root keeps the orphaned staging, as a SIGKILL would).
    let host_f4 = tmp.path().join("f4");
    std::fs::write(&host_f4, b"lost in the crash window\n").expect("f4");
    let cmds = [format!("write {} /upper/lost.txt", host_f4.display())];
    let cf = tmp.path().join("lost.cmds");
    std::fs::write(&cf, cmds.join("\n") + "\n").expect("cmdfile");
    let out = Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cf)
        .arg(images.join("upper.img"))
        .output()
        .expect("lost edit");
    assert!(out.status.success());
    h.capture().expect("capture k2");
    let run = capture_run_root(capture.path());
    assert_eq!(
        staging_copies(&run.join("uppers")),
        1,
        "the orphaned capture copy sits under the capture root"
    );
    assert_eq!(staging_copies(&images.join("uppers")), 0);
    assert_eq!(
        ref_tree(
            &ObjectStore::new_pack_read_only(&store).expect("store ro"),
            "main",
        ),
        o1.root,
        "CAPTURED must not advance the ref"
    );

    // A restart (fresh daemon over the same store/images/capture dir — the
    // in-process remount re-derives the same per-run root) discards the
    // orphan and the store stays consistent. The stale handle drops before
    // the daemon: it holds the store (one live writer).
    drop(h);
    drop(fs);
    let fs2 = mount_at_capture(&store, &tmp.path().join("cache2"), &images, 64, capture.path());
    assert_eq!(
        staging_copies(&run.join("uppers")),
        0,
        "restart discards the capture-root orphan"
    );
    assert_eq!(
        ref_tree(
            &ObjectStore::new_pack_read_only(&store).expect("store ro"),
            "main",
        ),
        o1.root,
        "the store stays consistent across the crash + restart"
    );
    let e = fs2
        .checkpoint_handle()
        .land()
        .expect_err("land after restart must fail");
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
}

// ---------------------------------------------------------------------------
// p60a: builder writeback pacing (default off; knob-off identity is the
// existing suite above, unweakened)
// ---------------------------------------------------------------------------

/// Knob-ON build: with `build_pacer` set, the paced build completes, the
/// content-keyed image exists and is consumable (debugfs content oracle,
/// the builder_roundtrip_oracle shapes), no `.staging-*` residue is left —
/// and the committed CAS root/tree are byte-identical to a knob-off run
/// over the same fixture upper (pacing re-times writeback, never content).
#[test]
fn build_pacer_knob_on_identity() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");

    // Knob-ON mount: the same battery upper + commit shape as the oracle
    // test — only the builder's writeback timing differs.
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at_pacer(&store, &tmp.path().join("cache"), &images, 64);
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o = fs.checkpoint_handle().commit().expect("commit");
    let root_hex = hash_to_hex(&o.root);
    let rep = fs
        .block_ensure_image(&o.root, false)
        .expect("ensure_image (paced)");
    let img = images.join(format!("base-{root_hex}.img"));
    // The commit already kicked the paced async builder; either THIS call
    // or the racing async build produced the artifact (the oracle checks
    // content — the same leniency as builder_roundtrip_oracle).
    assert!(
        rep.build.built || img.exists(),
        "first paced build (or the async builder won the race)"
    );
    assert_eq!(rep.build.image, img.display().to_string());
    assert!(
        !images.join(format!(".staging-{root_hex}")).exists(),
        "no staging residue after the paced build"
    );
    // Consumable: the image's content answers the debugfs oracle.
    let dumped = tmp.path().join("paced-f1.dump");
    let out = Command::new("debugfs")
        .arg("-R")
        .arg(format!("dump /newdir/f1 {}", dumped.display()))
        .arg(&img)
        .output()
        .expect("debugfs dump");
    assert!(
        out.status.success(),
        "dump: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(&dumped).expect("read dump"),
        b"p25 f1 content\n",
        "the paced build's image is byte-faithful"
    );

    // Knob-off identity: the same upper content through the plain mount
    // lands the SAME root and committed tree — the pacer never touches
    // content (CAS is the truth; the image is derived either way).
    let store2 = tmp.path().join("store2");
    let images2 = tmp.path().join("images2");
    std::fs::create_dir_all(&images2).expect("mkdir images2");
    let fs2 = mount_at(&store2, &tmp.path().join("cache2"), Some((&images2, 64)));
    let (staging2, fixups2) = battery_upper_staging();
    build_upper_image(staging2.path(), &fixups2, &images2);
    let o2 = fs2.checkpoint_handle().commit().expect("commit (knob off)");
    assert_eq!(o.root, o2.root, "pacing must not change the committed root");
    assert_eq!(committed(&store, "main"), committed(&store2, "main"));
}

// ---------------------------------------------------------------------------
// p60b: build debounce (default 0 = off; knob-off identity is the existing
// suite above, unweakened)
// ---------------------------------------------------------------------------

/// Poll until `img` exists (the builder lands its content-keyed artifact by
/// atomic rename), bounded at 60 s — one debounce hold plus one
/// small-fixture build, generous under test-thread contention.
fn wait_until_exists(img: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !img.exists() {
        assert!(
            Instant::now() < deadline,
            "builder never produced {}",
            img.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Coalescing: two commits (kicks) inside the window ⇒ only the LAST root
/// builds. Kick A is superseded inside the hold and never starts (base-A
/// absent — deterministic while the kick-to-kick gap stays under the
/// window, asserted as the test's precondition), and root B's build starts
/// only after the quiet clock runs out: base-B lands at least the window
/// after commit B returned (kick B strictly precedes that return, so the
/// wall measurement is a true lower bound of the hold).
#[test]
fn build_debounce_coalesces_burst() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    const WINDOW_MS: u64 = 300;
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at_debounce(&store, &tmp.path().join("cache"), &images, 64, WINDOW_MS);

    // Kick A: generation A's commit drops root A into the held slot.
    let sta = tempfile::tempdir().expect("staging A");
    let ua = sta.path().join("upper");
    std::fs::create_dir_all(&ua).expect("mkdir upper A");
    std::fs::write(ua.join("a.txt"), b"gen A\n").expect("a.txt");
    build_upper_image(sta.path(), &[], &images);
    let root_a = fs.checkpoint_handle().commit().expect("commit A").root;
    let t_kick_a = Instant::now();

    // Kick B, INSIDE the window (the dig rhythm — a checkpoint verb and
    // its following rollback ~2 s apart — compressed): replaces the held
    // root A and resets the quiet clock. The precondition keeps the test
    // honest: past the window, today's semantics would let A start and
    // the coalescing claim would be vacuous.
    let stb = tempfile::tempdir().expect("staging B");
    let ub = stb.path().join("upper");
    std::fs::create_dir_all(&ub).expect("mkdir upper B");
    std::fs::write(ub.join("b.txt"), b"gen B\n").expect("b.txt");
    build_upper_image(stb.path(), &[], &images);
    let root_b = fs.checkpoint_handle().commit().expect("commit B").root;
    let t_kick_b = Instant::now();
    assert_ne!(root_a, root_b, "the generations must differ");
    assert!(
        t_kick_a.elapsed() < Duration::from_millis(WINDOW_MS),
        "test precondition: kick B landed inside the window (gap {} ms)",
        t_kick_a.elapsed().as_millis()
    );

    let img_a = images.join(format!("base-{}.img", hash_to_hex(&root_a)));
    let img_b = images.join(format!("base-{}.img", hash_to_hex(&root_b)));
    assert!(
        !img_a.exists(),
        "root A's kick is still held — it must not have started"
    );
    // Only B ever builds; A's kick was overwritten unbuilt.
    wait_until_exists(&img_b);
    assert!(
        !img_a.exists(),
        "root A was superseded inside the hold — its image must never exist"
    );
    assert!(
        t_kick_b.elapsed() >= Duration::from_millis(WINDOW_MS),
        "the build must start only after the quiesce window ({} ms)",
        t_kick_b.elapsed().as_millis()
    );
}

/// Quiet-start: a single kick with the knob on still builds — after the
/// hold — and the artifact is consumable (the debugfs content oracle, the
/// builder_roundtrip_oracle shapes) with no staging residue.
#[test]
fn build_debounce_quiet_start() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    const WINDOW_MS: u64 = 150;
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at_debounce(&store, &tmp.path().join("cache"), &images, 64, WINDOW_MS);
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o = fs.checkpoint_handle().commit().expect("commit");
    let root_hex = hash_to_hex(&o.root);
    let t_kick = Instant::now();

    let img = images.join(format!("base-{root_hex}.img"));
    wait_until_exists(&img);
    assert!(
        t_kick.elapsed() >= Duration::from_millis(WINDOW_MS),
        "the lone kick must still wait out the window ({} ms)",
        t_kick.elapsed().as_millis()
    );
    assert!(
        !images.join(format!(".staging-{root_hex}")).exists(),
        "no staging residue after the debounced build"
    );
    // Consumable: the image's content answers the debugfs oracle.
    let dumped = tmp.path().join("debounced-f1.dump");
    let out = Command::new("debugfs")
        .arg("-R")
        .arg(format!("dump /newdir/f1 {}", dumped.display()))
        .arg(&img)
        .output()
        .expect("debugfs dump");
    assert!(
        out.status.success(),
        "dump: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(&dumped).expect("read dump"),
        b"p25 f1 content\n",
        "the debounced build's image is byte-faithful"
    );
}

/// The synchronous on-demand path NEVER debounces: with a window far
/// beyond the test's life (the async kick stays held the whole time),
/// `block_ensure_image` builds immediately and returns the artifact — a
/// consumer naming the root never waits out the window (the priced side
/// effect of the knob never lands on the consumer path).
#[test]
fn build_debounce_ensure_image_immediate() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    const WINDOW_MS: u64 = 30_000;
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at_debounce(&store, &tmp.path().join("cache"), &images, 64, WINDOW_MS);
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o = fs.checkpoint_handle().commit().expect("commit");
    let root_hex = hash_to_hex(&o.root);
    let img = images.join(format!("base-{root_hex}.img"));

    let t0 = Instant::now();
    let rep = fs
        .block_ensure_image(&o.root, false)
        .expect("ensure_image (debounced mount)");
    let took = t0.elapsed();
    // The async kick is still inside its 30 s hold, so THIS call is the
    // one and only builder of the artifact.
    assert!(rep.build.built, "the on-demand path built: {rep:?}");
    assert!(img.exists(), "the image is there the moment ensure returns");
    assert!(
        took < Duration::from_millis(WINDOW_MS),
        "the on-demand path must never wait out the debounce window ({} ms)",
        took.as_millis()
    );
}

// ---------------------------------------------------------------------------
// p61: lazy build (default off; knob-off identity is the existing builder
// suite above, unweakened — the eager per-commit kick is exactly what it
// exercises)
// ---------------------------------------------------------------------------

/// Count images_dir entries whose name starts with `prefix` (the builder's
/// async-path observables: `base-` images, `.staging-` dirs, `.build-`
/// in-flight images).
fn count_prefixed(images: &Path, prefix: &str) -> usize {
    std::fs::read_dir(images)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
                .count()
        })
        .unwrap_or(0)
}

/// Lazy = no async builds: with the knob on, a commit sequence that today
/// kicks the builder on every land produces NO async artifact — no
/// `base-<hex>.img`, no `.staging-*`/`.build-*` residue — while the
/// committed root/tree is byte-identical to a knob-off run (laziness never
/// touches content; CAS is the truth, images are derived).
#[test]
fn build_lazy_knob_on_no_async_builds() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at_lazy(&store, &tmp.path().join("cache"), &images, 64);

    // Two commits over the battery upper (the dig rhythm: a checkpoint and
    // its follow-up land — each returns through finish_checkpoint, today a
    // kick site; the second commit re-harvests the same upper idempotently,
    // landing the SAME root).
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o1 = fs.checkpoint_handle().commit().expect("commit 1");
    let o2 = fs.checkpoint_handle().commit().expect("commit 2");
    assert_eq!(o1.root, o2.root, "the idempotent re-commit lands the same root");
    let root_hex = hash_to_hex(&o1.root);

    // Grace window: a kick that slipped through would be taken by the
    // worker immediately (debounce 0) and its `.staging-<hex>` would appear
    // within milliseconds — half a second makes the absence observably
    // meaningful, not just vacuously true.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        count_prefixed(&images, "base-"),
        0,
        "lazy: no async build may produce a base image"
    );
    assert_eq!(
        count_prefixed(&images, ".staging-"),
        0,
        "lazy: no async build staging residue"
    );
    assert_eq!(
        count_prefixed(&images, ".build-"),
        0,
        "lazy: no in-flight async build image"
    );
    // The state triple's upper leg still landed (the knob suppresses only
    // the build kick, never the triple naming).
    assert!(
        images
            .join("uppers")
            .join(format!("upper-{root_hex}.img"))
            .exists(),
        "the triple's upper leg is still named by the root"
    );

    // Knob-off identity: the same upper content through the plain mount
    // lands the SAME root and committed tree — laziness never touches
    // content.
    let store2 = tmp.path().join("store2");
    let images2 = tmp.path().join("images2");
    std::fs::create_dir_all(&images2).expect("mkdir images2");
    let fs2 = mount_at(&store2, &tmp.path().join("cache2"), Some((&images2, 64)));
    let (staging2, fixups2) = battery_upper_staging();
    build_upper_image(staging2.path(), &fixups2, &images2);
    let o_knob_off = fs2.checkpoint_handle().commit().expect("commit (knob off)");
    assert_eq!(
        o1.root, o_knob_off.root,
        "lazy must not change the committed root"
    );
    assert_eq!(committed(&store, "main"), committed(&store2, "main"));
}

/// On-demand intact: with the knob on, the synchronous consumer path
/// (`block_ensure_image` → `build_one`) still builds — built=true proves no
/// async build won the race — and the image is consumable (the debugfs
/// content oracle, the builder_roundtrip_oracle shapes) with no staging
/// residue; a second ensure reuses the content-keyed artifact (built=false,
/// the fork/restore naming the root pays the build exactly once).
#[test]
fn build_lazy_knob_ensure_image_on_demand() {
    if !have_tools() {
        eprintln!("skip: no debugfs/mke2fs");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let store = tmp.path().join("store");
    let images = tmp.path().join("images");
    std::fs::create_dir_all(&images).expect("mkdir images");
    let fs = mount_at_lazy(&store, &tmp.path().join("cache"), &images, 64);
    let (staging, fixups) = battery_upper_staging();
    build_upper_image(staging.path(), &fixups, &images);
    let o = fs.checkpoint_handle().commit().expect("commit");
    let root_hex = hash_to_hex(&o.root);
    assert!(
        !images.join(format!("base-{root_hex}.img")).exists(),
        "precondition: the suppressed kick produced nothing"
    );

    // The consumer names the root — the synchronous build is the standing
    // floor, paid explicitly here.
    let t0 = Instant::now();
    let rep = fs
        .block_ensure_image(&o.root, false)
        .expect("ensure_image (lazy mount)");
    let took = t0.elapsed();
    let img = images.join(format!("base-{root_hex}.img"));
    assert!(
        rep.build.built,
        "the on-demand path built (no async build raced it): {rep:?}"
    );
    assert!(
        img.exists(),
        "the image is there the moment ensure returns"
    );
    assert!(
        took < Duration::from_secs(60),
        "the synchronous build completes in test time ({} ms)",
        took.as_millis()
    );
    assert!(
        !images.join(format!(".staging-{root_hex}")).exists(),
        "no staging residue after the on-demand build"
    );
    // Consumable: the image's content answers the debugfs oracle.
    let dumped = tmp.path().join("lazy-f1.dump");
    let out = Command::new("debugfs")
        .arg("-R")
        .arg(format!("dump /newdir/f1 {}", dumped.display()))
        .arg(&img)
        .output()
        .expect("debugfs dump");
    assert!(
        out.status.success(),
        "dump: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(&dumped).expect("read dump"),
        b"p25 f1 content\n",
        "the on-demand build's image is byte-faithful"
    );

    // Reuse: the content key is present — a fork/restore naming the same
    // root again pays nothing.
    let rep2 = fs
        .block_ensure_image(&o.root, false)
        .expect("ensure_image (reuse)");
    assert!(!rep2.build.built, "the second ensure reuses: {rep2:?}");
    assert_eq!(rep2.build.image, img.display().to_string());
}

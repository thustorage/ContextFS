//! Phase 3 test matrix for `AgentVfs` (spec: Testing). Unit/integration
//! tests call the `FileSystem` trait directly — nothing is mounted. The
//! fixture is a source tree (nested dirs, file, hardlink pair, symlink,
//! fifo, `user.*` xattrs) packed by `nydus-image` (the `rafs_smoke`
//! pattern), with a per-test pack store in a tempdir.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use agentvfs::inode_table::ROOT_ID;
use agentvfs::object_store::{MAX_PACK_PARENT_LAYERS, ObjectStore};
use agentvfs::pack_store::{DATA_PACK_FILE, META_LOG_FILE};
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc, AgentVfsMountConfig, RB_PACK_NAME};
use agentvfs::working_tree::EntryKind;
use agentvfs::{serialize_working_tree_v2, Backing, CasError, Hash, NodeKey};
use fuse_backend_rs::abi::fuse_abi::{stat64, CreateIn, SetattrValid};
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, GetxattrReply, ListxattrReply, OpenOptions,
    ZeroCopyReader, ZeroCopyWriter,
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
        // `cargo test` sets cwd to the package dir (src/agentvfs), so resolve
        // the default path against the workspace root via CARGO_MANIFEST_DIR.
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest
            .ancestors()
            .nth(2)
            .unwrap_or_else(|| manifest.parent().unwrap())
            .join("thirdparty/nydus/target/debug/nydus-image")
    })
}

const HELLO_CONTENT: &[u8] = b"hello, agentvfs\n";
const ISSUE_CONTENT: &[u8] = b"issue file\n";
const MOTD_CONTENT: &[u8] = b"motd\n";
const TOOL_CONTENT: &[u8] = b"tool-binary\n";
const LINK_TARGET: &str = "../hello.txt";

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(|| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src = root.join("src");
        std::fs::create_dir_all(src.join("etc")).expect("mkdir etc");
        std::fs::create_dir_all(src.join("bin")).expect("mkdir bin");
        std::fs::create_dir_all(src.join("dev")).expect("mkdir dev");
        std::fs::write(src.join("hello.txt"), HELLO_CONTENT).expect("write hello");
        std::fs::write(src.join("etc/issue"), ISSUE_CONTENT).expect("write issue");
        std::fs::write(src.join("etc/motd"), MOTD_CONTENT).expect("write motd");
        std::fs::write(src.join("bin/tool"), TOOL_CONTENT).expect("write tool");
        std::fs::hard_link(src.join("bin/tool"), src.join("bin/tool-link")).expect("hardlink");
        std::os::unix::fs::symlink(LINK_TARGET, src.join("etc/hello-link")).expect("symlink");
        // fifo: libc::mkfifo (no extra dev-deps).
        let fifo = CString::new(src.join("dev/fifo0").as_os_str().as_encoded_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) };
        assert_eq!(rc, 0, "mkfifo: {}", io::Error::last_os_error());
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

/// Mount config JSON: the `rafs_smoke` ConfigV2 shape plus the `"agentvfs"`
/// side key, parsed twice (ConfigV2 ignores the side key).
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

/// Mount config JSON with optional direct `parent_store` and nearest-first
/// `parent_stores` chain, parsed the same double-parse way as `config_json`.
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

fn layered_mount_parts(
    cache: &Path,
    store: &Path,
    branch: &str,
    parent_store: Option<&Path>,
    parent_stores: &[PathBuf],
) -> (AgentVfsMountConfig, Arc<ConfigV2>) {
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
    (doc.agentvfs, Arc::new(cfg))
}

fn mount_layered_with(
    store: &Path,
    cache: &Path,
    branch: &str,
    parent_store: Option<&Path>,
    parent_stores: &[PathBuf],
) -> io::Result<AgentVfs> {
    let (mount_cfg, rafs_cfg) =
        layered_mount_parts(cache, store, branch, parent_store, parent_stores);
    AgentVfs::new(&mount_cfg, rafs_cfg, &fixture().bootstrap)
}

fn mount_parent(store: &Path, parent: &Path, cache: &Path, branch: &str) -> AgentVfs {
    mount_layered_with(store, cache, branch, Some(parent), &[]).expect("layered mount")
}

fn read_ref_tree(fs: &AgentVfs, branch: &str) -> Option<Hash> {
    let target = fs.object_store().read_ref(branch).unwrap()?;
    Some(fs.object_store().tree_root_for_ref(&target).unwrap())
}

fn pack_store_at(dir: &Path) -> ObjectStore {
    let store = ObjectStore::new_pack(dir);
    store.init_layout().expect("init_layout");
    store
}

fn checkpoint_store(store: &ObjectStore) {
    let pending: Vec<Hash> = store.drain_pending().into_iter().collect();
    store.fsync_pending(&pending).expect("fsync_pending");
}

fn pack_file_bytes(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(dir.join(DATA_PACK_FILE)).expect("read data.pack"),
        std::fs::read(dir.join(META_LOG_FILE)).expect("read meta.log"),
    )
}

/// Phase 39: a fresh mount with explicit kernel cache timeouts (the shrink
/// window's revalidation envelope rides max(entry, attr) + 250 ms; zeroed
/// here so the envelope is slack-sized and tests can cross it).
fn mount_timeouts(branch: &str, entry_secs: f64, attr_secs: f64) -> (tempfile::TempDir, AgentVfs) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = tmp.path().join("store");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
    let f = fixture();
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "{}", "entry_timeout_secs": {}, "attr_timeout_secs": {} }}
}}"#,
        f.blobs.display(),
        cache.display(),
        store.display(),
        branch,
        entry_secs,
        attr_secs
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    let fs = AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new");
    (tmp, fs)
}

/// Phase 23: a `mount` on a v4 store — the version file is PRE-SEEDED
/// before AgentVfs::new (the creation env is not an option: lib tests
/// share one process, the env would race — the memsnap_fc.rs caveat).
fn mount_v4(branch: &str) -> (tempfile::TempDir, AgentVfs) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = tmp.path().join("store");
    std::fs::create_dir_all(&store).expect("mkdir store");
    std::fs::write(store.join("version"), b"4\n").expect("pre-seed v4 version");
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
// ZeroCopyReader/Writer test doubles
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
        // Root: a dot lookup takes the ref like any other component.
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

/// Read an entire file through the trait (fresh lookup; ref returned).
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

/// Phase 39: `read_file` by inode — like `write_at_ino`, this models the
/// guest reading through a LIVE dentry (no LOOKUP issued, so the shrink
/// window under test is not closed by the assertion itself).
fn read_file_ino(fs: &AgentVfs, ino: u64) -> io::Result<Vec<u8>> {
    let c = ctx();
    let (h, _, _) = fs.open(&c, ino, libc::O_RDONLY as u32, 0)?;
    let h = h.expect("handle");
    let mut out = Vec::new();
    loop {
        let mut w = VecWriter::default();
        let n = fs.read(&c, ino, h, &mut w, 1 << 20, out.len() as u64, None, 0)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&w.0[..n]);
        if n < (1 << 20) {
            break;
        }
    }
    fs.release(&c, ino, 0, h, false, false, None)?;
    fs.forget(&c, ino, 1);
    Ok(out)
}

/// Create (or truncate) a file and write `data` to it through the trait.
/// A miss arrives from lp as ENOENT either way (lp renders the armed
/// cache's zero-inode negatives as ENOENT).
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

/// Merged readdir of a directory path: (name, dirent-ino, type) sorted by name.
fn dir_entries(fs: &AgentVfs, path: &str) -> io::Result<Vec<(Vec<u8>, u64, u32)>> {
    let c = ctx();
    let e = lp(fs, path)?;
    let (h, _) = fs.opendir(&c, e.inode, 0)?;
    let h = h.expect("dir handle");
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdir(&c, e.inode, h, 0, offset, &mut |de: DirEntry| {
            batch.push((de.name.to_vec(), de.ino, de.type_));
            Ok(1)
        })?;
        if batch.is_empty() {
            break;
        }
        offset += batch.len() as u64;
        out.extend(batch);
    }
    fs.releasedir(&c, e.inode, 0, h)?;
    if e.inode != ROOT_ID {
        fs.forget(&c, e.inode, 1);
    }
    out.sort();
    Ok(out)
}

fn entry_names(entries: &[(Vec<u8>, u64, u32)]) -> Vec<Vec<u8>> {
    entries.iter().map(|(n, _, _)| n.clone()).collect()
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().expect("errno")
}

fn zeroed_stat() -> stat64 {
    // Safe: stat64 is POD.
    unsafe { std::mem::zeroed() }
}

// ---------------------------------------------------------------------------
// Mount config / construction
// ---------------------------------------------------------------------------

#[test]
fn config_side_key_double_parse() {
    let json = config_json(
        Path::new("/blobs"),
        Path::new("/cache"),
        Path::new("/store"),
        "main",
    );
    // ConfigV2 parses and ignores the side key.
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2");
    assert_eq!(cfg.version, 2);
    // The agentvfs doc reads only the side key.
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("doc");
    assert_eq!(doc.agentvfs.store, "/store");
    assert_eq!(doc.agentvfs.branch, "main");
    assert_eq!(doc.agentvfs.entry_timeout_secs, 1.0);
    assert_eq!(doc.agentvfs.attr_timeout_secs, 1.0);
    // Defaults: branch and both timeouts.
    let minimal = r#"{ "agentvfs": { "store": "/s" } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(minimal).expect("minimal");
    assert_eq!(doc.agentvfs.branch, "main");
    assert_eq!(doc.agentvfs.entry_timeout_secs, 1.0);
    // Explicit values.
    let explicit = r#"{ "agentvfs": { "store": "/s", "branch": "dev", "entry_timeout_secs": 2.5, "attr_timeout_secs": 0.5 } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(explicit).expect("explicit");
    assert_eq!(doc.agentvfs.branch, "dev");
    assert_eq!(doc.agentvfs.entry_timeout_secs, 2.5);
}

/// p59c: the block `capture_dir` knob parses explicitly and defaults to
/// None — knob-off is today's on-device harvest staging, byte-identical.
#[test]
fn block_capture_dir_serde_defaults_and_explicit() {
    let base = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64 } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(base).expect("block without capture_dir");
    let b = doc.agentvfs.block.expect("block");
    assert_eq!(b.images_dir, "/i");
    assert_eq!(b.upper_mb, 64);
    assert!(b.capture_dir.is_none(), "default: the knob is off");
    let explicit = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64, "capture_dir": "/dev/shm" } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(explicit).expect("explicit capture_dir");
    assert_eq!(
        doc.agentvfs.block.expect("block").capture_dir.as_deref(),
        Some("/dev/shm")
    );
}

/// p60a: the block `build_pacer` knob parses explicitly and defaults to
/// false — knob-off is today's unpaced builder, byte-identical.
#[test]
fn block_build_pacer_serde_defaults_and_explicit() {
    let base = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64 } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(base).expect("block without build_pacer");
    let b = doc.agentvfs.block.expect("block");
    assert_eq!(b.images_dir, "/i");
    assert_eq!(b.upper_mb, 64);
    assert!(!b.build_pacer, "default: the knob is off");
    let explicit = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64, "build_pacer": true } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(explicit).expect("explicit build_pacer");
    assert!(doc.agentvfs.block.expect("block").build_pacer);
}

/// p60b: the block `build_debounce_ms` knob parses explicitly and defaults
/// to 0 — knob-off is today's immediate-kick builder, byte-identical.
#[test]
fn block_build_debounce_serde_defaults_and_explicit() {
    let base = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64 } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(base).expect("block without build_debounce_ms");
    let b = doc.agentvfs.block.expect("block");
    assert_eq!(b.images_dir, "/i");
    assert_eq!(b.upper_mb, 64);
    assert_eq!(b.build_debounce_ms, 0, "default: the knob is off");
    let explicit = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64, "build_debounce_ms": 2000 } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(explicit).expect("explicit build_debounce_ms");
    assert_eq!(doc.agentvfs.block.expect("block").build_debounce_ms, 2000);
}

/// p61: the block `lazy_build` knob parses explicitly and defaults to
/// false — knob-off is today's eager per-commit builder kick,
/// byte-identical.
#[test]
fn block_lazy_build_serde_defaults_and_explicit() {
    let base = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64 } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(base).expect("block without lazy_build");
    let b = doc.agentvfs.block.expect("block");
    assert_eq!(b.images_dir, "/i");
    assert_eq!(b.upper_mb, 64);
    assert!(!b.lazy_build, "default: the knob is off");
    let explicit = r#"{ "agentvfs": { "store": "/s", "block": { "images_dir": "/i", "upper_mb": 64, "lazy_build": true } } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(explicit).expect("explicit lazy_build");
    assert!(doc.agentvfs.block.expect("block").lazy_build);
}

#[test]
fn new_rejects_bad_timeouts() {
    let tmp = tempfile::tempdir().unwrap();
    let f = fixture();
    // Negative, NaN, and infinite timeouts are rejected at construction.
    for bad in [-1.0, f64::NAN, f64::INFINITY] {
        let json = config_json(&f.blobs, &tmp.path().join("c"), &tmp.path().join("s"), "main");
        let mut doc: AgentVfsConfigDoc = serde_json::from_str(&json).unwrap();
        doc.agentvfs.entry_timeout_secs = bad;
        let cfg: ConfigV2 = serde_json::from_str(&json).unwrap();
        assert!(
            AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).is_err(),
            "timeout {bad} must be rejected"
        );
    }
}

// ---------------------------------------------------------------------------
// Read path
// ---------------------------------------------------------------------------

#[test]
fn lookup_and_getattr_base() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();
    assert_ne!(e.inode, 0);
    assert_eq!(e.generation, 1);
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFREG);
    assert_eq!(e.attr.st_size, HELLO_CONTENT.len() as i64);
    assert_eq!(e.attr.st_nlink, 1);
    // Timeouts come from the mount config (1.0 s) and are always set.
    assert_eq!(e.attr_timeout, std::time::Duration::from_secs(1));
    assert_eq!(e.entry_timeout, std::time::Duration::from_secs(1));
    let (st, to) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(st.st_size, HELLO_CONTENT.len() as i64);
    assert_eq!(to, std::time::Duration::from_secs(1));
    fs.forget(&c, e.inode, 1);

    let (st, _) = fs.getattr(&c, ROOT_ID, None).unwrap();
    assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFDIR);

    // Negative lookups (default ON): a zero-inode entry the kernel caches
    // for the configured entry_timeout, not a bare ENOENT it re-asks. (lp
    // renders the same miss as ENOENT — the guest's walk stops there.)
    let miss = fs.lookup(&c, ROOT_ID, &cstr("nope")).unwrap();
    assert_eq!(miss.inode, 0);
    assert_eq!(miss.entry_timeout, std::time::Duration::from_secs(1));
    let etc = lp(&fs, "/etc").unwrap();
    let miss = fs.lookup(&c, etc.inode, &cstr("nope")).unwrap();
    assert_eq!(miss.inode, 0);
    assert_eq!(miss.entry_timeout, std::time::Duration::from_secs(1));
    fs.forget(&c, etc.inode, 1);
    // Not-a-directory traversal.
    let file = lp(&fs, "/hello.txt").unwrap();
    let e = fs.lookup(&c, file.inode, &cstr("child")).unwrap_err();
    assert_eq!(errno(&e), libc::ENOTDIR);
    fs.forget(&c, file.inode, 1);
}

#[test]
fn base_lookup_reuses_probe_path_result_during_revalidation() {
    let (_t, fs) = mount("main");
    let c = ctx();

    let before = fs.rafs_path_lookups_for_test();
    let etc = fs.lookup(&c, ROOT_ID, &cstr("etc")).unwrap();
    assert_eq!(fs.rafs_path_lookups_for_test() - before, 1);

    let before = fs.rafs_path_lookups_for_test();
    let issue = fs.lookup(&c, etc.inode, &cstr("issue")).unwrap();
    assert_eq!(issue.attr.st_size, ISSUE_CONTENT.len() as i64);
    assert_eq!(fs.rafs_path_lookups_for_test() - before, 1);

    let before = fs.rafs_path_lookups_for_test();
    let missing = fs.lookup(&c, etc.inode, &cstr("missing")).unwrap();
    assert_eq!(missing.inode, 0);
    assert_eq!(fs.rafs_path_lookups_for_test() - before, 1);
}

// ---------------------------------------------------------------------------
// Negative-dentry caching (AGENTVFS_NEG_ENTRY_CACHE; default ON, =0 opts out)
// ---------------------------------------------------------------------------

#[test]
fn neg_entry_cache_genuine_miss_replies_zero_inode() {
    // The default: no env, no setter call — armed out of the box.
    let (_t, fs) = mount("main");
    let c = ctx();
    // Root-level miss: a zero-inode entry the kernel may cache, not an
    // error it re-asks on every lookup.
    let e = fs.lookup(&c, ROOT_ID, &cstr("nope")).unwrap();
    assert_eq!(e.inode, 0, "a negative entry carries no inode");
    assert_eq!(
        e.entry_timeout,
        std::time::Duration::from_secs(1),
        "the cache lifetime IS the configured entry timeout"
    );
    // A nested miss (through a real parent) takes the same exit.
    let etc = lp(&fs, "/etc").unwrap();
    let e = fs.lookup(&c, etc.inode, &cstr("nope")).unwrap();
    assert_eq!(e.inode, 0);
    assert_eq!(e.entry_timeout, std::time::Duration::from_secs(1));
    fs.forget(&c, etc.inode, 1);
}

#[test]
fn neg_entry_cache_opt_out_replies_bare_enoent() {
    // AGENTVFS_NEG_ENTRY_CACHE=0 (via the setter): bit-for-bit the
    // pre-knob behavior.
    let (_t, mut fs) = mount("main");
    fs.set_neg_entry_cache_for_test(false);
    let c = ctx();
    let miss = fs.lookup(&c, ROOT_ID, &cstr("nope")).unwrap_err();
    assert_eq!(errno(&miss), libc::ENOENT);
    let miss = lp(&fs, "/etc/nope").unwrap_err();
    assert_eq!(errno(&miss), libc::ENOENT);
}

#[test]
fn neg_entry_cache_probes_stay_bare_enoent() {
    let (_t, fs) = mount("main");
    let c = ctx();
    // The rollback-pack probe: a cached negative for the pack name would
    // hide a freshly-served pack mid-rollback, so it never converts.
    let name = CString::new(RB_PACK_NAME).unwrap();
    let miss = fs.lookup(&c, ROOT_ID, &name).unwrap_err();
    assert_eq!(errno(&miss), libc::ENOENT);
    // The defensive dot-entry branch (".." on a non-root inode) likewise.
    let file = lp(&fs, "/hello.txt").unwrap();
    let miss = fs.lookup(&c, file.inode, &cstr("..")).unwrap_err();
    assert_eq!(errno(&miss), libc::ENOENT);
    fs.forget(&c, file.inode, 1);
}

#[test]
fn read_base_file() {
    let (_t, fs) = mount("main");
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), HELLO_CONTENT);
    assert_eq!(read_file(&fs, "/etc/issue").unwrap(), ISSUE_CONTENT);
    // Offset clamp + EOF.
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();
    let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h = h.unwrap();
    let mut w = VecWriter::default();
    let n = fs.read(&c, e.inode, h, &mut w, 5, 7, None, 0).unwrap();
    assert_eq!(&w.0[..n], b"agentvfs\n".get(0..5).unwrap());
    let mut w = VecWriter::default();
    let n = fs
        .read(&c, e.inode, h, &mut w, 100, HELLO_CONTENT.len() as u64, None, 0)
        .unwrap();
    assert_eq!(n, 0, "offset at size is EOF");
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
    // A read-only open must not copy up.
    assert!(fs.working_tree().lookup(b"/hello.txt").is_none());
}

#[test]
fn base_hardlink_aliasing() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let a = lp(&fs, "/bin/tool").unwrap();
    let b = lp(&fs, "/bin/tool-link").unwrap();
    assert_eq!(a.inode, b.inode, "image hardlinks alias to one nodeid");
    assert_eq!(a.attr.st_nlink, 2);
    assert_eq!(b.attr.st_nlink, 2);
    // readdir dirents alias too.
    let entries = dir_entries(&fs, "/bin").unwrap();
    let by_name: HashMap<_, _> = entries.iter().map(|(n, i, t)| (n.clone(), (*i, *t))).collect();
    assert_eq!(by_name[b"tool".as_slice()].0, by_name[b"tool-link".as_slice()].0);
    assert_eq!(by_name[b"tool".as_slice()].1, libc::DT_REG as u32);
    fs.forget(&c, a.inode, 1);
    fs.forget(&c, b.inode, 1);
}

#[test]
fn symlink_readlink_base() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/etc/hello-link").unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFLNK);
    let target = fs.readlink(&c, e.inode).unwrap();
    assert_eq!(target, LINK_TARGET.as_bytes());
    fs.forget(&c, e.inode, 1);
}

#[test]
fn readdir_merged_and_cookies() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let entries = dir_entries(&fs, "/").unwrap();
    assert_eq!(
        entry_names(&entries),
        vec![
            b"bin".to_vec(),
            b"dev".to_vec(),
            b"etc".to_vec(),
            b"hello.txt".to_vec()
        ]
    );
    // Mutation merge: create shows, tombstone hides.
    write_file(&fs, "/newfile", b"x").unwrap();
    fs.unlink(&c, ROOT_ID, &cstr("hello.txt")).unwrap();
    let entries = dir_entries(&fs, "/").unwrap();
    assert_eq!(
        entry_names(&entries),
        vec![b"bin".to_vec(), b"dev".to_vec(), b"etc".to_vec(), b"newfile".to_vec()]
    );
    // Cookies resume: serve the root dir two entries at a time.
    let (h, _) = fs.opendir(&c, ROOT_ID, 0).unwrap();
    let h = h.unwrap();
    let mut seen = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdir(&c, ROOT_ID, h, 0, offset, &mut |de: DirEntry| {
            if batch.len() == 2 {
                return Ok(0); // buffer full: not consumed
            }
            batch.push((de.name.to_vec(), de.offset));
            Ok(1)
        })
        .unwrap();
        if batch.is_empty() {
            break;
        }
        offset = batch.last().unwrap().1;
        seen.extend(batch.into_iter().map(|(n, _)| n));
    }
    fs.releasedir(&c, ROOT_ID, 0, h).unwrap();
    seen.sort();
    assert_eq!(seen, entry_names(&dir_entries(&fs, "/").unwrap()));
}

#[test]
fn readdirplus_pagination_never_drops_boundary_entries() {
    // The guest kernel serves getdents via READDIRPLUS with a bounded buffer
    // and resumes from the last consumed cookie. The first entry that does
    // not fit takes the buffer-full path: readdirplus holds only a transient
    // ref on it, which it forgets again. Without the opendir snapshot pin
    // that forget evicted the (ref-less) snapshot node, and the resumed call
    // silently skipped the dead nodeid — one entry lost per page boundary
    // (the gate9c 4-entry drop over the workbench rootfs). Drain the root
    // one entry per page: every boundary must still deliver its entry.
    let (_t, fs) = mount("main");
    let c = ctx();
    let (h, _) = fs.opendir(&c, ROOT_ID, 0).unwrap();
    let h = h.unwrap();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut plus_refs: Vec<(u64, u64)> = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch: Vec<(Vec<u8>, u64, u64)> = Vec::new();
        fs.readdirplus(&c, ROOT_ID, h, 0, offset, &mut |de: DirEntry, e: Entry| {
            if batch.len() == 1 {
                return Ok(0); // buffer full: not consumed
            }
            batch.push((de.name.to_vec(), de.offset, e.inode));
            Ok(1)
        })
        .unwrap();
        if batch.is_empty() {
            break;
        }
        offset = batch.last().unwrap().1;
        for (name, _, ino) in batch {
            seen.push(name);
            plus_refs.push((ino, 1));
        }
    }
    seen.sort();
    assert_eq!(
        seen,
        entry_names(&dir_entries(&fs, "/").unwrap()),
        "paged readdirplus must not drop boundary entries"
    );
    // Kernel protocol: one forget per consumed plus entry; releasedir drops
    // the snapshot pins. Live nodes linger at zero refs (st_ino stability) —
    // the leak check is that every non-root counter drains to zero (the
    // harness's own path lookups leave residual refs on the root).
    fs.batch_forget(&c, plus_refs);
    fs.releasedir(&c, ROOT_ID, 0, h).unwrap();
    for n in fs.inode_table().snapshot_all() {
        if n.id == ROOT_ID {
            continue;
        }
        assert_eq!(
            (n.nlookup, n.open_handles),
            (0, 0),
            "snapshot pins leak past releasedir: {n:?}"
        );
    }
}

#[test]
fn readdirplus_takes_refs_plain_readdir_does_not() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let (h, _) = fs.opendir(&c, ROOT_ID, 0).unwrap();
    let h = h.unwrap();
    // Plain readdir: no refs.
    fs.readdir(&c, ROOT_ID, h, 0, 0, &mut |_de| Ok(1)).unwrap();
    for n in fs.inode_table().snapshot_all() {
        if n.id == ROOT_ID {
            continue;
        }
        assert_eq!(n.nlookup, 0, "plain readdir takes no refs");
    }
    // readdirplus: one ref per returned child.
    let mut plus = Vec::new();
    fs.readdirplus(&c, ROOT_ID, h, 0, 0, &mut |de: DirEntry, e: Entry| {
        plus.push((de.name.to_vec(), e));
        Ok(1)
    })
    .unwrap();
    assert_eq!(plus.len(), 4);
    let mut expected: HashMap<u64, u64> = HashMap::new();
    for (_, e) in &plus {
        *expected.entry(e.inode).or_insert(0) += 1;
        assert_eq!(e.generation, 1);
        assert_eq!(e.attr_timeout, std::time::Duration::from_secs(1));
        assert_eq!(e.entry_timeout, std::time::Duration::from_secs(1));
    }
    for (id, count) in &expected {
        let n = fs.inode_table().get(*id).unwrap();
        assert_eq!(n.nlookup, *count, "readdirplus ref per returned child");
    }
    // The kernel owes a forget per plus entry; the refs drain to zero.
    fs.batch_forget(&c, expected.into_iter().collect());
    for n in fs.inode_table().snapshot_all() {
        if n.id != ROOT_ID {
            assert_eq!(n.nlookup, 0);
        }
    }
    fs.releasedir(&c, ROOT_ID, 0, h).unwrap();
}

#[test]
fn mutation_under_base_dir_keeps_lookup_nodeid_stable() {
    // Regression for the agent-state agentvfs-fc getcwd failure (the
    // matplotlib orig-1 cell): the first mutation under a base-backed
    // directory synthesizes a virtual WorkingTree entry for it
    // (ensure_ancestors chain completeness). A lookup afterwards must STILL
    // return the pre-mutation nodeid — a fresh nodeid makes the guest
    // kernel invalidate the dentry it holds on the next entry-timeout
    // revalidation, and a process parked in the directory loses its cwd
    // (getcwd() → ENOENT; py3.8 pkgutil.extend_path → _path_isdir('') is
    // where the import tripped over it).
    let (_t, fs) = mount("main");
    let c = ctx();
    // /etc is a pure-base dir in the fixture; this lookup models the kernel
    // dentry a process holds as its cwd.
    let before = lp(&fs, "/etc").unwrap();
    let before_node = fs.inode_table().get(before.inode).unwrap();
    assert!(matches!(before_node.backing, Backing::Base(_)));
    // First mutation under /etc → virtual ancestor synthesis at /etc.
    write_file(&fs, "/etc/probe", b"x").unwrap();
    let after = lp(&fs, "/etc").unwrap();
    assert_eq!(
        before.inode, after.inode,
        "lookup of a base dir must survive ancestor synthesis with its nodeid unchanged"
    );
    // The synthesized entry is transparent: same base attrs, and the
    // merged listing shows base children plus the mutation.
    assert_eq!(before.attr.st_mode, after.attr.st_mode);
    let mut names = entry_names(&dir_entries(&fs, "/etc").unwrap());
    names.sort();
    assert_eq!(
        names,
        vec![
            b"hello-link".to_vec(),
            b"issue".to_vec(),
            b"motd".to_vec(),
            b"probe".to_vec()
        ]
    );
    // readdirplus must agree with lookup on the nodeid (the guest kernel
    // serves getdents via READDIRPLUS — the second aliasing vector).
    let (h, _) = fs.opendir(&c, ROOT_ID, 0).unwrap();
    let h = h.unwrap();
    let mut plus_ino = None;
    fs.readdirplus(&c, ROOT_ID, h, 0, 0, &mut |de: DirEntry, e: Entry| {
        if de.name == b"etc" {
            plus_ino = Some(e.inode);
        }
        Ok(1)
    })
    .unwrap();
    fs.releasedir(&c, ROOT_ID, 0, h).unwrap();
    assert_eq!(
        plus_ino,
        Some(before.inode),
        "readdirplus and lookup disagree on the synthesized dir's nodeid"
    );
    // Materialization (metadata write → copy-up flips Base → Overlay in
    // place) must preserve the nodeid as well.
    let st = fs.getattr(&c, before.inode, None).unwrap().0;
    fs.setattr(&c, before.inode, st, None, SetattrValid::MODE)
        .unwrap();
    let materialized = lp(&fs, "/etc").unwrap();
    assert_eq!(
        before.inode, materialized.inode,
        "copy-up of the synthesized dir changed its nodeid"
    );
    assert_eq!(read_file(&fs, "/etc/probe").unwrap(), b"x");
}

// ---------------------------------------------------------------------------
// Mutation
// ---------------------------------------------------------------------------

#[test]
fn create_write_read_back() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let (e, h, _, _) = fs
        .create(
            &c,
            ROOT_ID,
            &cstr("new.txt"),
            CreateIn {
                flags: 0,
                mode: 0o644,
                umask: 0,
                fuse_flags: 0,
            },
        )
        .unwrap();
    assert_ne!(e.inode, 0);
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFREG);
    assert_eq!(e.attr.st_mode & 0o777, 0o644);
    assert_eq!(e.attr.st_size, 0);
    let h = h.unwrap();
    // Patch writes: "abc" at 0, "def" at 6 (zero gap).
    let mut r = SliceReader::new(b"abc");
    fs.write(&c, e.inode, h, &mut r, 3, 0, None, false, 0, 0).unwrap();
    let mut r = SliceReader::new(b"def");
    fs.write(&c, e.inode, h, &mut r, 3, 6, None, false, 0, 0).unwrap();
    fs.flush(&c, e.inode, h, 0).unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    assert_eq!(read_file(&fs, "/new.txt").unwrap(), b"abc\0\0\0def");
    let (st, _) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(st.st_size, 9);
    // The WorkingTree picked it up (host-side assertion, Gate 2's WRITE_SMOKE).
    let wt_e = fs.working_tree().lookup(b"/new.txt").unwrap();
    assert_eq!(wt_e.kind, EntryKind::Blob);
    fs.forget(&c, e.inode, 1);
}

#[test]
fn copy_up_write_base_file() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();
    let (h, _, _) = fs.open(&c, e.inode, libc::O_RDWR as u32, 0).unwrap();
    let h = h.unwrap();
    let mut r = SliceReader::new(b"HELLO");
    fs.write(&c, e.inode, h, &mut r, 5, 0, None, false, 0, 0).unwrap();
    fs.flush(&c, e.inode, h, 0).unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    // Same nodeid (backing flipped in place) and fresh lookup both see it.
    let mut w = VecWriter::default();
    let (h2, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    fs.read(&c, e.inode, h2.unwrap(), &mut w, 64, 0, None, 0).unwrap();
    fs.release(&c, e.inode, 0, h2.unwrap(), false, false, None).unwrap();
    let mut expect = b"HELLO".to_vec();
    expect.extend_from_slice(&HELLO_CONTENT[5..]);
    assert_eq!(w.0, expect);
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), expect);
    // The node is now overlay-backed, keyed by the entry's minted inode id
    // (Phase 14: the id is the identity, not the path).
    let node = fs.inode_table().get(e.inode).unwrap();
    assert_eq!(node.backing, Backing::Overlay);
    let entry = fs.working_tree().lookup(b"/hello.txt").unwrap();
    let id = agentvfs::read_inode_id(fs.object_store(), &entry)
        .unwrap()
        .expect("copy-up mints an inode id");
    assert_eq!(node.key, NodeKey::Overlay(id));
    // Generation bumped on the staged-write flush.
    assert!(node.generation > 1);
    fs.forget(&c, e.inode, 1);
    // Other base files are untouched.
    assert_eq!(read_file(&fs, "/etc/motd").unwrap(), MOTD_CONTENT);
}

#[test]
fn unlink_enoent_and_deleted_but_open() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/etc/issue").unwrap();
    let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h = h.unwrap();
    fs.unlink(&c, lp(&fs, "/etc").unwrap().inode, &cstr("issue")).unwrap();
    // Gone from the namespace: the armed cache answers a zero-inode miss.
    let miss = fs.lookup(&c, lp(&fs, "/etc").unwrap().inode, &cstr("issue")).unwrap();
    assert_eq!(miss.inode, 0);
    // ...but still readable through the open handle (deleted-but-open).
    let mut w = VecWriter::default();
    let n = fs.read(&c, e.inode, h, &mut w, 64, 0, None, 0).unwrap();
    assert_eq!(&w.0[..n], ISSUE_CONTENT);
    // getattr on the node still works (base node: image attrs).
    let (st, _) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(st.st_size, ISSUE_CONTENT.len() as i64);
    // Draining both counters evicts the node.
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
    assert!(fs.inode_table().get(e.inode).is_none());
}

#[test]
fn mkdir_rmdir_and_shadowed_emptiness() {
    let (_t, fs) = mount("main");
    let c = ctx();
    // /etc has base children: not empty.
    let etc = lp(&fs, "/etc").unwrap();
    let err = fs.rmdir(&c, ROOT_ID, &cstr("etc")).unwrap_err();
    assert_eq!(errno(&err), libc::ENOTEMPTY);
    // Tombstone every base child -> merged-empty -> rmdir succeeds.
    fs.unlink(&c, etc.inode, &cstr("issue")).unwrap();
    fs.unlink(&c, etc.inode, &cstr("motd")).unwrap();
    fs.unlink(&c, etc.inode, &cstr("hello-link")).unwrap();
    fs.rmdir(&c, ROOT_ID, &cstr("etc")).unwrap();
    let miss = fs.lookup(&c, ROOT_ID, &cstr("etc")).unwrap();
    assert_eq!(miss.inode, 0);
    assert_eq!(miss.entry_timeout, std::time::Duration::from_secs(1));
    assert!(!entry_names(&dir_entries(&fs, "/").unwrap()).contains(&b"etc".to_vec()));
    // mkdir over the tombstoned base dir: the new dir is OPAQUE — the image's
    // children must not reappear.
    let e = fs.mkdir(&c, ROOT_ID, &cstr("etc"), 0o755, 0).unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFDIR);
    assert_eq!(e.attr.st_mode & 0o777, 0o755);
    assert!(dir_entries(&fs, "/etc").unwrap().is_empty(), "opaque dir must not merge base children");
    // umask masking: 0o777 & !0o022 = 0o755.
    let e2 = fs.mkdir(&c, ROOT_ID, &cstr("newdir"), 0o777, 0o022).unwrap();
    assert_eq!(e2.attr.st_mode & 0o777, 0o755);
    fs.rmdir(&c, ROOT_ID, &cstr("newdir")).unwrap();
    // rmdir of a non-dir -> ENOTDIR; unlink of a dir -> EISDIR.
    let err = fs.rmdir(&c, ROOT_ID, &cstr("hello.txt")).unwrap_err();
    assert_eq!(errno(&err), libc::ENOTDIR);
    let err = fs.unlink(&c, ROOT_ID, &cstr("bin")).unwrap_err();
    assert_eq!(errno(&err), libc::EISDIR);
    fs.forget(&c, etc.inode, 1);
    fs.forget(&c, e.inode, 1);
    fs.forget(&c, e2.inode, 1);
}

#[test]
fn rename_files() {
    let (_t, fs) = mount("main");
    let c = ctx();
    // Base file rename (copy-up first, whiteout the source).
    fs.rename(&c, ROOT_ID, &cstr("hello.txt"), ROOT_ID, &cstr("greeting.txt"), 0)
        .unwrap();
    assert!(lp(&fs, "/hello.txt").is_err());
    assert_eq!(read_file(&fs, "/greeting.txt").unwrap(), HELLO_CONTENT);
    // Back again.
    fs.rename(&c, ROOT_ID, &cstr("greeting.txt"), ROOT_ID, &cstr("hello.txt"), 0)
        .unwrap();
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), HELLO_CONTENT);
    // Cross-directory rename into a base dir.
    fs.rename(&c, ROOT_ID, &cstr("hello.txt"), lp(&fs, "/etc").unwrap().inode, &cstr("h"), 0)
        .unwrap();
    assert_eq!(read_file(&fs, "/etc/h").unwrap(), HELLO_CONTENT);
    assert!(lp(&fs, "/hello.txt").is_err());
    // Overlay file rename.
    write_file(&fs, "/tmpf", b"data").unwrap();
    fs.rename(&c, ROOT_ID, &cstr("tmpf"), ROOT_ID, &cstr("tmpf2"), 0).unwrap();
    assert_eq!(read_file(&fs, "/tmpf2").unwrap(), b"data");
    // Rename over an existing file replaces it.
    write_file(&fs, "/victim", b"old").unwrap();
    fs.rename(&c, ROOT_ID, &cstr("tmpf2"), ROOT_ID, &cstr("victim"), 0).unwrap();
    assert_eq!(read_file(&fs, "/victim").unwrap(), b"data");
    // RENAME_NOREPLACE over an existing path -> EEXIST.
    write_file(&fs, "/n1", b"1").unwrap();
    write_file(&fs, "/n2", b"2").unwrap();
    let err = fs
        .rename(&c, ROOT_ID, &cstr("n1"), ROOT_ID, &cstr("n2"), libc::RENAME_NOREPLACE)
        .unwrap_err();
    assert_eq!(errno(&err), libc::EEXIST);
    // File over dir -> EISDIR.
    let err = fs
        .rename(&c, ROOT_ID, &cstr("n1"), ROOT_ID, &cstr("bin"), 0)
        .unwrap_err();
    assert_eq!(errno(&err), libc::EISDIR);
}

#[test]
fn rename_base_populated_dir_prefix_rule() {
    let (_t, fs) = mount("main");
    let c = ctx();
    // Shadow one base child before the rename (copy-up write).
    write_file(&fs, "/etc/issue", b"shadowed\n").unwrap();
    fs.rename(&c, ROOT_ID, &cstr("etc"), ROOT_ID, &cstr("etc2"), 0).unwrap();
    // The old name is gone: the armed cache answers a zero-inode miss.
    let miss = fs.lookup(&c, ROOT_ID, &cstr("etc")).unwrap();
    assert_eq!(miss.inode, 0);
    assert!(!entry_names(&dir_entries(&fs, "/").unwrap()).contains(&b"etc".to_vec()));
    // The WT shadow moved; the unshadowed base children stay reachable
    // through the base prefix.
    assert_eq!(read_file(&fs, "/etc2/issue").unwrap(), b"shadowed\n");
    assert_eq!(read_file(&fs, "/etc2/motd").unwrap(), MOTD_CONTENT);
    let link = lp(&fs, "/etc2/hello-link").unwrap();
    assert_eq!(fs.readlink(&c, link.inode).unwrap(), LINK_TARGET.as_bytes());
    fs.forget(&c, link.inode, 1);
    // readdir of the renamed dir merges the prefix.
    assert_eq!(
        entry_names(&dir_entries(&fs, "/etc2").unwrap()),
        vec![b"hello-link".to_vec(), b"issue".to_vec(), b"motd".to_vec()]
    );
    // Eviction safety: drop every node under /etc2 and re-resolve — the
    // base_prefix anchor in the attrs block must rebuild the resolution.
    // (forget(id, 0) is a no-op count-wise that still triggers the drain
    // check for the 0-ref nodes plain readdir allocated.)
    let ids: Vec<u64> = fs
        .inode_table()
        .snapshot_all()
        .iter()
        .filter(|n| n.id != ROOT_ID)
        .map(|n| n.id)
        .collect();
    for id in ids {
        let n = fs.inode_table().get(id).unwrap();
        fs.forget(&c, id, n.nlookup);
    }
    // Live nodes linger at zero refs (st_ino stability) — table hygiene is
    // now "every non-root counter drained" (the harness's own lookups leave
    // residual refs on the root), not "every node evicted".
    assert!(
        fs.inode_table()
            .snapshot_all()
            .iter()
            .all(|n| n.id == ROOT_ID || (n.nlookup == 0 && n.open_handles == 0)),
        "every non-root counter drained"
    );
    assert_eq!(read_file(&fs, "/etc2/motd").unwrap(), MOTD_CONTENT);
    assert_eq!(read_file(&fs, "/etc2/issue").unwrap(), b"shadowed\n");
    // Mutation under the renamed dir materializes at the NEW path.
    write_file(&fs, "/etc2/motd", b"motd v2\n").unwrap();
    assert_eq!(read_file(&fs, "/etc2/motd").unwrap(), b"motd v2\n");
    // ...and the whiteout at the old path still hides the image dir.
    assert!(lp(&fs, "/etc/motd").is_err());
    // Nested rename of the renamed dir keeps the original prefix.
    fs.rename(&c, ROOT_ID, &cstr("etc2"), ROOT_ID, &cstr("etc3"), 0).unwrap();
    assert_eq!(read_file(&fs, "/etc3/motd").unwrap(), b"motd v2\n");
    assert_eq!(read_file(&fs, "/etc3/issue").unwrap(), b"shadowed\n");
    assert!(lp(&fs, "/etc2").is_err());
}

#[test]
fn setattr_full_matrix() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/s.txt", b"abcdef").unwrap();
    let e = lp(&fs, "/s.txt").unwrap();
    // MODE
    let mut st = zeroed_stat();
    st.st_mode = libc::S_IFREG | 0o600;
    let (out, _) = fs.setattr(&c, e.inode, st, None, SetattrValid::MODE).unwrap();
    assert_eq!(out.st_mode & 0o777, 0o600);
    // UID/GID
    st = zeroed_stat();
    st.st_uid = 1000;
    st.st_gid = 1001;
    let (out, _) = fs
        .setattr(&c, e.inode, st, None, SetattrValid::UID | SetattrValid::GID)
        .unwrap();
    assert_eq!((out.st_uid, out.st_gid), (1000, 1001));
    // SIZE shrink, then zero-fill extension.
    st = zeroed_stat();
    st.st_size = 3;
    let (out, _) = fs.setattr(&c, e.inode, st, None, SetattrValid::SIZE).unwrap();
    assert_eq!(out.st_size, 3);
    assert_eq!(read_file(&fs, "/s.txt").unwrap(), b"abc");
    st = zeroed_stat();
    st.st_size = 6;
    fs.setattr(&c, e.inode, st, None, SetattrValid::SIZE).unwrap();
    assert_eq!(read_file(&fs, "/s.txt").unwrap(), b"abc\0\0\0");
    // MTIME explicit.
    st = zeroed_stat();
    st.st_mtime = 1_234_567_890;
    st.st_mtime_nsec = 42;
    let (out, _) = fs.setattr(&c, e.inode, st, None, SetattrValid::MTIME).unwrap();
    assert_eq!(out.st_mtime, 1_234_567_890);
    assert_eq!(out.st_mtime_nsec, 42);
    // MTIME_NOW.
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let (out, _) = fs.setattr(&c, e.inode, zeroed_stat(), None, SetattrValid::MTIME_NOW).unwrap();
    assert!(out.st_mtime >= before);
    fs.forget(&c, e.inode, 1);
    // setattr on a BASE file triggers copy-up.
    let b = lp(&fs, "/etc/motd").unwrap();
    let mut st = zeroed_stat();
    st.st_mode = libc::S_IFREG | 0o640;
    let (out, _) = fs.setattr(&c, b.inode, st, None, SetattrValid::MODE).unwrap();
    assert_eq!(out.st_mode & 0o777, 0o640);
    assert_eq!(read_file(&fs, "/etc/motd").unwrap(), MOTD_CONTENT);
    assert!(fs.working_tree().lookup(b"/etc/motd").is_some(), "copy-up materialized the WT entry");
    fs.forget(&c, b.inode, 1);
}

#[test]
fn xattr_roundtrip_and_reserved_keys() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();
    // Base fallthrough.
    match fs.getxattr(&c, e.inode, &cstr("user.agentvfs"), 0).unwrap() {
        GetxattrReply::Count(n) => assert_eq!(n, 6),
        _ => panic!("expected Count"),
    }
    match fs.getxattr(&c, e.inode, &cstr("user.agentvfs"), 64).unwrap() {
        GetxattrReply::Value(v) => assert_eq!(v, b"phase3"),
        _ => panic!("expected Value"),
    }
    match fs.listxattr(&c, e.inode, 1024).unwrap() {
        ListxattrReply::Names(buf) => {
            let names: Vec<&[u8]> = buf.split(|b| *b == 0).filter(|s| !s.is_empty()).collect();
            assert!(names.contains(&b"user.agentvfs".as_slice()), "got {names:?}");
        }
        _ => panic!("expected Names"),
    }
    // Write on a base node triggers copy-up; then round-trip.
    fs.setxattr(&c, e.inode, &cstr("user.new"), b"v1", 0).unwrap();
    assert!(fs.working_tree().lookup(b"/hello.txt").is_some());
    match fs.getxattr(&c, e.inode, &cstr("user.new"), 64).unwrap() {
        GetxattrReply::Value(v) => assert_eq!(v, b"v1"),
        _ => panic!("expected Value"),
    }
    // The copied-up node kept the base xattr.
    match fs.getxattr(&c, e.inode, &cstr("user.agentvfs"), 64).unwrap() {
        GetxattrReply::Value(v) => assert_eq!(v, b"phase3"),
        _ => panic!("expected Value"),
    }
    // XATTR_CREATE / XATTR_REPLACE semantics.
    let err = fs
        .setxattr(&c, e.inode, &cstr("user.new"), b"x", libc::XATTR_CREATE as u32)
        .unwrap_err();
    assert_eq!(errno(&err), libc::EEXIST);
    let err = fs
        .setxattr(&c, e.inode, &cstr("user.missing"), b"x", libc::XATTR_REPLACE as u32)
        .unwrap_err();
    assert_eq!(errno(&err), libc::ENODATA);
    fs.setxattr(&c, e.inode, &cstr("user.new"), b"v2", libc::XATTR_REPLACE as u32)
        .unwrap();
    match fs.getxattr(&c, e.inode, &cstr("user.new"), 64).unwrap() {
        GetxattrReply::Value(v) => assert_eq!(v, b"v2"),
        _ => panic!("expected Value"),
    }
    fs.removexattr(&c, e.inode, &cstr("user.new")).unwrap();
    let err = fs.getxattr(&c, e.inode, &cstr("user.new"), 64).err().expect("ENODATA");
    assert_eq!(errno(&err), libc::ENODATA);
    let err = fs.removexattr(&c, e.inode, &cstr("user.new")).unwrap_err();
    assert_eq!(errno(&err), libc::ENODATA);
    // Reserved keys are invisible and untouchable from the guest side.
    let err = fs.getxattr(&c, e.inode, &cstr("agentvfs.mtime"), 64).err().expect("ENODATA");
    assert_eq!(errno(&err), libc::ENODATA);
    let err = fs
        .setxattr(&c, e.inode, &cstr("agentvfs.mtime"), b"x", 0)
        .unwrap_err();
    assert_eq!(errno(&err), libc::EPERM);
    match fs.listxattr(&c, e.inode, 4096).unwrap() {
        ListxattrReply::Names(buf) => {
            assert!(!buf.windows(9).any(|w| w == b"agentvfs."), "reserved keys leaked: {buf:?}");
        }
        _ => panic!("expected Names"),
    }
    fs.forget(&c, e.inode, 1);
}

#[test]
fn killpriv_clears_suid_sgid_and_capability() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let (e, h, _, _) = fs
        .create(
            &c,
            ROOT_ID,
            &cstr("priv"),
            CreateIn {
                flags: 0,
                mode: 0o6777,
                umask: 0,
                fuse_flags: 0,
            },
        )
        .unwrap();
    let h = h.unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    let (st, _) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(st.st_mode & 0o7777, 0o6777);
    fs.setxattr(&c, e.inode, &cstr("security.capability"), b"\x01\x02", 0).unwrap();
    // Any write clears the suid/sgid bits and the capability xattr.
    let (h, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let h = h.unwrap();
    let mut r = SliceReader::new(b"x");
    fs.write(&c, e.inode, h, &mut r, 1, 0, None, false, 0, 0).unwrap();
    fs.flush(&c, e.inode, h, 0).unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    let (st, _) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(st.st_mode & 0o6000, 0, "suid/sgid cleared on write");
    let err = fs
        .getxattr(&c, e.inode, &cstr("security.capability"), 64)
        .err()
        .expect("ENODATA");
    assert_eq!(errno(&err), libc::ENODATA);
    // Owner change also clears.
    let mut st = zeroed_stat();
    st.st_mode = libc::S_IFREG | 0o4755;
    fs.setattr(&c, e.inode, st, None, SetattrValid::MODE).unwrap();
    st = zeroed_stat();
    st.st_uid = 1000;
    let (out, _) = fs.setattr(&c, e.inode, st, None, SetattrValid::UID).unwrap();
    assert_eq!(out.st_mode & 0o6000, 0, "suid/sgid cleared on chown");
    fs.forget(&c, e.inode, 1);
}

#[test]
fn link_group_semantics() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/a", b"shared").unwrap();
    let a = lp(&fs, "/a").unwrap();
    // link() replies with the SAME nodeid (group aliasing).
    let e = fs.link(&c, a.inode, ROOT_ID, &cstr("b")).unwrap();
    assert_eq!(e.inode, a.inode);
    let (st_a, _) = fs.getattr(&c, a.inode, None).unwrap();
    assert_eq!(st_a.st_nlink, 2);
    // Write through one name is visible through the other.
    write_file(&fs, "/b", b"v2").unwrap();
    assert_eq!(read_file(&fs, "/a").unwrap(), b"v2");
    assert_eq!(read_file(&fs, "/b").unwrap(), b"v2");
    // Unlink one member: the group count decrements, content survives.
    fs.unlink(&c, ROOT_ID, &cstr("a")).unwrap();
    let (st_b, _) = fs.getattr(&c, a.inode, None).unwrap();
    assert_eq!(st_b.st_nlink, 1);
    assert_eq!(read_file(&fs, "/b").unwrap(), b"v2");
    fs.forget(&c, a.inode, 2);
    // link() of a base file copies up first (group NOT inherited).
    let h1 = lp(&fs, "/bin/tool").unwrap();
    let h2 = fs.link(&c, h1.inode, ROOT_ID, &cstr("tool2")).unwrap();
    assert_eq!(h2.inode, h1.inode, "copied-up node re-keyed to the group");
    let (st, _) = fs.getattr(&c, h1.inode, None).unwrap();
    assert_eq!(st.st_nlink, 2);
    write_file(&fs, "/tool2", b"tool v2").unwrap();
    assert_eq!(read_file(&fs, "/bin/tool").unwrap(), b"tool v2");
    // The image alias diverged at copy-up (documented narrowing): tool-link
    // still reads base content.
    assert_eq!(read_file(&fs, "/bin/tool-link").unwrap(), TOOL_CONTENT);
    fs.unlink(&c, ROOT_ID, &cstr("tool2")).unwrap();
    let (st, _) = fs.getattr(&c, h1.inode, None).unwrap();
    assert_eq!(st.st_nlink, 1);
    fs.forget(&c, h1.inode, 2);
    // link() of a directory is EPERM.
    let bin = lp(&fs, "/bin").unwrap();
    let err = fs.link(&c, bin.inode, ROOT_ID, &cstr("bindir2")).unwrap_err();
    assert_eq!(errno(&err), libc::EPERM);
    fs.forget(&c, bin.inode, 1);
}

#[test]
fn open_trunc_is_atomic() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/t.txt", b"abcdef").unwrap();
    let e = lp(&fs, "/t.txt").unwrap();
    let (h, _, _) = fs
        .open(&c, e.inode, (libc::O_WRONLY | libc::O_TRUNC) as u32, 0)
        .unwrap();
    let h = h.unwrap();
    // The truncation is visible at open time (ATOMIC_O_TRUNC).
    let (st, _) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(st.st_size, 0);
    let mut r = SliceReader::new(b"z");
    fs.write(&c, e.inode, h, &mut r, 1, 0, None, false, 0, 0).unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    assert_eq!(read_file(&fs, "/t.txt").unwrap(), b"z");
    fs.forget(&c, e.inode, 1);
}

#[test]
fn staged_commit_keeps_guest_owned_mtime() {
    // gate14 stash/pop regression (release-nydusd race, mtime mechanism):
    // the guest's file_update_time writeback SETATTRs the mtime between a
    // write and its flush; a staged commit must keep that guest value — a
    // daemon re-stamp reads as a phantom modification after a TTL-expired
    // revalidation (and after a snapshot/restore the guest clock lags the
    // host, so the skew is seconds, not nanoseconds).
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/m.txt", b"one").unwrap();
    let e = lp(&fs, "/m.txt").unwrap();
    // The guest push: an explicit mtime set (utimens / writeback).
    let mut st = zeroed_stat();
    st.st_mtime = 1_234_567_890;
    st.st_mtime_nsec = 42;
    fs.setattr(&c, e.inode, st, None, SetattrValid::MTIME).unwrap();
    // A staged write + flush after the push must keep the guest's mtime.
    let (h, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let h = h.unwrap();
    let mut r = SliceReader::new(b"two!");
    fs.write(&c, e.inode, h, &mut r, 4, 0, None, false, 0, 0).unwrap();
    fs.flush(&c, e.inode, h, 0).unwrap();
    let (st2, _) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(
        (st2.st_mtime, st2.st_mtime_nsec),
        (1_234_567_890, 42),
        "staged commit re-stamped a guest-owned mtime"
    );
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    // Control: a staged write with no guest push still advances the mtime.
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 5;
    write_file(&fs, "/n.txt", b"abc").unwrap();
    let e2 = lp(&fs, "/n.txt").unwrap();
    let (st3, _) = fs.getattr(&c, e2.inode, None).unwrap();
    assert!(st3.st_mtime >= before, "unpushed write must stamp mtime");
    fs.forget(&c, e.inode, 1);
    fs.forget(&c, e2.inode, 1);
}

#[test]
fn mknod_special_files() {
    let (_t, fs) = mount("main");
    let c = ctx();
    // fifo
    let e = fs.mknod(&c, ROOT_ID, &cstr("pipe"), libc::S_IFIFO | 0o644, 0, 0).unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFIFO);
    // char device with rdev
    let rdev = (1u32 << 8) | 3; // makedev(1,3) in the low encoding
    let e = fs
        .mknod(&c, ROOT_ID, &cstr("null0"), libc::S_IFCHR | 0o666, rdev, 0)
        .unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFCHR);
    assert_eq!(e.attr.st_rdev as u32, rdev);
    // regular via mknod
    let e = fs.mknod(&c, ROOT_ID, &cstr("reg"), libc::S_IFREG | 0o600, 0, 0).unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFREG);
    assert_eq!(read_file(&fs, "/reg").unwrap(), b"");
    // base fifo is visible with the right type
    let f = lp(&fs, "/dev/fifo0").unwrap();
    assert_eq!(f.attr.st_mode & libc::S_IFMT, libc::S_IFIFO);
    // opening a special file is ENXIO
    let err = fs.open(&c, f.inode, libc::O_RDONLY as u32, 0).unwrap_err();
    assert_eq!(errno(&err), libc::ENXIO);
    fs.forget(&c, f.inode, 1);
}

#[test]
fn symlink_create_and_readlink() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let e = fs.symlink(&c, &cstr("hello.txt"), ROOT_ID, &cstr("rel-link")).unwrap();
    assert_eq!(e.attr.st_mode & libc::S_IFMT, libc::S_IFLNK);
    assert_eq!(e.attr.st_size, "hello.txt".len() as i64);
    assert_eq!(fs.readlink(&c, e.inode).unwrap(), b"hello.txt");
    let err = fs.symlink(&c, &cstr("x"), ROOT_ID, &cstr("rel-link")).unwrap_err();
    assert_eq!(errno(&err), libc::EEXIST);
    fs.forget(&c, e.inode, 1);
}

#[test]
fn statfs_and_init_options() {
    // The full-word assert reads the env-derived defaults (AGENTVFS_NOTIFY
    // et al.) at mount — serialize against the env-mutating tests' windows
    // (NOTIFY_ENV_LOCK) so a concurrent `=0` pin can't race this mount.
    let _env_guard = NOTIFY_ENV_LOCK.lock().unwrap();
    let (_t, fs) = mount("main");
    let opts = fs.init(fuse_backend_rs::abi::fuse_abi::FsOptions::all()).unwrap();
    use fuse_backend_rs::abi::fuse_abi::FsOptions;
    // p73 B1: the default-on compound advertise rides INIT_EXT (flags2 bit
    // 40); the p120 phase-2 flip (2026-10-18) adds the default-on notify
    // advertise (bit 41) to the same word; p126 adds the default-on lazy
    // advertise (bit 42) — inert against every pre-p126 guest kernel.
    let want = FsOptions::ASYNC_READ
        | FsOptions::PARALLEL_DIROPS
        | FsOptions::BIG_WRITES
        | FsOptions::ATOMIC_O_TRUNC
        | FsOptions::HANDLE_KILLPRIV
        | FsOptions::CACHE_SYMLINKS
        | FsOptions::INIT_EXT
        | FsOptions::AGENTVFS_COMPOUND_RO
        | FsOptions::AGENTVFS_NOTIFY
        | FsOptions::AGENTVFS_NOTIFY_LAZY;
    assert_eq!(opts, want);
    assert!(!opts.contains(FsOptions::WRITEBACK_CACHE));
    let st = fs.statfs(&ctx(), ROOT_ID).unwrap();
    assert_eq!(st.f_namemax, 255);
    assert!(st.f_blocks > 0);
}

/// p126: the lazy advertise rides the notify arm and opts out through
/// `AGENTVFS_NOTIFY_LAZY=0` at mount (the env-read pin; the eager fallback
/// for A/Bs).
#[test]
fn init_options_notify_lazy_optout() {
    use fuse_backend_rs::abi::fuse_abi::FsOptions;

    // Default: the bit rides along with the notify advertise. The mount
    // reads the env-derived defaults — serialize against the env-mutating
    // tests (NOTIFY_ENV_LOCK) so a concurrent AGENTVFS_NOTIFY=0 window
    // can't strip the bit here (caught red once, pre-lock).
    let _env_guard = NOTIFY_ENV_LOCK.lock().unwrap();
    let (_t, fs) = mount("main");
    let opts = fs.init(FsOptions::all()).unwrap();
    assert!(opts.contains(FsOptions::AGENTVFS_NOTIFY_LAZY));

    // The notify arm gates it: no notify bit, no lazy bit.
    let (_t1, mut fs1) = mount("main");
    fs1.set_notify_for_test(false);
    let opts1 = fs1.init(FsOptions::all()).unwrap();
    assert!(!opts1.contains(FsOptions::AGENTVFS_NOTIFY));
    assert!(!opts1.contains(FsOptions::AGENTVFS_NOTIFY_LAZY));

    // The knob alone declines it (notify still armed).
    let (_t2, mut fs2) = mount("main");
    fs2.set_notify_lazy_for_test(false);
    let opts2 = fs2.init(FsOptions::all()).unwrap();
    assert!(opts2.contains(FsOptions::AGENTVFS_NOTIFY));
    assert!(!opts2.contains(FsOptions::AGENTVFS_NOTIFY_LAZY));
}

/// p73 B1: the `=0` opt-out drops the compound advertise. (The p120
/// phase-2 flip added the default-on notify advertise, which also needs
/// INIT_EXT — pin it off too so this test isolates the compound bit.)
#[test]
fn init_options_compound_optout() {
    let (_t, mut fs) = mount("main");
    fs.set_compound_ro_for_test(false);
    fs.set_notify_for_test(false);
    let opts = fs
        .init(fuse_backend_rs::abi::fuse_abi::FsOptions::all())
        .unwrap();
    use fuse_backend_rs::abi::fuse_abi::FsOptions;
    assert!(!opts.contains(FsOptions::AGENTVFS_COMPOUND_RO));
    assert!(!opts.contains(FsOptions::INIT_EXT));
}

#[test]
fn remount_reads_committed_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let cache = tmp.path().join("cache");
    let fs = mount_at(&store, &cache, "main");
    write_file(&fs, "/committed.txt", b"v1").unwrap();
    // Commit: serialize the tree, write objects, advance the ref.
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(fs.working_tree(), fs.object_store(), &mut written, None)
        .expect("serialize");
    fs.object_store().write_ref("main", &root).expect("write_ref");
    drop(fs);
    // Remount: the branch head rebuilds the base map.
    let fs2 = mount_at(&store, tmp.path().join("cache2").as_path(), "main");
    assert_eq!(read_file(&fs2, "/committed.txt").unwrap(), b"v1");
    // Delta over the committed base map.
    write_file(&fs2, "/committed.txt", b"v2").unwrap();
    assert_eq!(read_file(&fs2, "/committed.txt").unwrap(), b"v2");
    // Missing branch = empty tree over the RAFS base. fs2 drops first: one
    // live writer per store.
    drop(fs2);
    let fs3 = mount_at(&store, tmp.path().join("cache3").as_path(), "no-such-branch");
    assert!(lp(&fs3, "/committed.txt").is_err());
    assert_eq!(read_file(&fs3, "/hello.txt").unwrap(), HELLO_CONTENT);
}

// ---------------------------------------------------------------------------
// forget-stress: random lookup/forget/readdirplus sequences
// ---------------------------------------------------------------------------

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
struct Mirror {
    nlookup: u64,
    open: u32,
}

/// A lookup walk that mirrors every ref it takes/drops (lp() hides its
/// intermediate bookkeeping, which the stress test must account for).
fn stress_lookup(
    fs: &AgentVfs,
    mirror: &mut HashMap<u64, Mirror>,
    dead: &BTreeSet<u64>,
    seen: &mut BTreeSet<u64>,
    path: &str,
) -> Option<u64> {
    let c = ctx();
    let comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() {
        let e = fs.lookup(&c, ROOT_ID, &cstr(".")).ok()?;
        assert!(!dead.contains(&e.inode), "nodeid {} reused", e.inode);
        mirror.entry(e.inode).or_default().nlookup += 1;
        seen.insert(e.inode);
        return Some(e.inode);
    }
    let mut ino = ROOT_ID;
    for comp in comps {
        let e = fs.lookup(&c, ino, &cstr(comp)).ok()?;
        assert!(!dead.contains(&e.inode), "nodeid {} reused", e.inode);
        mirror.entry(e.inode).or_default().nlookup += 1;
        seen.insert(e.inode);
        if ino != ROOT_ID {
            fs.forget(&c, ino, 1);
            let m = mirror.get_mut(&ino).expect("mirrored node");
            m.nlookup = m.nlookup.saturating_sub(1);
        }
        ino = e.inode;
    }
    Some(ino)
}

#[test]
fn forget_stress_never_underflows_never_reuses_and_keeps_live_nodes() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/s0", b"0").unwrap();
    write_file(&fs, "/s1", b"1").unwrap();
    let dirs = ["/", "/etc", "/bin", "/dev"];
    let files = [
        "/hello.txt",
        "/etc/issue",
        "/etc/motd",
        "/bin/tool",
        "/bin/tool-link",
        "/s0",
        "/s1",
    ];

    let mut mirror: HashMap<u64, Mirror> = HashMap::new();
    // Stays empty under the live-node-lingers rule (nothing here deletes);
    // kept so stress_lookup's no-reuse guard still has a set to check.
    let dead: BTreeSet<u64> = BTreeSet::new();
    let mut seen: BTreeSet<u64> = BTreeSet::new();
    mirror.insert(
        ROOT_ID,
        Mirror {
            nlookup: 1,
            open: 0,
        },
    );
    seen.insert(ROOT_ID);
    let mut handles: Vec<(u64, u64)> = Vec::new(); // (handle, nodeid)
    let initial_alloc = fs.inode_table().allocated_count();
    let first_new = fs.inode_table().next_id();

    let mut rng = XorShift(0x5eed_5eed_5eed_5eed);
    for step in 0..6000u64 {
        match rng.next() % 10 {
            // lookup, sometimes followed by an immediate forget
            0..=3 => {
                let pool: Vec<&str> = dirs.iter().chain(files.iter()).copied().collect();
                let p = pool[(rng.next() as usize) % pool.len()];
                if let Some(ino) = stress_lookup(&fs, &mut mirror, &dead, &mut seen, p) {
                    if ino != ROOT_ID && rng.next().is_multiple_of(2) {
                        let n = 1 + rng.next() % 3;
                        fs.forget(&c, ino, n);
                        let m = mirror.get_mut(&ino).unwrap();
                        m.nlookup = m.nlookup.saturating_sub(n);
                    }
                }
            }
            // batch_forget over a random subset (root excepted)
            4 => {
                let ids: Vec<u64> = mirror.keys().filter(|id| **id != ROOT_ID).copied().collect();
                if ids.is_empty() {
                    continue;
                }
                let take = 1 + (rng.next() as usize) % ids.len().min(4);
                let mut reqs = Vec::new();
                for id in ids.iter().take(take) {
                    let n = rng.next() % 3;
                    if n > 0 {
                        reqs.push((*id, n));
                        let m = mirror.get_mut(id).unwrap();
                        m.nlookup = m.nlookup.saturating_sub(n);
                    }
                }
                fs.batch_forget(&c, reqs);
            }
            // readdirplus (plus refs taken, releasedir drops the dir handle)
            5 => {
                let d = dirs[(rng.next() as usize) % dirs.len()];
                if let Some(dino) = stress_lookup(&fs, &mut mirror, &dead, &mut seen, d) {
                    let (h, _) = fs.opendir(&c, dino, 0).unwrap();
                    let h = h.unwrap();
                    mirror.get_mut(&dino).unwrap().open += 1;
                    let mut plus = Vec::new();
                    fs.readdirplus(&c, dino, h, 0, 0, &mut |_d, e| {
                        plus.push(e);
                        Ok(1)
                    })
                    .unwrap();
                    for e in plus {
                        assert!(!dead.contains(&e.inode), "nodeid {} reused", e.inode);
                        mirror.entry(e.inode).or_default().nlookup += 1;
                        seen.insert(e.inode);
                    }
                    fs.releasedir(&c, dino, 0, h).unwrap();
                    mirror.get_mut(&dino).unwrap().open -= 1;
                }
            }
            // open a file (the handle keeps the node alive as a zombie)
            6 => {
                let f = files[(rng.next() as usize) % files.len()];
                if let Some(ino) = stress_lookup(&fs, &mut mirror, &dead, &mut seen, f) {
                    let (h, _, _) = fs.open(&c, ino, libc::O_RDONLY as u32, 0).unwrap();
                    handles.push((h.unwrap(), ino));
                    mirror.get_mut(&ino).unwrap().open += 1;
                }
            }
            // release a random open handle
            7 => {
                if !handles.is_empty() {
                    let i = (rng.next() as usize) % handles.len();
                    let (h, ino) = handles.swap_remove(i);
                    fs.release(&c, ino, 0, h, false, false, None).unwrap();
                    mirror.get_mut(&ino).unwrap().open -= 1;
                }
            }
            // read through a random open handle
            8 => {
                if !handles.is_empty() {
                    let i = (rng.next() as usize) % handles.len();
                    let (h, ino) = handles[i];
                    let mut w = VecWriter::default();
                    fs.read(&c, ino, h, &mut w, 64, 0, None, 0).unwrap();
                }
            }
            // single forget with a saturating random count (root excepted)
            _ => {
                let ids: Vec<u64> = mirror.keys().filter(|id| **id != ROOT_ID).copied().collect();
                if ids.is_empty() {
                    continue;
                }
                let id = ids[(rng.next() as usize) % ids.len()];
                let n = 1 + rng.next() % 4;
                fs.forget(&c, id, n);
                let m = mirror.get_mut(&id).unwrap();
                m.nlookup = m.nlookup.saturating_sub(n);
            }
        }

        // Invariants after every op: the table mirrors our ref accounting,
        // and every live node LINGERS at zero refs — only deleted nodes
        // evict on drain (st_ino stability), and this mix never deletes.
        for n in fs.inode_table().snapshot_all() {
            let m = mirror.get(&n.id).copied().unwrap_or_default();
            assert_eq!(
                (n.nlookup, n.open_handles),
                (m.nlookup, m.open),
                "step {step}: nodeid {} mirror mismatch",
                n.id
            );
        }
        for (id, m) in mirror.iter() {
            assert!(
                fs.inode_table().get(*id).is_some(),
                "step {step}: live nodeid {id} evicted (nlookup={}, open={})",
                m.nlookup,
                m.open
            );
        }
    }

    // Drain everything: release all handles, forget every remaining ref.
    // Every node in this test is live, so nothing evicts — the table holds
    // exactly the mirrored set, all at zero refs.
    for (h, ino) in handles.drain(..) {
        fs.release(&c, ino, 0, h, false, false, None).unwrap();
        mirror.get_mut(&ino).unwrap().open -= 1;
    }
    let reqs: Vec<(u64, u64)> = mirror.iter().map(|(id, m)| (*id, m.nlookup)).collect();
    fs.batch_forget(&c, reqs);
    assert_eq!(
        fs.inode_table().len(),
        mirror.len(),
        "live nodes linger at zero refs after full forget"
    );
    for n in fs.inode_table().snapshot_all() {
        assert_eq!((n.nlookup, n.open_handles), (0, 0));
    }
    // No nodeid was ever reused: every post-baseline allocation was handed
    // out exactly once. Nodeids are monotonic, so the new ids observed are
    // exactly those >= first_new. (The baseline is taken after the setup
    // files are created; their nodes linger under the live-node rule and
    // re-appear in `seen`, so the audit filters them out by id.)
    let new_seen = seen.iter().filter(|id| **id >= first_new).count() as u64;
    assert_eq!(
        fs.inode_table().allocated_count() - initial_alloc,
        new_seen,
        "allocated nodeids == distinct new nodeids observed (no reuse)"
    );
}

// ---------------------------------------------------------------------------
// Model proptest: random op sequences against an in-memory model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum M {
    File(Vec<u8>),
    Dir,
    Link(Vec<u8>),
    /// Special files (fifo): presence-only for set-equality.
    Other,
}

fn base_model() -> BTreeMap<String, M> {
    let mut m = BTreeMap::new();
    m.insert("/".to_string(), M::Dir);
    m.insert("/hello.txt".to_string(), M::File(HELLO_CONTENT.to_vec()));
    m.insert("/etc".to_string(), M::Dir);
    m.insert("/etc/issue".to_string(), M::File(ISSUE_CONTENT.to_vec()));
    m.insert("/etc/motd".to_string(), M::File(MOTD_CONTENT.to_vec()));
    m.insert(
        "/etc/hello-link".to_string(),
        M::Link(LINK_TARGET.as_bytes().to_vec()),
    );
    m.insert("/bin".to_string(), M::Dir);
    m.insert("/bin/tool".to_string(), M::File(TOOL_CONTENT.to_vec()));
    m.insert("/bin/tool-link".to_string(), M::File(TOOL_CONTENT.to_vec()));
    m.insert("/dev".to_string(), M::Dir);
    m.insert("/dev/fifo0".to_string(), M::Other);
    m
}

#[derive(Clone, Debug)]
enum Op {
    CreateFile(u8, Vec<u8>),
    Write(u8, u8, Vec<u8>),
    Unlink(u8),
    Mkdir(u8),
    Rmdir(u8),
    Rename(u8, u8),
    Symlink(u8),
    MknodFifo(u8),
}

fn op_strategy() -> impl proptest::strategy::Strategy<Value = Op> {
    use proptest::prelude::*;
    prop_oneof![
        3 => (any::<u8>(), prop::collection::vec(any::<u8>(), 1..24usize))
            .prop_map(|(a, b)| Op::CreateFile(a, b)),
        4 => (any::<u8>(), any::<u8>(), prop::collection::vec(any::<u8>(), 1..16usize))
            .prop_map(|(a, b, c)| Op::Write(a, b, c)),
        2 => any::<u8>().prop_map(Op::Unlink),
        1 => any::<u8>().prop_map(Op::Mkdir),
        1 => any::<u8>().prop_map(Op::Rmdir),
        2 => (any::<u8>(), any::<u8>()).prop_map(|(a, b)| Op::Rename(a, b)),
        1 => any::<u8>().prop_map(Op::Symlink),
        1 => any::<u8>().prop_map(Op::MknodFifo),
    ]
}

fn model_children(model: &BTreeMap<String, M>, dir: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in model.keys() {
        if p == dir {
            continue;
        }
        let (parent, name) = split_parent(p);
        if parent == dir && !name.is_empty() {
            out.insert(name.to_string());
        }
    }
    out
}

fn model_dirs(model: &BTreeMap<String, M>) -> Vec<String> {
    model
        .iter()
        .filter(|(_, v)| **v == M::Dir)
        .map(|(k, _)| k.clone())
        .collect()
}

fn model_files(model: &BTreeMap<String, M>) -> Vec<String> {
    model
        .iter()
        .filter(|(_, v)| matches!(v, M::File(_) | M::Link(_) | M::Other))
        .map(|(k, _)| k.clone())
        .collect()
}

const NAMES: &[&str] = &["a", "b", "c", "d", "e", "f"];

fn write_at(fs: &AgentVfs, path: &str, off: u64, data: &[u8]) {
    let c = ctx();
    let e = lp(fs, path).expect("write_at lookup");
    let (h, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let h = h.unwrap();
    let mut r = SliceReader::new(data);
    fs.write(&c, e.inode, h, &mut r, data.len() as u32, off, None, false, 0, 0)
        .unwrap();
    fs.flush(&c, e.inode, h, 0).unwrap();
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
}

/// Phase 39: like `write_at` but opens BY INODE — the unit-scale model of
/// the guest's cached-dentry open (a live dentry within entry_timeout
/// issues NO LOOKUP, and a LOOKUP is the shrink window's revalidation
/// evidence: `write_at`'s own lookup would close the window under test).
fn write_at_ino(fs: &AgentVfs, ino: u64, off: u64, data: &[u8]) {
    let c = ctx();
    let (h, _, _) = fs.open(&c, ino, libc::O_WRONLY as u32, 0).unwrap();
    let h = h.unwrap();
    let mut r = SliceReader::new(data);
    fs.write(&c, ino, h, &mut r, data.len() as u32, off, None, false, 0, 0)
        .unwrap();
    fs.flush(&c, ino, h, 0).unwrap();
    fs.release(&c, ino, 0, h, false, false, None).unwrap();
    fs.forget(&c, ino, 1);
}

fn verify_model(
    fs: &AgentVfs,
    model: &BTreeMap<String, M>,
    gone: &BTreeSet<String>,
    hist: &[String],
) {
    let c = ctx();
    // readdir set-equality over the merged view for every dir in the model.
    for d in model_dirs(model) {
        let entries = dir_entries(fs, &d).unwrap_or_else(|e| panic!("readdir {d}: {e}"));
        let got: BTreeSet<String> = entries
            .iter()
            .map(|(n, _, _)| String::from_utf8_lossy(n).into_owned())
            .collect();
        let want = model_children(model, &d);
        assert_eq!(got, want, "readdir {d}\nops so far:\n  {}", hist.join("\n  "));
    }
    // content = last write; symlink targets survive.
    for (p, v) in model {
        match v {
            M::File(content) => {
                assert_eq!(
                    read_file(fs, p).unwrap_or_else(|e| panic!("read {p}: {e}\nops so far:\n  {}", hist.join("\n  "))),
                    *content,
                    "content of {p}\nops so far:\n  {}",
                    hist.join("\n  ")
                );
            }
            M::Link(target) => {
                let e = lp(fs, p).unwrap_or_else(|e| panic!("lookup {p}: {e}"));
                assert_eq!(fs.readlink(&c, e.inode).unwrap(), *target, "target of {p}");
                fs.forget(&c, e.inode, 1);
            }
            _ => {}
        }
    }
    // lookup-after-remove: every gone path is ENOENT (lp renders the
    // armed cache's zero-inode negatives as ENOENT — the guest's walk
    // stops there too).
    for p in gone {
        let e = lp(fs, p).unwrap_err();
        // Unresolvable is what matters: ENOENT for a missing name, ENOTDIR
        // when a surviving symlink sits mid-path (the trait-level walk does
        // not follow links; the kernel would resolve it to ENOENT).
        assert!(
            matches!(errno(&e), libc::ENOENT | libc::ENOTDIR | libc::ELOOP),
            "gone path {p} still resolves (errno {})\nops so far:\n  {}",
            errno(&e),
            hist.join("\n  ")
        );
    }
}

fn model_run(ops: Vec<Op>) {
    let (_t, fs) = mount("main");
    let c = ctx();
    let mut model = base_model();
    let mut gone: BTreeSet<String> = BTreeSet::new();
    let mut hist: Vec<String> = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        match op {
            Op::CreateFile(d, bytes) => {
                let dirs = model_dirs(&model);
                let parent = &dirs[(*d as usize) % dirs.len()];
                let name = NAMES[(*d as usize >> 3) % NAMES.len()];
                let path = format!("{parent}/{name}").replace("//", "/");
                if model.contains_key(&path) {
                    continue;
                }
                write_file(&fs, &path, bytes).unwrap();
                hist.push(format!("#{i} CreateFile({path})"));
                model.insert(path.clone(), M::File(bytes.clone()));
                gone.remove(&path);
            }
            Op::Write(f, off, bytes) => {
                let files = model_files(&model);
                if files.is_empty() {
                    continue;
                }
                let path = &files[(*f as usize) % files.len()];
                let M::File(content) = model[path].clone() else {
                    continue;
                };
                let at = (*off as usize) % (content.len() + 8);
                hist.push(format!("#{i} Write({path} @{at})"));
                write_at(&fs, path, at as u64, bytes);
                let mut c = content;
                if at + bytes.len() > c.len() {
                    c.resize(at + bytes.len(), 0);
                }
                c[at..at + bytes.len()].copy_from_slice(bytes);
                model.insert(path.clone(), M::File(c));
            }
            Op::Unlink(f) => {
                let files = model_files(&model);
                if files.is_empty() {
                    continue;
                }
                let path = files[(*f as usize) % files.len()].clone();
                let (parent, name) = split_parent(&path);
                let pino = lp(&fs, &parent).unwrap().inode;
                fs.unlink(&c, pino, &cstr(name)).unwrap();
                fs.forget(&c, pino, 1);
                hist.push(format!("#{i} Unlink({path})"));
                model.remove(&path);
                gone.insert(path);
            }
            Op::Mkdir(d) => {
                let dirs = model_dirs(&model);
                let parent = &dirs[(*d as usize) % dirs.len()];
                let name = NAMES[(*d as usize >> 3) % NAMES.len()];
                let path = format!("{parent}/{name}").replace("//", "/");
                if model.contains_key(&path) {
                    continue;
                }
                let pino = lp(&fs, parent).unwrap().inode;
                fs.mkdir(&c, pino, &cstr(name), 0o755, 0).unwrap();
                fs.forget(&c, pino, 1);
                hist.push(format!("#{i} Mkdir({path})"));
                model.insert(path.clone(), M::Dir);
                gone.remove(&path);
            }
            Op::Rmdir(d) => {
                let dirs = model_dirs(&model);
                let path = dirs[(*d as usize) % dirs.len()].clone();
                if path == "/" {
                    continue;
                }
                let (parent, name) = split_parent(&path);
                let pino = lp(&fs, &parent).unwrap().inode;
                if model_children(&model, &path).is_empty() {
                    fs.rmdir(&c, pino, &cstr(name)).unwrap();
                    hist.push(format!("#{i} Rmdir({path})"));
                    model.remove(&path);
                    gone.insert(path);
                } else {
                    let err = fs.rmdir(&c, pino, &cstr(name)).unwrap_err();
                    assert_eq!(errno(&err), libc::ENOTEMPTY);
                }
                fs.forget(&c, pino, 1);
            }
            Op::Rename(a, b) => {
                let froms: Vec<String> = model
                    .keys()
                    .filter(|p| p.as_str() != "/")
                    .cloned()
                    .collect();
                let from = froms[(*a as usize) % froms.len()].clone();
                let dirs = model_dirs(&model);
                let parent = dirs[(*b as usize) % dirs.len()].clone();
                let name = NAMES[(*b as usize >> 3) % NAMES.len()];
                let to = format!("{parent}/{name}").replace("//", "/");
                if from == to
                    || model.contains_key(&to)
                    || to.starts_with(&format!("{from}/"))
                    || parent.starts_with(&format!("{from}/"))
                {
                    continue;
                }
                let (fp, fname) = split_parent(&from);
                let fpino = lp(&fs, &fp).unwrap().inode;
                let tpino = lp(&fs, &parent).unwrap().inode;
                fs.rename(&c, fpino, &cstr(fname), tpino, &cstr(name), 0)
                    .unwrap_or_else(|e| panic!("rename {from} -> {to}: {e}"));
                hist.push(format!("#{i} Rename({from} -> {to})"));
                fs.forget(&c, fpino, 1);
                fs.forget(&c, tpino, 1);
                // Move the subtree (dir rename exercises the base-prefix rule).
                let moves: Vec<(String, M)> = model
                    .iter()
                    .filter(|(p, _)| {
                        p.as_str() == from || p.starts_with(&format!("{from}/"))
                    })
                    .map(|(p, v)| (p.clone(), v.clone()))
                    .collect();
                for (p, _) in &moves {
                    model.remove(p);
                    gone.insert(p.clone());
                }
                for (p, v) in moves {
                    let np = format!("{to}{}", &p[from.len()..]);
                    model.insert(np.clone(), v);
                    gone.remove(&np);
                }
            }
            Op::Symlink(d) => {
                let dirs = model_dirs(&model);
                let parent = &dirs[(*d as usize) % dirs.len()];
                let name = NAMES[(*d as usize >> 3) % NAMES.len()];
                let path = format!("{parent}/{name}").replace("//", "/");
                if model.contains_key(&path) {
                    continue;
                }
                let pino = lp(&fs, parent).unwrap().inode;
                fs.symlink(&c, &cstr("target/x"), pino, &cstr(name)).unwrap();
                fs.forget(&c, pino, 1);
                hist.push(format!("#{i} Symlink({path})"));
                model.insert(path.clone(), M::Link(b"target/x".to_vec()));
                gone.remove(&path);
            }
            Op::MknodFifo(d) => {
                let dirs = model_dirs(&model);
                let parent = &dirs[(*d as usize) % dirs.len()];
                let name = NAMES[(*d as usize >> 3) % NAMES.len()];
                let path = format!("{parent}/{name}").replace("//", "/");
                if model.contains_key(&path) {
                    continue;
                }
                let pino = lp(&fs, parent).unwrap().inode;
                fs.mknod(&c, pino, &cstr(name), libc::S_IFIFO | 0o644, 0, 0)
                    .unwrap();
                fs.forget(&c, pino, 1);
                hist.push(format!("#{i} MknodFifo({path})"));
                model.insert(path.clone(), M::Other);
                gone.remove(&path);
            }
        }
        verify_model(&fs, &model, &gone, &hist);
        if i > 1000 {
            break;
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(12))]
    #[test]
    fn model_proptest(ops in proptest::collection::vec(op_strategy(), 45)) {
        model_run(ops);
    }
}

// ---------------------------------------------------------------------------
// Phase 8.5: chunked write path
// ---------------------------------------------------------------------------

use agentvfs::object_store::CHUNK_SIZE;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 131 + 7) % 251) as u8).collect()
}

/// The tree-visible content name: object_hash(b"blob", le64(len) || content).
fn whole_blob_hash(content: &[u8]) -> agentvfs::Hash {
    let mut body = (content.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(content);
    agentvfs::object_hash(b"blob", &body)
}

fn zero_chunk_hash(len: usize) -> agentvfs::Hash {
    let mut body = (len as u64).to_le_bytes().to_vec();
    body.extend_from_slice(&vec![0u8; len]);
    agentvfs::object_hash(b"chunk", &body)
}

/// Census of chunk records and manifests in the store.
fn chunk_census(fs: &AgentVfs) -> (usize, usize) {
    let (mut chunks, mut manifests) = (0, 0);
    fs.object_store()
        .for_each_object(&mut |h| {
            match fs.object_store().object_tag(h).unwrap().as_slice() {
                b"chunk" => chunks += 1,
                b"bman" => manifests += 1,
                _ => {}
            }
        })
        .unwrap();
    (chunks, manifests)
}

/// Positional write through the trait: open O_WRONLY, write at `offset`,
/// flush, release.
fn pwrite(fs: &AgentVfs, path: &str, data: &[u8], offset: u64) -> io::Result<()> {
    let c = ctx();
    let e = lp(fs, path)?;
    let (h, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0)?;
    let h = h.expect("handle");
    if !data.is_empty() {
        let mut r = SliceReader::new(data);
        fs.write(&c, e.inode, h, &mut r, data.len() as u32, offset, None, false, 0, 0)?;
    }
    fs.flush(&c, e.inode, h, 0)?;
    fs.release(&c, e.inode, 0, h, false, false, None)?;
    fs.forget(&c, e.inode, 1);
    Ok(())
}

fn tree_blob_hash(fs: &AgentVfs, path: &str) -> agentvfs::Hash {
    fs.working_tree()
        .lookup(path.as_bytes())
        .unwrap_or_else(|| panic!("{path} in working tree"))
        .hash
}

/// Second fixture: a base image carrying one file larger than CHUNK_SIZE
/// (copy-up streaming, base-sourced RMW). Built once, shared read-only.
static FIXTURE_LARGE: OnceLock<Fixture> = OnceLock::new();

const BIG_LEN: usize = 2 * CHUNK_SIZE + 12345;

fn big_content() -> Vec<u8> {
    pattern(BIG_LEN)
}

fn fixture_large() -> &'static Fixture {
    FIXTURE_LARGE.get_or_init(|| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src = root.join("src");
        std::fs::create_dir_all(&src).expect("mkdir src");
        std::fs::write(src.join("big.bin"), big_content()).expect("write big.bin");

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

fn mount_large(branch: &str) -> (tempfile::TempDir, AgentVfs) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = tmp.path().join("store");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
    let f = fixture_large();
    let json = config_json(&f.blobs, &cache, &store, branch);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    let fs = AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new");
    (tmp, fs)
}

#[test]
fn positional_writes_straddling_chunk_boundaries() {
    let (_t, fs) = mount("main");
    let content = pattern(2 * CHUNK_SIZE + 12345);
    write_file(&fs, "/f", b"").unwrap();
    // sequential writes of odd sizes: every chunk boundary is straddled by
    // at least one write
    let mut off = 0usize;
    for piece in [100003usize, 65537, CHUNK_SIZE, 7] {
        pwrite(&fs, "/f", &content[off..off + piece], off as u64).unwrap();
        off += piece;
    }
    pwrite(&fs, "/f", &content[off..], off as u64).unwrap();
    assert_eq!(read_file(&fs, "/f").unwrap(), content);
    // the tree names the file by its whole-file blob hash (pass 2 correct)
    assert_eq!(tree_blob_hash(&fs, "/f"), whole_blob_hash(&content));
    assert_eq!(fs.object_store().object_tag(&tree_blob_hash(&fs, "/f")).unwrap(), b"bman");
}

#[test]
fn rmw_edge_correctness_against_overlay_source() {
    let (_t, fs) = mount("main");
    let mut content = pattern(3 * CHUNK_SIZE);
    write_file(&fs, "/f", &content).unwrap();
    // positional RMW writes straddling chunk boundaries against the
    // committed (chunked) overlay blob
    let p1 = vec![0x11; 5000];
    let p2 = vec![0x22; 7000];
    let p3 = vec![0x33; 10];
    pwrite(&fs, "/f", &p1, (CHUNK_SIZE - 2500) as u64).unwrap();
    pwrite(&fs, "/f", &p2, (2 * CHUNK_SIZE - 1000) as u64).unwrap();
    pwrite(&fs, "/f", &p3, (3 * CHUNK_SIZE - 10) as u64).unwrap();
    content[CHUNK_SIZE - 2500..CHUNK_SIZE + 2500].copy_from_slice(&p1);
    content[2 * CHUNK_SIZE - 1000..2 * CHUNK_SIZE + 6000].copy_from_slice(&p2);
    content[3 * CHUNK_SIZE - 10..].copy_from_slice(&p3);
    assert_eq!(read_file(&fs, "/f").unwrap(), content);
    let blob = tree_blob_hash(&fs, "/f");
    assert_eq!(blob, whole_blob_hash(&content));
    // the final manifest lists exactly 3 pack-resident chunks
    let view = fs.object_store().open_blob(&blob).unwrap();
    let listed = view.chunks.as_ref().expect("chunked").len();
    assert_eq!(listed, 3);
    // C2 at unit scale: rewriting IDENTICAL bytes appends no new chunk and
    // no new manifest (per-chunk dedup through the index)
    let before = chunk_census(&fs);
    pwrite(&fs, "/f", &p2, (2 * CHUNK_SIZE - 1000) as u64).unwrap();
    assert_eq!(chunk_census(&fs), before, "identical rewrite dedups");
}

#[test]
fn small_to_chunked_growth_transition() {
    let (_t, fs) = mount("main");
    let head = pattern(100);
    write_file(&fs, "/f", &head).unwrap();
    let small_hash = tree_blob_hash(&fs, "/f");
    assert_eq!(fs.object_store().object_tag(&small_hash).unwrap(), b"blob");
    // grow past CHUNK_SIZE with one write at the current tail
    let mut content = head.clone();
    content.resize(CHUNK_SIZE + 50, 0);
    let patch = pattern(CHUNK_SIZE - 50);
    content[100..].copy_from_slice(&patch);
    pwrite(&fs, "/f", &patch, 100).unwrap();
    assert_eq!(read_file(&fs, "/f").unwrap(), content);
    let big_hash = tree_blob_hash(&fs, "/f");
    assert_ne!(big_hash, small_hash);
    assert_eq!(big_hash, whole_blob_hash(&content));
    assert_eq!(fs.object_store().object_tag(&big_hash).unwrap(), b"bman");
    // shrink back below CHUNK_SIZE: whole-blob path again
    let c = ctx();
    let e = lp(&fs, "/f").unwrap();
    let mut st = zeroed_stat();
    st.st_size = 10;
    fs.setattr(&c, e.inode, st, None, SetattrValid::SIZE).unwrap();
    fs.forget(&c, e.inode, 1);
    assert_eq!(read_file(&fs, "/f").unwrap(), &content[..10]);
    assert_eq!(fs.object_store().object_tag(&tree_blob_hash(&fs, "/f")).unwrap(), b"blob");
}

#[test]
fn sparse_extend_dedups_to_one_zero_chunk() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/f", b"x").unwrap();
    assert_eq!(chunk_census(&fs), (0, 0));
    // extend to exactly 3 chunks: chunk 0 = "x" + zeros, chunks 1..2 holes
    let c = ctx();
    let e = lp(&fs, "/f").unwrap();
    let mut st = zeroed_stat();
    st.st_size = (3 * CHUNK_SIZE) as i64;
    fs.setattr(&c, e.inode, st, None, SetattrValid::SIZE).unwrap();
    let mut expect = vec![0u8; 3 * CHUNK_SIZE];
    expect[0] = b'x';
    assert_eq!(read_file(&fs, "/f").unwrap(), expect);
    let (chunks, manifests) = chunk_census(&fs);
    assert_eq!((chunks, manifests), (2, 1), "content chunk + ONE zero chunk + manifest");
    assert!(fs.object_store().object_exists(&zero_chunk_hash(CHUNK_SIZE)));
    assert_eq!(tree_blob_hash(&fs, "/f"), whole_blob_hash(&expect));
    // extend again to 5 chunks: only the new manifest is appended (the zero
    // chunk dedups)
    st = zeroed_stat();
    st.st_size = (5 * CHUNK_SIZE) as i64;
    fs.setattr(&c, e.inode, st, None, SetattrValid::SIZE).unwrap();
    expect.resize(5 * CHUNK_SIZE, 0);
    assert_eq!(read_file(&fs, "/f").unwrap(), expect);
    let (chunks, manifests) = chunk_census(&fs);
    assert_eq!((chunks, manifests), (2, 2), "no new chunk records, one new manifest");
    assert_eq!(tree_blob_hash(&fs, "/f"), whole_blob_hash(&expect));
    fs.forget(&c, e.inode, 1);
}

#[test]
fn efbig_at_1gib_total_length_guard() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/f", b"x").unwrap();
    let e = lp(&fs, "/f").unwrap();
    let (h, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let h = h.unwrap();
    // a write AT the cap is rejected (end > 1 GiB)...
    let mut r = SliceReader::new(b"xy");
    let err = fs
        .write(&c, e.inode, h, &mut r, 2, 1 << 30, None, false, 0, 0)
        .unwrap_err();
    assert_eq!(errno(&err), libc::EFBIG);
    // ...and one straddling it
    let mut r = SliceReader::new(b"xy");
    let err = fs
        .write(&c, e.inode, h, &mut r, 2, (1 << 30) - 1, None, false, 0, 0)
        .unwrap_err();
    assert_eq!(errno(&err), libc::EFBIG);
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    // truncate past the cap is rejected
    let mut st = zeroed_stat();
    st.st_size = (1 << 30) + 1;
    let err = fs
        .setattr(&c, e.inode, st, None, SetattrValid::SIZE)
        .unwrap_err();
    assert_eq!(errno(&err), libc::EFBIG);
    // truncate to exactly the cap succeeds (sparse; the zero chunk dedups)
    st = zeroed_stat();
    st.st_size = 1 << 30;
    fs.setattr(&c, e.inode, st, None, SetattrValid::SIZE).unwrap();
    let (out, _) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(out.st_size, 1 << 30);
    let (chunks, _) = chunk_census(&fs);
    assert_eq!(chunks, 2, "content chunk + one deduplicated zero chunk");
    fs.forget(&c, e.inode, 1);
}

#[test]
fn chunked_read_path_unaligned_offsets() {
    let (_t, fs) = mount("main");
    let content = pattern(2 * CHUNK_SIZE + 12345);
    write_file(&fs, "/f", &content).unwrap();
    // fresh read-only handle: reads resolve through the chunked blob
    let c = ctx();
    let e = lp(&fs, "/f").unwrap();
    let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    let h = h.unwrap();
    for (off, len) in [
        (0u64, 100u32),
        ((CHUNK_SIZE - 7) as u64, 100),
        (CHUNK_SIZE as u64, 1),
        ((2 * CHUNK_SIZE - 50) as u64, 100),
        ((2 * CHUNK_SIZE + 12340) as u64, 5),
    ] {
        let mut w = VecWriter::default();
        let n = fs.read(&c, e.inode, h, &mut w, len, off, None, 0).unwrap();
        assert_eq!(n, len as usize, "read at {off}");
        assert_eq!(&w.0, &content[off as usize..off as usize + len as usize], "at {off}");
    }
    // past EOF
    let mut w = VecWriter::default();
    let n = fs.read(&c, e.inode, h, &mut w, 10, content.len() as u64 + 5, None, 0).unwrap();
    assert_eq!(n, 0);
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
}

#[test]
fn copy_up_streams_large_base_file_and_rmw_against_base_source() {
    let (_t, fs) = mount_large("main");
    // the base read path serves the image content
    assert_eq!(read_file(&fs, "/big.bin").unwrap(), big_content());
    // copy-up (open O_WRONLY) streams the 2.5 MiB base file into chunks;
    // a positional RMW straddling a boundary then patches it
    let mut content = big_content();
    let patch = vec![0x5A; 3000];
    pwrite(&fs, "/big.bin", &patch, (CHUNK_SIZE + 17) as u64).unwrap();
    content[CHUNK_SIZE + 17..CHUNK_SIZE + 3017].copy_from_slice(&patch);
    assert_eq!(read_file(&fs, "/big.bin").unwrap(), content);
    assert_eq!(tree_blob_hash(&fs, "/big.bin"), whole_blob_hash(&content));
    assert_eq!(
        fs.object_store().object_tag(&tree_blob_hash(&fs, "/big.bin")).unwrap(),
        b"bman"
    );
}

#[test]
fn write_through_deleted_open_base_handle_reads_back() {
    let (_t, fs) = mount_large("main");
    let c = ctx();
    let e = lp(&fs, "/big.bin").unwrap();
    let (parent, name) = split_parent("/big.bin");
    let pino = lp(&fs, &parent).unwrap().inode;
    fs.unlink(&c, pino, &cstr(name)).unwrap();
    fs.forget(&c, pino, 1);
    // open the deleted (still base-backed) node for writing and patch it
    // across a chunk boundary; the handle must serve the patched content
    let (h, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let h = h.unwrap();
    let patch = vec![0xEE; 500];
    let mut r = SliceReader::new(&patch);
    fs.write(&c, e.inode, h, &mut r, 500, (CHUNK_SIZE - 100) as u64, None, false, 0, 0)
        .unwrap();
    let mut expect = big_content();
    expect[CHUNK_SIZE - 100..CHUNK_SIZE + 400].copy_from_slice(&patch);
    // read back through the same handle (staged view; base-sourced RMW)
    let mut w = VecWriter::default();
    let n = fs.read(&c, e.inode, h, &mut w, 200, (CHUNK_SIZE - 150) as u64, None, 0).unwrap();
    assert_eq!(n, 200);
    assert_eq!(&w.0, &expect[CHUNK_SIZE - 150..CHUNK_SIZE + 50]);
    fs.release(&c, e.inode, 0, h, false, false, None).unwrap();
    fs.forget(&c, e.inode, 1);
    // POSIX-unlinked semantics: the content is discarded at release
    assert!(lp(&fs, "/big.bin").is_err());
}

// ---------------------------------------------------------------------------
// Phase 14: multi-worker identity protocol — the races the phase closes
// ---------------------------------------------------------------------------

/// The copy-up window: a first write flips `Base` -> `Overlay` inside the
/// identity-lock section. Every concurrent lookup of the same path must
/// return the SAME nodeid (the one minted at first resolve) — never a
/// duplicate minted from the not-yet-rekeyed reverse map.
#[test]
fn copyup_lookup_storm_returns_one_nodeid() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_t, fs) = mount("main");
    let fs = Arc::new(fs);
    let etc = lp(&fs, "/etc").unwrap().inode;
    let seen = Arc::new(std::sync::Mutex::new(BTreeSet::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = vec![];
    for _ in 0..4 {
        let fs = fs.clone();
        let seen = seen.clone();
        let stop = stop.clone();
        threads.push(std::thread::spawn(move || {
            let c = ctx();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(e) = fs.lookup(&c, etc, &cstr("issue")) {
                    seen.lock().unwrap().insert(e.inode);
                    fs.forget(&c, e.inode, 1);
                }
            }
        }));
    }
    // Let the lookups spin, then copy up (first write flips the backing).
    std::thread::sleep(std::time::Duration::from_millis(50));
    write_file(&fs, "/etc/issue", b"storm\n").unwrap();
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "copy-up minted duplicate nodeids: {seen:?}");
    // ...and the surviving node is keyed by the entry's minted inode id.
    let node = fs
        .inode_table()
        .get(*seen.iter().next().unwrap())
        .unwrap();
    let entry = fs.working_tree().lookup(b"/etc/issue").unwrap();
    let id = agentvfs::read_inode_id(fs.object_store(), &entry)
        .unwrap()
        .expect("copy-up mints an inode id");
    assert_eq!(node.key, NodeKey::Overlay(id));
}

/// The rename window: a directory moves back and forth while lookups hit
/// its children through the dir's stable nodeid. At quiesce the table must
/// hold exactly one live node per identity key, and every created file must
/// still resolve to its pre-storm nodeid (st_ino stability across renames).
#[test]
fn rename_lookup_storm_one_node_per_id() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("d"), 0o755, 0).unwrap();
    let mut before = BTreeMap::new();
    for i in 0..8 {
        write_file(&fs, &format!("/d/f{i}"), b"x").unwrap();
        before.insert(format!("f{i}"), lp(&fs, &format!("/d/f{i}")).unwrap().inode);
    }
    let d_ino = lp(&fs, "/d").unwrap().inode;
    let fs = Arc::new(fs);
    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = vec![];
    for _ in 0..2 {
        let fs = fs.clone();
        let stop = stop.clone();
        threads.push(std::thread::spawn(move || {
            let c = ctx();
            let mut flip = false;
            while !stop.load(Ordering::Relaxed) {
                let (a, b) = if flip { ("d2", "d") } else { ("d", "d2") };
                // Races with the other renamer: a missing source is fine.
                let _ = fs.rename(&c, ROOT_ID, &cstr(a), ROOT_ID, &cstr(b), 0);
                flip = !flip;
            }
        }));
    }
    for _ in 0..4 {
        let fs = fs.clone();
        let stop = stop.clone();
        threads.push(std::thread::spawn(move || {
            let c = ctx();
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let name = format!("f{}", n % 8);
                if let Ok(e) = fs.lookup(&c, d_ino, &cstr(&name)) {
                    fs.forget(&c, e.inode, 1);
                }
                n += 1;
            }
        }));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    // Restore the canonical name for the quiesce assertions.
    let _ = fs.rename(&c, ROOT_ID, &cstr("d2"), ROOT_ID, &cstr("d"), 0);
    // One live node per identity key.
    let mut keys = std::collections::HashSet::new();
    for node in fs.inode_table().snapshot_all() {
        if node.deleted {
            continue;
        }
        assert!(
            keys.insert(node.key.clone()),
            "duplicate live node for key {:?}",
            node.key
        );
    }
    // Every file still resolves to its pre-storm nodeid.
    for (name, ino) in before {
        let e = lp(&fs, &format!("/d/{name}")).unwrap();
        assert_eq!(e.inode, ino, "st_ino changed across the rename storm: /d/{name}");
    }
}

// ---------------------------------------------------------------------------
// Phase 17: opendir snapshot cache (gate17 C2)
// ---------------------------------------------------------------------------

/// (dir_version, cache present, cached entry count, entries Arc pointer)
/// for a dir nodeid.
fn dir_cache_state(fs: &AgentVfs, ino: u64) -> (u64, bool, usize, usize) {
    let n = fs.inode_table().get(ino).unwrap();
    match &n.dir_cache {
        Some(slot) => (
            n.dir_version,
            true,
            slot.entries.len(),
            std::sync::Arc::as_ptr(&slot.entries) as usize,
        ),
        None => (n.dir_version, false, 0, 0),
    }
}

#[test]
fn opendir_cache_default_off() {
    let (_t, fs) = mount("main");
    let _ = dir_entries(&fs, "/").unwrap();
    let (_, present, _, _) = dir_cache_state(&fs, ROOT_ID);
    assert!(!present, "unset AGENTVFS_OPENDIR_CACHE must never populate the cache");
}

#[test]
fn opendir_cache_hit_reuses_snapshot_and_pins_balance() {
    let (_t, mut fs) = mount("main");
    fs.set_opendir_cache(true);
    let e1 = dir_entries(&fs, "/").unwrap();
    let (v0, present, count, p1) = dir_cache_state(&fs, ROOT_ID);
    assert!(present && count == e1.len(), "first opendir builds the cache");
    let e2 = dir_entries(&fs, "/").unwrap();
    assert_eq!(e1, e2, "cached serve returns the identical listing");
    let (v1, present, _, p2) = dir_cache_state(&fs, ROOT_ID);
    assert!(present && v1 == v0, "a hit must not bump the dir version");
    assert_eq!(p1, p2, "a hit does not re-install the snapshot Arc");
    // Pin balance: every per-handle pin dropped at releasedir (both
    // opendirs); the p72 slot itself holds exactly one pin per entry for
    // the slot's lifetime (fh==0 readdir has no handle to pin through).
    for (name, ino, _) in &e2 {
        let n = fs.inode_table().get(*ino).unwrap();
        assert_eq!(
            n.open_handles, 1,
            "cache-slot pin on {:?}",
            String::from_utf8_lossy(name)
        );
    }
    // p81: a child-set mutation PATCHES the slot in place instead of
    // dropping it — the slot survives under the bumped version, every
    // pre-existing entry keeps its pin, and the new child gains one.
    write_file(&fs, "/slot-patch", b"x").unwrap();
    let (v2, present, count2, _) = dir_cache_state(&fs, ROOT_ID);
    assert!(present, "p81: the create patches the slot, not drops it");
    assert_eq!(v2, v1 + 1, "the patch still bumps the dir version");
    assert_eq!(count2, e2.len() + 1, "the patched slot carries the new child");
    for (name, ino, _) in &e2 {
        let n = fs.inode_table().get(*ino).unwrap();
        assert_eq!(
            n.open_handles, 1,
            "slot pin kept across the patch on {:?}",
            String::from_utf8_lossy(name)
        );
    }
    let np = lp(&fs, "/slot-patch").unwrap();
    assert_eq!(
        fs.inode_table().get(np.inode).unwrap().open_handles,
        1,
        "the patched-in child gains the slot pin"
    );
}

#[test]
fn opendir_cache_create_patches_in_place() {
    let (_t, mut fs) = mount("main");
    fs.set_opendir_cache(true);
    let _ = dir_entries(&fs, "/").unwrap();
    let (v0, _, count0, _) = dir_cache_state(&fs, ROOT_ID);
    write_file(&fs, "/newfile", b"x").unwrap();
    // p81: the bump patches the snapshot in place instead of clearing it.
    let (v1, present, count1, _) = dir_cache_state(&fs, ROOT_ID);
    assert_eq!(v1, v0 + 1, "create bumps the parent's dir version");
    assert!(present, "p81: the slot survives, patched");
    assert_eq!(count1, count0 + 1, "the patch inserts the new child");
    let names = entry_names(&dir_entries(&fs, "/").unwrap());
    assert!(names.contains(&b"newfile".to_vec()), "patched serve sees the create");
}

#[test]
fn opendir_cache_unlink_patches_in_place() {
    let (_t, mut fs) = mount("main");
    fs.set_opendir_cache(true);
    write_file(&fs, "/victim", b"x").unwrap();
    let _ = dir_entries(&fs, "/").unwrap();
    let (v0, present, count0, _) = dir_cache_state(&fs, ROOT_ID);
    assert!(present);
    fs.unlink(&ctx(), ROOT_ID, &cstr("victim")).unwrap();
    // p81: the bump patches the snapshot in place instead of clearing it.
    let (v1, present, count1, _) = dir_cache_state(&fs, ROOT_ID);
    assert_eq!(v1, v0 + 1, "unlink bumps the parent's dir version");
    assert!(present, "p81: the slot survives, patched");
    assert_eq!(count1, count0 - 1, "the patch removes the unlinked child");
    let names = entry_names(&dir_entries(&fs, "/").unwrap());
    assert!(!names.contains(&b"victim".to_vec()), "patched serve sees the unlink");
}

#[test]
fn opendir_cache_rename_patches_both_parents() {
    let (_t, mut fs) = mount("main");
    fs.set_opendir_cache(true);
    write_file(&fs, "/moveme", b"x").unwrap();
    let etc = lp(&fs, "/etc").unwrap();
    let _ = dir_entries(&fs, "/").unwrap();
    let _ = dir_entries(&fs, "/etc").unwrap();
    let (vr, _, cr, _) = dir_cache_state(&fs, ROOT_ID);
    let (ve, _, ce, _) = dir_cache_state(&fs, etc.inode);
    fs.rename(&ctx(), ROOT_ID, &cstr("moveme"), etc.inode, &cstr("moveme"), 0)
        .unwrap();
    // p81: both parents' slots are patched in place, not cleared.
    let (vr2, present_r, cr2, _) = dir_cache_state(&fs, ROOT_ID);
    let (ve2, present_e, ce2, _) = dir_cache_state(&fs, etc.inode);
    assert_eq!(vr2, vr + 1, "rename bumps the source parent");
    assert_eq!(ve2, ve + 1, "rename bumps the destination parent");
    assert!(present_r && present_e, "p81: both slots survive, patched");
    assert_eq!(cr2, cr - 1, "source parent's patch drops the moved child");
    assert_eq!(ce2, ce + 1, "destination parent's patch gains the moved child");
    assert!(!entry_names(&dir_entries(&fs, "/").unwrap()).contains(&b"moveme".to_vec()));
    assert!(entry_names(&dir_entries(&fs, "/etc").unwrap()).contains(&b"moveme".to_vec()));
    fs.forget(&ctx(), etc.inode, 1);
}

#[test]
fn opendir_cache_content_churn_and_copy_up_keep_valid() {
    let (_t, mut fs) = mount("main");
    fs.set_opendir_cache(true);
    let e1 = dir_entries(&fs, "/").unwrap();
    let hello_ino = e1.iter().find(|(n, _, _)| n == b"hello.txt").unwrap().1;
    let (v0, _, _, p1) = dir_cache_state(&fs, ROOT_ID);
    // copy_up (base -> overlay in-place flip) + content write + chmod: none
    // of them change the child set, so the cache must survive all three.
    write_file(&fs, "/hello.txt", b"changed\n").unwrap();
    let e = lp(&fs, "/hello.txt").unwrap();
    assert_eq!(e.inode, hello_ino, "copy_up preserves the nodeid (in-place flip)");
    let mut st = zeroed_stat();
    st.st_mode = 0o600;
    fs.setattr(&ctx(), e.inode, st, None, SetattrValid::MODE).unwrap();
    fs.forget(&ctx(), e.inode, 1);
    let (v1, present, _, p2) = dir_cache_state(&fs, ROOT_ID);
    assert_eq!(v1, v0, "content/attr churn must not invalidate the listing cache");
    assert!(present && p1 == p2, "the cached snapshot is still the live one");
    let e2 = dir_entries(&fs, "/").unwrap();
    assert_eq!(e1, e2, "served listing unchanged by copy_up");
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), b"changed\n");
}

#[test]
fn opendir_cache_rollback_epoch_invalidates() {
    let (_t, mut fs) = mount("main");
    fs.set_opendir_cache(true);
    write_file(&fs, "/committed.txt", b"c").unwrap();
    let head = fs.commit().unwrap();
    let _ = dir_entries(&fs, "/").unwrap();
    let epoch0 = fs
        .inode_table()
        .get(ROOT_ID)
        .unwrap()
        .dir_cache
        .unwrap()
        .epoch;
    write_file(&fs, "/eph.txt", b"e").unwrap();
    let _ = dir_entries(&fs, "/").unwrap(); // rebuilt cache, still epoch0
    fs.rollback(&head).unwrap(); // discards /eph.txt
    let names = entry_names(&dir_entries(&fs, "/").unwrap());
    assert!(!names.contains(&b"eph.txt".to_vec()), "rollback restores the listing");
    assert!(names.contains(&b"committed.txt".to_vec()));
    let slot = fs.inode_table().get(ROOT_ID).unwrap().dir_cache.unwrap();
    assert_eq!(slot.epoch, epoch0 + 1, "the rebuilt cache rides the new epoch");
}

#[test]
fn rollback_with_delta_reports_the_replay_ops() {
    let (_t, fs) = mount("main");
    // gen A
    write_file(&fs, "/hello.txt", b"hello v1\n").unwrap();
    write_file(&fs, "/keep.txt", b"keep\n").unwrap();
    write_file(&fs, "/gone.txt", b"gone\n").unwrap();
    let r1 = fs.commit().unwrap();
    // gen B: modify, delete, create
    write_file(&fs, "/hello.txt", b"hello v2\n").unwrap();
    let g = lp(&fs, "/gone.txt").unwrap();
    fs.unlink(&ctx(), ROOT_ID, &cstr("gone.txt")).unwrap();
    fs.forget(&ctx(), g.inode, 1);
    write_file(&fs, "/new.txt", b"new\n").unwrap();
    fs.commit().unwrap();
    // the delta rollback: the ops replay head(B) -> R1, computed in memory
    let ops = fs.rollback_with_delta(&r1).unwrap();
    let sig: Vec<(&str, &str)> = ops
        .iter()
        .map(|o| match o {
            agentvfs::tree_delta::DeltaOp::Delete { path } => ("delete", path.as_str()),
            agentvfs::tree_delta::DeltaOp::File { path, .. } => ("file", path.as_str()),
            agentvfs::tree_delta::DeltaOp::Mkdir { path, .. } => ("mkdir", path.as_str()),
            agentvfs::tree_delta::DeltaOp::Symlink { path, .. } => ("symlink", path.as_str()),
        })
        .collect();
    assert_eq!(
        sig,
        vec![
            ("delete", "/new.txt"),
            ("file", "/gone.txt"),
            ("file", "/hello.txt"),
        ]
    );
    // the swap itself is the plain rollback's: the post-state is R1's
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), b"hello v1\n");
    assert_eq!(read_file(&fs, "/gone.txt").unwrap(), b"gone\n");
    assert!(lp(&fs, "/new.txt").is_err());
}

#[test]
/// Phase 40 open-fd witness: the delta rollback names every file with a
/// WRITABLE open handle riding the swap — kept-open fds whose guest may
/// hold dirty pages the rollback can never see (the Phase 39 recorded
/// residual). `rewound` marks files in the delta (the re-flush-over-
/// rewound subset); read-only handles are not named; releasing the
/// handles re-derives the empty set; a plain rollback clears the witness.
fn rollback_with_delta_reports_open_rewound() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    write_file(&fs, "/keep.txt", b"keep\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/log.txt", b"seed\ngrown\n").unwrap();
    fs.commit().unwrap();
    // kept-open handles across the rollback: writable + read-only on the
    // rewound file, writable on the unchanged one
    let e = lp(&fs, "/log.txt").unwrap();
    let (hw, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let hw = hw.unwrap();
    let (_hr, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    let k = lp(&fs, "/keep.txt").unwrap();
    let (hk, _, _) = fs.open(&c, k.inode, libc::O_WRONLY as u32, 0).unwrap();
    let hk = hk.unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    let witness = fs.open_rewound();
    assert_eq!(witness.len(), 2, "both writable-ridden files: {witness:?}");
    assert_eq!(witness[0].path, "/keep.txt");
    assert_eq!(witness[0].fds, vec![hk]);
    assert!(!witness[0].rewound, "unchanged file: not in the delta");
    assert_eq!(witness[1].path, "/log.txt");
    assert_eq!(witness[1].fds, vec![hw]);
    assert!(witness[1].rewound, "rewound file: in the delta");
    // releasing the handles re-derives the empty set
    fs.release(&c, e.inode, 0, hw, false, false, None).unwrap();
    fs.release(&c, k.inode, 0, hk, false, false, None).unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    assert!(fs.open_rewound().is_empty());
    // a plain rollback clears the witness
    let (_hw2, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    write_file(&fs, "/log.txt", b"seed\ngrown again\n").unwrap();
    fs.commit().unwrap();
    fs.rollback(&r1).unwrap();
    assert!(fs.open_rewound().is_empty());
}

#[test]
/// Phase 40 witness, the p40 seek-ticker shape: a kept-open O_APPEND
/// handle on a subdirectory file whose staged growth reached the tree is
/// named with rewound=true.
fn rollback_with_delta_witness_subdir_append() {
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("p40"), 0o755, 0).unwrap();
    write_file(&fs, "/p40/seek.log", b"SEED\n").unwrap();
    let r1 = fs.commit().unwrap();
    let e = lp(&fs, "/p40/seek.log").unwrap();
    let (hw, _, _) = fs
        .open(&c, e.inode, (libc::O_WRONLY | libc::O_APPEND) as u32, 0)
        .unwrap();
    let hw = hw.unwrap();
    let mut r = SliceReader::new(b"1\n2\n".as_slice());
    fs.write(&c, e.inode, hw, &mut r, 4, 5, None, false, 0, 0).unwrap();
    fs.flush(&c, e.inode, hw, 0).unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    let witness = fs.open_rewound();
    assert_eq!(witness.len(), 1, "{witness:?}");
    assert_eq!(witness[0].path, "/p40/seek.log");
    assert_eq!(witness[0].fds, vec![hw]);
    assert!(witness[0].rewound);
}

#[test]
/// Phase 39: a tree swap that REWINDS a file arms the stale-write shrink
/// window until the guest's revalidation (LOOKUP/GETATTR evidence) or the
/// backstop deadline. A gapped write inside the window (the guest's stale
/// i_size / f_pos class — the p40 rewound-log NUL hole) collapses to the
/// rewound end instead of zero-extending the gap; inside-length writes
/// stay positional (writeback idempotency). The post-rollback writes open
/// BY INODE — the unit-scale model of the guest's cached-dentry open.
fn rollback_shrink_window_collapses_stale_offset_writes() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    // uncommitted growth — the class the in-place rollback rewinds
    write_at_ino(&fs, ino, 5, b"012345678901234567890123456789");
    fs.rollback_with_delta(&r1).unwrap();
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\n");
    // the stale-offset write: guest state still points at the pre-rollback
    // end (35); without the window this zero-extends [5, 35) with NULs
    write_at_ino(&fs, ino, 35, b"t10\n");
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\nt10\n");
    // a second stale-offset write inside the window collapses too (the
    // guest's i_size keeps running ahead until revalidation)
    write_at_ino(&fs, ino, 50, b"t11\n");
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\nt10\nt11\n");
    // inside-length writes stay positional (the writeback re-flush contract)
    write_at_ino(&fs, ino, 0, b"SEED");
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"SEED\nt10\nt11\n");
}

#[test]
/// Phase 39: past the backstop deadline the window is closed — gapped
/// writes on a shrunk file return to plain positional semantics (sparse
/// zero-extension), so legitimate sparse files are preserved. Zeroed
/// timeouts shrink the backstop to the 250 ms slack; the 400 ms sleep
/// crosses it.
fn rollback_shrink_window_expiry_restores_sparse_writes() {
    let (_t, fs) = mount_timeouts("main", 0.0, 0.0);
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    write_at_ino(&fs, ino, 5, b"012345678901234567890123456789");
    fs.rollback_with_delta(&r1).unwrap();
    // inside the slack-only window the stale offset still collapses
    write_at_ino(&fs, ino, 35, b"t10\n");
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\nt10\n");
    std::thread::sleep(std::time::Duration::from_millis(400));
    // expired: a gapped write zero-extends again (sparse semantics back)
    write_at_ino(&fs, ino, 20, b"tail");
    let got = read_file(&fs, "/log.txt").unwrap();
    let mut want = b"seed\nt10\n".to_vec();
    want.resize(20, 0);
    want.extend_from_slice(b"tail");
    assert_eq!(got, want);
}

#[test]
/// Phase 39 (writeback half): the p40 bash-ticker shape at unit scale — a
/// post-swap full-file flush arrives at offset 0 with the guest's STALE
/// i_size, its payload the rewound prefix + a zero run (the page cache's
/// sparse middle) + the post-swap appends. Within the window the flush is
/// reconstructed: the zero run is stripped and the suffix lands
/// contiguously; the second flush re-states every tick (idempotent, no
/// duplication).
fn rollback_shrink_window_reconstructs_stale_full_flush() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/log.txt", b"0\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    write_at_ino(&fs, ino, 2, b"1\n2\n3\n4\n5\n6\n7\n8\n9\n"); // 20 B pre-swap tail
    fs.rollback_with_delta(&r1).unwrap();
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"0\n");
    // the guest's stale view: prefix "0\n", sparse middle (its page was
    // re-faulted after the open invalidated it), ticks at the stale end
    let mut payload = b"0\n".to_vec();
    payload.resize(2 + 18, 0);
    payload.extend_from_slice(b"10\n");
    write_at_ino(&fs, ino, 0, &payload);
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"0\n10\n");
    // the next flush re-states every tick — reconstruction is idempotent
    let mut payload = b"0\n".to_vec();
    payload.resize(2 + 18, 0);
    payload.extend_from_slice(b"10\n11\n");
    write_at_ino(&fs, ino, 0, &payload);
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"0\n10\n11\n");
}

#[test]
/// Phase 39: a stale full flush whose suffix past the rewound prefix is
/// ALL zeros loses nothing (zeros are a hole's free content) — the stage
/// simply stays at the rewound size.
fn rollback_shrink_window_flush_all_zero_suffix_is_dropped() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/log.txt", b"0\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    write_at_ino(&fs, ino, 2, b"1\n2\n3\n4\n5\n");
    fs.rollback_with_delta(&r1).unwrap();
    let mut payload = b"0\n".to_vec();
    payload.resize(2 + 9, 0);
    write_at_ino(&fs, ino, 0, &payload);
    assert_eq!(read_file(&fs, "/log.txt").unwrap(), b"0\n");
}

#[test]
/// Phase 39: the kept-open-fd resurrection class is NOT altered — a full
/// flush whose suffix starts nonzero right at the prefix (the guest's
/// never-invalidated page, or a genuine full rewrite) is honored as-is:
/// nothing to strip.
fn rollback_shrink_window_flush_real_suffix_honored() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/log.txt", b"0\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    write_at_ino(&fs, ino, 2, b"1\n2\n3\n");
    fs.rollback_with_delta(&r1).unwrap();
    write_at_ino(&fs, ino, 0, b"0\n1\n2\n3\n4\n");
    assert_eq!(read_file(&fs, "/log.txt").unwrap(), b"0\n1\n2\n3\n4\n");
}

#[test]
/// Phase 39: the lineage check guards plain semantics — a full flush whose
/// first bytes do NOT match the rewound prefix is not the rewound lineage;
/// it lands positionally.
fn rollback_shrink_window_flush_prefix_mismatch_positional() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/log.txt", b"0\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    write_at_ino(&fs, ino, 2, b"1\n2\n3\n");
    fs.rollback_with_delta(&r1).unwrap();
    write_at_ino(&fs, ino, 0, b"XY\n1\n");
    assert_eq!(read_file(&fs, "/log.txt").unwrap(), b"XY\n1\n");
}

#[test]
/// Phase 39: the window's precision is per-file. A swap that leaves
/// /log.txt untouched arms nothing for it (gapped writes keep sparse
/// semantics), while /other.txt — shrunk by the same rollback — collapses
/// its stale-offset writes.
fn rollback_shrink_window_is_per_file() {
    let (_t, fs) = mount("main");
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    write_file(&fs, "/other.txt", b"v1\n").unwrap();
    let other_ino = lp(&fs, "/other.txt").unwrap().inode;
    fs.forget(&ctx(), other_ino, 1);
    let r1 = fs.commit().unwrap();
    // churn elsewhere: the swap happens but /log.txt is unchanged by it
    write_file(&fs, "/other.txt", b"v2 longer\n").unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    // /log.txt unshrunk: gapped write zero-extends (sparse preserved)
    write_at(&fs, "/log.txt", 20, b"tail");
    let got = read_file(&fs, "/log.txt").unwrap();
    let mut want = b"seed\n".to_vec();
    want.resize(20, 0);
    want.extend_from_slice(b"tail");
    assert_eq!(got, want);
    // /other.txt shrunk (10 -> 3): the stale offset collapses
    write_at_ino(&fs, other_ino, 10, b"t\n");
    assert_eq!(read_file(&fs, "/other.txt").unwrap(), b"v1\nt\n");
}

#[test]
/// Regression test (pinned proptest seed, pre-Phase-17 hole): a special
/// file and a dir minted at one path must NOT alias one identity key.
/// `derive(ZERO_HASH, "/d")` was shared by mknod-fifo and mkdir, so the
/// renamed-away fifo's node became the new dir's node, and the second
/// rename moved the fifo to /c/b while synthesizing a phantom /c Tree.
fn rename_special_dir_no_identity_alias() {
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mknod(&c, ROOT_ID, &cstr("d"), libc::S_IFIFO | 0o644, 0, 0).unwrap();
    fs.rename(&c, ROOT_ID, &cstr("d"), ROOT_ID, &cstr("c"), 0).unwrap();
    fs.mkdir(&c, ROOT_ID, &cstr("d"), 0o755, 0).unwrap();
    let d = lp(&fs, "/d").unwrap();
    fs.rename(&c, ROOT_ID, &cstr("c"), d.inode, &cstr("b"), 0).unwrap();
    fs.forget(&c, d.inode, 1);
    let root = entry_names(&dir_entries(&fs, "/").unwrap());
    let dents = entry_names(&dir_entries(&fs, "/d").unwrap());
    assert!(!root.contains(&b"c".to_vec()), "c must leave / after the rename");
    assert!(dents.contains(&b"b".to_vec()), "b must arrive in /d");
    // And the two identities are distinct nodes.
    let e_c = lp(&fs, "/d/b").unwrap();
    let e_d = lp(&fs, "/d").unwrap();
    assert_ne!(e_c.inode, e_d.inode, "fifo and dir must not alias one node");
    fs.forget(&c, e_c.inode, 1);
    fs.forget(&c, e_d.inode, 1);
}

#[test]
/// Regression test (Phase 14-followup), the recorded same-kind remainder:
/// `mkdir /d; rename /d /c; mkdir /d` derives `derive_dir("/d")` on BOTH
/// mints — the second create's get_or_alloc would hit the renamed-away
/// node and alias the two dirs into one identity. The mint probe must
/// re-derive salted on the different-path live hit.
fn rename_same_kind_dir_no_identity_alias() {
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("d"), 0o755, 0).unwrap();
    fs.rename(&c, ROOT_ID, &cstr("d"), ROOT_ID, &cstr("c"), 0).unwrap();
    fs.mkdir(&c, ROOT_ID, &cstr("d"), 0o755, 0).unwrap();
    let e_c = lp(&fs, "/c").unwrap();
    let e_d = lp(&fs, "/d").unwrap();
    assert_ne!(
        e_c.inode, e_d.inode,
        "the renamed-away dir and its same-path successor must not alias one node"
    );
    // Each dir serves its OWN children: a child made in /c must not leak
    // into /d's listing (the aliasing symptom).
    fs.mkdir(&c, e_c.inode, &cstr("in-c"), 0o755, 0).unwrap();
    let c_dents = entry_names(&dir_entries(&fs, "/c").unwrap());
    let d_dents = entry_names(&dir_entries(&fs, "/d").unwrap());
    assert!(c_dents.contains(&b"in-c".to_vec()), "/c keeps its child");
    assert!(!d_dents.contains(&b"in-c".to_vec()), "no leak through the would-be alias");
    fs.forget(&c, e_c.inode, 1);
    fs.forget(&c, e_d.inode, 1);
}

#[test]
/// Regression test (Phase 14-followup), blob class: create /f with
/// content H, rename /f /g, create /f with the same H — identical
/// derivation inputs on both mints; the second must mint salted, and both
/// files keep serving their own content.
fn rename_same_content_file_no_identity_alias() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/f", b"same\n").unwrap();
    fs.rename(&c, ROOT_ID, &cstr("f"), ROOT_ID, &cstr("g"), 0).unwrap();
    write_file(&fs, "/f", b"same\n").unwrap();
    let e_g = lp(&fs, "/g").unwrap();
    let e_f = lp(&fs, "/f").unwrap();
    assert_ne!(
        e_g.inode, e_f.inode,
        "the renamed-away file and its same-content successor must not alias one node"
    );
    assert_eq!(read_file(&fs, "/g").unwrap(), b"same\n");
    assert_eq!(read_file(&fs, "/f").unwrap(), b"same\n");
    fs.forget(&c, e_g.inode, 1);
    fs.forget(&c, e_f.inode, 1);
}

#[test]
/// Companion invariant: delete-then-recreate at one path with identical
/// content must NOT salt — mark_deleted retires the key, so the recreate
/// re-derives the base id (a fresh nodeid; the zombie stays reachable by
/// nodeid only) exactly as the Phase 14 doc records.
fn delete_recreate_no_salt_no_alias() {
    let (_t, fs) = mount("main");
    let c = ctx();
    write_file(&fs, "/x", b"v\n").unwrap();
    let e1 = lp(&fs, "/x").unwrap();
    fs.unlink(&c, ROOT_ID, &cstr("x")).unwrap();
    fs.forget(&c, e1.inode, 1);
    write_file(&fs, "/x", b"v\n").unwrap();
    let e2 = lp(&fs, "/x").unwrap();
    assert_eq!(read_file(&fs, "/x").unwrap(), b"v\n");
    assert_ne!(e1.inode, e2.inode, "the recreate mints a fresh nodeid (retired key, base id)");
    fs.forget(&c, e2.inode, 1);
}

// ---------------------------------------------------------------------------
// Phase 17-A: attrs memo (gate17 C1 cells)
// ---------------------------------------------------------------------------

#[test]
fn attrs_memo_default_off_and_engagement() {
    let (_t, fs) = mount("main");
    // Unarmed: reads never populate the memo.
    let _ = read_file(&fs, "/hello.txt").unwrap();
    let e = lp(&fs, "/hello.txt").unwrap();
    fs.getattr(&ctx(), e.inode, None).unwrap();
    fs.forget(&ctx(), e.inode, 1);
    assert_eq!(fs.attrs_memo_len_for_test(), 0, "unset AGENTVFS_ATTRS_MEMO must not memo");
}

#[test]
fn attrs_memo_serves_immutable_and_never_stale() {
    let (_t, mut fs) = mount("main");
    fs.set_attrs_memo_for_test(true);
    write_file(&fs, "/memo.txt", b"v1").unwrap();
    let e = lp(&fs, "/memo.txt").unwrap();
    // First getattr populates (attrs block read); repeats hit the memo.
    fs.getattr(&ctx(), e.inode, None).unwrap();
    let n1 = fs.attrs_memo_len_for_test();
    assert!(n1 >= 1, "first attrs read populates the memo");
    for _ in 0..5 {
        fs.getattr(&ctx(), e.inode, None).unwrap();
    }
    assert_eq!(fs.attrs_memo_len_for_test(), n1, "repeat reads hit, no growth");
    // A chmod mints a NEW block (content-addressed): the memo can never
    // serve the old one for the new hash — staleness is impossible by
    // construction, and this must be visible immediately.
    let mut st = zeroed_stat();
    st.st_mode = 0o640;
    fs.setattr(&ctx(), e.inode, st, None, SetattrValid::MODE).unwrap();
    let (st2, _) = fs.getattr(&ctx(), e.inode, None).unwrap();
    assert_eq!(st2.st_mode & 0o777, 0o640, "mutation mints a new block — memo never stale");
    fs.forget(&ctx(), e.inode, 1);
}

// ---------------------------------------------------------------------------
// Phase 23 — v4 staged commit drops pass 2 (the whole-file re-read)
// ---------------------------------------------------------------------------

#[test]
fn staged_commit_skips_pass2_on_v4_store() {
    // v3 control: pass 2 exists only to derive the legacy stream hash, and
    // it costs one pread_chunk per pack-resident chunk — three for a
    // 2 MiB + 12345 staged write.
    let (_t, fs) = mount("main");
    let content = pattern(2 * CHUNK_SIZE + 12345);
    write_file(&fs, "/f", b"").unwrap();
    let before = fs.object_store().pread_chunk_call_count_for_test();
    pwrite(&fs, "/f", &content, 0).unwrap();
    assert_eq!(
        fs.object_store().pread_chunk_call_count_for_test() - before,
        3,
        "v3 pass 2 re-reads every chunk"
    );
    assert_eq!(tree_blob_hash(&fs, "/f"), whole_blob_hash(&content));

    // v4: the spliced chunk list IS the key — a staged commit performs
    // zero pread_chunk calls, the content reads back identical, and the
    // entry names the manifest-body hash derived from the chunk list.
    let (_t4, fs4) = mount_v4("main");
    write_file(&fs4, "/f", b"").unwrap();
    let before = fs4.object_store().pread_chunk_call_count_for_test();
    pwrite(&fs4, "/f", &content, 0).unwrap();
    assert_eq!(
        fs4.object_store().pread_chunk_call_count_for_test(),
        before,
        "v4 staged commit performs zero pread_chunk calls (pass 2 skipped)"
    );
    assert_eq!(read_file(&fs4, "/f").unwrap(), content);
    let chunks: Vec<agentvfs::Hash> = content
        .chunks(CHUNK_SIZE)
        .map(|c| {
            let mut body = (c.len() as u64).to_le_bytes().to_vec();
            body.extend_from_slice(c);
            agentvfs::object_hash(b"chunk", &body)
        })
        .collect();
    let mut body = (content.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    for h in &chunks {
        body.extend_from_slice(&h.0);
    }
    assert_eq!(
        tree_blob_hash(&fs4, "/f"),
        agentvfs::object_hash(b"bman", &body),
        "v4 entry names the manifest-body hash"
    );
}

/// p72 A1: NOFLUSH rides read-only opens only, and only when the knob is
/// armed — a RO handle can never dirty, so its close-time FLUSH is a pure
/// round trip; the staged-write drain on writable handles keeps flush.
#[test]
fn open_noflush_ro_flag_policy() {
    let (_tmp, mut fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();

    // Knob off (production default is ON — §4bs re-flip on the p80 fix;
    // pin it off here so the RO knob's policy is measured alone).
    fs.set_no_writeback_for_test(false);
    let (h, opts, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    fs.release(&c, e.inode, 0, h.expect("handle"), false, false, None)
        .unwrap();
    assert!(!opts.contains(OpenOptions::NOFLUSH), "knob off: {opts:?}");

    fs.set_noflush_ro_for_test(true);
    let (h, opts, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    fs.release(&c, e.inode, 0, h.expect("handle"), false, false, None)
        .unwrap();
    assert!(opts.contains(OpenOptions::NOFLUSH), "knob on, RO: {opts:?}");

    let (h, opts, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    fs.release(&c, e.inode, 0, h.expect("handle"), false, false, None)
        .unwrap();
    assert!(
        !opts.contains(OpenOptions::NOFLUSH),
        "knob on, WR must keep flush: {opts:?}"
    );
}

/// p76: the no_writeback bundle NOFLUSHes every open AND create (the
/// kernel honors the flag only without writeback — §4be), and a dirty RW
/// handle's staged drain survives flush never arriving (release drains —
/// vfs.rs release).
#[test]
fn no_writeback_noflush_all_and_release_drains() {
    let (_tmp, mut fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();

    // Knob off (test-constructor posture; production default is ON — §4bs
    // re-flip on the p80 fix — pin it off to measure the off shape):
    // neither access mode carries NOFLUSH.
    fs.set_no_writeback_for_test(false);
    for flags in [libc::O_RDONLY as u32, libc::O_RDWR as u32] {
        let (h, opts, _) = fs.open(&c, e.inode, flags, 0).unwrap();
        fs.release(&c, e.inode, 0, h.expect("handle"), false, false, None)
            .unwrap();
        assert!(!opts.contains(OpenOptions::NOFLUSH), "knob off: {opts:?}");
    }

    fs.set_no_writeback_for_test(true);
    // RO and RW opens both flagged.
    for flags in [libc::O_RDONLY as u32, libc::O_RDWR as u32] {
        let (h, opts, _) = fs.open(&c, e.inode, flags, 0).unwrap();
        fs.release(&c, e.inode, 0, h.expect("handle"), false, false, None)
            .unwrap();
        assert!(opts.contains(OpenOptions::NOFLUSH), "bundle on: {opts:?}");
    }
    // create is flagged too.
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (ce, ch, copts, _) = fs.create(&c, ROOT_ID, &cstr("p76.txt"), args).unwrap();
    assert!(copts.contains(OpenOptions::NOFLUSH), "create: {copts:?}");
    // Write, NO flush, release: the drain rides release.
    let ch = ch.expect("handle");
    let mut r = SliceReader::new(b"p76-drain");
    fs.write(&c, ce.inode, ch, &mut r, 9, 0, None, false, 0, 0)
        .unwrap();
    fs.release(&c, ce.inode, 0, ch, false, false, None).unwrap();
    assert_eq!(read_file(&fs, "/p76.txt").unwrap(), b"p76-drain");
}

/// p80 (§4br): a dirty handle's staged length is visible to getattr BEFORE
/// the drain — read(2) already shadows staged content, so stat must agree
/// on the size. The writethrough (no_writeback) guest revalidates i_size
/// via GETATTR and mmap bounds-checks against it: django's
/// multiprocessing-heap Arena (create → write 64 KiB → mmap) read back
/// size 0 pre-fix → "mmap length is greater than file size" (§4bq).
#[test]
fn getattr_overlays_staged_write_size() {
    let (_tmp, mut fs) = mount("main");
    let c = ctx();
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (ce, ch, _, _) = fs.create(&c, ROOT_ID, &cstr("p80-arena"), args).unwrap();
    let ch = ch.expect("handle");
    let (st, _) = fs.getattr(&c, ce.inode, None).unwrap();
    assert_eq!(st.st_size, 0, "fresh create");

    let data = vec![0u8; 65536];
    let mut r = SliceReader::new(&data[..]);
    fs.write(&c, ce.inode, ch, &mut r, 65536, 0, None, false, 0, 0)
        .unwrap();
    let (st, _) = fs.getattr(&c, ce.inode, None).unwrap();
    assert_eq!(st.st_size, 65536, "staged length visible pre-drain");
    assert_eq!(st.st_blocks, 128, "blocks track the overlaid size");

    // The Arena shape: unlink the name, then mmap the open fd — the
    // deleted-open node's getattr must still see the staged length.
    fs.unlink(&c, ROOT_ID, &cstr("p80-arena")).unwrap();
    let (st, _) = fs.getattr(&c, ce.inode, Some(ch)).unwrap();
    assert_eq!(st.st_size, 65536, "deleted-open staged size holds");
    fs.release(&c, ce.inode, 0, ch, false, false, None).unwrap();
}

/// p72 A2: fh==0 readdir (no_opendir negotiated) paginates the root with
/// the handle path's cookie semantics, revalidates the cache across a
/// mutation, and rejects non-dirs.
#[test]
fn fh0_readdir_paginates_and_revalidates() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let mut seen = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdir(&c, ROOT_ID, 0, 0, offset, &mut |de: DirEntry| {
            if batch.len() == 2 {
                return Ok(0); // buffer full: not consumed
            }
            batch.push((de.name.to_vec(), de.offset));
            Ok(1)
        })
        .unwrap();
        if batch.is_empty() {
            break;
        }
        offset = batch.last().unwrap().1;
        seen.extend(batch.into_iter().map(|(n, _)| n));
    }
    seen.sort();
    assert_eq!(seen, entry_names(&dir_entries(&fs, "/").unwrap()));
    // Mutation invalidates the mandatory cache: the next fh0 listing
    // rebuilds and serves it.
    write_file(&fs, "/fh0-new", b"x").unwrap();
    let mut seen2 = Vec::new();
    fs.readdir(&c, ROOT_ID, 0, 0, 0, &mut |de: DirEntry| {
        seen2.push(de.name.to_vec());
        Ok(1)
    })
    .unwrap();
    assert!(seen2.contains(&b"fh0-new".to_vec()));
    // fh0 on a regular file is ENOTDIR.
    let e = lp(&fs, "/hello.txt").unwrap();
    let err = fs
        .readdir(&c, e.inode, 0, 0, 0, &mut |_de| Ok(1))
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
}

/// p81: patch instead of drop — child-set mutations amend the fh0 snapshot
/// cache in place, so the post-mutation listing is EXACT (Phase-4
/// visibility: the created child appears, the removed one is gone, the
/// moved one lists under its new name) AND still a cache HIT.
#[test]
fn fh0_dir_cache_patches_instead_of_dropping() {
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("p81"), 0o755, 0).unwrap();
    let d = lp(&fs, "/p81").unwrap();
    let list = |ino: u64| {
        let mut names = Vec::new();
        fs.readdir(&c, ino, 0, 0, 0, &mut |de: DirEntry| {
            names.push(de.name.to_vec());
            Ok(1)
        })
        .unwrap();
        names.sort();
        names
    };
    write_file(&fs, "/p81/a", b"a").unwrap();
    let hits0 = fs.dir_cache_hit_count_for_test();

    // Warm: the first listing builds (a miss), the second hits.
    assert_eq!(list(d.inode), vec![b"a".to_vec()]);
    assert_eq!(fs.dir_cache_hit_count_for_test(), hits0, "first listing builds");
    assert_eq!(list(d.inode), vec![b"a".to_vec()]);
    assert_eq!(fs.dir_cache_hit_count_for_test(), hits0 + 1);

    // Create patches the slot: the new child is visible, still a hit.
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (be, bh, _, _) = fs.create(&c, d.inode, &cstr("b"), args).unwrap();
    fs.release(&c, be.inode, 0, bh.expect("handle"), false, false, None)
        .unwrap();
    assert_eq!(list(d.inode), vec![b"a".to_vec(), b"b".to_vec()]);
    assert_eq!(
        fs.dir_cache_hit_count_for_test(),
        hits0 + 2,
        "create patches, not drops"
    );

    // Unlink patches it out: gone, still a hit.
    fs.unlink(&c, d.inode, &cstr("a")).unwrap();
    assert_eq!(list(d.inode), vec![b"b".to_vec()]);
    assert_eq!(
        fs.dir_cache_hit_count_for_test(),
        hits0 + 3,
        "unlink patches, not drops"
    );

    // Same-dir rename: the child moves under the new name, still a hit.
    fs.rename(&c, d.inode, &cstr("b"), d.inode, &cstr("c"), 0)
        .unwrap();
    assert_eq!(list(d.inode), vec![b"c".to_vec()]);
    assert_eq!(
        fs.dir_cache_hit_count_for_test(),
        hits0 + 4,
        "rename patches, not drops"
    );

    // Cross-dir rename + rename-over: warm a second dir, move into it,
    // then replace its occupant — every listing stays exact and cached.
    fs.mkdir(&c, ROOT_ID, &cstr("p81x"), 0o755, 0).unwrap();
    let x = lp(&fs, "/p81x").unwrap();
    write_file(&fs, "/p81x/x", b"x").unwrap();
    assert_eq!(list(x.inode), vec![b"x".to_vec()]); // builds
    assert_eq!(list(x.inode), vec![b"x".to_vec()]); // hits
    let hits1 = fs.dir_cache_hit_count_for_test();
    fs.rename(&c, d.inode, &cstr("c"), x.inode, &cstr("c"), 0)
        .unwrap();
    assert_eq!(list(d.inode), Vec::<Vec<u8>>::new());
    assert_eq!(list(x.inode), vec![b"c".to_vec(), b"x".to_vec()]);
    assert_eq!(
        fs.dir_cache_hit_count_for_test(),
        hits1 + 2,
        "both parents patched"
    );
    fs.rename(&c, x.inode, &cstr("c"), x.inode, &cstr("x"), 0)
        .unwrap();
    assert_eq!(list(x.inode), vec![b"x".to_vec()], "rename-over replaces");
    assert_eq!(fs.dir_cache_hit_count_for_test(), hits1 + 3);
}

/// p72 A2: fh==0 readdirplus serves attrs with entries and keeps the
/// plus-ref accounting (one ref per consumed entry, repaid here).
#[test]
fn fh0_readdirplus_serves_attrs_and_balances_refs() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let mut names = Vec::new();
    let mut plus_refs: Vec<u64> = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdirplus(&c, ROOT_ID, 0, 0, offset, &mut |de: DirEntry, e: Entry| {
            if batch.len() == 2 {
                return Ok(0); // not consumed: the fs drops its transient ref
            }
            batch.push((de.name.to_vec(), de.offset, e.inode));
            Ok(1)
        })
        .unwrap();
        if batch.is_empty() {
            break;
        }
        offset = batch.last().unwrap().1;
        names.extend(batch.iter().map(|(n, _, _)| n.clone()));
        plus_refs.extend(batch.into_iter().map(|(_, _, ino)| ino));
    }
    names.sort();
    assert_eq!(names, entry_names(&dir_entries(&fs, "/").unwrap()));
    for ino in plus_refs {
        fs.forget(&c, ino, 1);
    }
}

/// p73 B1: the compound-RO serve returns the whole file (fh 0,
/// content_size == len) byte-for-byte with the stock read path, for both
/// base-backed and WorkingTree (overlay) content; the knob gates ENOSYS.
#[test]
fn compound_ro_serves_whole_file() {
    let (_t, mut fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();

    // Knob off (the `=0` opt-out; default is ON since the §4bf flip):
    // ENOSYS — the guest marks the feature off for the mount.
    fs.set_compound_ro_for_test(false);
    let err = fs.compound_ro(&c, e.inode, 128 * 1024).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOSYS));

    fs.set_compound_ro_for_test(true);
    let want = read_file(&fs, "/hello.txt").unwrap();
    assert!(!want.is_empty());
    let (out, content) = fs.compound_ro(&c, e.inode, 128 * 1024).unwrap();
    assert_eq!(out.open.fh, 0);
    assert_eq!(out.content_size, want.len() as u64);
    assert_eq!(content, want);

    // Overlay (WorkingTree) content compounds byte-for-byte too.
    write_file(&fs, "/compound-new", b"fresh overlay bytes").unwrap();
    let e2 = lp(&fs, "/compound-new").unwrap();
    let (out2, content2) = fs.compound_ro(&c, e2.inode, 128 * 1024).unwrap();
    assert_eq!(out2.open.fh, 0);
    assert_eq!(out2.content_size, content2.len() as u64);
    assert_eq!(content2, b"fresh overlay bytes");
}

/// p73 B1: per-file declines reply EMPTY (content_size 0) so the guest
/// falls back to the stock open — over the guest's folio budget
/// (max_size < i_size) and non-regular inodes.
#[test]
fn compound_ro_decline_policy() {
    let (_t, mut fs) = mount("main");
    fs.set_compound_ro_for_test(true);
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();
    let size = read_file(&fs, "/hello.txt").unwrap().len() as u64;
    assert!(size > 1);

    // The guest's folio budget below our size → decline.
    let (out, content) = fs.compound_ro(&c, e.inode, size - 1).unwrap();
    assert_eq!(out.content_size, 0);
    assert!(content.is_empty());

    // A directory declines (the guest gates S_ISREG; belt and suspenders).
    let (out, content) = fs.compound_ro(&c, ROOT_ID, 128 * 1024).unwrap();
    assert_eq!(out.content_size, 0);
    assert!(content.is_empty());
}

/// p73 B1: the fh-0 compound-handle tails — read serves from the tree/base
/// (the guest's page cache was evicted), flush/fsync/release are no-ops.
#[test]
fn compound_ro_fh0_tails() {
    let (_t, fs) = mount("main");
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();
    let want = read_file(&fs, "/hello.txt").unwrap();

    let mut w = VecWriter::default();
    let n = fs
        .read(&c, e.inode, 0, &mut w, want.len() as u32, 0, None, 0)
        .unwrap();
    assert_eq!(&w.0[..n], &want[..]);

    fs.flush(&c, e.inode, 0, 0).unwrap();
    fs.fsync(&c, e.inode, false, 0).unwrap();
    fs.release(&c, e.inode, 0, 0, false, false, None).unwrap();
}

// ---------------------------------------------------------------------------
// p118 — the notify channel's swap-path consumer
// ---------------------------------------------------------------------------

/// Fake sink: captures every pushed batch (the daemon-side channel's stand-
/// in; the wire bytes are asserted through the shared encoder/decoder).
#[derive(Default)]
struct NotifyCapture {
    batches: std::sync::Mutex<Vec<agentvfs::notify::NotifyBatch>>,
}

impl agentvfs::notify::NotifySink for NotifyCapture {
    fn push(&self, batch: agentvfs::notify::NotifyBatch) {
        self.batches.lock().expect("capture mutex").push(batch);
    }
}

#[test]
/// p118→p124: a delta rollback pushes ONE batch on the default posture —
/// since the p124 coarse-invalidation flip it is the INVALIDATE_ALL coarse
/// escape, not the p118 precise per-path INVAL batch: the precise records
/// proved guest-side-fragile (the guest's apply resolves parents through
/// fuse_ilookup — ilookup5 over the connection's live inode caches — and
/// 103/105 records missed it on the hot /tmp parent: the guest held no
/// inode with that nodeid at apply time (the dentry-identity drift the
/// dig isolated); the +6 ms probe's positive dentry then outlived the
/// no-op). A rollback is a wholesale
/// view change whose honest price is the guest's whole-mount
/// shrink_dcache_sb; the TTL backstop is unchanged beneath it. A
/// disarmed channel builds nothing; an armed channel without a sink
/// drops the coarse batch quietly. The OPS list (replay/pack) is
/// unchanged by the flip. (p125's verb-head early push is opt-in since
/// its A/B washed — see p125_early_push_opt_in.)
fn notify_rollback_emits_invalidation_batch() {
    let (_t, mut fs) = mount("main");
    fs.set_notify_for_test(true);
    // The one-batch assertion is the p124 contract on the DEFAULT posture —
    // pin the p125 early push off explicitly: `p125_early_push_env_default`
    // flips the process env under its lock for one mount() window, and this
    // test does not take that lock (the house pattern's accepted race) —
    // the setter pin makes the assertion race-immune regardless.
    fs.set_notify_early_for_test(false);
    let sink = Arc::new(NotifyCapture::default());
    fs.install_notify_sink(sink.clone(), dark_flag());

    write_file(&fs, "/hello.txt", b"v1\n").unwrap();
    write_file(&fs, "/gone.txt", b"g\n").unwrap();
    let r1 = fs.commit().unwrap();
    let g = lp(&fs, "/gone.txt").unwrap();
    // gen B: modify hello, delete gone — the delta carries both.
    write_file(&fs, "/hello.txt", b"v2\n").unwrap();
    fs.unlink(&ctx(), ROOT_ID, &cstr("gone.txt")).unwrap();
    fs.forget(&ctx(), g.inode, 1);
    fs.commit().unwrap();

    let ops = fs.rollback_with_delta(&r1).unwrap();
    assert_eq!(ops.len(), 2, "hello rewinds, gone is restored: {ops:?}");

    let batches = sink.batches.lock().unwrap();
    assert_eq!(batches.len(), 1, "one batch per swap: {batches:?}");
    assert!(
        batches[0].is_invalidate_all(),
        "the swap batch is the INVALIDATE_ALL coarse escape: {batches:?}"
    );
    assert!(
        batches[0].records().is_empty(),
        "the coarse batch carries no records: {batches:?}"
    );

    // The batch round-trips the §1 wire shape INCLUDING the coarse flag.
    let wire = agentvfs::notify::encode_reply(1, 4096, &batches[0]);
    let dec = agentvfs::notify::decode_reply(&wire).unwrap();
    assert!(dec.batch.is_invalidate_all(), "the flag survives the wire");
    assert!(dec.batch.records().is_empty());

    // The post-swap view is exact regardless of the batch shape: the
    // rollback went BACK TO r1 — hello rewound, gone RESTORED.
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), b"v1\n");
    let gone = lp(&fs, "/gone.txt").unwrap();
    fs.forget(&ctx(), gone.inode, 1);
}

#[test]
/// p125: the opt-in early push adds a SECOND batch at the verb head —
/// [early INVALIDATE_ALL, post-swap INVALIDATE_ALL], both coarse, in
/// order. The A/B washed on pylint-class dcaches (early 331.2 vs late
/// 335.2 ms — the apply-ack covers all delivered batches, so the verb
/// waits out the early shrink anyway): default OFF, the lever stays for
/// the eager-fallback posture where the shrink fits the verb interior.
fn p125_early_push_opt_in() {
    let (_t, mut fs) = mount("main");
    fs.set_notify_for_test(true);
    fs.set_notify_early_for_test(true);
    let sink = Arc::new(NotifyCapture::default());
    fs.install_notify_sink(sink.clone(), dark_flag());

    write_file(&fs, "/hello.txt", b"v1\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/hello.txt", b"v2\n").unwrap();
    fs.commit().unwrap();

    fs.rollback_with_delta(&r1).unwrap();
    let batches = sink.batches.lock().unwrap();
    assert_eq!(
        batches.len(),
        2,
        "early on: the verb-head batch rides ahead of the post-swap one: {batches:?}"
    );
    for (i, b) in batches.iter().enumerate() {
        assert!(b.is_invalidate_all(), "batch {i} is coarse: {batches:?}");
        assert!(b.records().is_empty());
    }
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), b"v1\n");
}

#[test]
/// p125: the early push is env-gated OFF by default at mount (the A/B
/// verdict) and arms through `AGENTVFS_NOTIFY_EARLY=1`.
fn p125_early_push_env_default() {
    let _guard = NOTIFY_ENV_LOCK.lock().unwrap();
    std::env::remove_var("AGENTVFS_NOTIFY_EARLY");
    let (_t, fs) = mount("main");
    assert!(!fs.notify_early_enabled_for_test(), "default OFF (the A/B wash)");

    std::env::set_var("AGENTVFS_NOTIFY_EARLY", "1");
    let (_t2, fs2) = mount("main");
    assert!(fs2.notify_early_enabled_for_test(), "=1 opts in");
    std::env::remove_var("AGENTVFS_NOTIFY_EARLY");
}

/// p120 phase-2 flip: the notify knob reads the process-global env at
/// mount; tests that pin it one way or the other serialize through this
/// per-binary lock (the same pattern as the ZSTD pin's PLAIN_ENV_LOCK in
/// the store binaries).
static NOTIFY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
/// p118: a disarmed channel (knob pinned off — default ON since the p120
/// phase-2 flip, so this test pins `AGENTVFS_NOTIFY=0` explicitly) builds
/// nothing — bit-for-bit the pre-p118 behavior — and an armed channel
/// without an installed sink drops the batch quietly (the TTL backstop
/// covers it).
fn notify_disarmed_or_sinkless_swaps_stay_quiet() {
    let disarmed = {
        let _guard = NOTIFY_ENV_LOCK.lock().unwrap();
        std::env::set_var("AGENTVFS_NOTIFY", "0");
        let m = mount("main");
        std::env::remove_var("AGENTVFS_NOTIFY");
        m
    };
    let (_t, fs) = disarmed;
    let sink = Arc::new(NotifyCapture::default());
    fs.install_notify_sink(sink.clone(), dark_flag());
    write_file(&fs, "/hello.txt", b"v1\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/hello.txt", b"v2\n").unwrap();
    fs.commit().unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    assert!(sink.batches.lock().unwrap().is_empty(), "not armed");

    let (_t, mut fs) = mount("main");
    fs.set_notify_for_test(true);
    write_file(&fs, "/hello.txt", b"v1\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/hello.txt", b"v2\n").unwrap();
    fs.commit().unwrap();
    fs.rollback_with_delta(&r1).unwrap(); // no sink: must not panic
}

#[test]
/// p120 phase-2 flip (2026-10-18): with the knob UNSET the channel is
/// armed by default — a swap builds + pushes its batch through an
/// installed sink — while the TTL lift stays gated on the live flag
/// (dark here, so replies keep the stock 1 s). `=0` opts out.
fn notify_default_on_arms_and_opts_out() {
    let _guard = NOTIFY_ENV_LOCK.lock().unwrap();
    std::env::remove_var("AGENTVFS_NOTIFY");
    let (_t, fs) = mount("main");
    assert!(fs.notify_enabled(), "the flip: armed by default");
    // TTL stays stock while the channel is dark (no parked LISTEN):
    let e = lp(&fs, "/hello.txt").unwrap();
    let (_, attr_timeout) = fs.getattr(&ctx(), e.inode, None).unwrap();
    assert_eq!(attr_timeout, Duration::from_secs(1), "dark channel: stock TTL");
    let sink = Arc::new(NotifyCapture::default());
    fs.install_notify_sink(sink.clone(), dark_flag());
    write_file(&fs, "/flip.txt", b"v1\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/flip.txt", b"v2\n").unwrap();
    fs.commit().unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    assert!(
        !sink.batches.lock().unwrap().is_empty(),
        "armed by default: the swap pushed its batch"
    );
    fs.forget(&ctx(), e.inode, 1);
    // The opt-out:
    std::env::set_var("AGENTVFS_NOTIFY", "0");
    let (_t2, fs2) = mount("main");
    assert!(!fs2.notify_enabled(), "=0 opts out");
    std::env::remove_var("AGENTVFS_NOTIFY");
}

#[test]
/// p118: branch_select's swap pushes the batch too — the ops list is
/// computed against the pre-swap overlay, best-effort.
fn notify_branch_select_emits_invalidation_batch() {
    let (_t, mut fs) = mount("main");
    fs.set_notify_for_test(true);
    let sink = Arc::new(NotifyCapture::default());
    fs.install_notify_sink(sink.clone(), dark_flag());

    write_file(&fs, "/hello.txt", b"main\n").unwrap();
    fs.commit().unwrap();
    fs.branch_create("exp", None).unwrap();
    // Switch to exp; its commits diverge from main.
    fs.branch_select("exp").unwrap();
    sink.batches.lock().unwrap().clear(); // the select's own batch is not the subject here
    write_file(&fs, "/hello.txt", b"exp\n").unwrap();
    write_file(&fs, "/new-on-exp.txt", b"n\n").unwrap();
    fs.commit().unwrap();

    fs.branch_select("main").unwrap();
    let batches = sink.batches.lock().unwrap();
    // p124: the select's swap batch is the INVALIDATE_ALL coarse escape
    // (see notify_rollback_emits_invalidation_batch for the trade).
    assert_eq!(batches.len(), 1, "{batches:?}");
    assert!(
        batches[0].is_invalidate_all(),
        "the select's swap batch is the coarse escape: {batches:?}"
    );
    assert!(batches[0].records().is_empty());
    // The post-swap view is exact regardless of the batch shape.
    assert_eq!(read_file(&fs, "/hello.txt").unwrap(), b"main\n");
    assert!(lp(&fs, "/new-on-exp.txt").is_err());
}

#[test]
fn notify_merge_emits_invalidation_batch() {
    let (_t, mut fs) = mount("main");
    fs.set_notify_for_test(true);
    let sink = Arc::new(NotifyCapture::default());
    fs.install_notify_sink(sink.clone(), dark_flag());

    write_file(&fs, "/shared.txt", b"base").unwrap();
    fs.commit().unwrap();
    fs.branch_create("feature", None).unwrap();
    write_file(&fs, "/ours.txt", b"ours").unwrap();
    fs.commit().unwrap();
    fs.branch_select("feature").unwrap();
    write_file(&fs, "/theirs.txt", b"theirs").unwrap();
    fs.commit().unwrap();
    fs.branch_select("main").unwrap();
    sink.batches.lock().unwrap().clear();

    let plan = fs.merge_plan("feature", "main").unwrap();
    fs.merge_commit(&plan.id).unwrap();
    let batches = sink.batches.lock().unwrap();
    assert_eq!(batches.len(), 1, "one INVALIDATE_ALL per mounted merge: {batches:?}");
    assert!(batches[0].is_invalidate_all());
    assert!(batches[0].records().is_empty());
    assert_eq!(read_file(&fs, "/ours.txt").unwrap(), b"ours");
    assert_eq!(read_file(&fs, "/theirs.txt").unwrap(), b"theirs");
}

#[test]
fn notify_revert_emits_invalidation_batch() {
    let (_t, mut fs) = mount("main");
    fs.set_notify_for_test(true);
    let sink = Arc::new(NotifyCapture::default());
    fs.install_notify_sink(sink.clone(), dark_flag());

    write_file(&fs, "/value.txt", b"a").unwrap();
    let r1 = fs.commit().unwrap();
    let c1 = fs.object_store().read_ref("main").unwrap().unwrap();
    write_file(&fs, "/value.txt", b"b").unwrap();
    fs.commit().unwrap();
    let c2 = fs.object_store().read_ref("main").unwrap().unwrap();
    sink.batches.lock().unwrap().clear();

    let reverted = fs.revert(&c1).unwrap();
    assert_eq!(reverted.root, r1);
    assert_eq!(fs.object_store().read_commit(&reverted.commit).unwrap().parents, vec![c2]);
    assert_eq!(read_file(&fs, "/value.txt").unwrap(), b"a");
    let batches = sink.batches.lock().unwrap();
    assert_eq!(batches.len(), 1, "one INVALIDATE_ALL per mounted revert: {batches:?}");
    assert!(batches[0].is_invalidate_all());
    assert!(batches[0].records().is_empty());
}

// ---------------------------------------------------------------------------
// p120 — notify phase 2: the conditional TTL + the ATTR_UPDATE pushes
// ---------------------------------------------------------------------------

use std::time::Duration;
use std::sync::atomic::Ordering as AtomicOrdering;

/// p120 test-side glue: a DARK liveness flag (the p118 swap-path tests
/// ride the knob, not the flag — the pre-p120 posture, and the flag's
/// false default is exactly what production starts at until the first
/// parked listen flips it).
fn dark_flag() -> Arc<std::sync::atomic::AtomicBool> {
    Arc::new(std::sync::atomic::AtomicBool::new(false))
}

/// p120 test-side glue: install a capture sink with a liveness flag the
/// test controls directly (production: the daemon-side channel flips it
/// TRUE at the guest's first parked LISTEN and FALSE at every teardown
/// drain; the test stands in for both edges).
fn install_flagged_sink(
    fs: &AgentVfs,
    sink: &Arc<NotifyCapture>,
) -> Arc<std::sync::atomic::AtomicBool> {
    let live = Arc::new(std::sync::atomic::AtomicBool::new(false));
    fs.install_notify_sink(sink.clone(), live.clone());
    live
}

/// Bounded wait for the capture sink to hold `want` batches: the p120
/// flusher fires within a cadence tick or on a kick — poll instead of
/// sleeping any fixed multiple of the tick (no flake territory).
fn wait_for_batches(
    sink: &NotifyCapture,
    want: usize,
    deadline_ms: u64,
) -> Vec<agentvfs::notify::NotifyBatch> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(deadline_ms);
    loop {
        let batches = sink.batches.lock().expect("capture mutex").clone();
        if batches.len() >= want {
            return batches;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "flusher never delivered {want} batch(es)"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
/// p120: the DARK envelope — flag never set (no LISTEN ever parked):
/// every reply shape keeps the CONFIGURED 1 s timeouts byte-identical,
/// and mutations do zero push work (the offer counter proves the offer
/// path exits before any attr computation; the sink stays silent).
fn p120_dark_channel_keeps_stock_ttls_and_pushes_nothing() {
    let (_t, fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let _flag = install_flagged_sink(&fs, &sink);
    let c = ctx();

    let e = lp(&fs, "/hello.txt").unwrap();
    let (_, attr_timeout) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(attr_timeout, Duration::from_secs(1), "stock attr TTL");
    let ent = fs.lookup(&c, ROOT_ID, &cstr("p120-no-such-file")).unwrap();
    assert_eq!(ent.inode, 0);
    assert_eq!(ent.entry_timeout, Duration::from_secs(1), "stock negative TTL");
    fs.forget(&c, e.inode, 1);

    // Mutations across the push-site set: zero offers, zero batches.
    write_file(&fs, "/p120-dark.txt", b"x").unwrap();
    fs.mkdir(&c, ROOT_ID, &cstr("p120-dark-dir"), 0o755, 0).unwrap();
    fs.unlink(&c, ROOT_ID, &cstr("p120-dark.txt")).unwrap();
    fs.rmdir(&c, ROOT_ID, &cstr("p120-dark-dir")).unwrap();
    assert_eq!(
        fs.attr_update_offer_count_for_test(),
        0,
        "dark offer path computes nothing"
    );
    assert!(sink.batches.lock().unwrap().is_empty());
}

#[test]
/// p120: the safety case the conditional is FOR — a notify-armed daemon
/// (knob on, INIT bit advertised) against a stock guest: no LISTEN is
/// ever parked, the flag stays false, and behavior is byte-identical —
/// stock TTLs, no pushes.
fn p120_armed_knob_without_a_park_stays_dark() {
    let (_t, mut fs) = mount("main");
    fs.set_notify_for_test(true);
    let sink = Arc::new(NotifyCapture::default());
    let _flag = install_flagged_sink(&fs, &sink);
    write_file(&fs, "/p120-stock.txt", b"x").unwrap();
    assert_eq!(fs.attr_update_offer_count_for_test(), 0);
    assert!(sink.batches.lock().unwrap().is_empty());
    let e = lp(&fs, "/hello.txt").unwrap();
    let (_, attr_timeout) = fs.getattr(&ctx(), e.inode, None).unwrap();
    assert_eq!(attr_timeout, Duration::from_secs(1), "stock guest keeps 1.0 s");
    fs.forget(&ctx(), e.inode, 1);
}

#[test]
/// p120: the conditional TTL — armed ONLY by the liveness flag (never
/// the knob): the live lift rides max(configured, 30 s) on every reply
/// shape (getattr, lookup entry, negative dentry), and the flag DROPPING
/// (the teardown backstop) returns every reply to the configured values
/// immediately.
fn p120_ttl_lives_and_dies_with_the_flag() {
    let (_t, fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();

    let (_, dark) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(dark, Duration::from_secs(1));
    flag.store(true, AtomicOrdering::Release); // the first parked listen's edge
    let (_, lifted) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(lifted, Duration::from_secs(30), "live: the 30 s floor");
    let neg = fs.lookup(&c, ROOT_ID, &cstr("p120-no-such-file")).unwrap();
    assert_eq!(neg.inode, 0);
    assert_eq!(neg.entry_timeout, Duration::from_secs(30), "negatives lift too");
    let ent = fs.lookup(&c, ROOT_ID, &cstr("hello.txt")).unwrap();
    assert_eq!(ent.entry_timeout, Duration::from_secs(30));
    assert_eq!(ent.attr_timeout, Duration::from_secs(30));
    flag.store(false, AtomicOrdering::Release); // the teardown drain's edge
    let (_, dropped) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(dropped, Duration::from_secs(1), "torn-down channel: stock TTL");
    fs.forget(&c, e.inode, 1);
    fs.forget(&c, ent.inode, 1);
}

#[test]
/// p120: the lift is max(configured, 30 s) in BOTH directions — a 60 s
/// entry config keeps its larger value; a 0.5 s attr config lifts to
/// the floor. Never a lowering, never a knob-decided lift.
fn p120_ttl_floor_is_a_max_not_an_override() {
    let (_t, fs) = mount_timeouts("main", 60.0, 0.5);
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    let c = ctx();
    let e = lp(&fs, "/hello.txt").unwrap();
    flag.store(true, AtomicOrdering::Release);
    let (_, attr) = fs.getattr(&c, e.inode, None).unwrap();
    assert_eq!(attr, Duration::from_secs(30), "0.5 s config lifts to the floor");
    let ent = fs.lookup(&c, ROOT_ID, &cstr("hello.txt")).unwrap();
    assert_eq!(ent.entry_timeout, Duration::from_secs(60), "60 s config kept");
    fs.forget(&c, e.inode, 1);
    fs.forget(&c, ent.inode, 1);
}

#[test]
/// p120: on a LIVE channel every child-LIST mutation offers the parent
/// dir's fresh attr; one kick drains ONE batch with ONE ATTR_UPDATE per
/// parent (the coalescing window's dedup — two creates in one dir are
/// one record, carrying the LATEST attr), the record round-trips the
/// shared wire codec, and its content agrees with a fresh getattr of
/// the parent.
fn p120_live_mutations_push_deduped_fresh_parent_attrs() {
    use agentvfs::notify::NotifyRecord;
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, AtomicOrdering::Release);
    // Pin the cadence beyond the test's timescale: the ONLY flush is the
    // explicit kick, so the buffer provably holds BOTH offers at drain
    // time (the dedup under test).
    fs.set_notify_flush_ms_for_test(3_600_000);
    let c = ctx();

    write_file(&fs, "/p120-a.txt", b"a").unwrap();
    write_file(&fs, "/p120-b.txt", b"bb").unwrap();
    assert_eq!(fs.attr_update_offer_count_for_test(), 2, "both offers counted");
    fs.notify_attr_flush_kick_for_test();
    let batches = wait_for_batches(&sink, 1, 2000);
    assert_eq!(batches.len(), 1, "one batch per drain");
    let records = batches[0].records();
    assert_eq!(records.len(), 1, "per-parent dedup inside the window");
    match &records[0] {
        NotifyRecord::AttrUpdate {
            nodeid,
            attr,
            ttl_secs,
        } => {
            assert_eq!(*nodeid, ROOT_ID);
            assert_eq!(attr.ino, ROOT_ID);
            // The record carries the daemon's TTL choice for the
            // refreshed cache entry: offers are live-gated, so it is the
            // lifted backstop (default 1 s config, live → 30 s).
            assert_eq!(*ttl_secs, 30, "the pushed entry rides the lifted TTL");
            // Freshness: the pushed attr is the parent's CURRENT reply-
            // shape attr — exactly what a getattr for the same node
            // answers right now (mode/nlink/size/times, the fields the
            // guest's cached fuse_attr stores).
            let (st, _) = fs.getattr(&c, ROOT_ID, None).unwrap();
            assert_eq!(attr.mode, st.st_mode);
            assert_eq!(attr.nlink, st.st_nlink as u32);
            assert_eq!(attr.size, st.st_size as u64);
            assert_eq!(attr.mtime, st.st_mtime as u64);
            assert_eq!(attr.mtimensec, st.st_mtime_nsec as u32);
            assert_eq!(attr.uid, st.st_uid);
            assert_eq!(attr.gid, st.st_gid);
        }
        other => panic!("expected ATTR_UPDATE, got {other:?}"),
    }
    // The batch round-trips the wire codec (kind 3 framing included).
    let wire = agentvfs::notify::encode_reply(1, 4096, &batches[0]);
    let dec = agentvfs::notify::decode_reply(&wire).unwrap();
    assert_eq!(dec.batch.records(), records);
}

#[test]
/// p120: rename touches BOTH parents when they differ — the moved-out
/// side and the moved-in side each land a record (the same-dir rename
/// dedups to one; the offer loop covers it).
fn p120_rename_pushes_both_parents() {
    use agentvfs::notify::NotifyRecord;
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, AtomicOrdering::Release);
    fs.set_notify_flush_ms_for_test(3_600_000);
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("p120-r-a"), 0o755, 0).unwrap();
    fs.mkdir(&c, ROOT_ID, &cstr("p120-r-b"), 0o755, 0).unwrap();
    write_file(&fs, "/p120-r-a/f", b"f").unwrap();
    let ea = lp(&fs, "/p120-r-a").unwrap();
    let eb = lp(&fs, "/p120-r-b").unwrap();
    fs.rename(&c, ea.inode, &cstr("f"), eb.inode, &cstr("g"), 0).unwrap();
    fs.notify_attr_flush_kick_for_test();
    // 5000: the full-binary run grew (p123/p124 notify tests each spawn a
    // flusher thread); the 2000 ms deadline flaked once under that load.
    let batches = wait_for_batches(&sink, 1, 5000);
    let mut parents: Vec<u64> = batches[0]
        .records()
        .iter()
        .map(|r| match r {
            NotifyRecord::AttrUpdate { nodeid, .. } => *nodeid,
            other => panic!("only ATTR_UPDATE records here: {other:?}"),
        })
        .collect();
    parents.sort();
    let mut want = vec![ROOT_ID, ea.inode, eb.inode];
    want.sort();
    assert_eq!(
        parents, want,
        // The mkdirs offered the root (deduped), the create offered a,
        // the rename refreshed a and added b.
        "both parents when they differ"
    );
    fs.forget(&c, ea.inode, 1);
    fs.forget(&c, eb.inode, 1);
}

#[test]
/// p120: the 64-distinct-parent bound flushes EARLY — with the cadence
/// pinned beyond the test's timescale, the offering mutator itself
/// drains at the bound (a buffer limit, not a storm valve), and the
/// kicked drain afterwards clears the remainder.
fn p120_parent_cap_flushes_early_without_a_tick() {
    use agentvfs::notify::NotifyRecord;
    let (_t, mut fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, AtomicOrdering::Release);
    fs.set_notify_flush_ms_for_test(3_600_000);
    let c = ctx();
    // The mkdirs all offer the root (deduped to one buffer entry); the
    // creates offer 64 distinct dirs — the 64th distinct insert (create
    // #63) crosses the bound and flushes in the mutator's own thread.
    for i in 0..64 {
        fs.mkdir(&c, ROOT_ID, &cstr(&format!("p120-cap-d{i}")), 0o755, 0)
            .unwrap();
    }
    for i in 0..64 {
        write_file(&fs, &format!("/p120-cap-d{i}/f{i}"), b"x").unwrap();
    }
    let batches = wait_for_batches(&sink, 1, 2000);
    assert_eq!(batches[0].records().len(), 64, "the bound: one record per parent");
    assert!(batches[0]
        .records()
        .iter()
        .all(|r| matches!(r, NotifyRecord::AttrUpdate { .. })));
    fs.notify_attr_flush_kick_for_test();
    let batches = wait_for_batches(&sink, 2, 2000);
    assert_eq!(batches[1].records().len(), 1, "the d63 create sat for the kick");
}

#[test]
/// p120: the 2 ms cadence flusher — default cadence, NO kick, NO cap:
/// a lone mutation lands at the sink within a bounded wait, purely on
/// the flusher thread's tick.
fn p120_cadence_flusher_flushes_without_help() {
    let (_t, fs) = mount("main");
    let sink = Arc::new(NotifyCapture::default());
    let flag = install_flagged_sink(&fs, &sink);
    flag.store(true, AtomicOrdering::Release);
    write_file(&fs, "/p120-tick.txt", b"x").unwrap();
    let batches = wait_for_batches(&sink, 1, 5000);
    assert_eq!(batches[0].records().len(), 1);
}

#[test]
/// p123 (2026-10-19): the p120 premise is INTENTIONALLY INVERTED by the
/// write-visibility fix — a child-LIST mutation RESTAMPS the parent dir's
/// mtime/ctime (moves forward), and a second mutation restamps strictly
/// monotonically (>= previous + 1 ns; same-second hits carry +1 ns inside
/// restamp_dir's guard). Why the inversion: the guest's readdir cache is
/// mtime-keyed (FOPEN_CACHE_DIR is default-granted on no-opendir mounts
/// and fuse_readdir_cached re-reads only on an mtime/iversion change), so
/// the old never-restamped parent served stale listings indefinitely —
/// the p123 bug record (pip's rc=0 install stayed invisible to
/// `ls site-packages` while the committed CAS content was correct). The
/// p120 narrows that remain true are kept: nlink and size don't move with
/// children, and the single stamp serves mtime/atime/ctime (overlay_stat's
/// rule).
fn p123_child_mutation_restamps_parent_dir_mtime() {
    let (_t, fs) = mount("main");
    let c = ctx();
    fs.mkdir(&c, ROOT_ID, &cstr("p123-restamp"), 0o755, 0).unwrap();
    let d = lp(&fs, "/p123-restamp").unwrap();
    let before = fs.getattr(&c, d.inode, None).unwrap().0;
    write_file(&fs, "/p123-restamp/f", b"x").unwrap();
    let after1 = fs.getattr(&c, d.inode, None).unwrap().0;
    let t0 = (before.st_mtime, before.st_mtime_nsec);
    let t1 = (after1.st_mtime, after1.st_mtime_nsec);
    assert!(
        t1 > t0,
        "a child create must move the parent dir's mtime forward ({t0:?} -> {t1:?})"
    );
    write_file(&fs, "/p123-restamp/g", b"yy").unwrap();
    let after2 = fs.getattr(&c, d.inode, None).unwrap().0;
    let t2 = (after2.st_mtime, after2.st_mtime_nsec);
    assert!(
        t2 >= (t1.0, t1.1 + 1),
        "the second restamp is strictly monotonic ({t1:?} -> {t2:?})"
    );
    // The single stamp serves ctime too (overlay_stat's mtime=ctime rule).
    assert_eq!(after2.st_ctime, after2.st_mtime);
    assert_eq!(after2.st_ctime_nsec, after2.st_mtime_nsec);
    // The p120 narrows still hold: nlink and size don't track children.
    assert_eq!(before.st_nlink, after2.st_nlink);
    assert_eq!(before.st_size, after2.st_size);
    fs.forget(&c, d.inode, 1);
}

#[test]
/// The narrowed pre-swap probe (live-Merkle arm): a STAGED-ONLY writer —
/// open + write, never flushed, so the WT delta stays empty and the sparse
/// diff comes back empty — must STILL be probed (the swap drops its staged
/// state and attr_for overlays the staged length): the shrink window arms
/// and the stale-offset write collapses, exactly as the committed-change
/// class. The unchanged sibling file is never probed (the initial probe
/// count is 1, not the full live-node scan).
fn rollback_merkle_staged_only_writer_still_collapses() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    write_file(&fs, "/keep.txt", b"keep\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    fs.rollback(&r1).expect("head swap roots the base");

    // Staged-only growth: open + write past EOF, NO flush/release — the
    // staged view is 35 bytes; the tree (and the sparse diff) still say 5.
    let c = ctx();
    let (h, _, _) = fs
        .open(&c, ino, libc::O_WRONLY as u32, 0)
        .expect("open log");
    let h = h.expect("handle");
    let mut r = SliceReader::new(b"012345678901234567890123456789".as_slice());
    fs.write(&c, ino, h, &mut r, 30, 5, None, false, 0, 0)
        .expect("staged write");

    let before = fs.pre_swap_size_probe_count_for_test();
    let ops = fs.rollback_with_delta_opts(&r1, false).expect("no-pack rollback");
    assert!(
        ops.is_empty(),
        "the staged write never reached the tree: {ops:?}"
    );
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        1,
        "only the staged-only writer probed; /keep.txt not"
    );
    assert_eq!(fs.rb_merkle_used_for_test(), 1, "the empty-delta walk still used");
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);

    // The stale-offset write (the guest's stale i_size 35) collapses to
    // the rewound end (5) — the window armed from the staged overlay even
    // though the sparse diff never named the file.
    write_at_ino(&fs, ino, 35, b"t10\n");
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\nt10\n");
    fs.release(&c, ino, 0, h, false, false, None).unwrap();
    fs.forget(&c, ino, 1);
}

#[test]
/// The narrowed pre-swap probe's MID-SWAP race, closed by the final check:
/// keep.txt is UNCHANGED and UNSTAGED when the initial probe runs (the
/// sparse diff never names it), then the injectable hook lands its FIRST
/// staged write in the probe→check gap — exactly the writer the initial
/// candidates cannot have seen. The final check (inside the handles hold)
/// must supplement the probe so the shrink window ARMS, and the racer's
/// stale offset must collapse — not merely a probe count.
fn rollback_merkle_final_check_catches_mid_swap_first_write() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    write_file(&fs, "/a.txt", b"seed\n").unwrap();
    write_file(&fs, "/keep.txt", b"keep\n").unwrap();
    let keep_ino = lp(&fs, "/keep.txt").unwrap().inode;
    fs.forget(&ctx(), keep_ino, 1);
    let r1 = fs.commit().unwrap();
    fs.rollback(&r1).expect("head swap roots the base");
    // The sparse diff's one changed path (flushed, committed-pending).
    write_file(&fs, "/a.txt", b"changed\n").unwrap();

    // The mid-swap racer: first staged write on keep.txt (view grows to
    // 25), no flush — nothing in the delta, nothing staged at probe time.
    fs.set_final_probe_hook_for_test(Some(Box::new(move |fs: &AgentVfs| {
        let c = ctx();
        let (h, _, _) = fs
            .open(&c, keep_ino, libc::O_WRONLY as u32, 0)
            .expect("hook open");
        let h = h.expect("hook handle");
        let mut r = SliceReader::new(b"012345678901234567890".as_slice());
        fs.write(&c, keep_ino, h, &mut r, 21, 4, None, false, 0, 0)
            .expect("hook staged write");
    })));

    let before = fs.pre_swap_size_probe_count_for_test();
    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("no-pack rollback");
    fs.set_final_probe_hook_for_test(None);
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        2,
        "initial (a.txt) + final-check supplementary (keep.txt)"
    );
    assert_eq!(fs.rb_merkle_used_for_test(), 1);
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
    assert_eq!(ops.len(), 1, "the mid-swap staged write is not in the delta");
    assert!(ops
        .iter()
        .any(|op| matches!(op, agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/a.txt")));

    // The final check ARMED the window: the racer's stale offset (guest
    // i_size 25) collapses to the rewound end (5) instead of zero-extending.
    write_at_ino(&fs, keep_ino, 25, b"t10\n");
    assert_eq!(read_file_ino(&fs, keep_ino).unwrap(), b"keep\nt10\n");
}

#[test]
/// The final check's delta-diff arm: a NO-HANDLE setattr SIZE on an
/// originally-unchanged path lands in the probe→check gap — no staged
/// trace to scan, so only the current-vs-snapshot delta comparison can
/// name it. The rebuild discards the setattr's uncommitted growth; the
/// window must still arm and collapse the stale offset.
fn rollback_merkle_final_check_catches_mid_swap_setattr_size() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    write_file(&fs, "/a.txt", b"seed\n").unwrap();
    write_file(&fs, "/keep.txt", b"keep\n").unwrap();
    let keep_ino = lp(&fs, "/keep.txt").unwrap().inode;
    fs.forget(&ctx(), keep_ino, 1);
    let r1 = fs.commit().unwrap();
    fs.rollback(&r1).expect("head swap roots the base");
    write_file(&fs, "/a.txt", b"changed\n").unwrap();

    // The racer: no-handle truncate-grow to 100 — the delta changes with
    // no handle anywhere.
    fs.set_final_probe_hook_for_test(Some(Box::new(move |fs: &AgentVfs| {
        let c = ctx();
        let mut st = zeroed_stat();
        st.st_size = 100;
        fs.setattr(&c, keep_ino, st, None, SetattrValid::SIZE)
            .expect("hook setattr SIZE");
    })));

    let before = fs.pre_swap_size_probe_count_for_test();
    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("no-pack rollback");
    fs.set_final_probe_hook_for_test(None);
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        2,
        "initial (a.txt) + final-check supplementary (keep.txt)"
    );
    assert_eq!(ops.len(), 1);
    assert_eq!(fs.rb_merkle_used_for_test(), 1);

    // The setattr's growth rode the swap into the discard: the stale
    // offset (guest i_size 100) collapses to the rewound end (5).
    write_at_ino(&fs, keep_ino, 100, b"t10\n");
    assert_eq!(read_file_ino(&fs, keep_ino).unwrap(), b"keep\nt10\n");
}

#[test]
/// Narrowed no-pack committed-shrink regression: uncommitted overlay
/// growth that went through flush→release (in the WT delta, named by the
/// sparse diff, covered by the INITIAL probe) still arms the shrink
/// window — the stale-offset write collapses, ops non-empty, exactly one
/// initial probe.
fn rollback_merkle_narrowed_shrinks_flushed_growth() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    let r1 = fs.commit().unwrap();
    fs.rollback(&r1).expect("head swap roots the base");
    // Uncommitted growth via flush→release: the delta carries log.txt at
    // 35 bytes; the tree swap rewinds it to 5.
    write_at_ino(&fs, ino, 5, b"012345678901234567890123456789");

    let before = fs.pre_swap_size_probe_count_for_test();
    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("no-pack rollback");
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        1,
        "the flushed growth is a sparse-changed path: initial probe only"
    );
    assert_eq!(fs.rb_merkle_used_for_test(), 1);
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
    assert_eq!(ops.len(), 1);
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\n");

    // The committed-shrink window: the stale offset (i_size 35) collapses.
    write_at_ino(&fs, ino, 35, b"t10\n");
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\nt10\n");
}

#[test]
/// R1: the narrowed arm's identity barrier. rename_file/rename_dir
/// serialize on the IDENTITY lock (not handles), so the final
/// check→rebuild window must hold identity — otherwise a rename planting
/// a delta entry in that gap would be discarded by the rebuild, unseen by
/// the final check. The pre-rebuild hook fires between p124 and
/// `rebuild_working_tree_locked` and proves BOTH ends of that window:
/// identity is still HELD there, and the final check has ALREADY run (the
/// mid-swap racer's supplementary probe is already counted at hook time —
/// impossible if the hook fired at identity acquisition, before the
/// check). The same run pins rollback + shrink-window behavior.
fn rollback_merkle_identity_barrier_spans_final_check_to_rebuild() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(true);
    write_file(&fs, "/a.txt", b"seed\n").unwrap();
    write_file(&fs, "/keep.txt", b"keep\n").unwrap();
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    let keep_ino = lp(&fs, "/keep.txt").unwrap().inode;
    fs.forget(&ctx(), keep_ino, 1);
    let r1 = fs.commit().unwrap();
    fs.rollback(&r1).expect("head swap roots the base");
    // Flushed uncommitted growth on /log.txt: the sparse diff's one
    // changed path.
    let ino = lp(&fs, "/log.txt").unwrap().inode;
    fs.forget(&ctx(), ino, 1);
    write_at_ino(&fs, ino, 5, b"012345678901234567890123456789");

    // The mid-swap racer (final_probe_hook): keep.txt is UNCHANGED and
    // UNSTAGED at probe time; the hook lands its FIRST staged write in
    // the probe→check gap. The pre-rebuild hook then fires between p124
    // and the rebuild and asserts: identity HELD, and the final check's
    // supplement ALREADY counted (2 = a.txt initial + keep.txt final
    // check) — the hook cannot sit at identity acquisition and see that.
    let before = fs.pre_swap_size_probe_count_for_test();
    let before_hook = before;
    fs.set_final_probe_hook_for_test(Some(Box::new(move |fs: &AgentVfs| {
        let c = ctx();
        let (h, _, _) = fs
            .open(&c, keep_ino, libc::O_WRONLY as u32, 0)
            .expect("racer open");
        let h = h.expect("racer handle");
        let mut r = SliceReader::new(b"012345678901234567890".as_slice());
        fs.write(&c, keep_ino, h, &mut r, 21, 4, None, false, 0, 0)
            .expect("racer staged write");
    })));
    let fires = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let fires_h = fires.clone();
    fs.set_pre_rebuild_hook_for_test(Some(Box::new(move |fs: &AgentVfs| {
        fires_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !fs.identity_try_lock_for_test(),
            "identity must be held between the final check and the rebuild"
        );
        assert_eq!(
            fs.pre_swap_size_probe_count_for_test() - before_hook,
            2,
            "the final check ran BEFORE the pre-rebuild hook: its \
             supplementary probe is already counted"
        );
    })));

    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("no-pack rollback");
    fs.set_final_probe_hook_for_test(None);
    fs.set_pre_rebuild_hook_for_test(None);
    assert_eq!(
        fires.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the barrier probe fired exactly once (the narrowed swap)"
    );
    assert_eq!(
        fs.pre_swap_size_probe_count_for_test() - before,
        2,
        "initial (log.txt) + final-check supplement (keep.txt), no more"
    );
    assert_eq!(fs.rb_merkle_used_for_test(), 1);
    assert_eq!(fs.rb_merkle_fallback_for_test(), 0);
    assert_eq!(ops.len(), 1, "the racer's staged write is not in the delta");
    assert!(ops
        .iter()
        .any(|op| matches!(op, agentvfs::tree_delta::DeltaOp::File { path, .. } if path == "/log.txt")));
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\n");
    // the shrink window still arms and collapses under the barrier
    write_at_ino(&fs, ino, 35, b"t10\n");
    assert_eq!(read_file_ino(&fs, ino).unwrap(), b"seed\nt10\n");
}

#[test]
/// The identity barrier (and its hook) is NARROWED-ONLY: the legacy arm
/// probes the full scan and takes no identity lock — the hook never
/// fires there.
fn rollback_legacy_arm_fires_no_identity_barrier_hook() {
    let (_t, mut fs) = mount("main");
    fs.set_rollback_merkle_for_test(false);
    write_file(&fs, "/a.txt", b"seed\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/a.txt", b"changed\n").unwrap();

    let fires = std::sync::atomic::AtomicU64::new(0);
    let fires = std::sync::Arc::new(fires);
    let fires_h = fires.clone();
    fs.set_pre_rebuild_hook_for_test(Some(Box::new(move |_fs: &AgentVfs| {
        fires_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    })));

    let ops = fs
        .rollback_with_delta_opts(&r1, false)
        .expect("legacy rollback");
    fs.set_pre_rebuild_hook_for_test(None);
    assert_eq!(
        fires.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "legacy never enters the narrowed barrier"
    );
    assert_eq!(ops.len(), 1);
    assert_eq!(read_file(&fs, "/a.txt").unwrap(), b"seed\n");
}


// ---------------------------------------------------------------------------
// Phase 3 nested fork: recursive read-only FS parent layers
// ---------------------------------------------------------------------------

/// Legacy JSON (no `parent_stores`) parses with an empty chain and
/// serializes without inventing the field; a nearest-first chain roundtrips
/// in order and the ConfigV2 double-parse still ignores the side key.
#[test]
fn mount_config_parent_stores_roundtrip_and_defaults() {
    let legacy = r#"{ "agentvfs": { "store": "/s", "parent_store": "/p" } }"#;
    let doc: AgentVfsConfigDoc = serde_json::from_str(legacy).expect("legacy doc");
    assert_eq!(doc.agentvfs.parent_store.as_deref(), Some("/p"));
    assert!(doc.agentvfs.parent_stores.is_empty(), "absent chain = empty");
    let reserialized = serde_json::to_string(&doc).expect("serialize legacy");
    assert!(
        !reserialized.contains("parent_stores"),
        "legacy serialization omits the empty chain: {reserialized}"
    );
    let round: AgentVfsConfigDoc = serde_json::from_str(&reserialized).expect("legacy roundtrip");
    assert_eq!(round.agentvfs.parent_store.as_deref(), Some("/p"));
    assert!(round.agentvfs.parent_stores.is_empty());

    let chained = r#"{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "/blobs" } },
  "agentvfs": {
    "store": "/child",
    "parent_store": "/mid",
    "parent_stores": ["/mid", "/root", "/deepest"]
  }
}"#;
    let cfg: ConfigV2 = serde_json::from_str(chained).expect("ConfigV2 ignores side key");
    assert_eq!(cfg.version, 2);
    let doc: AgentVfsConfigDoc = serde_json::from_str(chained).expect("chain doc");
    assert_eq!(doc.agentvfs.parent_store.as_deref(), Some("/mid"));
    assert_eq!(
        doc.agentvfs.parent_stores,
        vec![
            "/mid".to_string(),
            "/root".to_string(),
            "/deepest".to_string()
        ],
        "nearest-first order preserved"
    );
    let json = serde_json::to_string(&doc).expect("serialize chain");
    let round: AgentVfsConfigDoc = serde_json::from_str(&json).expect("chain roundtrip");
    assert_eq!(round.agentvfs.parent_store, doc.agentvfs.parent_store);
    assert_eq!(round.agentvfs.parent_stores, doc.agentvfs.parent_stores);
    assert_eq!(round.agentvfs.store, "/child");
}

/// The bounded ObjectStore helper composes nearest-first read-only parent
/// roots recursively; a miss in the nearer layers falls through all the way
/// to the deepest one, and an object absent everywhere is Missing.
#[test]
fn parent_chain_helper_resolves_nearest_first_with_missing_fallthrough() {
    let tmp = tempfile::tempdir().unwrap();
    let near_dir = tmp.path().join("near");
    let mid_dir = tmp.path().join("mid");
    let deep_dir = tmp.path().join("deep");
    let primary_dir = tmp.path().join("primary");

    let near = pack_store_at(&near_dir);
    let h_near = near.write_blob(b"near-layer object").unwrap();
    checkpoint_store(&near);
    drop(near);
    let mid = pack_store_at(&mid_dir);
    let h_mid = mid.write_blob(b"mid-layer object").unwrap();
    checkpoint_store(&mid);
    drop(mid);
    let deep = pack_store_at(&deep_dir);
    let h_deep = deep.write_blob(b"deep-layer object").unwrap();
    checkpoint_store(&deep);
    drop(deep);

    let empty: Vec<PathBuf> = Vec::new();
    assert!(
        ObjectStore::open_pack_parent_chain_read_only(&primary_dir, &empty)
            .unwrap()
            .is_none(),
        "no parent roots = no chain"
    );

    let chain = ObjectStore::open_pack_parent_chain_read_only(
        &primary_dir,
        &[near_dir.clone(), mid_dir.clone(), deep_dir.clone()],
    )
    .expect("open chain")
    .expect("non-empty chain");
    assert_eq!(chain.read_blob(&h_near).unwrap(), b"near-layer object");
    assert_eq!(chain.read_blob(&h_mid).unwrap(), b"mid-layer object");
    assert_eq!(
        chain.read_blob(&h_deep).unwrap(),
        b"deep-layer object",
        "a miss in the two nearer layers falls through to the deepest"
    );
    assert!(chain.object_exists(&h_deep));
    assert_eq!(chain.object_tag(&h_deep).unwrap(), b"blob");

    let missing = whole_blob_hash(b"absent from every layer");
    let err = chain.read_blob(&missing).unwrap_err();
    assert!(
        matches!(err, CasError::Missing(_)),
        "an object absent from every layer is Missing, got {err:?}"
    );
}

/// Duplicates (including symlink aliases), a primary/parent cycle and an
/// over-deep chain all fail closed with InvalidInput before serving reads.
#[test]
fn parent_chain_helper_fails_closed_on_duplicates_cycles_and_depth() {
    let tmp = tempfile::tempdir().unwrap();
    let mid_dir = tmp.path().join("mid");
    let deep_dir = tmp.path().join("deep");
    for dir in [&mid_dir, &deep_dir] {
        let store = pack_store_at(dir);
        store.write_blob(b"seed").unwrap();
        checkpoint_store(&store);
    }
    let primary = tmp.path().join("primary");

    let err = ObjectStore::open_pack_parent_chain_read_only(
        &primary,
        &[mid_dir.clone(), mid_dir.clone()],
    )
    .err()
    .expect("duplicate parent layer must fail");
    match &err {
        CasError::InvalidInput(message) => assert!(
            message.contains("duplicate"),
            "duplicate message: {message}"
        ),
        other => panic!("expected InvalidInput duplicate, got {other:?}"),
    }

    let mid_link = tmp.path().join("mid-link");
    std::os::unix::fs::symlink(&mid_dir, &mid_link).expect("symlink");
    let err = ObjectStore::open_pack_parent_chain_read_only(
        &primary,
        &[mid_dir.clone(), mid_link.clone()],
    )
    .err()
    .expect("a symlink alias is a duplicate layer");
    match &err {
        CasError::InvalidInput(message) => assert!(
            message.contains("duplicate"),
            "symlink duplicate message: {message}"
        ),
        other => panic!("expected InvalidInput duplicate, got {other:?}"),
    }

    let err =
        ObjectStore::open_pack_parent_chain_read_only(&mid_dir, std::slice::from_ref(&mid_dir))
            .err()
            .expect("a store cannot be its own parent");
    match &err {
        CasError::InvalidInput(message) => assert!(
            message.contains("cycle"),
            "self-parent cycle message: {message}"
        ),
        other => panic!("expected InvalidInput cycle, got {other:?}"),
    }

    let chain = ObjectStore::open_pack_parent_chain_read_only(
        &primary,
        &[mid_dir.clone(), deep_dir.clone()],
    )
    .expect("distinct chain opens")
    .expect("non-empty chain");
    assert!(chain.object_exists(&whole_blob_hash(b"seed")));

    let too_deep: Vec<PathBuf> = (0..=MAX_PACK_PARENT_LAYERS)
        .map(|index| tmp.path().join(format!("layer-{index}")))
        .collect();
    let err = ObjectStore::open_pack_parent_chain_read_only(&primary, &too_deep)
        .err()
        .expect("over-deep chain fails before opening any layer");
    match &err {
        CasError::InvalidInput(message) => assert!(
            message.contains("depth") && message.contains("bound"),
            "depth message: {message}"
        ),
        other => panic!("expected InvalidInput depth, got {other:?}"),
    }
    let at_bound: Vec<PathBuf> = too_deep[..MAX_PACK_PARENT_LAYERS].to_vec();
    let err = ObjectStore::open_pack_parent_chain_read_only(&primary, &at_bound)
        .err()
        .expect("a missing layer still fails the open");
    assert!(
        matches!(err, CasError::Io(_)),
        "the depth bound itself accepts {MAX_PACK_PARENT_LAYERS} layers: {err:?}"
    );
}

/// A corrupt object in a nearer layer stops the read (Corrupt, never a
/// quiet fallthrough to the valid deeper copy); corruption inside a
/// committed layer fails the open itself.
#[test]
fn parent_chain_corrupt_layer_fails_closed_without_fallthrough() {
    use std::os::unix::fs::FileExt;

    let tmp = tempfile::tempdir().unwrap();
    let near_dir = tmp.path().join("near");
    let far_dir = tmp.path().join("far");
    let payload = b"content-addressed payload present in both layers";
    let near = pack_store_at(&near_dir);
    let near_hash = near.write_blob(payload).unwrap();
    let near_other = near.write_blob(b"near-only valid object").unwrap();
    checkpoint_store(&near);
    drop(near);
    let far = pack_store_at(&far_dir);
    let far_hash = far.write_blob(payload).unwrap();
    assert_eq!(near_hash, far_hash, "same content, same object hash");
    let far_only = far.write_blob(b"far-only valid object").unwrap();
    checkpoint_store(&far);
    drop(far);

    let chain = ObjectStore::open_pack_parent_chain_read_only(
        &tmp.path().join("primary"),
        &[near_dir.clone(), far_dir.clone()],
    )
    .expect("open chain")
    .expect("chain");
    assert_eq!(chain.read_blob(&near_hash).unwrap(), payload.as_slice());

    // Corrupt the nearest layer's record tag in place: the object is in its
    // index, so the read hits corrupt data there and must NOT fall through
    // to the valid deepest copy.
    let near_ro = ObjectStore::new_pack_read_only(&near_dir).expect("near read-only");
    let (_, offset, _) = near_ro
        .list_index_entries()
        .unwrap()
        .into_iter()
        .find(|(hash, _, _)| hash == &near_hash)
        .expect("near index entry");
    drop(near_ro);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(near_dir.join(DATA_PACK_FILE))
        .expect("open data.pack for corruption");
    file.write_all_at(b"xxxx", offset + 9).expect("corrupt tag");
    drop(file);
    let err = chain.read_blob(&near_hash).unwrap_err();
    assert!(
        matches!(err, CasError::Corrupt(_)),
        "corrupt nearer layer must stop the read, got {err:?}"
    );
    assert_eq!(
        chain.read_blob(&near_other).unwrap(),
        b"near-only valid object"
    );
    assert_eq!(
        chain.read_blob(&far_only).unwrap(),
        b"far-only valid object"
    );

    // Corruption in a committed parent layer (with its open-time caches in
    // place) also fails closed when read through the chain.
    let bad_dir = tmp.path().join("bad");
    let bad = pack_store_at(&bad_dir);
    let bad_hash = bad.write_blob(b"committed parent object").unwrap();
    checkpoint_store(&bad);
    bad.write_ref("main", &bad_hash).unwrap();
    let (_, bad_offset, _) = bad
        .list_index_entries()
        .unwrap()
        .into_iter()
        .find(|(hash, _, _)| hash == &bad_hash)
        .expect("bad index entry");
    drop(bad);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(bad_dir.join(DATA_PACK_FILE))
        .expect("open bad data.pack");
    file.write_all_at(b"xxxx", bad_offset + 9)
        .expect("corrupt committed tag");
    drop(file);
    let bad_chain =
        ObjectStore::open_pack_parent_chain_read_only(&tmp.path().join("primary"), &[bad_dir])
            .expect("open committed parent")
            .expect("chain");
    let err = bad_chain
        .read_blob(&bad_hash)
        .expect_err("a corrupt committed parent object must fail closed");
    assert!(
        matches!(err, CasError::Corrupt(_)),
        "corrupt committed parent layer must fail closed, got {err:?}"
    );
}

/// Composed read-only parent layers refuse every mutation and keep their
/// backing stores byte-identical; refs stay layer-local.
#[test]
fn parent_chain_is_read_only_and_refuses_mutations() {
    let tmp = tempfile::tempdir().unwrap();
    let near_dir = tmp.path().join("near");
    let far_dir = tmp.path().join("far");
    let near = pack_store_at(&near_dir);
    let h_near = near.write_blob(b"near mutation seed").unwrap();
    near.write_ref("main", &h_near).unwrap();
    checkpoint_store(&near);
    drop(near);
    let far = pack_store_at(&far_dir);
    let h_far = far.write_blob(b"far mutation seed").unwrap();
    far.write_ref("main", &h_far).unwrap();
    far.write_ref("deep", &h_far).unwrap();
    checkpoint_store(&far);
    drop(far);

    let near_bytes = pack_file_bytes(&near_dir);
    let far_bytes = pack_file_bytes(&far_dir);

    let chain = ObjectStore::open_pack_parent_chain_read_only(
        &tmp.path().join("primary"),
        &[near_dir.clone(), far_dir.clone()],
    )
    .expect("open chain")
    .expect("chain");

    // Refs stay layer-local: the chain's ref view is the nearest layer's.
    assert_eq!(chain.read_ref("main").unwrap(), Some(h_near));
    assert_eq!(chain.read_ref("deep").unwrap(), None);

    let fresh = b"mutation attempt through the read-only chain";
    assert!(chain.write_blob(fresh).is_err(), "write_blob must fail");
    assert!(
        chain.write_ref("main", &whole_blob_hash(fresh)).is_err(),
        "write_ref must fail"
    );
    assert!(chain.delete_ref("main").is_err(), "delete_ref must fail");
    assert!(chain.compact().is_err(), "compact must fail");
    assert_eq!(
        pack_file_bytes(&near_dir),
        near_bytes,
        "nearest layer untouched"
    );
    assert_eq!(
        pack_file_bytes(&far_dir),
        far_bytes,
        "deepest layer untouched"
    );

    // A single parent opened read-only also refuses writes.
    let far_ro = ObjectStore::new_pack_read_only(&far_dir).expect("read-only parent");
    assert!(far_ro.write_blob(fresh).is_err());
    assert!(far_ro.write_ref("main", &h_far).is_err());
    assert!(far_ro.delete_ref("deep").is_err());
    assert_eq!(pack_file_bytes(&far_dir), far_bytes);
}

/// Three-layer FS object resolution through a mounted grandchild
/// (writable child over [middle, grandparent]) plus nearest-layer
/// precedence, child-local refs, read-only parent immutability and a
/// read-only `new_view` over the same chain.
#[test]
fn layered_mount_three_layer_resolution_precedence_and_view() {
    let tmp = tempfile::tempdir().unwrap();
    let gp_dir = tmp.path().join("gp");
    let mid_dir = tmp.path().join("mid");
    let child_dir = tmp.path().join("child");

    let gp = mount_at(&gp_dir, &tmp.path().join("cache-gp"), "main");
    write_file(&gp, "/root.txt", b"grandparent-root").unwrap();
    write_file(&gp, "/grandparent-only.txt", b"grandparent-only").unwrap();
    write_file(&gp, "/etc/issue", b"grandparent-issue").unwrap();
    let root_gp = gp.commit().unwrap();

    // Middle forks over the grandparent via the legacy single parent_store.
    let mid = mount_parent(&mid_dir, &gp_dir, &tmp.path().join("cache-mid"), "main");
    mid.rollback(&root_gp).unwrap();
    assert_eq!(read_file(&mid, "/root.txt").unwrap(), b"grandparent-root");
    write_file(&mid, "/mid.txt", b"middle-file").unwrap();
    write_file(&mid, "/etc/issue", b"middle-issue").unwrap();
    let root_mid = mid.commit().unwrap();
    assert_ne!(root_mid, root_gp);

    let gp_bytes = pack_file_bytes(&gp_dir);
    let mid_bytes = pack_file_bytes(&mid_dir);

    // Grandchild mounts over the full nearest-first chain [middle, grandparent].
    let chain = vec![mid_dir.clone(), gp_dir.clone()];
    let child = mount_layered_with(
        &child_dir,
        &tmp.path().join("cache-child"),
        "main",
        None,
        &chain,
    )
    .expect("grandchild mount over chain");
    child.rollback(&root_mid).unwrap();

    // Three-layer FS object resolution: middle tree/blobs, grandparent
    // tree/blobs (only in the deepest store), and the RAFS base.
    assert_eq!(read_file(&child, "/root.txt").unwrap(), b"grandparent-root");
    assert_eq!(
        read_file(&child, "/grandparent-only.txt").unwrap(),
        b"grandparent-only"
    );
    assert_eq!(read_file(&child, "/mid.txt").unwrap(), b"middle-file");
    assert_eq!(read_file(&child, "/hello.txt").unwrap(), HELLO_CONTENT);
    // Nearest-layer precedence: middle's /etc/issue shadows grandparent's.
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"middle-issue");

    // Child-local writes shadow every parent layer and stay child-local.
    write_file(&child, "/etc/issue", b"child-issue").unwrap();
    write_file(&child, "/child.txt", b"child-only").unwrap();
    let root_child = child.commit().unwrap();
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"child-issue");
    assert_eq!(read_file(&child, "/root.txt").unwrap(), b"grandparent-root");
    assert_eq!(read_file(&child, "/mid.txt").unwrap(), b"middle-file");

    // Read-only parents are byte-identical after the child mount, writes
    // and commit; their refs and content are untouched.
    assert_eq!(
        pack_file_bytes(&gp_dir),
        gp_bytes,
        "grandparent store untouched"
    );
    assert_eq!(
        pack_file_bytes(&mid_dir),
        mid_bytes,
        "middle store untouched"
    );
    assert_eq!(read_ref_tree(&gp, "main"), Some(root_gp));
    assert_eq!(read_ref_tree(&mid, "main"), Some(root_mid));
    assert_eq!(read_ref_tree(&child, "main"), Some(root_child));

    // Read-only parent handles refuse mutations outright.
    let mid_ro = ObjectStore::new_pack_read_only(&mid_dir).expect("mid read-only");
    assert!(mid_ro.write_blob(b"parent-mutation-attempt").is_err());
    assert!(mid_ro.write_ref("main", &root_mid).is_err());
    assert!(mid_ro.compact().is_err());
    drop(mid_ro);

    drop(child);

    // new_view over the same chain sees all three layers from the child root.
    let f = fixture();
    let (view_cfg, view_rafs) = layered_mount_parts(
        &tmp.path().join("cache-view"),
        &child_dir,
        "main",
        Some(&mid_dir),
        &chain,
    );
    let view = AgentVfs::new_view(&view_cfg, view_rafs, &f.bootstrap, &root_child)
        .expect("new_view over chain");
    assert_eq!(read_file(&view, "/root.txt").unwrap(), b"grandparent-root");
    assert_eq!(
        read_file(&view, "/grandparent-only.txt").unwrap(),
        b"grandparent-only"
    );
    assert_eq!(read_file(&view, "/mid.txt").unwrap(), b"middle-file");
    assert_eq!(read_file(&view, "/etc/issue").unwrap(), b"child-issue");
    assert_eq!(read_file(&view, "/hello.txt").unwrap(), HELLO_CONTENT);
    assert!(
        view.object_store().write_blob(b"view-write-attempt").is_err(),
        "new_view's store chain is read-only"
    );
    drop(view);

    // The view at the middle root resolves its grandparent layer too and
    // hides later child-local paths.
    let (view_cfg, view_rafs) = layered_mount_parts(
        &tmp.path().join("cache-view-mid"),
        &child_dir,
        "main",
        None,
        &chain,
    );
    let view_mid = AgentVfs::new_view(&view_cfg, view_rafs, &f.bootstrap, &root_mid)
        .expect("new_view at middle root over chain");
    assert_eq!(
        read_file(&view_mid, "/root.txt").unwrap(),
        b"grandparent-root"
    );
    assert_eq!(read_file(&view_mid, "/etc/issue").unwrap(), b"middle-issue");
    let err = lp(&view_mid, "/child.txt").expect_err("child-local path absent at middle root");
    assert_eq!(errno(&err), libc::ENOENT);
}

/// `parent_store` and `parent_stores` must agree on the direct parent;
/// disagreement, duplicates, a primary/parent cycle, an empty entry and an
/// over-deep chain all fail closed at mount, while both-field agreement and
/// a chain-only config both resolve the full chain.
#[test]
fn layered_mount_parent_store_chain_agreement_and_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let gp_dir = tmp.path().join("gp");
    let mid_dir = tmp.path().join("mid");
    let gp = mount_at(&gp_dir, &tmp.path().join("cache-gp"), "main");
    write_file(&gp, "/root.txt", b"gp-root").unwrap();
    let root_gp = gp.commit().unwrap();
    let mid = mount_parent(&mid_dir, &gp_dir, &tmp.path().join("cache-mid"), "main");
    mid.rollback(&root_gp).unwrap();
    write_file(&mid, "/mid.txt", b"mid-file").unwrap();
    let root_mid = mid.commit().unwrap();
    let chain = vec![mid_dir.clone(), gp_dir.clone()];

    // Direct parent agreeing with the nearest chain entry mounts and reads
    // through the whole chain.
    let both_dir = tmp.path().join("both");
    let both = mount_layered_with(
        &both_dir,
        &tmp.path().join("cache-both"),
        "main",
        Some(&mid_dir),
        &chain,
    )
    .expect("agreed parent_store + parent_stores");
    both.rollback(&root_mid).unwrap();
    assert_eq!(read_file(&both, "/root.txt").unwrap(), b"gp-root");
    assert_eq!(read_file(&both, "/mid.txt").unwrap(), b"mid-file");

    // Disagreement between direct parent and the nearest chain entry fails.
    let err = mount_layered_with(
        &tmp.path().join("mismatch"),
        &tmp.path().join("cache-mismatch"),
        "main",
        Some(&gp_dir),
        &chain,
    )
    .err()
    .expect("parent_store != parent_stores[0] must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    let err = mount_layered_with(
        &tmp.path().join("mismatch-order"),
        &tmp.path().join("cache-mismatch-order"),
        "main",
        Some(&mid_dir),
        &[gp_dir.clone(), mid_dir.clone()],
    )
    .err()
    .expect("reversed chain disagrees with the direct parent");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    let (bad_cfg, bad_rafs) = layered_mount_parts(
        &tmp.path().join("cache-view-mismatch"),
        &tmp.path().join("mismatch-view"),
        "main",
        Some(&gp_dir),
        &chain,
    );
    let err = AgentVfs::new_view(&bad_cfg, bad_rafs, &fixture().bootstrap, &root_mid)
        .err()
        .expect("new_view must refuse a mismatched config too");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

    // Duplicate, primary-cycle, empty and over-deep chains fail at mount.
    let err = mount_layered_with(
        &tmp.path().join("dup"),
        &tmp.path().join("cache-dup"),
        "main",
        None,
        &[mid_dir.clone(), mid_dir.clone()],
    )
    .err()
    .expect("duplicate parent_stores must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    let cycle_dir = tmp.path().join("cycle-child");
    let err = mount_layered_with(
        &cycle_dir,
        &tmp.path().join("cache-cycle"),
        "main",
        None,
        &[cycle_dir.clone(), mid_dir.clone(), gp_dir.clone()],
    )
    .err()
    .expect("the primary store listed as its own parent must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    let err = mount_layered_with(
        &tmp.path().join("empty-entry"),
        &tmp.path().join("cache-empty-entry"),
        "main",
        None,
        &[PathBuf::from("")],
    )
    .err()
    .expect("an empty parent_stores entry must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    let too_deep: Vec<PathBuf> = (0..=MAX_PACK_PARENT_LAYERS)
        .map(|index| tmp.path().join(format!("layer-{index}")))
        .collect();
    let err = mount_layered_with(
        &tmp.path().join("deep"),
        &tmp.path().join("cache-deep"),
        "main",
        None,
        &too_deep,
    )
    .err()
    .expect("an over-deep parent_stores chain must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
}

/// Legacy single-parent configs stay on the unchanged mount/ref/pin path:
/// reads fall through one parent, writes stay child-local and the p112 pin
/// is still created in the direct parent carrying its live head set.
#[test]
fn layered_mount_single_parent_legacy_compat_keeps_pin_behavior() {
    let tmp = tempfile::tempdir().unwrap();
    let parent_dir = tmp.path().join("parent");
    let child_dir = tmp.path().join("child");
    let parent = mount_at(&parent_dir, &tmp.path().join("cache-p"), "main");
    write_file(&parent, "/parent.txt", b"parent-v1").unwrap();
    write_file(&parent, "/etc/issue", b"parent-issue").unwrap();
    let parent_root = parent.commit().unwrap();
    let parent_bytes = pack_file_bytes(&parent_dir);

    let child = mount_parent(
        &child_dir,
        &parent_dir,
        &tmp.path().join("cache-c"),
        "main",
    );
    child.rollback(&parent_root).unwrap();
    assert_eq!(read_file(&child, "/parent.txt").unwrap(), b"parent-v1");
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"parent-issue");
    assert_eq!(read_file(&child, "/hello.txt").unwrap(), HELLO_CONTENT);

    // p112 pin behavior unchanged: the mount pins the parent's live head
    // set under c-<store hash prefix>-<pid>.
    let digest = blake3::hash(child_dir.to_string_lossy().as_bytes()).to_hex();
    let pin_name = format!("c-{}-{}", &digest.as_str()[..16], std::process::id());
    let pin_path = parent_dir.join("pins").join(&pin_name);
    let pin_bytes = std::fs::read(&pin_path).expect("legacy child pin exists");
    let parent_head = parent.object_store().read_ref("main").unwrap().unwrap();
    assert_eq!(
        pin_bytes,
        parent_head.0.to_vec(),
        "pin carries the parent live head set"
    );

    write_file(&child, "/child.txt", b"child-only").unwrap();
    write_file(&child, "/etc/issue", b"child-issue").unwrap();
    let child_root = child.commit().unwrap();
    assert_eq!(read_file(&child, "/etc/issue").unwrap(), b"child-issue");
    assert_eq!(read_file(&child, "/parent.txt").unwrap(), b"parent-v1");
    assert_eq!(read_ref_tree(&parent, "main"), Some(parent_root));
    assert_eq!(read_ref_tree(&child, "main"), Some(child_root));
    assert_eq!(
        pack_file_bytes(&parent_dir),
        parent_bytes,
        "parent data/meta untouched by the child"
    );
}

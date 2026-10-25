//! Rollback pack tests: `rollback_with_delta` assembles every content-
//! carrying delta op's bytes + restore metadata into ONE side buffer, and
//! the FUSE ops serve it SYNTHETICALLY at the reserved root-level name
//! (the reserved inode/handle ids bypass the inode table and handle map).
//! Pure CAS + serving — no debugfs/mke2fs, no block arm. The fixture is
//! the `tests/vfs.rs` shape: a small RAFS base (nydus-image) + per-test
//! pack store.

use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use agentvfs::inode_table::ROOT_ID;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc, RB_PACK_HANDLE, RB_PACK_INO, RB_PACK_NAME};
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, ZeroCopyReader, ZeroCopyWriter,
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

/// Base content of the file the rollback base-restores (the overlay copy
/// is discarded, the RAFS entry re-exposed).
const BASE_CONTENT: &[u8] = b"base-v0\n";

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(|| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src = root.join("src");
        std::fs::create_dir_all(src.join("etc")).expect("mkdir etc");
        std::fs::write(src.join("base.txt"), BASE_CONTENT).expect("write base.txt");
        std::fs::write(src.join("etc/motd"), b"motd\n").expect("write motd");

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

fn config_json(blobs: &Path, cache: &Path, store: &Path) -> String {
    format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main" }}
}}"#,
        blobs.display(),
        cache.display(),
        store.display()
    )
}

fn mount() -> (tempfile::TempDir, AgentVfs) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = tmp.path().join("store");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
    let f = fixture();
    let json = config_json(&f.blobs, &cache, &store);
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    let fs = AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new");
    (tmp, fs)
}

// ---------------------------------------------------------------------------
// ZeroCopyWriter/Reader doubles (tests/vfs.rs shape)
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

/// The reserved pack name as a `CString` for trait lookups.
fn pack_name() -> CString {
    CString::new(RB_PACK_NAME).unwrap()
}

/// Lookup every component of `path` from the root; the CALLER owns one
/// lookup ref on the returned entry.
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

/// Create (or truncate) a file and write `data` through the trait.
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

/// Merged readdir of a directory path: (name, dirent-ino, type) sorted.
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

// ---------------------------------------------------------------------------
// Pack parser (the RB_PACK_NAME wire format, mirrored for assertions)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PackEntry {
    kind: u8,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    content: Vec<u8>,
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.buf.len())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("pack truncated at {}+{} of {}", self.pos, n, self.buf.len()),
                )
            })?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

/// Strict parse: any truncation or trailing garbage fails the test.
/// v2 (Phase 34): "RBPK" + u32 version(2) + the ordered op section
/// (u32 count; per op u8 kind, u16 path_len, path) ahead of the content
/// entries. Returns (ops_in_apply_order, entries_by_path).
#[allow(clippy::type_complexity)] // the mirrored wire shape IS the point
fn parse_pack(buf: &[u8]) -> io::Result<(Vec<(u8, Vec<u8>)>, HashMap<Vec<u8>, PackEntry>)> {
    let mut c = Cursor { buf, pos: 0 };
    let mut ops = Vec::new();
    let mut entries = HashMap::new();
    let head = c.take(4)?;
    if head == b"RBPK" {
        let version = c.u32()?;
        assert_eq!(version, 2, "unknown pack version {version}");
        let op_count = c.u32()?;
        for _ in 0..op_count {
            let kind = c.u8()?;
            let path_len = c.u16()? as usize;
            let path = c.take(path_len)?.to_vec();
            ops.push((kind, path));
        }
    }
    let count = c.u32()?;
    for _ in 0..count {
        let kind = c.u8()?;
        let path_len = c.u16()? as usize;
        let path = c.take(path_len)?.to_vec();
        let mode = c.u32()?;
        let uid = c.u32()?;
        let gid = c.u32()?;
        let mtime_sec = c.i64()?;
        let mtime_nsec = c.u32()?;
        let mut xattrs = Vec::new();
        let xattr_count = c.u16()?;
        for _ in 0..xattr_count {
            let name_len = c.u16()? as usize;
            let name = c.take(name_len)?.to_vec();
            let val_len = c.u32()? as usize;
            let val = c.take(val_len)?.to_vec();
            xattrs.push((name, val));
        }
        let content_len = c.u64()? as usize;
        let content = c.take(content_len)?.to_vec();
        entries.insert(
            path,
            PackEntry {
                kind,
                mode,
                uid,
                gid,
                mtime_sec,
                mtime_nsec,
                xattrs,
                content,
            },
        );
    }
    assert_eq!(c.pos, buf.len(), "pack has trailing bytes");
    Ok((ops, entries))
}

/// Read the whole synthetic pack through the trait's serving path
/// (lookup → getattr → open → sliced reads → flush → release → forget).
fn read_pack_via_trait(fs: &AgentVfs, slice: u32) -> io::Result<Vec<u8>> {
    let c = ctx();
    let e = fs.lookup(&c, ROOT_ID, &pack_name())?;
    assert_eq!(e.inode, RB_PACK_INO, "the pack resolves to the reserved inode");
    let (st, _) = fs.getattr(&c, RB_PACK_INO, None)?;
    assert_eq!(st.st_size, e.attr.st_size, "getattr agrees with the lookup");
    assert_eq!(st.st_mode, libc::S_IFREG | 0o444, "regular file, 0o444");
    assert_eq!(st.st_nlink, 1);
    let total = st.st_size as u64;
    let (h, _, _) = fs.open(&c, RB_PACK_INO, libc::O_RDONLY as u32, 0)?;
    let h = h.expect("pack handle");
    assert_eq!(h, RB_PACK_HANDLE, "the pack opens with the reserved handle");
    let mut out = Vec::new();
    loop {
        let mut w = VecWriter::default();
        let n = fs.read(&c, RB_PACK_INO, h, &mut w, slice, out.len() as u64, None, 0)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&w.0[..n]);
        assert!(out.len() as u64 <= total, "read past the pack end");
        if (n as u32) < slice {
            break;
        }
    }
    // Reads at/past EOF report zero.
    let mut w = VecWriter::default();
    assert_eq!(fs.read(&c, RB_PACK_INO, h, &mut w, 64, total, None, 0)?, 0);
    fs.flush(&c, RB_PACK_INO, h, 0)?;
    fs.release(&c, RB_PACK_INO, 0, h, false, false, None)?;
    fs.forget(&c, RB_PACK_INO, 1); // synthetic: a no-op, must not panic
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The full battery: a delta producing File (overlay + base-restore),
/// Symlink, Mkdir, and Delete ops; the pack assembled with correct content
/// vs the committed blobs and served byte-exact through the trait.
#[test]
fn rb_pack_assembled_and_served() {
    let (_t, fs) = mount();
    let c = ctx();
    // gen A (the rollback target): file + xattr, doomed file, symlink, dir.
    write_file(&fs, "/f.txt", b"v1\n").unwrap();
    let f = lp(&fs, "/f.txt").unwrap();
    fs.setxattr(&c, f.inode, &cstr("user.marker"), b"mk", 0).unwrap();
    fs.forget(&c, f.inode, 1);
    write_file(&fs, "/gone.txt", b"gone\n").unwrap();
    fs.symlink(&c, &cstr("f.txt"), ROOT_ID, &cstr("ln")).unwrap();
    fs.mkdir(&c, ROOT_ID, &cstr("d"), 0o755, 0).unwrap();
    let r1 = fs.commit().unwrap();
    // gen B: modify, delete, re-link, rmdir, create, copy-up a base file.
    write_file(&fs, "/f.txt", b"v2\n").unwrap();
    let g = lp(&fs, "/gone.txt").unwrap();
    fs.unlink(&c, ROOT_ID, &cstr("gone.txt")).unwrap();
    fs.forget(&c, g.inode, 1);
    let l = lp(&fs, "/ln").unwrap();
    fs.unlink(&c, ROOT_ID, &cstr("ln")).unwrap();
    fs.forget(&c, l.inode, 1);
    fs.symlink(&c, &cstr("other"), ROOT_ID, &cstr("ln")).unwrap();
    let d = lp(&fs, "/d").unwrap();
    fs.rmdir(&c, ROOT_ID, &cstr("d")).unwrap();
    fs.forget(&c, d.inode, 1);
    write_file(&fs, "/new.txt", b"new\n").unwrap();
    write_file(&fs, "/base.txt", b"overlay-v1\n").unwrap(); // base copy-up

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
            ("file", "/base.txt"), // base-restore (RAFS provides the path)
            ("mkdir", "/d"),
            ("file", "/f.txt"),
            ("file", "/gone.txt"),
            ("symlink", "/ln"),
        ]
    );

    // -- the pack buffer --------------------------------------------------
    let (gen, data) = fs
        .rb_pack_snapshot_for_test()
        .expect("a content-carrying delta assembles a pack");
    assert_eq!(gen, 1, "the first assembled pack is generation 1");
    let (pack_ops, entries) = parse_pack(&data).expect("pack parses");
    assert_eq!(entries.len(), 5, "delete ops ride no content entry");
    // v2: the op-order section mirrors the delta's apply order exactly
    // (deletes included), with relative paths and the kind bytes.
    let pack_sig: Vec<(u8, &str)> = pack_ops
        .iter()
        .map(|(k, p)| (*k, std::str::from_utf8(p).unwrap()))
        .collect();
    assert_eq!(
        pack_sig,
        vec![
            (3, "new.txt"),  // delete
            (0, "base.txt"), // file (base-restore)
            (2, "d"),        // mkdir
            (0, "f.txt"),    // file
            (0, "gone.txt"), // file
            (1, "ln"),       // symlink
        ],
        "the op section carries the manifest's apply order"
    );

    // The ops were driven with Context::default() (uid/gid 0), so the
    // entries carry 0/0 — the pack must mirror the ENTRY's ownership,
    // never the host process's.

    // Overlay files: the pack content equals the committed blob byte for
    // byte (read through the store, not the serve path).
    for (path, want) in [("/f.txt", &b"v1\n"[..]), ("/gone.txt", &b"gone\n"[..])] {
        let pe = entries
            .get(&path.strip_prefix('/').unwrap().as_bytes().to_vec())
            .unwrap_or_else(|| panic!("pack entry for {path}"));
        assert_eq!(pe.kind, 0, "{path}: file kind");
        assert_eq!(pe.content, want, "{path}: content");
        let entry = fs
            .working_tree()
            .lookup(path.as_bytes())
            .unwrap_or_else(|| panic!("post-rollback entry {path}"));
        let blob = fs.object_store().read_blob(&entry.hash).unwrap();
        assert_eq!(pe.content, blob, "{path}: pack content == committed blob");
        assert_eq!(pe.mode, 0o644, "{path}: permission bits");
        assert_eq!((pe.uid, pe.gid), (0, 0), "{path}: the entry's ownership");
        assert!(pe.mtime_sec > 0, "{path}: mtime carried");
        assert!(pe.mtime_nsec < 1_000_000_000, "{path}: mtime nsec sane");
    }
    // The xattr set rides the pack entry (raw bytes, not hex).
    let pf = entries.get(&b"f.txt".to_vec()).unwrap();
    assert_eq!(
        pf.xattrs,
        vec![(b"user.marker".to_vec(), b"mk".to_vec())],
        "f.txt: guest-visible xattrs"
    );

    // Symlink: content = the target bytes.
    let pl = entries.get(&b"ln".to_vec()).unwrap();
    assert_eq!(pl.kind, 1);
    assert_eq!(pl.content, b"f.txt");

    // Mkdir: metadata only.
    let pd = entries.get(&b"d".to_vec()).unwrap();
    assert_eq!(pd.kind, 2);
    assert_eq!(pd.mode, 0o755);
    assert!(pd.content.is_empty());

    // Base-restore: the RAFS base content, not the discarded overlay copy.
    let pb = entries.get(&b"base.txt".to_vec()).unwrap();
    assert_eq!(pb.kind, 0);
    assert_eq!(pb.content, BASE_CONTENT, "base-restore reads the RAFS base");

    // -- synthetic serving (two slice sizes: multi-read and one-shot) ----
    assert_eq!(read_pack_via_trait(&fs, 7).unwrap(), data, "sliced reads");
    assert_eq!(
        read_pack_via_trait(&fs, 1 << 20).unwrap(),
        data,
        "one-shot read"
    );

    // -- normal resolution is untouched -----------------------------------
    assert_eq!(read_file(&fs, "/f.txt").unwrap(), b"v1\n");
    assert_eq!(read_file(&fs, "/base.txt").unwrap(), BASE_CONTENT);
    let names: Vec<Vec<u8>> = dir_entries(&fs, "/")
        .unwrap()
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    assert!(
        !names.contains(&RB_PACK_NAME.to_vec()),
        "the pack is synthetic — readdir never lists it"
    );
    // The reserved name resolves nowhere but the root — a genuine miss
    // away from root, so the armed cache answers a zero-inode negative.
    let etc = lp(&fs, "/etc").unwrap();
    assert_eq!(fs.lookup(&ctx(), etc.inode, &pack_name()).unwrap().inode, 0);
    fs.forget(&ctx(), etc.inode, 1);

    // -- read-only everywhere ---------------------------------------------
    let err = fs
        .open(&ctx(), RB_PACK_INO, libc::O_WRONLY as u32, 0)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EROFS), "write open refused");
    let mut st: fuse_backend_rs::abi::fuse_abi::stat64 = unsafe { std::mem::zeroed() };
    st.st_mode = 0o600;
    let err = fs
        .setattr(&ctx(), RB_PACK_INO, st, None, fuse_backend_rs::abi::fuse_abi::SetattrValid::MODE)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EROFS), "setattr refused");

    // -- the pack never enters the commit path ----------------------------
    assert_eq!(
        fs.commit().unwrap(),
        r1,
        "a post-rollback commit reproduces the target root exactly \
         (the pack is invisible to serialization)"
    );
}

/// v2 (Phase 34): a delete-only delta STILL assembles a pack — the op
/// section alone (zero content entries) — so the guest needs no serial
/// manifest at all. Only an EMPTY delta carries no pack (ENOENT).
#[test]
fn rb_pack_v2_delete_only_packs_op_section() {
    let (_t, fs) = mount();
    let c = ctx();
    let name = pack_name();
    // Fresh mount: no pack yet.
    assert_eq!(
        fs.lookup(&c, ROOT_ID, &name).unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    assert_eq!(
        fs.getattr(&c, RB_PACK_INO, None).unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    // A delete-only delta assembles an op-section-only pack ...
    write_file(&fs, "/tmp.txt", b"t\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/ephemeral.txt", b"e\n").unwrap();
    let ops = fs.rollback_with_delta(&r1).unwrap();
    assert_eq!(ops.len(), 1, "only the ephemeral file's delete");
    let (_gen, data) = fs
        .rb_pack_snapshot_for_test()
        .expect("delete-only deltas pack the op section in v2");
    let (pack_ops, entries) = parse_pack(&data).expect("pack parses");
    assert!(entries.is_empty(), "no content entries for delete-only");
    assert_eq!(
        pack_ops,
        vec![(3u8, b"ephemeral.txt".to_vec())],
        "the delete rides the op section"
    );
    // ... while a content-carrying one replaces it ...
    write_file(&fs, "/tmp.txt", b"t2\n").unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    assert!(fs.rb_pack_snapshot_for_test().is_some());
    // ... and an EMPTY delta (rollback to the current tree) withdraws it
    // (a stale pack must never serve a newer manifest).
    let ops = fs.rollback_with_delta(&r1).unwrap();
    assert!(ops.is_empty(), "r1 -> r1 is empty post-rollback");
    assert!(fs.rb_pack_snapshot_for_test().is_none());
    assert_eq!(
        fs.lookup(&c, ROOT_ID, &name).unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    assert_eq!(
        fs.open(&c, RB_PACK_INO, libc::O_RDONLY as u32, 0)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOENT)
    );
    // The batch_forget path tolerates the reserved inode.
    fs.batch_forget(&c, vec![(RB_PACK_INO, 1), (ROOT_ID, 0)]);
}

/// A second rollback replaces the pack (new generation, new bytes) — a
/// stale pack can never serve a newer manifest.
#[test]
fn rb_pack_replaced_across_rollbacks() {
    let (_t, fs) = mount();
    write_file(&fs, "/a.txt", b"a1\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/a.txt", b"a2\n").unwrap();
    write_file(&fs, "/b.txt", b"b1\n").unwrap();
    let r2 = fs.commit().unwrap();
    // Roll back r2 -> r1: content ops for a.txt AND b.txt's delete.
    fs.rollback_with_delta(&r1).unwrap();
    let (gen1, data1) = fs.rb_pack_snapshot_for_test().unwrap();
    // Roll forward-ish r1 -> r2's tree via a fresh delta: modify again.
    write_file(&fs, "/a.txt", b"a3\n").unwrap();
    fs.rollback_with_delta(&r2).unwrap();
    let (gen2, data2) = fs.rb_pack_snapshot_for_test().unwrap();
    assert_eq!(gen2, gen1 + 1, "the generation bumps per assembly");
    assert_ne!(data1, data2, "the pack follows the current delta");
    assert_eq!(read_pack_via_trait(&fs, 4096).unwrap(), data2);
}

/// The skip fast path (`rollback_with_delta_opts`, pack=false): the
/// rollback behaves exactly as the packing one — same ops, same post
/// state, and the Phase 40 open-fd witness still rides the swap — but NO
/// pack is assembled: the snapshot stays None, `rb_pack_present` reports
/// false, and every serving surface of the reserved name resolves ENOENT.
#[test]
fn rb_pack_skip_swaps_ops_and_witness_without_pack() {
    let (_t, fs) = mount();
    let c = ctx();
    write_file(&fs, "/log.txt", b"seed\n").unwrap();
    write_file(&fs, "/keep.txt", b"keep\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/log.txt", b"seed\ngrown\n").unwrap();
    fs.commit().unwrap();
    // Kept-open WRITABLE handles across the swap: one on the rewound file
    // (in the delta), one on the unchanged file (not in the delta).
    let e = lp(&fs, "/log.txt").unwrap();
    let (hw, _, _) = fs.open(&c, e.inode, libc::O_WRONLY as u32, 0).unwrap();
    let hw = hw.unwrap();
    let k = lp(&fs, "/keep.txt").unwrap();
    let (hk, _, _) = fs.open(&c, k.inode, libc::O_WRONLY as u32, 0).unwrap();
    let hk = hk.unwrap();

    // -- the swap and the delta are the packing path's --------------------
    let ops = fs.rollback_with_delta_opts(&r1, false).unwrap();
    let sig: Vec<(&str, &str)> = ops
        .iter()
        .map(|o| match o {
            agentvfs::tree_delta::DeltaOp::File { path, .. } => ("file", path.as_str()),
            agentvfs::tree_delta::DeltaOp::Delete { path } => ("delete", path.as_str()),
            agentvfs::tree_delta::DeltaOp::Mkdir { path, .. } => ("mkdir", path.as_str()),
            agentvfs::tree_delta::DeltaOp::Symlink { path, .. } => ("symlink", path.as_str()),
        })
        .collect();
    assert_eq!(sig, vec![("file", "/log.txt")], "the skip still deltas");
    assert_eq!(read_file(&fs, "/log.txt").unwrap(), b"seed\n");

    // -- the witness is computed on the skip too --------------------------
    let witness = fs.open_rewound();
    assert_eq!(witness.len(), 2, "witness unaffected by the skip: {witness:?}");
    assert_eq!(witness[0].path, "/keep.txt");
    assert_eq!(witness[0].fds, vec![hk]);
    assert!(!witness[0].rewound, "unchanged file: not in the delta");
    assert_eq!(witness[1].path, "/log.txt");
    assert_eq!(witness[1].fds, vec![hw]);
    assert!(witness[1].rewound, "rewound file: in the delta");
    fs.release(&c, e.inode, 0, hw, false, false, None).unwrap();
    fs.release(&c, k.inode, 0, hk, false, false, None).unwrap();

    // -- no pack: buffer absent, flag false, serving ENOENT ---------------
    assert!(fs.rb_pack_snapshot_for_test().is_none(), "skip assembles no pack");
    assert!(!fs.rb_pack_present(), "pack_manifest reports false");
    let name = pack_name();
    assert_eq!(
        fs.lookup(&c, ROOT_ID, &name).unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    assert_eq!(
        fs.getattr(&c, RB_PACK_INO, None).unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    assert_eq!(
        fs.open(&c, RB_PACK_INO, libc::O_RDONLY as u32, 0)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOENT)
    );
}

/// A normal (packing) rollback followed by a skip: the skip withdraws the
/// stale pack — an older manifest's bytes must never survive a newer
/// skip-rolled delta at the reserved name.
#[test]
fn rb_pack_normal_then_skip_withdraws_stale_pack() {
    let (_t, fs) = mount();
    let c = ctx();
    write_file(&fs, "/a.txt", b"a1\n").unwrap();
    let r1 = fs.commit().unwrap();
    write_file(&fs, "/a.txt", b"a2\n").unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    let (_gen1, data1) = fs.rb_pack_snapshot_for_test().expect("packing path assembles");
    assert!(fs.rb_pack_present());
    assert_eq!(read_pack_via_trait(&fs, 4096).unwrap(), data1);
    // The skip replaces the live pack with NOTHING.
    write_file(&fs, "/a.txt", b"a3\n").unwrap();
    let ops = fs.rollback_with_delta_opts(&r1, false).unwrap();
    assert_eq!(ops.len(), 1, "the delta still applies: {ops:?}");
    assert_eq!(read_file(&fs, "/a.txt").unwrap(), b"a1\n");
    assert!(
        fs.rb_pack_snapshot_for_test().is_none(),
        "the skip withdrew the stale pack"
    );
    assert!(!fs.rb_pack_present());
    assert_eq!(
        fs.lookup(&c, ROOT_ID, &pack_name()).unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    assert_eq!(
        fs.open(&c, RB_PACK_INO, libc::O_RDONLY as u32, 0)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOENT)
    );
}

/// A skip followed by a normal rollback: the packing behavior resumes —
/// the pack reassembles (generation restarting from the absent live pack,
/// the same counter the withdrawal path uses) and serves the new delta.
#[test]
fn rb_pack_skip_then_normal_reassembles() {
    let (_t, fs) = mount();
    write_file(&fs, "/a.txt", b"a1\n").unwrap();
    let r1 = fs.commit().unwrap();
    // Skip first: the swap lands, nothing serves at the reserved name.
    write_file(&fs, "/a.txt", b"a2\n").unwrap();
    let ops = fs.rollback_with_delta_opts(&r1, false).unwrap();
    assert_eq!(ops.len(), 1);
    assert!(fs.rb_pack_snapshot_for_test().is_none());
    // Normal again: the pack reassembles and serves the fresh delta.
    write_file(&fs, "/a.txt", b"a3\n").unwrap();
    fs.rollback_with_delta(&r1).unwrap();
    let (gen, data) = fs
        .rb_pack_snapshot_for_test()
        .expect("the packing behavior resumes after a skip");
    assert_eq!(gen, 1, "the generation tracks the live (withdrawn) pack");
    let (pack_ops, entries) = parse_pack(&data).expect("pack parses");
    assert_eq!(pack_ops, vec![(0u8, b"a.txt".to_vec())]);
    assert_eq!(entries.get(&b"a.txt".to_vec()).unwrap().content, b"a1\n");
    assert_eq!(read_pack_via_trait(&fs, 4096).unwrap(), data);
    assert!(fs.rb_pack_present());
}

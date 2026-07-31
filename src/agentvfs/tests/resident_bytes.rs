//! Phase 8.5 resident-bytes assertion: writing a ≥ 64 MiB file through the
//! vfs must NOT grow process RSS by more than a coarse bound (≤ 64 MiB) —
//! the pre-Phase-8.5 whole-file staging held the entire file (plus a flush
//! clone) resident, so this catches a regression without any wall-clock
//! assertion. It runs in its own test binary (one test, one process) so
//! the RSS sample is not polluted by parallel tests.

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use agentvfs::inode_table::ROOT_ID;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::api::filesystem::{
    Context, Entry, FileSystem, ZeroCopyReader, ZeroCopyWriter,
};
use nydus_api::ConfigV2;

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

/// Minimal one-file base image (the write path never reads it, but the
/// mount needs a RAFS bootstrap).
fn mount(tmp: &Path) -> AgentVfs {
    let src = tmp.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("seed"), b"seed\n").unwrap();
    let blobs = tmp.join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let bootstrap = tmp.join("boot.rafs");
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
    let store = tmp.join("store");
    let cache = tmp.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let json = config_json(&blobs, &cache, &store, "main");
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &bootstrap).expect("AgentVfs::new")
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
        // SAFETY: the FileVolatileSlice borrows the Vec tail for the read only.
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
        // SAFETY: the FileVolatileSlice borrows our bytes for the write only.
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

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn lp(fs: &AgentVfs, path: &str) -> io::Result<Entry> {
    let c = Context::default();
    let mut ino = ROOT_ID;
    let mut entry = None;
    for comp in path.split('/').filter(|s| !s.is_empty()) {
        let e = fs.lookup(&c, ino, &cstr(comp))?;
        if ino != ROOT_ID {
            fs.forget(&c, ino, 1);
        }
        ino = e.inode;
        entry = Some(e);
    }
    Ok(entry.expect("non-empty path"))
}

/// VmRSS in bytes, from /proc/self/status.
fn vm_rss() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest
                .trim()
                .strip_suffix("kB")
                .expect("kB suffix")
                .trim()
                .parse()
                .expect("VmRSS number");
            return kb * 1024;
        }
    }
    panic!("VmRSS not found");
}

const MIB: usize = 1 << 20;

#[test]
fn write_64mib_bounds_rss_growth() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fs = mount(tmp.path());
    let c = Context::default();

    // Warm up: mount structures, allocator arenas, page cache metadata —
    // everything a first write touches, so the baseline is settled.
    let (e, h, _, _) = fs
        .create(
            &c,
            ROOT_ID,
            &cstr("big"),
            CreateIn {
                flags: 0,
                mode: 0o644,
                umask: 0,
                fuse_flags: 0,
            },
        )
        .expect("create");
    let h = h.expect("handle");
    let piece: Vec<u8> = (0..MIB).map(|i| ((i * 131 + 7) % 251) as u8).collect();
    {
        let mut r = SliceReader::new(&piece);
        fs.write(&c, e.inode, h, &mut r, MIB as u32, 0, None, false, 0, 0)
            .expect("warm-up write");
    }
    fs.flush(&c, e.inode, h, 0).expect("warm-up flush");
    let baseline = vm_rss();

    // 63 more 1 MiB writes: 64 MiB total through the vfs.
    for i in 1..64u64 {
        let mut r = SliceReader::new(&piece);
        fs.write(&c, e.inode, h, &mut r, MIB as u32, i * MIB as u64, None, false, 0, 0)
            .expect("write");
    }
    let after_writes = vm_rss();
    fs.flush(&c, e.inode, h, 0).expect("flush");
    fs.release(&c, e.inode, 0, h, false, false, None).expect("release");
    let after_flush = vm_rss();

    const BOUND: u64 = 64 * MIB as u64;
    assert!(
        after_writes.saturating_sub(baseline) <= BOUND,
        "RSS grew {} MiB during writes (baseline {} MiB, bound 64 MiB)",
        (after_writes - baseline) / MIB as u64,
        baseline / MIB as u64
    );
    assert!(
        after_flush.saturating_sub(baseline) <= BOUND,
        "RSS grew {} MiB through flush (baseline {} MiB, bound 64 MiB)",
        (after_flush - baseline) / MIB as u64,
        baseline / MIB as u64
    );

    // The file is intact: spot-check head, a chunk seam, and the tail.
    let mut expect = Vec::with_capacity(64 * MIB);
    for _ in 0..64 {
        expect.extend_from_slice(&piece);
    }
    let (rh, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).expect("open");
    let rh = rh.expect("read handle");
    for off in [0u64, (MIB - 7) as u64, (63 * MIB - 13) as u64] {
        let mut w = VecWriter::default();
        let n = fs
            .read(&c, e.inode, rh, &mut w, 4096, off, None, 0)
            .expect("read");
        assert_eq!(n, 4096);
        assert_eq!(&w.0, &expect[off as usize..off as usize + 4096], "at {off}");
    }
    fs.release(&c, e.inode, 0, rh, false, false, None).expect("release ro");
    // The whole-file blob hash names the content (pass 2 correctness).
    let entry = fs.working_tree().lookup(b"/big").expect("wt entry");
    let mut body = (expect.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(&expect);
    assert_eq!(entry.hash, agentvfs::object_hash(b"blob", &body));
    fs.forget(&c, e.inode, 1);
}

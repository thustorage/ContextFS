//! Phase 1 exit smoke test: the vendored nydus crates work as a library.
//! Builds a tiny tree, packs it with upstream nydus-image, then opens the
//! image via RafsSuper, resolves a path, and reads a file through BlobDevice.
//! Also answers the spec's open question "do xattrs survive RAFS?" for
//! user.* xattrs (no root needed).

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nydus_api::ConfigV2;

fn nydus_image() -> PathBuf {
    std::env::var("NYDUS_IMAGE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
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

fn write_config(blobs: &Path, cache: &Path) -> String {
    // ConfigV2 shape (nydus-api config.rs): the `blobcache` cache type reads its
    // working directory from the `filecache.work_dir` field, and the localfs
    // backend reads its dir from `localfs.dir`. enable_xattr is turned on so the
    // xattr survival assertion below is meaningful.
    format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }}
}}"#,
        blobs.display(),
        cache.display()
    )
}

#[test]
fn vendored_rafs_super_reads_image() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    // 1. Source tree: file, subdir, symlink, and a user.* xattr.
    let src = root.join("src");
    std::fs::create_dir_all(src.join("etc")).expect("mkdir");
    std::fs::write(src.join("hello.txt"), b"hello, rafs\n").expect("write");
    std::fs::write(src.join("etc/issue"), b"agentvfs smoke\n").expect("write");
    std::os::unix::fs::symlink("../hello.txt", src.join("etc/hello-link")).expect("symlink");
    xattr::set(
        src.join("hello.txt"),
        "user.agentvfs",
        b"phase1-smoke",
    )
    .expect("set xattr");

    // 2. Pack with upstream nydus-image (dir -> RAFS).
    let blobs = root.join("blobs");
    let cache = root.join("cache");
    std::fs::create_dir_all(&blobs).expect("mkdir blobs");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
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

    // 3. Open via the vendored library stack.
    let cfg: ConfigV2 = serde_json::from_str(&write_config(&blobs, &cache)).expect("parse config");
    cfg.internal.set_blob_accessible(true);
    let cfg = Arc::new(cfg);
    let (sb, _reader) =
        nydus_rafs::metadata::RafsSuper::load_from_file(&bootstrap, cfg.clone(), false)
            .expect("load_from_file");
    sb.create_blob_device(cfg.clone()).expect("create_blob_device");

    // 4. Resolve + metadata assertions.
    let ino = sb
        .ino_from_path(Path::new("/hello.txt"))
        .expect("ino_from_path");
    let inode = sb.get_inode(ino, false).expect("get_inode");
    assert!(inode.is_reg());
    // `b"hello, rafs\n"` is 12 bytes (the brief's `13` was a typo; the
    // content-read assertion below also expects `b"hello, rafs\n"`).
    assert_eq!(inode.get_attr().size, 12);
    let link_ino = sb
        .ino_from_path(Path::new("/etc/hello-link"))
        .expect("ino_from_path symlink");
    let link = sb.get_inode(link_ino, false).expect("get_inode symlink");
    assert_eq!(
        link.get_symlink().expect("get_symlink").to_string_lossy(),
        "../hello.txt"
    );

    // 5. Xattr survival through RAFS (spec open question, user.* case).
    // `XattrName = Vec<u8>` (rafs/src/metadata/layout/mod.rs:34), so decode via OsStr.
    let names = inode.get_xattrs().expect("get_xattrs");
    let names: Vec<String> = names
        .iter()
        .map(|n| std::ffi::OsStr::from_bytes(n).to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().any(|n| n == "user.agentvfs"),
        "user.agentvfs xattr did not survive RAFS; got: {names:?}. \
         If this fails, check `nydus-image create --help` for an xattr flag \
         and builder/src/directory.rs in thirdparty/nydus."
    );
    let val = inode
        .get_xattr(std::ffi::OsStr::new("user.agentvfs"))
        .expect("get_xattr")
        .expect("xattr present");
    assert_eq!(val.as_slice(), b"phase1-smoke");

    // 6. Content read through BlobDevice, mirroring rafs/src/fs.rs:700-745:
    //    alloc_bio_vecs on the inode, then BlobDevice::read_to with a
    //    Vec-backed ZeroCopyWriter.
    let blob_infos = sb.superblock.get_blob_infos();
    let device = nydus_storage::device::BlobDevice::new(&cfg, &blob_infos, "/")
        .expect("BlobDevice::new");
    let mut writer = VecWriter::default();
    // `user_io: true` is mandatory — the blob cache returns 0 bytes for
    // internal (prefetch-amplification) IO on uncached chunks (cachedfile.rs
    // dispatch_backend: `if !region.has_user_io() { return Ok(0); }`). The
    // canonical reader in rafs/src/fs.rs:704 also passes `true`.
    let mut io_vecs = inode
        .alloc_bio_vecs(&device, 0, 12, true)
        .expect("alloc_bio_vecs");
    for v in io_vecs.iter_mut() {
        device.read_to(&mut writer, v).expect("read_to");
    }
    assert_eq!(writer.0, b"hello, rafs\n");
}

/// Minimal ZeroCopyWriter over a Vec, per fuse-backend-rs 0.14
/// (`api/filesystem/mod.rs:287`): requires io::Write + write_from.
///
/// Note: fuse-backend-rs 0.14's `ZeroCopyWriter::write_from` takes a
/// `&mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile` (the crate's
/// own trait, operating on `fuse_backend_rs::file_buf::FileVolatileSlice`),
/// NOT vm-memory's `FileReadWriteVolatile`/`VolatileSlice`. The brief's
/// reference to vm-memory was the documented API-shape risk (b); the real
/// `read_exact_at_volatile(slice: FileVolatileSlice, offset: u64)` signature
/// lives in `fuse-backend-rs-0.14.0/src/common/file_traits.rs:130`.
#[derive(Default)]
struct VecWriter(Vec<u8>);

impl std::io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl fuse_backend_rs::api::filesystem::ZeroCopyWriter for VecWriter {
    fn available_bytes(&self) -> usize {
        // Unbounded: the Vec grows as needed.
        usize::MAX
    }

    fn write_from(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> std::io::Result<usize> {
        let start = self.0.len();
        self.0.resize(start + count, 0);
        // SAFETY: FileVolatileSlice::from_mut_slice (fuse-backend-rs 0.14,
        // file_buf.rs:117) borrows a &mut [u8] for the duration of the read;
        // we hand the slice to `read_exact_at_volatile` which fills exactly
        // `count` bytes (or returns an error) and does not retain the pointer.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.0[start..start + count],
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        Ok(count)
    }
}

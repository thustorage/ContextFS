//! virtio-fs DAX backend unit tests.
//!
//! These tests build a tiny RAFS image (reusing the rafs_smoke.rs fixture
//! pattern), mount an `AgentVfs` with DAX enabled, and exercise
//! `setupmapping`/`removemapping` with a stub `FsCacheReqHandler`. They verify
//! decline paths and the resolution/rounding logic without needing a VM.
//! Phase 21 adds the writable-DAX coverage: scratch materialization at
//! copy-up, WRITE mappings, commit-time ingestion, save/restore, rollback
//! coherence, and the StateBlob v2/v3 compat cells.

use std::io;
use std::os::fd::RawFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use fuse_backend_rs::abi::fuse_abi::{stat64, FsOptions, OpenOptions, SetattrValid, FUSE_ATTR_DAX};
use fuse_backend_rs::abi::virtio_fs::{RemovemappingOne, SetupmappingFlags};
use fuse_backend_rs::api::filesystem::{Context, FileSystem, ZeroCopyReader, ZeroCopyWriter};
use fuse_backend_rs::transport::FsCacheReqHandler;
use nydus_api::ConfigV2;

fn nydus_image() -> PathBuf {
    std::env::var("NYDUS_IMAGE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            manifest
                .ancestors()
                .nth(2)
                .unwrap_or_else(|| manifest.parent().unwrap())
                .join("thirdparty/nydus/target/debug/nydus-image")
        })
}

fn write_config(blobs: &Path, cache: &Path) -> String {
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

fn build_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    let src = root.join("src");
    std::fs::create_dir_all(src.join("etc")).expect("mkdir");
    // 2 MiB of non-uniform bytes: exactly two full chunks, so the rounding
    // test exercises the multi-chunk contiguity path; non-uniform so
    // nydus-image does not deduplicate chunks.
    let mut hello = vec![0u8; 2 * 1024 * 1024];
    for (i, b) in hello.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    std::fs::write(src.join("hello.txt"), &hello).expect("write");
    // 15 bytes: single partial chunk — exercises the end-of-blob mapping
    // clamp (map length must not run past the chunk's page).
    std::fs::write(src.join("etc/issue"), b"agentvfs smoke\n").expect("write");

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
        // DAX precondition: raw bytes in the blob. (Chunk uncompressed
        // offsets are inherently 4 KiB-aligned for v6 — nydus-image forces
        // aligned_chunk for v6 — which is what mmap of the cache file needs;
        // the tests assert page-aligned fd offsets as the real proof.)
        .arg("--compressor")
        .arg("none")
        .arg(&src)
        .output()
        .expect("run nydus-image");
    assert!(
        out.status.success(),
        "nydus-image failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    (tmp, bootstrap, blobs, cache)
}

fn mount_agentvfs(dax: bool, bootstrap: &Path, blobs: &Path, cache: &Path) -> agentvfs::AgentVfs {
    mount_agentvfs_at(dax, bootstrap, blobs, cache, &cache.join("store"))
}

/// Variant with a `dax_prefixes` mark scope (empty slice = mark all, the
/// `mount_agentvfs` default) and `dax_exclude_prefixes` (deny wins).
fn mount_agentvfs_prefixed(
    dax: bool,
    prefixes: &[&str],
    excludes: &[&str],
    bootstrap: &Path,
    blobs: &Path,
    cache: &Path,
) -> agentvfs::AgentVfs {
    let store = cache.join("store");
    let cfg: ConfigV2 = serde_json::from_str(&write_config(blobs, cache)).expect("parse config");
    let cfg = Arc::new(cfg);
    let doc = serde_json::from_str::<agentvfs::AgentVfsConfigDoc>(&format!(
        r#"{{"agentvfs": {{"store": "{}", "dax": {}, "dax_prefixes": {:?}, "dax_exclude_prefixes": {:?}}}}}"#,
        store.display(),
        dax,
        prefixes,
        excludes
    ))
    .expect("parse agentvfs config");
    agentvfs::AgentVfs::new(&doc.agentvfs, cfg, bootstrap).expect("mount agentvfs")
}

fn mount_agentvfs_at(
    dax: bool,
    bootstrap: &Path,
    blobs: &Path,
    cache: &Path,
    store: &Path,
) -> agentvfs::AgentVfs {
    let cfg: ConfigV2 = serde_json::from_str(&write_config(blobs, cache)).expect("parse config");
    let cfg = Arc::new(cfg);
    let doc = serde_json::from_str::<agentvfs::AgentVfsConfigDoc>(&format!(
        r#"{{"agentvfs": {{"store": "{}", "dax": {}}}}}"#,
        store.display(),
        dax
    ))
    .expect("parse agentvfs config");
    agentvfs::AgentVfs::new(&doc.agentvfs, cfg, bootstrap).expect("mount agentvfs")
}

/// Stub handler that records every map/unmap call so tests can assert offsets,
/// lengths, and fd identity without a live VMM.
#[derive(Default)]
struct RecordingHandler {
    maps: Vec<MapCall>,
    unmaps: Vec<RemovemappingOne>,
}

#[derive(Debug)]
struct MapCall {
    fd_offset: u64,
    moffset: u64,
    len: u64,
    flags: u64,
}

impl FsCacheReqHandler for RecordingHandler {
    fn map(
        &mut self,
        foffset: u64,
        moffset: u64,
        len: u64,
        flags: u64,
        _fd: RawFd,
    ) -> std::io::Result<()> {
        self.maps.push(MapCall {
            fd_offset: foffset,
            moffset,
            len,
            flags,
        });
        Ok(())
    }

    fn unmap(&mut self, requests: Vec<RemovemappingOne>) -> std::io::Result<()> {
        self.unmaps.extend(requests);
        Ok(())
    }
}

/// Locate the single blobcache data file materialized by the fixture.
fn cache_data_file(cache: &Path) -> PathBuf {
    let hits: Vec<PathBuf> = std::fs::read_dir(cache)
        .expect("read cache dir")
        .map(|e| e.expect("dirent").path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".blob.data"))
        })
        .collect();
    assert_eq!(hits.len(), 1, "expected exactly one blobcache data file");
    hits.into_iter().next().unwrap()
}

/// The Phase 21 scratch file for a node (`<store>/dax-scratch/<node-id>`);
/// `cache` is the fixture cache dir, the store lives at `cache/store`.
fn scratch_path(cache: &Path, node: u64) -> PathBuf {
    cache.join("store").join("dax-scratch").join(node.to_string())
}

/// Minimal ZeroCopyWriter over a Vec (the tests/vfs.rs pattern) for FUSE
/// read oracles.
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

fn zeroed_stat() -> stat64 {
    unsafe { std::mem::zeroed() }
}

/// Read a file's full content through the FUSE path (opens its own read
/// handle) — the CAS-side oracle for what the tree believes the content is.
fn read_content(fs: &agentvfs::AgentVfs, inode: u64, size: u64) -> Vec<u8> {
    let ctx = Context::default();
    let (handle, _, _) = fs
        .open(&ctx, inode, libc::O_RDONLY as u32, 0)
        .expect("open for readback");
    let mut w = VecWriter::default();
    let n = fs
        .read(&ctx, inode, handle.unwrap(), &mut w, size as u32, 0, None, 0)
        .expect("read");
    w.0.truncate(n);
    w.0
}

#[test]
fn dax_disabled_returns_enosys() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(false, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let mut handler = RecordingHandler::default();
    let err = fs
        .setupmapping(&ctx, 1, 0, 0, 4096, 0, 0, &mut handler)
        .expect_err("DAX disabled must fail");
    assert_eq!(err.raw_os_error(), Some(libc::ENOSYS));
}

#[test]
fn dax_write_mapping_declined() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let mut handler = RecordingHandler::default();
    let err = fs
        .setupmapping(
            &ctx,
            1,
            0,
            0,
            4096,
            SetupmappingFlags::WRITE.bits(),
            0,
            &mut handler,
        )
        .expect_err("write mapping must fail");
    assert_eq!(err.raw_os_error(), Some(libc::EACCES));
}

#[test]
fn dax_base_mutation_copies_up_read_still_served() {
    // The gate13 v32 bug: dd's O_WRONLY open copy-up flipped big.bin to
    // Overlay while the guest inode still carried S_DAX; the next read's
    // SETUPMAPPING then hit the overlay guard and read(2) returned ENOSYS.
    // Phase 21 makes the flip safe: the mutation copies up AND materializes
    // a scratch, the mark never lapses, and the read window keeps serving —
    // now from the flat scratch.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    assert_ne!(entry.attr_flags & FUSE_ATTR_DAX, 0, "base file must be DAX-marked");

    fs.open(&ctx, entry.inode, libc::O_WRONLY as u32, 0)
        .expect("write-intent open of a marked base file copies up to a scratch");

    // The mark never lapses: a fresh lookup still carries FUSE_ATTR_DAX, and
    // the read setupmapping is still served (no ENOSYS) — via the scratch.
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("re-lookup hello.txt");
    assert_ne!(entry.attr_flags & FUSE_ATTR_DAX, 0, "copied-up file must stay DAX-marked");
    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("read mapping after the copy-up");
    let total: u64 = handler.maps.iter().map(|m| m.len).sum();
    assert_eq!(total, 0x200000);
    assert!(handler.maps.iter().all(|m| m.flags == 0), "read-only mapping");
    // The mapping targets the flat scratch: fd offset 0 for map_start 0, and
    // the scratch carries the base bytes.
    assert_eq!(handler.maps[0].fd_offset, 0);
    let expected: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        std::fs::read(scratch_path(&cache, entry.inode)).expect("read scratch"),
        expected
    );
}

#[test]
fn dax_prefix_scope_marks_only_under_prefix() {
    // Benchmark shape: /opt + /usr read-hot trees marked, the repo (and
    // everything else) mutable. Fixture: /etc/issue under the prefix,
    // /hello.txt outside it.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs_prefixed(true, &["/etc"], &[], &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup /etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup /etc/issue");
    assert_ne!(issue.attr_flags & FUSE_ATTR_DAX, 0, "file under the prefix must be DAX-marked");
    fs.open(&ctx, issue.inode, libc::O_WRONLY as u32, 0)
        .expect("mutation of a marked file copies up to a scratch");
    assert_eq!(fs.dax_scratch_len_for_test(), 1, "scratch only for the marked file");

    // Outside the prefix: no mark, and the copy-up mutation path is open
    // with NO scratch backing (the guest never caches S_DAX for it).
    let hello = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup /hello.txt");
    assert_eq!(hello.attr_flags & FUSE_ATTR_DAX, 0, "file outside the prefix must not be marked");
    fs.open(&ctx, hello.inode, libc::O_WRONLY as u32, 0)
        .expect("mutation of an unmarked base file copies up as usual");
    assert_eq!(fs.dax_scratch_len_for_test(), 1, "unmarked file gains no scratch");

    // Prefix boundary: a path that merely shares the prefix string
    // ("/etcfoo") must not match. (No such file in the fixture — assert via
    // the mark predicate through a fresh lookup of /etc itself: a directory
    // under the prefix is not marked either, dirs are never REG.)
    assert_eq!(etc.attr_flags & FUSE_ATTR_DAX, 0, "dirs are never DAX-marked");
}

#[test]
fn dax_exclude_prefixes_deny_wins() {
    // The conda-meta lesson: an allowlisted tree can hold directories the
    // runtime itself mutates; the exclude list keeps them copy-up-able.
    // Fixture: prefixes ["/"] marks everything, excludes ["/etc"] unmarks it.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs_prefixed(true, &["/"], &["/etc"], &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let hello = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup /hello.txt");
    assert_ne!(hello.attr_flags & FUSE_ATTR_DAX, 0, "under [/] and not excluded: marked");
    fs.open(&ctx, hello.inode, libc::O_WRONLY as u32, 0)
        .expect("mutation of a marked file copies up to a scratch");
    assert_eq!(fs.dax_scratch_len_for_test(), 1, "scratch only for the marked file");

    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup /etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup /etc/issue");
    assert_eq!(issue.attr_flags & FUSE_ATTR_DAX, 0, "excluded tree must not be marked");
    fs.open(&ctx, issue.inode, libc::O_WRONLY as u32, 0)
        .expect("mutation under an excluded prefix copies up as usual");
    assert_eq!(
        fs.dax_scratch_len_for_test(),
        1,
        "excluded file gains no scratch"
    );
}

#[test]
fn dax_base_file_maps_blob_offset_with_content_oracle() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    // Base regular files carry the per-inode DAX mark when enabled.
    assert_ne!(entry.attr_flags & FUSE_ATTR_DAX, 0, "base file must be DAX-marked");

    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0, &mut handler)
        .expect("setupmapping base file");

    // 12 bytes requested at offset 0 rounds out to a full 2 MiB unit. The
    // blob-layout position of hello.txt is not fixed, so assert on the
    // invariants, not the absolute offset: page-aligned fd, contiguous
    // coverage, correct moffset stride.
    let total: u64 = handler.maps.iter().map(|m| m.len).sum();
    assert_eq!(total, 0x200000);
    assert_eq!(handler.maps[0].moffset, 0);
    let fd_base = handler.maps[0].fd_offset;
    assert_eq!(fd_base % 4096, 0, "fd offset must be page-aligned");
    let mut expect_fd = fd_base;
    let mut expect_mem = 0;
    for m in &handler.maps {
        assert_eq!(m.fd_offset, expect_fd);
        assert_eq!(m.moffset, expect_mem);
        assert_eq!(m.flags, 0, "read-only mapping");
        expect_fd += m.len;
        expect_mem += m.len;
    }

    // Content oracle: the mapped range of the cache file must carry the
    // file's real bytes — exactly what the guest would read through DAX.
    let data = std::fs::read(cache_data_file(&cache)).expect("read cache data");
    let base = fd_base as usize;
    let expected: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();
    assert_eq!(&data[base..base + expected.len()], &expected[..]);
}

#[test]
fn dax_small_file_clamps_to_chunk_page() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup etc/issue");

    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, issue.inode, 0, 0, 15, 0, 0x400000, &mut handler)
        .expect("setupmapping small file");

    // The 2 MiB rounding is clamped to the page holding the 15-byte chunk:
    // mapping further would expose pages past the cache file's end.
    let total: u64 = handler.maps.iter().map(|m| m.len).sum();
    assert_eq!(total, 4096);
    assert_eq!(handler.maps[0].moffset, 0x400000);
    let base = handler.maps[0].fd_offset as usize;
    assert_eq!(base % 4096, 0, "fd offset must be page-aligned");

    let data = std::fs::read(cache_data_file(&cache)).expect("read cache data");
    assert_eq!(&data[base..base + 15], b"agentvfs smoke\n");
}

#[test]
fn dax_removemapping_forwards_to_handler() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    let inode = entry.inode;

    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("setupmapping");
    fs.removemapping(
        &ctx,
        inode,
        vec![RemovemappingOne {
            moffset: 0x400000,
            len: 0x200000,
        }],
        &mut handler,
    )
    .expect("removemapping");

    assert_eq!(handler.unmaps.len(), 1);
    assert_eq!(handler.unmaps[0].moffset, 0x400000);
    assert_eq!(handler.unmaps[0].len, 0x200000);
}

#[test]
fn dax_overlay_file_declined() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    // Create an overlay file (not present in the RAFS base).
    let mode = libc::S_IFREG | 0o644;
    let _entry = fs
        .mknod(
            &ctx,
            1,
            std::ffi::CStr::from_bytes_with_nul(b"overlay.txt\0").unwrap(),
            mode as u32,
            0,
            0,
        )
        .expect("mknod overlay file");

    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"overlay.txt\0").unwrap())
        .expect("lookup overlay file");
    // Overlay files must never carry the per-inode DAX mark.
    assert_eq!(entry.attr_flags & FUSE_ATTR_DAX, 0, "overlay file must not be DAX-marked");

    let mut handler = RecordingHandler::default();
    let err = fs
        .setupmapping(&ctx, entry.inode, 0, 0, 4096, 0, 0, &mut handler)
        .expect_err("overlay mapping must fail");
    assert_eq!(err.raw_os_error(), Some(libc::ENOSYS));
}

#[test]
fn dax_mappings_ride_state_blob_and_remap() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    // Map hello.txt at a guest-chosen window offset, then quiesce + capture.
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("setupmapping");
    assert!(!handler.maps.is_empty());
    let fd_base = handler.maps[0].fd_offset;

    fs.commit().expect("commit");
    let blob = fs.save_state().expect("save_state");

    // A fresh AgentVfs on the SAME store (the restore side of a fork/
    // rollback): separate cache dir, so the re-map must re-materialize.
    // One live writer per store: the mapping side drops before it.
    drop(fs);
    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    fs2.restore_state(&blob).expect("restore_state");

    // The re-map replays every recorded mapping at the same window offset
    // and the same blob offset (identical image), and the registry is
    // repopulated so a re-capture carries the mapping forward.
    let mut handler2 = RecordingHandler::default();
    let n = fs2
        .restore_dax_mappings(&mut handler2)
        .expect("restore_dax_mappings");
    assert_eq!(n, 1);
    assert_eq!(handler2.maps.len(), handler.maps.len());
    assert_eq!(handler2.maps[0].moffset, 0x400000);
    assert_eq!(handler2.maps[0].fd_offset, fd_base);

    // Second call is a no-op (the pending list drained).
    let mut handler3 = RecordingHandler::default();
    let n = fs2
        .restore_dax_mappings(&mut handler3)
        .expect("restore_dax_mappings again");
    assert_eq!(n, 0);
    assert!(handler3.maps.is_empty());

    // And the re-established registry serializes again.
    let blob2 = fs2.save_state().expect("save_state after remap");
    let v = agentvfs::vfs::state_blob_to_json(&blob2).expect("blob decode");
    assert_eq!(v["dax_mappings"].as_array().map(|a| a.len()), Some(1));
}

// ---------------------------------------------------------------------------
// Phase 21 — writable DAX (scratch-backed writable mappings)
// ---------------------------------------------------------------------------

/// Copy up hello.txt (O_WRONLY open) and return its node id; asserts the
/// scratch materialized with the full base content.
fn copy_up_hello(fs: &agentvfs::AgentVfs, cache: &Path) -> u64 {
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    fs.open(&ctx, entry.inode, libc::O_WRONLY as u32, 0)
        .expect("write-intent open copies up");
    let scratch = scratch_path(cache, entry.inode);
    let expected: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        std::fs::read(&scratch).expect("scratch exists"),
        expected,
        "scratch content equals the base bytes"
    );
    entry.inode
}

fn copy_up_hello_closed(fs: &agentvfs::AgentVfs, cache: &Path) -> u64 {
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    let (handle, _, _) = fs
        .open(&ctx, entry.inode, libc::O_WRONLY as u32, 0)
        .expect("write-intent open copies up");
    fs.release(&ctx, entry.inode, 0, handle.unwrap(), false, false, None)
        .expect("close writable handle");
    assert!(scratch_path(cache, entry.inode).exists());
    entry.inode
}

fn pack_source() -> (tempfile::TempDir, agentvfs::ObjectStore) {
    let tmp = tempfile::tempdir().unwrap();
    let store = agentvfs::ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().unwrap();
    (tmp, store)
}

fn descendant(
    source: &agentvfs::ObjectStore,
    child: &agentvfs::AgentVfs,
    parent: &agentvfs::Hash,
) -> agentvfs::Hash {
    if !source.object_exists(parent) {
        agentvfs::transfer::fetch_commit(
            child.object_store(),
            parent,
            source,
            &format!("remotes/child/{parent}"),
            None,
        )
        .unwrap();
    }
    let tree = source.read_commit(parent).unwrap().tree;
    source
        .write_commit(&agentvfs::Commit::new(tree, vec![*parent], 99))
        .unwrap()
}

#[test]
fn dax_write_mapping_accepted_after_copy_up() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello(&fs, &cache);

    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping on a scratch-backed node");
    assert_eq!(handler.maps.len(), 1);
    assert_eq!(
        handler.maps[0].flags,
        SetupmappingFlags::WRITE.bits(),
        "WRITE flag reaches the handler"
    );
    // Flat scratch: fd offset == map_start (0), whole file covered.
    assert_eq!(handler.maps[0].fd_offset, 0);
    assert_eq!(handler.maps[0].moffset, 0x400000);
    assert_eq!(handler.maps[0].len, 0x200000);
    // Granting a WRITE mapping sets the conservative dirty bit (§4).
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(true));
}

#[test]
fn dax_write_mapping_without_scratch_still_declined() {
    // The EACCES fail-fast stays for a never-copied-up base node — even one
    // already serving a live RO mapping.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");

    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, entry.inode, 0, 0, 4096, 0, 0x400000, &mut handler)
        .expect("read mapping on the base file");
    let err = fs
        .setupmapping(
            &ctx,
            entry.inode,
            0,
            0,
            4096,
            SetupmappingFlags::WRITE.bits(),
            0x800000,
            &mut handler,
        )
        .expect_err("WRITE mapping without scratch backing must fail");
    assert_eq!(err.raw_os_error(), Some(libc::EACCES));
    assert_eq!(handler.maps.len(), 1, "only the RO mapping went through");
    assert_eq!(handler.maps[0].flags, 0);

    // The RO record serializes with writable=false.
    fs.commit().expect("commit");
    let blob = fs.save_state().expect("save_state");
    let v = agentvfs::vfs::state_blob_to_json(&blob).expect("blob decode");
    assert_eq!(v["dax_mappings"][0]["writable"], false);
}

#[test]
fn dax_copy_up_materializes_scratch_with_base_content() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    assert_ne!(entry.attr_flags & FUSE_ATTR_DAX, 0, "base file must be DAX-marked");
    fs.open(&ctx, entry.inode, libc::O_WRONLY as u32, 0)
        .expect("write-intent open copies up");

    // Scratch file: exists, byte-equal to base, 0600, registered clean.
    let scratch = scratch_path(&cache, entry.inode);
    let md = std::fs::metadata(&scratch).expect("scratch metadata");
    assert_eq!(md.len(), 0x200000);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(md.permissions().mode() & 0o777, 0o600, "scratch is 0600");
    let expected: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();
    assert_eq!(std::fs::read(&scratch).expect("read scratch"), expected);
    assert_eq!(fs.dax_scratch_len_for_test(), 1);
    assert_eq!(fs.dax_scratch_dirty_for_test(entry.inode), Some(false));

    // The mark never lapses: lookup/getattr-family replies still carry it.
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("re-lookup hello.txt");
    assert_ne!(entry.attr_flags & FUSE_ATTR_DAX, 0, "mark survives copy-up");
    assert_ne!(
        fs.attr_reply_flags(&ctx, entry.inode) & FUSE_ATTR_DAX,
        0,
        "attr_reply_flags agrees with entry_for"
    );
}

#[test]
fn dax_scratch_writes_ingested_at_commit() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello(&fs, &cache);

    // Grant a WRITE mapping, then write through the window (host-side write
    // to the scratch file stands in for the guest's window stores).
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    let written: Vec<u8> = (0..0x200000usize).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write");

    // §8: fsync on a scratch-backed node syncs the scratch fd, then the pack.
    let (whandle, _, _) = fs
        .open(&ctx, inode, libc::O_WRONLY as u32, 0)
        .expect("open for fsync");
    fs.fsync(&ctx, inode, false, whandle.unwrap())
        .expect("fsync on a scratch-backed node");

    fs.commit().expect("commit ingests dirty scratches");
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(false), "dirty cleared");
    assert_eq!(
        read_content(&fs, inode, 0x200000),
        written,
        "tree content matches the window writes"
    );
}

#[test]
fn dax_save_state_with_dirty_scratch_forces_commit() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello(&fs, &cache);

    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    let written: Vec<u8> = (0..0x200000usize).map(|i| ((i * 5 + 11) % 251) as u8).collect();
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write");

    // Bare save_state (no prior commit): the dirty scratch forces ingestion
    // + commit first, so the captured root reflects the window content.
    let blob = fs.save_state().expect("save_state forces ingestion");
    let v = agentvfs::vfs::state_blob_to_json(&blob).expect("blob decode");
    assert_eq!(v["version"], 5, "v5 blob (commit target + tree root)");
    assert_eq!(v["dax_mappings"][0]["writable"], true);

    // Restore-side readback oracle: a fresh daemon on the same store reads
    // the written bytes from the captured tree. The capture side drops
    // first (one live writer per store).
    drop(fs);
    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    fs2.restore_state(&blob).expect("restore_state");
    let entry = fs2
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup on restore side");
    assert_eq!(read_content(&fs2, entry.inode, 0x200000), written);
}

#[test]
fn dax_restore_remaps_writable_with_content() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello(&fs, &cache);

    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    let written: Vec<u8> = (0..0x200000usize).map(|i| ((i * 3 + 7) % 251) as u8).collect();
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write");
    fs.commit().expect("commit");
    let blob = fs.save_state().expect("save_state");

    // Restore into a fresh daemon on the same store (its mount wiped the
    // scratch dir): the writable record re-materializes the scratch from
    // the restored tree and re-maps RW. One live writer per store: the
    // capture side drops first.
    drop(fs);
    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    fs2.restore_state(&blob).expect("restore_state");
    let mut handler2 = RecordingHandler::default();
    let n = fs2
        .restore_dax_mappings(&mut handler2)
        .expect("restore_dax_mappings");
    assert_eq!(n, 1);
    assert_eq!(handler2.maps.len(), 1);
    assert_eq!(
        handler2.maps[0].flags,
        SetupmappingFlags::WRITE.bits(),
        "writable record re-maps RW"
    );
    assert_eq!(handler2.maps[0].moffset, 0x400000);
    assert_eq!(handler2.maps[0].fd_offset, 0);
    assert_eq!(
        std::fs::read(scratch_path(&cache, inode)).expect("restored scratch"),
        written,
        "scratch re-materialized with the written content"
    );
    // The re-grant re-arms the conservative dirty bit (§4)...
    assert_eq!(fs2.dax_scratch_dirty_for_test(inode), Some(true));

    // ...and a post-restore window write persists at the next checkpoint.
    let mut after = written.clone();
    after[0..4].copy_from_slice(b"W5!!");
    std::fs::write(scratch_path(&cache, inode), &after).expect("post-restore write");
    fs2.commit().expect("post-restore commit");
    assert_eq!(read_content(&fs2, inode, 0x200000), after);
}

#[test]
fn dax_rollback_rematerializes_live_scratch() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello(&fs, &cache);
    let base: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();
    let root1 = fs.commit().expect("commit root1");

    // Live WRITE mapping + window writes, then roll back: the scratch is
    // re-materialized in place from the target tree — the still-mapped
    // window would otherwise keep serving the pre-rollback bytes.
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    std::fs::write(scratch_path(&cache, inode), vec![0xABu8; 0x200000]).expect("window write");
    fs.rollback(&root1).expect("rollback");
    assert_eq!(
        std::fs::read(scratch_path(&cache, inode)).expect("scratch after rollback"),
        base,
        "scratch re-materialized from the rolled-back tree"
    );
    // The still-granted WRITE mapping keeps the node potentially dirty (§4):
    // post-rollback window writes are otherwise invisible to the daemon.
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(true));

    // Shrink case: commit a 15-byte root, grow back, then roll back to the
    // short root with the mapping still live — the tail is zero-filled, the
    // truncate deferred while the mapping exists.
    let mut st = zeroed_stat();
    st.st_size = 15;
    fs.setattr(&ctx, inode, st, None, SetattrValid::SIZE)
        .expect("truncate to 15");
    let root2 = fs.commit().expect("commit root2 (short)");
    let mut st = zeroed_stat();
    st.st_size = 0x200000;
    fs.setattr(&ctx, inode, st, None, SetattrValid::SIZE)
        .expect("extend back to 2 MiB");
    fs.commit().expect("commit root3 (grown)");

    fs.rollback(&root2).expect("rollback to short root");
    let after = std::fs::read(scratch_path(&cache, inode)).expect("scratch after shrink rollback");
    assert_eq!(
        after.len(),
        0x200000,
        "no truncate under the live mapping (SIGBUS guard)"
    );
    assert_eq!(&after[..15], &base[..15], "head re-materialized");
    assert!(after[15..].iter().all(|b| *b == 0), "tail zero-filled");

    // The deferred truncate lands when the guest drops the last dmapping.
    fs.removemapping(
        &ctx,
        inode,
        vec![RemovemappingOne {
            moffset: 0x400000,
            len: 0x200000,
        }],
        &mut handler,
    )
    .expect("removemapping");
    assert_eq!(
        std::fs::metadata(scratch_path(&cache, inode))
            .expect("scratch metadata")
            .len(),
        15,
        "deferred truncate applied at last REMOVEMAPPING"
    );
}

/// p122 bring-up: the drained-rollback resurrection spike (scripts/spike/
/// p122-resurrection-spike.sh) caught the DAX arm resurrecting on BOTH
/// cells — the in-VM rollback rides `rollback_with_delta` (include_delta),
/// while every pre-existing scratch-coherence test drove plain `rollback`.
/// Pin the delta path against the same live-scratch shape.
#[test]
fn dax_rollback_with_delta_rematerializes_live_scratch() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello(&fs, &cache);
    let base: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();
    let root1 = fs.commit().expect("commit root1");

    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    std::fs::write(scratch_path(&cache, inode), vec![0xABu8; 0x200000]).expect("window write");
    let ops = fs.rollback_with_delta(&root1).expect("rollback_with_delta");
    // the DAX scratch write is NOT a tree-delta op (the delta journals
    // tree metadata; scratch content rides the window backing, which the
    // swap re-materializes) — ops can be empty here without a hole: the
    // fs arm never replays ops (the swap serves the tree), and the block
    // arm has no DAX scratch to mirror. The pin is the content below.
    let _ = ops;
    assert_eq!(
        std::fs::read(scratch_path(&cache, inode)).expect("scratch after rollback_with_delta"),
        base,
        "scratch re-materialized from the rolled-back tree on the delta path"
    );
}

#[test]
fn dax_stateblob_v2_decodes_readonly() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("read mapping");
    fs.commit().expect("commit");
    let blob = fs.save_state().expect("save_state");

    // Doctor the blob to a version below the accepted range: restore must
    // fail closed (v4/v5 are accepted — pre-bincode JSON blobs remain
    // undecodable by construction, so the old v2-acceptance path is gone).
    let mut v = agentvfs::vfs::state_blob_to_json(&blob).expect("blob decode");
    v["version"] = serde_json::json!(2);
    let v2blob = agentvfs::vfs::state_blob_from_json(&v).expect("encode v2 blob");
    // One live writer per store: the capture side drops before the restore
    // side opens.
    drop(fs);
    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    let err = fs2.restore_state(&v2blob).expect_err("v2 must fail closed");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // And above the range: a newer-than-v5 blob is rejected, never
    // silently downgraded (the Phase 20 precedent).
    v["version"] = serde_json::json!(6);
    let v6blob = agentvfs::vfs::state_blob_from_json(&v).expect("encode v6 blob");
    let err = fs2.restore_state(&v6blob).expect_err("v6 must fail closed");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

// ---------------------------------------------------------------------------
// Phase 21 follow-up: base-fallback content source (gate21 first-run fixes)
// ---------------------------------------------------------------------------

#[test]
fn dax_rollback_to_base_only_root_serves_base() {
    // gate21 W4: roll back to a root where the file is BASE-ONLY (no
    // overlay entry). The scratch must re-materialize from the immutable
    // base (not the zeroing rule — the base is root-independent), the
    // shrink tail is zeroed with the truncate deferred under the live
    // mapping, and attrs revalidate to the base size.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();

    // R1: hello.txt is base-only (the commit precedes any copy-up).
    let root1 = fs.commit().expect("commit root1 (base-only)");
    let base: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();
    let inode = copy_up_hello(&fs, &cache);

    // Grow to 4 MiB, WRITE-map, and dirty the tail through the window.
    let mut st = zeroed_stat();
    st.st_size = 0x400000;
    fs.setattr(&ctx, inode, st, None, SetattrValid::SIZE)
        .expect("grow to 4 MiB");
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        0x400000,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    let mut grown = base.clone();
    grown.extend(std::iter::repeat(0xCDu8).take(0x200000));
    std::fs::write(scratch_path(&cache, inode), &grown).expect("window write");
    fs.commit().expect("commit root2 (grown)");

    fs.rollback(&root1).expect("rollback to base-only root");
    assert!(
        fs.working_tree().lookup(b"/hello.txt").is_none(),
        "path is base-only after the rollback"
    );
    // The live mapping serves base content in [0, 2 MiB) and zeros in the
    // deferred tail [2 MiB, 4 MiB) — no truncate under the live mapping.
    let after = std::fs::read(scratch_path(&cache, inode)).expect("scratch after rollback");
    assert_eq!(after.len(), 0x400000, "no truncate under the live mapping");
    assert_eq!(&after[..0x200000], &base[..], "base content re-materialized");
    assert!(after[0x200000..].iter().all(|b| *b == 0), "tail zero-filled");
    // Attrs revalidate to the BASE size via the base fallback (the gate's
    // fstat oracle), and the mark never lapses.
    let (st, _) = fs.getattr(&ctx, inode, None).expect("getattr");
    assert_eq!(st.st_size, 0x200000, "base size after the rollback");
    assert_ne!(
        fs.attr_reply_flags(&ctx, inode) & FUSE_ATTR_DAX,
        0,
        "mark never lapses for a base-only scratch node"
    );
    // The still-granted WRITE mapping keeps the node potentially dirty (§4).
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(true));
}

#[test]
fn dax_restore_base_only_record_and_bogus_record() {
    // gate21 W5 fix: a restore whose records include a node rolled back to
    // base-only re-materializes from the BASE (not EIO), and one bad record
    // is skipped loudly without aborting the loop (the summary line is
    // emitted whenever records were processed).
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let root1 = fs.commit().expect("commit root1 (base-only)");
    let base: Vec<u8> = (0..0x200000usize).map(|i| (i % 251) as u8).collect();

    // hello.txt: copied up + WRITE-mapped. At the save below it is dirty
    // with no overlay entry — the force-ingest CREATE path runs, so its
    // captured tree carries an entry (the restore side sources CAS).
    let hello_ino = copy_up_hello(&fs, &cache);
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        hello_ino,
        0,
        0,
        12,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping on hello.txt");

    // /etc/issue: copied up + READ-mapped only — never dirtied, so it stays
    // base-only across the rollback and its restore record exercises the
    // base fallback.
    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup /etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup /etc/issue");
    fs.open(&ctx, issue.inode, libc::O_WRONLY as u32, 0)
        .expect("copy-up /etc/issue");
    fs.setupmapping(&ctx, issue.inode, 0, 0, 15, 0, 0x600000, &mut handler)
        .expect("READ mapping on /etc/issue");

    fs.commit().expect("commit root2");
    fs.rollback(&root1).expect("rollback to base-only");
    assert_eq!(fs.dax_scratch_dirty_for_test(hello_ino), Some(true));
    assert_eq!(fs.dax_scratch_dirty_for_test(issue.inode), Some(false));

    let blob = fs.save_state().expect("save_state");
    // Doctor in a bogus record naming a nonexistent node id.
    let mut v = agentvfs::vfs::state_blob_to_json(&blob).expect("blob decode");
    v["dax_mappings"].as_array_mut().unwrap().push(serde_json::json!({
        "node": 999999u64,
        "foffset": 0,
        "len": 4096,
        "moffset": 0xA00000u64,
        "writable": false,
    }));
    let blob = agentvfs::vfs::state_blob_from_json(&v).expect("encode doctored blob");

    // One live writer per store: the capture side drops before the restore
    // side opens.
    drop(fs);
    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    fs2.restore_state(&blob).expect("restore_state");
    let mut handler2 = RecordingHandler::default();
    let n = fs2
        .restore_dax_mappings(&mut handler2)
        .expect("restore_dax_mappings");
    assert_eq!(n, 2, "both real records re-mapped; the bogus one skipped");

    let hello_map = handler2
        .maps
        .iter()
        .find(|m| m.moffset == 0x400000)
        .expect("hello re-mapped");
    assert_eq!(hello_map.flags, SetupmappingFlags::WRITE.bits(), "RW re-map");
    let issue_map = handler2
        .maps
        .iter()
        .find(|m| m.moffset == 0x600000)
        .expect("issue re-mapped");
    assert_eq!(issue_map.flags, 0, "RO re-map");
    assert!(
        handler2.maps.iter().all(|m| m.moffset != 0xA00000),
        "the bogus record was skipped"
    );
    // Content oracles: re-materialized scratches carry the base bytes —
    // hello via the created CAS entry, issue via the base fallback.
    assert_eq!(
        std::fs::read(scratch_path(&cache, hello_ino)).expect("hello scratch"),
        base
    );
    assert_eq!(
        std::fs::read(scratch_path(&cache, issue.inode)).expect("issue scratch"),
        b"agentvfs smoke\n"
    );
}

#[test]
fn dax_redirty_after_rollback_to_base_only_creates_entry_at_commit() {
    // The commit-time create path: a window write landing after a rollback
    // to a base-only root must produce the overlay entry at commit (attrs
    // from the base inode — the copy_up attr shape), or the write is
    // silently dropped.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let root1 = fs.commit().expect("commit root1 (base-only)");
    let inode = copy_up_hello(&fs, &cache);
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    fs.commit().expect("commit root2");

    fs.rollback(&root1).expect("rollback to base-only");
    assert!(fs.working_tree().lookup(b"/hello.txt").is_none());
    // Window write through the still-live mapping (host-side write to the
    // scratch stands in for the guest's window stores).
    let written: Vec<u8> = (0..0x200000usize).map(|i| ((i * 13 + 1) % 251) as u8).collect();
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write");

    fs.commit().expect("commit creates the entry");
    let e = fs
        .working_tree()
        .lookup(b"/hello.txt")
        .expect("overlay entry created at commit");
    assert_eq!(e.kind, agentvfs::EntryKind::Blob);
    assert_eq!(
        read_content(&fs, inode, 0x200000),
        written,
        "window write persisted into the created entry"
    );
    // Attrs come from the base inode: regular file, base-mode bits, size.
    let (st, _) = fs.getattr(&ctx, inode, None).expect("getattr");
    assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFREG);
    assert_eq!(st.st_size, 0x200000);
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(false), "dirty cleared");
}

// ---------------------------------------------------------------------------
// Phase 23 — ranged CAS ingestion (v4 chunk-list identity)
// ---------------------------------------------------------------------------

/// The fake Firecracker window: 8 MiB covers every test moffset+len.
const FC_WINDOW_SIZE: u64 = 0x800000;

/// A fake Firecracker API socket serving `GET /vm/dax-window-dirty` from a
/// FIFO of queued bitmaps — one fetch consumes one (the fetch-and-clear
/// contract). A fetch with an empty queue panics the server thread, so a
/// test that triggers an UNEXPECTED fetch fails instead of silently
/// serving zeros; `fetch_count` makes the absence of fetches assertable
/// directly (gate23-P2's save_state cell).
struct FakeFc {
    queue: Arc<Mutex<std::collections::VecDeque<Vec<u64>>>>,
    fetches: Arc<std::sync::atomic::AtomicU64>,
}

impl FakeFc {
    fn spawn(dir: &Path) -> (PathBuf, Self) {
        let sock = dir.join("fc-api.sock");
        let listener = UnixListener::bind(&sock).expect("bind fake fc socket");
        let queue: Arc<Mutex<std::collections::VecDeque<Vec<u64>>>> =
            Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let fetches = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let q = queue.clone();
        let fc = fetches.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("fake fc accept");
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    use std::io::Read;
                    let n = stream.read(&mut tmp).expect("fake fc read");
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                fc.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let bitmap = q
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("a bitmap queued for every fetch");
                // The fork encodes each word as its little-endian BYTES.
                let mut hex = String::new();
                for word in &bitmap {
                    for b in word.to_le_bytes() {
                        hex.push_str(&format!("{b:02x}"));
                    }
                }
                let body = serde_json::json!({
                    "gpa": 0u64,
                    "size": FC_WINDOW_SIZE,
                    "page_size": 4096u64,
                    "bitmap_hex": hex,
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                use std::io::Write;
                stream.write_all(resp.as_bytes()).expect("fake fc write");
            }
        });
        (sock, Self { queue, fetches })
    }

    /// How many dirty-window fetches this server has served.
    fn fetch_count(&self) -> u64 {
        self.fetches.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Queue the dirty WINDOW page indices the next fetch reports.
    fn queue_pages(&self, pages: &[u64]) {
        let mut bm = vec![0u64; (FC_WINDOW_SIZE / 4096 / 64) as usize];
        for &p in pages {
            bm[(p / 64) as usize] |= 1u64 << (p % 64);
        }
        self.queue.lock().unwrap().push_back(bm);
    }
}

/// Phase 23 mount: the store's `version` file is PRE-SEEDED (the creation
/// env is never touched — lib tests share one process, the env would race),
/// and `fc_sock` arms tracked commit-time ingestion against the fake
/// Firecracker socket.
fn mount_agentvfs_versioned(
    bootstrap: &Path,
    blobs: &Path,
    cache: &Path,
    version: &[u8],
    fc_sock: Option<&Path>,
) -> agentvfs::AgentVfs {
    let store = cache.join("store");
    std::fs::create_dir_all(&store).expect("mkdir store");
    std::fs::write(store.join("version"), version).expect("pre-seed version");
    let cfg: ConfigV2 = serde_json::from_str(&write_config(blobs, cache)).expect("parse config");
    let cfg = Arc::new(cfg);
    let agentvfs_cfg = match fc_sock {
        Some(sock) => format!(
            r#"{{"store": "{}", "dax": true, "fc_api_sock": "{}"}}"#,
            store.display(),
            sock.display()
        ),
        None => format!(r#"{{"store": "{}", "dax": true}}"#, store.display()),
    };
    let doc = serde_json::from_str::<agentvfs::AgentVfsConfigDoc>(&format!(
        r#"{{"agentvfs": {agentvfs_cfg}}}"#
    ))
    .expect("parse agentvfs config");
    agentvfs::AgentVfs::new(&doc.agentvfs, cfg, bootstrap).expect("mount agentvfs")
}

/// v4 mount + copy-up + WRITE mapping of hello.txt at window offset
/// 0x400000 (foffset 0 — flat scratch: window page (0x400000 + file_off) /
/// 4096). The first commit after the grant is tracked, so every COMMIT from
/// here consumes a queued bitmap (save_state never fetches — gate23-P2).
fn ranged_preamble(
    bootstrap: &Path,
    blobs: &Path,
    cache: &Path,
) -> (agentvfs::AgentVfs, FakeFc, u64) {
    let (sock, fc) = FakeFc::spawn(cache);
    let fs = mount_agentvfs_versioned(bootstrap, blobs, cache, b"4\n", Some(&sock));
    let inode = copy_up_hello(&fs, cache);
    let ctx = Context::default();
    let mut handler = RecordingHandler::default();
    // Full-file mapping request (the production shape): the registry
    // records the requested len, and attribution only covers it.
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        0x200000,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");
    (fs, fc, inode)
}

/// The window page holding a file offset of the WRITE-mapped hello.txt.
fn hello_page(file_off: u64) -> u64 {
    (0x400000 + file_off) / 4096
}

/// The base content oracle of the fixture's hello.txt.
fn hello_base() -> Vec<u8> {
    (0..0x200000usize).map(|i| (i % 251) as u8).collect()
}

#[test]
fn dax_ranged_splice_single_page() {
    // One dirty page inside chunk 0: chunk 0 re-hashed, chunk 1 reused
    // from the predecessor manifest written at copy-up — no read, no hash.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);

    let mut expected = hello_base();
    expected[0x3000..0x3010].copy_from_slice(b"PHASE23-RANGED!!");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");

    fc.queue_pages(&[hello_page(0x3000)]);
    let outcome = fs.checkpoint_handle().commit().expect("ranged commit");
    assert!(outcome.ingest.tracked, "tracked mode via the fake fc socket");
    assert_eq!(outcome.ingest.dirty_pages, 1);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 1, "only the dirty chunk");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 1, "clean chunk reused");
    assert_eq!(
        read_content(&fs, inode, 0x200000),
        expected,
        "splice reads byte-identical to the whole-file oracle"
    );
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(false));
}

#[test]
fn dax_ranged_splice_span_crossing_two_chunks() {
    // A dirty run across the 1 MiB chunk boundary re-hashes BOTH chunks;
    // nothing is reused (the fixture is exactly two chunks).
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);

    let off = 0x100000u64 - 4096; // last page of chunk 0 ...
    let mut expected = hello_base();
    expected[off as usize..off as usize + 12288].copy_from_slice(&[0x5Au8; 12288]);
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");

    fc.queue_pages(&[hello_page(off), hello_page(off) + 1, hello_page(off) + 2]);
    let outcome = fs.checkpoint_handle().commit().expect("ranged commit");
    assert_eq!(outcome.ingest.dirty_pages, 3);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 2, "both chunks intersect the span");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 0);
    assert_eq!(read_content(&fs, inode, 0x200000), expected);
}

#[test]
fn dax_ranged_splice_tail_only() {
    // The file's last page alone: chunk 1 re-hashed, chunk 0 reused.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);

    let off = 0x200000u64 - 4096;
    let mut expected = hello_base();
    expected[off as usize..off as usize + 16].copy_from_slice(b"tail-page-write!");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");

    fc.queue_pages(&[hello_page(off)]);
    let outcome = fs.checkpoint_handle().commit().expect("ranged commit");
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 1);
    assert_eq!(outcome.ingest.ranged_chunks_reused, 1);
    assert_eq!(read_content(&fs, inode, 0x200000), expected);
}

#[test]
fn dax_ranged_splice_append_grow_falls_back_whole_file() {
    // A length change is outside the splice contract: the grown file is
    // fuse-dirty AND its predecessor manifest is shorter — the whole-file
    // pass runs (counters stay zero), content still byte-exact.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let mut st = zeroed_stat();
    st.st_size = 0x280000; // 2.5 MiB: three chunks
    fs.setattr(&ctx, inode, st, None, SetattrValid::SIZE)
        .expect("grow to 2.5 MiB");
    let mut expected = hello_base();
    expected.extend(std::iter::repeat(0u8).take(0x80000));
    expected[0x240000..0x240008].copy_from_slice(b"tailgrow");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");

    fc.queue_pages(&[hello_page(0x240000)]);
    let outcome = fs.checkpoint_handle().commit().expect("fallback commit");
    assert!(outcome.ingest.tracked);
    assert_eq!(outcome.ingest.ingested, 1);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 0, "splice declined");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 0, "whole-file pass taken");
    assert_eq!(read_content(&fs, inode, 0x280000), expected);
}

#[test]
fn dax_ranged_splice_truncate_defer_falls_back() {
    // The rollback-deferred truncate (shrink under a live mapping): while
    // `defer_truncate_to` is set the ranged arm is declined — the capped
    // whole-file pass is the one that knows the tree-length rule.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let base = hello_base();

    // root1: the grant-only dirt discharges clean under the bitmap.
    fc.queue_pages(&[]);
    fs.commit().expect("commit root1");

    // root2: truncate to 15 bytes (fuse_dirty), root3: grow back to 2 MiB.
    let mut st = zeroed_stat();
    st.st_size = 15;
    fs.setattr(&ctx, inode, st, None, SetattrValid::SIZE)
        .expect("truncate to 15");
    fc.queue_pages(&[]);
    let root2 = fs.commit().expect("commit root2 (short)");
    let mut st = zeroed_stat();
    st.st_size = 0x200000;
    fs.setattr(&ctx, inode, st, None, SetattrValid::SIZE)
        .expect("extend back to 2 MiB");
    fc.queue_pages(&[]);
    fs.commit().expect("commit root3 (grown)");

    // Roll back to the SHORT root with the mapping live: tail zeroed, the
    // truncate deferred while the mapping exists, dirty re-armed.
    fs.rollback(&root2).expect("rollback to short root");

    // Window write inside the surviving head; the deferred truncate keeps
    // the commit on the capped whole-file pass (no splice).
    let mut head = base[..15].to_vec();
    head[0..4].copy_from_slice(b"WXYZ");
    let mut scratch = vec![0u8; 0x200000];
    scratch[..15].copy_from_slice(&head);
    std::fs::write(scratch_path(&cache, inode), &scratch).expect("window write");
    fc.queue_pages(&[hello_page(0)]);
    let outcome = fs.checkpoint_handle().commit().expect("deferred commit");
    assert!(outcome.ingest.tracked);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 0, "defer declines the splice");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 0);
    assert_eq!(&read_content(&fs, inode, 15)[..], &head[..]);
}

#[test]
fn dax_ranged_splice_fuse_dirty_falls_back() {
    // A FUSE-side mutation (utimens) the bitmap cannot see sets fuse_dirty
    // — the whole-file pass covers it even when the bitmap names pages.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);
    let ctx = Context::default();

    let mut expected = hello_base();
    expected[0x5000..0x5008].copy_from_slice(b"utimens!");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");
    let mut st = zeroed_stat();
    st.st_mtime = 1_234_567_890;
    fs.setattr(&ctx, inode, st, None, SetattrValid::MTIME)
        .expect("utimens marks fuse_dirty");

    fc.queue_pages(&[hello_page(0x5000)]);
    let outcome = fs.checkpoint_handle().commit().expect("fallback commit");
    assert!(outcome.ingest.tracked);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 0, "fuse_dirty declines the splice");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 0);
    assert_eq!(read_content(&fs, inode, 0x200000), expected);
}

#[test]
fn dax_ranged_splice_non_airtight_falls_back() {
    // A dirty page whose mapping was removed after the write is
    // unattributed — attribution is not airtight, so the node falls back
    // to the whole-file pass even though the bitmap names its page. A
    // second node keeps a WRITE mapping live so the fetch happens at all.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);
    let ctx = Context::default();

    // /etc/issue: copied up + WRITE-mapped, stays live (any_live anchor).
    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup /etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup /etc/issue");
    fs.open(&ctx, issue.inode, libc::O_WRONLY as u32, 0)
        .expect("copy-up /etc/issue");
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        issue.inode,
        0,
        0,
        15,
        SetupmappingFlags::WRITE.bits(),
        0x600000,
        &mut handler,
    )
    .expect("WRITE mapping on /etc/issue");

    // Write hello's window, then drop ITS mapping: the page is no longer
    // under a live writable mapping.
    let mut expected = hello_base();
    expected[0x7000..0x7004].copy_from_slice(b"lost");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");
    fs.removemapping(
        &ctx,
        inode,
        vec![RemovemappingOne {
            moffset: 0x400000,
            len: 0x200000,
        }],
        &mut handler,
    )
    .expect("removemapping");

    fc.queue_pages(&[hello_page(0x7000)]);
    let outcome = fs.checkpoint_handle().commit().expect("fallback commit");
    assert!(outcome.ingest.tracked);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 0, "unattributed page declines the splice");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 0);
    assert_eq!(outcome.ingest.ingested, 2, "hello and issue both ingested whole-file");
    assert_eq!(read_content(&fs, inode, 0x200000), expected);
}

#[test]
fn dax_ranged_commit_survives_save_kill_restore() {
    // A ranged commit's content rides StateBlob v3 as an ordinary tree ref
    // (the v4 key is opaque to it): save → kill → restore reads it back,
    // and the writable mapping re-materializes the scratch from the v4-keyed
    // entry.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);

    let mut expected = hello_base();
    expected[0x9000..0x9007].copy_from_slice(b"restore");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");
    fc.queue_pages(&[hello_page(0x9000)]);
    let outcome = fs.checkpoint_handle().commit().expect("ranged commit");
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 1);
    assert_eq!(outcome.ingest.ranged_chunks_reused, 1);

    // gate23-P2: save_state never fetches (it runs inside FC's synchronous
    // snapshot flow) — nothing queued, and the counter proves it.
    let blob = fs.save_state().expect("save_state");
    assert_eq!(fc.fetch_count(), 1, "save_state issued zero fetches");
    drop(fs); // "kill"

    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    fs2.restore_state(&blob).expect("restore_state carries the v4 key");
    let mut handler = RecordingHandler::default();
    let n = fs2.restore_dax_mappings(&mut handler).expect("restore_dax_mappings");
    assert_eq!(n, 1);
    assert_eq!(handler.maps[0].flags, SetupmappingFlags::WRITE.bits());
    assert_eq!(
        std::fs::read(scratch_path(&cache, inode)).expect("scratch re-materialized"),
        expected,
        "the v4-keyed entry re-materializes the scratch"
    );
    assert_eq!(read_content(&fs2, inode, 0x200000), expected);
}

#[test]
fn dax_ranged_commit_then_rollback_under_live_mapping() {
    // W4 shape with a ranged predecessor: roll back past a ranged commit
    // while the mapping lives — the scratch re-materializes from the
    // target tree (base bytes), the window keeps serving it.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);
    let base = hello_base();

    fc.queue_pages(&[]);
    let root1 = fs.commit().expect("commit root1 (base content)");

    let mut written = base.clone();
    written[0xB000..0xB006].copy_from_slice(b"ranged");
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write");
    fc.queue_pages(&[hello_page(0xB000)]);
    let outcome = fs.checkpoint_handle().commit().expect("ranged commit root2");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 1);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 1);
    assert_eq!(read_content(&fs, inode, 0x200000), written);

    // An uncommitted window write, then rollback past the ranged commit.
    written[0xC000..0xC003].copy_from_slice(b"zzz");
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write 2");
    fs.rollback(&root1).expect("rollback");
    assert_eq!(
        std::fs::read(scratch_path(&cache, inode)).expect("scratch after rollback"),
        base,
        "scratch re-materialized from the rolled-back tree"
    );
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(true), "mapping re-arms dirt");
    assert_eq!(read_content(&fs, inode, 0x200000), base);

    // The post-rollback commit discharges the grant-only dirt clean.
    fc.queue_pages(&[]);
    let outcome = fs.checkpoint_handle().commit().expect("post-rollback commit");
    assert_eq!(outcome.ingest.skipped_clean, 1);
    assert_eq!(read_content(&fs, inode, 0x200000), base);
}

/// The tree-visible content name on a v3 store:
/// object_hash(b"blob", le64(len) || content).
fn legacy_stream_hash(content: &[u8]) -> agentvfs::Hash {
    let mut body = (content.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(content);
    agentvfs::object_hash(b"blob", &body)
}

#[test]
fn dax_v3_store_declines_the_splice() {
    // The v3 control cell: the bitmap is exact and the mapping live, but
    // the store's legacy identity has no composable chunk hashes — the
    // splice declines, the whole-file pass runs, counters stay zero, and
    // the tree names the legacy stream hash.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (sock, fc) = FakeFc::spawn(&cache);
    let fs = mount_agentvfs_versioned(&bootstrap, &blobs, &cache, b"2\n", Some(&sock));
    let inode = copy_up_hello(&fs, &cache);
    let ctx = Context::default();
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        0x200000,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping");

    let mut written = hello_base();
    written[0xD000..0xD002].copy_from_slice(b"v3");
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write");

    fc.queue_pages(&[hello_page(0xD000)]);
    let outcome = fs.checkpoint_handle().commit().expect("v3 whole-file commit");
    assert!(outcome.ingest.tracked, "bitmap fetched and exact...");
    assert_eq!(outcome.ingest.dirty_pages, 1);
    assert_eq!(outcome.ingest.ingested, 1);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 0, "...but the splice declines on v3");
    assert_eq!(outcome.ingest.ranged_chunks_reused, 0);
    assert_eq!(read_content(&fs, inode, 0x200000), written);
    let e = fs.working_tree().lookup(b"/hello.txt").expect("entry");
    assert_eq!(e.hash, legacy_stream_hash(&written), "v3 identity untouched");
}

#[test]
fn dax_ranged_splice_two_live_mappings_of_one_node() {
    // gate23-P1 shape: the guest faults a large MAP_SHARED mapping in
    // window-sized granules, so the node holds SEVERAL live writable
    // mappings. Window offsets are disjoint by construction, so every
    // dirty page resolves to exactly one mapping and the splice must run
    // (the old one-mapping precondition declined every such node).
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (sock, fc) = FakeFc::spawn(&cache);
    let fs = mount_agentvfs_versioned(&bootstrap, &blobs, &cache, b"4\n", Some(&sock));
    let inode = copy_up_hello(&fs, &cache);
    let ctx = Context::default();
    let mut handler = RecordingHandler::default();
    // Chunk 0 via the first granule, chunk 1 via the second.
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        0x100000,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .expect("WRITE mapping granule 1 (file [0, 1 MiB))");
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0x100000,
        0x100000,
        SetupmappingFlags::WRITE.bits(),
        0x600000,
        &mut handler,
    )
    .expect("WRITE mapping granule 2 (file [1 MiB, 2 MiB))");

    // One dirty page under EACH granule: file offsets 0x3000 (chunk 0) and
    // 0x103000 (chunk 1) — distinct mappings, distinct chunks.
    let mut expected = hello_base();
    expected[0x3000..0x3008].copy_from_slice(b"granule1");
    expected[0x103000..0x103008].copy_from_slice(b"granule2");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write");

    fc.queue_pages(&[
        (0x400000 + 0x3000) / 4096,
        (0x600000 + 0x3000) / 4096, // granule 2's window page of file offset 0x103000
    ]);
    let outcome = fs.checkpoint_handle().commit().expect("ranged commit");
    assert!(outcome.ingest.tracked);
    assert_eq!(outcome.ingest.dirty_pages, 2);
    assert_eq!(
        outcome.ingest.ranged_chunks_rehashed, 2,
        "a dirty page under each of the two mappings re-hashes both chunks"
    );
    assert_eq!(outcome.ingest.ranged_chunks_reused, 0);
    assert_eq!(
        read_content(&fs, inode, 0x200000),
        expected,
        "splice reads byte-identical with two live mappings"
    );

    // A second cycle with dirt ONLY in granule 2's region: chunk 1
    // re-hashed, chunk 0 reused from the ranged predecessor — the
    // multi-mapping splice is repeatable, not a first-fault accident.
    expected[0x150000..0x150005].copy_from_slice(b"cycle");
    std::fs::write(scratch_path(&cache, inode), &expected).expect("window write 2");
    fc.queue_pages(&[(0x600000 + 0x50000) / 4096]);
    let outcome = fs.checkpoint_handle().commit().expect("ranged commit 2");
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 1);
    assert_eq!(outcome.ingest.ranged_chunks_reused, 1);
    assert_eq!(read_content(&fs, inode, 0x200000), expected);
}

#[test]
fn dax_save_state_never_fetches_and_captures_bitmap_only_dirt() {
    // gate23-P2: save_state runs inside FC's synchronous snapshot flow —
    // a window-dirty fetch there circular-waits against the vmm lock — so
    // the save path must issue ZERO fetches (the counter proves it; the
    // fake server panics on any unexpected one), while a live-write
    // scratch whose flags a tracked commit already cleared (bitmap-only
    // dirt — the normal Phase 22/23 state) still lands in the capture via
    // the conservative whole-file pass.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let (fs, fc, inode) = ranged_preamble(&bootstrap, &blobs, &cache);

    // Window write + tracked commit: flags cleared afterwards, the mapping
    // stays live — from here the scratch is dirty only in the bitmap sense.
    let mut written = hello_base();
    written[0x4100..0x4108].copy_from_slice(b"snapshot");
    std::fs::write(scratch_path(&cache, inode), &written).expect("window write");
    fc.queue_pages(&[hello_page(0x4100)]);
    let outcome = fs.checkpoint_handle().commit().expect("tracked commit");
    assert!(outcome.ingest.tracked);
    assert_eq!(outcome.ingest.ranged_chunks_rehashed, 1);
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(false), "flags cleared");
    assert_eq!(fc.fetch_count(), 1, "only the checkpoint fetched so far");

    // A post-commit window write, then save_state: no fetch, and the write
    // is captured anyway (the live mapping re-arms the conservative pass).
    let mut after = written.clone();
    after[0x4200..0x4204].copy_from_slice(b"fork");
    std::fs::write(scratch_path(&cache, inode), &after).expect("window write 2");
    let blob = fs.save_state().expect("save_state without a fetch");
    assert_eq!(fc.fetch_count(), 1, "save_state issued zero window-dirty fetches");
    drop(fs); // "kill"

    // Restore side: the post-commit window write reads back — the capture
    // carried the bitmap-only dirt, nothing was lost to the timeout path.
    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    fs2.restore_state(&blob).expect("restore_state");
    let ctx = Context::default();
    let entry = fs2
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup on restore side");
    assert_eq!(read_content(&fs2, entry.inode, 0x200000), after);
}

/// p91: a DAX-marked inode must never take the compound-RO path — the
/// guest's compound fill attaches page-cache folios, and an inode holding
/// both page-cache folios and DAX exceptional entries trips fs/dax.c's
/// get_next_unlocked_entry WARN_ON_ONCE(!xa_is_value) and the DAX fault
/// errors (the p91 sweep's guest SIGBUS on the compound kernel +
/// dax=inode mount combination; the pre-p91 vmlinuz-dax pick never offered
/// the opcode, so the mix is new). The daemon declines; unmarked files
/// still compound.
#[test]
fn compound_ro_declines_dax_marked_inodes() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let ctx = Context::default();

    // Mark /etc: issue (15 B — well under the compound cap) is marked.
    let fs = mount_agentvfs_prefixed(true, &["/etc"], &[], &bootstrap, &blobs, &cache);
    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup /etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup /etc/issue");
    assert_ne!(issue.attr_flags & FUSE_ATTR_DAX, 0, "the mark applied");
    let (out, content) = fs
        .compound_ro(&ctx, issue.inode, 128 * 1024)
        .expect("compound_ro on a marked inode");
    assert_eq!(out.content_size, 0, "a DAX-marked inode must decline");
    assert!(content.is_empty(), "a decline's reply is empty");
    drop(fs); // one live writer per store: each leg remounts the same one

    // Mark /usr instead: the same file is unmarked and compounds.
    let fs = mount_agentvfs_prefixed(true, &["/usr"], &[], &bootstrap, &blobs, &cache);
    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup /etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup /etc/issue");
    assert_eq!(issue.attr_flags & FUSE_ATTR_DAX, 0, "unmarked outside the scope");
    let (out, content) = fs
        .compound_ro(&ctx, issue.inode, 128 * 1024)
        .expect("compound_ro on an unmarked inode");
    assert_eq!(out.content_size, 15);
    assert_eq!(content, b"agentvfs smoke\n");
    drop(fs); // same store remounts again below

    // Control: DAX disabled entirely — the decline never fires.
    let fs = mount_agentvfs(false, &bootstrap, &blobs, &cache);
    let etc = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
        .expect("lookup /etc");
    let issue = fs
        .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
        .expect("lookup /etc/issue");
    let (out, content) = fs
        .compound_ro(&ctx, issue.inode, 128 * 1024)
        .expect("compound_ro with DAX off");
    assert_eq!(out.content_size, 15);
    assert_eq!(content, b"agentvfs smoke\n");
}

#[test]
fn dax_relless_open_scopes_and_fallbacks() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello");

    // Even when the daemon advertises, a guest that did not offer the bit
    // gets a real handle and no vendor FOPEN flag.
    let _ = fs.init(FsOptions::empty()).unwrap();
    let (handle, opts, _) = fs.open(&ctx, entry.inode, libc::O_RDONLY as u32, 0).unwrap();
    assert!(handle.is_some());
    assert!(!opts.contains(OpenOptions::AGENTVFS_RELLESS));
    fs.release(&ctx, entry.inode, 0, handle.unwrap(), false, false, None)
        .expect("stock release");

    let init = fs.init(FsOptions::all()).unwrap();
    assert!(init.contains(FsOptions::AGENTVFS_RELLESS));
    let (handle, opts, _) = fs.open(&ctx, entry.inode, libc::O_RDONLY as u32, 0).unwrap();
    assert_eq!(handle, None);
    assert!(opts.contains(OpenOptions::AGENTVFS_RELLESS));
    assert!(opts.contains(OpenOptions::NOFLUSH));
    assert!(opts.contains(OpenOptions::KEEP_CACHE));
    fs.release(&ctx, entry.inode, 0, 0, false, false, None)
        .expect("fh0 is a defensive no-op");

    // Writable opens and the post-copy-up node always take the real handle.
    let (handle, opts, _) = fs.open(&ctx, entry.inode, libc::O_WRONLY as u32, 0).unwrap();
    assert!(handle.is_some());
    assert!(!opts.contains(OpenOptions::AGENTVFS_RELLESS));
    fs.release(&ctx, entry.inode, 0, handle.unwrap(), false, false, None)
        .expect("writable release");
    let (handle, opts, _) = fs.open(&ctx, entry.inode, libc::O_RDONLY as u32, 0).unwrap();
    assert!(handle.is_some());
    assert!(!opts.contains(OpenOptions::AGENTVFS_RELLESS));
    fs.release(&ctx, entry.inode, 0, handle.unwrap(), false, false, None)
        .expect("post-copy-up release");
}

/// p92 regression: pack-build chunk dedup can make a file's chunk list
/// non-contiguous in the blob (a duplicated chunk points backward). The
/// DAX map pipeline expresses a range as ONE fd+offset run, so such a file
/// is unmappable — and a marked-but-unmappable file turns guest read(2)s
/// into ENOSYS (the fsdig8wr fr_CA.utf8/LC_COLLATE failure: `cp -a /usr/lib`
/// died mid-copy, the WR_READBACK oracle caught the partial tree). The mark
/// must imply mappable: the layout predicate leaves the file UNMARKED, and
/// the guest reads it through the plain FUSE path.
#[test]
fn dax_dedup_fragmented_file_stays_unmarked() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("mkdir");
    // Two 1 MiB single-chunk patterns; a.bin = [P Q], b.bin = [Q P].
    // Whichever file the packer walks second has both chunks deduped to the
    // first's blob offsets — in swapped order, hence non-contiguous.
    let p: Vec<u8> = (0..1024 * 1024).map(|i| (i % 253) as u8).collect();
    let q: Vec<u8> = (0..1024 * 1024).map(|i| ((i * 7 + 1) % 251) as u8).collect();
    let a: Vec<u8> = [p.as_slice(), q.as_slice()].concat();
    let b: Vec<u8> = [q.as_slice(), p.as_slice()].concat();
    std::fs::write(src.join("a.bin"), &a).expect("write a.bin");
    std::fs::write(src.join("b.bin"), &b).expect("write b.bin");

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
        .arg("--compressor")
        .arg("none")
        .arg(&src)
        .output()
        .expect("run nydus-image");
    assert!(
        out.status.success(),
        "nydus-image failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let ea = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"a.bin\0").unwrap())
        .expect("lookup a.bin");
    let eb = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"b.bin\0").unwrap())
        .expect("lookup b.bin");
    let a_marked = ea.attr_flags & FUSE_ATTR_DAX != 0;
    let b_marked = eb.attr_flags & FUSE_ATTR_DAX != 0;
    assert_ne!(
        a_marked, b_marked,
        "exactly one of the two mirror files is dedup-fragmented"
    );
    let (frag_entry, frag_bytes) = if a_marked { (eb, &b) } else { (ea, &a) };

    let _ = fs.init(FsOptions::all()).unwrap();
    let (handle, opts, _) = fs.open(&ctx, frag_entry.inode, libc::O_RDONLY as u32, 0).unwrap();
    assert!(handle.is_some(), "an unmappable file must keep a real handle");
    assert!(!opts.contains(OpenOptions::AGENTVFS_RELLESS));
    fs.release(&ctx, frag_entry.inode, 0, handle.unwrap(), false, false, None)
        .expect("unmappable stock release");

    // The unmarked file still serves correct bytes through the plain FUSE
    // path — the guest-visible contract the p92 fix restores.
    assert_eq!(
        read_content(&fs, frag_entry.inode, frag_bytes.len() as u64),
        *frag_bytes,
        "unmarked (dedup-fragmented) file must read correctly via FUSE"
    );
    // And its setupmapping still declines loudly rather than mapping a
    // wrong range — the defensive ENOSYS stays as the backstop.
    let mut handler = RecordingHandler::default();
    let err = fs
        .setupmapping(&ctx, frag_entry.inode, 0, 0, 4096, 0, 0, &mut handler)
        .expect_err("unmappable file's setupmapping must decline");
    assert_eq!(err.raw_os_error(), Some(libc::ENOSYS));
}

/// p92 diagnostic (host-only, env-gated, ignored by default): mount the REAL
/// fsdig8wr DAX pack and probe /usr/lib/locale/fr_CA.utf8/LC_COLLATE — the
/// one file whose guest read(2) returned ENOSYS under DAX. Per-2MiB-unit
/// setupmapping + full read(2)-equivalent content oracle against the rootfs.
/// Run: P92_FIXTURE=/mnt/disk/agentstate/fc-fixture/fsdig8wr__pytest-5631 \
///   cargo test -p agentvfs --release --test dax p92_probe -- --ignored --nocapture
#[test]
#[ignore]
fn p92_lc_collate_pack_probe() {
    let Ok(fix) = std::env::var("P92_FIXTURE") else {
        eprintln!("P92_FIXTURE unset — skipping");
        return;
    };
    let fix = PathBuf::from(fix);
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
    let fs = mount_agentvfs_prefixed(
        true,
        &["/usr"],
        &[],
        &fix.join("boot-dax.rafs"),
        &fix.join("blobs-dax"),
        &cache,
    );
    let ctx = Context::default();
    let mut ino = 1u64;
    for comp in ["usr", "lib", "locale", "fr_CA.utf8", "LC_COLLATE"] {
        let name = std::ffi::CString::new(comp).unwrap();
        ino = fs
            .lookup(&ctx, ino, &name)
            .unwrap_or_else(|e| panic!("lookup {comp}: {e}"))
            .inode;
    }
    let entry = fs
        .getattr(&ctx, ino, None)
        .expect("getattr LC_COLLATE")
        .0;
    let size = entry.st_size as u64;
    eprintln!("LC_COLLATE size={size}");

    // Per-2MiB-unit setupmapping (the guest's dmap unit).
    let mut handler = RecordingHandler::default();
    let mut off = 0u64;
    while off < size {
        let len = std::cmp::min(0x200000, size - off);
        match fs.setupmapping(&ctx, ino, 0, off, len, 0, off, &mut handler) {
            Ok(()) => eprintln!("  unit @{off:#x} len {len:#x}: OK"),
            Err(e) => eprintln!("  unit @{off:#x} len {len:#x}: FAIL {e}"),
        }
        off += 0x200000;
    }

    // Whole-file content oracle through the daemon read path.
    let got = read_content(&fs, ino, size);
    let want = std::fs::read(
        "/mnt/disk/agentstate/fc-fixture/fsdig8wr__pytest-5631/rootfs/usr/lib/locale/fr_CA.utf8/LC_COLLATE",
    )
    .expect("rootfs original");
    assert_eq!(got.len(), want.len(), "length mismatch");
    assert_eq!(got, want, "content mismatch");
    eprintln!("content oracle: OK");
}

/// Minimal ZeroCopyReader over a byte slice (the tests/vfs.rs SliceReader
/// pattern — test crates don't share helpers).
#[derive(Default)]
struct SliceReader {
    data: Vec<u8>,
    pos: usize,
}

impl SliceReader {
    fn new(data: &[u8]) -> Self {
        Self { data: data.to_vec(), pos: 0 }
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

/// p96 regression (the v29 gate's pylint orig-98 failure): pip's editable
/// install rewrites the MARKED site-packages/easy-install.pth in place
/// (copy-up → scratch); python startup then re-reads it through the DAX
/// window. The FUSE write path staged the new content WITHOUT updating the
/// scratch file — with O_TRUNC the scratch sat at 0 bytes, the next read's
/// setupmapping answered EINVAL, and the guest's read(2) failed
/// "Invalid argument"; with a plain append the window silently served the
/// pre-write bytes. The scratch is the DAX data plane: FUSE writes to a
/// scratch-backed node must write through to it.
#[test]
fn dax_scratch_reflects_fuse_writes() {
    // Case A — O_TRUNC rewrite (pip's open(path, 'w') shape): the scratch
    // must carry the new content, and a read setupmapping must not EINVAL.
    {
        let (_tmp, bootstrap, blobs, cache) = build_fixture();
        let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
        let ctx = Context::default();
        let entry = fs
            .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
            .expect("lookup hello.txt");
        assert_ne!(entry.attr_flags & FUSE_ATTR_DAX, 0, "marked");
        let (handle, _, _) = fs
            .open(&ctx, entry.inode, (libc::O_RDWR | libc::O_TRUNC) as u32, 0)
            .expect("open O_RDWR|O_TRUNC");
        let data = b"rewritten via the FUSE write path\n";
        let mut r = SliceReader::new(data);
        let h = handle.unwrap();
        let n = fs
            .write(&ctx, entry.inode, h, &mut r, data.len() as u32, 0, None, false, 0, 0)
            .expect("write");
        assert_eq!(n, data.len());
        // pip CLOSED before python read — the staged drain rides release.
        fs.release(&ctx, entry.inode, 0, h, false, false, None).expect("release");
        // The DAX data plane must already carry the write (the guest can map
        // and read it back without any further daemon round trip).
        assert_eq!(
            std::fs::read(scratch_path(&cache, entry.inode)).expect("read scratch"),
            data,
            "scratch must mirror the FUSE write (O_TRUNC left it at 0 bytes — the pylint EINVAL)"
        );
        let mut handler = RecordingHandler::default();
        fs.setupmapping(&ctx, entry.inode, 0, 0, 4096, 0, 0x400000, &mut handler)
            .expect("read setupmapping post-rewrite must not EINVAL");
        // The FUSE read path stays the content oracle.
        assert_eq!(read_content(&fs, entry.inode, data.len() as u64), data);
    }
    // Case B — append (no truncate): the scratch must extend with the
    // staged append; pre-fix it silently served the pre-write bytes.
    {
        let (_tmp, bootstrap, blobs, cache) = build_fixture();
        let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
        let ctx = Context::default();
        let etc = fs
            .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"etc\0").unwrap())
            .expect("lookup /etc");
        let issue = fs
            .lookup(&ctx, etc.inode, std::ffi::CStr::from_bytes_with_nul(b"issue\0").unwrap())
            .expect("lookup /etc/issue");
        let (handle, _, _) = fs
            .open(&ctx, issue.inode, (libc::O_RDWR | libc::O_APPEND) as u32, 0)
            .expect("open O_RDWR|O_APPEND");
        let mut r = SliceReader::new(b"++dax");
        let h = handle.unwrap();
        fs.write(&ctx, issue.inode, h, &mut r, 5, 15, None, false, 0, 0)
            .expect("append write");
        fs.release(&ctx, issue.inode, 0, h, false, false, None).expect("release");
        let mut want = b"agentvfs smoke\n".to_vec();
        want.extend_from_slice(b"++dax");
        assert_eq!(
            std::fs::read(scratch_path(&cache, issue.inode)).expect("read scratch"),
            want,
            "scratch must mirror the FUSE append (pre-fix: silent stale bytes through the window)"
        );
        assert_eq!(read_content(&fs, issue.inode, want.len() as u64), want);
    }
}

// ---------------------------------------------------------------------------
// p124 — DAX sizing levers: first-touch whole-run prefetch + churn re-map gauge
// ---------------------------------------------------------------------------

/// p124 T1 fixture: one 3 MiB file (three 1 MiB chunks = two 2 MiB mapping
/// units — a tail-unit map's range fetch covers ONE chunk, so the whole-run
/// fetch is observable as the other chunks appearing in the cache file
/// un-faulted) plus a 15-byte second file for the per-file latch.
fn build_run_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, Vec<u8>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("mkdir");
    let big: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    std::fs::write(src.join("big.bin"), &big).expect("write big.bin");
    std::fs::write(src.join("small.txt"), b"run fixture\n").expect("write small.txt");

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
        .arg("--compressor")
        .arg("none")
        .arg(&src)
        .output()
        .expect("run nydus-image");
    assert!(
        out.status.success(),
        "nydus-image failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    (tmp, bootstrap, blobs, cache, big)
}

/// p124: the env-knob lock for the run-prefetch pins (the tests/vfs.rs
/// NOTIFY_ENV_LOCK pattern — set/remove under a process-global mutex so
/// parallel tests in this binary never see a half-set knob).
static RUN_PREFETCH_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn dax_run_prefetch_fetches_whole_run_once_per_file() {
    // p124 T1: the FIRST map of a file materializes the file's WHOLE chunk
    // run — mapping only big.bin's tail unit must leave chunks 0–1 already
    // in the cache file (the range fetch it replaces would leave them out)
    // — and the warmed latch fires once per FILE, not per map. The
    // per-mount counter is the assertable twin of the `dax.prefetch_run`
    // census gauge. The knob is default-OFF (the p124 A/B PARK verdict):
    // this pin opts in explicitly.
    let _guard = RUN_PREFETCH_ENV_LOCK.lock().unwrap();
    std::env::set_var("AGENTVFS_DAX_RUN_PREFETCH", "1");
    let (_tmp, bootstrap, blobs, cache, big) = build_run_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"big.bin\0").unwrap())
        .expect("lookup big.bin");
    assert_ne!(entry.attr_flags & FUSE_ATTR_DAX, 0, "big.bin must be DAX-marked");

    // First touch: the tail unit only (file [2 MiB, 3 MiB) — chunk 2).
    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, entry.inode, 0, 0x200000, 12, 0, 0, &mut handler)
        .expect("tail-unit mapping");
    assert_eq!(
        fs.dax_run_prefetches_for_test(),
        1,
        "the first map fires the run fetch"
    );
    // The map geometry is unchanged: the tail unit maps at chunk 2's blob
    // position, and the pre-existing materialized-end clamp shortens it to
    // the covering chunk — exactly what the range fetch produced before T1.
    assert_eq!(handler.maps.len(), 1);
    assert_eq!(handler.maps[0].len, 0x100000, "geometry unchanged (clamp)");
    let chunk2 = handler.maps[0].fd_offset;
    assert_eq!(chunk2 % 4096, 0, "fd offset page-aligned");
    // The run fetch pulled the WHOLE run: chunk 0's bytes sit one mapping
    // unit below chunk 2 — content the tail-range fetch never touches.
    let data = std::fs::read(cache_data_file(&cache)).expect("cache data file");
    let chunk0 = (chunk2 - 0x200000) as usize;
    assert_eq!(
        &data[chunk0..chunk0 + 0x100000],
        &big[..0x100000],
        "chunk 0 materialized by the first-touch run fetch, not by a fault"
    );

    // Second map of the same file (head unit): the latch holds — no second
    // run fetch — and the map serves the run-fetched bytes.
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("head-unit mapping");
    assert_eq!(
        fs.dax_run_prefetches_for_test(),
        1,
        "a warmed file never re-fetches its run"
    );
    let head = handler.maps.last().expect("head map");
    let data = std::fs::read(cache_data_file(&cache)).expect("cache data file");
    assert_eq!(
        &data[head.fd_offset as usize..head.fd_offset as usize + 16],
        &big[..16],
        "the head map serves the run-fetched chunk 0"
    );

    // A different file's first map is its own run: one fetch per file.
    let small = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"small.txt\0").unwrap())
        .expect("lookup small.txt");
    fs.setupmapping(&ctx, small.inode, 0, 0, 12, 0, 0x800000, &mut handler)
        .expect("small-file mapping");
    assert_eq!(fs.dax_run_prefetches_for_test(), 2, "one run fetch per file");
    std::env::remove_var("AGENTVFS_DAX_RUN_PREFETCH");
}

#[test]
/// p124 F1 flip: with the knob UNSET the first-touch whole-run prefetch is
/// OFF — maps ride the plain range fetch and the counter stays at zero
/// (the default-off pin; `=1` opts in, pinned by
/// `dax_run_prefetch_fetches_whole_run_once_per_file`).
fn dax_run_prefetch_default_off() {
    let _guard = RUN_PREFETCH_ENV_LOCK.lock().unwrap();
    std::env::remove_var("AGENTVFS_DAX_RUN_PREFETCH");
    let (_tmp, bootstrap, blobs, cache, _big) = build_run_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"big.bin\0").unwrap())
        .expect("lookup big.bin");
    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, entry.inode, 0, 0x200000, 12, 0, 0, &mut handler)
        .expect("tail-unit mapping");
    assert_eq!(
        fs.dax_run_prefetches_for_test(),
        0,
        "default-off: no whole-run fetch"
    );
}

#[test]
fn dax_churn_remap_gauge_counts_map_remove_remap() {
    // p124 T3: the removed-ranges memo turns a map→remove→map cycle into a
    // counted reclaim-churn re-map (the `dax.remap` census gauge; the
    // per-mount counter is the assertable twin). A re-map CONSUMES the
    // memo entry: the same range mapped again without an intervening
    // remove is not churn, and each remove→map cycle counts exactly once.
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let entry = fs
        .lookup(&ctx, 1, std::ffi::CStr::from_bytes_with_nul(b"hello.txt\0").unwrap())
        .expect("lookup hello.txt");
    let mut handler = RecordingHandler::default();

    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("map 1");
    assert_eq!(fs.dax_churn_remaps_for_test(), 0, "a first map is not churn");

    fs.removemapping(
        &ctx,
        entry.inode,
        vec![RemovemappingOne {
            moffset: 0x400000,
            len: 0x200000,
        }],
        &mut handler,
    )
    .expect("remove 1");
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("map 2 (the churn re-map)");
    assert_eq!(
        fs.dax_churn_remaps_for_test(),
        1,
        "map→remove→map counts one churn re-map"
    );

    // The re-map consumed the memo entry: no remove in between, no churn.
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("map 3 (same range, no remove)");
    assert_eq!(fs.dax_churn_remaps_for_test(), 1);

    // The cycle is repeatable.
    fs.removemapping(
        &ctx,
        entry.inode,
        vec![RemovemappingOne {
            moffset: 0x400000,
            len: 0x200000,
        }],
        &mut handler,
    )
    .expect("remove 2");
    fs.setupmapping(&ctx, entry.inode, 0, 0, 12, 0, 0x400000, &mut handler)
        .expect("map 4 (second cycle)");
    assert_eq!(
        fs.dax_churn_remaps_for_test(),
        2,
        "each remove→map cycle counts once"
    );
}

#[test]
fn merge_back_refuses_writable_dax_until_unmap_and_checkpoint() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello_closed(&fs, &cache);
    let c1 = fs.checkpoint_handle().commit().unwrap().commit;
    let mut handler = RecordingHandler::default();
    fs.setupmapping(
        &ctx,
        inode,
        0,
        0,
        4096,
        SetupmappingFlags::WRITE.bits(),
        0x400000,
        &mut handler,
    )
    .unwrap();
    let (_source_tmp, source) = pack_source();
    let m1 = descendant(&source, &fs, &c1);

    let error = fs
        .merge_back(&source, &m1, "remotes/integration/main", &c1)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(c1));

    fs.removemapping(
        &ctx,
        inode,
        vec![RemovemappingOne {
            moffset: 0x400000,
            len: 0x200000,
        }],
        &mut handler,
    )
    .unwrap();
    let error = fs
        .merge_back(&source, &m1, "remotes/integration/main", &c1)
        .unwrap_err();
    assert_eq!(
        error.kind(),
        io::ErrorKind::WouldBlock,
        "unmapping alone does not discharge the dirty scratch"
    );
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(c1));

    let c2 = fs.checkpoint_handle().commit().unwrap().commit;
    let m2 = descendant(&source, &fs, &c2);
    fs.merge_back(&source, &m2, "remotes/integration/second", &c2)
        .unwrap();
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(m2));
}

#[test]
fn merge_back_refuses_deferred_scratch_truncate_without_dirty_or_write_mapping() {
    let (_tmp, bootstrap, blobs, cache) = build_fixture();
    let fs = mount_agentvfs(true, &bootstrap, &blobs, &cache);
    let ctx = Context::default();
    let inode = copy_up_hello_closed(&fs, &cache);
    let long = fs.checkpoint_handle().commit().unwrap().commit;
    let mut stat = zeroed_stat();
    stat.st_size = 15;
    fs.setattr(&ctx, inode, stat, None, SetattrValid::SIZE)
        .unwrap();
    let short = fs.checkpoint_handle().commit().unwrap().commit;
    fs.rollback(&long).unwrap();

    let mut handler = RecordingHandler::default();
    fs.setupmapping(&ctx, inode, 0, 0, 4096, 0, 0x400000, &mut handler)
        .unwrap();
    fs.rollback(&short).unwrap();
    assert_eq!(fs.dax_scratch_defer_for_test(inode), Some(15));
    assert_eq!(fs.dax_scratch_dirty_for_test(inode), Some(false));
    assert!(handler.maps.iter().all(|map| map.flags == 0));

    let (_source_tmp, source) = pack_source();
    let merged = descendant(&source, &fs, &short);
    let error = fs
        .merge_back(&source, &merged, "remotes/integration/main", &short)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(short));

    fs.removemapping(
        &ctx,
        inode,
        vec![RemovemappingOne {
            moffset: 0x400000,
            len: 0x200000,
        }],
        &mut handler,
    )
    .unwrap();
    assert_eq!(fs.dax_scratch_defer_for_test(inode), None);
    fs.merge_back(&source, &merged, "remotes/integration/main", &short)
        .unwrap();
    assert_eq!(fs.object_store().read_ref("main").unwrap(), Some(merged));
}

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
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use fuse_backend_rs::abi::fuse_abi::{stat64, SetattrValid, FUSE_ATTR_DAX};
use fuse_backend_rs::abi::virtio_fs::{RemovemappingOne, SetupmappingFlags};
use fuse_backend_rs::api::filesystem::{Context, FileSystem, ZeroCopyWriter};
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
    let json = &blob2[b"AVFSST01".len()..];
    let v: serde_json::Value = serde_json::from_slice(json).expect("blob json");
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

    // The RO record serializes with writable=false (v3 shape).
    fs.commit().expect("commit");
    let blob = fs.save_state().expect("save_state");
    let v: serde_json::Value =
        serde_json::from_slice(&blob[b"AVFSST01".len()..]).expect("blob json");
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
    let v: serde_json::Value =
        serde_json::from_slice(&blob[b"AVFSST01".len()..]).expect("blob json");
    assert_eq!(v["version"], 3, "v3 blob");
    assert_eq!(v["dax_mappings"][0]["writable"], true);

    // Restore-side readback oracle: a fresh daemon on the same store reads
    // the written bytes from the captured tree.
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
    // the restored tree and re-maps RW.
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

    // Doctor the v3 blob into an authentic v2 shape: version 2, no
    // `writable` on mapping records, no `scratch` on nodes.
    let mut v: serde_json::Value =
        serde_json::from_slice(&blob[b"AVFSST01".len()..]).expect("blob json");
    v["version"] = serde_json::json!(2);
    for rec in v["dax_mappings"].as_array_mut().expect("mappings") {
        rec.as_object_mut().unwrap().remove("writable");
    }
    for node in v["table"]["nodes"].as_array_mut().expect("nodes") {
        node.as_object_mut().unwrap().remove("scratch");
    }
    let mut v2blob = b"AVFSST01".to_vec();
    serde_json::to_writer(&mut v2blob, &v).expect("encode v2 blob");

    // v2 decodes: records default to read-only and restore exactly as a
    // pre-writable-DAX capture would.
    let cache2 = cache.parent().unwrap().join("cache2");
    std::fs::create_dir_all(&cache2).expect("mkdir cache2");
    let fs2 = mount_agentvfs_at(true, &bootstrap, &blobs, &cache2, &cache.join("store"));
    fs2.restore_state(&v2blob).expect("v2 blob decodes");
    let mut handler2 = RecordingHandler::default();
    let n = fs2
        .restore_dax_mappings(&mut handler2)
        .expect("restore_dax_mappings");
    assert_eq!(n, 1);
    assert_eq!(handler2.maps[0].flags, 0, "v2 records re-map read-only");
    assert_eq!(fs2.dax_scratch_len_for_test(), 0, "no scratches in a v2 capture");

    // Fail closed on version skew: a newer-than-v3 blob is rejected, never
    // silently downgraded (the Phase 20 precedent).
    let mut v4 = v.clone();
    v4["version"] = serde_json::json!(4);
    let mut v4blob = b"AVFSST01".to_vec();
    serde_json::to_writer(&mut v4blob, &v4).expect("encode v4 blob");
    let err = fs2.restore_state(&v4blob).expect_err("v4 must fail closed");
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
    let mut v: serde_json::Value =
        serde_json::from_slice(&blob[b"AVFSST01".len()..]).expect("blob json");
    v["dax_mappings"].as_array_mut().unwrap().push(serde_json::json!({
        "node": 999999u64,
        "foffset": 0,
        "len": 4096,
        "moffset": 0xA00000u64,
        "writable": false,
    }));
    let mut blob = b"AVFSST01".to_vec();
    serde_json::to_writer(&mut blob, &v).expect("encode doctored blob");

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

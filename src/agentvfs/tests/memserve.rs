//! Phase 9b tests (design A): the uffd-served restore path — spec
//! docs/superpowers/specs/2026-08-01-agentvfs-phase9b-runtime-cow-design.md.
//! The uffd-backed tests are hermetic (no QEMU) but need /dev/userfaultfd
//! access; they print a skip line and pass when it's unavailable. Phase 12
//! Track C adds the warm-pool slot tests at the bottom; its one live-QEMU
//! test is opt-in via QEMU_BIN.

use std::io::{Read, Write};
use std::os::unix::io::RawFd;

use agentvfs::hash::{Hash, ZERO_HASH};
use agentvfs::memsnap::{
    encode_manifest, split_stream, zero_chunk_hash, BlockManifest, Manifest,
    MANIFEST_VERSION_BITMAP,
};
use agentvfs::memserve::{
    cached_chunks, clawback, inject_register_uffd, load_manifest, parse_memfd_vmas, serve_loop,
    ChunkSource, FetchingChunks, LocalChunks, ServeFetchStats, shared_chunks,
};
use agentvfs::pack_store::MemStore;

const PAGE: usize = 4096;

fn page(fill: u8) -> Vec<u8> {
    vec![fill; PAGE]
}

fn chunk_body(fill: u8) -> Vec<u8> {
    let mut b = (PAGE as u64).to_le_bytes().to_vec();
    b.extend_from_slice(&page(fill));
    b
}

fn fixture() -> (tempfile::TempDir, MemStore, Hash, Manifest) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let ha = store.write_record(b"chunk", &chunk_body(0xAA)).expect("chunk A");
    let hb = store.write_record(b"chunk", &chunk_body(0xBB)).expect("chunk B");
    let m = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: Vec::new(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: b"pc.ram".to_vec(),
            used_length: (4 * PAGE) as u64,
            page_hashes: vec![ha, zero_chunk_hash(), hb, zero_chunk_hash()],
        }],
        tail_hash: ZERO_HASH,
        branch: "main".to_string(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&m).expect("encode");
    let mh = store.write_record(b"mman", &mbody).expect("mman");
    store.commit().expect("commit");
    (dir, store, mh, m)
}

fn uffd_available() -> bool {
    let fd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    let uffd = unsafe { libc::ioctl(fd, 0xAA00, 0) };
    let ok = uffd >= 0;
    if ok {
        unsafe { libc::close(uffd) };
    }
    unsafe { libc::close(fd) };
    ok
}

fn memfd_page_array(npages: usize) -> (RawFd, *mut u8) {
    let fd = unsafe { libc::memfd_create(c"pc.ram".as_ptr(), 0) };
    assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
    let r = unsafe { libc::ftruncate(fd, (npages * PAGE) as i64) };
    assert_eq!(r, 0);
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            npages * PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    (fd, p as *mut u8)
}

#[test]
fn family_page_cache_reuses_decoded_pages() {
    let (_dir, store, _mh, manifest) = fixture();
    let chunks = cached_chunks(shared_chunks(LocalChunks::new(store)), 64);
    let first = manifest.blocks[0].page_hashes[0];
    let second = manifest.blocks[0].page_hashes[2];
    for (hash, fill) in [(first, 0xAA), (first, 0xAA), (second, 0xBB), (second, 0xBB)] {
        let mut buf = vec![0u8; PAGE];
        chunks.page_into(&hash, &mut buf).expect("cached page");
        assert_eq!(buf, page(fill));
    }
    assert_eq!(chunks.page_cache_stats(), Some((2, 2)));
    let mut short = vec![0u8; PAGE / 2];
    assert!(chunks.page_into(&first, &mut short).is_err());
    assert_eq!(chunks.page_cache_stats(), Some((2, 2)));
}

#[test]
fn parse_memfd_vmas_extracts_ranges() {
    let maps = "\
55c9d8a00000-55c9d8c00000 r--p 00000000 08:01 100 /usr/bin/qemu
7f0a00000000-7f0a20000000 rw-s 00000000 00:05 424242 /memfd:pc.ram (deleted)
7f0a20000000-7f0a20100000 rw-p 00000000 00:00 0
7f0a30000000-7f0a30010000 rw-s 00080000 00:05 424243 /memfd:pc.ram (deleted)";
    let vmas = parse_memfd_vmas(maps, 0x20000000);
    assert_eq!(vmas.len(), 1);
    assert_eq!(vmas[0].start, 0x7f0a00000000);
    assert_eq!(vmas[0].end, 0x7f0a20000000);
    assert_eq!(vmas[0].file_off, 0);
}

#[test]
fn clawback_rewrites_present_pages_only() {
    let (_dir, store, _mh, m) = fixture();
    let (fd, p) = memfd_page_array(4);
    let map = unsafe { std::slice::from_raw_parts_mut(p, 4 * PAGE) };
    // garbage into pages 0 (should become 0xAA), 1 (zero slot), 3 (zero slot);
    // leave page 2 missing — clawback must not touch it
    map[0..PAGE].copy_from_slice(&page(0x77));
    map[PAGE..2 * PAGE].copy_from_slice(&page(0x77));
    map[3 * PAGE..4 * PAGE].copy_from_slice(&page(0x77));

    let fixed = clawback(map, &m.blocks[0], &shared_chunks(LocalChunks::new(store))).expect("clawback");
    assert_eq!(fixed, 3);
    assert_eq!(&map[0..PAGE], &page(0xAA)[..]);
    assert_eq!(&map[PAGE..2 * PAGE], &[0u8; PAGE][..]);
    assert_eq!(&map[3 * PAGE..4 * PAGE], &[0u8; PAGE][..]);
    // page 2 was never populated: mincore must still report it absent
    let mut present = [0u8; 4];
    let r = unsafe { libc::mincore(p as *mut libc::c_void, 4 * PAGE, present.as_mut_ptr()) };
    assert_eq!(r, 0);
    assert_eq!(present[2] & 1, 0);
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::close(fd);
    }
}

#[test]
fn join_stream_light_round_trips_through_the_9a_parser() {
    // build a real snapshot with split_stream, then join --light it and
    // verify the 9a parser accepts the result with the same geometry and
    // all-zero page slots
    let (_dir, _store, _mh, _m) = fixture();
    // synthesize a stream: reuse the fixture store, but split a real stream
    let root = agentvfs::hash::object_hash(b"x", b"y");
    let mut stream = Vec::new();
    stream.extend_from_slice(&0x5145_564du32.to_be_bytes());
    stream.extend_from_slice(&3u32.to_be_bytes());
    stream.push(0x07);
    stream.extend_from_slice(&4u32.to_be_bytes());
    stream.extend_from_slice(b"pc-m");
    // ram START: section_id 3, "ram", instance 0, version 4
    stream.push(0x01);
    stream.extend_from_slice(&3u32.to_be_bytes());
    stream.push(3);
    stream.extend_from_slice(b"ram");
    stream.extend_from_slice(&0u32.to_be_bytes());
    stream.extend_from_slice(&4u32.to_be_bytes());
    stream.extend_from_slice(&(((512 * PAGE as u64) + PAGE as u64) | 0x04).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.extend_from_slice(&(512 * PAGE as u64).to_be_bytes());
    stream.push(7);
    stream.extend_from_slice(b"dev.rom");
    stream.extend_from_slice(&(PAGE as u64).to_be_bytes());
    // pc.ram: page at slot 0 (sub-1MiB, rides the light stream), zero at
    // slot 1, page at slot 300 (>= 1 MiB, lazy). dev.rom: one page.
    stream.extend_from_slice(&(0u64 | 0x08).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.extend_from_slice(&page(0xAA));
    stream.extend_from_slice(&((PAGE as u64) | 0x02).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.push(0);
    stream.extend_from_slice(&((300 * PAGE as u64) | 0x08).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.extend_from_slice(&page(0xBB));
    stream.extend_from_slice(&(0u64 | 0x08).to_be_bytes());
    stream.push(7);
    stream.extend_from_slice(b"dev.rom");
    stream.extend_from_slice(&page(0xCC));
    stream.extend_from_slice(&0x10u64.to_be_bytes());
    stream.push(0x7e);
    stream.extend_from_slice(&3u32.to_be_bytes());
    // device tail: a FULL section + EOF
    stream.push(0x04);
    stream.extend_from_slice(&7u32.to_be_bytes());
    stream.push(3);
    stream.extend_from_slice(b"dev");
    stream.extend_from_slice(&0u32.to_be_bytes());
    stream.extend_from_slice(&1u32.to_be_bytes());
    stream.extend_from_slice(b"DEVSTATE");
    stream.push(0x7e);
    stream.extend_from_slice(&7u32.to_be_bytes());
    stream.push(0x00);
    let _ = root;

    let mh = split_stream(&mut &stream[..], &mut MemStore::open(_dir.path()).unwrap()).unwrap();
    // the split committed new records; re-open the store to see them
    let store = MemStore::open(_dir.path()).unwrap();
    let mut light = Vec::new();
    agentvfs::memsnap::join_stream_light(&store, &mh, b"pc.ram", &mut light).unwrap();
    // page-light: the lazy block's pages are gone, the small block's ride
    assert!(light.len() < stream.len());
    assert!(light.windows(PAGE).any(|w| w == &page(0xAA)[..])); // sub-1MiB rides
    assert!(!light.windows(PAGE).any(|w| w == &page(0xBB)[..])); // >= 1 MiB lazy
    assert!(light.windows(PAGE).any(|w| w == &page(0xCC)[..]));
    // and the 9a parser accepts it: pc.ram all-zero, dev.rom restored
    let mut store2 = MemStore::open(_dir.path()).unwrap();
    let mh2 = split_stream(&mut &light[..], &mut store2).unwrap();
    let m2 = load_manifest(&store2, &mh2).unwrap();
    assert_eq!(m2.blocks.len(), 2);
    assert_eq!(m2.blocks[0].used_length, 512 * PAGE as u64);
    let zero = zero_chunk_hash();
    assert!(m2.blocks[0].page_hashes[1..].iter().all(|h| *h == zero));
    assert_ne!(m2.blocks[0].page_hashes[0], zero); // slot 0 rode the stream
    assert_eq!(m2.blocks[1].name, b"dev.rom");
    assert_ne!(m2.blocks[1].page_hashes[0], zero);
}

#[test]
fn serve_loop_serves_faults_from_store() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (_dir, _store, _mh, m) = fixture();
    let (fd, p) = memfd_page_array(4);
    // register uffd MISSING on our own VMA (the hermetic half of the design:
    // same machinery as the injected registration, minus ptrace)
    let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(devfd >= 0);
    let uffd = unsafe { libc::ioctl(devfd, 0xAA00, 0) };
    assert!(uffd >= 0, "USERFAULTFD_IOC_NEW: {}", std::io::Error::last_os_error());
    unsafe { libc::close(devfd) };
    let mut api = [0u8; 24];
    api[..8].copy_from_slice(&0xAAu64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC018_AA3F, api.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_API: {}", std::io::Error::last_os_error());
    let mut reg = [0u8; 32];
    reg[0..8].copy_from_slice(&(p as u64).to_ne_bytes());
    reg[8..16].copy_from_slice(&(4 * PAGE as u64).to_ne_bytes());
    reg[16..24].copy_from_slice(&1u64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC020_AA00, reg.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());

    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 4 * PAGE as u64,
        file_off: 0,
    }];
    let store2 = MemStore::open(_dir.path()).unwrap();
    let chunks = shared_chunks(LocalChunks::new(store2));
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop(uffd, &vmas, &m.blocks[0], &chunks, &mut log)
    });

    // fault each page and check served content (reads in THIS thread race the
    // serve thread's ioctls — the kernel makes each resolution atomic)
    let got = unsafe { std::slice::from_raw_parts(p, 4 * PAGE) };
    for i in 0..4 {
        let off = i * PAGE;
        let first = got[off];
        match i {
            0 => assert_eq!(first, 0xAA, "page 0 first byte"),
            2 => assert_eq!(first, 0xBB, "page 2 first byte"),
            _ => assert_eq!(first, 0, "zero slot page {i}"),
        }
    }
    assert_eq!(&got[0..PAGE], &page(0xAA)[..]);
    assert_eq!(&got[2 * PAGE..3 * PAGE], &page(0xBB)[..]);

    // the serve thread blocks in read() with no way to signal it (by design:
    // it exits on child-mm teardown, which this process can't trigger
    // against itself); leave it — it holds no locks and dies with the
    // test process.
    drop(serve);
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::close(fd);
    }
}

/// The ptrace hermetic: fork a child that maps a pc.ram memfd and, on a
/// pipe signal, reads two pages and reports the bytes. The parent injects
/// the uffd registration and serves the faults from the fixture store.
#[test]
fn inject_register_uffd_into_spawned_child() {
    if std::env::var("MEMSERVE_CHILD_HELPER").is_ok() {
        child_helper_main();
        return;
    }
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (_dir, _store, _mh, m) = fixture();
    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(exe)
        .arg("inject_register_uffd_into_spawned_child")
        .arg("--exact")
        .arg("--nocapture")
        .env("MEMSERVE_CHILD_HELPER", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn helper");
    let pid = child.id() as i32;

    // Match the final token: libtest may prefix the helper's READY with the test name.
    let mut out = child.stdout.take().unwrap();
    let mut got_ready = false;
    for _ in 0..16 {
        let mut line = String::new();
        let mut byte = [0u8; 1];
        loop {
            out.read_exact(&mut byte).unwrap();
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0] as char);
        }
        if line.split_whitespace().last() == Some("READY") {
            got_ready = true;
            break;
        }
    }
    assert!(got_ready, "helper never printed READY");

    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let vmas = parse_memfd_vmas(&maps, 4 * 4096);
    assert_eq!(vmas.len(), 1, "helper must have exactly one 4-page memfd VMA");
    let uffd_num = inject_register_uffd(pid, &vmas).expect("inject");
    assert!(uffd_num > 0);
    let uffd = agentvfs::memserve::dup_child_fd(pid, uffd_num).expect("dup child uffd");

    let store2 = MemStore::open(_dir.path()).unwrap();
    let chunks = shared_chunks(LocalChunks::new(store2));
    let vmas2 = vmas.clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop(uffd, &vmas2, &m.blocks[0], &chunks, &mut log)
    });

    child.stdin.take().unwrap().write_all(b"GO\n").unwrap();
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("P0=aa"), "page 0 served 0xAA: {rest}");
    assert!(rest.contains("P2=bb"), "page 2 served 0xBB: {rest}");
    let st = child.wait().unwrap();
    assert!(st.success());

    // did the uffd read observe the child's exit (EOF)? give it 2 s
    for _ in 0..20 {
        if serve.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if serve.is_finished() {
        let stats = serve.join().unwrap().expect("serve ok");
        assert_eq!(stats.pages_served, 2);
        eprintln!("uffd EOF at child exit: yes");
    } else {
        eprintln!("uffd EOF at child exit: NO (serve loop still blocked)");
        drop(serve);
    }
}

fn child_helper_main() {
    let fd = unsafe { libc::memfd_create(c"pc.ram".as_ptr(), 0) };
    assert!(fd >= 0);
    assert_eq!(unsafe { libc::ftruncate(fd, 4 * PAGE as i64) }, 0);
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4 * PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    let p = p as *mut u8;
    println!("READY");
    std::io::stdout().flush().unwrap();
    let mut go = String::new();
    std::io::stdin().read_line(&mut go).unwrap();
    let b0 = unsafe { *p };
    let b2 = unsafe { *p.add(2 * PAGE) };
    println!("P0={b0:02x} P2={b2:02x}");
    std::io::stdout().flush().unwrap();
    std::process::exit(0);
}

// ---------------------------------------------------------------------------
// Phase 9.7: fault-driven fetch — FetchingChunks against a remote export
// artifact (spec: docs/superpowers/specs/
// 2026-08-01-agentvfs-phase9-7-cross-host-serve-design.md). FS-backed and
// flaky/corrupt RangeSources; no HTTP, no docker.
// ---------------------------------------------------------------------------

use agentvfs::hash::hash_to_hex;
use agentvfs::memsnap::{
    export_artifact, fetch_prefix, ChunkArea, RangeSource, CHUNK_RECORD_LEN, CHUNK_TAG,
};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// The same synthesized stream as the join_stream_light fixture: pc.ram
/// (512 pages) has 0xAA at slot 0 and 0xBB at slot 300, dev.rom one 0xCC
/// page — distinct chunk order [AA, BB, CC].
fn sample_stream() -> Vec<u8> {
    let mut stream = Vec::new();
    stream.extend_from_slice(&0x5145_564du32.to_be_bytes());
    stream.extend_from_slice(&3u32.to_be_bytes());
    stream.push(0x07);
    stream.extend_from_slice(&4u32.to_be_bytes());
    stream.extend_from_slice(b"pc-m");
    stream.push(0x01);
    stream.extend_from_slice(&3u32.to_be_bytes());
    stream.push(3);
    stream.extend_from_slice(b"ram");
    stream.extend_from_slice(&0u32.to_be_bytes());
    stream.extend_from_slice(&4u32.to_be_bytes());
    stream.extend_from_slice(&(((512 * PAGE as u64) + PAGE as u64) | 0x04).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.extend_from_slice(&(512 * PAGE as u64).to_be_bytes());
    stream.push(7);
    stream.extend_from_slice(b"dev.rom");
    stream.extend_from_slice(&(PAGE as u64).to_be_bytes());
    stream.extend_from_slice(&(0u64 | 0x08).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.extend_from_slice(&page(0xAA));
    stream.extend_from_slice(&((PAGE as u64) | 0x02).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.push(0);
    stream.extend_from_slice(&((300 * PAGE as u64) | 0x08).to_be_bytes());
    stream.push(6);
    stream.extend_from_slice(b"pc.ram");
    stream.extend_from_slice(&page(0xBB));
    stream.extend_from_slice(&(0u64 | 0x08).to_be_bytes());
    stream.push(7);
    stream.extend_from_slice(b"dev.rom");
    stream.extend_from_slice(&page(0xCC));
    stream.extend_from_slice(&0x10u64.to_be_bytes());
    stream.push(0x7e);
    stream.extend_from_slice(&3u32.to_be_bytes());
    stream.push(0x04);
    stream.extend_from_slice(&7u32.to_be_bytes());
    stream.push(3);
    stream.extend_from_slice(b"dev");
    stream.extend_from_slice(&0u32.to_be_bytes());
    stream.extend_from_slice(&1u32.to_be_bytes());
    stream.extend_from_slice(b"DEVSTATE");
    stream.push(0x7e);
    stream.extend_from_slice(&7u32.to_be_bytes());
    stream.push(0x00);
    stream
}

fn artifact_name(m: &Hash) -> String {
    format!("snap-{}", hash_to_hex(m))
}

/// Origin store with one snapshot AND its exported artifact.
fn origin_snapshot() -> (tempfile::TempDir, Hash, Manifest) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let stream = sample_stream();
    let mh = split_stream(&mut &stream[..], &mut MemStore::open(dir.path()).unwrap()).unwrap();
    let store = MemStore::open(dir.path()).unwrap();
    let m = load_manifest(&store, &mh).unwrap();
    let mut f = std::io::BufWriter::new(
        std::fs::File::create(dir.path().join(artifact_name(&mh))).expect("create artifact"),
    );
    export_artifact(&store, &mh, &mut f).expect("export");
    (dir, mh, m)
}

fn target_store() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    dir
}

/// (AA at pc.ram slot 0, BB at slot 300, CC at dev.rom slot 0)
fn chunk_hashes(m: &Manifest) -> (Hash, Hash, Hash) {
    (
        m.blocks[0].page_hashes[0],
        m.blocks[0].page_hashes[300],
        m.blocks[1].page_hashes[0],
    )
}

/// FS-backed RangeSource with call accounting (mirrors the 9.5 tests').
struct FsSource {
    root: PathBuf,
    calls: Arc<AtomicUsize>,
}

impl FsSource {
    fn new(root: &std::path::Path) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                root: root.to_path_buf(),
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl RangeSource for FsSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        Ok(std::fs::read(self.root.join(path))?)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        self.calls.fetch_add(1, Ordering::Relaxed);
        let f = std::fs::File::open(self.root.join(path))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }
}

/// Corrupts one byte of any range starting at/after `from` (the chunk
/// area) — verification must reject the batch and adopt nothing.
struct CorruptSource {
    inner: FsSource,
    from: u64,
}

impl RangeSource for CorruptSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        self.inner.get_all(path)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        let mut b = self.inner.get_range(path, offset, len)?;
        if offset >= self.from {
            let last = b.len() - 1;
            b[last] ^= 0xFF;
        }
        Ok(b)
    }
}

/// Fails get_range while `fail_left` > 0 (chunk area only — the pre-warm
/// already happened against a healthy source).
struct FlakySource {
    inner: FsSource,
    fail_left: Cell<u32>,
}

impl RangeSource for FlakySource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        self.inner.get_all(path)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        if self.fail_left.get() > 0 {
            self.fail_left.set(self.fail_left.get() - 1);
            return Err(agentvfs::CasError::Missing("flaky source".to_string()));
        }
        self.inner.get_range(path, offset, len)
    }
}

/// Pre-warm a target store against `src`; returns (manifest, chunk area).
fn prewarm(
    mh: &Hash,
    art: &str,
    src: &FsSource,
    target: &tempfile::TempDir,
) -> (Manifest, ChunkArea, MemStore) {
    let mut tstore = MemStore::open(target.path()).expect("target open");
    let (m, area, pre) = fetch_prefix(mh, art, src, &mut tstore).expect("pre-warm");
    assert_eq!(pre.records_fetched, 2, "mman + mtail over the source");
    (m, area, tstore)
}

fn fetching<S: RangeSource + Send + 'static>(
    tstore: MemStore,
    src: S,
    art: &str,
    m: &Manifest,
    area: &ChunkArea,
    window: usize,
) -> (FetchingChunks<S>, Arc<ServeFetchStats>) {
    let stats = Arc::new(ServeFetchStats::default());
    let fc = FetchingChunks::new(
        tstore,
        src,
        art.to_string(),
        m,
        area.clone(),
        window,
        Arc::clone(&stats),
        Box::new(|_| {}),
    );
    (fc, stats)
}

#[test]
fn fetching_chunks_miss_fetches_coalesced_batch_and_adopts() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    assert_eq!(m.blocks[0].page_hashes, m0.blocks[0].page_hashes);
    let calls_prefix = calls.load(Ordering::Relaxed);
    assert_eq!(calls_prefix, 4, "prefix: hdr + mman + hdr + mtail");

    // fast path: a second pre-warm on the warm store moves nothing but the
    // 8-byte layout-version probe (the chunk area still depends on it)
    let (_, _, pre2) = fetch_prefix(&mh, &art, &src, &mut tstore).expect("fast path");
    assert_eq!(pre2.already_present, 2);
    assert_eq!(calls.load(Ordering::Relaxed), calls_prefix + 1);
    let calls_prefix = calls.load(Ordering::Relaxed); // past the probe

    let (ha, hb, hc) = chunk_hashes(&m);
    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    // miss at index 1 (BB): coalesces the missing run [BB, CC] in one GET
    let body = fc.chunk(&hb).expect("chunk BB");
    assert_eq!(&body[..8], &(PAGE as u64).to_le_bytes());
    assert_eq!(&body[8..], &page(0xBB)[..]);
    let (rec, byt, bat, ret) = stats.snapshot();
    assert_eq!((rec, bat, ret), (2, 1, 0));
    assert_eq!(byt, 2 * CHUNK_RECORD_LEN);
    assert_eq!(calls.load(Ordering::Relaxed) - calls_prefix, 1);

    // CC was adopted by BB's batch: local now, no new call
    let body = fc.chunk(&hc).expect("chunk CC (adopted)");
    assert_eq!(&body[8..], &page(0xCC)[..]);
    assert_eq!(calls.load(Ordering::Relaxed) - calls_prefix, 1);

    // AA's run breaks at the now-present BB: a one-record batch
    let body = fc.chunk(&ha).expect("chunk AA");
    assert_eq!(&body[8..], &page(0xAA)[..]);
    assert_eq!(calls.load(Ordering::Relaxed) - calls_prefix, 2);
    let (rec, _, bat, _) = stats.snapshot();
    assert_eq!((rec, bat), (3, 2));
    drop(fc);

    // warm resolver over the same store: zero fetches (the adoption claim)
    let (src2, calls2) = FsSource::new(origin.path());
    let tstore2 = MemStore::open(target.path()).unwrap();
    let (fc2, stats2) = fetching(tstore2, src2, &art, &m, &area, 8);
    for h in [ha, hb, hc] {
        fc2.chunk(&h).expect("warm chunk");
    }
    assert_eq!(calls2.load(Ordering::Relaxed), 0);
    assert_eq!(stats2.snapshot().2, 0);
}

#[test]
fn fetching_chunks_breaks_the_run_at_a_present_record() {
    let (origin, mh, _m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    let (ha, hb, hc) = chunk_hashes(&m);
    // BB lands in the target by direct record copy (a prior serve's
    // adoption); AA's coalescing run must break at it.
    let ostore = MemStore::open(origin.path()).unwrap();
    let bb_body = ostore.read_record(CHUNK_TAG, &hb).expect("origin BB");
    tstore.write_record(CHUNK_TAG, &bb_body).expect("warm BB");
    tstore.commit().expect("commit");
    let calls0 = calls.load(Ordering::Relaxed);

    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    fc.chunk(&ha).expect("chunk AA");
    let (rec, byt, bat, _) = stats.snapshot();
    assert_eq!((rec, bat), (1, 1), "run [AA | BB present] = one record");
    assert_eq!(byt, CHUNK_RECORD_LEN);
    fc.chunk(&hc).expect("chunk CC");
    let (rec, _, bat, _) = stats.snapshot();
    assert_eq!((rec, bat), (2, 2));
    assert_eq!(calls.load(Ordering::Relaxed) - calls0, 2);
}

#[test]
fn fetching_chunks_rejects_corrupt_content_and_adopts_nothing() {
    let (origin, mh, _m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, _calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    let (ha, _hb, _hc) = chunk_hashes(&m);

    let (csrc, _) = FsSource::new(origin.path());
    let csrc = CorruptSource {
        inner: csrc,
        from: header_len,
    };
    let (fc, _stats) = fetching(tstore, csrc, &art, &m, &area, 8);
    assert!(fc.chunk(&ha).is_err(), "corrupt batch must fail");
    drop(fc);
    let check = MemStore::open(target.path()).unwrap();
    assert!(!check.contains(&ha), "a rejected record is never adopted");
}

#[test]
fn fetching_chunks_retries_then_succeeds() {
    let (origin, mh, _m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, _calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let (ha, _hb, _hc) = chunk_hashes(&m);

    let (fsrc, _) = FsSource::new(origin.path());
    let fsrc = FlakySource {
        inner: fsrc,
        fail_left: Cell::new(2),
    };
    let (fc, stats) = fetching(tstore, fsrc, &art, &m, &area, 8);
    let body = fc.chunk(&ha).expect("chunk AA after retries");
    assert_eq!(&body[8..], &page(0xAA)[..]);
    let (_, _, bat, ret) = stats.snapshot();
    assert_eq!((bat, ret), (1, 2), "two transient failures, one batch");
}

#[test]
fn fetching_chunks_gives_up_after_bounded_retries() {
    let (origin, mh, _m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, _calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let (ha, _hb, _hc) = chunk_hashes(&m);

    let (fsrc, _) = FsSource::new(origin.path());
    let fsrc = FlakySource {
        inner: fsrc,
        fail_left: Cell::new(u32::MAX),
    };
    let (fc, stats) = fetching(tstore, fsrc, &art, &m, &area, 8);
    let t0 = std::time::Instant::now();
    assert!(fc.chunk(&ha).is_err(), "permanent failure is fatal, not fabricated");
    let (rec, _, bat, ret) = stats.snapshot();
    assert_eq!((rec, bat, ret), (0, 0, 3), "initial attempt + 3 retries");
    assert!(
        t0.elapsed() >= std::time::Duration::from_millis(250 + 1000 + 4000),
        "backoff schedule 250ms + 1s + 4s"
    );
}

/// End-to-end: the serve loop's faults drive the fetching resolver.
#[test]
fn serve_loop_fetches_on_fault() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (origin, mh, _m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, _calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);

    let stats = Arc::new(ServeFetchStats::default());
    let fc = FetchingChunks::new(
        tstore,
        src,
        art,
        &m,
        area,
        32,
        Arc::clone(&stats),
        Box::new(|_| {}),
    );
    let chunks = shared_chunks(fc);

    let (fd, p) = memfd_page_array(512);
    let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(devfd >= 0);
    let uffd = unsafe { libc::ioctl(devfd, 0xAA00, 0) };
    assert!(uffd >= 0, "USERFAULTFD_IOC_NEW: {}", std::io::Error::last_os_error());
    unsafe { libc::close(devfd) };
    let mut api = [0u8; 24];
    api[..8].copy_from_slice(&0xAAu64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC018_AA3F, api.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_API: {}", std::io::Error::last_os_error());
    let mut reg = [0u8; 32];
    reg[0..8].copy_from_slice(&(p as u64).to_ne_bytes());
    reg[8..16].copy_from_slice(&(512 * PAGE as u64).to_ne_bytes());
    reg[16..24].copy_from_slice(&1u64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC020_AA00, reg.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());

    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 512 * PAGE as u64,
        file_off: 0,
    }];
    let blk = m.blocks[0].clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop(uffd, &vmas, &blk, &chunks, &mut log)
    });

    let got = unsafe { std::slice::from_raw_parts(p, 512 * PAGE) };
    // slot 0: miss → one batch adopts all three distinct chunks (window 32)
    assert_eq!(got[0], 0xAA, "slot 0 faults in 0xAA over the resolver");
    let (rec, _, bat, _) = stats.snapshot();
    assert_eq!((rec, bat), (3, 1));
    // slot 300: local after the coalesced adoption
    assert_eq!(got[300 * PAGE], 0xBB, "slot 300 served from the adopted batch");
    // slot 7: zero slot → ZEROPAGE, no fetch
    assert_eq!(got[7 * PAGE], 0, "zero slot");
    let (_, _, bat2, _) = stats.snapshot();
    assert_eq!(bat2, 1, "zero pages never fetch");

    drop(serve); // blocked in read() by design; dies with the test process
    unsafe {
        libc::munmap(p as *mut libc::c_void, 512 * PAGE);
        libc::close(fd);
    }
}



// ---------------------------------------------------------------------------
// Phase 11: fault readahead (Design item 5) and the touched-set / thint
// prefetch (Design item 4) — spec docs/superpowers/specs/
// 2026-08-04-agentvfs-phase11-memsnap-latency-design.md
// ---------------------------------------------------------------------------

use std::sync::Mutex;

use agentvfs::memsnap::load_thint;
use agentvfs::memserve::{
    prefetch_hints, serve_loop_ext, slot_run, write_thint, ServeLoopOpts, ServeStats, TouchedSet,
};

/// Register uffd MISSING on [base, base+len): the hermetic half of the 9b
/// design (same machinery as the injected registration, minus ptrace).
fn register_uffd_missing(base: u64, len: u64) -> RawFd {
    let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(devfd >= 0);
    let uffd = unsafe { libc::ioctl(devfd, 0xAA00, 0) };
    assert!(uffd >= 0, "USERFAULTFD_IOC_NEW: {}", std::io::Error::last_os_error());
    unsafe { libc::close(devfd) };
    let mut api = [0u8; 24];
    api[..8].copy_from_slice(&0xAAu64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC018_AA3F, api.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_API: {}", std::io::Error::last_os_error());
    let mut reg = [0u8; 32];
    reg[0..8].copy_from_slice(&base.to_ne_bytes());
    reg[8..16].copy_from_slice(&len.to_ne_bytes());
    reg[16..24].copy_from_slice(&1u64.to_ne_bytes());
    let r = unsafe { libc::ioctl(uffd, 0xC020_AA00, reg.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());
    uffd
}

/// A one-block pc.ram manifest from fill bytes: 0 = a zero slot, anything
/// else a chunk of that fill — contiguous non-zero runs for the readahead
/// tests.
fn extent_fixture(fills: &[u8]) -> (tempfile::TempDir, Hash, Manifest) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let mut page_hashes = Vec::new();
    for &f in fills {
        if f == 0 {
            page_hashes.push(zero_chunk_hash());
        } else {
            page_hashes.push(store.write_record(b"chunk", &chunk_body(f)).expect("chunk"));
        }
    }
    let m = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: Vec::new(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: b"pc.ram".to_vec(),
            used_length: (fills.len() * PAGE) as u64,
            page_hashes,
        }],
        tail_hash: ZERO_HASH,
        branch: "main".to_string(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&m).expect("encode");
    let mh = store.write_record(b"mman", &mbody).expect("mman");
    store.commit().expect("commit");
    (dir, mh, m)
}

/// mincore presence bits (1 = the page is materialized).
fn presence(p: *mut u8, npages: usize) -> Vec<u8> {
    let mut present = vec![0u8; npages];
    let r = unsafe { libc::mincore(p as *mut libc::c_void, npages * PAGE, present.as_mut_ptr()) };
    assert_eq!(r, 0, "mincore: {}", std::io::Error::last_os_error());
    present.into_iter().map(|b| b & 1).collect()
}

#[test]
fn slot_run_bounds_and_breaks() {
    let (h1, h2, h3) = (Hash([1u8; 32]), Hash([2u8; 32]), Hash([3u8; 32]));
    let zero = zero_chunk_hash();
    // slots: [A, B, zero, C, C, C]
    let blk = BlockManifest {
        name: b"pc.ram".to_vec(),
        used_length: (6 * PAGE) as u64,
        page_hashes: vec![h1, h2, zero, h3, h3, h3],
    };
    let vma = agentvfs::memserve::Vma {
        start: 0x1000_0000,
        end: 0x1000_0000 + 6 * PAGE as u64,
        file_off: 0,
    };
    // contiguous non-zero, broken by the zero slot at 2
    assert_eq!(slot_run(&blk, &vma, 0, 32), 2);
    // from 3: runs to the block end
    assert_eq!(slot_run(&blk, &vma, 3, 32), 3);
    // the cap truncates
    assert_eq!(slot_run(&blk, &vma, 3, 2), 2);
    // 0 = exactly the faulting page (the 9b behavior)
    assert_eq!(slot_run(&blk, &vma, 0, 0), 1);
    assert_eq!(slot_run(&blk, &vma, 3, 0), 1);
    // the zero class coalesces too, broken by the non-zero slot at 3
    assert_eq!(slot_run(&blk, &vma, 2, 32), 1);
    // the VMA end bounds the run (a 5-page VMA over the 6-page block)
    let short = agentvfs::memserve::Vma {
        end: 0x1000_0000 + 5 * PAGE as u64,
        ..vma
    };
    assert_eq!(slot_run(&blk, &short, 3, 32), 2);
    // a nonzero file_off shifts the slots; the bounds follow the mapping
    let off = agentvfs::memserve::Vma {
        start: 0x1000_0000,
        end: 0x1000_0000 + 4 * PAGE as u64,
        file_off: 2 * PAGE as u64,
    };
    assert_eq!(slot_run(&blk, &off, 3, 32), 3); // slots 3,4,5, then the VMA end
    assert_eq!(slot_run(&blk, &off, 5, 32), 1);
}

/// (b) + (e): a fault fills its whole contiguous non-zero extent in ONE
/// UFFDIO_COPY; contiguous zero slots coalesce into ONE UFFDIO_ZEROPAGE.
/// (f) rides along: every extent slot is marked touched, zero slots never.
#[test]
fn serve_loop_readahead_fills_the_whole_extent() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // slots [0xAA, 0xBB, zero, zero]
    let (dir, _mh, m) = extent_fixture(&[0xAA, 0xBB, 0, 0]);
    let (fd, p) = memfd_page_array(4);
    let uffd = register_uffd_missing(p as u64, 4 * PAGE as u64);
    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 4 * PAGE as u64,
        file_off: 0,
    }];
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).unwrap()));
    let touched = Arc::new(Mutex::new(TouchedSet::new(&m)));
    let t_thr = Arc::clone(&touched);
    let blk = m.blocks[0].clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop_ext(
            uffd,
            &vmas,
            &blk,
            &chunks,
            &ServeLoopOpts {
                readahead: 32,
                touched: Some((t_thr, 0)),
                live_stats: None,
            },
            &mut log,
        )
    });

    let got = unsafe { std::slice::from_raw_parts(p, 4 * PAGE) };
    assert_eq!(got[0], 0xAA, "the fault at page 0");
    // The same ioctl filled page 1: present without ever faulting (a fault
    // returns only after its fill landed, so this is not a race).
    assert_eq!(presence(p, 4), vec![1, 1, 0, 0], "the extent populated 0-1");
    assert_eq!(&got[PAGE..2 * PAGE], &page(0xBB)[..]);
    // Both extent slots were marked at resolution, before the copy attempt.
    {
        let t = touched.lock().unwrap();
        assert!(t.is_set(0, 0) && t.is_set(0, 1));
        assert!(!t.is_set(0, 2) && !t.is_set(0, 3));
    }
    // The zero run coalesces: faulting page 2 zero-fills pages 2 and 3.
    assert_eq!(got[2 * PAGE], 0);
    assert_eq!(presence(p, 4), vec![1, 1, 1, 1], "one ZEROPAGE covered the run");
    assert_eq!(got[3 * PAGE], 0);
    // Zero-served slots are never recorded — nothing to prefetch for them.
    {
        let t = touched.lock().unwrap();
        assert!(!t.is_set(0, 2) && !t.is_set(0, 3));
        assert_eq!(t.count(), 2);
    }

    drop(serve); // blocked in read() by design; dies with the test process
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::close(fd);
    }
}

/// Gate 11 finding: without a live snapshot the serve loop's final
/// ServeStats never landed anywhere (the uffd read does not observe the
/// child's exit, so the loop can never be joined for its return value) —
/// the exit SERVED line printed zeros. With `live_stats` the snapshot is
/// exact to the last served fault, with the blocking read unchanged.
#[test]
fn serve_loop_live_stats_are_exact_per_fault() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // slots [0xAA, 0xBB, zero, zero]
    let (dir, _mh, m) = extent_fixture(&[0xAA, 0xBB, 0, 0]);
    let (fd, p) = memfd_page_array(4);
    let uffd = register_uffd_missing(p as u64, 4 * PAGE as u64);
    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 4 * PAGE as u64,
        file_off: 0,
    }];
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).unwrap()));
    let live = Arc::new(Mutex::new(ServeStats::default()));
    let l_thr = Arc::clone(&live);
    let blk = m.blocks[0].clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop_ext(
            uffd,
            &vmas,
            &blk,
            &chunks,
            &ServeLoopOpts {
                readahead: 32,
                touched: None,
                live_stats: Some(l_thr),
            },
            &mut log,
        )
    });

    // one copy-class fault (fills pages 0-1) and one zero-class fault (2-3);
    // the snapshot must reflect each fill as it lands
    let got = unsafe { std::slice::from_raw_parts(p, 4 * PAGE) };
    assert_eq!(got[0], 0xAA);
    {
        let s = live.lock().unwrap();
        assert_eq!(s.faults, 1);
        assert_eq!(s.pages_served, 2);
        assert_eq!(s.bytes_served, 2 * PAGE as u64);
        assert_eq!(s.extents_served, 1);
    }
    assert_eq!(got[2 * PAGE], 0);
    {
        let s = live.lock().unwrap();
        assert_eq!(s.faults, 2);
        assert_eq!(s.pages_served, 4);
        assert_eq!(s.bytes_served, 4 * PAGE as u64);
        assert_eq!(s.extents_served, 2); // one COPY extent + one ZEROPAGE extent
    }

    drop(serve); // blocked in read() by design; dies with the test process
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::close(fd);
    }
}

/// (c), partial: an already-present page inside the run stops the copy —
/// the pages before it land, the present page is never overwritten, and
/// the slots past it fault again on demand (kernel-guaranteed).
#[test]
fn serve_loop_readahead_partial_copy_stops_at_a_present_page() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // slots [0xAA, 0xBB, 0xCC, zero]: the extent from slot 0 wants 3 pages
    let (dir, _mh, m) = extent_fixture(&[0xAA, 0xBB, 0xCC, 0]);
    let (fd, p) = memfd_page_array(4);
    // Page 1 is populated BEFORE registration (the machine-init shape the
    // clawback owns): the extent's copy must stop there, not overwrite it.
    unsafe { std::ptr::write_bytes(p.add(PAGE), 0x77, PAGE) };
    let uffd = register_uffd_missing(p as u64, 4 * PAGE as u64);
    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 4 * PAGE as u64,
        file_off: 0,
    }];
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).unwrap()));
    let touched = Arc::new(Mutex::new(TouchedSet::new(&m)));
    let t_thr = Arc::clone(&touched);
    let blk = m.blocks[0].clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop_ext(
            uffd,
            &vmas,
            &blk,
            &chunks,
            &ServeLoopOpts {
                readahead: 32,
                touched: Some((t_thr, 0)),
                live_stats: None,
            },
            &mut log,
        )
    });

    let got = unsafe { std::slice::from_raw_parts(p, 4 * PAGE) };
    assert_eq!(got[0], 0xAA, "page 0 copied before the stop");
    assert_eq!(got[PAGE], 0x77, "a present page is never overwritten");
    assert_eq!(
        presence(p, 4),
        vec![1, 1, 0, 0],
        "the partial copy stopped at the present page"
    );
    // Every slot of the extent was still marked at resolution — the
    // partial copy's tail is populated, its faults never fire, so the
    // resolution was its only record.
    {
        let t = touched.lock().unwrap();
        assert!(t.is_set(0, 0) && t.is_set(0, 1) && t.is_set(0, 2));
        assert!(!t.is_set(0, 3));
    }
    // The slot past the stop faults on demand and gets its own fill.
    assert_eq!(got[2 * PAGE], 0xCC);
    assert_eq!(presence(p, 4), vec![1, 1, 1, 0]);

    drop(serve);
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::close(fd);
    }
}

/// (c), EEXIST: the queued fault's extent starts at a page that was
/// populated out-of-band between the fault and the fill — the whole extent
/// is skipped, nothing copies, and (f) the touched bits still landed.
#[test]
fn serve_loop_readahead_eexist_skips_the_extent() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // slots [0xAA, 0xBB, zero, zero]
    let (dir, _mh, m) = extent_fixture(&[0xAA, 0xBB, 0, 0]);
    let (fd, p) = memfd_page_array(4);
    // An unregistered second mapping of the same memfd: out-of-band writes
    // populate the shared page cache without faulting.
    let p2 = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4 * PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(p2, libc::MAP_FAILED);
    let uffd = register_uffd_missing(p as u64, 4 * PAGE as u64);
    // Queue a fault on page 0 with no serve running yet.
    let pa = p as usize;
    let reader = std::thread::spawn(move || unsafe { std::ptr::read_volatile(pa as *const u8) });
    std::thread::sleep(std::time::Duration::from_millis(200)); // let the fault queue
    // Populate page 0 out-of-band.
    unsafe { std::ptr::write_bytes(p2, 0x55, PAGE) };
    // NOW the serve starts: the queued fault's extent [0,1] starts at a
    // present page → EEXIST → the whole extent is skipped.
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).unwrap()));
    let touched = Arc::new(Mutex::new(TouchedSet::new(&m)));
    let t_thr = Arc::clone(&touched);
    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 4 * PAGE as u64,
        file_off: 0,
    }];
    let blk = m.blocks[0].clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop_ext(
            uffd,
            &vmas,
            &blk,
            &chunks,
            &ServeLoopOpts {
                readahead: 32,
                touched: Some((t_thr, 0)),
                live_stats: None,
            },
            &mut log,
        )
    });
    // The resolution marked every extent slot even though nothing copied.
    let mut marked = false;
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let t = touched.lock().unwrap();
        if t.is_set(0, 0) && t.is_set(0, 1) {
            marked = true;
            break;
        }
    }
    assert!(marked, "the queued fault was resolved (EEXIST still counts)");
    // Page 0 kept the out-of-band content; page 1 was never filled.
    assert_eq!(unsafe { std::ptr::read_volatile(p2 as *const u8) }, 0x55);
    assert_eq!(presence(p, 4), vec![1, 0, 0, 0], "EEXIST skipped the whole extent");

    // The reader stays blocked on its never-resolved fault; like the serve
    // thread it holds no locks and dies with the test process.
    drop(reader);
    drop(serve);
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::munmap(p2, 4 * PAGE);
        libc::close(fd);
    }
}

/// (d): `--readahead 0` is today's exact per-page behavior.
#[test]
fn serve_loop_readahead_zero_is_one_page_per_fault() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // slots [0xAA, 0xBB, zero, zero]
    let (dir, _mh, m) = extent_fixture(&[0xAA, 0xBB, 0, 0]);
    let (fd, p) = memfd_page_array(4);
    let uffd = register_uffd_missing(p as u64, 4 * PAGE as u64);
    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 4 * PAGE as u64,
        file_off: 0,
    }];
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).unwrap()));
    let blk = m.blocks[0].clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop_ext(uffd, &vmas, &blk, &chunks, &ServeLoopOpts::default(), &mut log)
    });

    let got = unsafe { std::slice::from_raw_parts(p, 4 * PAGE) };
    assert_eq!(got[0], 0xAA);
    assert_eq!(presence(p, 4), vec![1, 0, 0, 0], "no readahead past the fault");
    assert_eq!(got[PAGE], 0xBB, "page 1 faults in on its own");
    assert_eq!(presence(p, 4), vec![1, 1, 0, 0]);
    // zero slots are one ZEROPAGE per fault too
    assert_eq!(got[2 * PAGE], 0);
    assert_eq!(presence(p, 4), vec![1, 1, 1, 0]);

    drop(serve);
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::close(fd);
    }
}

/// (f): the exit-path record — encode + write + commit through the serve's
/// own store handle (write_thint), loadable and bit-exact for a reader.
#[test]
fn serve_loop_touched_record_is_written_and_loadable() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // slots [0xAA, 0xBB, zero, zero]
    let (dir, mh, m) = extent_fixture(&[0xAA, 0xBB, 0, 0]);
    let (fd, p) = memfd_page_array(4);
    let uffd = register_uffd_missing(p as u64, 4 * PAGE as u64);
    let vmas = vec![agentvfs::memserve::Vma {
        start: p as u64,
        end: p as u64 + 4 * PAGE as u64,
        file_off: 0,
    }];
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).unwrap()));
    let chunks_cli = Arc::clone(&chunks);
    let touched = Arc::new(Mutex::new(TouchedSet::new(&m)));
    let t_thr = Arc::clone(&touched);
    let blk = m.blocks[0].clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop_ext(
            uffd,
            &vmas,
            &blk,
            &chunks,
            &ServeLoopOpts {
                readahead: 32,
                touched: Some((t_thr, 0)),
                live_stats: None,
            },
            &mut log,
        )
    });

    let got = unsafe { std::slice::from_raw_parts(p, 4 * PAGE) };
    assert_eq!(got[0], 0xAA);
    assert_eq!(got[2 * PAGE], 0, "a zero slot is served but never recorded");
    let th = {
        let t = touched.lock().unwrap();
        write_thint(&chunks_cli, &m, &mh, &t).expect("write thint")
    };
    let check = MemStore::open(dir.path()).unwrap();
    let loaded = load_thint(&check, &th, &mh, &m).expect("load");
    assert_eq!(loaded.manifest, mh);
    assert_eq!(loaded.blocks.len(), 1);
    assert_eq!(loaded.blocks[0].name, b"pc.ram");
    assert_eq!(loaded.blocks[0].bitmap, vec![0b0000_0011u8]); // slots 0,1

    drop(serve);
    unsafe {
        libc::munmap(p as *mut libc::c_void, 4 * PAGE);
        libc::close(fd);
    }
}

/// (g): a hints walk over a FetchingChunks-backed store warms it in bulk —
/// the first miss rides the existing coalesced window fetch.
#[test]
fn prefetch_hints_warms_the_store_in_bulk() {
    let (origin, mh, _m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let calls_prefix = calls.load(Ordering::Relaxed);
    let (ha, hb, hc) = chunk_hashes(&m);
    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);
    // The recording serve's touched-set: pc.ram slots 0 and 300.
    let mut bitmap = vec![0u8; 512usize.div_ceil(8)];
    bitmap[0] |= 1;
    bitmap[300 / 8] |= 1 << (300 % 8);
    let warmed = prefetch_hints(&chunks, &m.blocks[0], &bitmap, 1, &mut |_| {}).expect("prefetch");
    assert_eq!(warmed, 2);
    // The first miss's coalesced fetch adopted the whole artifact-order run
    // [AA, BB, CC] in one GET; the second hinted slot resolved locally.
    assert_eq!(calls.load(Ordering::Relaxed) - calls_prefix, 1);
    let (rec, _, bat, _) = stats.snapshot();
    assert_eq!((rec, bat), (3, 1));
    let check = MemStore::open(target.path()).unwrap();
    for h in [ha, hb, hc] {
        assert!(check.contains(&h), "the hinted fetch adopted {h}");
    }
}

/// (h): hints recorded against another manifest are a loud error.
#[test]
fn hints_recorded_against_another_manifest_are_rejected() {
    let (_dir, _store, mh, m) = fixture();
    // A second, different manifest in the same store.
    let mut m2 = m.clone();
    m2.section_id += 1;
    let mh2 = {
        let mut s = MemStore::open(_dir.path()).unwrap();
        let h = s
            .write_record(b"mman", &encode_manifest(&m2).unwrap())
            .unwrap();
        s.commit().unwrap();
        h
    };
    // The first serve's touched-set, written as its exit record.
    let mut touched = TouchedSet::new(&m);
    touched.mark(0, 0);
    touched.mark(0, 2);
    let th = {
        let chunks = shared_chunks(LocalChunks::new(MemStore::open(_dir.path()).unwrap()));
        write_thint(&chunks, &m, &mh, &touched).expect("write thint")
    };
    let store = MemStore::open(_dir.path()).unwrap();
    // Serving the second manifest with the first's hints: loud, never a
    // silently wrong prefetch.
    let e = load_thint(&store, &th, &mh2, &m2).expect_err("mismatch must fail");
    assert!(e.to_string().contains("thint"), "{e}");
    // Against its own manifest the record loads.
    let t = load_thint(&store, &th, &mh, &m).expect("loads");
    assert_eq!(t.blocks[0].bitmap[0] & 0b101, 0b101);
}


// ---------------------------------------------------------------------------
// Phase 12 Track B: scheduler-engaging big-run prefetch — spec
// docs/superpowers/specs/2026-08-04-agentvfs-phase12-fork-window-design.md
// (Design items 5-6). The span merge/pad arithmetic (incl. the 1018 vs 1019
// floor boundary), adoption equality with the Phase-11 per-slot walk,
// hint-order mapping, the sub-threshold tail, and the
// bounded-retry/loud-death failure semantics — FS-backed fake RangeSources
// like the 9.7 tests above; no HTTP, no docker.
// ---------------------------------------------------------------------------

use agentvfs::memserve::{prefetch_drive, PrefetchStats, PREFETCH_MIN_RUN_DEFAULT};

/// A chunk body unique per index (slot i's page holds i+1 in its first 4
/// bytes — i+1 so slot 0's page is not all-zero: that would collide with
/// the zero chunk and drop out of the artifact's chunk sequence), so the
/// big fixtures get n distinct chunk hashes.
fn chunk_body_id(i: usize) -> Vec<u8> {
    let mut b = (PAGE as u64).to_le_bytes().to_vec();
    let mut p = vec![0u8; PAGE];
    p[..4].copy_from_slice(&((i as u32) + 1).to_le_bytes());
    b.extend_from_slice(&p);
    b
}

/// An origin with one pc.ram block of `n` distinct chunks (artifact index i
/// = page slot i) plus its exported artifact — the big-fixture counterpart
/// of origin_snapshot().
fn big_origin(n: usize) -> (tempfile::TempDir, Hash, Manifest, Vec<Hash>) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let mut hashes = Vec::with_capacity(n);
    for i in 0..n {
        hashes.push(store.write_record(b"chunk", &chunk_body_id(i)).expect("chunk"));
    }
    let tail = store.write_record(b"mtail", b"tail").expect("mtail");
    // The manifest prefix must parse as a v3 stream header (decode_manifest
    // validates it at export): the sample stream's configuration record.
    let mut prefix = Vec::new();
    prefix.extend_from_slice(&0x5145_564du32.to_be_bytes());
    prefix.extend_from_slice(&3u32.to_be_bytes());
    prefix.push(0x07);
    prefix.extend_from_slice(&4u32.to_be_bytes());
    prefix.extend_from_slice(b"pc-m");
    let m = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix,
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: b"pc.ram".to_vec(),
            used_length: (n * PAGE) as u64,
            page_hashes: hashes.clone(),
        }],
        tail_hash: tail,
        branch: "main".to_string(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&m).expect("encode");
    let mh = store.write_record(b"mman", &mbody).expect("mman");
    store.commit().expect("commit");
    let mut f = std::io::BufWriter::new(
        std::fs::File::create(dir.path().join(artifact_name(&mh))).expect("create artifact"),
    );
    export_artifact(&store, &mh, &mut f).expect("export");
    drop(f);
    (dir, mh, m, hashes)
}

/// FsSource wrapper recording every ranged GET's (offset, len) — the span
/// arithmetic's witness. (The pre-warm rides a separate plain FsSource, so
/// only the drive's GETs land here.)
struct RecSource {
    inner: FsSource,
    ranges: Arc<Mutex<Vec<(u64, u64)>>>,
}

impl RecSource {
    fn new(root: &std::path::Path) -> (Self, Arc<Mutex<Vec<(u64, u64)>>>) {
        let (inner, _calls) = FsSource::new(root);
        let ranges = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                inner,
                ranges: Arc::clone(&ranges),
            },
            ranges,
        )
    }
}

impl RangeSource for RecSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        self.inner.get_all(path)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        self.ranges.lock().unwrap().push((offset, len));
        self.inner.get_range(path, offset, len)
    }
}

/// Drive prefetch_runs to completion (the production driver is
/// prefetch_drive over SharedChunks; these tests want the FetchingChunks
/// handle itself for its stats).
fn drive_runs<S: RangeSource + Send>(
    fc: &mut FetchingChunks<S>,
    min_span: usize,
    hints: Option<&[Hash]>,
) -> PrefetchStats {
    let mut acc = PrefetchStats::default();
    loop {
        let step = fc
            .prefetch_runs(min_span, hints)
            .expect("prefetch")
            .expect("a fetching resolver always drives");
        acc.add(&step);
        if step.spans == 0 {
            return acc;
        }
    }
}

/// Pre-place artifact records in the target store (a prior serve's
/// adoption), as in fetching_chunks_breaks_the_run_at_a_present_record.
fn preplace(origin: &tempfile::TempDir, tstore: &mut MemStore, hs: &[Hash]) {
    let ostore = MemStore::open(origin.path()).expect("origin open");
    for h in hs {
        let body = ostore.read_record(CHUNK_TAG, h).expect("origin record");
        tstore.write_record(CHUNK_TAG, &body).expect("pre-place");
    }
    tstore.commit().expect("commit");
}

/// (a) run building with gaps: a sub-floor run pads forward over present
/// records, a pad landing inside a later missing run merges (completes)
/// it, and a floor-reaching run is one GET.
#[test]
fn prefetch_runs_pads_and_merges_sub_floor_runs() {
    let (origin, mh, _m, hs) = big_origin(12);
    let art = artifact_name(&mh);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    // Present records 3 and 6 break the missing runs: [0,3) | [4,6) | [7,12).
    preplace(&origin, &mut tstore, &[hs[3], hs[6]]);
    let (src, ranges) = RecSource::new(origin.path());
    let (mut fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    let pf = drive_runs(&mut fc, 4, None);
    // Span 1: run [0,3) is short of the floor; the pad to 4 lands inside
    // the [4,6) run and completes it → [0,6). Span 2: [7,12) stands alone.
    assert_eq!(
        *ranges.lock().unwrap(),
        vec![
            (header_len, 6 * CHUNK_RECORD_LEN),
            (header_len + 7 * CHUNK_RECORD_LEN, 5 * CHUNK_RECORD_LEN)
        ],
        "spans [0,6) and [7,12) — record 6 is present, the walk skips it"
    );
    assert_eq!(pf.spans, 2);
    assert_eq!(pf.records_adopted, 10, "the two present records dedup-hit");
    assert_eq!(pf.bytes_adopted, 10 * CHUNK_RECORD_LEN);
    assert_eq!(pf.bytes_fetched, 11 * CHUNK_RECORD_LEN, "adopted + padding");
    let (rec, byt, bat, ret) = stats.snapshot();
    assert_eq!(
        (rec, bat, ret),
        (10, 2, 0),
        "prefetch moves count into FETCHED like the miss path's batches"
    );
    assert_eq!(byt, 11 * CHUNK_RECORD_LEN);
    drop(fc);
    let check = MemStore::open(target.path()).unwrap();
    for (i, h) in hs.iter().enumerate() {
        assert!(check.contains(h), "record {i} adopted");
        let body = check.read_record(CHUNK_TAG, h).expect("readback");
        assert_eq!(body, chunk_body_id(i), "record {i} content");
    }
}

/// (a), the floor arithmetic at the spec's >4 MiB line, and (d): a
/// 1018-record missing run pads to exactly 1019 records, and the 50-record
/// trailing run past every pad is fetched as-is — sub-threshold, so
/// dfdaemon's back-to-source path (the 9.7 finding the gate asserts, not
/// hides).
#[test]
fn prefetch_runs_floors_at_1019_and_fetches_the_tail_as_is() {
    // The frozen default really is past dfdaemon's MIN_PIECE_LENGTH line.
    assert!(PREFETCH_MIN_RUN_DEFAULT as u64 * CHUNK_RECORD_LEN > 4 * 1024 * 1024);
    let (origin, mh, _m, hs) = big_origin(1070);
    let art = artifact_name(&mh);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    // 1018 and 1019 present: the [0,1018) run pads to exactly 1019 records
    // and must NOT merge into the [1020,1070) tail.
    preplace(&origin, &mut tstore, &[hs[1018], hs[1019]]);
    let (src, ranges) = RecSource::new(origin.path());
    let (mut fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
    let pf = drive_runs(&mut fc, PREFETCH_MIN_RUN_DEFAULT, None);
    assert_eq!(
        *ranges.lock().unwrap(),
        vec![
            (header_len, 1019 * CHUNK_RECORD_LEN),
            (header_len + 1020 * CHUNK_RECORD_LEN, 50 * CHUNK_RECORD_LEN)
        ],
        "1018 missing + 1 padding = 1019; the 50-record tail rides as-is"
    );
    assert_eq!(pf.spans, 2);
    assert_eq!(pf.records_adopted, 1018 + 50);
    assert_eq!(pf.bytes_fetched, (1019 + 50) * CHUNK_RECORD_LEN);
    drop(fc);
    let check = MemStore::open(target.path()).unwrap();
    assert!(hs.iter().all(|h| check.contains(h)));
}

/// (a) the other side of the boundary: a missing run of exactly the floor
/// length is fetched unpadded (1019 stands, where 1018 pads — above).
#[test]
fn prefetch_runs_run_at_the_floor_is_not_padded() {
    let (origin, mh, _m, hs) = big_origin(1021);
    let art = artifact_name(&mh);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    preplace(&origin, &mut tstore, &[hs[1019]]);
    let (src, ranges) = RecSource::new(origin.path());
    let (mut fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
    let pf = drive_runs(&mut fc, PREFETCH_MIN_RUN_DEFAULT, None);
    assert_eq!(
        *ranges.lock().unwrap(),
        vec![
            (header_len, 1019 * CHUNK_RECORD_LEN),
            (header_len + 1020 * CHUNK_RECORD_LEN, CHUNK_RECORD_LEN)
        ],
        "the [0,1019) run is exactly the floor; the 1-record tail follows as-is"
    );
    assert_eq!(pf.records_adopted, 1020);
    assert_eq!(pf.bytes_fetched, pf.bytes_adopted, "no padding anywhere");
}

/// (d) a whole worklist under the floor is still fetched — one
/// sub-threshold span, never skipped.
#[test]
fn prefetch_runs_sub_floor_tail_is_fetched_as_is() {
    let (origin, mh, _m, hs) = big_origin(5);
    let art = artifact_name(&mh);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    let (src, ranges) = RecSource::new(origin.path());
    let (mut fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
    let pf = drive_runs(&mut fc, PREFETCH_MIN_RUN_DEFAULT, None);
    assert_eq!(
        *ranges.lock().unwrap(),
        vec![(header_len, 5 * CHUNK_RECORD_LEN)],
        "5 < 1019 even at the artifact end: fetched as-is"
    );
    assert_eq!((pf.spans, pf.records_adopted), (1, 5));
    drop(fc);
    let check = MemStore::open(target.path()).unwrap();
    assert!(hs.iter().all(|h| check.contains(h)));
}

/// (b) adoption equality: an unconditional big-run warm leaves the same
/// committed store content as walking every slot through chunk() (the
/// Phase-11 shape).
#[test]
fn prefetch_runs_matches_the_per_slot_walk_content() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, hb, hc) = chunk_hashes(&m0);

    // A: prefetch_drive over SharedChunks, unconditional, the default floor
    // (the 3-record artifact is itself a sub-threshold tail).
    let (src_a, _c) = FsSource::new(origin.path());
    let target_a = target_store();
    let (m_a, area_a, tstore_a) = prewarm(&mh, &art, &src_a, &target_a);
    let (fc_a, _stats_a) = fetching(tstore_a, src_a, &art, &m_a, &area_a, 8);
    let chunks_a = shared_chunks(fc_a);
    let pf = prefetch_drive(&chunks_a, PREFETCH_MIN_RUN_DEFAULT, None, &mut |_| {})
        .expect("drive")
        .expect("a fetching resolver drives");
    assert_eq!((pf.spans, pf.records_adopted), (1, 3));

    // B: the Phase-11 per-slot walk over the same three chunks.
    let (src_b, _c) = FsSource::new(origin.path());
    let target_b = target_store();
    let (m_b, area_b, tstore_b) = prewarm(&mh, &art, &src_b, &target_b);
    let (fc_b, _stats_b) = fetching(tstore_b, src_b, &art, &m_b, &area_b, 8);
    for h in [ha, hb, hc] {
        fc_b.chunk(&h).expect("walk");
    }
    drop(fc_b);

    let check_a = MemStore::open(target_a.path()).unwrap();
    let check_b = MemStore::open(target_b.path()).unwrap();
    assert_eq!(check_a.mem_len(), check_b.mem_len(), "same committed content");
    for h in [ha, hb, hc] {
        assert_eq!(
            check_a.read_record(CHUNK_TAG, &h).unwrap(),
            check_b.read_record(CHUNK_TAG, &h).unwrap()
        );
    }
}

/// (b), the dedup half: a present record inside a span completes the GET
/// (the piece-cache warming) but dedup-hits on adopt — the store grows
/// only by the missing records.
#[test]
fn prefetch_runs_present_records_inside_a_span_dedup_hit() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, hb, hc) = chunk_hashes(&m0);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    preplace(&origin, &mut tstore, &[hb]);
    let warm_len = tstore.mem_len();
    let (src, ranges) = RecSource::new(origin.path());
    let (mut fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
    // hints {AA} with floor 3: the [AA] run pads over BB (present) and the
    // pad completes into CC → one span covering all three.
    let pf = drive_runs(&mut fc, 3, Some(&[ha]));
    assert_eq!(*ranges.lock().unwrap(), vec![(header_len, 3 * CHUNK_RECORD_LEN)]);
    assert_eq!(pf.records_adopted, 2, "BB dedup-hit; AA + CC adopted");
    assert_eq!(pf.bytes_fetched, 3 * CHUNK_RECORD_LEN);
    drop(fc);
    let check = MemStore::open(target.path()).unwrap();
    assert_eq!(
        check.mem_len(),
        warm_len + 2 * CHUNK_RECORD_LEN,
        "a present record is never double-stored"
    );
    for h in [ha, hb, hc] {
        assert!(check.contains(&h));
    }
}

/// (c) hint-order mapping: hinted hashes map to sorted artifact indices —
/// a scrambled hint set covering everything drives the identical spans as
/// the unconditional walk.
#[test]
fn prefetch_runs_hints_map_to_sorted_artifact_indices() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, hb, hc) = chunk_hashes(&m0);
    let mut drives = Vec::new();
    for hints in [None, Some(vec![hc, ha, hb])] {
        let (src, _c) = FsSource::new(origin.path());
        let target = target_store();
        let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
        let (src, ranges) = RecSource::new(origin.path());
        let (mut fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
        let pf = drive_runs(&mut fc, 2, hints.as_deref());
        drives.push((ranges.lock().unwrap().clone(), pf));
    }
    assert_eq!(drives[0], drives[1], "scrambled full hints == unconditional");
    assert_eq!(drives[0].0.len(), 1, "one span covers the whole run");
}

/// (e) a corrupt record mid-span: the span's adoption dies with it
/// (nothing commits), the error propagates, and transport retries are not
/// burned on content failures — the miss path's shape mirrored.
#[test]
fn prefetch_runs_corrupt_record_dies_loud_and_adopts_nothing_of_the_span() {
    let (origin, mh, _m, hs) = big_origin(6);
    let art = artifact_name(&mh);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    let (csrc, _) = FsSource::new(origin.path());
    let csrc = CorruptSource {
        inner: csrc,
        from: header_len,
    };
    let (fc, stats) = fetching(tstore, csrc, &art, &m, &area, 8);
    // The floor-2 walk's first span is the whole [0,6) run; the corrupt
    // byte lands in its last record.
    assert!(fc.prefetch_runs(2, None).is_err(), "corrupt content is fatal");
    let (_, _, _, ret) = stats.snapshot();
    assert_eq!(ret, 0, "corruption fails the adopt, not the transport");
    drop(fc);
    let check = MemStore::open(target.path()).unwrap();
    assert!(
        hs.iter().all(|h| !check.contains(h)),
        "an uncommitted span adopts nothing a reopened store can see"
    );
}

/// (e), the transport half: a permanently failing source exhausts the
/// bounded retries, then dies loud — nothing adopted, never fabricated.
#[test]
fn prefetch_runs_permanent_failure_dies_after_bounded_retries() {
    let (origin, mh, _m, hs) = big_origin(6);
    let art = artifact_name(&mh);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let (fsrc, _) = FsSource::new(origin.path());
    let fsrc = FlakySource {
        inner: fsrc,
        fail_left: Cell::new(u32::MAX),
    };
    let (fc, stats) = fetching(tstore, fsrc, &art, &m, &area, 8);
    assert!(
        fc.prefetch_runs(2, None).is_err(),
        "permanent failure is fatal, not fabricated"
    );
    let (_, _, _, ret) = stats.snapshot();
    assert_eq!(ret, 3, "initial attempt + 3 bounded retries");
    drop(fc);
    let check = MemStore::open(target.path()).unwrap();
    assert!(hs.iter().all(|h| !check.contains(h)));
}

/// (f) --prefetch-min-run 1 IS the Phase-11 behavior: the hint drive and a
/// verbatim per-slot chunk() walk issue the same GETs, land the same
/// records, and commit the same store.
#[test]
fn prefetch_min_run_one_equals_phase11_per_slot_behavior() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, hb, hc) = chunk_hashes(&m0);

    // A: prefetch_hints at min-run 1 (the --prefetch-min-run 1 path).
    let (src_a, _c) = FsSource::new(origin.path());
    let target_a = target_store();
    let (m_a, area_a, tstore_a) = prewarm(&mh, &art, &src_a, &target_a);
    let (src_a, ranges_a) = RecSource::new(origin.path());
    let (fc_a, stats_a) = fetching(tstore_a, src_a, &art, &m_a, &area_a, 8);
    let chunks_a = shared_chunks(fc_a);
    let mut bitmap = vec![0u8; 512usize.div_ceil(8)];
    bitmap[0] |= 1;
    bitmap[300 / 8] |= 1 << (300 % 8);
    let warmed = prefetch_hints(&chunks_a, &m_a.blocks[0], &bitmap, 1, &mut |_| {}).expect("prefetch");
    assert_eq!(warmed, 2);

    // B: the Phase-11 per-slot walk, verbatim.
    let (src_b, _c) = FsSource::new(origin.path());
    let target_b = target_store();
    let (m_b, area_b, tstore_b) = prewarm(&mh, &art, &src_b, &target_b);
    let (src_b, ranges_b) = RecSource::new(origin.path());
    let (fc_b, stats_b) = fetching(tstore_b, src_b, &art, &m_b, &area_b, 8);
    fc_b.chunk(&ha).expect("walk AA");
    fc_b.chunk(&hb).expect("walk BB");

    assert_eq!(
        *ranges_a.lock().unwrap(),
        vec![(area_a.base, 3 * CHUNK_RECORD_LEN)],
        "the floor-1 drive coalesces the run exactly like the walk"
    );
    assert_eq!(*ranges_a.lock().unwrap(), *ranges_b.lock().unwrap(), "same GETs");
    assert_eq!(stats_a.snapshot(), stats_b.snapshot(), "same FETCHED accounting");
    drop(fc_b);
    let check_a = MemStore::open(target_a.path()).unwrap();
    let check_b = MemStore::open(target_b.path()).unwrap();
    assert_eq!(check_a.mem_len(), check_b.mem_len());
    for h in [ha, hb, hc] {
        assert!(check_a.contains(&h) && check_b.contains(&h));
    }
}

// ---------------------------------------------------------------------------
// Phase 12 Track C (Design 8): warm-pool slots for the QEMU arm — the
// assign codec, the loud failure path (bad assign → {"ok":false} + nonzero
// exit + the spawned child reaped), and an opt-in end-to-end pool serve
// against a real QEMU (QEMU_BIN, 64 MiB, TCG). Spec:
// docs/superpowers/specs/2026-08-04-agentvfs-phase12-fork-window-design.md
// ---------------------------------------------------------------------------

use agentvfs::hash::hex_to_hash_strict;
use agentvfs::memserve::{pool_reply_err, pool_reply_ok, read_ctl_line, PoolAssign};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

#[test]
fn pool_assign_codec_round_trips_the_full_and_minimal_shapes() {
    let full = PoolAssign::parse(
        r#"{"manifest":"deadbeef","store":"/s","light_stream":"/l.stream","lazy_block":"mem","fetch":"http://h/snap-x","proxy":"http://p:3128","hints":"cafe","hints_file":"/t.wire","prefault":true}"#,
    )
    .expect("full assign");
    assert_eq!(full.manifest, "deadbeef");
    assert_eq!(full.store, PathBuf::from("/s"));
    assert_eq!(full.light_stream, PathBuf::from("/l.stream"));
    assert_eq!(full.lazy_block, "mem");
    assert_eq!(full.fetch.as_deref(), Some("http://h/snap-x"));
    assert_eq!(full.proxy.as_deref(), Some("http://p:3128"));
    assert_eq!(full.hints.as_deref(), Some("cafe"));
    assert_eq!(full.hints_file.as_deref(), Some(std::path::Path::new("/t.wire")));
    assert!(full.prefault);

    // The optionals default out when absent (the gate's minimal assign).
    let min = PoolAssign::parse(
        r#"{"manifest":"deadbeef","store":"/s","light_stream":"/l","lazy_block":"pc.ram"}"#,
    )
    .expect("minimal assign");
    assert!(min.fetch.is_none() && min.proxy.is_none());
    assert!(min.hints.is_none() && min.hints_file.is_none());
    assert!(!min.prefault);
}

#[test]
fn pool_assign_rejects_malformed_lines() {
    assert!(PoolAssign::parse("not json").is_err());
    // A required field missing (store/light_stream/lazy_block absent).
    assert!(PoolAssign::parse(r#"{"manifest":"deadbeef"}"#).is_err());
    // A wrong field type.
    assert!(PoolAssign::parse(
        r#"{"manifest":"deadbeef","store":"/s","light_stream":"/l","lazy_block":"mem","prefault":"yes"}"#
    )
    .is_err());
}

#[test]
fn pool_reply_lines_and_the_ctl_line_reader() {
    let ok: serde_json::Value =
        serde_json::from_str(&pool_reply_ok(std::path::Path::new("/run/ready"))).expect("ok json");
    assert_eq!(ok["ok"], serde_json::json!(true));
    assert_eq!(ok["ready"], serde_json::json!("/run/ready"));
    let er: serde_json::Value = serde_json::from_str(&pool_reply_err("boom: bad manifest")).expect("err json");
    assert_eq!(er["ok"], serde_json::json!(false));
    assert_eq!(er["error"].as_str().unwrap(), "boom: bad manifest");

    // The ctl line unit: newline-terminated; EOF mid-line is loud.
    let mut cur = std::io::Cursor::new(b"{\"ok\":true}\nrest".to_vec());
    assert_eq!(read_ctl_line(&mut cur).expect("line"), "{\"ok\":true}");
    let mut cur = std::io::Cursor::new(b"no newline".to_vec());
    assert!(read_ctl_line(&mut cur).is_err());
}

/// The pool tests' slot RAM size (1 MiB — small enough for a hermetic
/// memfd helper, expressible in whole MiB for --ram-size-mib).
const POOL_RAM_MIB: u64 = 1;

/// A 1 MiB one-block fixture for the pool tests: slot 0 is a 0xAA chunk,
/// the rest are the zero chunk; used_length == POOL_RAM_MIB so the
/// slot/snapshot shape pin passes.
fn pool_fixture() -> (tempfile::TempDir, MemStore, Hash, Manifest) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let ha = store.write_record(b"chunk", &chunk_body(0xAA)).expect("chunk A");
    let mut page_hashes = vec![ha];
    page_hashes.resize((POOL_RAM_MIB * 256) as usize, zero_chunk_hash());
    let m = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: Vec::new(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: b"pc.ram".to_vec(),
            used_length: POOL_RAM_MIB * 1024 * 1024,
            page_hashes,
        }],
        tail_hash: ZERO_HASH,
        branch: "main".to_string(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&m).expect("encode");
    let mh = store.write_record(b"mman", &mbody).expect("mman");
    store.commit().expect("commit");
    (dir, store, mh, m)
}

/// The slot's stand-in "qemu": this test binary re-exec'd in helper mode
/// (the inject_register_uffd_into_spawned_child pattern). It maps a
/// pc.ram-sized memfd so the pool prefix (VMA wait → inject → dup)
/// completes without a real QEMU, then waits to be killed.
fn pool_helper_main() {
    let bytes = POOL_RAM_MIB * 1024 * 1024;
    let fd = unsafe { libc::memfd_create(c"pc.ram".as_ptr(), 0) };
    assert!(fd >= 0);
    assert_eq!(unsafe { libc::ftruncate(fd, bytes as i64) }, 0);
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            bytes as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    println!("READY");
    std::io::stdout().flush().unwrap();
    // Block until the slot kills us (a bad assign reaps the child) or our
    // stdin closes (the slot is gone).
    let mut sink = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut sink);
    std::process::exit(0);
}

/// Direct children of `ppid`, from /proc (the cleanup check needs the
/// helper's pid, which only the slot knows).
fn children_of(ppid: u32) -> Vec<i32> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").expect("read /proc") {
        let e = e.expect("proc entry");
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        // stat: pid (comm) state ppid ... — comm may hold spaces/parens.
        let Some(close) = stat.rfind(')') else { continue };
        let mut it = stat[close + 2..].split_whitespace();
        let _state = it.next();
        let Some(p) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if p == ppid {
            out.push(pid);
        }
    }
    out
}

/// Poll for a path (a socket's existence = its server is up), with a crash
/// check on the process that should create it.
fn wait_for_path(p: &std::path::Path, child: &mut std::process::Child) {
    for _ in 0..200 {
        if p.exists() {
            return;
        }
        if let Some(st) = child.try_wait().expect("try_wait") {
            panic!("process exited ({st}) before {} appeared", p.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{} never appeared (10 s)", p.display());
}

/// A loud assign failure must come back as {"ok":false,...} on the ctl
/// connection, exit the slot nonzero, and reap the spawned child (it was
/// registered-but-unserved — die, never stall). The slot's "qemu" is the
/// helper above, so no real QEMU is needed.
#[test]
fn pool_slot_bad_assign_replies_error_and_reaps_the_child() {
    if std::env::var("MEMSERVE_POOL_HELPER").is_ok() {
        pool_helper_main();
        return;
    }
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let bin = env!("CARGO_BIN_EXE_memsnap");
    let exe = std::env::current_exe().unwrap();
    let (dir, _store, mh, _m) = pool_fixture();
    let mhex = hash_to_hex(&mh);

    let cases: Vec<serde_json::Value> = vec![
        // Bad manifest hex.
        serde_json::json!({"manifest":"zz","store":dir.path(),"light_stream":"/none","lazy_block":"pc.ram"}),
        // Valid hex, missing store.
        serde_json::json!({"manifest":mhex,"store":dir.path().join("no-such-store"),"light_stream":"/none","lazy_block":"pc.ram"}),
        // Store ok, manifest ok, lazy block absent from the manifest.
        serde_json::json!({"manifest":mhex,"store":dir.path(),"light_stream":"/none","lazy_block":"nope"}),
        // Block present and shape-pinned, but the light stream is unreadable.
        serde_json::json!({"manifest":mhex,"store":dir.path(),"light_stream":dir.path().join("no-such-stream"),"lazy_block":"pc.ram"}),
        // Not JSON at all.
        serde_json::json!("garbage"),
    ];
    for (i, assign) in cases.iter().enumerate() {
        let cdir = dir.path().join(format!("case{i}"));
        std::fs::create_dir(&cdir).expect("case dir");
        let ctl = cdir.join("ctl.sock");
        let mut slot = Command::new(bin)
            .args(["serve", "--pool"])
            .arg(&ctl)
            .args(["--ram-size-mib", &POOL_RAM_MIB.to_string()])
            .arg("--qmp")
            .arg(cdir.join("qmp.sock"))
            .arg("--ready")
            .arg(cdir.join("ready"))
            .arg("--")
            .arg(&exe)
            .args(["pool_slot_bad_assign_replies_error_and_reaps_the_child", "--exact", "--nocapture"])
            .env("MEMSERVE_POOL_HELPER", "1")
            .stdin(Stdio::piped()) // held open so the helper blocks in its read
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pool slot");
        wait_for_path(&ctl, &mut slot);
        let helpers = children_of(slot.id());
        assert_eq!(helpers.len(), 1, "the slot has exactly one child (the helper)");
        let helper_pid = helpers[0];

        let mut conn = UnixStream::connect(&ctl).expect("connect ctl");
        conn.write_all(assign.to_string().as_bytes()).expect("send assign");
        conn.write_all(b"\n").expect("newline");
        let reply = read_ctl_line(&mut conn).expect("reply line");
        let reply: serde_json::Value = serde_json::from_str(&reply).expect("reply json");
        assert_eq!(reply["ok"], serde_json::json!(false), "case {i}: {reply}");
        assert!(
            reply["error"].as_str().is_some_and(|e| !e.is_empty()),
            "case {i}: a loud error string: {reply}"
        );

        let out = slot.wait_with_output().expect("slot wait");
        assert!(
            !out.status.success(),
            "case {i}: the slot must exit nonzero: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            unsafe { libc::kill(helper_pid, 0) } != 0,
            "case {i}: the spawned child was reaped"
        );
    }
}

/// A minimal QMP round trip for the live test: connect, read the greeting,
/// qmp_capabilities, then one command; the reply's "return" comes back
/// (async events are skipped). Test-local so the library's client stays
/// untouched; the line unit is the ctl protocol's.
fn qmp_exec(sock: &std::path::Path, cmd: &serde_json::Value) -> serde_json::Value {
    fn exec(
        w: &mut UnixStream,
        r: &mut UnixStream,
        c: &serde_json::Value,
    ) -> serde_json::Value {
        w.write_all(c.to_string().as_bytes()).expect("qmp send");
        w.write_all(b"\n").expect("qmp newline");
        w.flush().expect("qmp flush");
        loop {
            let line = read_ctl_line(r).expect("qmp reply");
            let v: serde_json::Value = serde_json::from_str(&line).expect("qmp json");
            if let Some(ret) = v.get("return") {
                return ret.clone();
            }
            if let Some(e) = v.get("error") {
                panic!("qmp error: {e}");
            }
            // async event: skip
        }
    }
    let stream = UnixStream::connect(sock).expect("qmp connect");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .expect("read timeout");
    let (mut r, mut w) = (stream.try_clone().expect("clone"), stream);
    let _greeting = read_ctl_line(&mut r).expect("greeting");
    exec(&mut w, &mut r, &serde_json::json!({"execute": "qmp_capabilities"}));
    exec(&mut w, &mut r, cmd)
}

/// End-to-end pool serve against a real QEMU. OPT-IN: runs only when
/// QEMU_BIN names a qemu-system binary (e.g. `QEMU_BIN=qemu-system-x86_64
/// cargo test -p agentvfs pool_slot_serves_real_qemu -- --nocapture`);
/// unset → skip, the same discipline as the uffd gate. A 64 MiB TCG parent
/// (no kernel, paused) is captured via QMP migrate, the stream is split
/// and joined light through the CLI, and a pool slot serves a child from
/// one assign line; the child's whole guest RAM is then read back through
/// the serve (QMP pmemsave) and compared byte-for-byte with the parent's.
#[test]
fn pool_slot_serves_real_qemu_from_one_assign() {
    let Ok(qemu) = std::env::var("QEMU_BIN") else {
        eprintln!("skip: QEMU_BIN unset (opt-in live-QEMU test)");
        return;
    };
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    const RAM: u64 = 64 * 1024 * 1024;
    let bin = env!("CARGO_BIN_EXE_memsnap");
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path();
    let ram_args = [
        "-m", "64", "-smp", "1", "-display", "none", "-monitor", "none", "-no-reboot",
        "-accel", "tcg",
        "-object", "memory-backend-memfd,id=mem,size=64M,share=on",
        "-numa", "node,memdev=mem",
    ];

    // Capture a real parent's migration stream (paused: machine state only).
    let parent_qmp = d.join("parent.qmp");
    let full_stream = d.join("full.stream");
    let parent_ram = d.join("parent.ram");
    let mut parent = Command::new(&qemu)
        .args(ram_args)
        .arg("-qmp")
        .arg(format!("unix:{},server=on,wait=off", parent_qmp.display()))
        .arg("-S")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn parent qemu");
    wait_for_path(&parent_qmp, &mut parent);
    qmp_exec(
        &parent_qmp,
        &serde_json::json!({"execute": "migrate", "arguments": {"uri": format!("file:{}", full_stream.display())}}),
    );
    agentvfs::memserve::wait_qmp_completed(&parent_qmp, std::time::Duration::from_secs(60))
        .expect("parent migrate completed");
    qmp_exec(
        &parent_qmp,
        &serde_json::json!({"execute": "pmemsave", "arguments": {"val": 0, "size": RAM, "filename": parent_ram.display().to_string()}}),
    );
    qmp_exec(&parent_qmp, &serde_json::json!({"execute": "quit"}));
    let st = parent.wait().expect("parent wait");
    assert!(st.success(), "parent qemu exit: {st}");

    // Split + join light through the CLI (the gate's own path).
    let store = d.join("store");
    std::fs::create_dir(&store).expect("store dir");
    std::fs::write(store.join("version"), b"2\n").expect("store version");
    let out = Command::new(bin)
        .arg("split")
        .arg(&full_stream)
        .arg(&store)
        .output()
        .expect("run memsnap split");
    assert!(out.status.success(), "split: {}", String::from_utf8_lossy(&out.stderr));
    let mhex = String::from_utf8(out.stdout).expect("split hex utf8").trim().to_string();

    let mstore = MemStore::open(&store).expect("reopen store");
    let mh = hex_to_hash_strict(&mhex).expect("mhash");
    let m = load_manifest(&mstore, &mh).expect("load manifest");
    let blk = m
        .blocks
        .iter()
        .find(|b| b.used_length == RAM)
        .expect("a 64 MiB ramblock in the manifest");
    let lazy = String::from_utf8(blk.name.clone()).expect("block name utf8");

    let light = d.join("light.stream");
    let out = Command::new(bin)
        .args(["join", "--light", &lazy, &mhex])
        .arg(&store)
        .arg(&light)
        .output()
        .expect("run memsnap join");
    assert!(out.status.success(), "join: {}", String::from_utf8_lossy(&out.stderr));

    // Spawn the pool slot; the ctl socket's appearance is the slot-ready
    // signal (the listener is bound only after the registration is live).
    let ctl = d.join("ctl.sock");
    let child_qmp = d.join("child.qmp");
    let ready = d.join("ready");
    let mut slot = Command::new(bin)
        .args(["serve", "--pool"])
        .arg(&ctl)
        .args(["--ram-size-mib", "64"])
        .arg("--qmp")
        .arg(&child_qmp)
        .arg("--ready")
        .arg(&ready)
        .arg("--")
        .arg(&qemu)
        .args(ram_args)
        .arg("-qmp")
        .arg(format!("unix:{},server=on,wait=off", child_qmp.display()))
        .args(["-incoming", "defer", "-S"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pool slot");
    wait_for_path(&ctl, &mut slot);

    // Checkout: one assign line; the ok reply implies the ready file.
    let mut conn = UnixStream::connect(&ctl).expect("connect ctl");
    let assign = serde_json::json!({
        "manifest": mhex,
        "store": store,
        "light_stream": light,
        "lazy_block": lazy,
    });
    conn.write_all(assign.to_string().as_bytes()).expect("send assign");
    conn.write_all(b"\n").expect("newline");
    let reply = read_ctl_line(&mut conn).expect("reply line");
    let reply: serde_json::Value = serde_json::from_str(&reply).expect("reply json");
    if reply["ok"] != serde_json::json!(true) {
        let out = slot.wait_with_output().expect("slot wait");
        panic!(
            "assign rejected: {reply}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(ready.exists(), "ok reply implies the ready file");
    drop(conn);

    // The whole of guest RAM, read back through the serve, must equal the
    // parent's (pmemsave faults every unserved page through the slot).
    let child_ram = d.join("child.ram");
    qmp_exec(
        &child_qmp,
        &serde_json::json!({"execute": "pmemsave", "arguments": {"val": 0, "size": RAM, "filename": child_ram.display().to_string()}}),
    );
    let parent_bytes = std::fs::read(&parent_ram).expect("read parent.ram");
    let child_bytes = std::fs::read(&child_ram).expect("read child.ram");
    assert_eq!(parent_bytes.len(), RAM as usize, "parent pmemsave size");
    assert_eq!(child_bytes.len(), RAM as usize, "child pmemsave size");
    assert_eq!(child_bytes, parent_bytes, "served guest RAM must equal the parent's");

    // Release: quit the child; the slot's exit path prints SERVED/TOUCHED
    // and exits zero, as the direct arm does.
    qmp_exec(&child_qmp, &serde_json::json!({"execute": "quit"}));
    let out = slot.wait_with_output().expect("slot wait");
    assert!(
        out.status.success(),
        "slot exit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let served = stdout
        .lines()
        .find(|l| l.starts_with("SERVED faults="))
        .expect("SERVED line");
    let pages: u64 = served
        .split_whitespace()
        .find_map(|t| t.strip_prefix("pages="))
        .and_then(|t| t.parse().ok())
        .expect("pages= in SERVED");
    // Machine init populates a few pages before the registration exists
    // (observed: 96 with this argv); present pages never fault — clawback
    // owns them — so the served count is the block minus that set. The
    // byte-for-byte pmemsave equality above is the content check; this
    // just proves the bulk of RAM genuinely rode the uffd path.
    assert!(
        pages + 4096 >= RAM / PAGE as u64,
        "the bulk of guest RAM came through the serve: {served}"
    );
    assert!(stdout.contains("TOUCHED "), "TOUCHED line: {stdout}");
    eprintln!("pool e2e ok: {served}");
}


// ---------------------------------------------------------------------------
// Phase 12 Track B, the spawn gate: WITHOUT hints the unconditional drive
// is opt-in (--prefetch-all, default off — the frozen --fetch-no-hints gate
// arms, gate 9.7 cold / gate11 r2a, must see the exact Phase-11 behavior:
// zero prefetch work). With hints the hinted warm is default-on.
// ---------------------------------------------------------------------------

use agentvfs::memserve::{spawn_prefetch_thread, ServeChildOpts};
use agentvfs::memsnap::{Thint, ThintBlock};

fn gate_opts(hints: Option<Thint>, prefetch_all: bool) -> ServeChildOpts {
    ServeChildOpts {
        readahead: 0,
        hints,
        prefault: false,
        prefetch_min_run: PREFETCH_MIN_RUN_DEFAULT,
        prefetch_all,
    }
}

/// Poll a reopened store until every hash is present (the detached prefetch
/// thread commits asynchronously) or the deadline passes.
fn wait_warm(target: &tempfile::TempDir, hs: &[Hash]) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        {
            let check = MemStore::open(target.path()).unwrap();
            if hs.iter().all(|h| check.contains(h)) {
                return true;
            }
        }
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// (a) no hints and no --prefetch-all: no prefetch thread, zero GETs — the
/// frozen-baseline behavior bit-for-bit.
#[test]
fn prefetch_spawn_is_off_without_hints_or_prefetch_all() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (src, calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let calls_prefix = calls.load(Ordering::Relaxed);
    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);
    let opts = gate_opts(None, false);
    // No channel and no thread (prefault is unarmed either way).
    assert!(spawn_prefetch_thread(&chunks, &m.blocks[0], &opts).is_none());
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        calls.load(Ordering::Relaxed) - calls_prefix,
        0,
        "zero prefetch GETs without hints or --prefetch-all"
    );
    assert_eq!(stats.snapshot().2, 0, "zero batches");
    let _ = m0;
}

/// (b) no hints + --prefetch-all: the unconditional artifact-order drive
/// warms the store (the mechanism the run-building tests above pin).
#[test]
fn prefetch_spawn_all_drives_the_unconditional_warm() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, hb, hc) = chunk_hashes(&m0);
    let (src, calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let calls_prefix = calls.load(Ordering::Relaxed);
    let (fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);
    let opts = gate_opts(None, true);
    // Prefault unarmed → no channel; the thread is running the drive.
    assert!(spawn_prefetch_thread(&chunks, &m.blocks[0], &opts).is_none());
    assert!(
        wait_warm(&target, &[ha, hb, hc]),
        "the unconditional drive never warmed the store"
    );
    assert_eq!(
        calls.load(Ordering::Relaxed) - calls_prefix,
        1,
        "the 3-record artifact is one sub-threshold span"
    );
}

/// (c) with hints the warm is default-on — --prefetch-all is irrelevant.
#[test]
fn prefetch_spawn_with_hints_is_default_on() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, hb, hc) = chunk_hashes(&m0);
    let (src, calls) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let calls_prefix = calls.load(Ordering::Relaxed);
    let (fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);
    // The recording serve's touched-set: pc.ram slots 0 and 300.
    let mut bitmap = vec![0u8; 512usize.div_ceil(8)];
    bitmap[0] |= 1;
    bitmap[300 / 8] |= 1 << (300 % 8);
    let hints = Thint {
        manifest: mh,
        blocks: vec![ThintBlock {
            name: b"pc.ram".to_vec(),
            bitmap,
        }],
    };
    let opts = gate_opts(Some(hints), false);
    assert!(spawn_prefetch_thread(&chunks, &m.blocks[0], &opts).is_none());
    assert!(
        wait_warm(&target, &[ha, hb, hc]),
        "the hinted warm is default-on: the span adopted the hinted run"
    );
    assert_eq!(calls.load(Ordering::Relaxed) - calls_prefix, 1, "one span");
}


// ---------------------------------------------------------------------------
// Split-mutex follow-up (the Phase-11/12 specs' recorded risk): the fetching
// resolver's network time rides no lock the fault path needs — plan/adopt/
// commit under the short state lock, the GET outside it, duplicate GETs
// suppressed by the in-flight registry + condvar. Pinned with barrier-gated
// FS fakes (interleavings are barrier-ordered, never wall-clock), watchdog
// timeouts on every rendezvous so a regression deadlocks loudly, not flaky.
// ---------------------------------------------------------------------------

use std::sync::atomic::AtomicBool;
use std::sync::Barrier;

/// The shared GET log (offset, len per attempt) the gated sources hand back.
type RangeLog = Arc<Mutex<Vec<(u64, u64)>>>;

/// Every ranged GET is counted, recorded, and passed to the test's hook
/// INSIDE the GET (before the bytes are served), so one exact GET can be
/// barrier-pinned in flight while every other GET serves straight through.
/// (The pre-warm rides a separate plain FsSource, as with RecSource — only
/// the exercised GETs land here.)
struct GateSource {
    inner: FsSource,
    attempts: Arc<AtomicUsize>,
    ranges: RangeLog,
    hook: Arc<dyn Fn(usize, u64, u64) + Send + Sync>,
}

impl GateSource {
    fn new(
        root: &std::path::Path,
        hook: impl Fn(usize, u64, u64) + Send + Sync + 'static,
    ) -> (Self, Arc<AtomicUsize>, RangeLog) {
        let (inner, _calls) = FsSource::new(root);
        let attempts = Arc::new(AtomicUsize::new(0));
        let ranges = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                inner,
                attempts: Arc::clone(&attempts),
                ranges: Arc::clone(&ranges),
                hook: Arc::new(hook),
            },
            attempts,
            ranges,
        )
    }
}

impl RangeSource for GateSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        self.inner.get_all(path)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        let n = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        self.ranges.lock().unwrap().push((offset, len));
        (self.hook)(n, offset, len);
        self.inner.get_range(path, offset, len)
    }
}

/// Fails every ranged GET while `fail` is set (the failure tests'
/// transport). Attempts are counted and hooked BEFORE the failure check,
/// so even a failing attempt is barrier-pinnable, and the attempt count
/// doubles as the bounded-retry schedule's witness.
struct SwitchSource {
    inner: FsSource,
    fail: Arc<AtomicBool>,
    attempts: Arc<AtomicUsize>,
    hook: Arc<dyn Fn(usize, u64, u64) + Send + Sync>,
}

impl SwitchSource {
    fn new(
        root: &std::path::Path,
        fail: Arc<AtomicBool>,
        hook: impl Fn(usize, u64, u64) + Send + Sync + 'static,
    ) -> (Self, Arc<AtomicUsize>) {
        let (inner, _calls) = FsSource::new(root);
        let attempts = Arc::new(AtomicUsize::new(0));
        (
            Self {
                inner,
                fail,
                attempts: Arc::clone(&attempts),
                hook: Arc::new(hook),
            },
            attempts,
        )
    }
}

impl RangeSource for SwitchSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        self.inner.get_all(path)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        let n = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        (self.hook)(n, offset, len);
        if self.fail.load(Ordering::SeqCst) {
            return Err(agentvfs::CasError::Missing(
                "switch source failing".to_string(),
            ));
        }
        self.inner.get_range(path, offset, len)
    }
}

/// (a) head-of-line: a prefetch span's GET in flight must NOT delay an
/// independent fault's fill. The span [0,2) is barrier-pinned inside its
/// GET; the fault's record 3 fetch ([3,4), disjoint) must complete anyway —
/// proven by the body arriving while the span is still blocked. Under the
/// pre-split single mutex the fill queued behind the span's GET and the
/// watchdog below fired.
#[test]
fn split_mutex_prefetch_get_never_blocks_an_independent_fault() {
    let (origin, mh, _m, hs) = big_origin(6);
    let art = artifact_name(&mh);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    // Records 2 and 4 present: the drive's first span is [0,2); record 3's
    // miss run is [3,4) — disjoint from the span.
    preplace(&origin, &mut tstore, &[hs[2], hs[4]]);
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let (started2, release2) = (Arc::clone(&started), Arc::clone(&release));
    let (src, attempts, ranges) = GateSource::new(origin.path(), move |_n, off, len| {
        if off == header_len && len == 2 * CHUNK_RECORD_LEN {
            started2.wait(); // the span's GET is now in flight
            release2.wait(); // hold it until the fault's fill has landed
        }
    });
    let (fc, _stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);

    let drive_chunks = Arc::clone(&chunks);
    let drive = std::thread::spawn(move || {
        prefetch_drive(&drive_chunks, 1, None, &mut |_| {}).expect("drive")
    });

    let fault_chunks = Arc::clone(&chunks);
    let h3 = hs[3];
    let (tx, rx) = std::sync::mpsc::channel();
    let fault = std::thread::spawn(move || {
        started.wait(); // the prefetch span's GET is in flight now
        let body = fault_chunks.chunk(&h3);
        tx.send(body).expect("send");
    });

    // The fill lands while the span's GET is still pinned — its only cost
    // is its own one-record fetch.
    let body = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("watchdog: the fault fill queued behind the prefetch span's GET (head-of-line)")
        .expect("fault chunk");
    assert_eq!(body, chunk_body_id(3), "the independent fill's content");
    release.wait(); // let the span's GET finish; the drive completes
    let total = drive
        .join()
        .expect("drive join")
        .expect("a fetching resolver drives");
    fault.join().expect("fault join");
    assert_eq!(
        (total.spans, total.records_adopted),
        (2, 3),
        "[0,2) then [5,6)"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "span [0,2), fault [3,4), span [5,6)"
    );
    let mut got = ranges.lock().unwrap().clone();
    got.sort_unstable();
    assert_eq!(
        got,
        vec![
            (header_len, 2 * CHUNK_RECORD_LEN),
            (header_len + 3 * CHUNK_RECORD_LEN, CHUNK_RECORD_LEN),
            (header_len + 5 * CHUNK_RECORD_LEN, CHUNK_RECORD_LEN)
        ],
        "the fault's GET is exactly its own run — never the span's"
    );
    let check = MemStore::open(target.path()).unwrap();
    for (i, h) in hs.iter().enumerate() {
        assert_eq!(
            check.read_record(CHUNK_TAG, h).unwrap(),
            chunk_body_id(i),
            "record {i}"
        );
    }
}

/// (b) duplicate suppression: two concurrent missers of the same record
/// share ONE GET — the second waits on the condvar and finds the record
/// local. A duplicate GET would be attempt 2, which the hook parks forever;
/// the watchdog turns that into a loud failure instead of a flake.
#[test]
fn split_mutex_duplicate_missers_share_one_get() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, _hb, _hc) = chunk_hashes(&m0);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let in_get = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let duplicate = Arc::new(Barrier::new(2)); // never fully arrived
    let (in_get2, release2, duplicate2) = (
        Arc::clone(&in_get),
        Arc::clone(&release),
        Arc::clone(&duplicate),
    );
    let (src, attempts, _ranges) = GateSource::new(origin.path(), move |n, _off, _len| {
        match n {
            1 => {
                in_get2.wait(); // the fetcher's GET is now in flight
                release2.wait(); // hold it until the second misser is in
            }
            _ => {
                duplicate2.wait(); // a duplicate GET parks here; the watchdog fires
            }
        }
    });
    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);

    let (tx, rx) = std::sync::mpsc::channel();
    let mut handles = Vec::new();
    for role in ["first", "second"] {
        let chunks = Arc::clone(&chunks);
        let tx = tx.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let h = std::thread::spawn(move || {
            started_tx.send(()).expect("starting");
            tx.send(chunks.chunk(&ha)).expect("send");
        });
        started_rx.recv().expect("misser starting");
        if role == "first" {
            in_get.wait(); // the first misser's GET is pinned in flight
        }
        handles.push((role, h));
    }
    // The second misser called chunk() while the first GET was in flight.
    release.wait();
    for (role, h) in handles {
        let body = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|_| {
                panic!("watchdog: the {role} misser never returned (duplicate GET or deadlock)")
            })
            .expect("chunk body");
        assert_eq!(&body[8..], &page(0xAA)[..], "{role} misser's content");
        h.join().expect("misser join");
    }
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "exactly one GET for two missers"
    );
    let (rec, byt, bat, ret) = stats.snapshot();
    assert_eq!(
        (rec, bat, ret),
        (3, 1, 0),
        "one batch adopts the coalesced run"
    );
    assert_eq!(byt, 3 * CHUNK_RECORD_LEN);
}

/// (c) failure propagation: an in-flight fetcher failing after bounded
/// retries wakes its waiter, which re-plans onto its OWN fetch path (the
/// switch is flipped before the waiter's first GET — pinned by the
/// attempt-5 gate, so the wake/re-plan is what's exercised, not luck).
#[test]
fn split_mutex_failed_fetch_wakes_the_waiter_to_its_own_fetch() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, _hb, _hc) = chunk_hashes(&m0);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let fail = Arc::new(AtomicBool::new(true));
    let first_attempt = Arc::new(Barrier::new(2));
    let waiter_get = Arc::new(Barrier::new(2));
    let (first_attempt2, waiter_get2) = (Arc::clone(&first_attempt), Arc::clone(&waiter_get));
    let (src, attempts) =
        SwitchSource::new(origin.path(), Arc::clone(&fail), move |n, _off, _len| {
            if n == 1 {
                first_attempt2.wait(); // the fetcher is inside its first GET
            }
            if n == 5 {
                waiter_get2.wait(); // the woken waiter's first GET: held for the flip
            }
        });
    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);

    let fetcher_chunks = Arc::clone(&chunks);
    let (tx1, rx1) = std::sync::mpsc::channel();
    let fetcher = std::thread::spawn(move || tx1.send(fetcher_chunks.chunk(&ha)).expect("send"));

    first_attempt.wait(); // the fetcher is in flight on the run [0,3)
    let waiter_chunks = Arc::clone(&chunks);
    let (tx2, rx2) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || tx2.send(waiter_chunks.chunk(&ha)).expect("send"));

    // The fetcher exhausts its bounded retries (250ms + 1s + 4s) and dies
    // loud; its cleanup must wake the waiter, not leave it parked.
    let err = rx1
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("watchdog: the fetcher never returned")
        .expect_err("the fetcher dies loud on a permanent failure");
    assert!(err.to_string().contains("switch source failing"), "{err}");
    fetcher.join().expect("fetcher join");

    fail.store(false, Ordering::SeqCst);
    waiter_get.wait(); // release the woken waiter's own GET
    let body = rx2
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("watchdog: the waiter never woke (deadlock after the fetcher's failure)")
        .expect("the waiter's own fetch succeeds");
    assert_eq!(&body[8..], &page(0xAA)[..], "the waiter's content");
    waiter.join().expect("waiter join");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        5,
        "fetcher: initial + 3 retries; waiter: one clean GET"
    );
    let (_rec, _byt, bat, ret) = stats.snapshot();
    assert_eq!(
        (bat, ret),
        (1, 3),
        "the waiter's one batch; the fetcher's three retries"
    );
}

/// (c), the all-the-way-down half: the waiter woken by the fetcher's
/// failure takes its own bounded-retry path and ALSO dies loud — never an
/// infinite wait, never a fabricated page.
#[test]
fn split_mutex_permanent_failure_dies_loud_for_fetcher_and_waiter() {
    let (origin, mh, m0) = origin_snapshot();
    let art = artifact_name(&mh);
    let (ha, _hb, _hc) = chunk_hashes(&m0);
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, tstore) = prewarm(&mh, &art, &src, &target);
    let fail = Arc::new(AtomicBool::new(true)); // never flips
    let first_attempt = Arc::new(Barrier::new(2));
    let first_attempt2 = Arc::clone(&first_attempt);
    let (src, attempts) = SwitchSource::new(origin.path(), fail, move |n, _off, _len| {
        if n == 1 {
            first_attempt2.wait();
        }
    });
    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);

    let fetcher_chunks = Arc::clone(&chunks);
    let (tx1, rx1) = std::sync::mpsc::channel();
    let fetcher = std::thread::spawn(move || tx1.send(fetcher_chunks.chunk(&ha)).expect("send"));

    first_attempt.wait();
    let waiter_chunks = Arc::clone(&chunks);
    let (tx2, rx2) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || tx2.send(waiter_chunks.chunk(&ha)).expect("send"));

    for (role, rx) in [("fetcher", &rx1), ("waiter", &rx2)] {
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("watchdog: the {role} hung instead of dying loud"))
            .expect_err("dies loud, never fabricates");
        assert!(
            err.to_string().contains("switch source failing"),
            "{role}: {err}"
        );
    }
    fetcher.join().expect("fetcher join");
    waiter.join().expect("waiter join");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        8,
        "each takes its own initial + 3 bounded retries"
    );
    let (_rec, _byt, bat, ret) = stats.snapshot();
    assert_eq!(
        (bat, ret),
        (0, 6),
        "nothing adopted; both retry schedules spent"
    );
    let check = MemStore::open(target.path()).unwrap();
    assert!(!check.contains(&ha), "a failed fetch adopts nothing");
}

/// (d) adopt/commit integrity under concurrent fills: three fault fetches
/// land their runs while a prefetch span's GET is in flight (barrier-pinned
/// — the faults join BEFORE the span is released, so the concurrency is
/// proven, not scheduled). The resulting store equals the sequential
/// drive's record-for-record.
#[test]
fn split_mutex_concurrent_fills_match_the_sequential_store() {
    let (origin, mh, _m, hs) = big_origin(12);
    let art = artifact_name(&mh);

    // Sequential equivalent: one unconditional drive, the default floor
    // (the 12-record artifact is a single sub-threshold span).
    let (src, _c) = FsSource::new(origin.path());
    let seq_target = target_store();
    let (m_seq, area_seq, tstore_seq) = prewarm(&mh, &art, &src, &seq_target);
    let (fc_seq, _s) = fetching(tstore_seq, src, &art, &m_seq, &area_seq, 8);
    let chunks_seq = shared_chunks(fc_seq);
    prefetch_drive(&chunks_seq, PREFETCH_MIN_RUN_DEFAULT, None, &mut |_| {})
        .expect("sequential drive");
    let seq_store = MemStore::open(seq_target.path()).unwrap();

    // Concurrent arm: records 3, 6, 9 pre-placed; the drive's first span is
    // [0,3); fault fetches take [4,6), [7,9), [10,12).
    let (src, _c) = FsSource::new(origin.path());
    let target = target_store();
    let (m, area, mut tstore) = prewarm(&mh, &art, &src, &target);
    let header_len = area.base;
    preplace(&origin, &mut tstore, &[hs[3], hs[6], hs[9]]);
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let (started2, release2) = (Arc::clone(&started), Arc::clone(&release));
    let (src, attempts, ranges) = GateSource::new(origin.path(), move |_n, off, len| {
        if off == header_len && len == 3 * CHUNK_RECORD_LEN {
            started2.wait(); // the span's GET is now in flight
            release2.wait(); // hold it until every concurrent fill has landed
        }
    });
    let (fc, stats) = fetching(tstore, src, &art, &m, &area, 8);
    let chunks = shared_chunks(fc);

    let drive_chunks = Arc::clone(&chunks);
    let drive = std::thread::spawn(move || {
        prefetch_drive(&drive_chunks, 1, None, &mut |_| {}).expect("drive")
    });

    let (tx, rx) = std::sync::mpsc::channel();
    let mut faults = Vec::new();
    for i in [4usize, 7, 10] {
        let chunks = Arc::clone(&chunks);
        let tx = tx.clone();
        let h = hs[i];
        faults.push(std::thread::spawn(move || {
            tx.send((i, chunks.chunk(&h))).expect("send")
        }));
    }
    started.wait(); // the prefetch span is in flight before the faults fetch
    let mut filled = Vec::new();
    for _ in 0..3 {
        let (i, body) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("watchdog: a concurrent fill queued behind the prefetch GET");
        let body = body.expect("fault chunk");
        assert_eq!(body, chunk_body_id(i), "record {i} content");
        filled.push(i);
    }
    for f in faults {
        f.join().expect("fault join");
    }
    filled.sort_unstable();
    assert_eq!(filled, vec![4, 7, 10], "all three fills landed mid-span");
    release.wait(); // the span's GET finishes; the drive finds the rest warm
    let total = drive
        .join()
        .expect("drive join")
        .expect("a fetching resolver drives");
    assert_eq!(
        (total.spans, total.records_adopted),
        (1, 3),
        "the faults won every later span"
    );

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        4,
        "one span GET + three fault GETs"
    );
    let mut got = ranges.lock().unwrap().clone();
    got.sort_unstable();
    assert_eq!(
        got,
        vec![
            (header_len, 3 * CHUNK_RECORD_LEN),
            (header_len + 4 * CHUNK_RECORD_LEN, 2 * CHUNK_RECORD_LEN),
            (header_len + 7 * CHUNK_RECORD_LEN, 2 * CHUNK_RECORD_LEN),
            (header_len + 10 * CHUNK_RECORD_LEN, 2 * CHUNK_RECORD_LEN)
        ],
        "disjoint ranges fetched concurrently, no duplicates"
    );
    let (rec, byt, bat, ret) = stats.snapshot();
    assert_eq!((rec, bat, ret), (9, 4, 0));
    assert_eq!(byt, 9 * CHUNK_RECORD_LEN);

    let check = MemStore::open(target.path()).unwrap();
    assert_eq!(
        check.mem_len(),
        seq_store.mem_len(),
        "same committed content"
    );
    for (i, h) in hs.iter().enumerate() {
        assert_eq!(
            check.read_record(CHUNK_TAG, h).unwrap(),
            seq_store.read_record(CHUNK_TAG, h).unwrap(),
            "record {i} equals the sequential drive's"
        );
    }
}

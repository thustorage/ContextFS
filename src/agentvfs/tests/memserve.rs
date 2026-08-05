//! Phase 9b tests (design A): the uffd-served restore path — spec
//! docs/superpowers/specs/2026-08-01-agentvfs-phase9b-runtime-cow-design.md.
//! The uffd-backed tests are hermetic (no QEMU) but need /dev/userfaultfd
//! access; they print a skip line and pass when it's unavailable.

use std::io::{Read, Write};
use std::os::unix::io::RawFd;

use agentvfs::hash::{Hash, ZERO_HASH};
use agentvfs::memsnap::{
    encode_manifest, split_stream, zero_chunk_hash, BlockManifest, Manifest,
    MANIFEST_VERSION_BITMAP,
};
use agentvfs::memserve::{
    clawback, inject_register_uffd, load_manifest, parse_memfd_vmas, serve_loop, ChunkSource,
    FetchingChunks, LocalChunks, ServeFetchStats, shared_chunks,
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

    // wait for the helper's READY line (libtest prints a prelude first)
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
        if line.trim() == "READY" {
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
    export_artifact, fetch_prefix, RangeSource, CHUNK_RECORD_LEN, CHUNK_TAG,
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

/// Pre-warm a target store against `src`; returns (manifest, header_len).
fn prewarm(
    mh: &Hash,
    art: &str,
    src: &FsSource,
    target: &tempfile::TempDir,
) -> (Manifest, u64, MemStore) {
    let mut tstore = MemStore::open(target.path()).expect("target open");
    let (m, header_len, pre) = fetch_prefix(mh, art, src, &mut tstore).expect("pre-warm");
    assert_eq!(pre.records_fetched, 2, "mman + mtail over the source");
    (m, header_len, tstore)
}

fn fetching<S: RangeSource + Send + 'static>(
    tstore: MemStore,
    src: S,
    art: &str,
    m: &Manifest,
    header_len: u64,
    window: usize,
) -> (FetchingChunks<S>, Arc<ServeFetchStats>) {
    let stats = Arc::new(ServeFetchStats::default());
    let fc = FetchingChunks::new(
        tstore,
        src,
        art.to_string(),
        m,
        header_len,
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
    let (m, header_len, mut tstore) = prewarm(&mh, &art, &src, &target);
    assert_eq!(m.blocks[0].page_hashes, m0.blocks[0].page_hashes);
    let calls_prefix = calls.load(Ordering::Relaxed);
    assert_eq!(calls_prefix, 4, "prefix: hdr + mman + hdr + mtail");

    // fast path: a second pre-warm on the warm store is zero-network
    let (_, _, pre2) = fetch_prefix(&mh, &art, &src, &mut tstore).expect("fast path");
    assert_eq!(pre2.already_present, 2);
    assert_eq!(calls.load(Ordering::Relaxed), calls_prefix);

    let (ha, hb, hc) = chunk_hashes(&m);
    let (mut fc, stats) = fetching(tstore, src, &art, &m, header_len, 8);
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
    let (mut fc2, stats2) = fetching(tstore2, src2, &art, &m, header_len, 8);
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
    let (m, header_len, mut tstore) = prewarm(&mh, &art, &src, &target);
    let (ha, hb, hc) = chunk_hashes(&m);
    // BB lands in the target by direct record copy (a prior serve's
    // adoption); AA's coalescing run must break at it.
    let ostore = MemStore::open(origin.path()).unwrap();
    let bb_body = ostore.read_record(CHUNK_TAG, &hb).expect("origin BB");
    tstore.write_record(CHUNK_TAG, &bb_body).expect("warm BB");
    tstore.commit().expect("commit");
    let calls0 = calls.load(Ordering::Relaxed);

    let (mut fc, stats) = fetching(tstore, src, &art, &m, header_len, 8);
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
    let (m, header_len, tstore) = prewarm(&mh, &art, &src, &target);
    let (ha, _hb, _hc) = chunk_hashes(&m);

    let (csrc, _) = FsSource::new(origin.path());
    let csrc = CorruptSource {
        inner: csrc,
        from: header_len,
    };
    let (mut fc, _stats) = fetching(tstore, csrc, &art, &m, header_len, 8);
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
    let (m, header_len, tstore) = prewarm(&mh, &art, &src, &target);
    let (ha, _hb, _hc) = chunk_hashes(&m);

    let (fsrc, _) = FsSource::new(origin.path());
    let fsrc = FlakySource {
        inner: fsrc,
        fail_left: Cell::new(2),
    };
    let (mut fc, stats) = fetching(tstore, fsrc, &art, &m, header_len, 8);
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
    let (m, header_len, tstore) = prewarm(&mh, &art, &src, &target);
    let (ha, _hb, _hc) = chunk_hashes(&m);

    let (fsrc, _) = FsSource::new(origin.path());
    let fsrc = FlakySource {
        inner: fsrc,
        fail_left: Cell::new(u32::MAX),
    };
    let (mut fc, stats) = fetching(tstore, fsrc, &art, &m, header_len, 8);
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
    let (m, header_len, tstore) = prewarm(&mh, &art, &src, &target);

    let stats = Arc::new(ServeFetchStats::default());
    let fc = FetchingChunks::new(
        tstore,
        src,
        art,
        &m,
        header_len,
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
    let (m, header_len, tstore) = prewarm(&mh, &art, &src, &target);
    let calls_prefix = calls.load(Ordering::Relaxed);
    let (ha, hb, hc) = chunk_hashes(&m);
    let (fc, stats) = fetching(tstore, src, &art, &m, header_len, 8);
    let chunks = shared_chunks(fc);
    // The recording serve's touched-set: pc.ram slots 0 and 300.
    let mut bitmap = vec![0u8; 512usize.div_ceil(8)];
    bitmap[0] |= 1;
    bitmap[300 / 8] |= 1 << (300 % 8);
    let warmed = prefetch_hints(&chunks, &m.blocks[0], &bitmap, &mut |_| {}).expect("prefetch");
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

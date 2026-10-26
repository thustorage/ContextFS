//! Phase 9d serve-half tests: handshake parsing (the Firecracker bare
//! array and the nydusd handoff share the shape), manifest→serve slot
//! resolution, wrong-version rejection, fd-loss handling, and a hermetic
//! two-uffd end-to-end (two VMAs of one memfd, one uffd each — the exact
//! production shape of the unregistered-mapper fix). Spec:
//! docs/superpowers/specs/2026-08-02-agentvfs-phase9d-fc-memory-cas-design.md
//!
//! The uffd-backed tests need /dev/userfaultfd access; they print a skip
//! line and pass when it's unavailable (same convention as memserve.rs).

use std::os::unix::io::RawFd;
use std::os::unix::net::UnixStream;

use agentvfs::hash::{hash_to_hex, Hash, ZERO_HASH};
use agentvfs::memserve::{shared_chunks, ChunkSource, FetchingChunks, LocalChunks, ServeFetchStats, StoreMut};
use agentvfs::memsnap::{
    encode_manifest, encode_sparse_manifest, export_artifact, fetch_prefix, zero_chunk_hash,
    BlockManifest, Manifest, RangeSource, SparseBlock, SparseManifest, SparseRun,
    MANIFEST_VERSION_BITMAP, MANIFEST_VERSION_FC, PAGE_SIZE,
};
use agentvfs::memserve_fc::{
    bind_fc_listeners, fc_slot_hash, load_fc_manifest, parse_regions, recv_handshake,
    resolve_fault, resolve_fault_granule, send_handshake, serve_fc, serve_fc_full, serve_fc_serial,
    FaultFill, FcServeOpts, GranuleFill, RegionMapping, ROLE_BACKEND, ROLE_FIRECRACKER,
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

/// A store + FC manifest with four slots: [0xAA, zero, 0xBB, 0xCC].
fn fixture() -> (tempfile::TempDir, Hash, Manifest) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let ha = store.write_record(b"chunk", &chunk_body(0xAA)).expect("chunk A");
    let hb = store.write_record(b"chunk", &chunk_body(0xBB)).expect("chunk B");
    let hc = store.write_record(b"chunk", &chunk_body(0xCC)).expect("chunk C");
    let m = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: (4 * PAGE) as u64,
            page_hashes: vec![ha, zero_chunk_hash(), hb, hc],
        }],
        tail_hash: ZERO_HASH,
        branch: String::new(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&m).expect("encode");
    let mh = store.write_record(b"mman", &mbody).expect("mman");
    store.commit().expect("commit");
    (dir, mh, m)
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

// -- p116: both serve paths ------------------------------------------------------
//
// Every serve-invoking scenario below runs TWICE — against the threaded
// default (coordinator + per-stream uffd worker threads) and against
// serve_fc_serial (the p114-and-before single loop, kept bit-identical).
// The serial runs pin the exact per-fault behavior; the threaded runs
// prove the scenarios survive the workers. Assertions are untouched
// between the modes: each scenario drives its faults sequentially or on
// disjoint pages, so the threaded bound — best-effort only while fills
// are in flight — never diverges from the serial totals here. (The
// kernel-backed p116 tests at the bottom run the THREADED path only:
// each pins a property the workers introduce.)

/// Which serve loop a scenario runs against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServeMode {
    /// The p116 default: coordinator + per-stream worker threads.
    Threads,
    /// serve_fc_serial: the p114-and-before single-loop reference.
    Serial,
}

/// The path-based serve entry (serve_fc vs bind + serve_fc_serial),
/// dispatched per mode.
fn run_serve_fc(
    mode: ServeMode,
    m: &Manifest,
    front: &std::path::Path,
    back: &std::path::Path,
    chunks: agentvfs::memserve::SharedChunks,
    max_faults: Option<u64>,
) -> agentvfs::Result<agentvfs::memserve_fc::FcServeStats> {
    let mut log = |_: &str| {};
    match mode {
        ServeMode::Threads => serve_fc(m, front, back, chunks, max_faults, &mut log),
        ServeMode::Serial => {
            let (fl, bl) = bind_fc_listeners(front, back)?;
            serve_fc_serial(m, fl, bl, chunks, max_faults, &FcServeOpts::default(), &mut log)
        }
    }
}

/// serve_fc_full's shape (the Phase 11 opts), dispatched per mode.
fn run_serve_fc_full(
    mode: ServeMode,
    m: &Manifest,
    front: &std::path::Path,
    back: &std::path::Path,
    chunks: agentvfs::memserve::SharedChunks,
    max_faults: Option<u64>,
    opts: &FcServeOpts,
) -> agentvfs::Result<agentvfs::memserve_fc::FcServeStats> {
    let mut log = |_: &str| {};
    match mode {
        ServeMode::Threads => serve_fc_full(m, front, back, chunks, max_faults, opts, &mut log),
        ServeMode::Serial => {
            let (fl, bl) = bind_fc_listeners(front, back)?;
            serve_fc_serial(m, fl, bl, chunks, max_faults, opts, &mut log)
        }
    }
}

/// Create an uffd and MISSING-register [base, base+len): the exact ioctl
/// sequence the vendored nydusd's marked block runs (9b's /dev path).
fn register_uffd(base: u64, len: u64) -> RawFd {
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
    reg[16..24].copy_from_slice(&1u64.to_ne_bytes()); // MODE_MISSING
    let r = unsafe { libc::ioctl(uffd, 0xC020_AA00, reg.as_mut_ptr()) };
    assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());
    uffd
}

fn memfd_shared(npages: usize) -> (RawFd, *mut u8, *mut u8) {
    let fd = unsafe { libc::memfd_create(c"fc-guest-ram".as_ptr(), 0) };
    assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
    let r = unsafe { libc::ftruncate(fd, (npages * PAGE) as i64) };
    assert_eq!(r, 0);
    let map = |offset: i64| unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            npages * PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            offset,
        );
        assert_ne!(p, libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
        p as *mut u8
    };
    // Two VMAs of the same memfd: the Firecracker-side and the
    // backend-side mapping shapes.
    (fd, map(0), map(0))
}

fn rd(p: *const u8, off: usize) -> u8 {
    unsafe { std::ptr::read_volatile(p.add(off)) }
}

// -- handshake parsing ----------------------------------------------------------

#[test]
fn parse_regions_accepts_the_firecracker_shape() {
    // Byte-shape taken from Firecracker's send_uffd_handshake: a bare JSON
    // array of GuestRegionUffdMapping.
    let json = br#"[{"base_host_virt_addr":140286445121536,"size":536870912,"offset":0,"page_size":4096,"page_size_kib":4}]"#;
    let regions = parse_regions(json).expect("parse");
    assert_eq!(
        regions,
        vec![RegionMapping {
            base: 140286445121536,
            size: 536870912,
            offset: 0,
            granule: PAGE_SIZE,
        }]
    );

    // Multiple regions (a second descriptor at a cumulative offset), the
    // shape the nydusd mem-table handoff also uses.
    let json = br#"[{"base_host_virt_addr":4096,"size":8192,"offset":0,"page_size":4096,"page_size_kib":4},{"base_host_virt_addr":16384,"size":4096,"offset":8192,"page_size":4096,"page_size_kib":4}]"#;
    let regions = parse_regions(json).expect("parse");
    assert_eq!(
        regions,
        vec![
            RegionMapping { base: 4096, size: 8192, offset: 0, granule: PAGE_SIZE },
            RegionMapping { base: 16384, size: 4096, offset: 8192, granule: PAGE_SIZE },
        ]
    );
}

#[test]
fn parse_regions_rejects_bad_shapes() {
    // Not an array (the nydus HandshakeRequest object form: NOT what
    // Firecracker sends and not what this serve accepts).
    assert!(parse_regions(br#"{"regions":[]}"#).is_err());
    // Empty array: nothing to serve.
    assert!(parse_regions(b"[]").is_err());
    // Missing the memfd offset.
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":4096,"size":4096,"page_size":4096}]"#).is_err()
    );
    // Zero-length region.
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":4096,"size":0,"offset":0}]"#).is_err()
    );
    // Page-misaligned size / offset.
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":4096,"size":1000,"offset":0}]"#).is_err()
    );
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":4096,"size":4096,"offset":100}]"#).is_err()
    );
    // base+size overflow.
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":18446744073709547520,"size":8192,"offset":0}]"#)
            .is_err()
    );
    // Not JSON at all.
    assert!(parse_regions(b"garbage").is_err());
}

#[test]
fn parse_regions_plumbs_the_fill_granule() {
    // Firecracker huge_pages:"2M" (hugetlbfs guest RAM): the handshake's
    // page_size becomes the region's fill granule.
    let json = br#"[{"base_host_virt_addr":140286554324992,"size":4294967296,"offset":0,"page_size":2097152,"page_size_kib":2048}]"#;
    let regions = parse_regions(json).expect("parse");
    assert_eq!(regions[0].granule, 2 * 1024 * 1024);
    // page_size absent (the pre-hugetlbfs nydusd handoff) / zero: the 4 KiB
    // default.
    let json = br#"[{"base_host_virt_addr":4096,"size":8192,"offset":0}]"#;
    assert_eq!(parse_regions(json).expect("parse")[0].granule, PAGE_SIZE);
    let json = br#"[{"base_host_virt_addr":4096,"size":8192,"offset":0,"page_size":0,"page_size_kib":0}]"#;
    assert_eq!(parse_regions(json).expect("parse")[0].granule, PAGE_SIZE);
    // Junk granules are rejected loudly: not a page multiple, not a power
    // of two.
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":4096,"size":8192,"offset":0,"page_size":1000}]"#).is_err()
    );
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":4096,"size":12288,"offset":0,"page_size":12288}]"#).is_err()
    );
    // Whole-granule regions only: size / offset must be granule-aligned.
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":4096,"size":3145728,"offset":0,"page_size":2097152}]"#).is_err()
    );
    assert!(
        parse_regions(br#"[{"base_host_virt_addr":2097152,"size":2097152,"offset":4096,"page_size":2097152}]"#).is_err()
    );
    // The serializer round-trips the granule (regions_to_json is what the
    // vendored nydusd's handoff shape mirrors).
    let regions = vec![RegionMapping {
        base: 0x20_0000,
        size: 0x20_0000,
        offset: 0,
        granule: 0x20_0000,
    }];
    let json = agentvfs::memserve_fc::regions_to_json(&regions);
    assert_eq!(parse_regions(&json).expect("re-parse"), regions);
}

#[test]
fn resolve_fault_granule_maps_whole_granules() {
    // Two granules (1024 slots), all zero-hash — resolution never inspects
    // content, only slot existence.
    let m = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"ram0".to_vec(),
            used_length: 2 * 0x20_0000,
            page_hashes: vec![zero_chunk_hash(); 1024],
        }],
        tail_hash: ZERO_HASH,
        branch: String::new(),
        fs_root: ZERO_HASH,
    };
    let regions = vec![RegionMapping {
        base: 0x100_0000_0000,
        size: 2 * 0x20_0000,
        offset: 0,
        granule: 0x20_0000,
    }];
    // A fault anywhere in granule 0 resolves to granule 0 (slot 0).
    let f = resolve_fault_granule(&regions, &m, 0x100_0000_0000 + 0x1234).expect("resolve");
    assert_eq!(
        f,
        GranuleFill { addr: 0x100_0000_0000, slot: 0, pages: 512 }
    );
    // ... and granule 1 to its base at slot 512.
    let f = resolve_fault_granule(&regions, &m, 0x100_0020_0000 + 0x1000).expect("resolve");
    assert_eq!(
        f,
        GranuleFill { addr: 0x100_0020_0000, slot: 512, pages: 512 }
    );
    // The region's offset is honored: granule arithmetic happens in memfd
    // space and maps back to host-virt.
    let regions = vec![RegionMapping {
        base: 0x100_0000_0000,
        size: 2 * 0x20_0000,
        offset: 4 * 0x20_0000, // slots 2048..3071 — past this manifest
        granule: 0x20_0000,
    }];
    assert!(resolve_fault_granule(&regions, &m, 0x100_0000_0000).is_err());
    // Outside every region / past the manifest: fatal, never fabricated.
    let regions = vec![RegionMapping {
        base: 0x100_0000_0000,
        size: 2 * 0x20_0000,
        offset: 0,
        granule: 0x20_0000,
    }];
    assert!(resolve_fault_granule(&regions, &m, 0x100_0040_0000).is_err());
    assert!(resolve_fault_granule(&regions, &m, 0x200_0000_0000).is_err());
}

#[test]
fn handshake_round_trips_over_a_socket() {
    let (a, b) = UnixStream::pair().expect("pair");
    let regions = vec![
        RegionMapping { base: 0x1000, size: 0x2000, offset: 0, granule: PAGE_SIZE },
        RegionMapping { base: 0x4000, size: 0x1000, offset: 0x2000, granule: PAGE_SIZE },
    ];
    // Any fd rides SCM_RIGHTS; a pipe stands in for the uffd.
    let mut pipefd = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(pipefd.as_mut_ptr()) }, 0);
    send_handshake(&a, &regions, pipefd[0]).expect("send");
    let (got_regions, got_fd) = recv_handshake(&b).expect("recv");
    assert_eq!(got_regions, regions);
    assert!(got_fd >= 0);
    // The received fd is a live dup of the pipe's read end, and the recv
    // side pinned it non-blocking for the poll loop.
    let flags = unsafe { libc::fcntl(got_fd, libc::F_GETFL, 0) };
    assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
    unsafe {
        libc::close(got_fd);
        libc::close(pipefd[0]);
        libc::close(pipefd[1]);
    }
}

#[test]
fn recv_handshake_eof_before_handshake_is_graceful() {
    let (a, b) = UnixStream::pair().expect("pair");
    drop(a); // peer goes away without a byte
    let e = recv_handshake(&b).expect_err("must fail");
    match e {
        agentvfs::CasError::Io(io) => assert_eq!(io.kind(), std::io::ErrorKind::UnexpectedEof),
        other => panic!("want UnexpectedEof, got {other}"),
    }
}

// -- slot resolution -------------------------------------------------------------

#[test]
fn resolve_fault_maps_slots_zero_vs_copy() {
    let (_dir, _mh, m) = fixture();
    let (ha, hb, hc) = (
        m.blocks[0].page_hashes[0],
        m.blocks[0].page_hashes[2],
        m.blocks[0].page_hashes[3],
    );
    let regions = vec![
        RegionMapping { base: 0x1000_0000, size: 3 * PAGE as u64, offset: 0, granule: PAGE_SIZE },
        // A second region mapping memfd page 3 elsewhere in the address
        // space (the backend's own VMA shape).
        RegionMapping { base: 0x2000_0000, size: PAGE as u64, offset: 3 * PAGE as u64, granule: PAGE_SIZE },
    ];
    assert_eq!(
        resolve_fault(&regions, &m, 0x1000_0000).expect("slot 0"),
        FaultFill::Copy { addr: 0x1000_0000, chunk: ha }
    );
    // An in-page address resolves to its page.
    assert_eq!(
        resolve_fault(&regions, &m, 0x1000_0000 + PAGE as u64 + 123).expect("slot 1"),
        FaultFill::Zero { addr: 0x1000_0000 + PAGE as u64 }
    );
    assert_eq!(
        resolve_fault(&regions, &m, 0x1000_0000 + 2 * PAGE as u64).expect("slot 2"),
        FaultFill::Copy { addr: 0x1000_0000 + 2 * PAGE as u64, chunk: hb }
    );
    // The second region rides its memfd offset into slot 3.
    assert_eq!(
        resolve_fault(&regions, &m, 0x2000_0000).expect("slot 3"),
        FaultFill::Copy { addr: 0x2000_0000, chunk: hc }
    );
    // Outside every region: fatal.
    assert!(resolve_fault(&regions, &m, 0x3000_0000).is_err());
    // Inside a region but past the manifest's page space: fatal.
    let too_big = vec![RegionMapping { base: 0x1000_0000, size: 8 * PAGE as u64, offset: 0, granule: PAGE_SIZE }];
    assert!(resolve_fault(&too_big, &m, 0x1000_0000 + 4 * PAGE as u64).is_err());
}

#[test]
fn fc_slot_hash_walks_blocks_cumulatively() {
    let (_dir, _mh, m) = fixture();
    let (ha, hb, hc) = (
        m.blocks[0].page_hashes[0],
        m.blocks[0].page_hashes[2],
        m.blocks[0].page_hashes[3],
    );
    assert_eq!(fc_slot_hash(&m, 0), Some(&ha));
    assert_eq!(fc_slot_hash(&m, 1), Some(&zero_chunk_hash()));
    assert_eq!(fc_slot_hash(&m, 2), Some(&hb));
    assert_eq!(fc_slot_hash(&m, 3), Some(&hc));
    assert_eq!(fc_slot_hash(&m, 4), None);
    // Two blocks: the second block's slot 0 is linear slot 4.
    let mut two = m.clone();
    two.blocks.push(BlockManifest {
        name: b"fc-mem-2".to_vec(),
        used_length: PAGE as u64,
        page_hashes: vec![hb],
    });
    assert_eq!(fc_slot_hash(&two, 4), Some(&hb));
}

// -- manifest version ------------------------------------------------------------

#[test]
fn load_fc_manifest_rejects_the_qemu_form() {
    let (dir, _mh, m) = fixture();
    // A QEMU (bitmap-version) manifest in the same store (written and
    // committed on its own handle, then read through a fresh one — a
    // MemStore sees the log as of its open).
    let mh = {
        let mut store = MemStore::open(dir.path()).expect("open");
        let mut qemu = m.clone();
        qemu.version = MANIFEST_VERSION_BITMAP;
        // A decodable QEMU-form manifest (v3 stream header: "QEVM" + 3):
        // decode passes, load_fc_manifest's version check is what fires.
        qemu.prefix = vec![0x51, 0x45, 0x56, 0x4d, 0, 0, 0, 3];
        let body = encode_manifest(&qemu).expect("encode");
        let h = store.write_record(b"mman", &body).expect("write");
        store.commit().expect("commit");
        h
    };
    let store = MemStore::open(dir.path()).expect("reopen");
    let e = match load_fc_manifest(&store, &mh) {
        Ok(_) => panic!("qemu manifest must be rejected"),
        Err(e) => e,
    };
    assert!(e.to_string().contains("not a firecracker manifest"), "{e}");
    // The FC manifest loads.
    let loaded = load_fc_manifest(&store, &_mh).expect("fc manifest loads");
    assert_eq!(loaded.version, MANIFEST_VERSION_FC);
    assert_eq!(loaded.blocks[0].page_hashes.len(), 4);
}

// -- fd loss / stream lifecycle (no kernel uffd needed) ---------------------------

/// Drive a full serve_fc against fake peers (pipes stand in for uffds):
/// a pending conn that vanishes pre-handshake is ignored, a dead
/// firecracker stream does not end the backend stream, and the loop exits
/// once every established stream is dead.
fn dead_peer_scenario(mode: ServeMode) {
    let (dir, _mh, m) = fixture();
    let base = dir.path().join("serve");
    let front = base.with_extension("front");
    let back = base.with_extension("back");
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let serve = std::thread::spawn(move || {
        run_serve_fc(mode, &m, &front, &back, chunks, None).expect("serve")
    });
    // wait for the listeners
    let (front_path, back_path) = (
        dir.path().join("serve.front"),
        dir.path().join("serve.back"),
    );
    for _ in 0..100 {
        if front_path.exists() && back_path.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // A conn that vanishes before its handshake: ignored, serve survives.
    {
        let _ghost = UnixStream::connect(&front_path).expect("ghost connect");
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!serve.is_finished(), "ghost conn must not end the serve");

    // The real firecracker peer: handshake with a pipe fd standing in for
    // the uffd.
    let mut pipefd = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(pipefd.as_mut_ptr()) }, 0);
    let fc = UnixStream::connect(&front_path).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: 0x1000, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        pipefd[0],
    )
    .expect("fc handshake");

    // The backend peer arrives later (production ordering: SET_MEM_TABLE
    // lands after Firecracker's memory handshake).
    let mut pipefd2 = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(pipefd2.as_mut_ptr()) }, 0);
    let be = UnixStream::connect(&back_path).expect("backend connect");
    send_handshake(
        &be,
        &[RegionMapping { base: 0x8000, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        pipefd2[0],
    )
    .expect("backend handshake");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!serve.is_finished());

    // Firecracker dies: its stream ends, the serve keeps polling the
    // backend's.
    drop(fc);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!serve.is_finished(), "backend stream must survive");

    // Backend dies too: every established stream is dead, the serve exits.
    drop(be);
    let stats = serve.join().expect("join");
    assert_eq!(stats.streams.len(), 2);
    let fc_stats = stats.streams.iter().find(|s| s.role == ROLE_FIRECRACKER).expect("fc stats");
    let be_stats = stats.streams.iter().find(|s| s.role == ROLE_BACKEND).expect("be stats");
    assert_eq!(fc_stats.faults, 0);
    assert_eq!(be_stats.faults, 0);
    assert_eq!(stats.pages_served, 0);
    unsafe {
        libc::close(pipefd[0]);
        libc::close(pipefd[1]);
        libc::close(pipefd2[0]);
        libc::close(pipefd2[1]);
    }
}

#[test]
fn dead_peer_ends_only_its_stream_threads() {
    dead_peer_scenario(ServeMode::Threads);
}

#[test]
fn dead_peer_ends_only_its_stream_serial() {
    dead_peer_scenario(ServeMode::Serial);
}

// -- hermetic end-to-end: two uffds, one memfd -------------------------------------

/// The production shape, hermetically: two MAP_SHARED VMAs of one memfd
/// (the Firecracker-side and the backend-side mappings), each registered
/// with its OWN uffd, both fds handed to one serve_fc. Faults through
/// either uffd are served from the CAS store; a page populated by one
/// path is visible through the other without a second fault.
fn two_uffd_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (dir, _mh, m) = fixture();
    let npages = 4usize;
    let (memfd, map_fc, map_be) = memfd_shared(npages);
    let uffd_fc = register_uffd(map_fc as u64, (npages * PAGE) as u64);
    let uffd_be = register_uffd(map_be as u64, (npages * PAGE) as u64);

    let front_path = dir.path().join("serve.front");
    let back_path = dir.path().join("serve.back");
    let (fp, bp) = (front_path.clone(), back_path.clone());
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let serve = std::thread::spawn(move || {
        run_serve_fc(mode, &m, &fp, &bp, chunks, None).expect("serve")
    });
    for _ in 0..100 {
        if front_path.exists() && back_path.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let fc = UnixStream::connect(&front_path).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: map_fc as u64, size: (npages * PAGE) as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_fc,
    )
    .expect("fc handshake");
    let be = UnixStream::connect(&back_path).expect("backend connect");
    send_handshake(
        &be,
        &[RegionMapping { base: map_be as u64, size: (npages * PAGE) as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_be,
    )
    .expect("backend handshake");

    // Faults through the firecracker-side uffd: copy slot and zero slot.
    assert_eq!(rd(map_fc, 0), 0xAA, "slot 0 served from its chunk");
    assert_eq!(rd(map_fc, PAGE), 0, "slot 1 is the zero chunk");
    assert_eq!(&page(0xAA)[..], unsafe {
        std::slice::from_raw_parts(map_fc, PAGE)
    });

    // A fault through the backend-side uffd (its own VMA — the hazard
    // fix's whole point) is served identically.
    assert_eq!(rd(map_be, 2 * PAGE), 0xBB, "slot 2 served via the backend uffd");

    // Materialized exactly once: slot 0 was populated through the FC uffd;
    // the backend mapping sees it with no further fault.
    assert_eq!(rd(map_be, 0), 0xAA, "shared page cache, one materialization");

    // Backend-first WRITE of a missing page (the hazard arm): the uffd
    // fires before the write lands, the page gets its chunk content, and
    // the write then modifies it — never zero-instantiated.
    unsafe { std::ptr::write_volatile(map_be.add(3 * PAGE), 0x55) };
    assert_eq!(rd(map_fc, 3 * PAGE), 0x55, "the write landed");
    assert_eq!(
        rd(map_fc, 3 * PAGE + 1),
        0xCC,
        "the rest of the page kept its snapshot content (no zero-instantiation)"
    );

    // Both peers exit; the serve drains and reports.
    drop(fc);
    drop(be);
    let stats = serve.join().expect("join");
    let fc_stats = stats.streams.iter().find(|s| s.role == ROLE_FIRECRACKER).expect("fc");
    let be_stats = stats.streams.iter().find(|s| s.role == ROLE_BACKEND).expect("be");
    assert_eq!(fc_stats.faults, 2, "pages 0,1 via the fc uffd");
    assert_eq!(be_stats.faults, 2, "page 2 read + page 3 write via the backend uffd");
    assert_eq!(fc_stats.pages_served, 2);
    assert_eq!(be_stats.pages_served, 2);
    assert_eq!(stats.pages_served, 4);
    assert_eq!(stats.bytes_served, 4 * PAGE_SIZE);

    unsafe {
        libc::close(uffd_fc);
        libc::close(uffd_be);
        libc::munmap(map_fc as *mut libc::c_void, npages * PAGE);
        libc::munmap(map_be as *mut libc::c_void, npages * PAGE);
        libc::close(memfd);
    }
}

#[test]
fn two_uffd_serve_from_store_threads() {
    two_uffd_scenario(ServeMode::Threads);
}

#[test]
fn two_uffd_serve_from_store_serial() {
    two_uffd_scenario(ServeMode::Serial);
}

/// A v4 (sparse) Diff chain served for real: `load_fc_manifest` resolves
/// the chain into the dense form and the serve maps every page class
/// correctly — a PARENT-ONLY page (absent in the child: inherited chunk),
/// a CHILD-NEW page (the Diff's own non-zero run) and a CHILD-ZEROED page
/// (the zero override over the parent's non-zero chunk) all serve their
/// right bytes through a real uffd.
fn v4_chain_serve_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let child_mh = {
        let mut store = MemStore::open(dir.path()).expect("open");
        // Root full [0xAA, zero, 0xBB, 0xCC].
        let ha = store.write_record(b"chunk", &chunk_body(0xAA)).expect("chunk A");
        let hb = store.write_record(b"chunk", &chunk_body(0xBB)).expect("chunk B");
        let hc = store.write_record(b"chunk", &chunk_body(0xCC)).expect("chunk C");
        let root = Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![BlockManifest {
                name: b"fc-mem".to_vec(),
                used_length: (4 * PAGE) as u64,
                page_hashes: vec![ha, zero_chunk_hash(), hb, hc],
            }],
            tail_hash: ZERO_HASH,
            branch: String::new(),
            fs_root: ZERO_HASH,
        };
        let root_mh = store.write_record(b"mman", &encode_manifest(&root).expect("encode")).expect("mman");
        // Child v4: slot 0 zero-overridden (parent 0xAA), slot 1 novel 0xDD.
        let hd = store.write_record(b"chunk", &chunk_body(0xDD)).expect("chunk D");
        let sp = SparseManifest {
            depth: 1,
            parent: root_mh,
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: (4 * PAGE) as u64,
                nonzero_runs: vec![SparseRun { start: 1, len: 1 }],
                hashes: vec![hd],
                zero_runs: vec![SparseRun { start: 0, len: 1 }],
            },
            tail_hash: ZERO_HASH,
            branch: String::new(),
            fs_root: ZERO_HASH,
        };
        let child_mh = store
            .write_record(
                b"mman",
                &encode_sparse_manifest(&sp).expect("encode sparse"),
            )
            .expect("child mman");
        store.commit().expect("commit");
        child_mh
    };

    // The resolver turns the chain into the dense serve form.
    let store = MemStore::open(dir.path()).expect("reopen");
    let m = load_fc_manifest(&store, &child_mh).expect("resolve chain");
    assert_eq!(m.version, MANIFEST_VERSION_FC, "the resolved form is the dense v3 shape");
    // (the direct slot assertions)
    assert_eq!(m.blocks[0].page_hashes[0], zero_chunk_hash(), "child-zeroed slot");
    assert_eq!(m.blocks[0].page_hashes[1], {
        // the novel chunk's hash: 0xDD-filled page body
        agentvfs::hash::object_hash(b"chunk", &chunk_body(0xDD))
    }, "child-new slot");
    assert_ne!(m.blocks[0].page_hashes[2], zero_chunk_hash(), "parent-only slot stays copy-class");

    // Real uffd serve over the resolved manifest.
    let npages = 4usize;
    let (memfd, map_fc, _map_be) = memfd_shared(npages);
    let uffd_fc = register_uffd(map_fc as u64, (npages * PAGE) as u64);
    let front_path = dir.path().join("serve.front");
    let back_path = dir.path().join("serve.back");
    let (fp, bp) = (front_path.clone(), back_path.clone());
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let serve = std::thread::spawn(move || {
        run_serve_fc(mode, &m, &fp, &bp, chunks, Some(3)).expect("serve")
    });
    for _ in 0..100 {
        if front_path.exists() && back_path.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let fc = UnixStream::connect(&front_path).expect("connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: map_fc as u64, size: (npages * PAGE) as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_fc,
    )
    .expect("handshake");

    assert_eq!(rd(map_fc, 0), 0x00, "child-zeroed page serves zeros (the override)");
    assert_eq!(rd(map_fc, PAGE), 0xDD, "child-new page serves the Diff's chunk");
    assert_eq!(rd(map_fc, 2 * PAGE), 0xBB, "parent-only page inherits through the chain");
    let stats = serve.join().expect("serve exits after three faults");
    assert_eq!(stats.faults, 3);

    drop(fc);
    unsafe {
        libc::close(uffd_fc);
        libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
        libc::close(memfd);
    }
}

#[test]
fn v4_chain_serves_parent_only_new_and_zeroed_pages_threads() {
    v4_chain_serve_scenario(ServeMode::Threads);
}

#[test]
fn v4_chain_serves_parent_only_new_and_zeroed_pages_serial() {
    v4_chain_serve_scenario(ServeMode::Serial);
}

/// `--count` bounds the serve: it exits after that many faults even with
/// both peers alive. Both modes: one stream and one fault event — the
/// threaded bound's best-effort slack (in-flight fills past the bound)
/// has nothing to race with here, so the exact totals hold either way.
fn max_faults_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (dir, _mh, m) = fixture();
    let (memfd, map_fc, _map_be) = memfd_shared(4);
    let uffd_fc = register_uffd(map_fc as u64, 4 * PAGE as u64);

    let front_path = dir.path().join("serve.front");
    let back_path = dir.path().join("serve.back");
    let (fp, bp) = (front_path.clone(), back_path.clone());
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let serve = std::thread::spawn(move || {
        run_serve_fc(mode, &m, &fp, &bp, chunks, Some(1)).expect("serve")
    });
    for _ in 0..100 {
        if front_path.exists() && back_path.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let fc = UnixStream::connect(&front_path).expect("connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: map_fc as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_fc,
    )
    .expect("handshake");

    assert_eq!(rd(map_fc, 0), 0xAA);
    let stats = serve.join().expect("serve exits after one fault");
    assert_eq!(stats.faults, 1);
    assert_eq!(stats.bytes_served, PAGE_SIZE);

    drop(fc);
    unsafe {
        libc::close(uffd_fc);
        libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
        libc::close(memfd);
    }
}

#[test]
fn max_faults_bounds_the_serve_threads() {
    max_faults_scenario(ServeMode::Threads);
}

#[test]
fn max_faults_bounds_the_serve_serial() {
    max_faults_scenario(ServeMode::Serial);
}

// ---------------------------------------------------------------------------
// Phase 9e: fetch-on-miss in the FC serve loop (memsnap serve --firecracker
// --fetch). The serve resolves every non-zero chunk through the shared
// resolver, so a local miss on EITHER stream (guest or backend) fetches the
// coalesced missing run from the export artifact, verifies frame+checksum+
// re-hash, adopts it, and serves — content is never fabricated. Spec:
// docs/superpowers/specs/2026-08-02-agentvfs-phase9e-fc-cross-host-design.md
// ---------------------------------------------------------------------------

/// Origin store + FC manifest + exported artifact. Four slots:
/// [0xAA, zero, 0xBB, 0xCC]; the mtail record is real (export reads it).
fn fetch_fixture() -> (tempfile::TempDir, Hash, Manifest, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let ha = store.write_record(b"chunk", &chunk_body(0xAA)).expect("chunk A");
    let hb = store.write_record(b"chunk", &chunk_body(0xBB)).expect("chunk B");
    let hc = store.write_record(b"chunk", &chunk_body(0xCC)).expect("chunk C");
    let vmstate = b"fc vmstate bytes (the mtail payload)";
    let mut tbody = (vmstate.len() as u64).to_le_bytes().to_vec();
    tbody.extend_from_slice(vmstate);
    let tail_hash = store.write_record(b"mtail", &tbody).expect("mtail");
    let m = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: (4 * PAGE) as u64,
            page_hashes: vec![ha, zero_chunk_hash(), hb, hc],
        }],
        tail_hash,
        branch: String::new(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&m).expect("encode");
    let mh = store.write_record(b"mman", &mbody).expect("mman");
    store.commit().expect("commit");
    let art = format!("snap-{}", hash_to_hex(&mh));
    let store = MemStore::open(dir.path()).expect("reopen");
    let mut f = std::io::BufWriter::new(
        std::fs::File::create(dir.path().join(&art)).expect("create artifact"),
    );
    export_artifact(&store, &mh, &mut f).expect("export");
    (dir, mh, m, art)
}

fn fetch_target_store() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    dir
}

/// FS-backed RangeSource with call accounting (the 9.5/9.7 tests' shape).
struct FsSource {
    root: std::path::PathBuf,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl RangeSource for FsSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        Ok(std::fs::read(self.root.join(path))?)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let f = std::fs::File::open(self.root.join(path))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }
}

/// Wait for the serve's listeners to exist (the other tests' pattern).
fn wait_listeners(front: &std::path::Path, back: &std::path::Path) {
    for _ in 0..100 {
        if front.exists() && back.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("serve never bound its sockets");
}

/// Miss → ranged GET → verify → adopt → serve, through BOTH uffd streams:
/// the backend-side fault drives the fetch (one fetch path shared by both
/// streams), the firecracker-side fault then resolves locally, zero slots
/// never fetch, and a second pre-warm on the adopted store is zero-network.
/// The reads are sequential, so the fetch-call accounting is exact in both
/// serve modes.
fn fetch_on_miss_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (origin, mh, _m_fixture, art) = fetch_fixture();
    let target = fetch_target_store();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let src = FsSource {
        root: origin.path().to_path_buf(),
        calls: std::sync::Arc::clone(&calls),
    };
    // Pre-warm (the CLI's --fetch flow): manifest + tail through the source.
    let mut tstore = MemStore::open(target.path()).expect("target open");
    let (m, area, pre) = fetch_prefix(&mh, &art, &src, &mut tstore).expect("pre-warm");
    assert_eq!(m.version, MANIFEST_VERSION_FC);
    assert_eq!(pre.records_fetched, 2, "mman + mtail");
    let calls_prefix = calls.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(calls_prefix, 4, "prefix: hdr + mman + hdr + mtail");

    let stats = std::sync::Arc::new(ServeFetchStats::default());
    let fetching = FetchingChunks::new(
        tstore,
        src,
        art.clone(),
        &m,
        area,
        32,
        std::sync::Arc::clone(&stats),
        Box::new(|_| {}),
    );
    let chunks = shared_chunks(fetching);

    let front_path = target.path().join("serve.front");
    let back_path = target.path().join("serve.back");
    let (fp, bp) = (front_path.clone(), back_path.clone());
    let serve = std::thread::spawn(move || {
        run_serve_fc(mode, &m, &fp, &bp, chunks, None).expect("serve")
    });
    wait_listeners(&front_path, &back_path);

    let (memfd, map_fc, map_be) = memfd_shared(4);
    let uffd_fc = register_uffd(map_fc as u64, 4 * PAGE as u64);
    let uffd_be = register_uffd(map_be as u64, 4 * PAGE as u64);
    let fc = UnixStream::connect(&front_path).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: map_fc as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_fc,
    )
    .expect("fc handshake");
    let be = UnixStream::connect(&back_path).expect("backend connect");
    send_handshake(
        &be,
        &[RegionMapping { base: map_be as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_be,
    )
    .expect("backend handshake");

    // A BACKEND-side fault on slot 0 (locally missing): fetch the coalesced
    // run [AA, BB, CC] in one ranged GET, verify, adopt, serve.
    assert_eq!(rd(map_be, 0), 0xAA, "backend fault fetched and served");
    let (rec, byt, bat, ret) = stats.snapshot();
    assert_eq!((rec, bat, ret), (3, 1, 0), "one batch adopted all three chunks");
    assert_eq!(byt, 3 * agentvfs::memsnap::CHUNK_RECORD_LEN);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed) - calls_prefix,
        1,
        "one ranged GET for the run"
    );

    // Firecracker-side fault: the chunk is local after adoption (no GET).
    assert_eq!(rd(map_fc, 2 * PAGE), 0xBB, "adopted chunk serves locally");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed) - calls_prefix,
        1
    );
    // Zero slot through the backend uffd: ZEROPAGE, never a fetch.
    assert_eq!(rd(map_be, PAGE), 0, "zero slot");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed) - calls_prefix,
        1
    );

    drop(fc);
    drop(be);
    let served = serve.join().expect("join");
    assert_eq!(served.pages_served, 3);
    assert_eq!(served.bytes_served, 3 * PAGE_SIZE);
    assert!(served
        .streams
        .iter()
        .any(|s| s.role == ROLE_BACKEND && s.faults == 2));
    assert!(served
        .streams
        .iter()
        .any(|s| s.role == ROLE_FIRECRACKER && s.faults == 1));

    // The adoption claim: a second serve over the same store needs no
    // network at all (pre-warm all-present, chunks local).
    let mut tstore2 = MemStore::open(target.path()).expect("target reopen");
    let src2 = FsSource {
        root: origin.path().to_path_buf(),
        calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let (_m2, _h2, pre2) = fetch_prefix(&mh, &art, &src2, &mut tstore2).expect("warm pre-warm");
    assert_eq!(pre2.already_present, 2);
    assert_eq!(
        src2.calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the fast path's only GET is the 8-byte layout-version probe"
    );

    unsafe {
        libc::close(uffd_fc);
        libc::close(uffd_be);
        libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
        libc::munmap(map_be as *mut libc::c_void, 4 * PAGE);
        libc::close(memfd);
    }
}

#[test]
fn serve_fc_fetches_on_miss_and_adopts_threads() {
    fetch_on_miss_scenario(ServeMode::Threads);
}

#[test]
fn serve_fc_fetches_on_miss_and_adopts_serial() {
    fetch_on_miss_scenario(ServeMode::Serial);
}

/// Torn artifact: the prefix is intact (pre-warm succeeds) but a chunk
/// record's bytes are flipped — the first fetch's re-hash verification
/// fails, the serve dies LOUD (the whole serve_fc returns the error, the
/// exact production death), and nothing is adopted. The blocked fault then
/// resolves through the kernel's normal shmem path (zero fill) once the
/// registration is gone — never fabricated snapshot content.
fn torn_artifact_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (origin, mh, m_fixture, art) = fetch_fixture();
    // Flip one byte inside the first chunk record (past mman + mtail).
    let art_path = origin.path().join(&art);
    let mut bytes = std::fs::read(&art_path).expect("artifact");
    let mlen = 16 + u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let tlen = 16 + u32::from_le_bytes(bytes[mlen + 4..mlen + 8].try_into().unwrap()) as usize;
    let hdr_len = mlen + tlen;
    bytes[hdr_len + 20] ^= 0xFF;
    std::fs::write(&art_path, &bytes).expect("write torn artifact");

    let target = fetch_target_store();
    let src = FsSource {
        root: origin.path().to_path_buf(),
        calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let mut tstore = MemStore::open(target.path()).expect("target open");
    let (m, area, pre) = fetch_prefix(&mh, &art, &src, &mut tstore).expect("pre-warm");
    assert_eq!(pre.records_fetched, 2, "the intact prefix still pre-warms");

    let stats = std::sync::Arc::new(ServeFetchStats::default());
    let fetching = FetchingChunks::new(
        tstore,
        src,
        art.clone(),
        &m,
        area,
        32,
        std::sync::Arc::clone(&stats),
        Box::new(|_| {}),
    );
    let chunks = shared_chunks(fetching);

    let front_path = target.path().join("serve.front");
    let back_path = target.path().join("serve.back");
    let (fp, bp) = (front_path.clone(), back_path.clone());
    let serve = std::thread::spawn(move || run_serve_fc(mode, &m, &fp, &bp, chunks, None));
    wait_listeners(&front_path, &back_path);

    let (memfd, map_fc, _map_be) = memfd_shared(4);
    let uffd_fc = register_uffd(map_fc as u64, 4 * PAGE as u64);
    let fc = UnixStream::connect(&front_path).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: map_fc as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_fc,
    )
    .expect("fc handshake");

    // Fault slot 0 (locally missing): the fetch's verification must fail.
    let map_addr = map_fc as usize;
    let reader = std::thread::spawn(move || rd(map_addr as *const u8, 0));
    let outcome = serve.join().expect("serve thread");
    let e = outcome.expect_err("the serve must die on the torn batch");
    assert!(
        e.to_string().contains("checksum mismatch"),
        "loud verification failure (the record checksum catches the torn \
         byte before the re-hash layer), got: {e}"
    );
    assert_eq!(
        stats.snapshot(),
        (0, 0, 0, 0),
        "a rejected batch adopts and counts nothing"
    );
    // Nothing was adopted: the batch's commit never ran, so a reopen sees
    // an empty index (the pre-warm itself commits only per successful
    // batch — the uncommitted prefix died with the serve thread's store).
    let check = MemStore::open(target.path()).expect("target reopen");
    for h in &m_fixture.blocks[0].page_hashes {
        if *h != zero_chunk_hash() {
            assert!(!check.contains(h), "chunk {h} was never adopted");
        }
    }

    // Release the blocked fault: the serve closed its uffd copy (the
    // serial loop's Stream::drop, the threaded worker's OwnedUffd);
    // closing our reference ends the registration, and the pending
    // shmem fault resolves via the kernel's normal path (zero fill — the
    // 9d-documented unregistered behavior), NOT fabricated content.
    unsafe { libc::close(uffd_fc) };
    let got = reader.join().expect("reader unblocks");
    assert_eq!(got, 0, "kernel zero fill after the registration ended");

    drop(fc);
    unsafe {
        libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
        libc::close(memfd);
    }
}

#[test]
fn serve_fc_torn_artifact_dies_loud_and_adopts_nothing_threads() {
    torn_artifact_scenario(ServeMode::Threads);
}

#[test]
fn serve_fc_torn_artifact_dies_loud_and_adopts_nothing_serial() {
    torn_artifact_scenario(ServeMode::Serial);
}


// ---------------------------------------------------------------------------
// Phase 11: FC fault readahead (Design item 5) and the touched-set / thint
// prefetch (Design item 4) — spec docs/superpowers/specs/
// 2026-08-04-agentvfs-phase11-memsnap-latency-design.md
// ---------------------------------------------------------------------------

use agentvfs::memsnap::load_thint;
use agentvfs::memserve::{prefetch_hints, write_thint, TouchedSet};
use agentvfs::memserve_fc::fc_slot_run;

/// A 6-page FC fixture: slots [0xAA, 0xBB, zero, zero, 0xCC, 0xDD] —
/// contiguous non-zero runs for the readahead extents.
fn extent_fixture() -> (tempfile::TempDir, Hash, Manifest) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let ha = store.write_record(b"chunk", &chunk_body(0xAA)).expect("chunk A");
    let hb = store.write_record(b"chunk", &chunk_body(0xBB)).expect("chunk B");
    let hc = store.write_record(b"chunk", &chunk_body(0xCC)).expect("chunk C");
    let hd = store.write_record(b"chunk", &chunk_body(0xDD)).expect("chunk D");
    let m = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: (6 * PAGE) as u64,
            page_hashes: vec![ha, hb, zero_chunk_hash(), zero_chunk_hash(), hc, hd],
        }],
        tail_hash: ZERO_HASH,
        branch: String::new(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&m).expect("encode");
    let mh = store.write_record(b"mman", &mbody).expect("mman");
    store.commit().expect("commit");
    (dir, mh, m)
}

#[test]
fn fc_slot_run_bounds_and_breaks() {
    let (_dir, _mh, m) = extent_fixture();
    let region = RegionMapping {
        base: 0x1000_0000,
        size: 6 * PAGE as u64,
        offset: 0,
        granule: PAGE_SIZE,
        };
    // contiguous non-zero, broken by the zero slot at 2
    assert_eq!(fc_slot_run(&m, &region, 0, 32), 2);
    // the zero class coalesces, broken by the non-zero slot at 4
    assert_eq!(fc_slot_run(&m, &region, 2, 32), 2);
    // from 4: runs to the block end
    assert_eq!(fc_slot_run(&m, &region, 4, 32), 2);
    // the cap truncates; 0 = exactly the faulting page
    assert_eq!(fc_slot_run(&m, &region, 0, 1), 1);
    assert_eq!(fc_slot_run(&m, &region, 0, 0), 1);
    // the region end bounds the run
    let short = RegionMapping {
        base: 0x1000_0000,
        size: 5 * PAGE as u64,
        offset: 0,
        granule: PAGE_SIZE,
        };
    assert_eq!(fc_slot_run(&m, &short, 4, 32), 1);
    // Never cross a block boundary: [AA, BB, zero, zero, CC] + [DD] — the
    // run from linear slot 4 stops at block b0's end even though the linear
    // page space continues into b1.
    let mut contig = m.clone();
    contig.blocks = vec![
        BlockManifest {
            name: b"b0".to_vec(),
            used_length: 5 * PAGE as u64,
            page_hashes: m.blocks[0].page_hashes[..5].to_vec(),
        },
        BlockManifest {
            name: b"b1".to_vec(),
            used_length: PAGE as u64,
            page_hashes: m.blocks[0].page_hashes[5..].to_vec(),
        },
    ];
    assert_eq!(fc_slot_run(&contig, &region, 4, 32), 1, "the block end stops the run");
    // ...and within b1 the arithmetic still holds
    assert_eq!(fc_slot_run(&contig, &region, 5, 32), 1);
}

/// FC readahead: a fault fills its whole contiguous non-zero extent in ONE
/// UFFDIO_COPY, zero runs coalesce into ONE UFFDIO_ZEROPAGE, and every
/// COPY-served slot lands in the touched-set. The reads are sequential, so
/// the extent accounting is exact in both serve modes.
fn readahead_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (dir, _mh, m) = extent_fixture();
    let (memfd, map_fc, _map_be) = memfd_shared(6);
    let uffd_fc = register_uffd(map_fc as u64, 6 * PAGE as u64);

    let front_path = dir.path().join("serve.front");
    let back_path = dir.path().join("serve.back");
    let (fp, bp) = (front_path.clone(), back_path.clone());
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let touched = std::sync::Arc::new(std::sync::Mutex::new(TouchedSet::new(&m)));
    let t_srv = std::sync::Arc::clone(&touched);
    let m_srv = m.clone();
    let serve = std::thread::spawn(move || {
        run_serve_fc_full(
            mode,
            &m_srv,
            &fp,
            &bp,
            chunks,
            None,
            &FcServeOpts {
                readahead: 32,
                touched: Some(t_srv),
                prefault: None,
                ..Default::default()
            },
        )
        .expect("serve")
    });
    wait_listeners(&front_path, &back_path);
    let fc = UnixStream::connect(&front_path).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping {
            base: map_fc as u64,
            size: 6 * PAGE as u64,
            offset: 0,
            granule: PAGE_SIZE,
        }],
        uffd_fc,
    )
    .expect("fc handshake");

    assert_eq!(rd(map_fc, 0), 0xAA, "fault at slot 0");
    assert_eq!(rd(map_fc, PAGE), 0xBB, "slot 1 filled by the same extent — no fault");
    assert_eq!(rd(map_fc, 2 * PAGE), 0, "the zero run from slot 2");
    assert_eq!(rd(map_fc, 3 * PAGE), 0, "slot 3 zero-filled by the same ZEROPAGE");
    assert_eq!(rd(map_fc, 4 * PAGE), 0xCC, "the extent [4,5]");
    assert_eq!(rd(map_fc, 5 * PAGE), 0xDD, "slot 5 via the same extent");

    drop(fc);
    let stats = serve.join().expect("join");
    let fc_stats = stats
        .streams
        .iter()
        .find(|s| s.role == ROLE_FIRECRACKER)
        .expect("fc stats");
    assert_eq!(fc_stats.faults, 3, "slots 1, 3, 5 never faulted");
    assert_eq!(fc_stats.pages_served, 6);
    assert_eq!(fc_stats.extents_served, 3, "two copy extents + one zero run");
    assert_eq!(stats.bytes_served, 6 * PAGE_SIZE);
    {
        let t = touched.lock().unwrap();
        for s in [0usize, 1, 4, 5] {
            assert!(t.is_set(0, s), "slot {s} was COPY-served");
        }
        for s in [2usize, 3] {
            assert!(!t.is_set(0, s), "zero slots are never recorded");
        }
        assert_eq!(t.count(), 4);
    }

    unsafe {
        libc::close(uffd_fc);
        libc::munmap(map_fc as *mut libc::c_void, 6 * PAGE);
        libc::munmap(_map_be as *mut libc::c_void, 6 * PAGE);
        libc::close(memfd);
    }
}

#[test]
fn serve_fc_readahead_coalesces_extents_and_zero_runs_threads() {
    readahead_scenario(ServeMode::Threads);
}

#[test]
fn serve_fc_readahead_coalesces_extents_and_zero_runs_serial() {
    readahead_scenario(ServeMode::Serial);
}

/// The thint record on `--count` termination: the serve returns after the
/// bounded faults with both peers alive, and the CLI-equivalent write
/// (write_thint) produces a loadable record with the exact served bits.
/// Both modes: one stream, sequential fault events — the threaded bound's
/// best-effort slack has nothing to race with, and the touched bits land
/// at resolution before each fill (workers mark the shared set the same
/// way the serial loop does).
fn thint_count_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // fixture: slots [0xAA, zero, 0xBB, 0xCC]
    let (dir, mh, m) = fixture();
    let (memfd, map_fc, _map_be) = memfd_shared(4);
    let uffd_fc = register_uffd(map_fc as u64, 4 * PAGE as u64);

    let front_path = dir.path().join("serve.front");
    let back_path = dir.path().join("serve.back");
    let (fp, bp) = (front_path.clone(), back_path.clone());
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let chunks_cli = std::sync::Arc::clone(&chunks);
    let touched = std::sync::Arc::new(std::sync::Mutex::new(TouchedSet::new(&m)));
    let t_srv = std::sync::Arc::clone(&touched);
    let m_srv = m.clone();
    let serve = std::thread::spawn(move || {
        run_serve_fc_full(
            mode,
            &m_srv,
            &fp,
            &bp,
            chunks,
            Some(2),
            &FcServeOpts {
                readahead: 32,
                touched: Some(t_srv),
                prefault: None,
                ..Default::default()
            },
        )
        .expect("serve")
    });
    wait_listeners(&front_path, &back_path);
    let fc = UnixStream::connect(&front_path).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping {
            base: map_fc as u64,
            size: 4 * PAGE as u64,
            offset: 0,
            granule: PAGE_SIZE,
        }],
        uffd_fc,
    )
    .expect("fc handshake");

    assert_eq!(rd(map_fc, 0), 0xAA); // extent [0] — slot 1 is zero
    assert_eq!(rd(map_fc, 2 * PAGE), 0xBB); // extent [2,3]
    // The serve exits after the bounded two faults, peer still alive.
    let stats = serve.join().expect("serve exits after two faults");
    assert_eq!(stats.faults, 2);
    assert_eq!(stats.pages_served, 3, "slot 3 rode the extent");
    assert_eq!(stats.extents_served, 2);

    // The exit-path record, exactly what the CLI writes as TOUCHED.
    let th = {
        let t = touched.lock().unwrap();
        write_thint(&chunks_cli, &m, &mh, &t).expect("write thint")
    };
    let check = MemStore::open(dir.path()).expect("reopen");
    let loaded = load_thint(&check, &th, &mh, &m).expect("load");
    assert_eq!(loaded.manifest, mh);
    assert_eq!(loaded.blocks.len(), 1);
    assert_eq!(loaded.blocks[0].name, b"fc-mem");
    assert_eq!(loaded.blocks[0].bitmap, vec![0b0000_1101u8]); // slots 0, 2, 3

    drop(fc);
    unsafe {
        libc::close(uffd_fc);
        libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
        libc::munmap(_map_be as *mut libc::c_void, 4 * PAGE);
        libc::close(memfd);
    }
}

#[test]
fn serve_fc_thint_record_on_count_termination_threads() {
    thint_count_scenario(ServeMode::Threads);
}

#[test]
fn serve_fc_thint_record_on_count_termination_serial() {
    thint_count_scenario(ServeMode::Serial);
}

/// FC prefetch under fetch: a hints walk over a FetchingChunks-backed store
/// warms it in bulk — the first miss rides the existing coalesced window
/// fetch, the second hinted slot resolves locally.
#[test]
fn prefetch_hints_warms_the_fc_store_under_fetch() {
    let (origin, mh, _m, art) = fetch_fixture();
    let target = fetch_target_store();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let src = FsSource {
        root: origin.path().to_path_buf(),
        calls: std::sync::Arc::clone(&calls),
    };
    let mut tstore = MemStore::open(target.path()).expect("target open");
    let (m, area, pre) = fetch_prefix(&mh, &art, &src, &mut tstore).expect("pre-warm");
    assert_eq!(pre.records_fetched, 2, "mman + mtail");
    let calls_prefix = calls.load(std::sync::atomic::Ordering::Relaxed);

    let stats = std::sync::Arc::new(ServeFetchStats::default());
    let fetching = FetchingChunks::new(
        tstore,
        src,
        art.clone(),
        &m,
        area,
        32,
        std::sync::Arc::clone(&stats),
        Box::new(|_| {}),
    );
    let chunks = shared_chunks(fetching);
    // The recording serve's touched-set: slots 0 and 2 of the single block.
    let bitmap = vec![0b0000_0101u8];
    let warmed = prefetch_hints(&chunks, &m.blocks[0], &bitmap, 1, &mut |_| {}).expect("prefetch");
    assert_eq!(warmed, 2);
    // One coalesced GET adopted the whole artifact-order run [AA, BB, CC].
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed) - calls_prefix,
        1
    );
    let (rec, _, bat, _) = stats.snapshot();
    assert_eq!((rec, bat), (3, 1));
    let check = MemStore::open(target.path()).expect("reopen");
    for h in &m.blocks[0].page_hashes {
        if *h != zero_chunk_hash() {
            assert!(check.contains(h), "the hinted fetch adopted {h}");
        }
    }
}

// ---------------------------------------------------------------------------
// Phase 12 Track C (Design 9): the deferred-manifest FC pool slot —
// --assign-sock in place of --manifest. The FcAssign codec, the slot-shape
// rejections, the loud failure path (bad assign → {"ok":false} + nonzero
// exit), the handshake-before-assign ordering, and an end-to-end deferred
// slot serve whose stdout is identical to the eager arm's on an identical
// store. Spec:
// docs/superpowers/specs/2026-08-04-agentvfs-phase12-fork-window-design.md
// ---------------------------------------------------------------------------

use agentvfs::memserve::read_ctl_line;
use agentvfs::memserve_fc::{accept_pending, FcAssign};
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

#[test]
fn fc_assign_codec_round_trips_the_full_and_minimal_shapes() {
    let full = FcAssign::parse(
        r#"{"manifest":"deadbeef","hints":"cafe","hints_file":"/t.wire","prefault":true}"#,
    )
    .expect("full assign");
    assert_eq!(full.manifest, "deadbeef");
    assert_eq!(full.hints.as_deref(), Some("cafe"));
    assert_eq!(full.hints_file.as_deref(), Some(std::path::Path::new("/t.wire")));
    assert!(full.prefault);

    // The optionals default out when absent or explicit null (the gate's
    // minimal assign); unknown fields are ignored (the QEMU pool assign's
    // leniency — a newer manager's fields must not break an older slot).
    let min = FcAssign::parse(
        r#"{"manifest":"deadbeef","hints":null,"hints_file":null,"prefault":false,"future":1}"#,
    )
    .expect("minimal assign");
    assert!(min.hints.is_none() && min.hints_file.is_none());
    assert!(!min.prefault);
}

#[test]
fn fc_assign_rejects_malformed_lines() {
    assert!(FcAssign::parse("not json").is_err());
    // The required field missing.
    assert!(FcAssign::parse(r#"{"hints":"cafe"}"#).is_err());
    // Wrong field types.
    assert!(FcAssign::parse(r#"{"manifest":42}"#).is_err());
    assert!(FcAssign::parse(r#"{"manifest":"deadbeef","prefault":"yes"}"#).is_err());
}

#[test]
fn accept_pending_sees_a_queued_connection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("l.sock");
    let listener = UnixListener::bind(&sock).expect("bind");
    assert!(!accept_pending(&listener), "nothing connected yet");
    let _conn = UnixStream::connect(&sock).expect("connect");
    // connect(2) completing means the connection sits in the backlog.
    for _ in 0..100 {
        if accept_pending(&listener) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the queued connection never became visible");
}

/// Spawn-wait for a slot's socket path, with a crash check on the process
/// that should create it (tests/memserve.rs's wait_for_path pattern).
fn wait_slot_path(p: &std::path::Path, child: &mut std::process::Child) {
    for _ in 0..200 {
        if p.exists() {
            return;
        }
        if let Some(st) = child.try_wait().expect("try_wait") {
            panic!("slot exited ({st}) before {} appeared", p.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{} never appeared (10 s)", p.display());
}

/// Connect to the assign socket. The completed connect is the slot-ready
/// signal AND the one-shot assign channel — retry until the listener is up.
fn connect_assign(sock: &std::path::Path) -> UnixStream {
    for _ in 0..200 {
        match UnixStream::connect(sock) {
            Ok(c) => {
                c.set_read_timeout(Some(std::time::Duration::from_secs(30)))
                    .expect("read timeout");
                return c;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    panic!("never connected to {}", sock.display());
}

/// One assign line out, one reply line back.
fn assign_round_trip(conn: &mut UnixStream, assign: &serde_json::Value) -> serde_json::Value {
    conn.write_all(assign.to_string().as_bytes()).expect("send assign");
    conn.write_all(b"\n").expect("newline");
    conn.flush().expect("flush");
    let reply = read_ctl_line(conn).expect("reply line");
    serde_json::from_str(&reply).expect("reply json")
}

/// Drive the 9d two-uffd shape against a running serve subprocess: one
/// memfd, two VMAs with their own uffds, handshakes on both sockets, then
/// the fault pattern (CLI-default readahead 32): slot 0 copy extent [0]
/// via the firecracker uffd, slot 1 zero extent [1] via the same, slot 2
/// copy extent [2,3] via the backend uffd — so slot 3 never faults.
/// `wait` (the caller's wait_with_output) runs after the peers drop and
/// BEFORE the uffds/mappings are released — the in-process tests' cleanup
/// discipline (the serve side's uffd copy is closed by then: Stream::drop
/// in the serial loop, the worker's OwnedUffd — or plain process exit —
/// in the threaded one).
fn drive_two_uffd(
    front: &std::path::Path,
    back: &std::path::Path,
    wait: impl FnOnce() -> std::process::Output,
) -> std::process::Output {
    let (memfd, map_fc, map_be) = memfd_shared(4);
    let uffd_fc = register_uffd(map_fc as u64, 4 * PAGE as u64);
    let uffd_be = register_uffd(map_be as u64, 4 * PAGE as u64);
    let fc = UnixStream::connect(front).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: map_fc as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_fc,
    )
    .expect("fc handshake");
    let be = UnixStream::connect(back).expect("backend connect");
    send_handshake(
        &be,
        &[RegionMapping { base: map_be as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_be,
    )
    .expect("backend handshake");

    assert_eq!(rd(map_fc, 0), 0xAA, "slot 0 served from its chunk");
    assert_eq!(rd(map_fc, PAGE), 0, "slot 1 is the zero chunk");
    assert_eq!(rd(map_be, 2 * PAGE), 0xBB, "slot 2 served via the backend uffd");
    assert_eq!(rd(map_be, 0), 0xAA, "shared page cache, one materialization");
    assert_eq!(rd(map_fc, 3 * PAGE), 0xCC, "slot 3 rode slot 2's extent — no fault");

    drop(fc);
    drop(be);
    let out = wait();
    unsafe {
        libc::close(uffd_fc);
        libc::close(uffd_be);
        libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
        libc::munmap(map_be as *mut libc::c_void, 4 * PAGE);
        libc::close(memfd);
    }
    out
}

/// Slot-shape misuse is loud at spawn, before any socket exists:
/// --manifest and --assign-sock are mutually exclusive,
/// --hints/--hints-file/--prefault are assign fields in the deferred mode,
/// and one of the two modes is required.
#[test]
fn deferred_slot_rejects_mixed_cli_shapes() {
    let bin = env!("CARGO_BIN_EXE_memsnap");
    let (dir, mh, _m) = fixture();
    let mhex = hash_to_hex(&mh);
    let sk = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let (a, st, s, b) = (
        sk(&dir.path().join("a.sock")),
        sk(dir.path()),
        sk(&dir.path().join("s.sock")),
        sk(&dir.path().join("b.sock")),
    );
    let run = |extra: &[&str]| {
        let mut args: Vec<String> = vec!["serve".into(), "--firecracker".into()];
        args.extend(extra.iter().map(|s| s.to_string()));
        Command::new(bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run")
    };
    // Both modes at once.
    let out = run(&[
        "--assign-sock", &a, "--manifest", &mhex, "--store", &st, "--sock", &s, "--backend-sock", &b,
    ]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("mutually exclusive"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // An assign field smuggled in as a CLI flag.
    let out = run(&[
        "--assign-sock", &a, "--store", &st, "--sock", &s, "--backend-sock", &b, "--prefault",
    ]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("assign-message field"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Neither mode.
    let out = run(&["--store", &st, "--sock", &s, "--backend-sock", &b]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("missing --manifest"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A loud assign failure: {"ok":false,"error":...} on the assign channel
/// and a nonzero slot exit — the QEMU pool's bad-assign shape, minus the
/// child (the FC slot spawns nothing).
#[test]
fn deferred_slot_bad_assign_replies_error_and_exits_nonzero() {
    let bin = env!("CARGO_BIN_EXE_memsnap");
    let (dir, mh, _m) = fixture();
    let mhex = hash_to_hex(&mh);
    let absent = "ab".repeat(32); // well-formed hex, not in the store
    let cases: Vec<serde_json::Value> = vec![
        // Not an assign object at all.
        serde_json::json!("garbage"),
        // Bad manifest hex.
        serde_json::json!({"manifest":"zz"}),
        // Valid hex, manifest not in the store.
        serde_json::json!({"manifest":absent}),
        // prefault without hints.
        serde_json::json!({"manifest":mhex,"prefault":true}),
        // A hints record the store doesn't hold (its read fails).
        serde_json::json!({"manifest":mhex,"hints":absent}),
    ];
    for (i, assign) in cases.iter().enumerate() {
        let cdir = dir.path().join(format!("case{i}"));
        std::fs::create_dir(&cdir).expect("case dir");
        let mut slot = Command::new(bin)
            .args(["serve", "--firecracker"])
            .arg("--assign-sock")
            .arg(cdir.join("assign.sock"))
            .arg("--store")
            .arg(dir.path())
            .arg("--sock")
            .arg(cdir.join("serve.sock"))
            .arg("--backend-sock")
            .arg(cdir.join("backend.sock"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn slot");
        wait_slot_path(&cdir.join("assign.sock"), &mut slot);
        let mut conn = connect_assign(&cdir.join("assign.sock"));
        let reply = assign_round_trip(&mut conn, assign);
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
    }
}

/// A slot Command pinned to the scenario's serve path: the env knob is
/// what the bin's dispatch reads (AGENTVFS_FC_SERVE_THREADS=0 →
/// serve_fc_serial). Threads pins the default explicitly, so an ambient
/// value in the test host's environment can't silently flip a run.
fn slot_command(mode: ServeMode) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_memsnap"));
    c.env(
        "AGENTVFS_FC_SERVE_THREADS",
        match mode {
            ServeMode::Threads => "1",
            ServeMode::Serial => "0",
        },
    );
    c
}

/// End-to-end deferred slot: bind → one assign line → {"ok":true} → the 9d
/// two-uffd flow → SERVED/TOUCHED at exit, identical to the eager
/// --manifest arm's output on an identical store. Both serve modes: the
/// two slots of a run pin the same mode so the stdout-parity assertion
/// compares like against like.
fn deferred_slot_eager_parity_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    // Two identical fixture stores: content addressing makes every record
    // hash (manifest, chunks, the exit thint) equal across the two runs.
    let (dir_def, mh, _m) = fixture();
    let (dir_eager, mh_eager, _m2) = fixture();
    assert_eq!(mh, mh_eager, "identical fixtures → identical manifest hashes");
    let mhex = hash_to_hex(&mh);

    // The deferred slot: no --manifest; the assign carries it.
    let def = dir_def.path();
    let mut slot = slot_command(mode)
        .args(["serve", "--firecracker"])
        .arg("--assign-sock")
        .arg(def.join("assign.sock"))
        .arg("--store")
        .arg(def)
        .arg("--sock")
        .arg(def.join("serve.sock"))
        .arg("--backend-sock")
        .arg(def.join("backend.sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn deferred slot");
    wait_slot_path(&def.join("assign.sock"), &mut slot);
    let mut conn = connect_assign(&def.join("assign.sock"));
    let reply = assign_round_trip(&mut conn, &serde_json::json!({"manifest": mhex}));
    assert_eq!(reply["ok"], serde_json::json!(true), "assign rejected: {reply}");
    let def_out = drive_two_uffd(&def.join("serve.sock"), &def.join("backend.sock"), || {
        slot.wait_with_output().expect("slot wait")
    });
    assert!(
        def_out.status.success(),
        "deferred slot: {}",
        String::from_utf8_lossy(&def_out.stderr)
    );

    // The eager arm on its own identical store.
    let eag = dir_eager.path();
    let mut eager = slot_command(mode)
        .args(["serve", "--firecracker"])
        .arg("--manifest")
        .arg(&mhex)
        .arg("--store")
        .arg(eag)
        .arg("--sock")
        .arg(eag.join("serve.sock"))
        .arg("--backend-sock")
        .arg(eag.join("backend.sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn eager serve");
    wait_slot_path(&eag.join("serve.sock"), &mut eager);
    let eager_out = drive_two_uffd(&eag.join("serve.sock"), &eag.join("backend.sock"), || {
        eager.wait_with_output().expect("eager wait")
    });
    assert!(
        eager_out.status.success(),
        "eager serve: {}",
        String::from_utf8_lossy(&eager_out.stderr)
    );

    // Identical output, including the thint hash (the SERVED_PEER line
    // order can ride drop timing — compare sorted).
    let sorted = |o: &std::process::Output| {
        let mut lines: Vec<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.to_string())
            .collect();
        lines.sort();
        lines
    };
    let (d, e) = (sorted(&def_out), sorted(&eager_out));
    assert_eq!(d, e, "deferred vs eager stdout");
    for want in [
        "SERVED faults=3 pages=4 bytes=16384 extents=3",
        "SERVED_PEER role=firecracker faults=2 pages=2 bytes=8192 extents=2",
        "SERVED_PEER role=backend faults=1 pages=2 bytes=8192 extents=1",
    ] {
        assert!(d.iter().any(|l| l == want), "missing '{want}': {d:?}");
    }
    assert!(d.iter().any(|l| l.starts_with("TOUCHED ")), "{d:?}");
}

#[test]
fn deferred_slot_serves_like_the_eager_arm_threads() {
    deferred_slot_eager_parity_scenario(ServeMode::Threads);
}

#[test]
fn deferred_slot_serves_like_the_eager_arm_serial() {
    deferred_slot_eager_parity_scenario(ServeMode::Serial);
}

/// The 9d ordering constraint (the manifest must precede the consumer's
/// PUT /snapshot/load) is enforced by construction: a handshake that beats
/// the assign parks in the kernel backlog, is logged, and is processed
/// after the manifest resolves — its faults then resolve normally.
fn deferred_slot_pre_assign_handshake_scenario(mode: ServeMode) {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (dir, mh, _m) = fixture();
    let mhex = hash_to_hex(&mh);
    let d = dir.path();
    let mut slot = slot_command(mode)
        .args(["serve", "--firecracker"])
        .arg("--assign-sock")
        .arg(d.join("assign.sock"))
        .arg("--store")
        .arg(d)
        .arg("--sock")
        .arg(d.join("serve.sock"))
        .arg("--backend-sock")
        .arg(d.join("backend.sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn deferred slot");
    wait_slot_path(&d.join("assign.sock"), &mut slot);

    // The consumer's load lands BEFORE the checkout's assign: connect and
    // handshake the firecracker stream now — it must NOT be processed (or
    // killed) before the manifest exists.
    let (memfd, map_fc, map_be) = memfd_shared(4);
    let uffd_fc = register_uffd(map_fc as u64, 4 * PAGE as u64);
    let fc = UnixStream::connect(d.join("serve.sock")).expect("fc connect");
    send_handshake(
        &fc,
        &[RegionMapping { base: map_fc as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_fc,
    )
    .expect("fc handshake");

    // Checkout: one assign line; the ok implies the serve is armed.
    let mut conn = connect_assign(&d.join("assign.sock"));
    let reply = assign_round_trip(&mut conn, &serde_json::json!({"manifest": mhex}));
    assert_eq!(reply["ok"], serde_json::json!(true), "assign rejected: {reply}");

    // The queued handshake was processed after resolution: faults through
    // it resolve (the read would block forever otherwise).
    assert_eq!(rd(map_fc, 0), 0xAA, "the pre-assign handshake now serves faults");
    // The backend handshake lands after the assign (production ordering).
    let uffd_be = register_uffd(map_be as u64, 4 * PAGE as u64);
    let be = UnixStream::connect(d.join("backend.sock")).expect("backend connect");
    send_handshake(
        &be,
        &[RegionMapping { base: map_be as u64, size: 4 * PAGE as u64, offset: 0, granule: PAGE_SIZE }],
        uffd_be,
    )
    .expect("backend handshake");
    assert_eq!(rd(map_be, 2 * PAGE), 0xBB);

    drop(fc);
    drop(be);
    let out = slot.wait_with_output().expect("slot wait");
    unsafe {
        libc::close(uffd_fc);
        libc::close(uffd_be);
        libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
        libc::munmap(map_be as *mut libc::c_void, 4 * PAGE);
        libc::close(memfd);
    }
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("SERVED faults=2 pages=3 bytes=12288 extents=2"),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("firecracker handshake arrived before the assign"),
        "the misordering must be logged: {stderr}"
    );
}

#[test]
fn deferred_slot_serves_a_handshake_that_beat_the_assign_threads() {
    deferred_slot_pre_assign_handshake_scenario(ServeMode::Threads);
}

#[test]
fn deferred_slot_serves_a_handshake_that_beat_the_assign_serial() {
    deferred_slot_pre_assign_handshake_scenario(ServeMode::Serial);
}

// ---------------------------------------------------------------------------
// p116: the threaded topology's own kernel-backed tests. THREADED-path
// only — each pins a property the per-stream worker threads introduce
// (parallel fill progress, no cross-stream starvation, the Gate 12 EEXIST
// cross-wake between two workers); the dual-mode scenarios above already
// cover the shared fault semantics on both paths. Same skip convention as
// the rest of the file: pass with a note when /dev/userfaultfd is
// unavailable.
// ---------------------------------------------------------------------------

/// A store + FC manifest with `n` slots: the first `a` slots are chunk
/// content `fa`, the rest `fb` (two records total — the manifest
/// references content, the store dedups the repeated hashes).
fn two_class_fixture(n: usize, a: usize, fa: u8, fb: u8) -> (tempfile::TempDir, Manifest) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    let mut store = MemStore::open(dir.path()).expect("open");
    let ha = store.write_record(b"chunk", &chunk_body(fa)).expect("chunk a");
    let hb = store.write_record(b"chunk", &chunk_body(fb)).expect("chunk b");
    let mut page_hashes = vec![ha; a];
    page_hashes.resize(n, hb);
    store.commit().expect("commit");
    let m = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: (n * PAGE) as u64,
            page_hashes,
        }],
        tail_hash: ZERO_HASH,
        branch: String::new(),
        fs_root: ZERO_HASH,
    };
    (dir, m)
}

/// The p116 tests' serve spawn: the threaded default, over a store-backed
/// fixture (the gate test below inlines its own resolver-only spawn).
fn spawn_threaded_serve(
    dir: &tempfile::TempDir,
    m: &Manifest,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::thread::JoinHandle<agentvfs::memserve_fc::FcServeStats>,
) {
    let front_path = dir.path().join("serve.front");
    let back_path = dir.path().join("serve.back");
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let (m_srv, fp, bp) = (m.clone(), front_path.clone(), back_path.clone());
    let serve = std::thread::spawn(move || {
        run_serve_fc(ServeMode::Threads, &m_srv, &fp, &bp, chunks, None).expect("serve")
    });
    wait_listeners(&front_path, &back_path);
    (front_path, back_path, serve)
}

/// Handshake one stream: the region spans the whole memfd (npages pages).
fn handshake_stream(
    sock: &std::path::Path,
    map: *mut u8,
    npages: usize,
    uffd: RawFd,
) -> UnixStream {
    let conn = UnixStream::connect(sock).expect("connect");
    send_handshake(
        &conn,
        &[RegionMapping {
            base: map as u64,
            size: (npages * PAGE) as u64,
            offset: 0,
            granule: PAGE_SIZE,
        }],
        uffd,
    )
    .expect("handshake");
    conn
}

/// parallel-fill correctness (threaded): two uffd streams over one memfd,
/// faults driven on BOTH streams concurrently (a barrier starts the two
/// readers together, each faults its own disjoint page set), so the two
/// workers fill in parallel. Both readers complete with the right bytes
/// and the per-stream stats sum to the exact totals.
#[test]
fn threaded_parallel_fills_complete_on_both_streams() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    const N: usize = 64; // faulting pages per stream
    let (dir, m) = two_class_fixture(2 * N, N, 0xAA, 0xBB);
    let (memfd, map_fc, map_be) = memfd_shared(2 * N);
    let uffd_fc = register_uffd(map_fc as u64, (2 * N * PAGE) as u64);
    let uffd_be = register_uffd(map_be as u64, (2 * N * PAGE) as u64);
    let (front_path, back_path, serve) = spawn_threaded_serve(&dir, &m);
    let fc = handshake_stream(&front_path, map_fc, 2 * N, uffd_fc);
    let be = handshake_stream(&back_path, map_be, 2 * N, uffd_be);

    // Both readers start together and fault their way through disjoint
    // page sets — the fc worker and the backend worker fill in parallel.
    // (Raw pointers cross the thread boundary as usize — the file's
    // existing convention, see the torn-artifact reader.)
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let read_range = |want: u8, base: *const u8, lo: usize, hi: usize| {
        let barrier = std::sync::Arc::clone(&barrier);
        let addr = base as usize;
        std::thread::spawn(move || {
            let base = addr as *const u8;
            barrier.wait();
            for i in lo..hi {
                assert_eq!(rd(base, i * PAGE), want, "page {i} content");
            }
        })
    };
    let r_fc = read_range(0xAA, map_fc, 0, N);
    let r_be = read_range(0xBB, map_be, N, 2 * N);
    r_fc.join().expect("fc reader");
    r_be.join().expect("be reader");

    drop(fc);
    drop(be);
    let stats = serve.join().expect("join");
    assert_eq!(stats.streams.len(), 2);
    let fc_stats = stats.streams.iter().find(|s| s.role == ROLE_FIRECRACKER).expect("fc");
    let be_stats = stats.streams.iter().find(|s| s.role == ROLE_BACKEND).expect("be");
    assert_eq!(fc_stats.faults, N as u64, "every fc page faulted exactly once");
    assert_eq!(fc_stats.pages_served, N as u64);
    assert_eq!(be_stats.faults, N as u64, "every backend page faulted exactly once");
    assert_eq!(be_stats.pages_served, N as u64);
    assert_eq!(stats.faults, 2 * N as u64);
    assert_eq!(stats.pages_served, 2 * N as u64);
    assert_eq!(stats.bytes_served, (2 * N) as u64 * PAGE_SIZE);

    unsafe {
        libc::close(uffd_fc);
        libc::close(uffd_be);
        libc::munmap(map_fc as *mut libc::c_void, 2 * N * PAGE);
        libc::munmap(map_be as *mut libc::c_void, 2 * N * PAGE);
        libc::close(memfd);
    }
}

/// no-starvation (threaded): a sustained fault storm on the firecracker
/// stream (4 Ki pages read straight through — the fc worker is busy for
/// the whole storm) while the backend stream's single fault must still
/// complete within a bounded time. Generous bounds — a progress test, not
/// a perf test: the per-stream worker is what keeps the backend's event
/// from queueing behind the storm's.
#[test]
fn threaded_no_starvation_backend_fault_during_a_storm() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    const STORM: usize = 4096;
    let (dir, m) = two_class_fixture(STORM + 1, STORM, 0xAA, 0xBB);
    let (memfd, map_fc, map_be) = memfd_shared(STORM + 1);
    let uffd_fc = register_uffd(map_fc as u64, ((STORM + 1) * PAGE) as u64);
    let uffd_be = register_uffd(map_be as u64, ((STORM + 1) * PAGE) as u64);
    let (front_path, back_path, serve) = spawn_threaded_serve(&dir, &m);
    let fc = handshake_stream(&front_path, map_fc, STORM + 1, uffd_fc);
    let be = handshake_stream(&back_path, map_be, STORM + 1, uffd_be);

    // The storm: one thread faults its way straight through the fc pages
    // (the raw mapping pointer crosses as usize, as everywhere here).
    let storm = {
        let addr = map_fc as usize;
        std::thread::spawn(move || {
            let map_fc = addr as *mut u8;
            for i in 0..STORM {
                assert_eq!(rd(map_fc, i * PAGE), 0xAA, "storm page {i}");
            }
        })
    };
    // The backend fault lands mid-storm (both workers are up: the
    // handshakes completed above).
    std::thread::sleep(std::time::Duration::from_millis(5));
    let (tx, rx) = std::sync::mpsc::channel();
    let be_reader = {
        let addr = map_be as usize;
        std::thread::spawn(move || {
            let b = rd(addr as *mut u8, STORM * PAGE);
            let _ = tx.send(b);
        })
    };
    let got = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the backend fault starved behind the storm");
    assert_eq!(got, 0xBB, "the backend page got its own chunk content");
    storm.join().expect("storm reader");
    be_reader.join().expect("be reader");

    drop(fc);
    drop(be);
    let stats = serve.join().expect("join");
    let fc_stats = stats.streams.iter().find(|s| s.role == ROLE_FIRECRACKER).expect("fc");
    let be_stats = stats.streams.iter().find(|s| s.role == ROLE_BACKEND).expect("be");
    assert_eq!(fc_stats.faults, STORM as u64);
    assert_eq!(fc_stats.pages_served, STORM as u64);
    assert_eq!(be_stats.faults, 1);
    assert_eq!(be_stats.pages_served, 1);
    assert_eq!(stats.faults, STORM as u64 + 1);
    assert_eq!(stats.pages_served, STORM as u64 + 1);
    assert_eq!(stats.bytes_served, (STORM as u64 + 1) * PAGE_SIZE);

    unsafe {
        libc::close(uffd_fc);
        libc::close(uffd_be);
        libc::munmap(map_fc as *mut libc::c_void, (STORM + 1) * PAGE);
        libc::munmap(map_be as *mut libc::c_void, (STORM + 1) * PAGE);
        libc::close(memfd);
    }
}

/// A one-chunk source whose FIRST fill parks until `release` flips (the
/// second fill passes straight through): it forces the two streams' fills
/// of the SAME page to overlap — the passing fill lands the page in the
/// shared memfd page cache while the parked fill is still mid-flight, so
/// the parked fill's UFFDIO_COPY must EEXIST and its wake_range must
/// release the waiter. Whichever worker arrives first is the parked one.
struct GateChunks {
    first: std::sync::atomic::AtomicBool,
    release: std::sync::Arc<std::sync::atomic::AtomicBool>,
    fill: u8,
}

impl ChunkSource for GateChunks {
    fn chunk(&self, _h: &Hash) -> agentvfs::Result<Vec<u8>> {
        if self.first.swap(false, std::sync::atomic::Ordering::AcqRel) {
            while !self.release.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        Ok(chunk_body(self.fill))
    }
    fn store_mut(&self) -> StoreMut<'_> {
        unimplemented!("the gate serve never writes a store")
    }
}

/// A one-slot manifest whose slot 0 needs no real store: the gate source
/// answers every hash (same trick as the unit tests' OnePageChunks).
fn one_slot_gate_manifest() -> Manifest {
    Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"ram0".to_vec(),
            used_length: PAGE as u64,
            page_hashes: vec![Hash([7u8; 32])],
        }],
        tail_hash: ZERO_HASH,
        branch: String::new(),
        fs_root: ZERO_HASH,
    }
}

/// cross-uffd EEXIST wake in the THREADED topology: the two mappers'
/// fills of the same page land on DIFFERENT worker threads (the gate
/// source parks the first-arriving fill until the other has landed), so
/// the parked fill's UFFDIO_COPY EEXISTs against the page the OTHER
/// worker populated, and its wake_range must release the waiter — the
/// Gate 12 discipline across two threads. Exactly one of the two fills
/// serves (pages_served sums to 1); without the wake_range on the EEXIST
/// skip the parked reader stays in handle_userfault forever and the
/// second recv below times out. Serial cannot run this scenario at all —
/// the parked fill IS the (single) serve loop.
#[test]
fn threaded_cross_uffd_eexist_wake_between_workers() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (memfd, map_fc, map_be) = memfd_shared(1);
    let uffd_fc = register_uffd(map_fc as u64, PAGE as u64);
    let uffd_be = register_uffd(map_be as u64, PAGE as u64);
    let m = one_slot_gate_manifest();
    let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate = GateChunks {
        first: std::sync::atomic::AtomicBool::new(true),
        release: std::sync::Arc::clone(&release),
        fill: 0x5A,
    };
    let chunks = shared_chunks(gate);
    // No store behind this serve: the gate source answers every hash.
    let dir = tempfile::tempdir().expect("tempdir");
    let front_path = dir.path().join("serve.front");
    let back_path = dir.path().join("serve.back");
    let (m_srv, fp, bp) = (m.clone(), front_path.clone(), back_path.clone());
    let serve = std::thread::spawn(move || {
        run_serve_fc(ServeMode::Threads, &m_srv, &fp, &bp, chunks, None).expect("serve")
    });
    wait_listeners(&front_path, &back_path);
    let fc = handshake_stream(&front_path, map_fc, 1, uffd_fc);
    let be = handshake_stream(&back_path, map_be, 1, uffd_be);

    // Both mappers fault the same page; the first worker's fill parks in
    // the gate, the second's passes through and serves.
    let (tx, rx) = std::sync::mpsc::channel();
    let r_fc = {
        let tx = tx.clone();
        let addr = map_fc as usize;
        std::thread::spawn(move || {
            let b = rd(addr as *mut u8, 0);
            let _ = tx.send(b);
        })
    };
    let r_be = {
        let addr = map_be as usize;
        std::thread::spawn(move || {
            let b = rd(addr as *mut u8, 0);
            let _ = tx.send(b);
        })
    };
    // The passing fill completes first (the parked one waits for it).
    let first = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("neither fill ever completed");
    assert_eq!(first, 0x5A);
    // The page is in the shared cache now: open the gate; the parked
    // fill's COPY must EEXIST and its wake must release this reader.
    release.store(true, std::sync::atomic::Ordering::Release);
    let second = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("EEXIST skip left the cross-worker waiter parked (wake_range missing?)");
    assert_eq!(second, 0x5A, "the re-woken reader maps the shared-cache page");
    r_fc.join().expect("fc reader");
    r_be.join().expect("be reader");

    drop(fc);
    drop(be);
    let stats = serve.join().expect("join");
    assert_eq!(stats.faults, 2, "both mappers faulted the same page");
    assert_eq!(
        stats.pages_served, 1,
        "exactly one fill served; the other EEXISTed against it"
    );
    assert_eq!(stats.bytes_served, PAGE_SIZE);
    let mut per_stream: Vec<u64> = stats.streams.iter().map(|s| s.pages_served).collect();
    per_stream.sort_unstable();
    assert_eq!(per_stream, vec![0, 1], "one stream served, one EEXISTed");
    assert!(stats.streams.iter().all(|s| s.faults == 1));

    unsafe {
        libc::close(uffd_fc);
        libc::close(uffd_be);
        libc::munmap(map_fc as *mut libc::c_void, PAGE);
        libc::munmap(map_be as *mut libc::c_void, PAGE);
        libc::close(memfd);
    }
}

// ---------------------------------------------------------------------------
// p119: the family serve's CLI shape. The parse-level rejections (loud,
// before any socket exists) and one end-to-end family run through the
// binary pinning the exit-output contract the fork harness parses:
// SERVED_PEER with ` child={i}` appended (family mode only), one
// SERVED_CHILD rollup per child, the aggregate SERVED line unchanged.
// ---------------------------------------------------------------------------

/// p119 family-shape misuse is loud at parse: mismatched
/// --sock/--backend-sock counts, family + --assign-sock (pool slots stay
/// single-pair), and family + AGENTVFS_FC_SERVE_THREADS=0 (the serial
/// reference loop stays single-pair).
#[test]
fn fc_family_cli_shape_rejections() {
    let bin = env!("CARGO_BIN_EXE_memsnap");
    let (dir, mh, _m) = fixture();
    let mhex = hash_to_hex(&mh);
    let sk = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let (st, s1, s2, b1, b2) = (
        sk(dir.path()),
        sk(&dir.path().join("fam-c1.front")),
        sk(&dir.path().join("fam-c2.front")),
        sk(&dir.path().join("fam-c1.back")),
        sk(&dir.path().join("fam-c2.back")),
    );
    let run = |extra: &[&str]| {
        Command::new(bin)
            .args(["serve", "--firecracker", "--manifest", &mhex, "--store", &st])
            .args(extra)
            .env("AGENTVFS_FC_SERVE_THREADS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run")
    };
    // One --sock, two --backend-sock: the zip by position is broken.
    let out = run(&["--sock", &s1, "--backend-sock", &b1, "--backend-sock", &b2]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("count mismatch"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Two pairs + --assign-sock: a family is eager-manifest only.
    let out = run(&[
        "--sock", &s1, "--backend-sock", &b1,
        "--sock", &s2, "--backend-sock", &b2,
        "--assign-sock", &sk(&dir.path().join("assign.sock")),
    ]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("single-pair"), "{err}");
    // Two pairs + AGENTVFS_FC_SERVE_THREADS=0: the serial loop stays
    // single-pair.
    let out = Command::new(bin)
        .args([
            "serve", "--firecracker", "--manifest", &mhex, "--store", &st,
            "--sock", &s1, "--backend-sock", &b1,
            "--sock", &s2, "--backend-sock", &b2,
        ])
        .env("AGENTVFS_FC_SERVE_THREADS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("threaded"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // One pair + --echo: sibling echo only exists inside a family.
    let out = run(&["--sock", &s1, "--backend-sock", &b1, "--echo"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("family serve"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// End-to-end family serve through the binary: two children (their own
/// memfds, two uffds each), all four streams against ONE serve process
/// over repeated --sock/--backend-sock pairs. The exit output carries the
/// per-stream SERVED_PEER lines with ` child={i}` appended, one
/// SERVED_CHILD rollup per child, and the aggregate SERVED line — the
/// shapes the fork harness scrapes. Only the driven streams fault: child
/// 1's firecracker (slot 0), child 2's backend (slot 2, whose readahead
/// extent covers slot 3); the undriven streams connect with their uffds
/// registered but touch nothing (the family exit needs 2*N established).
#[test]
fn fc_family_serve_prints_served_child_lines() {
    if !uffd_available() {
        eprintln!("skip: /dev/userfaultfd not accessible");
        return;
    }
    let (dir, mh, _m) = fixture();
    let mhex = hash_to_hex(&mh);
    let path = |n: &str| dir.path().join(n);
    let mut serve = Command::new(env!("CARGO_BIN_EXE_memsnap"))
        .args([
            "serve", "--firecracker", "--manifest", &mhex,
            "--store", &dir.path().to_string_lossy(),
            "--sock", &path("fam-c1.front").to_string_lossy(),
            "--backend-sock", &path("fam-c1.back").to_string_lossy(),
            "--sock", &path("fam-c2.front").to_string_lossy(),
            "--backend-sock", &path("fam-c2.back").to_string_lossy(),
        ])
        .env("AGENTVFS_FC_SERVE_THREADS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn family serve");
    for p in ["fam-c1.front", "fam-c1.back", "fam-c2.front", "fam-c2.back"] {
        wait_slot_path(&path(p), &mut serve);
    }

    // Connect the four streams: child 1's firecracker drives slot 0
    // (extent [0]); child 2's backend drives slot 2 (readahead extent
    // [2,3] — slot 3 is 0xCC); the other two connect with their uffds
    // registered but touch nothing. Each child has its own memfd (two
    // VMAs). The conns drop before the wait (every peer gone → the family
    // exit rule fires); the mappings/uffds/memfds outlive the serve.
    let mut conns: Vec<UnixStream> = Vec::new();
    let mut res: Vec<(RawFd, *mut u8, *mut u8, RawFd, RawFd)> = Vec::new();
    for (front, back, drive_fc, drive_be) in [
        (&path("fam-c1.front"), &path("fam-c1.back"), Some(0usize), None),
        (&path("fam-c1.front"), &path("fam-c1.back"), None, None),
        (&path("fam-c2.front"), &path("fam-c2.back"), None, Some(2usize)),
        (&path("fam-c2.front"), &path("fam-c2.back"), None, None),
    ] {
        let (memfd, map_fc, map_be) = memfd_shared(4);
        let uffd_fc = register_uffd(map_fc as u64, 4 * PAGE as u64);
        let uffd_be = register_uffd(map_be as u64, 4 * PAGE as u64);
        let conn_fc = UnixStream::connect(front).expect("fc connect");
        send_handshake(
            &conn_fc,
            &[RegionMapping {
                base: map_fc as u64,
                size: 4 * PAGE as u64,
                offset: 0,
                granule: PAGE_SIZE,
            }],
            uffd_fc,
        )
        .expect("fc handshake");
        let conn_be = UnixStream::connect(back).expect("be connect");
        send_handshake(
            &conn_be,
            &[RegionMapping {
                base: map_be as u64,
                size: 4 * PAGE as u64,
                offset: 0,
                granule: PAGE_SIZE,
            }],
            uffd_be,
        )
        .expect("be handshake");
        if let Some(slot) = drive_fc {
            assert_eq!(rd(map_fc, slot * PAGE), 0xAA, "c1 slot {slot}");
        }
        if let Some(slot) = drive_be {
            assert_eq!(rd(map_be, slot * PAGE), 0xBB, "c2 slot {slot}");
        }
        conns.push(conn_fc);
        conns.push(conn_be);
        res.push((memfd, map_fc, map_be, uffd_fc, uffd_be));
    }

    drop(conns);
    let out = serve.wait_with_output().expect("family serve wait");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    for want in [
        "SERVED_PEER role=firecracker faults=1 pages=1 bytes=4096 extents=1 child=1",
        "SERVED_PEER role=backend faults=0 pages=0 bytes=0 extents=0 child=1",
        "SERVED_PEER role=firecracker faults=0 pages=0 bytes=0 extents=0 child=2",
        "SERVED_PEER role=backend faults=1 pages=2 bytes=8192 extents=1 child=2",
        "SERVED_CHILD child=1 faults=1 pages=1 bytes=4096 extents=1",
        "SERVED_CHILD child=2 faults=1 pages=2 bytes=8192 extents=1",
        "SERVED faults=2 pages=3 bytes=12288 extents=2",
    ] {
        assert!(stdout.contains(want), "missing '{want}': {stdout}");
    }
    assert!(stdout.contains("TOUCHED "), "{stdout}");

    for (memfd, map_fc, map_be, uffd_fc, uffd_be) in res {
        unsafe {
            libc::close(uffd_fc);
            libc::close(uffd_be);
            libc::munmap(map_fc as *mut libc::c_void, 4 * PAGE);
            libc::munmap(map_be as *mut libc::c_void, 4 * PAGE);
            libc::close(memfd);
        }
    }
}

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

use agentvfs::hash::{Hash, ZERO_HASH};
use agentvfs::memsnap::{
    encode_manifest, zero_chunk_hash, BlockManifest, Manifest, MANIFEST_VERSION_BITMAP,
    MANIFEST_VERSION_FC, PAGE_SIZE,
};
use agentvfs::memserve::{shared_chunks, LocalChunks};
use agentvfs::memserve_fc::{
    fc_slot_hash, load_fc_manifest, parse_regions, recv_handshake, resolve_fault, send_handshake,
    serve_fc, FaultFill, RegionMapping, ROLE_BACKEND, ROLE_FIRECRACKER,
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
        }]
    );

    // Multiple regions (a second descriptor at a cumulative offset), the
    // shape the nydusd mem-table handoff also uses.
    let json = br#"[{"base_host_virt_addr":4096,"size":8192,"offset":0,"page_size":4096,"page_size_kib":4},{"base_host_virt_addr":16384,"size":4096,"offset":8192,"page_size":4096,"page_size_kib":4}]"#;
    let regions = parse_regions(json).expect("parse");
    assert_eq!(
        regions,
        vec![
            RegionMapping { base: 4096, size: 8192, offset: 0 },
            RegionMapping { base: 16384, size: 4096, offset: 8192 },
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
fn handshake_round_trips_over_a_socket() {
    let (a, b) = UnixStream::pair().expect("pair");
    let regions = vec![
        RegionMapping { base: 0x1000, size: 0x2000, offset: 0 },
        RegionMapping { base: 0x4000, size: 0x1000, offset: 0x2000 },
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
        RegionMapping { base: 0x1000_0000, size: 3 * PAGE as u64, offset: 0 },
        // A second region mapping memfd page 3 elsewhere in the address
        // space (the backend's own VMA shape).
        RegionMapping { base: 0x2000_0000, size: PAGE as u64, offset: 3 * PAGE as u64 },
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
    let too_big = vec![RegionMapping { base: 0x1000_0000, size: 8 * PAGE as u64, offset: 0 }];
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
#[test]
fn dead_peer_ends_only_its_stream() {
    let (dir, _mh, m) = fixture();
    let base = dir.path().join("serve");
    let front = base.with_extension("front");
    let back = base.with_extension("back");
    let chunks = shared_chunks(LocalChunks::new(MemStore::open(dir.path()).expect("open")));
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_fc(&m, &front, &back, chunks, None, &mut log).expect("serve")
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
        &[RegionMapping { base: 0x1000, size: 4 * PAGE as u64, offset: 0 }],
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
        &[RegionMapping { base: 0x8000, size: 4 * PAGE as u64, offset: 0 }],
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

// -- hermetic end-to-end: two uffds, one memfd -------------------------------------

/// The production shape, hermetically: two MAP_SHARED VMAs of one memfd
/// (the Firecracker-side and the backend-side mappings), each registered
/// with its OWN uffd, both fds handed to one serve_fc. Faults through
/// either uffd are served from the CAS store; a page populated by one
/// path is visible through the other without a second fault.
#[test]
fn two_uffd_serve_from_store() {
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
        let mut log = |_: &str| {};
        serve_fc(&m, &fp, &bp, chunks, None, &mut log).expect("serve")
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
        &[RegionMapping { base: map_fc as u64, size: (npages * PAGE) as u64, offset: 0 }],
        uffd_fc,
    )
    .expect("fc handshake");
    let be = UnixStream::connect(&back_path).expect("backend connect");
    send_handshake(
        &be,
        &[RegionMapping { base: map_be as u64, size: (npages * PAGE) as u64, offset: 0 }],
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

/// `--count` bounds the serve: it exits after that many faults even with
/// both peers alive.
#[test]
fn max_faults_bounds_the_serve() {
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
        let mut log = |_: &str| {};
        serve_fc(&m, &fp, &bp, chunks, Some(1), &mut log).expect("serve")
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
        &[RegionMapping { base: map_fc as u64, size: 4 * PAGE as u64, offset: 0 }],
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

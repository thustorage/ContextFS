//! Phase 9b tests (design A): the uffd-served restore path — spec
//! docs/superpowers/specs/2026-08-01-agentvfs-phase9b-runtime-cow-design.md.
//! The uffd-backed tests are hermetic (no QEMU) but need /dev/userfaultfd
//! access; they print a skip line and pass when it's unavailable.

use std::io::{Read, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::io::RawFd;

use agentvfs::hash::{Hash, ZERO_HASH};
use agentvfs::memsnap::{
    encode_manifest, split_stream, zero_chunk_hash, BlockManifest, Manifest,
};
use agentvfs::memserve::{
    clawback, inject_register_uffd, load_manifest, parse_memfd_vmas, serve_loop,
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

    let fixed = clawback(map, &m.blocks[0], &store).expect("clawback");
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
    let (_dir, store, _mh, _m) = fixture();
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
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop(uffd, &vmas, &m.blocks[0], &store2, &mut log)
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
    let (_dir, store, _mh, m) = fixture();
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
    let vmas2 = vmas.clone();
    let serve = std::thread::spawn(move || {
        let mut log = |_: &str| {};
        serve_loop(uffd, &vmas2, &m.blocks[0], &store2, &mut log)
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


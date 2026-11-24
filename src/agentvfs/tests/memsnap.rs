//! Phase 9a (M4): memsnap split/join round-trip and fail-loud rejection
//! tests, plus the pack-store interop guarantees (FS recovery parses
//! IndexMem envelopes without truncating them; torn mem tails end the scan).
//! Budgets/spec: docs/superpowers/specs/
//! 2026-07-31-agentvfs-phase9a-memory-snapshots-design.md
use std::io::Write;

use agentvfs::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use agentvfs::memsnap::{
    decode_manifest, encode_manifest, extract_tail, join_stream, load_manifest, manifest_head,
    split_stream, zero_chunk_hash, Manifest, BlockManifest, CHUNK_TAG, MMAN_TAG, MTAIL_TAG,
    PAGE_SIZE, MANIFEST_VERSION_BITMAP,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::MemStore;
use agentvfs::tree_serialize::serialize_working_tree_v2;
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

// -- synthetic stream builders (QEMU 8.2.2 framing) --------------------------

const SID_RAM: u32 = 3; // the real 8.2.2 stream's registration-order id
const SID_DEV: u32 = 7;

// The real 8.2.2 shape: 0x07 ‖ be32 name_len ‖ machine name — the config
// section carries NO section header/footer (QEMU special-cases it).
fn config_section() -> Vec<u8> {
    let name = b"pc-i440fx-noble-v2";
    let mut v = vec![0x07u8];
    v.extend_from_slice(&(name.len() as u32).to_be_bytes());
    v.extend_from_slice(name);
    v
}

fn stream_header() -> Vec<u8> {
    let mut v = 0x5145_564du32.to_be_bytes().to_vec();
    v.extend_from_slice(&3u32.to_be_bytes());
    v.extend_from_slice(&config_section());
    v
}

fn ram_start(blocks: &[(&[u8], u64)]) -> Vec<u8> {
    let total: u64 = blocks.iter().map(|(_, u)| u).sum();
    let mut v = vec![0x01u8];
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v.push(3);
    v.extend_from_slice(b"ram");
    v.extend_from_slice(&0u32.to_be_bytes()); // instance
    v.extend_from_slice(&4u32.to_be_bytes()); // version
    v.extend_from_slice(&(total | 0x04).to_be_bytes()); // MEM_SIZE
    for (name, used) in blocks {
        v.push(name.len() as u8);
        v.extend_from_slice(name);
        v.extend_from_slice(&used.to_be_bytes());
    }
    v.extend_from_slice(&0x10u64.to_be_bytes()); // EOS
    v.push(0x7e);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v
}

enum Rec {
    Page { block: &'static [u8], off: u64, fill: u8 },
    Zero { block: &'static [u8], off: u64 },
    Raw(Vec<u8>), // escape hatch for malformed records
}

fn ram_section(t: u8, records: &[Rec]) -> Vec<u8> {
    let mut v = vec![t];
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    for r in records {
        match r {
            Rec::Page { block, off, fill } => {
                v.extend_from_slice(&(off | 0x08).to_be_bytes());
                v.push(block.len() as u8);
                v.extend_from_slice(block);
                v.extend_from_slice(&[*fill; PAGE_SIZE as usize]);
            }
            Rec::Zero { block, off } => {
                v.extend_from_slice(&(off | 0x02).to_be_bytes());
                v.push(block.len() as u8);
                v.extend_from_slice(block);
                v.push(0x00);
            }
            Rec::Raw(bytes) => v.extend_from_slice(bytes),
        }
    }
    v.extend_from_slice(&0x10u64.to_be_bytes()); // EOS
    v.push(0x7e);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v
}

fn device_tail(branch: &str, root: &Hash) -> Vec<u8> {
    let json = format!(
        r#"{{"version":1,"branch":"{branch}","root":"{}","mount_time":1,"table":{{}},"handles":{{}}}}"#,
        hash_to_hex(root)
    );
    let mut body = Vec::new();
    body.extend_from_slice(b"opaque device state with a 0x7e byte \x7e inside");
    body.extend_from_slice(b"AVFSST01");
    body.extend_from_slice(json.as_bytes());
    let mut v = vec![0x04u8];
    v.extend_from_slice(&SID_DEV.to_be_bytes());
    v.push(14);
    v.extend_from_slice(b"vhost-user-fs0");
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&body);
    v.push(0x7e);
    v.extend_from_slice(&SID_DEV.to_be_bytes());
    v.push(0x00); // EOF
    v
}

fn page_record_continue(off: u64, fill: u8) -> Rec {
    let mut b = (off | 0x08 | 0x20).to_be_bytes().to_vec();
    b.extend_from_slice(&[fill; PAGE_SIZE as usize]);
    Rec::Raw(b)
}

const BLOCK: &[u8] = b"pc.ram";
const NPAGES: u64 = 5;
const RAM: u64 = NPAGES * PAGE_SIZE;

fn sample_stream(root: &Hash) -> Vec<u8> {
    let mut s = stream_header();
    s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
    s.extend_from_slice(&ram_section(
        0x02, // PART
        &[
            Rec::Page { block: BLOCK, off: 0, fill: 0xA1 },
            Rec::Zero { block: BLOCK, off: PAGE_SIZE },
            Rec::Page { block: BLOCK, off: 2 * PAGE_SIZE, fill: 0xB2 },
            // page slot 3 never sent (stays zero)
        ],
    ));
    s.extend_from_slice(&ram_section(
        0x03, // END
        &[
            Rec::Page { block: BLOCK, off: 4 * PAGE_SIZE, fill: 0xC4 },
            Rec::Page { block: BLOCK, off: 0, fill: 0xA9 }, // duplicate: last wins
        ],
    ));
    s.extend_from_slice(&device_tail("main", root));
    s
}

fn fs_root() -> Hash {
    object_hash(b"blob", b"phase9a-test-root")
}

fn store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = ObjectStore::new_pack(dir.path());
    store.init_layout().expect("init_layout");
    (dir, store)
}

/// p117: tests whose subject is the PLAIN (uncompressed) record/artifact
/// layout pin the creation opt-out explicitly (the suite's creation
/// default flipped to compressed). The env is read once at init_layout;
/// the lock serializes the pin window against the other pinned tests.
static PLAIN_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn store_plain() -> (tempfile::TempDir, ObjectStore) {
    let _guard = PLAIN_ENV_LOCK.lock().unwrap();
    std::env::set_var("AGENTVFS_STORE_ZSTD", "0");
    let out = store();
    std::env::remove_var("AGENTVFS_STORE_ZSTD");
    out
}

fn split(dir: &std::path::Path, stream: &[u8]) -> Hash {
    let mut mem = MemStore::open(dir).expect("MemStore::open");
    let mut cursor = std::io::Cursor::new(stream);
    split_stream(&mut cursor, &mut mem).expect("split")
}

// -- tests -------------------------------------------------------------------

#[test]
fn round_trip_manifest_identity_and_page_content() {
    let (dir, _fs) = store();
    let root = fs_root();
    let stream = sample_stream(&root);
    let m1 = split(dir.path(), &stream);

    // Manifest contents: slots, pairing, framing.
    let mem = MemStore::open(dir.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");
    assert_eq!(m.blocks.len(), 1);
    assert_eq!(m.blocks[0].name, BLOCK);
    assert_eq!(m.blocks[0].used_length, RAM);
    let slots = &m.blocks[0].page_hashes;
    assert_eq!(slots.len(), NPAGES as usize);
    assert_eq!(slots[1], zero_chunk_hash(), "ZERO record slot");
    assert_eq!(slots[3], zero_chunk_hash(), "omitted page stays zero");
    assert_eq!(m.branch, "main");
    assert_eq!(m.fs_root, root);
    assert_eq!(m.prefix, stream_header(), "prefix captured verbatim");

    // Page content through the store: slot 0 is the duplicate's last write.
    let c0 = mem.read_record(CHUNK_TAG, &slots[0]).expect("chunk 0");
    assert_eq!(&c0[..8], &PAGE_SIZE.to_le_bytes());
    assert!(c0[8..].iter().all(|b| *b == 0xA9));
    let c2 = mem.read_record(CHUNK_TAG, &slots[2]).expect("chunk 2");
    assert!(c2[8..].iter().all(|b| *b == 0xB2));

    // join → re-split: the manifest is byte-identical (regenerated streams
    // normalize duplicates and ZERO records; the artifact is stable).
    let mut regen = Vec::new();
    join_stream(&mem, &m1, &mut regen).expect("join");
    let m2 = split(dir.path(), &regen);
    assert_eq!(m1, m2, "split(join(x)) == split(x) at the manifest level");

    // The regenerated stream is a valid stream in its own right: header,
    // ram START with MEM_SIZE, ram END with pages, verbatim tail incl. EOF.
    assert_eq!(&regen[..8], &stream[..8]);
    assert_eq!(*regen.last().expect("nonempty"), 0x00, "ends with EOF");
}

#[test]
fn dedup_second_identical_split_is_zero_growth() {
    let (dir, _fs) = store();
    let stream = sample_stream(&fs_root());
    let m1 = split(dir.path(), &stream);
    let len1 = MemStore::open(dir.path()).expect("reopen").mem_len();
    let m2 = split(dir.path(), &stream);
    let len2 = MemStore::open(dir.path()).expect("reopen").mem_len();
    assert_eq!(m1, m2);
    assert_eq!(len1, len2, "identical re-split appends nothing");
}

#[test]
fn incremental_snapshot_stores_only_novel_pages() {
    // p117: the growth arithmetic below is in PLAIN record bytes (the
    // novel 0xB7 page is a cchunk on a compressed store). Pin plain.
    let (dir, _fs) = store_plain();
    let root = fs_root();
    let stream1 = sample_stream(&root);
    split(dir.path(), &stream1);
    let len1 = MemStore::open(dir.path()).expect("reopen").mem_len();
    let meta1 = std::fs::metadata(dir.path().join("meta.log"))
        .expect("meta.log")
        .len();

    // Same stream, one page's content changed: same tail (dedups), one new
    // chunk, one new manifest.
    let mut stream2 = stream1.clone();
    let needle = [0xB2; PAGE_SIZE as usize];
    let pos = stream2
        .windows(PAGE_SIZE as usize)
        .position(|w| w == needle)
        .expect("page present");
    stream2[pos..pos + PAGE_SIZE as usize].copy_from_slice(&[0xB7; PAGE_SIZE as usize]);
    let m2 = split(dir.path(), &stream2);
    let mem = MemStore::open(dir.path()).expect("reopen");
    let len2 = mem.mem_len();
    let meta2 = std::fs::metadata(dir.path().join("meta.log"))
        .expect("meta.log")
        .len();

    // mem.pack grows by the novel chunk + the new manifest; meta.log by the
    // two IndexMem envelopes. Nothing else — not a second snapshot.
    let chunk_rec = 16 + (1 + 5 + 8 + PAGE_SIZE); // record: overhead + tag+body
    let mman_body = mem.read_record(MMAN_TAG, &m2).expect("mman 2");
    let mman_rec = 16 + (1 + 4 + mman_body.len() as u64);
    assert_eq!(len2 - len1, chunk_rec + mman_rec);
    assert_eq!(meta2 - meta1, 2 * (13 + 48));
}

#[test]
fn fs_recovery_preserves_index_mem_and_still_checkpoints() {
    let (dir, fs) = store();
    // An FS object committed before the memory snapshot.
    let blob_hash = fs.write_blob(b"resident").expect("write blob");
    let pending: Vec<Hash> = fs.drain_pending().into_iter().collect();
    fs.fsync_pending(&pending).expect("fsync");
    fs.write_ref("main", &object_hash(b"tree", &0u32.to_le_bytes()))
        .expect("write_ref");

    split(dir.path(), &sample_stream(&fs_root()));

    // FS reopen: recovery scans meta.log past the IndexMem envelopes
    // (pre-9a this ended the prefix and truncated them away). The first
    // FS writer drops first — one live writer per store (the split above
    // already ran against the live daemon).
    drop(fs);
    let fs2 = ObjectStore::new_pack(dir.path());
    fs2.init_layout().expect("FS recovery with IndexMem present");
    assert_eq!(
        fs2.read_blob(&blob_hash).expect("blob survives").as_slice(),
        b"resident"
    );
    // The FS head survived too, and a new checkpoint lands after IndexMem.
    assert!(fs2.read_ref("main").expect("read_ref").is_some());
    fs2.write_ref("main", &object_hash(b"tree", &1u32.to_le_bytes()))
        .expect("checkpoint after IndexMem");

    // The mem index is intact after all of it.
    let mem = MemStore::open(dir.path()).expect("mem reopen");
    let m = decode_manifest(
        &mem.read_record(MMAN_TAG, &split(dir.path(), &sample_stream(&fs_root())))
            .expect("mman"),
    )
    .expect("decode");
    assert_eq!(m.fs_root, fs_root());
}

#[test]
fn torn_mem_tail_ends_scan_without_losing_committed_records() {
    let (dir, _fs) = store();
    let m1 = split(dir.path(), &sample_stream(&fs_root()));
    // Crash garbage appended to both files (never fsynced tails).
    for name in ["mem.pack", "meta.log"] {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(name))
            .expect("open");
        f.write_all(&[0xde, 0xad, 0xbe]).expect("append garbage");
    }
    let mem = MemStore::open(dir.path()).expect("reopen with torn tails");
    assert!(mem.contains(&m1), "committed manifest still indexed");
    let mut regen = Vec::new();
    join_stream(&mem, &m1, &mut regen).expect("join works past torn tail");
}

#[test]
fn reject_malformed_streams_loudly() {
    let good = sample_stream(&fs_root());
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("bad magic", {
            let mut s = good.clone();
            s[0] = 0xFF;
            s
        }),
        ("version 2", {
            let mut s = good.clone();
            s[7] = 0x02;
            s
        }),
        ("config subsection (capability on)", {
            // a subsection byte where the next section should begin
            let mut s = stream_header();
            s.push(0x05);
            s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
            s
        }),
        ("unknown page flag (xbzrle)", {
            let mut s = stream_header();
            s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
            s.extend_from_slice(&ram_section(
                0x03,
                &[Rec::Raw((0x40u64).to_be_bytes().to_vec())],
            ));
            s
        }),
        ("page in undeclared block", {
            let mut s = stream_header();
            s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
            s.extend_from_slice(&ram_section(
                0x03,
                &[Rec::Page { block: b"other.ram", off: 0, fill: 0x11 }],
            ));
            s
        }),
        ("truncated mid-page", {
            let mut s = stream_header();
            s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
            let mut sec = ram_section(
                0x03,
                &[Rec::Page { block: BLOCK, off: 0, fill: 0x11 }],
            );
            sec.truncate(sec.len() - 2000);
            s.extend_from_slice(&sec);
            s
        }),
        ("section footer id mismatch", {
            let mut s = stream_header();
            s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
            let mut sec = ram_section(0x03, &[]);
            let n = sec.len();
            sec[n - 4..].copy_from_slice(&99u32.to_be_bytes());
            s.extend_from_slice(&sec);
            s
        }),
        ("part with unknown section id", {
            let mut s = stream_header();
            s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
            let mut bogus = vec![0x02u8];
            bogus.extend_from_slice(&42u32.to_be_bytes());
            bogus.extend_from_slice(&0x10u64.to_be_bytes());
            s.extend_from_slice(&bogus);
            s
        }),
        ("zero record with nonzero byte", {
            let mut s = stream_header();
            s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
            let mut raw = (0x02u64).to_be_bytes().to_vec();
            raw.push(BLOCK.len() as u8);
            raw.extend_from_slice(BLOCK);
            raw.push(0x01);
            s.extend_from_slice(&ram_section(0x03, &[Rec::Raw(raw)]));
            s
        }),
    ];
    for (name, stream) in cases {
        let (dir, _fs) = store();
        let mut mem = MemStore::open(dir.path()).expect("open");
        let mut cursor = std::io::Cursor::new(&stream);
        assert!(
            split_stream(&mut cursor, &mut mem).is_err(),
            "case '{name}' must fail loudly"
        );
    }
}

/// QEMU 11 emits a QEMU_VM_COMMAND (0x08) migration-command section between
/// ram sections at the end of every default precopy (MIG_CMD_SWITCHOVER_START,
/// migration/options.c: send-switchover-start defaults true — the Gate 12 T1
/// finding on the vendored 11.0.91). It is a destination directive, not
/// state: the split skips it; any other command dies loud.
fn command_section(cmd: u16, data: &[u8]) -> Vec<u8> {
    let mut v = vec![0x08u8];
    v.extend_from_slice(&cmd.to_be_bytes());
    v.extend_from_slice(&(data.len() as u16).to_be_bytes());
    v.extend_from_slice(data);
    v
}

#[test]
fn migration_command_sections_are_skipped_switchover_start() {
    let root = fs_root();
    let build = |with_cmd: bool| {
        let mut s = stream_header();
        s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
        s.extend_from_slice(&ram_section(
            0x02,
            &[Rec::Page { block: BLOCK, off: 0, fill: 0xA1 }],
        ));
        if with_cmd {
            s.extend_from_slice(&command_section(11, &[])); // MIG_CMD_SWITCHOVER_START
        }
        s.extend_from_slice(&ram_section(
            0x03,
            &[Rec::Page { block: BLOCK, off: 4 * PAGE_SIZE, fill: 0xC4 }],
        ));
        s.extend_from_slice(&device_tail("main", &root));
        s
    };
    let (dir1, _f1) = store();
    let (dir2, _f2) = store();
    assert_eq!(
        split(dir1.path(), &build(true)),
        split(dir2.path(), &build(false)),
        "a switchover-start command section changes nothing stateful"
    );

    // any other command is off the supported path, loud
    let mut s = stream_header();
    s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
    s.extend_from_slice(&command_section(7, &[0, 0, 0, 1])); // MIG_CMD_PACKAGED
    s.extend_from_slice(&ram_section(0x03, &[]));
    s.extend_from_slice(&device_tail("main", &root));
    let (dir3, _f3) = store();
    let mut mem = MemStore::open(dir3.path()).expect("open");
    let mut cursor = std::io::Cursor::new(&s);
    let e = split_stream(&mut cursor, &mut mem).expect_err("non-switchover command");
    assert!(
        format!("{e}").contains("unsupported migration command 7"),
        "unexpected error: {e}"
    );
}

#[test]
fn continue_flag_and_multi_block_layouts() {
    let (dir, _fs) = store();
    let root = fs_root();
    let mut s = stream_header();
    s.extend_from_slice(&ram_start(&[(BLOCK, 2 * PAGE_SIZE), (b"pc.ram2", 2 * PAGE_SIZE)]));
    s.extend_from_slice(&ram_section(
        0x03, // END directly after START
        &[
            Rec::Page { block: BLOCK, off: 0, fill: 0x01 },
            page_record_continue(PAGE_SIZE, 0x02), // same block, no idstr
            Rec::Page { block: b"pc.ram2", off: 0, fill: 0x03 },
        ],
    ));
    s.extend_from_slice(&device_tail("exp", &root));
    let m1 = split(dir.path(), &s);
    let mem = MemStore::open(dir.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");
    assert_eq!(m.blocks.len(), 2);
    assert_eq!(m.branch, "exp");
    let c = mem
        .read_record(CHUNK_TAG, &m.blocks[0].page_hashes[1])
        .expect("continue page chunk");
    assert!(c[8..].iter().all(|b| *b == 0x02));
    let mut regen = Vec::new();
    join_stream(&mem, &m1, &mut regen).expect("join");
    assert_eq!(split(dir.path(), &regen), m1);
}

#[test]
fn compact_preserves_memory_snapshots() {
    let (dir, fs) = store();
    let m1 = split(dir.path(), &sample_stream(&fs_root()));
    // FS side: a blob reachable from the committed tree, so compaction
    // has live state to preserve.
    let blob_hash = fs.write_blob(b"keep me").expect("write blob");
    let wt = WorkingTree::new();
    wt.set_base(Default::default());
    wt.upsert(
        b"/file",
        Entry {
            kind: EntryKind::Blob,
            hash: blob_hash,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let mut written = Vec::new();
    let tree_root =
        serialize_working_tree_v2(&wt, &fs, &mut written, None).expect("serialize tree");
    let pending: Vec<Hash> = fs.drain_pending().into_iter().collect();
    fs.fsync_pending(&pending).expect("fsync");
    fs.write_ref("main", &tree_root).expect("write_ref");

    fs.compact().expect("compact");

    // The memory snapshot survives: manifest resolves, join regenerates.
    let mem = MemStore::open(dir.path()).expect("mem reopen");
    assert!(mem.contains(&m1), "manifest lost across compaction");
    let mut regen = Vec::new();
    join_stream(&mem, &m1, &mut regen).expect("join after compact");
    assert_eq!(split(dir.path(), &regen), m1, "regen still splits to the same manifest");
    // FS side intact.
    assert_eq!(
        fs.read_blob(&blob_hash).expect("blob after compact").as_slice(),
        b"keep me"
    );
    assert!(fs.read_ref("main").expect("read_ref").is_some());
}

#[test]
fn continue_persists_across_section_boundary() {
    // QEMU splits sections mid-run: a PART/END section may OPEN with a
    // CONTINUE record naming the previous section's block (real 8.2.2
    // streams do this; found by the first gate run).
    let (dir, _fs) = store();
    let root = fs_root();
    let mut s = stream_header();
    s.extend_from_slice(&ram_start(&[(BLOCK, RAM)]));
    s.extend_from_slice(&ram_section(
        0x02,
        &[Rec::Page { block: BLOCK, off: 0, fill: 0x01 }],
    ));
    s.extend_from_slice(&ram_section(0x03, &[page_record_continue(PAGE_SIZE, 0x02)]));
    s.extend_from_slice(&device_tail("main", &root));
    let m1 = split(dir.path(), &s);
    let mem = MemStore::open(dir.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");
    let c = mem
        .read_record(CHUNK_TAG, &m.blocks[0].page_hashes[1])
        .expect("cross-section continue chunk");
    assert!(c[8..].iter().all(|b| *b == 0x02));
    let mut regen = Vec::new();
    join_stream(&mem, &m1, &mut regen).expect("join");
    assert_eq!(split(dir.path(), &regen), m1);
}

#[test]
fn manifest_codec_roundtrip_and_strictness() {
    // scattered non-zero slots exercise the v2 bitmap placement
    let mut hashes = vec![zero_chunk_hash(); NPAGES as usize];
    hashes[1] = object_hash(b"chunk", b"page-1");
    hashes[4] = object_hash(b"chunk", b"page-4");
    let m = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: stream_header(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: BLOCK.to_vec(),
            used_length: RAM,
            page_hashes: hashes.clone(),
        }],
        tail_hash: object_hash(b"mtail", b"x"),
        branch: "main".to_string(),
        fs_root: fs_root(),
    };
    let body = encode_manifest(&m).expect("encode");
    let back = decode_manifest(&body).expect("decode");
    assert_eq!(back.blocks[0].used_length, RAM);
    assert_eq!(back.blocks[0].page_hashes, hashes, "bitmap slot placement");
    assert_eq!(back.fs_root, m.fs_root);
    assert!(decode_manifest(&body[..body.len() - 1]).is_err(), "truncated");
    let mut trailing = body.clone();
    trailing.push(0);
    assert!(decode_manifest(&trailing).is_err(), "trailing bytes");
    let mut bad_version = body.clone();
    bad_version[0] = 0x7f;
    assert!(decode_manifest(&bad_version).is_err(), "bad version");
    assert_eq!(ZERO_HASH, Hash([0u8; 32]));
}

#[test]
fn manifest_v2_is_small_for_zero_heavy_snapshots() {
    // 10,000 slots, 3 non-zero: v2 ~1.3KB vs v1's flat 320KB of slots
    let mut hashes = vec![zero_chunk_hash(); 10_000];
    hashes[123] = object_hash(b"chunk", b"a");
    hashes[5_000] = object_hash(b"chunk", b"b");
    hashes[9_999] = object_hash(b"chunk", b"c");
    let m = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: stream_header(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: BLOCK.to_vec(),
            used_length: 10_000 * PAGE_SIZE,
            page_hashes: hashes,
        }],
        tail_hash: object_hash(b"mtail", b"x"),
        branch: "main".to_string(),
        fs_root: fs_root(),
    };
    let body = encode_manifest(&m).expect("encode");
    assert!(
        body.len() < 10_000 * 32 / 10,
        "v2 {} bytes vs v1's {} bytes of slot data",
        body.len(),
        10_000 * 32
    );
    let back = decode_manifest(&body).expect("decode");
    assert_eq!(back.blocks[0].page_hashes.len(), 10_000);
    assert_eq!(back.blocks[0].page_hashes[9_999], object_hash(b"chunk", b"c"));
}

#[test]
fn manifest_v1_bodies_remain_readable() {
    // hand-built v1 flat body (the pre-v2 layout)
    let prefix = stream_header();
    let mut body = Vec::new();
    body.extend_from_slice(&1u32.to_le_bytes()); // version 1
    body.extend_from_slice(&12u32.to_le_bytes()); // page_bits
    body.extend_from_slice(&(prefix.len() as u32).to_le_bytes());
    body.extend_from_slice(&prefix);
    body.extend_from_slice(&3u32.to_be_bytes()); // section ids
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&4u32.to_be_bytes());
    body.extend_from_slice(&1u32.to_le_bytes()); // block count
    body.push(BLOCK.len() as u8);
    body.extend_from_slice(BLOCK);
    body.extend_from_slice(&RAM.to_le_bytes());
    body.extend_from_slice(&NPAGES.to_le_bytes());
    let h1 = object_hash(b"chunk", b"p1");
    for i in 0..NPAGES {
        if i == 2 {
            body.extend_from_slice(&h1.0);
        } else {
            body.extend_from_slice(&zero_chunk_hash().0);
        }
    }
    body.extend_from_slice(&object_hash(b"mtail", b"x").0);
    body.push(4);
    body.extend_from_slice(b"main");
    body.extend_from_slice(&fs_root().0);
    let m = decode_manifest(&body).expect("v1 decode");
    assert_eq!(m.blocks[0].page_hashes[2], h1);
    assert_eq!(m.blocks[0].page_hashes[1], zero_chunk_hash());
    assert_eq!(m.branch, "main");
    assert_eq!(m.fs_root, fs_root());
}


// ---------------------------------------------------------------------------
// Phase 9.5: cross-host fetch — export artifacts, cold/warm/corrupt/truncated
// ---------------------------------------------------------------------------

use agentvfs::memsnap::{
    export_artifact, fetch_prefix, fetch_snapshot, ChunkArea, CurlSource, FETCH_RECORD_WIRE_MAX,
    RangeSource, CHUNK_RECORD_LEN,
};
use std::cell::Cell;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

/// Origin store with two snapshots AND their exported artifacts:
/// snap-<m1> and snap-<m2> as real files in the store dir.
fn origin_store() -> (tempfile::TempDir, Hash, Hash) {
    // p117: the callers of this fixture assert the v1-artifact layout
    // (plain records, fixed coalesce arithmetic) — a v3 store exports
    // artifact-v2 instead, so the origin pins the plain encoding.
    let (dir, _fs) = store_plain();
    let root = fs_root();
    let s1 = sample_stream(&root);
    let m1 = split(dir.path(), &s1);
    let mut s2 = s1.clone();
    let needle = [0xB2; PAGE_SIZE as usize];
    let pos = s2
        .windows(PAGE_SIZE as usize)
        .position(|w| w == needle)
        .expect("page present");
    s2[pos..pos + PAGE_SIZE as usize].copy_from_slice(&[0xB7; PAGE_SIZE as usize]);
    let m2 = split(dir.path(), &s2);
    let mem = MemStore::open(dir.path()).expect("origin open");
    for m in [m1, m2] {
        let path = dir.path().join(artifact_name(&m));
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).expect("create artifact"));
        export_artifact(&mem, &m, &mut f).expect("export");
    }
    (dir, m1, m2)
}

fn artifact_name(m: &Hash) -> String {
    format!("snap-{}", hash_to_hex(m))
}

fn target_store() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    dir
}

/// FS-backed RangeSource with call accounting (no HTTP — fetch_snapshot's
/// logic; the HTTP+curl path is covered by the range-server tests below).
struct FsSource {
    root: PathBuf,
    range_calls: Cell<usize>,
    range_bytes: Cell<u64>,
}

impl RangeSource for FsSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        Ok(std::fs::read(self.root.join(path))?)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        self.range_calls.set(self.range_calls.get() + 1);
        self.range_bytes.set(self.range_bytes.get() + len);
        let f = std::fs::File::open(self.root.join(path))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }
}

#[test]
fn export_artifact_layout_is_self_describing() {
    let (origin, m1, _m2) = origin_store();
    let bytes = std::fs::read(origin.path().join(artifact_name(&m1))).expect("artifact");
    let mut pos = 0usize;
    let mut records = Vec::new();
    while pos < bytes.len() {
        let plen = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let (tag, body) =
            agentvfs::pack_store::parse_mem_record(&bytes[pos..pos + 16 + plen]).expect("record");
        records.push((tag, body));
        pos += 16 + plen;
    }
    assert_eq!(records.len(), 5, "mman + mtail + 3 distinct chunks");
    assert_eq!(records[0].0, MMAN_TAG);
    let m = decode_manifest(&records[0].1).expect("decode manifest");
    assert_eq!(m.fs_root, fs_root());
    assert_eq!(records[1].0, MTAIL_TAG);
    // chunks in first-appearance order: A9 (slot 0), B2 (slot 2), C4 (slot 4)
    let zero = zero_chunk_hash();
    let nonzero: Vec<Hash> = m.blocks[0]
        .page_hashes
        .iter()
        .copied()
        .filter(|h| *h != zero)
        .collect();
    assert_eq!(nonzero.len(), 3);
    for (i, h) in nonzero.iter().enumerate() {
        assert_eq!(records[2 + i].0, CHUNK_TAG);
        assert_eq!(object_hash(CHUNK_TAG, &records[2 + i].1), *h);
    }
    // total = mman + mtail + 3 chunk records (record = 16 + 1 + tag_len + body)
    let expect = (records[0].1.len() + 21) + (records[1].1.len() + 22) + 3 * CHUNK_RECORD_LEN as usize;
    assert_eq!(bytes.len(), expect);
}

#[test]
fn fetch_cold_adopts_snapshot_and_joins() {
    let (origin, m1, _m2) = origin_store();
    let target = target_store();
    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: Cell::new(0),
        range_bytes: Cell::new(0),
    };
    let stats = fetch_snapshot(&m1, &artifact_name(&m1), &src, &mut mem).expect("cold fetch");

    assert_eq!(stats.records_fetched, 5, "mman + mtail + 3 chunks");
    assert_eq!(stats.already_present, 0);
    // prefix probes (hdr, mman, hdr, mtail) + one coalesced chunk run
    assert_eq!(src.range_calls.get(), 5, "cold fetch must coalesce");
    let art_len = std::fs::metadata(origin.path().join(artifact_name(&m1)))
        .unwrap()
        .len();
    assert_eq!(src.range_bytes.get(), art_len + 16, "whole artifact + 2 header probes");

    let mut regen = Vec::new();
    join_stream(&mem, &m1, &mut regen).expect("join on fetched store");
    assert_eq!(split(target.path(), &regen), m1);
}

#[test]
fn fetch_warm_only_novel_records() {
    let (origin, _m1, m2) = origin_store();
    // Target already holds snapshot 1 (split locally — shared chunks present).
    let target = target_store();
    let s1 = sample_stream(&fs_root());
    split(target.path(), &s1);

    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: Cell::new(0),
        range_bytes: Cell::new(0),
    };
    let stats = fetch_snapshot(&m2, &artifact_name(&m2), &src, &mut mem).expect("warm fetch");
    // Adopted: mman2 + B7 chunk. Present: A9, C4, byte-identical tail.
    assert_eq!(stats.records_fetched, 2, "only novel records adopted");
    assert_eq!(stats.already_present, 3);
    assert!(stats.bytes_fetched > 0 && stats.bytes_fetched < 20_000);
    let mut regen = Vec::new();
    join_stream(&mem, &m2, &mut regen).expect("join warm");
    assert_eq!(split(target.path(), &regen), m2);
}

#[test]
fn fetch_rejects_corrupted_record() {
    let (origin, m1, _m2) = origin_store();
    // Flip one byte inside the first chunk record of the artifact.
    let path = origin.path().join(artifact_name(&m1));
    let mut bytes = std::fs::read(&path).unwrap();
    let hdr_len = {
        let mlen = 16 + u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let tlen = 16 + u32::from_le_bytes(bytes[mlen + 4..mlen + 8].try_into().unwrap()) as usize;
        mlen + tlen
    };
    bytes[hdr_len + 20] ^= 0xFF;
    std::fs::write(&path, &bytes).unwrap();

    let target = target_store();
    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: Cell::new(0),
        range_bytes: Cell::new(0),
    };
    assert!(
        fetch_snapshot(&m1, &artifact_name(&m1), &src, &mut mem).is_err(),
        "corrupted record must fail loudly"
    );
}

#[test]
fn fetch_rejects_truncated_artifact() {
    let (origin, m1, _m2) = origin_store();
    let path = origin.path().join(artifact_name(&m1));
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 1000]).unwrap(); // mid-chunk cut

    let target = target_store();
    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: Cell::new(0),
        range_bytes: Cell::new(0),
    };
    assert!(fetch_snapshot(&m1, &artifact_name(&m1), &src, &mut mem).is_err());
}

#[test]
fn fetch_missing_artifact_is_loud() {
    let (_origin, _m1, _m2) = origin_store();
    let target = target_store();
    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: PathBuf::from("/nonexistent"),
        range_calls: Cell::new(0),
        range_bytes: Cell::new(0),
    };
    let bogus = object_hash(b"mman", b"not a real snapshot");
    assert!(fetch_snapshot(&bogus, &artifact_name(&bogus), &src, &mut mem).is_err());
}

// -- remote-input bounds: forged record headers, checked range arithmetic ----

/// A RangeSource that records every requested (offset, len) and refuses to
/// serve anything larger than `max_len` — the stand-in for "no giant GET may
/// ever be attempted": the real HTTP path enforces the same rule with curl's
/// --max-filesize, but the fetch logic under test must never even ask.
struct BoundedSource {
    root: PathBuf,
    max_len: u64,
    requested: std::cell::RefCell<Vec<(u64, u64)>>,
}

impl RangeSource for BoundedSource {
    fn get_all(&self, _path: &str) -> agentvfs::Result<Vec<u8>> {
        Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "get_all: unused").into())
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        self.requested.borrow_mut().push((offset, len));
        if len > self.max_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("bounded source refusing a {len}-byte range GET"),
            )
            .into());
        }
        let f = std::fs::File::open(self.root.join(path))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }
}

/// The artifact's mman record header (the first 8 bytes) claims the biggest
/// payload the u32 length field allows: the fetch prefix must refuse it on
/// the 8-byte probe alone — no huge GET issued, no huge buffer requested.
#[test]
fn fetch_prefix_rejects_a_forged_huge_mman_length_after_the_probe() {
    let (origin, m1, _m2) = origin_store();
    let path = origin.path().join(artifact_name(&m1));
    let mut bytes = std::fs::read(&path).expect("artifact");
    bytes[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    std::fs::write(&path, &bytes).expect("patch artifact");
    let art_len = bytes.len() as u64;

    let target = target_store();
    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = BoundedSource {
        root: origin.path().to_path_buf(),
        max_len: 1 << 20,
        requested: std::cell::RefCell::new(Vec::new()),
    };
    let err = match fetch_prefix(&m1, &artifact_name(&m1), &src, &mut mem) {
        Ok(_) => panic!("a forged mman length must be refused"),
        Err(e) => e,
    };
    assert!(
        src.requested.borrow().iter().all(|&(_, l)| l <= art_len),
        "a forged header must not drive a huge GET: requested {:?}",
        src.requested.borrow()
    );
    assert!(
        format!("{err}").contains("wire cap"),
        "the refusal must be the fetch prefix's wire cap, not a downstream fetch error: {err}"
    );
}

/// Same forgery one record later: the mman record stays intact (it must
/// verify against the manifest) and the mtail header that follows it claims
/// a u32-max length — refused on its 8-byte header probe.
#[test]
fn fetch_prefix_rejects_a_forged_huge_mtail_length_after_the_probe() {
    let (origin, m1, _m2) = origin_store();
    let path = origin.path().join(artifact_name(&m1));
    let mut bytes = std::fs::read(&path).expect("artifact");
    let mman_len = 16 + u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    bytes[mman_len + 4..mman_len + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    std::fs::write(&path, &bytes).expect("patch artifact");
    let art_len = bytes.len() as u64;

    let target = target_store();
    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = BoundedSource {
        root: origin.path().to_path_buf(),
        max_len: 1 << 20,
        requested: std::cell::RefCell::new(Vec::new()),
    };
    let err = match fetch_prefix(&m1, &artifact_name(&m1), &src, &mut mem) {
        Ok(_) => panic!("a forged mtail length must be refused"),
        Err(e) => e,
    };
    assert!(
        src.requested.borrow().iter().all(|&(_, l)| l <= art_len),
        "a forged header must not drive a huge GET: requested {:?}",
        src.requested.borrow()
    );
    assert!(
        format!("{err}").contains("wire cap"),
        "the refusal must be the fetch prefix's wire cap, not a downstream fetch error: {err}"
    );
}

/// CurlSource's inclusive byte range must be checked BEFORE curl is spawned:
/// a zero length has no end byte and `off + len - 1` must not wrap. (Both
/// error before any I/O — the dead port is never contacted.)
#[test]
fn curl_source_range_arithmetic_is_checked() {
    let src = CurlSource {
        base: "http://127.0.0.1:9".into(),
        proxy: None,
    };
    let e = src
        .get_range("f", 0, 0)
        .expect_err("zero-length range has no inclusive end byte");
    assert!(format!("{e}").contains("zero-length"), "got: {e}");
    let e = src
        .get_range("f", u64::MAX, 2)
        .expect_err("off + len - 1 must not wrap");
    assert!(format!("{e}").contains("overflow"), "got: {e}");
}

/// ChunkArea's remote-input constructor checks BOTH overflow shapes: the
/// lens prefix sum, and base + total (a wrapping base would land record
/// offsets anywhere, likely INSIDE the artifact). The legal shapes are
/// unchanged.
#[test]
fn chunk_area_try_new_rejects_prefix_sum_and_base_overflow() {
    // lens prefix-sum overflow.
    let e = ChunkArea::try_new(0, vec![u64::MAX, 1]).expect_err("sum overflow");
    assert!(format!("{e}").contains("prefix sum"), "got: {e}");
    // base + total overflow: the sums fit, the base pushes the offsets out.
    let e = ChunkArea::try_new(u64::MAX - 1, vec![1, 1]).expect_err("base + sum overflow");
    assert!(
        format!("{e}").contains("base + record lengths"),
        "base + sum must be checked too, not just the lens sum: {e}"
    );
    // The legal shapes: offsets, lens and runs exactly as before.
    let a = ChunkArea::try_new(10, vec![3, 5]).expect("legal area");
    assert_eq!(a.offset(0), 10);
    assert_eq!(a.offset(1), 13);
    assert_eq!(a.record_len(1), 5);
    assert_eq!(a.run(0, 2), (10, 8));
    // The largest legal area: base + sum lands exactly at u64::MAX.
    let a = ChunkArea::try_new(u64::MAX - 2, vec![1, 1]).expect("legal at the u64 edge");
    assert_eq!(a.offset(2), u64::MAX);
}

/// The cap is policy, not a magic number: it must stay above the legal
/// Firecracker mtail scale (the vendored fork's 256_000_000-byte snapshot
/// deserialization limit + 8 B le64 length prefix + 16 B record framing).
#[test]
fn fetch_record_wire_cap_clears_the_firecracker_bound() {
    assert!(
        FETCH_RECORD_WIRE_MAX >= 256_000_000 + 24,
        "the wire cap must keep legal Firecracker-scale mtail records fetchable, got {FETCH_RECORD_WIRE_MAX}"
    );
}

// -- the HTTP path: range-server.py origin + CurlSource -----------------------

struct HttpOrigin {
    _dir: tempfile::TempDir,
    child: std::process::Child,
    port: u16,
}

fn http_origin() -> (HttpOrigin, Hash, Hash) {
    let (dir, m1, m2) = origin_store();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/range-server.py");
    let mut child = std::process::Command::new("python3")
        .arg(script)
        .arg("0")
        .arg(dir.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn range-server.py");
    let port = {
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.as_mut().expect("server stdout")),
            &mut line,
        )
        .expect("read port");
        line.trim().parse().expect("port number")
    };
    (HttpOrigin { _dir: dir, child, port }, m1, m2)
}

impl Drop for HttpOrigin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn fetch_over_http_range_server_cold_and_warm() {
    let (origin, m1, m2) = http_origin();
    let base = format!("http://127.0.0.1:{}", origin.port);

    // cold: fresh target
    let target = target_store();
    let mut mem = MemStore::open(target.path()).expect("target open");
    let src = CurlSource {
        base: format!("{base}/{}", artifact_name(&m1)),
        proxy: None,
    };
    let stats = fetch_snapshot(&m1, "", &src, &mut mem).expect("http cold fetch");
    assert_eq!(stats.records_fetched, 5);
    assert_eq!(stats.already_present, 0);
    let mut regen = Vec::new();
    join_stream(&mem, &m1, &mut regen).expect("join http cold");
    assert_eq!(split(target.path(), &regen), m1);

    // warm: same target, second snapshot — only novel records adopted
    let src = CurlSource {
        base: format!("{base}/{}", artifact_name(&m2)),
        proxy: None,
    };
    let stats = fetch_snapshot(&m2, "", &src, &mut mem).expect("http warm fetch");
    assert_eq!(stats.records_fetched, 2); // mman2 + B7 chunk
    assert_eq!(stats.already_present, 3); // A9, C4, tail
    assert!(stats.bytes_fetched < 20_000);
}

#[test]
fn curl_source_rejects_an_origin_that_ignores_range() {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept curl");
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = stream.read(&mut buf).expect("read request");
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nConnection: close\r\n\r\n")
            .expect("response headers");
        stream.write_all(&[0xA5; 128]).expect("response body");
        String::from_utf8(request).expect("HTTP request text")
    });
    let src = CurlSource {
        base: format!("http://{addr}"),
        proxy: None,
    };
    let err = src
        .get_range("artifact", 7, 16)
        .expect_err("a 128-byte full response must not satisfy a 16-byte Range");
    assert!(
        format!("{err}").contains("status: 63"),
        "curl must reject at the --max-filesize transport bound, not after the full body arrives: {err}"
    );
    let request = server.join().expect("origin thread");
    assert!(
        request.contains("Range: bytes=7-22"),
        "the request used the checked inclusive range: {request:?}"
    );
}

// ---------------------------------------------------------------------------
// Phase 11: streaming split (stdin) + parallel hashing (Design items 1 & 2)
// ---------------------------------------------------------------------------

use agentvfs::memsnap::split_stream_with;

fn split_n(dir: &std::path::Path, stream: &[u8], threads: usize) -> Hash {
    let mut mem = MemStore::open(dir).expect("MemStore::open");
    let mut cursor = std::io::Cursor::new(stream);
    split_stream_with(&mut cursor, &mut mem, threads).expect("split")
}

/// A richer stream for the pool: two blocks, 19 non-zero pages, ZERO
/// records, omitted slots, a duplicate slot across sections, and CONTINUE
/// records persisting across the section boundary (cur_block survives).
fn pool_test_stream(root: &Hash) -> Vec<u8> {
    let mut s = stream_header();
    s.extend_from_slice(&ram_start(&[(BLOCK, 32 * PAGE_SIZE), (b"pc.ram2", 8 * PAGE_SIZE)]));
    let mut part = Vec::new();
    for i in 0..12u64 {
        part.push(Rec::Page { block: BLOCK, off: i * PAGE_SIZE, fill: (i as u8) + 1 });
    }
    part.push(Rec::Zero { block: BLOCK, off: 20 * PAGE_SIZE });
    part.push(Rec::Page { block: b"pc.ram2", off: 0, fill: 0x51 });
    part.push(page_record_continue(PAGE_SIZE, 0x52)); // pc.ram2 slot 1
    s.extend_from_slice(&ram_section(0x02, &part));
    s.extend_from_slice(&ram_section(
        0x03,
        &[
            page_record_continue(2 * PAGE_SIZE, 0x53), // cross-section: still pc.ram2
            Rec::Page { block: BLOCK, off: 16 * PAGE_SIZE, fill: 0xA0 },
            page_record_continue(17 * PAGE_SIZE, 0xA1), // pc.ram slot 17
            Rec::Page { block: BLOCK, off: 0, fill: 0xEE }, // duplicate slot 0: last wins
            Rec::Zero { block: BLOCK, off: 21 * PAGE_SIZE },
            Rec::Page { block: b"pc.ram2", off: 7 * PAGE_SIZE, fill: 0x57 },
        ],
    ));
    s.extend_from_slice(&device_tail("main", root));
    s
}

#[test]
fn parallel_split_is_byte_identical_to_sequential() {
    let root = fs_root();
    let stream = pool_test_stream(&root);

    // N=1 (the original code path) is the reference; N in {2,4,8} must
    // produce the identical manifest hash — the manifest is a function of
    // the stream, not of the pool width or completion order.
    let (dir1, _f1) = store();
    let m1 = split_n(dir1.path(), &stream, 1);
    let mem1 = MemStore::open(dir1.path()).expect("reopen");
    let mut join1 = Vec::new();
    join_stream(&mem1, &m1, &mut join1).expect("join reference");

    for n in [2usize, 4, 8] {
        let (dir, _f) = store();
        let mn = split_n(dir.path(), &stream, n);
        assert_eq!(m1, mn, "manifest differs at --hash-threads {n}");
        // Restored page content is identical too: full join bytes match.
        let mem = MemStore::open(dir.path()).expect("reopen");
        let mut joinn = Vec::new();
        join_stream(&mem, &mn, &mut joinn).expect("join");
        assert_eq!(join1, joinn, "restored stream differs at --hash-threads {n}");
    }

    // Content spot-check on the pool's trickiest slot: the cross-section
    // duplicate keeps its last write.
    let m = decode_manifest(&mem1.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");
    let c0 = mem1
        .read_record(CHUNK_TAG, &m.blocks[0].page_hashes[0])
        .expect("slot 0 chunk");
    assert!(c0[8..].iter().all(|b| *b == 0xEE), "duplicate slot: last write wins");
}

#[test]
fn parallel_split_duplicate_slots_stay_last_writer_wins() {
    let (dir, _fs) = store();
    let root = fs_root();
    let mut s = stream_header();
    s.extend_from_slice(&ram_start(&[(BLOCK, 4 * PAGE_SIZE)]));
    // Slot 0 written three times across a section boundary; slot 1 page then
    // ZERO (zero wins); slot 2 ZERO then page (page wins). The pool must
    // apply every assignment in parse order, not completion order — zeros
    // carry a seq precisely for this.
    s.extend_from_slice(&ram_section(
        0x02,
        &[
            Rec::Page { block: BLOCK, off: 0, fill: 0x01 },
            Rec::Page { block: BLOCK, off: PAGE_SIZE, fill: 0x11 },
            Rec::Zero { block: BLOCK, off: 2 * PAGE_SIZE },
        ],
    ));
    s.extend_from_slice(&ram_section(
        0x03,
        &[
            page_record_continue(0, 0x02), // slot 0 again, cross-section CONTINUE
            Rec::Zero { block: BLOCK, off: PAGE_SIZE }, // slot 1: trailing ZERO wins
            Rec::Page { block: BLOCK, off: 2 * PAGE_SIZE, fill: 0x22 }, // slot 2: page wins
            Rec::Page { block: BLOCK, off: 0, fill: 0x03 }, // slot 0 final
        ],
    ));
    s.extend_from_slice(&device_tail("main", &root));

    let m4 = split_n(dir.path(), &s, 4);
    let mem = MemStore::open(dir.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m4).expect("mman")).expect("decode");
    let slots = &m.blocks[0].page_hashes;
    let chunk = |h: &Hash| mem.read_record(CHUNK_TAG, h).expect("chunk");
    assert!(
        chunk(&slots[0])[8..].iter().all(|b| *b == 0x03),
        "slot 0: last of three writes"
    );
    assert_eq!(slots[1], zero_chunk_hash(), "slot 1: trailing ZERO record wins");
    assert!(
        chunk(&slots[2])[8..].iter().all(|b| *b == 0x22),
        "slot 2: page after ZERO wins"
    );

    // Identical to the sequential split's manifest.
    let (dir1, _f1) = store();
    assert_eq!(split_n(dir1.path(), &s, 1), m4);
}

#[test]
fn split_from_stdin_matches_split_from_file() {
    let root = fs_root();
    let stream = pool_test_stream(&root);
    let bin = env!("CARGO_BIN_EXE_memsnap");

    // Reference: the library split.
    let (refdir, _f) = store();
    let mref = split(refdir.path(), &stream);

    let work = tempfile::tempdir().expect("tempdir");
    let stream_path = work.path().join("vmstate");
    std::fs::write(&stream_path, &stream).expect("write stream");

    // File input (also exercises the CLI's --hash-threads parsing).
    let store_a = target_store();
    let out = std::process::Command::new(bin)
        .args(["split", "--hash-threads", "4"])
        .arg(&stream_path)
        .arg(store_a.path())
        .output()
        .expect("run memsnap split (file)");
    assert!(
        out.status.success(),
        "file split: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let from_file = String::from_utf8(out.stdout).expect("utf8").trim().to_string();

    // Stdin through a real pipe — a blocking source, not a redirected file:
    // read_exact loops over short reads, and the tail drain sees EOF only
    // when the write end closes. The stream (~80 KiB) exceeds the pipe
    // buffer, so the child genuinely parses while we write.
    let store_b = target_store();
    let mut child = std::process::Command::new(bin)
        .args(["split", "--hash-threads", "4", "-"])
        .arg(store_b.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn memsnap split (stdin)");
    {
        let mut w = child.stdin.take().expect("stdin pipe");
        w.write_all(&stream).expect("feed stdin");
    } // close stdin so the tail drain sees EOF
    let out = child.wait_with_output().expect("wait");
    assert!(
        out.status.success(),
        "stdin split: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let from_stdin = String::from_utf8(out.stdout).expect("utf8").trim().to_string();

    assert_eq!(from_file, from_stdin, "stdin split must equal file split");
    assert_eq!(from_stdin, hash_to_hex(&mref), "and both equal the library split");
}

#[test]
fn parallel_split_zero_heavy_stays_zero_growth() {
    // 64 slots, 3 non-zero pages: every zero slot (ZERO records, omitted
    // slots, and a zero-content PAGE record alike) names the one shared
    // zero chunk — the pool must not grow the store per slot.
    let (dir, _fs) = store();
    let root = fs_root();
    let mut s = stream_header();
    s.extend_from_slice(&ram_start(&[(BLOCK, 64 * PAGE_SIZE)]));
    s.extend_from_slice(&ram_section(
        0x03,
        &[
            Rec::Zero { block: BLOCK, off: 0 },
            Rec::Page { block: BLOCK, off: 7 * PAGE_SIZE, fill: 0xA7 },
            Rec::Zero { block: BLOCK, off: 8 * PAGE_SIZE },
            Rec::Page { block: BLOCK, off: 9 * PAGE_SIZE, fill: 0x00 }, // zero content, PAGE framing
            Rec::Page { block: BLOCK, off: 40 * PAGE_SIZE, fill: 0xB0 },
            Rec::Page { block: BLOCK, off: 63 * PAGE_SIZE, fill: 0xC7 },
        ],
    ));
    s.extend_from_slice(&device_tail("main", &root));

    let m = split_n(dir.path(), &s, 4);
    let mem = MemStore::open(dir.path()).expect("reopen");
    let len1 = mem.mem_len();
    // zero chunk + 3 page chunks + mtail + mman: far below one chunk record
    // per slot (64 × CHUNK_RECORD_LEN ≈ 258 KiB).
    assert!(
        len1 < 16 * CHUNK_RECORD_LEN,
        "zero-heavy split grew the store to {len1} bytes"
    );
    let dec = decode_manifest(&mem.read_record(MMAN_TAG, &m).expect("mman")).expect("decode");
    assert_eq!(dec.blocks[0].page_hashes.len(), 64);
    let zero = zero_chunk_hash();
    assert_eq!(
        dec.blocks[0].page_hashes.iter().filter(|h| **h != zero).count(),
        3,
        "the zero-content PAGE record collapses to the shared chunk too"
    );
    drop(mem);

    // An identical re-split appends nothing (dedup is pool-width
    // independent), and the manifest matches the sequential split.
    let m2 = split_n(dir.path(), &s, 4);
    let len2 = MemStore::open(dir.path()).expect("reopen").mem_len();
    assert_eq!(m, m2);
    assert_eq!(len1, len2, "identical re-split appends nothing");
    let (dir1, _f1) = store();
    assert_eq!(split_n(dir1.path(), &s, 1), m);
}


// ---------------------------------------------------------------------------
// Phase 11: the thint (touched-set) codec + the serve-side hints loader
// (Design item 4 — spec docs/superpowers/specs/
// 2026-08-04-agentvfs-phase11-memsnap-latency-design.md)
// ---------------------------------------------------------------------------

use agentvfs::memsnap::{decode_thint, encode_thint, load_thint, THINT_TAG};
use agentvfs::memsnap::{adopt_thint_record, export_thint_record};

/// A two-block manifest (7 slots + 1 slot) and a stand-in manifest hash;
/// the thint codec names blocks and bitmaps, so only the geometry matters.
fn thint_fixture() -> (Hash, Manifest) {
    let h = Hash([7u8; 32]);
    let m = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: Vec::new(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![
            BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: 7 * PAGE_SIZE,
                page_hashes: vec![h; 7],
            },
            BlockManifest {
                name: b"dev.rom".to_vec(),
                used_length: PAGE_SIZE,
                page_hashes: vec![h],
            },
        ],
        tail_hash: ZERO_HASH,
        branch: "main".to_string(),
        fs_root: ZERO_HASH,
    };
    (object_hash(MMAN_TAG, b"thint fixture manifest"), m)
}

#[test]
fn thint_codec_round_trip() {
    let (mh, m) = thint_fixture();
    let bitmaps = vec![vec![0b0101_1011u8], vec![0x01]];
    let body = encode_thint(&mh, &m, &bitmaps).expect("encode");
    let t = decode_thint(&body).expect("decode");
    assert_eq!(t.manifest, mh);
    assert_eq!(t.blocks.len(), 2);
    assert_eq!(t.blocks[0].name, b"pc.ram");
    assert_eq!(t.blocks[0].bitmap, bitmaps[0]);
    assert_eq!(t.blocks[1].name, b"dev.rom");
    assert_eq!(t.blocks[1].bitmap, bitmaps[1]);
}

#[test]
fn thint_encode_validates_geometry() {
    let (mh, m) = thint_fixture();
    // bitmap count must equal the manifest's block count
    assert!(encode_thint(&mh, &m, &[vec![0u8]]).is_err());
    // each bitmap is ceil(page_count/8) bytes (block 0: 7 slots -> 1 byte)
    assert!(encode_thint(&mh, &m, &[vec![0u8; 2], vec![0u8]]).is_err());
}

#[test]
fn thint_decode_is_strict() {
    let (mh, m) = thint_fixture();
    let body = encode_thint(&mh, &m, &[vec![0xA5], vec![0x01]]).expect("encode");
    // Trailing bytes rejected — the manifest codec's discipline: no
    // in-place extension, a format change is a new record.
    let mut trailing = body.clone();
    trailing.push(0);
    assert!(decode_thint(&trailing).is_err());
    // A declared block_count running past the body.
    let mut bad = body.clone();
    bad[32..36].copy_from_slice(&99u32.to_le_bytes());
    assert!(decode_thint(&bad).is_err());
    // A truncated tail (the last block's bitmap cut short).
    assert!(decode_thint(&body[..body.len() - 1]).is_err());
    // A bitmap_len lying past the body. Layout: 32 hash ‖ 4 count ‖
    // 1 name_len ‖ 6 "pc.ram" ‖ 4 bitmap_len at offset 43.
    let mut bad = body.clone();
    bad[43..47].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(decode_thint(&bad).is_err());
}

#[test]
fn load_thint_pins_the_record_to_the_served_manifest() {
    let (mh, m) = thint_fixture();
    let dir = target_store();
    let mut store = MemStore::open(dir.path()).expect("open");
    let body = encode_thint(&mh, &m, &[vec![0x03], vec![0x01]]).expect("encode");
    let th = store.write_record(THINT_TAG, &body).expect("write");
    store.commit().expect("commit");

    // Loads against the manifest it was recorded against.
    let t = load_thint(&store, &th, &mh, &m).expect("loads");
    assert_eq!(t.blocks[0].bitmap, vec![0x03]);

    // Recorded against any other manifest: a loud error, never a silent
    // wrong prefetch (P5's spirit).
    let other = object_hash(MMAN_TAG, b"a different manifest");
    let e = load_thint(&store, &th, &other, &m).expect_err("mismatch must fail");
    assert!(e.to_string().contains("thint"), "{e}");

    // A block the served manifest does not name.
    let mut rogue = m.clone();
    rogue.blocks[0].name = b"not.ram".to_vec();
    let body = encode_thint(&mh, &rogue, &[vec![0x03], vec![0x01]]).expect("encode rogue");
    let rh = store.write_record(THINT_TAG, &body).expect("write rogue");
    assert!(load_thint(&store, &rh, &mh, &m).is_err());

    // A bitmap whose length disagrees with the manifest's geometry.
    let mut bigger = m.clone();
    bigger.blocks[0].used_length = 9 * PAGE_SIZE;
    bigger.blocks[0].page_hashes = vec![Hash([7u8; 32]); 9];
    assert!(load_thint(&store, &th, &mh, &bigger).is_err());
}

/// Phase 11 R2 transport: the thint record's wire form crosses hosts as a
/// plain file — `export_thint_record` out of the recording store,
/// `adopt_thint_record` (the serve's --hints-file) into the fresh target
/// store, then the usual load_thint pinning against the served manifest.
#[test]
fn thint_record_export_adopt_round_trip() {
    let (mh, m) = thint_fixture();
    let dir = target_store();
    let mut store = MemStore::open(dir.path()).expect("open");
    let body = encode_thint(&mh, &m, &[vec![0x05], vec![0x01]]).expect("encode");
    let th = store.write_record(THINT_TAG, &body).expect("write");
    store.commit().expect("commit");

    let mut wire = Vec::new();
    let n = export_thint_record(&store, &th, &mut wire).expect("export");
    assert_eq!(n as usize, wire.len());

    // The fresh target store: adopt, and the content-derived identity hash
    // is unchanged; the adopted record loads and pins like the original.
    let dir2 = target_store();
    let mut fresh = MemStore::open(dir2.path()).expect("open fresh");
    let th2 = adopt_thint_record(&mut fresh, &wire).expect("adopt");
    assert_eq!(th2, th);
    let t = load_thint(&fresh, &th2, &mh, &m).expect("load");
    assert_eq!(t.blocks[0].bitmap, vec![0x05]);
    // A manifest mismatch is still the loader's loud error after adoption.
    let other = object_hash(MMAN_TAG, b"a different manifest");
    assert!(load_thint(&fresh, &th2, &other, &m).is_err());
    // Re-adopting the same wire record is a dedup no-op, same identity.
    let th3 = adopt_thint_record(&mut fresh, &wire).expect("re-adopt");
    assert_eq!(th3, th);
}

#[test]
fn adopt_thint_record_is_strict() {
    let (mh, m) = thint_fixture();
    let body = encode_thint(&mh, &m, &[vec![0x05], vec![0x01]]).expect("encode");
    let wire = agentvfs::pack_store::encode_mem_record(THINT_TAG, &body).expect("wire");
    let dir = target_store();
    let mut store = MemStore::open(dir.path()).expect("open");

    // Another tag's record (same body): a loud tag mismatch, never adopted.
    let chunk_wire = agentvfs::pack_store::encode_mem_record(CHUNK_TAG, &body).expect("chunk");
    let e = adopt_thint_record(&mut store, &chunk_wire).expect_err("tag must fail");
    assert!(e.to_string().contains("tag mismatch"), "{e}");
    // Trailing garbage (the wire form is exact-length) ...
    let mut trailing = wire.clone();
    trailing.push(0);
    assert!(adopt_thint_record(&mut store, &trailing).is_err());
    // ... truncation ...
    assert!(adopt_thint_record(&mut store, &wire[..wire.len() - 1]).is_err());
    // ... garbage ...
    assert!(adopt_thint_record(&mut store, b"junk").is_err());
    // ... and a flipped body byte trips the record checksum.
    let mut flipped = wire.clone();
    flipped[20] ^= 0xFF;
    assert!(adopt_thint_record(&mut store, &flipped).is_err());
}

// -- manifest v4 resolver: QEMU dense anchors stay first-class ---------------

/// A plain QEMU v2 snapshot loads through the v4 resolver as itself —
/// `load_manifest`/`extract_tail` are dense-anchor paths, not FC-only —
/// and `extract_tail` returns the stream's device tail verbatim.
#[test]
fn dense_qemu_anchor_loads_and_extracts_through_the_resolver() {
    let (dir, _fs) = store();
    let root = fs_root();
    let stream = sample_stream(&root);
    let m1 = split(dir.path(), &stream);

    let mem = MemStore::open(dir.path()).expect("reopen");
    let loaded = load_manifest(&mem, &m1).expect("dense anchor loads");
    assert_eq!(loaded.version, MANIFEST_VERSION_BITMAP, "the v2 form is returned as-is");
    assert_eq!(loaded.blocks[0].name, BLOCK);
    assert_eq!(loaded.branch, "main");
    assert_eq!(loaded.fs_root, root);
    // Head probe agrees (the manifest-head verb's library half).
    let head = manifest_head(&mem, &m1).expect("head");
    assert_eq!(head.version, MANIFEST_VERSION_BITMAP);
    assert_eq!(head.depth, 0);
    assert_eq!(head.parent, None);
    assert_eq!(head.page_count, NPAGES);
    // extract_tail rides load_manifest: the tail payload (the device tail
    // past the stream prefix) must match the raw stream's tail bytes.
    let tail = extract_tail(&mem, &m1).expect("extract tail");
    let want = &stream[stream.len() - tail.len()..];
    assert_eq!(tail, want, "the device tail is verbatim");
    // And the loaded manifest re-encodes to the stored body (identity).
    assert_eq!(
        encode_manifest(&loaded).expect("re-encode"),
        mem.read_record(MMAN_TAG, &m1).expect("stored body"),
        "a dense anchor round-trips byte-identically"
    );
}

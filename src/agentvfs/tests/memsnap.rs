//! Phase 9a (M4): memsnap split/join round-trip and fail-loud rejection
//! tests, plus the pack-store interop guarantees (FS recovery parses
//! IndexMem envelopes without truncating them; torn mem tails end the scan).
//! Budgets/spec: docs/superpowers/specs/
//! 2026-07-31-agentvfs-phase9a-memory-snapshots-design.md
use std::io::Write;

use agentvfs::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use agentvfs::memsnap::{
    decode_manifest, encode_manifest, join_stream, split_stream, zero_chunk_hash, Manifest,
    BlockManifest, CHUNK_TAG, MMAN_TAG, MTAIL_TAG, PAGE_SIZE, MANIFEST_VERSION_BITMAP,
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
    let (dir, _fs) = store();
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
    // (pre-9a this ended the prefix and truncated them away).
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
    export_artifact, fetch_snapshot, CurlSource, RangeSource, CHUNK_RECORD_LEN,
};
use std::cell::Cell;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

/// Origin store with two snapshots AND their exported artifacts:
/// snap-<m1> and snap-<m2> as real files in the store dir.
fn origin_store() -> (tempfile::TempDir, Hash, Hash) {
    let (dir, _fs) = store();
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

//! Phase 9d: memsnap split/join --firecracker — round-trip on synthetic raw
//! mem files (patterns + written zeros + sparse holes), zero-collapse,
//! incremental dedup with exact byte accounting, fail-loud rejection of
//! wrong-size/corrupt inputs, and QEMU/Firecracker snapshots coexisting in
//! one store. Spec: docs/superpowers/specs/
//! 2026-08-02-agentvfs-phase9d-fc-memory-cas-design.md
use std::os::unix::fs::FileExt;

use agentvfs::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use agentvfs::memsnap::{
    decode_manifest, decode_sparse_manifest, encode_manifest, encode_thint, export_artifact,
    extract_tail, fetch_snapshot, join_stream, load_manifest, load_thint, manifest_content_hash,
    manifest_head, split_stream, zero_chunk_hash, BlockManifest, Manifest, RangeSource,
    CHUNK_RECORD_LEN, MANIFEST_VERSION_BITMAP, MANIFEST_VERSION_FC, MANIFEST_VERSION_FC_SPARSE,
    MMAN_TAG, MTAIL_TAG, PAGE_SIZE, THINT_TAG,
};
use agentvfs::memsnap_fc::{join_firecracker, split_firecracker, split_firecracker_incremental, FC_BLOCK_NAME};
use agentvfs::ingest::ingest_v2;
use agentvfs::object_store::{ObjectStore, CHUNK_SIZE};
use agentvfs::pack_store::MemStore;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::WorkingTree;

// -- synthetic mem-file builders ----------------------------------------------

const VMSTATE: &[u8] = b"firecracker vmstate bytes with an embedded DEVICE_STATE blob";

fn fs_root() -> Hash {
    object_hash(b"blob", b"phase9d-test-root")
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

/// A sparse mem file of `pages` 4 KiB slots: holes everywhere except the
/// (slot, fill) writes. Mirrors a Firecracker mem file (set_len-sized;
/// holes and written zeros both read as zero).
fn mem_file(dir: &std::path::Path, name: &str, pages: u64, writes: &[(u64, u8)]) -> std::path::PathBuf {
    let path = dir.join(name);
    let f = std::fs::File::create(&path).expect("create mem file");
    f.set_len(pages * PAGE_SIZE).expect("set_len");
    for (slot, fill) in writes {
        f.write_all_at(&[*fill; PAGE_SIZE as usize], slot * PAGE_SIZE)
            .expect("write page");
    }
    path
}

fn fc_split(dir: &std::path::Path, mem_path: &std::path::Path, root: Hash) -> Hash {
    let f = std::fs::File::open(mem_path).expect("open mem file");
    let size = f.metadata().expect("metadata").len();
    let mut r = std::io::BufReader::new(f);
    let mut mem = MemStore::open(dir).expect("MemStore::open");
    split_firecracker(&mut r, size, VMSTATE, root, &mut mem).expect("split")
}

fn fc_join(dir: &std::path::Path, m: &Hash, out_path: &std::path::Path) {
    let mem = MemStore::open(dir).expect("MemStore::open");
    let out = std::fs::File::create(out_path).expect("create out");
    join_firecracker(&mem, m, &out).expect("join");
}

// -- tests --------------------------------------------------------------------

/// Phase 29 rider: `memsnap extract-tail` — the manifest's mtail payload
/// comes back as the vmstate verbatim, so a cross-host child needs only its
/// fetched store to regenerate the snapshot's vmstate file.
#[test]
fn extract_tail_returns_the_vmstate_verbatim() {
    let (dir, _fs) = store();
    let root = fs_root();
    let path = mem_file(dir.path(), "mem1", 4, &[(1, 0xAB)]);
    let m = fc_split(dir.path(), &path, root);
    let mem = MemStore::open(dir.path()).expect("MemStore::open");
    let tail = extract_tail(&mem, &m).expect("extract_tail");
    assert_eq!(tail, VMSTATE);
    // An unknown manifest hash is loud, never an empty file.
    assert!(extract_tail(&mem, &ZERO_HASH).is_err());
}

#[test]
fn round_trip_patterns_zeros_and_holes() {
    let (dir, _fs) = store();
    let root = fs_root();
    // 32 pages: patterns at 0/3/17/31, a physically-written zero page at 5
    // (Full snapshots contain those), holes elsewhere (Diff/unplugged).
    let path = mem_file(
        dir.path(),
        "mem1",
        32,
        &[(0, 0x11), (3, 0x33), (5, 0x00), (17, 0x77), (31, 0xEE)],
    );
    let m1 = fc_split(dir.path(), &path, root);

    // Manifest contents: FC form, geometry, pairing, vmstate verbatim.
    let mem = MemStore::open(dir.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");
    assert_eq!(m.version, MANIFEST_VERSION_FC);
    assert!(m.prefix.is_empty(), "firecracker manifests have no stream prefix");
    assert_eq!(m.blocks.len(), 1);
    assert_eq!(m.blocks[0].name, FC_BLOCK_NAME);
    assert_eq!(m.blocks[0].used_length, 32 * PAGE_SIZE);
    let slots = &m.blocks[0].page_hashes;
    assert_eq!(slots.len(), 32);
    assert_eq!(slots[1], zero_chunk_hash(), "hole slot");
    assert_eq!(slots[5], zero_chunk_hash(), "written zeros collapse identically");
    assert_ne!(slots[0], slots[3], "distinct patterns get distinct chunks");
    assert_eq!(m.fs_root, root);
    assert!(m.branch.is_empty());
    let tbody = mem.read_record(MTAIL_TAG, &m.tail_hash).expect("vmstate record");
    assert_eq!(&tbody[..8], &(VMSTATE.len() as u64).to_le_bytes());
    assert_eq!(&tbody[8..], VMSTATE, "vmstate carried verbatim");

    // join regenerates a byte-equivalent mem file (holes read as zero).
    let out = dir.path().join("mem1.regen");
    fc_join(dir.path(), &m1, &out);
    assert_eq!(
        std::fs::read(&out).expect("regen bytes"),
        std::fs::read(&path).expect("original bytes"),
        "regenerated mem file reads back the original's bytes"
    );

    // The regenerated file re-splits to the identical manifest.
    assert_eq!(fc_split(dir.path(), &out, root), m1, "split(join(x)) == split(x)");
}

#[test]
fn zero_collapse_growth_is_much_smaller_than_the_file() {
    let (dir, _fs) = store();
    // 8 MiB (2048 pages), all holes but 4 pattern pages.
    let path = mem_file(
        dir.path(),
        "mem-big",
        2048,
        &[(7, 0xA7), (1000, 0xB0), (2047, 0xC7), (512, 0xD5)],
    );
    fc_split(dir.path(), &path, fs_root());
    let grown = MemStore::open(dir.path()).expect("reopen").mem_len();
    // 4 chunks + the zero chunk + manifest (256 B bitmap + 4 hashes) +
    // vmstate record — kilobytes, not megabytes.
    assert!(
        grown < 100_000,
        "8 MiB of mostly-zero RAM split into {grown} bytes of mem.pack"
    );
}

#[test]
fn incremental_split_stores_only_novel_pages() {
    // p117: the growth arithmetic below is in PLAIN record bytes. Pin plain.
    let (dir, _fs) = store_plain();
    let root = fs_root();
    let writes: Vec<(u64, u8)> = (0..8u64).map(|i| (i, 0x10 + i as u8)).collect();
    let path = mem_file(dir.path(), "mem-inc", 64, &writes);
    fc_split(dir.path(), &path, root);
    let len1 = MemStore::open(dir.path()).expect("reopen").mem_len();
    let meta1 = std::fs::metadata(dir.path().join("meta.log"))
        .expect("meta.log")
        .len();

    // Second snapshot: two pages changed (8 KiB of dirt — well under the
    // gate's 1 MiB dirtying). Same vmstate, so the mtail record dedups.
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open for dirty");
    f.write_all_at(&[0xE2; PAGE_SIZE as usize], 2 * PAGE_SIZE)
        .expect("dirty page 2");
    f.write_all_at(&[0xE5; PAGE_SIZE as usize], 5 * PAGE_SIZE)
        .expect("dirty page 5");
    drop(f);
    let m2 = fc_split(dir.path(), &path, root);

    let mem = MemStore::open(dir.path()).expect("reopen");
    let len2 = mem.mem_len();
    let meta2 = std::fs::metadata(dir.path().join("meta.log"))
        .expect("meta.log")
        .len();
    // mem.pack grows by the two novel chunks + the new manifest; meta.log by
    // the three IndexMem envelopes. Nothing else — not a second snapshot.
    let chunk_rec = 16 + (1 + 5 + 8 + PAGE_SIZE); // record: overhead + tag+body
    let mman_body = mem.read_record(MMAN_TAG, &m2).expect("mman 2");
    let mman_rec = 16 + (1 + 4 + mman_body.len() as u64);
    assert_eq!(len2 - len1, 2 * chunk_rec + mman_rec);
    assert_eq!(meta2 - meta1, 3 * (13 + 48));
}

// -- Phase 9d incremental: dirty-range-driven split of Diff mem files ------------

fn fc_split_inc(
    dir: &std::path::Path,
    mem_path: &std::path::Path,
    root: Hash,
    threads: usize,
    parent: Option<&Hash>,
) -> Hash {
    let f = std::fs::File::open(mem_path).expect("open mem file");
    let size = f.metadata().expect("metadata").len();
    let mut mem = MemStore::open(dir).expect("MemStore::open");
    split_firecracker_incremental(&f, size, VMSTATE, root, &mut mem, threads, parent)
        .expect("incremental split")
}

/// The incremental split of a Diff mem file against its parent produces the
/// manifest a FULL split of the merged memory contents produces — the
/// restore side never needs the raw diff.
#[test]
fn incremental_split_matches_full_split_of_merged_content() {
    let (dir, _fs) = store();
    let root = fs_root();
    // 64-page base: pattern pages at 0/3/6/9/12/15, holes elsewhere.
    let base = mem_file(
        dir.path(),
        "mem-base",
        64,
        &[(0, 0x10), (3, 0x11), (6, 0x12), (9, 0x13), (12, 0x14), (15, 0x15)],
    );
    let m1 = fc_split(dir.path(), &base, root);

    // The Diff (sparse — only present pages are pwritten): slot 3 changes,
    // slot 20 turns non-zero, slot 6 is dirtied back to all zeros, slot 9
    // is re-written with UNCHANGED content (Firecracker marks written pages
    // dirty regardless of content).
    let diff = mem_file(
        dir.path(),
        "mem-diff",
        64,
        &[(3, 0xD3), (6, 0x00), (9, 0x13), (20, 0xD4)],
    );
    let m_inc = fc_split_inc(dir.path(), &diff, root, 1, Some(&m1));

    // The merged contents = the base with the diff applied (slot 6's zeros
    // may be a written page or a hole — both collapse); a full split of it
    // is the reference manifest. The sparse Diff's body is v4 — byte-
    // different from the full by construction — so the equality claim is
    // the RESOLVED dense form: it must re-encode to the full's exact v3
    // body.
    let merged = mem_file(
        dir.path(),
        "mem-merged",
        64,
        &[(0, 0x10), (3, 0xD3), (9, 0x13), (12, 0x14), (15, 0x15), (20, 0xD4)],
    );
    let m_expect = fc_split(dir.path(), &merged, root);
    {
        let mem = MemStore::open(dir.path()).expect("reopen");
        assert_ne!(m_inc, m_expect, "v4 Diff bytes differ from the dense full");
        let resolved = load_manifest(&mem, &m_inc).expect("resolve");
        assert_eq!(
            encode_manifest(&resolved).expect("re-encode"),
            mem.read_record(MMAN_TAG, &m_expect).expect("full mman"),
            "incremental(diff, parent) resolves to full(merged contents)"
        );
        let head = manifest_head(&mem, &m_inc).expect("head");
        assert_eq!(head.version, MANIFEST_VERSION_FC_SPARSE);
        assert_eq!(head.depth, 1);
        assert_eq!(head.parent, Some(m1));
    }

    // Slot-level: the zero-dirtied page overrides its non-zero parent entry
    // with the zero chunk; the unchanged-but-present page keeps the parent's
    // chunk hash; holes inherit both ways.
    let mem = MemStore::open(dir.path()).expect("reopen");
    let pm = load_manifest(&mem, &m1).expect("parent");
    let im = load_manifest(&mem, &m_inc).expect("inc resolved");
    assert_ne!(pm.blocks[0].page_hashes[6], zero_chunk_hash());
    assert_eq!(im.blocks[0].page_hashes[6], zero_chunk_hash(), "zero-dirtied slot");
    assert_eq!(
        im.blocks[0].page_hashes[9],
        pm.blocks[0].page_hashes[9],
        "unchanged content, same chunk"
    );
    assert_eq!(
        im.blocks[0].page_hashes[12],
        pm.blocks[0].page_hashes[12],
        "hole inherits a non-zero chunk"
    );
    assert_eq!(im.blocks[0].page_hashes[1], zero_chunk_hash(), "hole over a hole stays zero");
    // and the unchanged-but-PRESENT slot 9 is RECORDED in the v4 body, not
    // silently absent
    {
        let body = mem.read_record(MMAN_TAG, &m_inc).expect("v4 body");
        let sp = decode_sparse_manifest(&body).expect("decode v4");
        assert!(
            sp.block
                .nonzero_runs
                .iter()
                .any(|r| r.start <= 9 && 9 < r.start + r.len),
            "the dedup-hit present slot must be recorded"
        );
    }

    // The hash-pool path (--hash-threads >= 2) produces the identical
    // manifest.
    assert_eq!(
        fc_split_inc(dir.path(), &diff, root, 4, Some(&m1)),
        m_inc,
        "hash pool: same manifest at any width"
    );
}

/// Byte accounting: the incremental split stores only the diff's novel
/// pages — a present page whose content already exists in the store (its
/// own parent slot's content, or any other page's) dedups through the chunk
/// index and appends nothing.
#[test]
fn incremental_split_stores_only_novel_dirty_pages() {
    // p117: the growth arithmetic below is in PLAIN record bytes. Pin plain.
    let (dir, _fs) = store_plain();
    let root = fs_root();
    let writes: Vec<(u64, u8)> = (0..8u64).map(|i| (i, 0x10 + i as u8)).collect();
    let base = mem_file(dir.path(), "mem-inc-base", 64, &writes);
    let m1 = fc_split(dir.path(), &base, root);
    let len1 = MemStore::open(dir.path()).expect("reopen").mem_len();
    let meta1 = std::fs::metadata(dir.path().join("meta.log"))
        .expect("meta.log")
        .len();

    // The Diff: two novel pages (40/41), one page re-written with its own
    // unchanged content (3 -> 0x13), one page duplicating another slot's
    // content (42 = slot 0's 0x10), one page dirtied back to zeros (2).
    let diff = mem_file(
        dir.path(),
        "mem-inc-diff",
        64,
        &[(2, 0x00), (3, 0x13), (40, 0xE0), (41, 0xE1), (42, 0x10)],
    );
    let m2 = fc_split_inc(dir.path(), &diff, root, 1, Some(&m1));

    let mem = MemStore::open(dir.path()).expect("reopen");
    let len2 = mem.mem_len();
    let meta2 = std::fs::metadata(dir.path().join("meta.log"))
        .expect("meta.log")
        .len();
    // mem.pack grows by the two novel chunks + the new manifest; meta.log by
    // the three IndexMem envelopes. The deduped pages and the (unchanged)
    // vmstate's mtail record append nothing.
    let chunk_rec = 16 + (1 + 5 + 8 + PAGE_SIZE); // record: overhead + tag+body
    let mman_body = mem.read_record(MMAN_TAG, &m2).expect("mman 2");
    let mman_rec = 16 + (1 + 4 + mman_body.len() as u64);
    assert_eq!(len2 - len1, 2 * chunk_rec + mman_rec);
    assert_eq!(meta2 - meta1, 3 * (13 + 48));

    let im = load_manifest(&mem, &m2).expect("resolve inc");
    let pm = load_manifest(&mem, &m1).expect("parent");
    assert_eq!(im.blocks[0].page_hashes[2], zero_chunk_hash(), "zero-dirtied slot");
    assert_eq!(
        im.blocks[0].page_hashes[3],
        pm.blocks[0].page_hashes[3],
        "unchanged content dedups against its own parent slot"
    );
    assert_eq!(
        im.blocks[0].page_hashes[42],
        pm.blocks[0].page_hashes[0],
        "content duplicates another slot's chunk"
    );
    assert_ne!(
        im.blocks[0].page_hashes[40],
        pm.blocks[0].page_hashes[40],
        "novel page over an inherited hole"
    );
}

/// The parent must be a Firecracker manifest of exactly this mem file's
/// page space — anything else is a loud error, never a mis-split.
#[test]
fn incremental_split_rejects_a_mismatched_parent() {
    let (dir, _fs) = store();
    let root = fs_root();
    let diff = mem_file(dir.path(), "mem-rej-diff", 64, &[(7, 0x77)]);
    let f = std::fs::File::open(&diff).expect("open");
    let size = f.metadata().expect("metadata").len();
    let mut mem = MemStore::open(dir.path()).expect("open");

    // Parent over a different page count.
    let small = mem_file(dir.path(), "mem-small", 32, &[(1, 0x5A)]);
    let m_small = fc_split(dir.path(), &small, root);
    assert!(
        split_firecracker_incremental(&f, size, VMSTATE, root, &mut mem, 1, Some(&m_small)).is_err(),
        "parent page-space mismatch"
    );

    // A QEMU manifest is not a parent.
    let qemu_manifest = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: qemu_prefix(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: b"pc.ram".to_vec(),
            used_length: 64 * PAGE_SIZE,
            page_hashes: vec![zero_chunk_hash(); 64],
        }],
        tail_hash: ZERO_HASH,
        branch: String::new(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&qemu_manifest).expect("encode qemu manifest");
    let mq = mem.write_record(MMAN_TAG, &mbody).expect("write mman");
    assert!(
        split_firecracker_incremental(&f, size, VMSTATE, root, &mut mem, 1, Some(&mq)).is_err(),
        "a QEMU manifest is not an incremental parent"
    );

    // An absent manifest is not a parent either.
    let bogus = object_hash(b"mman", b"not a snapshot");
    assert!(
        split_firecracker_incremental(&f, size, VMSTATE, root, &mut mem, 1, Some(&bogus)).is_err(),
        "absent parent"
    );

    // A mem file shorter than its declared size fails as in the full split.
    assert!(
        split_firecracker_incremental(&f, size + PAGE_SIZE, VMSTATE, root, &mut mem, 1, None).is_err(),
        "mem file shorter than its declared size"
    );
}

/// --incremental without a parent is a full split (holes are zero pages)
/// with the hole reads skipped — a byte-identical manifest.
#[test]
fn incremental_split_without_a_parent_is_a_full_split() {
    let (dir, _fs) = store();
    let root = fs_root();
    let path = mem_file(dir.path(), "mem-nopar", 64, &[(0, 0x11), (5, 0x55), (63, 0xEE)]);
    let m_full = fc_split(dir.path(), &path, root);
    assert_eq!(
        fc_split_inc(dir.path(), &path, root, 1, None),
        m_full,
        "parentless incremental == full split"
    );
    // A fully-sparse file (an empty Diff) is all holes either way.
    let sparse = mem_file(dir.path(), "mem-empty", 64, &[]);
    assert_eq!(
        fc_split_inc(dir.path(), &sparse, root, 1, None),
        fc_split(dir.path(), &sparse, root),
        "no present extents at all"
    );
}

#[test]
fn reject_bad_inputs_loudly() {
    let (dir, _fs) = store();
    let root = fs_root();
    let page = [0x42u8; PAGE_SIZE as usize];

    // Wrong sizes.
    let mut mem = MemStore::open(dir.path()).expect("open");
    let mut c = std::io::Cursor::new(&page);
    assert!(
        split_firecracker(&mut c, PAGE_SIZE + 1, VMSTATE, root, &mut mem).is_err(),
        "size not a page multiple"
    );
    let mut c = std::io::Cursor::new(&page);
    assert!(
        split_firecracker(&mut c, 0, VMSTATE, root, &mut mem).is_err(),
        "zero-size mem file"
    );
    let mut c = std::io::Cursor::new(&page);
    assert!(
        split_firecracker(&mut c, PAGE_SIZE, &[], root, &mut mem).is_err(),
        "empty vmstate"
    );
    let mut c = std::io::Cursor::new(&page);
    assert!(
        split_firecracker(&mut c, 2 * PAGE_SIZE, VMSTATE, root, &mut mem).is_err(),
        "mem data shorter than the declared size"
    );

    // A real split for the join-side rejections.
    let path = mem_file(dir.path(), "mem-rej", 4, &[(1, 0x5A)]);
    let mfc = fc_split(dir.path(), &path, root);

    // A QEMU manifest is not a Firecracker join input (and vice versa).
    let qemu_manifest = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: qemu_prefix(),
        section_id: 3,
        instance_id: 0,
        version_id: 4,
        blocks: vec![BlockManifest {
            name: b"pc.ram".to_vec(),
            used_length: PAGE_SIZE,
            page_hashes: vec![zero_chunk_hash()],
        }],
        tail_hash: ZERO_HASH,
        branch: String::new(),
        fs_root: ZERO_HASH,
    };
    let mbody = encode_manifest(&qemu_manifest).expect("encode qemu manifest");
    let mut memw = MemStore::open(dir.path()).expect("open");
    let mq = memw.write_record(MMAN_TAG, &mbody).expect("write mman");
    memw.commit().expect("commit");
    let mem = MemStore::open(dir.path()).expect("reopen");

    let out = dir.path().join("rej.out");
    let f = std::fs::File::create(&out).expect("create");
    assert!(
        join_firecracker(&mem, &mq, &f).is_err(),
        "firecracker join must refuse a QEMU manifest"
    );
    let mut sink = Vec::new();
    assert!(
        join_stream(&mem, &mfc, &mut sink).is_err(),
        "QEMU join must refuse a firecracker manifest"
    );
    // Missing manifest.
    let bogus = object_hash(b"mman", b"not a snapshot");
    assert!(join_firecracker(&mem, &bogus, &f).is_err(), "absent manifest");

    // Corrupt manifests: an FC manifest with a stream prefix is refused on
    // encode AND on decode (hand-patched body); truncated/trailing bodies
    // fail strict decode.
    let fc_manifest = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        ..qemu_manifest
    };
    assert!(
        encode_manifest(&Manifest {
            prefix: qemu_prefix(),
            ..fc_manifest.clone()
        })
        .is_err(),
        "encode refuses an FC manifest with a prefix"
    );
    let body = encode_manifest(&fc_manifest).expect("encode FC");
    assert_eq!(decode_manifest(&body).expect("decode FC").version, MANIFEST_VERSION_FC);
    let mut with_prefix = body.clone();
    with_prefix[8..12].copy_from_slice(&8u32.to_le_bytes()); // prefix_len := 8
    let mut tail = with_prefix.split_off(12);
    with_prefix.extend_from_slice(&[0u8; 8]);
    with_prefix.append(&mut tail);
    assert!(
        decode_manifest(&with_prefix).is_err(),
        "decode refuses an FC manifest with a prefix"
    );
    assert!(decode_manifest(&body[..body.len() - 1]).is_err(), "truncated");
    let mut trailing = body.clone();
    trailing.push(0);
    assert!(decode_manifest(&trailing).is_err(), "trailing bytes");
}

#[test]
fn qemu_and_firecracker_snapshots_coexist_in_one_store() {
    let (dir, _fs) = store();
    let root = fs_root();

    // A minimal QEMU 8.2.2 stream whose one page has the same content as a
    // Firecracker page below: the shared chunk record must dedup across
    // formats (identical pages are identical chunks store-wide).
    let stream = qemu_stream(&root);
    let mut mem = MemStore::open(dir.path()).expect("open");
    let mq = split_stream(&mut std::io::Cursor::new(&stream), &mut mem).expect("qemu split");

    let path = mem_file(dir.path(), "mem-co", 8, &[(0, 0xC0), (4, 0x5A)]);
    let mfc = fc_split(dir.path(), &path, root);
    assert_ne!(mq, mfc);

    let mem = MemStore::open(dir.path()).expect("reopen");
    // Both manifests resolve and decode to their own forms.
    let dq = decode_manifest(&mem.read_record(MMAN_TAG, &mq).expect("qemu mman")).expect("decode qemu");
    let dfc = decode_manifest(&mem.read_record(MMAN_TAG, &mfc).expect("fc mman")).expect("decode fc");
    assert_eq!(dq.version, MANIFEST_VERSION_BITMAP);
    assert_eq!(dfc.version, MANIFEST_VERSION_FC);
    // The 0x5A page appears in both snapshots as the same chunk hash.
    assert_eq!(dq.blocks[0].page_hashes[0], dfc.blocks[0].page_hashes[4]);
    // The zero chunk is one shared record named by both formats' zero slots.
    assert_eq!(dq.blocks[0].page_hashes[1], zero_chunk_hash());
    assert_eq!(dfc.blocks[0].page_hashes[1], zero_chunk_hash());

    // Both joins work out of the same store.
    let mut regen_stream = Vec::new();
    join_stream(&mem, &mq, &mut regen_stream).expect("qemu join");
    let out = dir.path().join("mem-co.regen");
    fc_join(dir.path(), &mfc, &out);
    assert_eq!(
        std::fs::read(&out).expect("regen bytes"),
        std::fs::read(&path).expect("original bytes")
    );
}

// -- Phase 9e: export → fetch → join round-trip on an FC manifest ----------------

fn artifact_name(m: &Hash) -> String {
    format!("snap-{}", hash_to_hex(m))
}

fn target_store() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    dir
}

/// FS-backed RangeSource with call accounting (the 9.5 tests' shape).
struct FsSource {
    root: std::path::PathBuf,
    range_calls: std::cell::Cell<usize>,
}

impl RangeSource for FsSource {
    fn get_all(&self, path: &str) -> agentvfs::Result<Vec<u8>> {
        Ok(std::fs::read(self.root.join(path))?)
    }
    fn get_range(&self, path: &str, offset: u64, len: u64) -> agentvfs::Result<Vec<u8>> {
        self.range_calls.set(self.range_calls.get() + 1);
        let f = std::fs::File::open(self.root.join(path))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }
}

/// The deferred split/join-author's test: the 9.5 artifact machinery
/// (records, not stream formats) applies to a v3 FC manifest unchanged —
/// export the FC snapshot, fetch it into an empty store through a
/// RangeSource, and join_firecracker regenerates the original mem file.
#[test]
fn export_fetch_join_round_trip_on_an_fc_manifest() {
    // p117: the artifact arithmetic below is the v1 (plain-record) layout.
    let (origin, _fs) = store_plain();
    let root = fs_root();
    // 32 pages: 4 distinct non-zero chunks + one written-zero page
    // (collapses) + holes.
    let path = mem_file(
        origin.path(),
        "mem-x",
        32,
        &[(0, 0x11), (3, 0x33), (5, 0x00), (17, 0x77), (31, 0xEE)],
    );
    let m1 = fc_split(origin.path(), &path, root);

    let mem = MemStore::open(origin.path()).expect("origin reopen");
    let mut f = std::io::BufWriter::new(
        std::fs::File::create(origin.path().join(artifact_name(&m1))).expect("create artifact"),
    );
    let exported = export_artifact(&mem, &m1, &mut f).expect("export");
    drop(f);
    // A v3 source is a pass-through: the artifact's manifest hash IS the
    // source's (the explicit contract the v4 expansion deviates from).
    assert_eq!(exported.manifest, m1);
    // mman + mtail + 4 distinct chunk records (the artifact's arithmetic).
    let mbody = mem.read_record(MMAN_TAG, &m1).expect("mman");
    let m = decode_manifest(&mbody).expect("decode");
    let tbody = mem.read_record(MTAIL_TAG, &m.tail_hash).expect("mtail");
    let expect_len = (16 + 1 + 4 + mbody.len()) + (16 + 1 + 5 + tbody.len())
        + 4 * CHUNK_RECORD_LEN as usize;
    assert_eq!(exported.bytes as usize, expect_len);

    // Cold fetch into an empty target store.
    let target = target_store();
    let mut tmem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: std::cell::Cell::new(0),
    };
    let stats = fetch_snapshot(&m1, &artifact_name(&m1), &src, &mut tmem).expect("cold fetch");
    assert_eq!(stats.records_fetched, 6, "mman + mtail + 4 chunks");
    assert_eq!(stats.already_present, 0);
    // prefix probes (hdr, mman, hdr, mtail) + ONE coalesced chunk run.
    assert_eq!(src.range_calls.get(), 5, "cold fetch must coalesce");

    // join_firecracker from the fetched store reproduces the original mem
    // file byte-for-byte (the deferred round-trip claim).
    let out = target.path().join("mem-x.regen");
    fc_join(target.path(), &m1, &out);
    assert_eq!(
        std::fs::read(&out).expect("regen bytes"),
        std::fs::read(&path).expect("original bytes"),
        "fetched FC snapshot joins byte-equivalently"
    );

    // Warm fetch: every record already present, zero network moves.
    let stats2 = fetch_snapshot(&m1, &artifact_name(&m1), &src, &mut tmem).expect("warm fetch");
    assert_eq!(stats2.records_fetched, 0);
    assert_eq!(stats2.already_present, 6);
}

/// The v4 (sparse firecracker Diff) cross-host contract: export resolves
/// the chain into the existing self-contained dense-v3 artifact whose
/// manifest hash DIFFERS from the source mhash (the explicit deviation the
/// calling scripts must thread); fetch adopts under the ARTIFACT hash; and
/// join from the fetched store regenerates the merged mem file
/// byte-equivalently. A source-side identity (the vmstate's pairing, the
/// lineage) keeps the source hash; artifact filenames, fetch URLs and
/// adoption use the exported one.
#[test]
fn export_v4_resolves_to_a_dense_v3_artifact_and_fetch_adopts_the_artifact_hash() {
    let (origin, _fs) = store_plain();
    let root = fs_root();
    // Base full: pattern pages, holes elsewhere.
    let base = mem_file(
        origin.path(),
        "mem-v4-base",
        64,
        &[(0, 0x10), (3, 0x11), (6, 0x12), (9, 0x13)],
    );
    let m_full = fc_split(origin.path(), &base, root);
    // One sparse Diff over it: novel slot 20, zero-dirtied slot 3, dedup-
    // hit slot 0 (re-written unchanged).
    let diff = mem_file(
        origin.path(),
        "mem-v4-diff",
        64,
        &[(0, 0x10), (3, 0x00), (20, 0xD4)],
    );
    let m_diff = fc_split_inc(origin.path(), &diff, root, 1, Some(&m_full));

    // Export the v4 Diff: the artifact is the dense v3 form under a NEW
    // hash.
    let mut mem = MemStore::open(origin.path()).expect("origin reopen");
    let art_name = format!("snap-{m_diff}");
    let mut f = std::io::BufWriter::new(
        std::fs::File::create(origin.path().join(&art_name)).expect("create artifact"),
    );
    let exported = export_artifact(&mem, &m_diff, &mut f).expect("export v4");
    drop(f);
    assert_ne!(
        exported.manifest, m_diff,
        "the artifact's manifest hash must differ from the source v4 mhash"
    );
    assert_eq!(
        exported.manifest,
        object_hash(
            b"mman",
            &encode_manifest(&load_manifest(&mem, &m_diff).expect("resolve")).expect("encode")
        ),
        "the artifact hash is the dense v3 body's identity"
    );
    // The same canonical identity carries touched-set hints across the v4
    // source and its expanded artifact.
    let resolved = load_manifest(&mem, &m_diff).expect("resolve for thint");
    assert_eq!(manifest_content_hash(&resolved).expect("canonical"), exported.manifest);
    let hint_body = encode_thint(&exported.manifest, &resolved, &[vec![0u8; 8]]).expect("thint");
    let hint = mem.write_record(THINT_TAG, &hint_body).expect("write thint");
    load_thint(&mem, &hint, &exported.manifest, &resolved).expect("canonical thint");
    // The dense body resolves to the same page map the source's chain does.
    {
        let art_body = std::fs::read(origin.path().join(&art_name)).expect("artifact bytes");
        // v1 artifact: AVD1 frame, then the mman record body.
        assert_eq!(&art_body[..4], b"AVD1", "v1 artifact frame");
    }

    // Cold fetch under the ARTIFACT hash (what a calling script must
    // thread into the fetch URL and adoption); fetching under the SOURCE
    // hash would fail the mman identity check loudly.
    let target = target_store();
    let mut tmem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: std::cell::Cell::new(0),
    };
    let stats =
        fetch_snapshot(&exported.manifest, &art_name, &src, &mut tmem).expect("cold fetch");
    assert_eq!(stats.records_fetched, 6, "mman + mtail + 4 chunks (5,6,9,20)");
    assert!(tmem.read_record(MMAN_TAG, &exported.manifest).is_ok());
    assert!(
        tmem.read_record(MMAN_TAG, &m_diff).is_err(),
        "the target never learns the source-side v4 body"
    );
    let wrong = fetch_snapshot(&m_diff, &art_name, &src, &mut tmem);
    assert!(
        wrong.is_err(),
        "fetching the same artifact under the SOURCE hash must fail the identity check"
    );

    // join from the fetched store reproduces the merged contents.
    let merged = mem_file(
        target.path(),
        "mem-v4-merged",
        64,
        &[(0, 0x10), (3, 0x00), (6, 0x12), (9, 0x13), (20, 0xD4)],
    );
    let out = target.path().join("mem-v4.regen");
    fc_join(target.path(), &exported.manifest, &out);
    assert_eq!(
        std::fs::read(&out).expect("regen bytes"),
        std::fs::read(&merged).expect("merged bytes"),
        "the fetched dense artifact joins byte-equivalently"
    );
}

// -- Phase 20 §20-S2: artifact-v2 (verbatim c-records + lengths table) --------

use agentvfs::memsnap::{fetch_prefix, ARTIFACT_V2_MAGIC};
use agentvfs::memserve::{ChunkSource, FetchingChunks, ServeFetchStats};

/// A v3 (compressed) store root: the version file is pre-seeded — the
/// `AGENTVFS_STORE_ZSTD` env is NOT set (lib tests share one process; the
/// env would race). The v3 version is what makes `MemStore::compressed()`
/// true.
fn v3_store_root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"3\n").expect("version");
    dir
}

/// Origin: a v3 store holding a small FC snapshot, its v2 artifact built
/// and published as a file. Returns (origin dir, source mem file,
/// manifest, artifact bytes).
fn v2_artifact_fixture() -> (tempfile::TempDir, std::path::PathBuf, Hash, Vec<u8>) {
    let origin = v3_store_root();
    let root = fs_root();
    // 32 pages: 4 distinct non-zero chunks + one written-zero page
    // (collapses) + holes.
    let path = mem_file(
        origin.path(),
        "mem-v2",
        32,
        &[(0, 0x11), (3, 0x33), (5, 0x00), (17, 0x77), (31, 0xEE)],
    );
    let m1 = fc_split(origin.path(), &path, root);
    let mem = MemStore::open(origin.path()).expect("origin reopen");
    let mut bytes = Vec::new();
    export_artifact(&mem, &m1, &mut bytes).expect("v2 export");
    std::fs::write(origin.path().join(artifact_name(&m1)), &bytes).expect("publish artifact");
    (origin, path, m1, bytes)
}

/// A record's total wire length from its "AVD1" header at `off`.
fn rec_len_at(bytes: &[u8], off: usize) -> usize {
    assert_eq!(&bytes[off..off + 4], b"AVD1");
    16 + u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize
}

#[test]
fn artifact_v2_round_trip_on_a_v3_store() {
    let (origin, path, m1, v2_bytes) = v2_artifact_fixture();

    // --- layout: magic ‖ mman ‖ mtail ‖ le32 count ‖ lens ‖ chunk records.
    assert_eq!(&v2_bytes[..8], ARTIFACT_V2_MAGIC, "v2 artifacts lead with the magic");
    let mman_len = rec_len_at(&v2_bytes, 8);
    let mtail_len = rec_len_at(&v2_bytes, 8 + mman_len);
    let table_off = 8 + mman_len + mtail_len;
    let count = u32::from_le_bytes(v2_bytes[table_off..table_off + 4].try_into().unwrap());
    assert_eq!(count, 4, "four distinct non-zero chunks");
    let mut lens = Vec::new();
    for i in 0..count as usize {
        let o = table_off + 4 + i * 4;
        lens.push(u32::from_le_bytes(v2_bytes[o..o + 4].try_into().unwrap()) as usize);
    }
    assert!(
        lens.iter().all(|&l| l < CHUNK_RECORD_LEN as usize),
        "every c-record beats its 4 KiB plaintext record: {lens:?}"
    );
    let area_off = table_off + 4 + 4 * count as usize;
    assert_eq!(v2_bytes.len(), area_off + lens.iter().sum::<usize>());
    let (tag, _) =
        agentvfs::pack_store::parse_mem_record(&v2_bytes[area_off..area_off + lens[0]])
            .expect("first chunk record");
    assert_eq!(tag, b"cchunk", "chunk records ship verbatim (compressed)");

    // --- v1 is unchanged: the same manifest exported from a plain store
    //     stays today's byte shape (no magic; first record frames "AVD1"),
    //     and the v2 artifact is the smaller one.
    let (plain_dir, _fs) = store_plain();
    let m1_plain = fc_split(plain_dir.path(), &path, fs_root());
    assert_eq!(m1_plain, m1, "content identity is store-encoding-independent");
    let plain_mem = MemStore::open(plain_dir.path()).expect("plain reopen");
    let mut v1_bytes = Vec::new();
    export_artifact(&plain_mem, &m1, &mut v1_bytes).expect("v1 export");
    assert_eq!(&v1_bytes[..4], b"AVD1", "v1 leads with the mman record frame");
    assert_ne!(&v1_bytes[..8], ARTIFACT_V2_MAGIC, "no v2 magic");
    assert!(
        v2_bytes.len() < v1_bytes.len(),
        "the wire bytes move: v2 {} < v1 {}",
        v2_bytes.len(),
        v1_bytes.len()
    );

    // --- fetch_snapshot into a fresh v3 target: stats reflect the
    //     compressed wire bytes.
    let art = artifact_name(&m1);
    let target = v3_store_root();
    let mut tmem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: std::cell::Cell::new(0),
    };
    let stats = fetch_snapshot(&m1, &art, &src, &mut tmem).expect("cold v2 fetch");
    assert_eq!(stats.records_fetched, 6, "mman + mtail + 4 chunks");
    assert_eq!(stats.already_present, 0);
    // magic probe, mman hdr, mman, mtail hdr, (mtail + table), chunk area.
    assert_eq!(src.range_calls.get(), 6, "v2 prefix + ONE coalesced chunk run");
    assert_eq!(
        stats.bytes_fetched,
        v2_bytes.len() as u64 + 16,
        "the artifact's compressed bytes + 3 tiny header probes"
    );

    // join_firecracker from the fetched store reproduces the source pages.
    let out = target.path().join("mem-v2.regen");
    fc_join(target.path(), &m1, &out);
    assert_eq!(
        std::fs::read(&out).expect("regen bytes"),
        std::fs::read(&path).expect("original bytes"),
        "fetched v2 snapshot joins byte-equivalently"
    );

    // --- serve via FetchingChunks: the miss path faults the first record
    //     in, prefetch_runs warms the rest, every chunk then resolves.
    let target2 = v3_store_root();
    let mut tmem2 = MemStore::open(target2.path()).expect("target2 open");
    let src2 = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: std::cell::Cell::new(0),
    };
    let (m2, area, pre) = fetch_prefix(&m1, &art, &src2, &mut tmem2).expect("pre-warm");
    assert_eq!(pre.records_fetched, 2, "mman + mtail");
    assert_eq!(area.len(), 4, "the lengths table names the chunk sequence");
    let stats2 = std::sync::Arc::new(ServeFetchStats::default());
    let fc = FetchingChunks::new(
        tmem2,
        src2,
        art,
        &m2,
        area,
        1,
        std::sync::Arc::clone(&stats2),
        Box::new(|_| {}),
    );
    let h0 = m2.blocks[0].page_hashes[0];
    let body = fc.chunk(&h0).expect("miss-path chunk");
    assert_eq!(&body[..8], &PAGE_SIZE.to_le_bytes());
    assert_eq!(body[8], 0x11);
    loop {
        let step = fc.prefetch_runs(1, None).expect("prefetch").expect("a fetching resolver");
        if step.spans == 0 {
            break;
        }
    }
    let (rec, _byt, bat, _ret) = stats2.snapshot();
    assert_eq!((rec, bat), (4, 2), "one miss-path batch + one prefetch span");
    for (slot, fill) in [(0usize, 0x11u8), (3, 0x33), (17, 0x77), (31, 0xEE)] {
        let h = m2.blocks[0].page_hashes[slot];
        let body = fc.chunk(&h).expect("every chunk resolves");
        assert_eq!(body[8], fill, "slot {slot} content");
        assert!(body[8..].iter().all(|&b| b == fill), "slot {slot} page bytes");
    }
}

/// Mixed adoption: a v2 artifact fetched into a PLAIN target store lands
/// as plaintext records — adopt decodes the c-records, verifies the
/// plaintext hash, and the plain target's encode point re-stores plain.
#[test]
fn artifact_v2_fetches_into_a_plain_store_as_plaintext() {
    let (origin, path, m1, _v2_bytes) = v2_artifact_fixture();
    let art = artifact_name(&m1);
    let target = target_store();
    let mut tmem = MemStore::open(target.path()).expect("target open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: std::cell::Cell::new(0),
    };
    let stats = fetch_snapshot(&m1, &art, &src, &mut tmem).expect("mixed fetch");
    assert_eq!(stats.records_fetched, 6, "mman + mtail + 4 chunks");

    // The target stored plaintext records — no cchunk anywhere in mem.pack.
    drop(tmem);
    let pack = std::fs::read(target.path().join("mem.pack")).expect("mem.pack");
    assert!(
        !pack.windows(6).any(|w| w == b"cchunk"),
        "a plain target re-stores decoded plaintext, never c-records"
    );
    // Reads + join work off the plaintext records.
    let out = target.path().join("mem-v2.regen");
    fc_join(target.path(), &m1, &out);
    assert_eq!(
        std::fs::read(&out).expect("regen bytes"),
        std::fs::read(&path).expect("original bytes"),
    );
}

// -- the QEMU side's minimal stream builders (8.2.2 framing) -------------------

/// The real 8.2.2 stream prefix: magic ‖ version ‖ config section (the
/// config section carries NO section header/footer — QEMU special-cases it).
fn qemu_prefix() -> Vec<u8> {
    let machine = b"pc-i440fx-noble-v2";
    let mut s = 0x5145_564du32.to_be_bytes().to_vec();
    s.extend_from_slice(&3u32.to_be_bytes());
    s.push(0x07);
    s.extend_from_slice(&(machine.len() as u32).to_be_bytes());
    s.extend_from_slice(machine);
    s
}

fn qemu_stream(root: &Hash) -> Vec<u8> {
    let mut s = qemu_prefix();
    // ram START: one 2-page block.
    s.push(0x01);
    s.extend_from_slice(&3u32.to_be_bytes());
    s.push(3);
    s.extend_from_slice(b"ram");
    s.extend_from_slice(&0u32.to_be_bytes());
    s.extend_from_slice(&4u32.to_be_bytes());
    s.extend_from_slice(&(2 * PAGE_SIZE | 0x04).to_be_bytes()); // MEM_SIZE
    s.push(6);
    s.extend_from_slice(b"pc.ram");
    s.extend_from_slice(&(2 * PAGE_SIZE).to_be_bytes());
    s.extend_from_slice(&0x10u64.to_be_bytes()); // EOS
    s.push(0x7e);
    s.extend_from_slice(&3u32.to_be_bytes());
    // ram END: page 0 = 0x5A (matches the Firecracker file's page 4), page 1 zero.
    s.push(0x03);
    s.extend_from_slice(&3u32.to_be_bytes());
    s.extend_from_slice(&0x08u64.to_be_bytes()); // PAGE @ off 0
    s.push(6);
    s.extend_from_slice(b"pc.ram");
    s.extend_from_slice(&[0x5A; PAGE_SIZE as usize]);
    s.extend_from_slice(&(PAGE_SIZE | 0x02).to_be_bytes()); // ZERO @ page 1
    s.push(6);
    s.extend_from_slice(b"pc.ram");
    s.push(0x00);
    s.extend_from_slice(&0x10u64.to_be_bytes()); // EOS
    s.push(0x7e);
    s.extend_from_slice(&3u32.to_be_bytes());
    // device tail with the AVFSST01 pairing blob, then EOF.
    let json = format!(
        r#"{{"version":1,"branch":"main","root":"{}","mount_time":1,"table":{{}},"handles":{{}}}}"#,
        hash_to_hex(root)
    );
    s.push(0x04);
    s.extend_from_slice(&7u32.to_be_bytes());
    s.push(14);
    s.extend_from_slice(b"vhost-user-fs0");
    s.extend_from_slice(&0u32.to_be_bytes());
    s.extend_from_slice(&1u32.to_be_bytes());
    s.extend_from_slice(b"AVFSST01");
    s.extend_from_slice(json.as_bytes());
    s.push(0x7e);
    s.extend_from_slice(&7u32.to_be_bytes());
    s.push(0x00); // EOF
    s
}

// -- Phase 23 §5: mixed-version adoption ---------------------------------------

/// One direction of the Phase 23 §5 adopt cell: a `src_ver` store exports
/// its cross-host artifact; a `dst_ver` store fetches and adopts it.
/// Records are key-agnostic on the wire — every record lands under its own
/// key, the manifest's `fs_root` (a mode-derived FS tree key) crosses
/// verbatim, and reads stay byte-identical on both sides. Returns the
/// source's fs_root and the target's own ingest root of the same fixture.
fn mixed_version_adopt_direction(src_ver: &[u8], dst_ver: &[u8]) -> (Hash, Hash) {
    // SOURCE: the version file is pre-seeded (the creation env is not an
    // option — lib tests share one process, the env would race). The FS
    // half ingests a fixture with a chunked blob, so the fs_root the
    // manifest carries is a genuine mode-derived tree key.
    let origin = tempfile::tempdir().expect("tempdir");
    std::fs::write(origin.path().join("version"), src_ver).expect("seed source version");
    let src_store = ObjectStore::new_pack(origin.path());
    src_store.init_layout().expect("source init");
    let src_dir = origin.path().join("src");
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    let big: Vec<u8> = (0..=255u8).cycle().take(CHUNK_SIZE * 2 + 4097).collect();
    std::fs::write(src_dir.join("big.bin"), &big).expect("write big.bin");
    let wt = WorkingTree::new();
    ingest_v2(&src_dir, &src_store, &wt).expect("source ingest");
    let mut written = Vec::new();
    let fs_root = serialize_working_tree_v2(&wt, &src_store, &mut written, None)
        .expect("source serialize");
    // The source tree's entry resolves and reads back byte-identical.
    let rwt = WorkingTree::new();
    rebuild_working_tree(&fs_root, &src_store, &rwt).expect("source rebuild");
    assert_eq!(
        src_store.read_blob(&rwt.lookup(b"/big.bin").expect("source entry").hash).unwrap(),
        big,
        "source read"
    );

    // Mem half: a snapshot carrying that fs_root, exported per the source's
    // OWN mode (compressed source → v2 verbatim-c-record layout, else v1).
    let path = mem_file(
        origin.path(),
        "mem-mv",
        32,
        &[(0, 0x11), (3, 0x33), (5, 0x00), (17, 0x77), (31, 0xEE)],
    );
    let m = fc_split(origin.path(), &path, fs_root);
    let mem = MemStore::open(origin.path()).expect("source mem reopen");
    let mut bytes = Vec::new();
    export_artifact(&mem, &m, &mut bytes).expect("export");
    let compressed_src = src_ver == b"3\n" || src_ver == b"5\n";
    assert_eq!(
        &bytes[..8] == ARTIFACT_V2_MAGIC,
        compressed_src,
        "the artifact layout follows the source store's mode"
    );
    std::fs::write(origin.path().join(artifact_name(&m)), &bytes).expect("publish artifact");

    // TARGET: the other version. Fetch + adopt the whole snapshot.
    let target = tempfile::tempdir().expect("tempdir");
    std::fs::write(target.path().join("version"), dst_ver).expect("seed target version");
    let mut tmem = MemStore::open(target.path()).expect("target mem open");
    let src = FsSource {
        root: origin.path().to_path_buf(),
        range_calls: std::cell::Cell::new(0),
    };
    let stats = fetch_snapshot(&m, &artifact_name(&m), &src, &mut tmem)
        .expect("cross-version fetch");
    assert_eq!(stats.records_fetched, 6, "mman + mtail + 4 chunks adopted");

    // The manifest resolves under its OWN key on the target, and its
    // fs_root — the source's mode-derived tree key — crossed verbatim.
    let tm = decode_manifest(&tmem.read_record(MMAN_TAG, &m).expect("adopted mman"))
        .expect("decode adopted manifest");
    assert_eq!(tm.fs_root, fs_root, "the tree key crosses versions verbatim");

    // Reads stay byte-identical on the target: join reproduces the mem file.
    let out = target.path().join("mem-mv.regen");
    fc_join(target.path(), &m, &out);
    assert_eq!(
        std::fs::read(&out).expect("target regen bytes"),
        std::fs::read(&path).expect("original mem bytes"),
        "adopted snapshot joins byte-equivalently on the other-version target"
    );

    // The target FS store's own tree keeps resolving too: the same fixture
    // ingested under the target's mode reads back the same bytes.
    drop(tmem); // the mem half is quiescent before the FS half opens
    let dst_store = ObjectStore::new_pack(target.path());
    dst_store.init_layout().expect("target init");
    let wt2 = WorkingTree::new();
    ingest_v2(&src_dir, &dst_store, &wt2).expect("target ingest");
    let mut written2 = Vec::new();
    let dst_root = serialize_working_tree_v2(&wt2, &dst_store, &mut written2, None)
        .expect("target serialize");
    let rwt2 = WorkingTree::new();
    rebuild_working_tree(&dst_root, &dst_store, &rwt2).expect("target rebuild");
    assert_eq!(
        dst_store.read_blob(&rwt2.lookup(b"/big.bin").expect("target entry").hash).unwrap(),
        big,
        "target read"
    );
    (fs_root, dst_root)
}

#[test]
fn mixed_version_artifact_adopt_v3_v4_and_back() {
    // Phase 23 §5: cross-host adoption between different-version stores is
    // record-verbatim with roots preserved — v3 → v4 and v4 → v3. The
    // identity change is a tree-entry naming rule; wire records and the
    // manifest's payload are key-agnostic, so the crossing changes nothing.
    let (r3_src, r4_dst) = mixed_version_adopt_direction(b"3\n", b"4\n");
    let (r4_src, r3_dst) = mixed_version_adopt_direction(b"4\n", b"3\n");
    // Same fixture, so a direction's source root equals the other
    // direction's target root — identity is stable across the crossing —
    // while v3 and v4 roots of the fixture differ by design.
    assert_eq!(r3_src, r3_dst, "the v3 identity is stable across versions");
    assert_eq!(r4_src, r4_dst, "the v4 identity is stable across versions");
    assert_ne!(r3_src, r4_src, "v3/v4 roots differ by design");
}

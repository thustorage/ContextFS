//! Pack backend unit tests and the spec's crash matrix (direct file
//! manipulation, then reopen). Spec: docs/superpowers/specs/
//! 2026-07-29-agentvfs-single-file-cas-design.md sections Testing/Crash.
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use agentvfs::attrs::{read_attrs_block, write_attrs_block, AttrsBlock};
use agentvfs::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use agentvfs::object_store::{ObjectStore, BLOB_PAYLOAD_OFFSET};
use agentvfs::pack_store::{DATA_FILE_MAGIC, DATA_PACK_FILE, META_FILE_MAGIC, META_LOG_FILE};
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};
use agentvfs::CasError;

fn pack_store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = ObjectStore::new_pack(dir.path());
    store.init_layout().expect("init_layout");
    (dir, store)
}

fn dir_store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = ObjectStore::new(dir.path());
    store.init_layout().expect("init_layout");
    (dir, store)
}

fn reopen_pack(path: &Path) -> ObjectStore {
    let store = ObjectStore::new_pack(path);
    store.init_layout().expect("reopen pack store");
    store
}

/// fsync all pending objects (the checkpoint path).
fn checkpoint(store: &ObjectStore) {
    let pending: Vec<Hash> = store.drain_pending().into_iter().collect();
    store.fsync_pending(&pending).expect("fsync_pending");
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).expect("metadata").len()
}

/// data record: 16-byte framing + 1 tag_len + 4 tag + 8 le64 + payload.
fn blob_record_len(payload: usize) -> u64 {
    (16 + 1 + 4 + 8 + payload) as u64
}

/// meta Index envelope: 13-byte framing + 48-byte payload.
const INDEX_RECORD_LEN: u64 = 61;

/// meta Head envelope: 13-byte framing + (2 + name + 32 + 8 + 8) payload.
fn head_record_len(name: &str) -> u64 {
    (13 + 2 + name.len() + 32 + 8 + 8) as u64
}

fn truncate(path: &Path, len: u64) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_len(len).unwrap();
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
}

// ---------- unit: record framing ----------

#[test]
fn data_record_framing_matches_spec_byte_for_byte() {
    let (dir, s) = pack_store();
    let h = s.write_blob(b"hello").expect("write_blob");

    let raw = std::fs::read(dir.path().join(DATA_PACK_FILE)).expect("read data.pack");
    assert_eq!(&raw[..8], DATA_FILE_MAGIC, "data.pack magic");
    let rec = &raw[8..];
    assert_eq!(&rec[..4], b"AVD1", "record magic");
    let payload_len = u32::from_le_bytes(rec[4..8].try_into().unwrap()) as usize;
    assert_eq!(payload_len, 1 + 4 + 8 + 5, "tag_len + tag + body");
    assert_eq!(rec[8], 4, "tag_len");
    assert_eq!(&rec[9..13], b"blob");
    assert_eq!(u64::from_le_bytes(rec[13..21].try_into().unwrap()), 5);
    assert_eq!(&rec[21..26], b"hello");
    let checksum = u64::from_le_bytes(rec[26..34].try_into().unwrap());
    let digest = blake3::hash(&rec[..26]);
    let mut expect = [0u8; 8];
    expect.copy_from_slice(&digest.as_bytes()[..8]);
    assert_eq!(checksum, u64::from_le_bytes(expect), "blake3[..8] checksum");
    assert_eq!(raw.len() as u64, 8 + blob_record_len(5));

    // meta.log: magic, then one Index envelope pointing at the record.
    let meta = std::fs::read(dir.path().join(META_LOG_FILE)).expect("read meta.log");
    assert_eq!(&meta[..8], META_FILE_MAGIC, "meta.log magic");
    let env = &meta[8..];
    assert_eq!(env[0], 1, "kind = Index");
    assert_eq!(u32::from_le_bytes(env[1..5].try_into().unwrap()), 48);
    assert_eq!(&env[5..37], &h.0, "index payload: hash");
    assert_eq!(u64::from_le_bytes(env[37..45].try_into().unwrap()), 8, "offset");
    assert_eq!(
        u64::from_le_bytes(env[45..53].try_into().unwrap()),
        blob_record_len(5),
        "record_len"
    );
    let msum = u64::from_le_bytes(env[53..61].try_into().unwrap());
    let mdigest = blake3::hash(&env[..53]);
    let mut mexpect = [0u8; 8];
    mexpect.copy_from_slice(&mdigest.as_bytes()[..8]);
    assert_eq!(msum, u64::from_le_bytes(mexpect));
    assert_eq!(meta.len() as u64, 8 + INDEX_RECORD_LEN);
}

#[test]
fn zero_length_body_and_five_byte_tag_roundtrip() {
    let (dir, s) = pack_store();
    // tree object with an empty body: payload_len = 1 + 4 + 0
    let t = s.write_tree(b"").expect("write_tree empty");
    assert_eq!(s.read_tree(&t).expect("read_tree empty"), Vec::<u8>::new());
    // attrs object: 5-byte tag
    let a = s.write_attrs(b"\x01\x02\x03").expect("write_attrs");
    assert_eq!(s.read_attrs(&a).expect("read_attrs"), vec![1, 2, 3]);
    let raw = std::fs::read(dir.path().join(DATA_PACK_FILE)).unwrap();
    // second record (attrs) starts right after the first (empty tree body:
    // 16-byte framing + 1 tag_len + 4 tag + 0 body = 21 bytes)
    let attrs_off = 8 + 21;
    assert_eq!(&raw[attrs_off..attrs_off + 4], b"AVD1");
    assert_eq!(raw[attrs_off + 8], 5, "tag_len = 5");
    assert_eq!(&raw[attrs_off + 9..attrs_off + 14], b"attrs");
    assert_eq!(&raw[attrs_off + 14..attrs_off + 17], &[1, 2, 3]);
}

// ---------- unit: parity with the directory backend ----------

#[test]
fn write_read_exists_size_parity_with_directory_backend() {
    let (_dd, d) = dir_store();
    let (_pd, p) = pack_store();
    let mut corpus: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b"x".to_vec(),
        b"hello world".to_vec(),
        vec![0xAB; 4096],
        (0..=255u8).cycle().take(1 << 20).collect(),
    ];
    corpus.push(vec![0, 0, 0, 255, 127, 1]);
    for data in &corpus {
        let hd = d.write_blob(data).expect("dir write");
        let hp = p.write_blob(data).expect("pack write");
        assert_eq!(hd, hp, "object identity is storage-layout-independent");
        assert_eq!(p.read_blob(&hp).expect("pack read"), *data);
        assert!(p.object_exists(&hp));
        assert_eq!(
            p.blob_payload_size(&hp).expect("pack size"),
            d.blob_payload_size(&hd).expect("dir size")
        );
        // BlobHandle seek+read discipline: payload_offset/payload_size.
        let mut bh = p.open_blob(&hp).expect("pack open_blob");
        assert_eq!(bh.payload_size, data.len() as u64);
        assert_ne!(bh.payload_offset, BLOB_PAYLOAD_OFFSET);
        bh.file.seek(SeekFrom::Start(bh.payload_offset)).unwrap();
        let mut buf = vec![0u8; bh.payload_size as usize];
        bh.file.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, data);
    }
    // trees and attrs share the layout too
    let body = b"AVT2\x02\x00\x00\x00\x00\x00\x00\x00";
    assert_eq!(d.write_tree(body).unwrap(), p.write_tree(body).unwrap());
    let attrs = b"\x00\x01\x02\x03";
    assert_eq!(d.write_attrs(attrs).unwrap(), p.write_attrs(attrs).unwrap());
    // enumeration parity
    let mut dd = std::collections::BTreeSet::new();
    d.for_each_object(&mut |h| {
        dd.insert(*h);
    })
    .unwrap();
    let mut pp = std::collections::BTreeSet::new();
    p.for_each_object(&mut |h| {
        pp.insert(*h);
    })
    .unwrap();
    assert_eq!(dd, pp);
}

#[test]
fn dedup_hit_appends_nothing_and_skips_pending() {
    let (dir, s) = pack_store();
    let h1 = s.write_blob(b"same").expect("w1");
    checkpoint(&s);
    let data_before = file_len(&dir.path().join(DATA_PACK_FILE));
    let meta_before = file_len(&dir.path().join(META_LOG_FILE));
    let h2 = s.write_blob(b"same").expect("w2 dedup");
    assert_eq!(h1, h2);
    assert_eq!(file_len(&dir.path().join(DATA_PACK_FILE)), data_before);
    assert_eq!(file_len(&dir.path().join(META_LOG_FILE)), meta_before);
    assert!(s.pending_snapshot().is_empty(), "dedup hit stays out of pending");
    let mut n = 0;
    s.for_each_object(&mut |_| n += 1).unwrap();
    assert_eq!(n, 1);
}

#[test]
fn fsync_pending_subset_semantics() {
    let (_d, s) = pack_store();
    let h1 = s.write_blob(b"one").expect("w1");
    let h2 = s.write_blob(b"two").expect("w2");
    s.fsync_pending(&[h1]).expect("fsync subset");
    let snap = s.pending_snapshot();
    assert!(!snap.contains(&h1));
    assert!(snap.contains(&h2));
}

// ---------- unit: refs API (both backends) ----------

#[test]
fn refs_write_read_list_rollback_fork_both_backends() {
    let (_dd, d) = dir_store();
    let (_pd, p) = pack_store();
    for (label, s) in [("dir", &d), ("pack", &p)] {
        let h1 = s.write_blob(b"first").expect("w1");
        let h2 = s.write_blob(b"second").expect("w2");
        checkpoint(s);
        assert_eq!(s.read_ref("main").unwrap(), None, "{label}");
        s.write_ref("main", &h1).unwrap();
        assert_eq!(s.read_ref("main").unwrap(), Some(h1), "{label}");
        // commit: advance main
        s.write_ref("main", &h2).unwrap();
        assert_eq!(s.read_ref("main").unwrap(), Some(h2), "{label}");
        // fork: two names, one root
        s.write_ref("exp/branch-1", &h2).unwrap();
        assert_eq!(s.read_ref("exp/branch-1").unwrap(), Some(h2), "{label}");
        // rollback: re-point main to the older root
        s.write_ref("main", &h1).unwrap();
        assert_eq!(s.read_ref("main").unwrap(), Some(h1), "{label}");
        assert_eq!(s.read_ref("exp/branch-1").unwrap(), Some(h2), "{label}");
        let refs = s.list_refs().unwrap();
        assert_eq!(
            refs,
            vec![
                ("exp/branch-1".to_string(), h2),
                ("main".to_string(), h1)
            ],
            "{label}: sorted by name"
        );
    }
}

#[test]
fn dir_ref_file_is_cpp_byte_compatible() {
    let (dir, s) = dir_store();
    let h = s.write_blob(b"cpp compat").unwrap();
    s.write_ref("main", &h).unwrap();
    // refs.cpp: exactly 64 lowercase hex + LF in refs/<name>
    let raw = std::fs::read(dir.path().join("refs/main")).unwrap();
    assert_eq!(raw.len(), 65);
    assert_eq!(&raw[..64], hash_to_hex(&h).as_bytes());
    assert_eq!(raw[64], b'\n');
    // C++ reader rejects trailing garbage (reads one byte past the LF)
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("refs/main"))
        .unwrap();
    f.write_all(b"X").unwrap();
    drop(f);
    assert!(s.read_ref("main").is_err(), "trailing garbage fails closed");
}

#[test]
fn pack_refs_are_durable_across_reopen_and_seqnos_monotonic() {
    let (dir, s) = pack_store();
    let h1 = s.write_blob(b"v1").unwrap();
    let h2 = s.write_blob(b"v2").unwrap();
    checkpoint(&s);
    s.write_ref("main", &h1).unwrap();
    let head1_meta = file_len(&dir.path().join(META_LOG_FILE));
    s.write_ref("main", &h2).unwrap();
    s.write_ref("dev", &h1).unwrap();
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(h2));
    assert_eq!(s2.read_ref("dev").unwrap(), Some(h1));
    // each write_ref appended exactly one Head envelope
    assert_eq!(
        file_len(&dir.path().join(META_LOG_FILE)),
        head1_meta + head_record_len("main") + head_record_len("dev")
    );
    // and objects named by the heads are readable
    assert_eq!(s2.read_blob(&h2).unwrap(), b"v2");
}

#[test]
fn ref_name_validation_table_both_backends() {
    let (_dd, d) = dir_store();
    let (_pd, p) = pack_store();
    let h = p.write_blob(b"x").unwrap();
    let good = ["main", "feature/x", "v1.2.3", "a_b-c.d", "A0/-._"];
    for name in good {
        d.write_ref(name, &h).unwrap_or_else(|e| panic!("dir good name {name}: {e}"));
        p.write_ref(name, &h).unwrap_or_else(|e| panic!("pack good name {name}: {e}"));
        assert_eq!(d.read_ref(name).unwrap(), Some(h));
        assert_eq!(p.read_ref(name).unwrap(), Some(h));
    }
    let long = "a".repeat(129);
    let bad = [
        "", "..", ".", "a/../b", "/abs", "a//b", "a/", "bad name", "tab\tx", &long,
    ];
    for name in bad {
        assert!(d.write_ref(name, &h).is_err(), "dir bad name {name:?}");
        assert!(p.write_ref(name, &h).is_err(), "pack bad name {name:?}");
        assert!(d.read_ref(name).is_err(), "dir read bad name {name:?}");
    }
    // nested dir refs land under refs/ with subdirectories
    assert!(Path::new(&_dd.path().join("refs/feature/x")).exists());
}

// ---------- unit: Missing/Unreadable contract ----------

#[test]
fn missing_tree_reports_verbatim_prefix_on_pack() {
    let (_d, s) = pack_store();
    let gone = object_hash(b"tree", b"never-written");
    let err = s.read_tree(&gone).unwrap_err();
    assert!(
        err.to_string().starts_with("tree object missing: "),
        "{err}"
    );
    let wt = WorkingTree::new();
    let err = rebuild_working_tree(&gone, &s, &wt).unwrap_err();
    assert!(
        err.to_string().starts_with("tree object missing: "),
        "{err}"
    );
    assert!(matches!(err, CasError::Missing(_)));
}

// ---------- unit: layout exclusivity ----------

#[test]
fn pack_and_dir_layouts_are_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let p = ObjectStore::new_pack(dir.path());
    p.init_layout().unwrap();
    p.init_layout().unwrap(); // re-init is a no-op
    let d = ObjectStore::new(dir.path());
    assert!(d.init_layout().is_err(), "dir init on a pack root must fail");

    let dir2 = tempfile::tempdir().unwrap();
    let d2 = ObjectStore::new(dir2.path());
    d2.init_layout().unwrap();
    let p2 = ObjectStore::new_pack(dir2.path());
    assert!(p2.init_layout().is_err(), "pack init on a dir root must fail");
}

// ---------- unit: compaction ----------

#[test]
fn compact_drops_unreachable_and_preserves_reachable() {
    let (dir, s) = pack_store();
    // reachable: blob_keep + attrs side table + the root tree
    let blob_keep = s.write_blob(b"keep").unwrap();
    let ah = write_attrs_block(
        &s,
        &AttrsBlock {
            xattrs: vec![(b"user.k".to_vec(), b"v".to_vec())],
            device: None,
            link_group: None,
        },
    )
    .unwrap();
    let wt = WorkingTree::new();
    wt.set_base(Default::default());
    wt.upsert(
        b"/file",
        Entry {
            kind: EntryKind::Blob,
            hash: blob_keep,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: Some(ah),
        },
    );
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&wt, &s, &mut written, None).unwrap();
    // unreachable: an orphan blob and an orphan tree (+its blob)
    let blob_gone = s.write_blob(b"gone").unwrap();
    let blob_gone2 = s.write_blob(b"gone2").unwrap();
    let wt2 = WorkingTree::new();
    wt2.set_base(Default::default());
    wt2.upsert(
        b"/trash",
        Entry {
            kind: EntryKind::Blob,
            hash: blob_gone2,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let mut written2 = Vec::new();
    let root_gone = serialize_working_tree_v2(&wt2, &s, &mut written2, None).unwrap();
    s.write_ref("main", &root).unwrap();
    checkpoint(&s);

    let wt_before = WorkingTree::new();
    rebuild_working_tree(&root, &s, &wt_before).unwrap();
    let mut before_entries = Vec::new();
    wt_before.for_each_including_deleted(&mut |p, e| {
        before_entries.push((p.to_vec(), *e));
    });
    let size_before = file_len(&dir.path().join(DATA_PACK_FILE));

    s.compact().expect("compact");

    let size_after = file_len(&dir.path().join(DATA_PACK_FILE));
    assert!(size_after < size_before, "garbage is reclaimed");
    // every reachable object preserved
    assert_eq!(s.read_blob(&blob_keep).unwrap(), b"keep");
    let attrs = read_attrs_block(&s, &ah).unwrap();
    assert_eq!(attrs.xattrs, vec![(b"user.k".to_vec(), b"v".to_vec())]);
    assert!(s.object_exists(&root));
    // walk-compare after compaction
    let wt_after = WorkingTree::new();
    rebuild_working_tree(&root, &s, &wt_after).unwrap();
    let mut after_entries = Vec::new();
    wt_after.for_each_including_deleted(&mut |p, e| {
        after_entries.push((p.to_vec(), *e));
    });
    assert_eq!(before_entries, after_entries);
    // every unreachable object dropped
    for h in [blob_gone, blob_gone2, root_gone] {
        assert!(!s.object_exists(&h), "unreachable object collected");
        assert!(s.read_blob(&h).is_err());
    }
    // exactly the live set remains: root tree + blob_keep + attrs
    let mut live = std::collections::BTreeSet::new();
    s.for_each_object(&mut |h| {
        live.insert(*h);
    })
    .unwrap();
    assert_eq!(
        live,
        [root, blob_keep, ah].into_iter().collect::<std::collections::BTreeSet<_>>()
    );
    // refs intact; the store keeps accepting writes
    assert_eq!(s.read_ref("main").unwrap(), Some(root));
    let h2 = s.write_blob(b"after compaction").unwrap();
    assert_eq!(s.read_blob(&h2).unwrap(), b"after compaction");
    checkpoint(&s);
    // h2 is referenced by no Head root, so a second compact reclaims it —
    // compaction is a GC: roots are exactly the Head root hashes.
    s.compact().expect("second compact is stable");
    assert_eq!(s.read_ref("main").unwrap(), Some(root));
    assert!(!s.object_exists(&h2), "unreferenced post-compact write is GC'd");
    assert_eq!(s.read_blob(&blob_keep).unwrap(), b"keep");
}

#[test]
fn compact_requires_empty_pending_and_errors_on_dir_backend() {
    let (_d, s) = pack_store();
    s.write_blob(b"pending").unwrap();
    assert!(s.compact().is_err(), "non-empty pending refuses compaction");
    checkpoint(&s);
    s.compact().expect("compact after checkpoint");

    let (_dd, d) = dir_store();
    assert!(d.compact().is_err(), "compact is pack-only");
    let h = d.write_blob(b"x").unwrap();
    assert!(!d
        .remove_object_if_older_than(&h, std::time::SystemTime::now())
        .unwrap());
    let (_pd, p) = pack_store();
    let hp = p.write_blob(b"x").unwrap();
    checkpoint(&p);
    assert!(!p
        .remove_object_if_older_than(&hp, std::time::SystemTime::now())
        .unwrap());
    assert!(p.object_exists(&hp));
}

// ---------- crash matrix (spec: Testing) ----------

#[test]
fn crash1_torn_meta_tail_is_truncated() {
    let (dir, s) = pack_store();
    let ha = s.write_blob(b"aaa").unwrap();
    let hb = s.write_blob(b"bbb").unwrap();
    checkpoint(&s);
    let meta = dir.path().join(META_LOG_FILE);
    let meta_before_c = file_len(&meta);
    let hc = s.write_blob(b"ccc").unwrap();
    // tear: cut the middle of c's 61-byte index envelope
    truncate(&meta, meta_before_c + 20);
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert!(s2.object_exists(&ha));
    assert!(s2.object_exists(&hb));
    assert!(!s2.object_exists(&hc), "torn index record is dropped");
    assert_eq!(s2.read_blob(&ha).unwrap(), b"aaa");
    assert_eq!(s2.read_blob(&hb).unwrap(), b"bbb");
    assert_eq!(
        file_len(&meta),
        meta_before_c,
        "meta.log truncated to the valid prefix"
    );
    // store keeps accepting writes after recovery
    let hd = s2.write_blob(b"ddd").unwrap();
    assert_eq!(s2.read_blob(&hd).unwrap(), b"ddd");
}

#[test]
fn crash2_meta_index_beyond_data_extent_is_dropped() {
    let (dir, s) = pack_store();
    let ha = s.write_blob(b"aaa").unwrap();
    checkpoint(&s);
    let data = dir.path().join(DATA_PACK_FILE);
    let data_before_d = file_len(&data);
    let hd = s.write_blob(b"dddd").unwrap();
    // crash lost d's data record but its index record survived
    truncate(&data, data_before_d);
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert!(s2.object_exists(&ha));
    assert!(!s2.object_exists(&hd), "index beyond the data extent is dropped");
    assert_eq!(file_len(&data), data_before_d, "data truncated to D1");
    assert_eq!(s2.read_blob(&ha).unwrap(), b"aaa");
}

#[test]
fn crash3_torn_data_record_in_unsynced_window_tail_truncated() {
    let (dir, s) = pack_store();
    let ha = s.write_blob(b"aaaa").unwrap();
    checkpoint(&s);
    s.write_ref("main", &ha).unwrap(); // anchor D0 = end of a's record
    let data = dir.path().join(DATA_PACK_FILE);
    let data_before_b = file_len(&data);
    let hb = s.write_blob(b"bbbb").unwrap();
    // tear b's data record mid-payload (unsynced window: after the anchor)
    truncate(&data, data_before_b + 10);
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert!(s2.object_exists(&ha), "prior prefix intact");
    assert!(!s2.object_exists(&hb), "torn tail record dropped");
    assert_eq!(s2.read_ref("main").unwrap(), Some(ha), "ref survives");
    assert_eq!(file_len(&data), data_before_b, "tail truncated");
}

#[test]
fn crash4_garbage_after_valid_prefix_is_ignored_and_truncated() {
    let (dir, s) = pack_store();
    let ha = s.write_blob(b"aaa").unwrap();
    checkpoint(&s);
    s.write_ref("main", &ha).unwrap();
    let data = dir.path().join(DATA_PACK_FILE);
    let meta = dir.path().join(META_LOG_FILE);
    let data_len = file_len(&data);
    let meta_len = file_len(&meta);
    append_bytes(&data, &[0xFF; 37]);
    append_bytes(&meta, &[0xFF; 19]);
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert!(s2.object_exists(&ha));
    assert_eq!(s2.read_ref("main").unwrap(), Some(ha));
    assert_eq!(file_len(&data), data_len);
    assert_eq!(file_len(&meta), meta_len);
}

#[test]
fn crash5_truncated_to_magic_opens_as_empty_store() {
    let (dir, s) = pack_store();
    let ha = s.write_blob(b"aaa").unwrap();
    checkpoint(&s);
    s.write_ref("main", &ha).unwrap();
    truncate(&dir.path().join(DATA_PACK_FILE), 8);
    truncate(&dir.path().join(META_LOG_FILE), 8);
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert!(!s2.object_exists(&ha));
    assert_eq!(s2.read_ref("main").unwrap(), None);
    assert_eq!(s2.list_refs().unwrap(), Vec::<(String, Hash)>::new());
    let hb = s2.write_blob(b"bbb").unwrap();
    assert_eq!(s2.read_blob(&hb).unwrap(), b"bbb");
}

#[test]
fn crash6_between_data_and_meta_fsync_objects_present_ref_at_previous_value() {
    let (dir, s) = pack_store();
    let h1 = s.write_blob(b"first").unwrap();
    checkpoint(&s);
    s.write_ref("main", &h1).unwrap();
    let h2 = s.write_blob(b"second").unwrap();
    // checkpoint that crashes between step 1 (data fsync) and step 2 (meta
    // fsync): simulate by fsyncing data.pack directly, never meta.log.
    let data = std::fs::File::open(dir.path().join(DATA_PACK_FILE)).unwrap();
    data.sync_data().unwrap();
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert_eq!(
        s2.read_ref("main").unwrap(),
        Some(h1),
        "the ref stays at its previous durable value"
    );
    // whatever of h2's log records the page cache kept, the store is
    // consistent: either h2 resolves fully or not at all.
    if s2.object_exists(&h2) {
        assert_eq!(s2.read_blob(&h2).unwrap(), b"second");
    }
    let h3 = s2.write_blob(b"third").unwrap();
    checkpoint(&s2);
    s2.write_ref("main", &h3).unwrap();
    assert_eq!(s2.read_ref("main").unwrap(), Some(h3));
}

#[test]
fn crash7_corruption_before_head_anchor_refuses_to_open() {
    let (dir, s) = pack_store();
    let ha = s.write_blob(b"aaaa").unwrap();
    checkpoint(&s);
    s.write_ref("main", &ha).unwrap(); // anchor D0 = end of a's record
    let hb = s.write_blob(b"bbbb").unwrap();
    checkpoint(&s);
    drop(s);
    let _ = hb;

    // flip one payload byte inside a's record (offset 29 < D0):
    // 8 (file magic) + 4+4+1+4 (record hdr + tag) + 8 (le64) = 29
    let data = dir.path().join(DATA_PACK_FILE);
    let f = std::fs::OpenOptions::new().write(true).open(&data).unwrap();
    f.write_at(b"X", 29).unwrap();
    drop(f);

    let s2 = ObjectStore::new_pack(dir.path());
    match s2.init_layout() {
        Err(CasError::Corrupt(_)) => {}
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

// ---------- O(1) commit/rollback/fork microbenchmark ----------

#[test]
fn commit_rollback_fork_are_constant_time() {
    // O(1) is structural: every branch op appends exactly one Head envelope
    // to meta.log — no tree walk, no data.pack write, no directory scan —
    // regardless of how many objects the store holds. Assert the structure
    // and print the timings (spec exit criterion: measured, under tests/).
    for n_objects in [0usize, 2000] {
        let (dir, s) = pack_store();
        let mut last = ZERO_HASH;
        for i in 0..n_objects {
            last = s.write_blob(format!("object-{i}").as_bytes()).unwrap();
        }
        checkpoint(&s);
        let data = dir.path().join(DATA_PACK_FILE);
        let meta = dir.path().join(META_LOG_FILE);
        let root_entries = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(root_entries, 3, "version + data.pack + meta.log only");

        // commit: 200 new branch heads
        let meta_before = file_len(&meta);
        let data_before = file_len(&data);
        let t0 = Instant::now();
        let mut expected_growth = 0u64;
        for i in 0..200 {
            let name = format!("branch/{i}");
            s.write_ref(&name, &last).unwrap();
            expected_growth += head_record_len(&name);
        }
        let commit_t = t0.elapsed();
        assert_eq!(file_len(&meta), meta_before + expected_growth);
        assert_eq!(file_len(&data), data_before, "no data write per commit");

        // rollback: re-point main 200 times
        let h_old = s.write_blob(b"old root").unwrap();
        checkpoint(&s);
        let t0 = Instant::now();
        for _ in 0..200 {
            s.write_ref("main", &h_old).unwrap();
        }
        let rollback_t = t0.elapsed();
        assert_eq!(s.read_ref("main").unwrap(), Some(h_old));

        // fork: 200 names, one root
        let t0 = Instant::now();
        for i in 0..200 {
            s.write_ref(&format!("fork/{i}"), &h_old).unwrap();
        }
        let fork_t = t0.elapsed();
        assert_eq!(s.list_refs().unwrap().len(), 200 + 1 + 200);
        assert_eq!(file_len(&data), data_before + blob_record_len(8));
        eprintln!(
            "pack O(1) bench: objects={n_objects} \
             commit {:?}/op, rollback {:?}/op, fork {:?}/op",
            commit_t / 200,
            rollback_t / 200,
            fork_t / 200
        );
    }
}

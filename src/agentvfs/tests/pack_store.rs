//! Pack backend unit tests and the spec's crash matrix (direct file
//! manipulation, then reopen). Spec: docs/superpowers/specs/
//! 2026-07-29-agentvfs-single-file-cas-design.md sections Testing/Crash.
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use agentvfs::attrs::{read_attrs_block, write_attrs_block, AttrsBlock};
use agentvfs::commit::Commit;
use agentvfs::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use agentvfs::object_store::{ObjectStore, BLOB_PAYLOAD_OFFSET};
use agentvfs::pack_store::{
    CompactMetaOutcome, MemStore, DATA_FILE_MAGIC, DATA_IDX_FILE, DATA_PACK_FILE, INDEX_SNAP_FILE,
    MEM_IDX_FILE, MEM_PACK_FILE, MEM_SNAP_FILE, META_FILE_MAGIC, META_LOG_FILE,
};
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
    // p117: size parity is a PLAIN-record property — pin the pack side
    // to uncompressed (the suite default flipped to compressed).
    let (_pd, p) = pack_store_plain();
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
fn commit_objects_and_legacy_tree_targets_resolve_by_tag_both_backends() {
    let (_dd, d) = dir_store();
    let (_pd, p) = pack_store();
    for (label, s) in [("dir", &d), ("pack", &p)] {
        let tree = s.write_tree(&0u32.to_le_bytes()).unwrap();
        let commit = Commit::new(tree, Vec::new(), 42);
        let id = s.write_commit(&commit).unwrap();
        assert_eq!(s.read_commit(&id).unwrap(), commit, "{label}");
        assert_eq!(s.tree_root_for_ref(&id).unwrap(), tree, "{label}");
        assert_eq!(s.tree_root_for_ref(&tree).unwrap(), tree, "{label}");

        let blob = s.write_blob(b"not a ref target").unwrap();
        assert!(s.tree_root_for_ref(&blob).is_err(), "{label}");
    }
}

#[test]
fn compare_and_swap_ref_checks_expected_target_both_backends() {
    let (_dd, d) = dir_store();
    let (_pd, p) = pack_store();
    for (label, s) in [("dir", &d), ("pack", &p)] {
        let h1 = s.write_blob(b"v1").unwrap();
        checkpoint(s);
        assert!(s.compare_and_swap_ref("main", None, &h1).unwrap(), "{label}");
        assert_eq!(s.read_ref("main").unwrap(), Some(h1), "{label}");

        let h2 = s.write_blob(b"v2").unwrap();
        assert!(!s.compare_and_swap_ref("main", None, &h2).unwrap(), "{label}");
        assert!(!s
            .compare_and_swap_ref("main", Some(h2), &h2)
            .unwrap(), "{label}");
        assert_eq!(s.read_ref("main").unwrap(), Some(h1), "{label}");
        assert!(s.pending_snapshot().contains(&h2), "{label}: rejected CAS keeps pending objects");
        assert!(s
            .compare_and_swap_ref("main", Some(h1), &h2)
            .unwrap(), "{label}");
        assert_eq!(s.read_ref("main").unwrap(), Some(h2), "{label}");
    }
}

#[test]
fn pack_cas_rejection_does_not_append_head() {
    let (dir, s) = pack_store();
    let h1 = s.write_blob(b"v1").unwrap();
    let h2 = s.write_blob(b"v2").unwrap();
    checkpoint(&s);
    s.write_ref("main", &h1).unwrap();
    let meta_before = file_len(&dir.path().join(META_LOG_FILE));

    assert!(!s.compare_and_swap_ref("main", Some(h2), &h2).unwrap());
    assert_eq!(file_len(&dir.path().join(META_LOG_FILE)), meta_before);
    assert_eq!(s.read_ref("main").unwrap(), Some(h1));
}

#[test]
fn concurrent_cas_has_exactly_one_winner() {
    let (_dir, store) = pack_store();
    let base = store.write_blob(b"base").unwrap();
    checkpoint(&store);
    assert!(store.compare_and_swap_ref("main", None, &base).unwrap());
    let left = store.write_blob(b"left").unwrap();
    let right = store.write_blob(b"right").unwrap();
    checkpoint(&store);

    let store = std::sync::Arc::new(store);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut workers = Vec::new();
    for target in [left, right] {
        let store = store.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            store.compare_and_swap_ref("main", Some(base), &target).unwrap()
        }));
    }
    barrier.wait();
    let outcomes: Vec<bool> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    assert_eq!(outcomes.iter().filter(|won| **won).count(), 1);
    let head = store.read_ref("main").unwrap().unwrap();
    assert!(head == left || head == right);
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
            inode_id: None,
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

    // The fsynced-region rule below is the full-scan path: an adopted
    // cache generation (data.idx + the heads snap) trusts the prefix
    // instead of re-reading it, so drop the heads snap — without a heads
    // source the table is not adopted either, forcing the cold full scan
    // (the index_snap tests cover the adopted and corrupt-cache-fallback
    // paths).
    std::fs::remove_file(dir.path().join(INDEX_SNAP_FILE)).unwrap();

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
        assert_eq!(
            root_entries, 5,
            "version + data.pack + meta.log + index.snap + writer.lock only \
             (no write_ref yet — data.idx arrives with the first write_ref's merge)"
        );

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

// ---------- Phase 8.5: chunk records, manifests, chunked reads ----------

/// data record framing for a chunk: 16-byte framing + 1 tag_len + 5 tag +
/// 8 le64 + payload.
fn chunk_record_len(payload: usize) -> u64 {
    (16 + 1 + 5 + 8 + payload) as u64
}

/// data record framing for a manifest: 16-byte framing + 1 tag_len + 4 tag
/// + 8 le64 total + 4 u32 count + count × 32B hashes.
fn manifest_record_len(count: usize) -> u64 {
    (16 + 1 + 4 + 8 + 4 + count * 32) as u64
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 131 + 7) % 251) as u8).collect()
}

/// The whole-file blob hash of `content`, computed the way the tree names
/// it (object_hash(b"blob", le64(len) || content)).
fn whole_blob_hash(content: &[u8]) -> Hash {
    let mut body = (content.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(content);
    object_hash(b"blob", &body)
}

#[test]
fn chunk_and_manifest_framing_matches_spec_byte_for_byte() {
    // p117: the framing spec is defined on the PLAIN encoding — a 1 MiB
    // run of 0xAA is a cchunk on a compressed store. Pin the plain store.
    let (dir, s) = pack_store_plain();
    let c1 = vec![0xAA; agentvfs::object_store::CHUNK_SIZE];
    let c2 = b"abc".to_vec();
    let h1 = s.write_chunk(&c1).expect("write_chunk 1");
    let h2 = s.write_chunk(&c2).expect("write_chunk 2");
    // chunk hash = object_hash(b"chunk", le64(len) || bytes)
    let mut b1 = (c1.len() as u64).to_le_bytes().to_vec();
    b1.extend_from_slice(&c1);
    assert_eq!(h1, object_hash(b"chunk", &b1));
    let mut b2 = (c2.len() as u64).to_le_bytes().to_vec();
    b2.extend_from_slice(&c2);
    assert_eq!(h2, object_hash(b"chunk", &b2));

    let total = (c1.len() + c2.len()) as u64;
    let mut content = c1.clone();
    content.extend_from_slice(&c2);
    let blob_hash = whole_blob_hash(&content);
    // pass 2 recomputes the same whole-file hash from pack-resident chunks
    assert_eq!(
        s.blob_hash_from_chunks(total, &[h1, h2]).expect("pass 2"),
        blob_hash
    );
    s.write_manifest(total, &[h1, h2], &blob_hash)
        .expect("write_manifest");

    // --- data.pack framing, byte for byte ---
    let raw = std::fs::read(dir.path().join(DATA_PACK_FILE)).expect("read data.pack");
    assert_eq!(&raw[..8], DATA_FILE_MAGIC);
    // record 1: chunk c1
    let rec = &raw[8..];
    assert_eq!(&rec[..4], b"AVD1");
    let payload_len = u32::from_le_bytes(rec[4..8].try_into().unwrap()) as usize;
    assert_eq!(payload_len, 1 + 5 + 8 + c1.len(), "tag_len + tag + body");
    assert_eq!(rec[8], 5, "tag_len");
    assert_eq!(&rec[9..14], b"chunk");
    assert_eq!(
        u64::from_le_bytes(rec[14..22].try_into().unwrap()),
        c1.len() as u64
    );
    assert_eq!(&rec[22..22 + c1.len()], &c1[..]);
    let rec1_len = 16 + payload_len;
    let checksum = u64::from_le_bytes(rec[rec1_len - 8..rec1_len].try_into().unwrap());
    let digest = blake3::hash(&rec[..rec1_len - 8]);
    let mut expect = [0u8; 8];
    expect.copy_from_slice(&digest.as_bytes()[..8]);
    assert_eq!(checksum, u64::from_le_bytes(expect), "blake3[..8] checksum");
    // record 2: chunk c2, right behind it
    let off2 = 8 + rec1_len;
    assert_eq!(&raw[off2..off2 + 4], b"AVD1");
    assert_eq!(raw[off2 + 8], 5);
    assert_eq!(&raw[off2 + 9..off2 + 14], b"chunk");
    assert_eq!(
        u64::from_le_bytes(raw[off2 + 14..off2 + 22].try_into().unwrap()),
        3
    );
    assert_eq!(&raw[off2 + 22..off2 + 25], b"abc");
    // record 3: the manifest
    let off3 = off2 + chunk_record_len(3) as usize;
    assert_eq!(&raw[off3..off3 + 4], b"AVD1");
    let mpayload = u32::from_le_bytes(raw[off3 + 4..off3 + 8].try_into().unwrap()) as usize;
    assert_eq!(mpayload, 1 + 4 + 8 + 4 + 64);
    assert_eq!(raw[off3 + 8], 4, "tag_len");
    assert_eq!(&raw[off3 + 9..off3 + 13], b"bman");
    assert_eq!(
        u64::from_le_bytes(raw[off3 + 13..off3 + 21].try_into().unwrap()),
        total
    );
    assert_eq!(
        u32::from_le_bytes(raw[off3 + 21..off3 + 25].try_into().unwrap()),
        2
    );
    assert_eq!(&raw[off3 + 25..off3 + 57], &h1.0);
    assert_eq!(&raw[off3 + 57..off3 + 89], &h2.0);
    assert_eq!(
        raw.len(),
        off3 + manifest_record_len(2) as usize,
        "three records exactly"
    );

    // --- meta.log: three Index envelopes; the manifest's is keyed by the
    // WHOLE-FILE blob hash, not by object_hash(b"bman", body) ---
    let meta = std::fs::read(dir.path().join(META_LOG_FILE)).expect("read meta.log");
    assert_eq!(&meta[..8], META_FILE_MAGIC);
    assert_eq!(meta.len() as u64, 8 + 3 * INDEX_RECORD_LEN);
    let env_at = |i: usize| &meta[8 + i * INDEX_RECORD_LEN as usize..8 + (i + 1) * INDEX_RECORD_LEN as usize];
    for (i, (h, off, rl)) in [
        (h1, 8u64, chunk_record_len(c1.len())),
        (h2, 8 + chunk_record_len(c1.len()), chunk_record_len(3)),
        (
            blob_hash,
            8 + chunk_record_len(c1.len()) + chunk_record_len(3),
            manifest_record_len(2),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let env = env_at(i);
        assert_eq!(env[0], 1, "kind = Index");
        assert_eq!(u32::from_le_bytes(env[1..5].try_into().unwrap()), 48);
        assert_eq!(&env[5..37], &h.0, "index payload: hash (record {i})");
        assert_eq!(u64::from_le_bytes(env[37..45].try_into().unwrap()), off);
        assert_eq!(u64::from_le_bytes(env[45..53].try_into().unwrap()), rl);
    }
    // the bman-body hash appears NOWHERE in the index
    let mut mbody = total.to_le_bytes().to_vec();
    mbody.extend_from_slice(&2u32.to_le_bytes());
    mbody.extend_from_slice(&h1.0);
    mbody.extend_from_slice(&h2.0);
    let bman_hash = object_hash(b"bman", &mbody);
    assert!(!s.object_exists(&bman_hash));
    assert!(s.object_exists(&blob_hash));
    assert_eq!(s.object_tag(&blob_hash).unwrap(), b"bman");
    assert_eq!(s.object_tag(&h1).unwrap(), b"chunk");
}

#[test]
fn chunk_dedup_hit_appends_nothing() {
    let (dir, s) = pack_store();
    let data = pattern(4096);
    let h1 = s.write_chunk(&data).expect("w1");
    checkpoint(&s);
    let data_before = file_len(&dir.path().join(DATA_PACK_FILE));
    let meta_before = file_len(&dir.path().join(META_LOG_FILE));
    let h2 = s.write_chunk(&data).expect("w2 dedup");
    assert_eq!(h1, h2);
    assert_eq!(file_len(&dir.path().join(DATA_PACK_FILE)), data_before);
    assert_eq!(file_len(&dir.path().join(META_LOG_FILE)), meta_before);
    assert!(s.pending_snapshot().is_empty(), "dedup hit stays out of pending");
    let mut n = 0;
    s.for_each_object(&mut |_| n += 1).unwrap();
    assert_eq!(n, 1);
}

#[test]
fn write_blob_large_auto_chunks_with_dir_pack_parity() {
    let (_dd, d) = dir_store();
    let (_pd, p) = pack_store();
    // > CHUNK_SIZE: chunked on both backends, identical hash VALUES.
    let big = pattern(2 * agentvfs::object_store::CHUNK_SIZE + 12345);
    let hd = d.write_blob(&big).expect("dir write_blob");
    let hp = p.write_blob(&big).expect("pack write_blob");
    assert_eq!(hd, hp, "hash values are storage-layout-independent");
    assert_eq!(hd, whole_blob_hash(&big), "logical model stays whole-file");
    for (label, s) in [("dir", &d), ("pack", &p)] {
        assert_eq!(s.read_blob(&hd).expect("{label} read_blob"), big);
        assert_eq!(s.blob_payload_size(&hd).unwrap(), big.len() as u64, "{label}");
        let view = s.open_blob(&hd).expect("{label} open_blob");
        let chunks = view.chunks.as_ref().expect("{label} is chunked");
        assert_eq!(chunks.len(), 3, "{label}: 2 full + 1 short chunk");
        assert_eq!(view.payload_size, big.len() as u64, "{label}");
        assert_eq!(s.object_tag(&hd).unwrap(), b"bman", "{label}");
        for (i, ch) in chunks.iter().enumerate() {
            let want = std::cmp::min(agentvfs::object_store::CHUNK_SIZE, big.len() - i * agentvfs::object_store::CHUNK_SIZE);
            assert_eq!(s.chunk_len(ch).unwrap(), want as u64, "{label} chunk {i}");
            assert_eq!(s.object_tag(ch).unwrap(), b"chunk", "{label} chunk {i}");
        }
    }
    // ≤ CHUNK_SIZE keeps the whole-blob record path on both backends.
    let small = pattern(agentvfs::object_store::CHUNK_SIZE);
    let sd = d.write_blob(&small).unwrap();
    let sp = p.write_blob(&small).unwrap();
    assert_eq!(sd, sp);
    for s in [&d, &p] {
        let view = s.open_blob(&sd).unwrap();
        assert!(view.chunks.is_none(), "exactly CHUNK_SIZE stays whole");
        assert_eq!(s.object_tag(&sd).unwrap(), b"blob");
        assert_eq!(s.read_blob(&sd).unwrap(), small);
    }
}

#[test]
fn chunked_blob_reads_reassemble_at_unaligned_offsets() {
    let (_dd, d) = dir_store();
    let (_pd, p) = pack_store();
    let chunk = agentvfs::object_store::CHUNK_SIZE;
    let content = pattern(2 * chunk + 12345);
    for (label, s) in [("dir", &d), ("pack", &p)] {
        let h = s.write_blob(&content).expect("write_blob");
        let view = s.open_blob(&h).expect("open_blob");
        // unaligned reads across chunk boundaries and at the tail
        for (off, len) in [
            (0usize, 100usize),
            (chunk - 7, 100),       // crosses chunk 0/1
            (chunk + 1, chunk - 2), // whole middle range, unaligned
            (2 * chunk - 50, 100),  // crosses chunk 1/2
            (content.len() - 10, 10),
            (chunk, 1),
        ] {
            let mut buf = vec![0u8; len];
            s.pread_blob(&view, off as u64, &mut buf)
                .unwrap_or_else(|e| panic!("{label} pread at {off}+{len}: {e}"));
            assert_eq!(&buf, &content[off..off + len], "{label} at {off}+{len}");
        }
        // ranged reads within a single chunk
        let ch = view.chunks.as_ref().unwrap()[1];
        let mut buf = vec![0u8; 999];
        s.pread_chunk(&ch, 555, &mut buf).unwrap();
        assert_eq!(&buf, &content[chunk + 555..chunk + 555 + 999], "{label}");
        // past-the-end ranges are errors, not silent short reads
        assert!(s.pread_chunk(&ch, chunk as u64, &mut [0u8; 1]).is_err(), "{label}");
        // whole-file reassembly
        assert_eq!(s.read_blob(&h).unwrap(), content, "{label}");
    }
}

#[test]
fn manifest_validation_rejects_small_files_and_bad_counts() {
    let (_d, s) = pack_store();
    let h = s.write_chunk(b"abc").unwrap();
    // manifests only exist for blobs > CHUNK_SIZE
    assert!(s.write_manifest(3, &[h], &h).is_err());
    assert!(s.blob_hash_from_chunks(3, &[h]).is_err());
    // count must match the total length
    let big = 2 * agentvfs::object_store::CHUNK_SIZE as u64;
    assert!(s.write_manifest(big, &[h], &h).is_err());
    assert!(s.blob_hash_from_chunks(big, &[h, h, h]).is_err());
    // chunks are 1..=CHUNK_SIZE
    assert!(s.write_chunk(b"").is_err());
    assert!(s.write_chunk(&vec![0u8; agentvfs::object_store::CHUNK_SIZE + 1]).is_err());
}

#[test]
fn compact_preserves_manifest_and_chunks_reclaims_orphans() {
    let (dir, s) = pack_store();
    // a committed tree with one chunked file
    let content = pattern(2 * agentvfs::object_store::CHUNK_SIZE + 999);
    let blob = s.write_blob(&content).unwrap();
    let view = s.open_blob(&blob).unwrap();
    let chunks = view.chunks.clone().unwrap();
    let wt = WorkingTree::new();
    wt.set_base(Default::default());
    wt.upsert(
        b"/big",
        Entry {
            kind: EntryKind::Blob,
            hash: blob,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&wt, &s, &mut written, None).unwrap();
    s.write_ref("main", &root).unwrap();
    // orphans: a chunk, a full manifest set, and a plain blob
    let orphan_chunk = s.write_chunk(b"orphan chunk").unwrap();
    let orphan_blob = s.write_blob(b"orphan blob").unwrap();
    let orphan_content = pattern(agentvfs::object_store::CHUNK_SIZE + 7);
    let orphan_manifest = s.write_blob(&orphan_content).unwrap();
    checkpoint(&s);
    let size_before = file_len(&dir.path().join(DATA_PACK_FILE));

    s.compact().expect("compact");

    assert!(file_len(&dir.path().join(DATA_PACK_FILE)) < size_before);
    // the committed chunked file survives intact — manifest AND chunks
    assert_eq!(s.read_blob(&blob).unwrap(), content);
    let view = s.open_blob(&blob).unwrap();
    assert_eq!(view.chunks.as_ref().unwrap(), &chunks);
    for ch in &chunks {
        assert!(s.object_exists(ch), "manifest chunk kept");
    }
    // every orphan reclaimed, chunk records included
    assert!(!s.object_exists(&orphan_chunk));
    assert!(!s.object_exists(&orphan_blob));
    assert!(!s.object_exists(&orphan_manifest));
    for ch in s.open_blob(&orphan_manifest).map(|v| v.chunks.unwrap()).unwrap_or_default() {
        assert!(!s.object_exists(&ch), "orphan manifest's chunks reclaimed");
    }
    // tree still rebuilds; refs intact
    let wt2 = WorkingTree::new();
    rebuild_working_tree(&root, &s, &wt2).unwrap();
    assert_eq!(s.read_ref("main").unwrap(), Some(root));
}

// ---------- Phase 8.5 crash matrix (extends crash1-crash7) ----------

/// Commit a one-file tree to "main" and return (root, file blob hash).
fn commit_one_file(s: &ObjectStore, path: &[u8], content: &[u8]) -> (Hash, Hash) {
    let blob = s.write_blob(content).unwrap();
    let wt = WorkingTree::new();
    wt.set_base(Default::default());
    wt.upsert(
        path,
        Entry {
            kind: EntryKind::Blob,
            hash: blob,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&wt, s, &mut written, None).unwrap();
    checkpoint(s);
    s.write_ref("main", &root).unwrap();
    (root, blob)
}

#[test]
fn crash8_kill_between_chunk_appends_torn_tail_orphans() {
    // p117: the torn-tail arithmetic is in PLAIN record offsets — pin the
    // uncompressed store (the compressed side has its own kill-during-
    // append recovery test in compressed_store.rs).
    let (dir, s) = pack_store_plain();
    let (root, blob) = commit_one_file(&s, b"/committed", b"v1");
    let data = dir.path().join(DATA_PACK_FILE);
    let data_before = file_len(&data);
    // a large write in flight: chunk A lands, chunk B is torn mid-record
    let ca = s.write_chunk(&pattern(4096)).unwrap();
    let cb = s.write_chunk(&pattern(8192)).unwrap();
    truncate(&data, data_before + chunk_record_len(4096) + 10);
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert!(s2.object_exists(&ca), "complete chunk survives");
    assert!(!s2.object_exists(&cb), "torn chunk record dropped");
    // the file being written was never committed: the tree is untouched
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    let wt = WorkingTree::new();
    rebuild_working_tree(&root, &s2, &wt).unwrap();
    assert!(wt.lookup(b"/committed").is_some());
    assert!(wt.lookup(b"/inflight").is_none());
    assert_eq!(s2.read_blob(&blob).unwrap(), b"v1");
    // restart consistent with the tier contract: orphans reclaimed by
    // compaction, roots re-verified afterwards
    s2.compact().expect("compact after torn crash");
    assert!(!s2.object_exists(&ca), "orphan chunk reclaimed");
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    let wt2 = WorkingTree::new();
    rebuild_working_tree(&root, &s2, &wt2).unwrap();
    assert_eq!(s2.read_blob(&blob).unwrap(), b"v1");
    let h = s2.write_blob(b"after recovery").unwrap();
    assert_eq!(s2.read_blob(&h).unwrap(), b"after recovery");
}

#[test]
fn crash9_kill_between_manifest_append_and_index_meta() {
    let (dir, s) = pack_store();
    let (root, blob) = commit_one_file(&s, b"/committed", b"v1");
    let meta = dir.path().join(META_LOG_FILE);
    // chunks durable-looking, manifest data record appended, then the crash
    // tears the manifest's Index envelope mid-record
    let content = pattern(agentvfs::object_store::CHUNK_SIZE + 5);
    let c1 = s.write_chunk(&content[..agentvfs::object_store::CHUNK_SIZE]).unwrap();
    let c2 = s.write_chunk(&content[agentvfs::object_store::CHUNK_SIZE..]).unwrap();
    let meta_before_manifest = file_len(&meta);
    let blob_hash = whole_blob_hash(&content);
    s.write_manifest(content.len() as u64, &[c1, c2], &blob_hash)
        .unwrap();
    truncate(&meta, meta_before_manifest + 20); // tear inside the 61-byte envelope
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert!(s2.object_exists(&c1));
    assert!(s2.object_exists(&c2));
    assert!(
        !s2.object_exists(&blob_hash),
        "manifest dropped by recovery: its index record was torn"
    );
    assert!(s2.read_blob(&blob_hash).is_err());
    assert_eq!(
        file_len(&meta),
        meta_before_manifest,
        "meta.log truncated to the valid prefix"
    );
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    assert_eq!(s2.read_blob(&blob).unwrap(), b"v1");
    // chunks (and the unindexed manifest record) are Tier-2 garbage:
    // reclaimed by compaction, tree re-verified
    s2.compact().expect("compact after torn crash");
    assert!(!s2.object_exists(&c1));
    assert!(!s2.object_exists(&c2));
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    let wt = WorkingTree::new();
    rebuild_working_tree(&root, &s2, &wt).unwrap();
    assert_eq!(s2.read_blob(&blob).unwrap(), b"v1");
}

#[test]
fn crash10_kill_mid_pass2_no_manifest_chunks_orphaned() {
    let (dir, s) = pack_store();
    let (root, blob) = commit_one_file(&s, b"/committed", b"v1");
    // pass 2 never finished: chunks appended, NO manifest record at all
    let c1 = s.write_chunk(&pattern(4096)).unwrap();
    let c2 = s.write_chunk(&pattern(4097)).unwrap();
    let _data_len = file_len(&dir.path().join(DATA_PACK_FILE));
    drop(s);

    let s2 = reopen_pack(dir.path());
    // the chunks are ordinary durable records (Tier 2 ≠ Tier 3): present,
    // but nothing references them and the tree is untouched
    assert!(s2.object_exists(&c1));
    assert!(s2.object_exists(&c2));
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    let wt = WorkingTree::new();
    rebuild_working_tree(&root, &s2, &wt).unwrap();
    assert_eq!(s2.read_blob(&blob).unwrap(), b"v1");
    s2.compact().expect("compact reclaims pre-checkpoint chunks");
    assert!(!s2.object_exists(&c1));
    assert!(!s2.object_exists(&c2));
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    let wt2 = WorkingTree::new();
    rebuild_working_tree(&root, &s2, &wt2).unwrap();
    assert_eq!(s2.read_blob(&blob).unwrap(), b"v1");
    let h = s2.write_blob(b"after recovery").unwrap();
    assert_eq!(s2.read_blob(&h).unwrap(), b"after recovery");
}

// ---------- regression: store_dump must not mutate a live store ----------

/// Regression for the agentvfs-fc checkpoint EIO (2026-08-08): store_dump
/// opened the store read-write (new_pack + init_layout), whose recovery
/// truncates data.pack/meta.log to the last consistent prefix. Against a
/// LIVE store — the daemon appends between checkpoint anchors — that cut
/// records the owner still referenced, and the next guest write went EIO.
/// store_dump must open read-only and never change a byte.
#[test]
fn store_dump_leaves_live_store_bytes_untouched() {
    let (dir, s) = pack_store();
    let (root, _blob) = commit_one_file(&s, b"/committed", b"v1");
    // a live owner's post-anchor append caught mid-write: an invalid tail
    // beyond the consistent prefix (recover() would truncate this away)
    let data = dir.path().join(DATA_PACK_FILE);
    let meta = dir.path().join(META_LOG_FILE);
    append_bytes(&data, b"\xde\xad\xbe\xefpartial-record-tail");
    let before_data = std::fs::read(&data).unwrap();
    let before_meta = std::fs::read(&meta).unwrap();
    let snap = dir.path().join(INDEX_SNAP_FILE);
    let before_snap = std::fs::read(&snap).expect("commit persisted index.snap");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_store_dump"))
        .arg(dir.path())
        .arg("--list")
        .output()
        .expect("run store_dump");
    assert!(out.status.success(), "store_dump failed: {out:?}");

    assert_eq!(std::fs::read(&data).unwrap(), before_data, "data.pack mutated");
    assert_eq!(std::fs::read(&meta).unwrap(), before_meta, "meta.log mutated");
    assert_eq!(
        std::fs::read(&snap).unwrap(),
        before_snap,
        "read-only open touched index.snap"
    );
    // and the dump is still functional: it lists the committed tree root
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&hash_to_hex(&root)), "missing root: {stdout}");

    // A read-only open must not create the cache either.
    std::fs::remove_file(&snap).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_store_dump"))
        .arg(dir.path())
        .arg("--list")
        .output()
        .expect("run store_dump");
    assert!(out.status.success(), "store_dump failed: {out:?}");
    assert!(!snap.exists(), "read-only open created index.snap");
}

// ---------- index snapshot cache: O(tail) opens ----------

/// Every written blob reads back its exact bytes, and the refs list
/// matches — the observable content of a recovered read state.
fn assert_store_state(s: &ObjectStore, blobs: &[(Hash, &[u8])], refs: &[(String, Hash)]) {
    let mut listed = s.list_refs().unwrap();
    listed.sort();
    let mut want_refs = refs.to_vec();
    want_refs.sort();
    assert_eq!(listed, want_refs, "refs");
    for (h, content) in blobs {
        assert!(s.object_exists(h), "missing object {}", hash_to_hex(h));
        assert_eq!(&s.read_blob(h).unwrap()[..], *content, "object bytes");
    }
}

#[test]
fn index_snap_open_matches_full_scan() {
    let (dir, s) = pack_store();
    // Two committed generations on two branches (the snapshot covers them).
    // commit_one_file writes "main" internally, so the second call moves it.
    let (root1, blob1) = commit_one_file(&s, b"/main", b"v1");
    s.write_ref("topic", &root1).unwrap();
    let (root2, blob2) = commit_one_file(&s, b"/topic", b"v2-more");
    let mut blobs: Vec<(Hash, &[u8])> = vec![(blob1, b"v1"), (blob2, b"v2-more")];
    let refs: Vec<(String, Hash)> = vec![("main".to_string(), root2), ("topic".to_string(), root1)];
    // Post-snapshot appends with no ref: the tail the adopted open re-scans.
    let t1 = s.write_blob(b"tail-one").unwrap();
    let t2 = s.write_blob(b"tail-two-longer").unwrap();
    blobs.push((t1, b"tail-one"));
    blobs.push((t2, b"tail-two-longer"));
    drop(s);
    let snap = dir.path().join(INDEX_SNAP_FILE);
    assert!(snap.exists(), "write_ref persists index.snap");

    // Open with the snapshot adopted.
    let with = reopen_pack(dir.path());
    assert_store_state(&with, &blobs, &refs);
    drop(with);
    // Open without it (full scan): byte-identical observable state.
    std::fs::remove_file(&snap).unwrap();
    let without = reopen_pack(dir.path());
    assert_store_state(&without, &blobs, &refs);
}

#[test]
fn index_snap_reopen_does_not_reparse_the_prefix() {
    let (dir, s) = pack_store();
    let (root, _) = commit_one_file(&s, b"/committed", b"v1");
    let (root2, _) = commit_one_file(&s, b"/second", b"v2");
    drop(s);
    let snap = dir.path().join(INDEX_SNAP_FILE);
    let snap_bytes = std::fs::read(&snap).unwrap();
    let meta = dir.path().join(META_LOG_FILE);
    let data = dir.path().join(DATA_PACK_FILE);

    // Corrupt the FIRST meta envelope's payload (offset 8 magic + 5 header
    // + 10 into the payload = 23): a full re-parse stops there and loses
    // both Heads. Plus garbage tails past the snapshot's extents.
    let f = std::fs::OpenOptions::new().write(true).open(&meta).unwrap();
    f.write_at(b"\xff", 23).unwrap();
    drop(f);
    append_bytes(&meta, b"\xaa\xbb\xccpartial-tail");
    append_bytes(&data, b"\xdd\xee");

    // The adopted open trusts the prefix: the heads survive, the garbage
    // tails are scanned out and truncated. A clean reopen rewrites nothing.
    let s2 = reopen_pack(dir.path());
    assert_eq!(
        s2.read_ref("main").unwrap(),
        Some(root2),
        "trusted prefix adopted (a full scan would lose the heads)"
    );
    assert_eq!(
        std::fs::read(&snap).unwrap(),
        snap_bytes,
        "a clean reopen does not rewrite the snapshot"
    );
    drop(s2);

    // Negative control: without the cache the same files full-scan to the
    // corrupted envelope — the heads are gone.
    std::fs::remove_file(&snap).unwrap();
    let s3 = reopen_pack(dir.path());
    assert_eq!(s3.read_ref("main").unwrap(), None, "full scan stops at the corrupt envelope");
    let _ = root;
}

#[test]
fn index_snap_corrupt_or_truncated_falls_back_to_full_scan() {
    let (dir, s) = pack_store();
    let (root, blob) = commit_one_file(&s, b"/f", b"payload");
    drop(s);
    let snap = dir.path().join(INDEX_SNAP_FILE);

    // Corrupt snapshot bytes (trailing garbage shifts the checksum split).
    append_bytes(&snap, b"\x00");
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(root), "corrupt cache: full scan");
    assert_eq!(s2.read_blob(&blob).unwrap(), b"payload");
    drop(s2);
    // The RW open re-persisted a valid cache.
    let snap_bytes = std::fs::read(&snap).unwrap();

    // Recover-truncate both files below the snapshotted extents (crash5
    // shape): the cache is invalid against the shorter files.
    truncate(&dir.path().join(DATA_PACK_FILE), 8);
    truncate(&dir.path().join(META_LOG_FILE), 8);
    let s3 = reopen_pack(dir.path());
    assert_eq!(s3.read_ref("main").unwrap(), None, "truncated store opens empty");
    assert!(!s3.object_exists(&blob));
    drop(s3);
    // ... and the cache self-healed to the empty state (not the stale one).
    let snap_after = std::fs::read(&snap).unwrap();
    assert_ne!(snap_after, snap_bytes, "RW open re-persisted after the truncate");
}

#[test]
fn index_snap_corrupt_cache_still_catches_prefix_corruption() {
    // crash7's fsynced-region rule on the fallback path: corrupt a payload
    // byte before the head anchor AND break the cache — the full scan must
    // still refuse to open.
    let (dir, s) = pack_store();
    let ha = s.write_blob(b"aaaa").unwrap();
    checkpoint(&s);
    s.write_ref("main", &ha).unwrap();
    checkpoint(&s);
    drop(s);
    let data = dir.path().join(DATA_PACK_FILE);
    let f = std::fs::OpenOptions::new().write(true).open(&data).unwrap();
    f.write_at(b"X", 29).unwrap();
    drop(f);
    append_bytes(&dir.path().join(INDEX_SNAP_FILE), b"\x00");
    let s2 = ObjectStore::new_pack(dir.path());
    match s2.init_layout() {
        Err(CasError::Corrupt(_)) => {}
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

#[test]
fn index_snap_shared_meta_log_persist_uses_true_file_end() {
    // The rollback path's interleave: the daemon (FS store) stays open
    // while a memsnap split flushes IndexMem envelopes into the shared
    // meta.log. The daemon's append bookkeeping then lags the real file;
    // a write_ref that persisted that stale length would plant a
    // mid-envelope trusted extent, and the next adopted open would
    // truncate meta.log to it — destroying the fsynced flush (the live
    // 2026-08-09 agentvfs-fc failure).
    let (dir, s) = pack_store();
    let (root, _blob) = commit_one_file(&s, b"/committed", b"v1");

    // The split flushes IndexMem envelopes while `s` stays open.
    let mut m = MemStore::open(dir.path()).unwrap();
    let mut mem_hashes = Vec::new();
    for i in 0..40u32 {
        let body = format!("mem record {i}").into_bytes();
        mem_hashes.push((m.write_record(b"chunk", &body).unwrap(), body));
    }
    m.commit().unwrap();
    drop(m);
    let meta = dir.path().join(META_LOG_FILE);
    let meta_len = file_len(&meta);

    // The daemon keeps writing (its bookkeeping is now stale) and commits
    // a ref — the persist must use the true envelope-boundary file end.
    let h2 = s.write_blob(b"post-split guest work").unwrap();
    checkpoint(&s);
    s.write_ref("main", &root).unwrap();
    let snap_bytes = std::fs::read(dir.path().join(INDEX_SNAP_FILE)).unwrap();
    assert!(
        snap_bytes.len() > 8 + 4 + 56 + 8,
        "snapshot carries the fixed header"
    );
    // A mid-envelope extent would truncate the shared log on the next
    // open: with the flush intact, every mem record still resolves. The
    // daemon drops first — one live writer per store (it stayed open
    // through the split and the stale-bookkeeping write_ref above, which
    // is what this test exercises).
    drop(s);
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    assert_eq!(s2.read_blob(&h2).unwrap(), b"post-split guest work");
    let m2 = MemStore::open(dir.path()).unwrap();
    for (h, body) in &mem_hashes {
        assert_eq!(
            &m2.read_record(b"chunk", h).unwrap()[..],
            &body[..],
            "IndexMem flush survives the shared-log reopen"
        );
    }
    assert_eq!(file_len(&meta), meta_len + 61 + head_record_len("main"));
}

// ---------- p68: the FS half's data.idx table + heads snap ----------

#[test]
fn data_idx_written_by_write_ref_and_adopted_on_reopen() {
    // Small store: every write_ref merges (the SMALL-clause cadence), so
    // data.idx exists after the first one. The adopted open then trusts
    // the table's prefix — planted corruption BEFORE the coverage does
    // not stop it (the no-heads-source negative control loses the heads
    // to a full scan there).
    let (dir, s) = pack_store();
    let (root, blob) = commit_one_file(&s, b"/committed", b"v1");
    let (root2, blob2) = commit_one_file(&s, b"/second", b"v2");
    drop(s);
    let idx = dir.path().join(DATA_IDX_FILE);
    assert!(idx.exists(), "write_ref merged data.idx (small-store cadence)");
    let idx_bytes = std::fs::read(&idx).unwrap();
    let meta = dir.path().join(META_LOG_FILE);

    // Corrupt the FIRST meta envelope's payload: a full re-parse stops
    // there and loses both Heads; the adopted table trusts the prefix.
    let f = std::fs::OpenOptions::new().write(true).open(&meta).unwrap();
    f.write_at(b"\xff", 23).unwrap();
    drop(f);

    let s2 = reopen_pack(dir.path());
    assert_eq!(
        s2.read_ref("main").unwrap(),
        Some(root2),
        "trusted prefix adopted (a full scan would lose the heads)"
    );
    assert_eq!(s2.read_blob(&blob).unwrap(), b"v1");
    assert_eq!(s2.read_blob(&blob2).unwrap(), b"v2");
    assert_eq!(
        std::fs::read(&idx).unwrap(),
        idx_bytes,
        "a clean reopen does not rewrite the table"
    );
    drop(s2);
    let _ = root;

    // Negative control: no heads source (the snap removed) — the table
    // is not adopted either, and the full scan dies at the corrupt
    // envelope.
    std::fs::remove_file(dir.path().join(INDEX_SNAP_FILE)).unwrap();
    let s3 = reopen_pack(dir.path());
    assert_eq!(s3.read_ref("main").unwrap(), None);
}

#[test]
fn data_idx_torn_table_falls_back_and_self_heals() {
    // A torn/corrupt data.idx fails the trailer verify: the open falls
    // back to the full scan (state correct), and the RW open's cadence
    // merge re-establishes the table right there (cold baseline), to the
    // deterministic same bytes.
    let (dir, s) = pack_store();
    let (root, blob) = commit_one_file(&s, b"/f", b"payload");
    drop(s);
    let idx = dir.path().join(DATA_IDX_FILE);
    let good = std::fs::read(&idx).unwrap();

    append_bytes(&idx, b"\x00"); // the trailer now rejects it
    assert_eq!(std::fs::read(&idx).unwrap().len(), good.len() + 1);
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(root), "corrupt table: full scan");
    assert_eq!(s2.read_blob(&blob).unwrap(), b"payload");
    drop(s2);
    assert_eq!(
        std::fs::read(&idx).unwrap(),
        good,
        "the RW open's due merge re-wrote the table (deterministic bytes)"
    );
    // And the next clean reopen adopts it.
    let s3 = reopen_pack(dir.path());
    assert_eq!(s3.read_ref("main").unwrap(), Some(root));
    assert_eq!(s3.read_blob(&blob).unwrap(), b"payload");
}

/// Hand-build a pre-p68 index.snap (version 1: the migration reader's
/// format): magic ‖ version ‖ pack identities ‖ d0 ‖ trusted extents ‖
/// heads ‖ the offset-sorted index ‖ checksum. Only the tests write this
/// file anymore.
fn plant_index_snap_v1(
    dir: &Path,
    heads: &[(&str, Hash, u64)],
    entries: &[(Hash, u64, u64)],
    d0: u64,
    data_len: u64,
    meta_len: u64,
) {
    use std::os::unix::fs::MetadataExt;
    let ids = |name: &str| {
        let m = std::fs::metadata(dir.join(name)).unwrap();
        (m.dev(), m.ino())
    };
    let (data_dev, data_ino) = ids(DATA_PACK_FILE);
    let (meta_dev, meta_ino) = ids(META_LOG_FILE);
    let mut b = Vec::new();
    b.extend_from_slice(b"avpisnap");
    b.extend_from_slice(&1u32.to_le_bytes());
    for v in [data_dev, data_ino, meta_dev, meta_ino, d0, data_len, meta_len] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&(heads.len() as u32).to_le_bytes());
    for (name, root, seqno) in heads {
        b.extend_from_slice(&(name.len() as u16).to_le_bytes());
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(&root.0);
        b.extend_from_slice(&seqno.to_le_bytes());
    }
    let mut sorted = entries.to_vec();
    sorted.sort_by_key(|(_, offset, _)| *offset);
    b.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    for (h, offset, record_len) in sorted {
        b.extend_from_slice(&h.0);
        b.extend_from_slice(&offset.to_le_bytes());
        b.extend_from_slice(&record_len.to_le_bytes());
    }
    let c = blake3::hash(&b);
    b.extend_from_slice(&c.as_bytes()[..8]);
    std::fs::write(dir.join(INDEX_SNAP_FILE), &b).unwrap();
}

#[test]
fn data_idx_v1_snap_migration() {
    // A pre-p68 store: a v1 index.snap (extents + heads + inline index)
    // and no data.idx. The open adopts the snap wholesale (blob and ref
    // resolve — the inline map is the delta over an empty base); the next
    // write_ref rewrites the snap as v2 (heads only) and its merge writes
    // data.idx; a second reopen runs on the new cache generation alone.
    let (dir, s) = pack_store();
    let hb = s.write_blob(b"migration payload").unwrap();
    checkpoint(&s);
    s.write_ref("main", &hb).unwrap();
    drop(s);
    let snap = dir.path().join(INDEX_SNAP_FILE);
    let idx = dir.path().join(DATA_IDX_FILE);
    let data_len = file_len(&dir.path().join(DATA_PACK_FILE));
    let meta_len = file_len(&dir.path().join(META_LOG_FILE));

    // Roll back to the pre-p68 shape: no table, a v1 snap covering all of
    // it (the single blob's record starts at the magic).
    std::fs::remove_file(&idx).unwrap();
    plant_index_snap_v1(
        dir.path(),
        &[("main", hb, 1)],
        &[(hb, 8, data_len - 8)],
        data_len,
        data_len,
        meta_len,
    );

    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_blob(&hb).unwrap(), b"migration payload", "v1 snap adopted");
    assert_eq!(s2.read_ref("main").unwrap(), Some(hb));
    assert!(!idx.exists(), "a clean migration reopen does not merge yet");
    // The next write_ref completes the migration: v2 snap + data.idx.
    s2.write_ref("main", &hb).unwrap();
    let snap_bytes = std::fs::read(&snap).unwrap();
    assert_eq!(
        u32::from_le_bytes(snap_bytes[8..12].try_into().unwrap()),
        2,
        "write_ref rewrote the snap as v2 (heads only)"
    );
    assert!(idx.exists(), "the due merge wrote data.idx");
    drop(s2);

    let s3 = reopen_pack(dir.path());
    assert_eq!(s3.read_blob(&hb).unwrap(), b"migration payload");
    assert_eq!(s3.read_ref("main").unwrap(), Some(hb));
}

#[test]
fn data_idx_merge_lag_delta_only_reopen() {
    // The FS half of the two-tier steady state at store scale: past
    // PACK_IDX_MERGE_SMALL the merge fires only at the envelope lag (p67:
    // size-proportional, the 4 MiB floor at this index size). write_ref A
    // crosses the lag (the table is written); write_ref B does not (the
    // table is byte-identical afterwards — B lives in the delta only);
    // the reopen resolves A from the base and B from the tail replay.
    let (dir, s) = pack_store();
    let idx = dir.path().join(DATA_IDX_FILE);

    // 61 B per Index envelope: 70k records ≈ 4.3 MiB > the 4 MiB floor
    // lag (70k entries' proportional term is ~193 KiB, under the floor).
    let mut hashes = Vec::new();
    for i in 0..70_000u32 {
        hashes.push(s.write_blob(format!("lag-fill object {i}").as_bytes()).unwrap());
    }
    checkpoint(&s);
    s.write_ref("main", &hashes[0]).unwrap();
    assert!(idx.exists(), "crossing the lag merges");
    let idx_a = std::fs::read(&idx).unwrap();

    let hb = s.write_blob(b"delta-only object").unwrap();
    checkpoint(&s);
    s.write_ref("main", &hashes[1]).unwrap();
    assert_eq!(
        std::fs::read(&idx).unwrap(),
        idx_a,
        "below the lag the write_ref does not rewrite the table"
    );
    drop(s);

    let s2 = reopen_pack(dir.path());
    for h in hashes.iter().step_by(9973) {
        assert!(s2.object_exists(h), "base entry resolves");
    }
    assert_eq!(
        s2.read_blob(&hb).unwrap(),
        b"delta-only object",
        "the delta-only write_ref replays from its fsynced envelope"
    );
}

#[test]
fn mem_idx_open_adopts_and_falls_back() {
    // The p66 adopt/fallback drill on the mem half's cache — now the
    // sorted mem.idx table: a valid table is adopted (the tail past its
    // watermarks re-scans), a corrupt table falls back to the envelope
    // harvest, and an adopted table's prefix is TRUSTED (a full re-harvest
    // would stop at a planted bad envelope).
    let (dir, _s) = pack_store();
    let body1 = b"mem record one".as_slice();
    let body2 = b"mem record two, longer".as_slice();
    let body3 = b"mem record three".as_slice();
    let idx = dir.path().join(MEM_IDX_FILE);
    let meta = dir.path().join(META_LOG_FILE);

    let mut m = MemStore::open(dir.path()).unwrap();
    assert!(!idx.exists(), "opens never write the mem.idx table");
    let h1 = m.write_record(b"chunk", body1).unwrap();
    m.commit().unwrap();
    assert!(idx.exists(), "small index: commit merges into mem.idx");
    let h2 = m.write_record(b"chunk", body2).unwrap();
    m.commit().unwrap();
    let idx_s2 = std::fs::read(&idx).unwrap();
    // A third commit, then its table is rolled back by hand — the crash
    // window the tail exists for: h3's envelopes are fsynced in meta.log
    // but the table still names the previous commit's extents.
    let h3 = m.write_record(b"chunk", body3).unwrap();
    m.commit().unwrap();
    let idx_s3 = std::fs::read(&idx).unwrap();
    let want_mem_len = m.mem_len();
    drop(m);

    // Adopted open: the tail past the stale table re-scans h3's record and
    // envelope; every record resolves. Opens never rewrite the table.
    std::fs::write(&idx, &idx_s2).unwrap();
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.mem_len(), want_mem_len);
    assert_eq!(m2.read_record(b"chunk", &h1).unwrap(), body1);
    assert_eq!(m2.read_record(b"chunk", &h2).unwrap(), body2);
    assert_eq!(m2.read_record(b"chunk", &h3).unwrap(), body3, "tail harvest");
    assert_eq!(
        std::fs::read(&idx).unwrap(),
        idx_s2,
        "opens never rewrite the mem.idx table"
    );
    drop(m2);

    // Corrupt the table (the trailer rejects it): the full harvest finds
    // the same state.
    append_bytes(&idx, b"\x00");
    let m3 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m3.mem_len(), want_mem_len, "corrupt table: full scan");
    assert_eq!(m3.read_record(b"chunk", &h3).unwrap(), body3);
    drop(m3);

    // Proof the adopted open trusts the prefix: restore the valid table,
    // corrupt the FIRST meta envelope (a full re-harvest stops there and
    // loses every record).
    std::fs::write(&idx, &idx_s3).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(&meta).unwrap();
    f.write_at(b"\xff", 20).unwrap(); // inside the first envelope's payload
    drop(f);
    let m4 = MemStore::open(dir.path()).unwrap();
    assert_eq!(
        m4.read_record(b"chunk", &h3).unwrap(),
        body3,
        "trusted prefix adopted (a full harvest would lose the records)"
    );
    drop(m4);
    std::fs::remove_file(&idx).unwrap();
    let m5 = MemStore::open(dir.path()).unwrap();
    assert!(
        m5.read_record(b"chunk", &h3).is_err(),
        "full harvest stops at the corrupt envelope"
    );
}

/// Hand-build a pre-p66 index-mem.snap (the migration reader's format):
/// magic ‖ version ‖ pack identities ‖ watermarks ‖ the offset-sorted
/// index ‖ checksum. Only the tests write this file anymore.
fn plant_mem_snap(dir: &Path, entries: &[(Hash, u64, u64)], mem_len: u64, meta_end: u64) {
    use std::os::unix::fs::MetadataExt;
    let ids = |name: &str| {
        let m = std::fs::metadata(dir.join(name)).unwrap();
        (m.dev(), m.ino())
    };
    let (mem_dev, mem_ino) = ids(MEM_PACK_FILE);
    let (meta_dev, meta_ino) = ids(META_LOG_FILE);
    let mut b = Vec::new();
    b.extend_from_slice(b"avpmsnap");
    b.extend_from_slice(&1u32.to_le_bytes());
    for v in [mem_dev, mem_ino, meta_dev, meta_ino, mem_len, meta_end] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (h, offset, record_len) in entries {
        b.extend_from_slice(&h.0);
        b.extend_from_slice(&offset.to_le_bytes());
        b.extend_from_slice(&record_len.to_le_bytes());
    }
    let c = blake3::hash(&b);
    b.extend_from_slice(&c.as_bytes()[..8]);
    std::fs::write(dir.join(MEM_SNAP_FILE), &b).unwrap();
}

#[test]
fn mem_idx_snap_migration() {
    // A pre-p66 store: index-mem.snap on disk, no mem.idx. The open adopts
    // the snap as the two-tier delta (records resolve), the next merge
    // writes mem.idx and REMOVES the snap, and a second reopen runs on the
    // table alone.
    let (dir, _s) = pack_store();
    let body_a = b"pre-p66 committed record".as_slice();
    let body_b = b"post-migration record".as_slice();
    let idx = dir.path().join(MEM_IDX_FILE);
    let snap = dir.path().join(MEM_SNAP_FILE);
    let meta = dir.path().join(META_LOG_FILE);

    let mut m = MemStore::open(dir.path()).unwrap();
    let ha = m.write_record(b"chunk", body_a).unwrap();
    m.commit().unwrap();
    let mem_len_a = m.mem_len();
    let meta_end_a = file_len(&meta);
    drop(m);
    // Roll the store back to a pre-p66 shape: no table, a snap covering
    // commit A (offset 8 — the first record — with A's length).
    std::fs::remove_file(&idx).unwrap();
    plant_mem_snap(dir.path(), &[(ha, 8, mem_len_a - 8)], mem_len_a, meta_end_a);

    // The snap is the delta: A resolves; the table does not exist yet.
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(
        m2.read_record(b"chunk", &ha).unwrap(),
        body_a,
        "snap adopted as the delta"
    );
    drop(m2);

    // The next commit's merge writes mem.idx and removes the snap.
    let mut m3 = MemStore::open(dir.path()).unwrap();
    let hb = m3.write_record(b"chunk", body_b).unwrap();
    m3.commit().unwrap();
    assert!(idx.exists(), "the first merge writes mem.idx");
    assert!(!snap.exists(), "a successful merge removes the stale snap");
    drop(m3);

    let m4 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m4.read_record(b"chunk", &ha).unwrap(), body_a, "merged base");
    assert_eq!(m4.read_record(b"chunk", &hb).unwrap(), body_b, "merged delta");
}

#[test]
fn mem_idx_stale_cache_open_replays_envelope_tail() {
    // Big stores merge only on the lag, so the on-disk table is stale BY
    // DESIGN — its recorded (mem_len, meta_end) watermarks bound the
    // open's re-harvest into the delta, and every commit since the merge
    // is replayed from its fsynced IndexMem envelopes. The drill (the p65
    // shape, on the p66 file): commit A (merged), commit B (its table
    // rolled back by hand — the steady state the cadence leaves behind),
    // reopen: both resolve.
    let (dir, _s) = pack_store();
    let body_a = b"record from merged commit A".as_slice();
    let body_b = b"record from unmerged commit B".as_slice();
    let idx = dir.path().join(MEM_IDX_FILE);

    let mut m = MemStore::open(dir.path()).unwrap();
    let ha = m.write_record(b"chunk", body_a).unwrap();
    m.commit().unwrap();
    assert!(idx.exists(), "small index: commit A merges (the cadence carve-out)");
    let idx_a = std::fs::read(&idx).unwrap();

    let hb = m.write_record(b"chunk", body_b).unwrap();
    m.commit().unwrap();
    let want_mem_len = m.mem_len();
    drop(m);

    // Roll the table back to commit A's coverage: B's envelopes are
    // fsynced in meta.log but the table does not name them.
    std::fs::write(&idx, &idx_a).unwrap();
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.mem_len(), want_mem_len, "mem.pack tail re-scanned");
    assert_eq!(m2.read_record(b"chunk", &ha).unwrap(), body_a, "merged record");
    assert_eq!(
        m2.read_record(b"chunk", &hb).unwrap(),
        body_b,
        "envelope tail replayed into the delta: the unmerged commit is never lost"
    );
    assert_eq!(
        std::fs::read(&idx).unwrap(),
        idx_a,
        "opens never rewrite the (stale) mem.idx table"
    );
    drop(m2);

    // The reopened store's next commit (small index) re-merges, covering
    // both records — the cache self-heals from its stale state.
    let mut m3 = MemStore::open(dir.path()).unwrap();
    m3.commit().unwrap();
    let idx_c = std::fs::read(&idx).unwrap();
    assert_ne!(idx_c, idx_a, "the next due merge re-covers the tail");
}

#[test]
fn mem_idx_stale_cache_torn_tail_recovers_committed_records() {
    // p66 crash drill (crash1/crash3 shape on the mem half): the on-disk
    // table covers commit A; commit B's envelopes are fsynced past it; the
    // crash leaves a torn IndexMem envelope mid-flush and a torn mem.pack
    // record. Reopen: A and B resolve and the torn bytes end the scan
    // prefixes (the read-side recovery shape of
    // torn_mem_tail_ends_scan_without_losing_committed_records).
    let (dir, _s) = pack_store();
    let body_a = b"merged commit".as_slice();
    let body_b = b"fsynced but unmerged commit".as_slice();
    let idx = dir.path().join(MEM_IDX_FILE);
    let meta = dir.path().join(META_LOG_FILE);
    let memp = dir.path().join(MEM_PACK_FILE);

    let mut m = MemStore::open(dir.path()).unwrap();
    let ha = m.write_record(b"chunk", body_a).unwrap();
    m.commit().unwrap();
    let idx_a = std::fs::read(&idx).unwrap();
    let hb = m.write_record(b"chunk", body_b).unwrap();
    m.commit().unwrap();
    let want_mem_len = m.mem_len();
    let want_meta_len = file_len(&meta);
    drop(m);

    std::fs::write(&idx, &idx_a).unwrap();
    // Torn tails: a half-written IndexMem envelope (kind + partial header)
    // and a half-written mem.pack record.
    append_bytes(&meta, b"\x03\x30\x00\x00");
    append_bytes(&memp, b"AVD1\x10\x00");
    assert!(file_len(&meta) > want_meta_len);

    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.mem_len(), want_mem_len, "torn mem.pack record ends the prefix");
    assert_eq!(m2.read_record(b"chunk", &ha).unwrap(), body_a);
    assert_eq!(
        m2.read_record(b"chunk", &hb).unwrap(),
        body_b,
        "committed envelopes past the stale table survive the crash"
    );
}

#[test]
fn mem_idx_torn_falls_back_to_envelopes() {
    // A torn/garbage table is never adopted: the open falls back to the
    // envelope rescan (the rare path — the whole map becomes the delta),
    // every record resolves, and the next commit's merge re-establishes a
    // valid table.
    let (dir, _s) = pack_store();
    let body_a = b"record one".as_slice();
    let body_b = b"record two".as_slice();
    let idx = dir.path().join(MEM_IDX_FILE);

    let mut m = MemStore::open(dir.path()).unwrap();
    let ha = m.write_record(b"chunk", body_a).unwrap();
    let hb = m.write_record(b"chunk", body_b).unwrap();
    m.commit().unwrap();
    let want_mem_len = m.mem_len();
    drop(m);

    // Torn: the table's second half never made it (the crash window the
    // tmp+rename normally makes impossible — here by hand).
    let len = file_len(&idx);
    truncate(&idx, len / 2);
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.mem_len(), want_mem_len);
    assert_eq!(m2.read_record(b"chunk", &ha).unwrap(), body_a);
    assert_eq!(m2.read_record(b"chunk", &hb).unwrap(), body_b);
    drop(m2);

    // The next commit re-merges (the fallback's whole map is the delta), so
    // a valid table is back; a flipped byte inside it is rejected by the
    // trailer just the same.
    let mut m3 = MemStore::open(dir.path()).unwrap();
    m3.commit().unwrap();
    drop(m3);
    let f = std::fs::OpenOptions::new().write(true).open(&idx).unwrap();
    f.write_at(b"\xff", 1200).unwrap(); // inside the hashes/offsets region
    drop(f);
    let m4 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m4.read_record(b"chunk", &ha).unwrap(), body_a);
    assert_eq!(m4.read_record(b"chunk", &hb).unwrap(), body_b);
}

#[test]
fn mem_idx_merge_lag_delta_only_reopen() {
    // The real two-tier steady state at store scale: past
    // PACK_IDX_MERGE_SMALL the merge fires only at the envelope lag (p67:
    // size-proportional, the 4 MiB floor at this index size). Commit A
    // crosses the lag (the table is written); commit B does not (the
    // table is byte-identical afterwards — B lives in the delta only);
    // the reopen resolves A from the base and B from the one-envelope
    // tail replay.
    let (dir, _s) = pack_store();
    let idx = dir.path().join(MEM_IDX_FILE);

    let mut m = MemStore::open(dir.path()).unwrap();
    // 61 B per IndexMem envelope: 70k records ≈ 4.3 MiB > the 4 MiB floor
    // lag (70k entries' proportional term is ~193 KiB, under the floor).
    let n = 70_000u32;
    let mut hashes = Vec::with_capacity(n as usize);
    for i in 0..n {
        let body = format!("lag-fill record {i}");
        hashes.push(m.write_record(b"chunk", body.as_bytes()).unwrap());
    }
    m.commit().unwrap();
    assert!(idx.exists(), "crossing the lag merges");
    let idx_a = std::fs::read(&idx).unwrap();

    let body_b = b"delta-only commit".as_slice();
    let hb = m.write_record(b"chunk", body_b).unwrap();
    m.commit().unwrap();
    assert_eq!(
        std::fs::read(&idx).unwrap(),
        idx_a,
        "below the lag the commit does not rewrite the table"
    );
    drop(m);

    let m2 = MemStore::open(dir.path()).unwrap();
    for h in hashes.iter().step_by(9973) {
        assert!(m2.contains(h), "base entry resolves");
    }
    assert_eq!(
        m2.read_record(b"chunk", &hb).unwrap(),
        body_b,
        "the delta-only commit replays from its fsynced envelope"
    );
}

// ---------- p69: meta.log prefix compaction (compact_meta) ----------

/// p69 helper: the .idx table header's b_len (the meta.log coverage
/// watermark) — magic(8) ‖ version(4) ‖ 4 ids(32) ‖ a_len(8) ‖ b_len(8).
fn idx_b_len(path: &Path) -> u64 {
    let b = std::fs::read(path).expect("read idx");
    u64::from_le_bytes(b[52..60].try_into().unwrap())
}

/// p69 helper: parse meta.log's envelope stream into (offset, kind,
/// payload) triples (whole valid envelopes only — these stores have no
/// torn tails).
fn parse_meta_envelopes(bytes: &[u8]) -> Vec<(u64, u8, Vec<u8>)> {
    assert_eq!(&bytes[..8], META_FILE_MAGIC);
    let mut out = Vec::new();
    let mut pos = 8usize;
    while pos + 13 <= bytes.len() {
        let kind = bytes[pos];
        let len = u32::from_le_bytes(bytes[pos + 1..pos + 5].try_into().unwrap()) as usize;
        assert!(pos + 13 + len <= bytes.len(), "envelope overruns the file");
        out.push((pos as u64, kind, bytes[pos + 5..pos + 5 + len].to_vec()));
        pos += 13 + len;
    }
    assert_eq!(pos, bytes.len(), "a whole-envelope stream");
    out
}

fn store_version(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("version")).unwrap()
}

/// p117: the suite's creation default flipped to compressed ("3\n"). The
/// compact_meta tests assert the version TRANSITION rule (compact bumps
/// the base version to its +4 compacted form), not a constant: read the
/// actually-created version and compute the expectation.
fn compacted_form(v: &str) -> String {
    match v {
        "2\n" => "6\n".to_string(),
        "3\n" => "7\n".to_string(),
        other => panic!("unexpected created store version {other:?}"),
    }
}

/// p117: tests whose SUBJECT is the plain (uncompressed) record format pin
/// the creation opt-out explicitly; the env is read once at init_layout.
/// The lock serializes the pin window against the other pinned tests (the
/// env is process-global; a concurrent unpinned test in the window simply
/// gets a v2 store, which it never distinguishes).
static PLAIN_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn pack_store_plain() -> (tempfile::TempDir, ObjectStore) {
    let _guard = PLAIN_ENV_LOCK.lock().unwrap();
    std::env::set_var("AGENTVFS_STORE_ZSTD", "0");
    let out = pack_store();
    std::env::remove_var("AGENTVFS_STORE_ZSTD");
    out
}

#[test]
fn compact_meta_end_to_end() {
    // Both halves written, two branches, both tables merged (the small-
    // store cadence merges per write_ref/commit); the mem commit lands
    // last, so its IndexMem envelopes are the kept suffix past C = the
    // data table's watermark.
    let (dir, s) = pack_store();
    let (root1, blob1) = commit_one_file(&s, b"/first", b"v1");
    s.write_ref("dev", &root1).unwrap();
    let (root2, blob2) = commit_one_file(&s, b"/second", b"v2");
    let mut m = MemStore::open(dir.path()).unwrap();
    let mh1 = m.write_record(b"chunk", b"mem one").unwrap();
    let mh2 = m.write_record(b"chunk", b"mem two").unwrap();
    m.commit().unwrap();
    drop(m);

    let meta = dir.path().join(META_LOG_FILE);
    let old_meta_len = file_len(&meta);
    let data_b0 = idx_b_len(&dir.path().join(DATA_IDX_FILE));
    let mem_b0 = idx_b_len(&dir.path().join(MEM_IDX_FILE));
    let cutoff = data_b0.min(mem_b0);
    assert!(data_b0 < mem_b0, "the mem commit's envelopes are the kept suffix");
    assert_eq!(mem_b0, old_meta_len, "the last merge covered the whole log");
    // p117: the created version is the suite default ("3\n" since the
    // compression flip); the compaction bumps it to the +4 form.
    let created_ver = store_version(dir.path());

    let carried_prefix = 8 + head_record_len("main") + head_record_len("dev");
    let rep = match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Done(r) => r,
        CompactMetaOutcome::Noop(reason) => panic!("expected a compaction: {reason}"),
    };
    assert_eq!(rep.cutoff, cutoff);
    assert_eq!(rep.reclaimed, (cutoff - 8).saturating_sub(carried_prefix - 8), "net shrink = dropped span minus carried heads (saturating)");
    assert_eq!(rep.carried_heads, 2, "main + dev carried");
    assert_eq!(rep.meta_len, carried_prefix + (old_meta_len - cutoff));
    assert_eq!(file_len(&meta), rep.meta_len, "meta.log shrank to carried + kept");
    assert_eq!(
        rep.version,
        (
            created_ver.trim_end().to_string(),
            compacted_form(&created_ver).trim_end().to_string()
        )
    );
    assert_eq!(
        store_version(dir.path()),
        compacted_form(&created_ver),
        "the version gate bumped first"
    );
    // Both tables rebased on disk: same entries, rebased b_len.
    assert_eq!(rep.data_b_len, (data_b0, data_b0 - cutoff + carried_prefix));
    assert_eq!(rep.mem_b_len, (mem_b0, mem_b0 - cutoff + carried_prefix));
    assert_eq!(idx_b_len(&dir.path().join(DATA_IDX_FILE)), rep.data_b_len.1);
    assert_eq!(idx_b_len(&dir.path().join(MEM_IDX_FILE)), rep.mem_b_len.1);

    // The live store keeps working, and a post-compact commit merges past
    // the rebased coverage (the idx_meta_end rebase didn't break the lag
    // math — the small-store cadence merges every write_ref regardless).
    assert_eq!(s.read_ref("main").unwrap(), Some(root2));
    assert_eq!(s.read_ref("dev").unwrap(), Some(root1));
    assert_eq!(s.read_blob(&blob1).unwrap(), b"v1");
    assert_eq!(s.read_blob(&blob2).unwrap(), b"v2");
    let (root3, blob3) = commit_one_file(&s, b"/third", b"v3");
    assert_eq!(s.read_blob(&blob3).unwrap(), b"v3");
    assert!(
        idx_b_len(&dir.path().join(DATA_IDX_FILE)) > rep.data_b_len.1,
        "the post-compact merge advances past the rebased watermark"
    );
    // The mem half reopens against the rebased table and merges past it.
    let mut m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.read_record(b"chunk", &mh1).unwrap(), b"mem one");
    assert_eq!(m2.read_record(b"chunk", &mh2).unwrap(), b"mem two");
    let mh3 = m2.write_record(b"chunk", b"mem three").unwrap();
    m2.commit().unwrap();
    assert!(
        idx_b_len(&dir.path().join(MEM_IDX_FILE)) > rep.mem_b_len.1,
        "the post-compact mem merge advances past the rebased watermark"
    );
    drop(m2);
    drop(s);

    // RW reopen: every branch head and object resolves.
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(root3));
    assert_eq!(s2.read_ref("dev").unwrap(), Some(root1));
    assert_eq!(s2.read_blob(&blob1).unwrap(), b"v1");
    assert_eq!(s2.read_blob(&blob2).unwrap(), b"v2");
    assert_eq!(s2.read_blob(&blob3).unwrap(), b"v3");
    drop(s2);
    // RO reopen (the layered-parent path): same reads.
    let s3 = ObjectStore::new_pack_read_only(dir.path()).unwrap();
    assert_eq!(s3.read_ref("main").unwrap(), Some(root3));
    assert_eq!(s3.read_blob(&blob3).unwrap(), b"v3");
    drop(s3);
    let m3 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m3.read_record(b"chunk", &mh3).unwrap(), b"mem three");
}

#[test]
fn compact_meta_cutoff_is_min_of_table_watermarks() {
    // Stagger the merges: the mem commit FIRST (its watermark stops
    // there), the FS commit after — C = mem.idx.b_len < data.idx.b_len.
    let (dir, s) = pack_store();
    let mut m = MemStore::open(dir.path()).unwrap();
    let mh = m.write_record(b"chunk", b"mem payload").unwrap();
    m.commit().unwrap();
    drop(m);
    let (root, blob) = commit_one_file(&s, b"/f", b"fs payload");
    let meta = dir.path().join(META_LOG_FILE);
    let mem_b0 = idx_b_len(&dir.path().join(MEM_IDX_FILE));
    let data_b0 = idx_b_len(&dir.path().join(DATA_IDX_FILE));
    assert!(mem_b0 < data_b0, "staggered: the mem table's coverage is the cutoff");
    let orig_envs = parse_meta_envelopes(&std::fs::read(&meta).unwrap());

    let rep = match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Done(r) => r,
        CompactMetaOutcome::Noop(reason) => panic!("expected a compaction: {reason}"),
    };
    assert_eq!(rep.cutoff, mem_b0, "C = min(mem, data) = mem.idx.b_len");
    drop(s);

    // The compacted log: magic, the carried live head, then EXACTLY the
    // original envelopes at offset ≥ C — verbatim, in order, at their
    // rebased offsets — and nothing else from below C.
    let carried_prefix = 8 + head_record_len("main");
    let new_envs = parse_meta_envelopes(&std::fs::read(&meta).unwrap());
    let kept: Vec<&(u64, u8, Vec<u8>)> = orig_envs.iter().filter(|(off, ..)| *off >= mem_b0).collect();
    assert!(!kept.is_empty(), "the FS envelopes past the mem watermark are kept");
    assert_eq!(new_envs.len(), 1 + kept.len(), "carried heads + the kept suffix, nothing else");
    let (off0, kind0, head_payload) = &new_envs[0];
    assert_eq!(*off0, 8);
    assert_eq!(*kind0, 2, "the carried prefix is Head envelopes");
    // The carried head is the LIVE one (name + root) — a stale head of a
    // rewritten branch would name an older root.
    let name_len = u16::from_le_bytes(head_payload[..2].try_into().unwrap()) as usize;
    assert_eq!(&head_payload[2..2 + name_len], b"main");
    let mut root_b = [0u8; 32];
    root_b.copy_from_slice(&head_payload[2 + name_len..2 + name_len + 32]);
    assert_eq!(Hash(root_b), root);
    for (new, old) in new_envs[1..].iter().zip(kept) {
        assert_eq!(new.0, old.0 - mem_b0 + carried_prefix, "rebased offset");
        assert_eq!((&new.1, &new.2), (&old.1, &old.2), "kept envelopes verbatim, in order");
    }

    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    assert_eq!(s2.read_blob(&blob).unwrap(), b"fs payload");
    drop(s2);
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.read_record(b"chunk", &mh).unwrap(), b"mem payload");
}

#[test]
fn compact_meta_carries_live_heads_drops_stale() {
    // main rewritten several times (stale Head envelopes below C), one
    // side branch; the mem commit lands last, so the kept suffix holds no
    // heads at all — the compacted log's heads are exactly the carried
    // live set.
    let (dir, s) = pack_store();
    let (root1, _b1) = commit_one_file(&s, b"/a", b"1");
    let (_r2, _b2) = commit_one_file(&s, b"/b", b"2");
    let (_r3, _b3) = commit_one_file(&s, b"/c", b"3");
    s.write_ref("dev", &root1).unwrap();
    let (root4, b4) = commit_one_file(&s, b"/d", b"4");
    let mut m = MemStore::open(dir.path()).unwrap();
    m.write_record(b"chunk", b"mem").unwrap();
    m.commit().unwrap();
    drop(m);
    let meta = dir.path().join(META_LOG_FILE);
    let heads_before = parse_meta_envelopes(&std::fs::read(&meta).unwrap())
        .iter()
        .filter(|(_, kind, _)| *kind == 2)
        .count();
    assert_eq!(heads_before, 5, "main×4 + dev×1");

    let rep = match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Done(r) => r,
        CompactMetaOutcome::Noop(reason) => panic!("expected a compaction: {reason}"),
    };
    assert_eq!(rep.carried_heads, 2, "only the LIVE heads carry (main, dev)");
    drop(s);

    let new_envs = parse_meta_envelopes(&std::fs::read(&meta).unwrap());
    let heads_after = new_envs.iter().filter(|(_, kind, _)| *kind == 2).count();
    assert_eq!(heads_after, 2, "stale heads dropped; the kept suffix holds none");
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(root4));
    assert_eq!(s2.read_ref("dev").unwrap(), Some(root1));
    assert_eq!(s2.read_blob(&b4).unwrap(), b"4");
}

#[test]
fn compact_meta_crash_before_swap_cold_scans_old_log() {
    // The crash matrix's pre-rename window: the rebased tables + snap name
    // meta.log.new's inode, but meta.log is still the OLD complete file.
    // Simulated by restoring the pre-compaction meta.log after a real
    // compaction: every cache names an inode meta.log no longer has →
    // adoption refused → a cold scan of the complete old log → correct.
    let (dir, s) = pack_store();
    let (root, blob) = commit_one_file(&s, b"/f", b"payload");
    let mut m = MemStore::open(dir.path()).unwrap();
    let mh = m.write_record(b"chunk", b"mem payload").unwrap();
    m.commit().unwrap();
    drop(m);
    let meta = dir.path().join(META_LOG_FILE);
    // p117: the created version is the suite default; the compaction
    // bumps it to the +4 compacted form.
    let created_ver = store_version(dir.path());
    let saved = dir.path().join("meta.log.save");
    std::fs::copy(&meta, &saved).unwrap();

    match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Done(_) => {}
        CompactMetaOutcome::Noop(reason) => panic!("expected a compaction: {reason}"),
    }
    // "Crash" before the rename: the old log is back (a different inode
    // than the one the rebased caches name).
    std::fs::rename(&saved, &meta).unwrap();
    drop(s);

    // Version ≥6 reads identically on new binaries; every head and record
    // survives through the cold scan.
    assert_eq!(store_version(dir.path()), compacted_form(&created_ver));
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(root));
    assert_eq!(s2.read_blob(&blob).unwrap(), b"payload");
    drop(s2);
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.read_record(b"chunk", &mh).unwrap(), b"mem payload");
}

#[test]
fn compact_meta_reopen_adopts_rebased_caches() {
    // The post-swap steady state: the rebased tables + snap are ADOPTED —
    // proven with the adoption signal the existing idx drills use: planted
    // corruption INSIDE the covered prefix (the first carried Head
    // envelope) never stops an adopted open, while a cache-less cold scan
    // dies there.
    let (dir, s) = pack_store();
    let (root, blob) = commit_one_file(&s, b"/f", b"payload");
    let mut m = MemStore::open(dir.path()).unwrap();
    let mh = m.write_record(b"chunk", b"mem payload").unwrap();
    m.commit().unwrap();
    drop(m);
    match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Done(_) => {}
        CompactMetaOutcome::Noop(reason) => panic!("expected a compaction: {reason}"),
    }
    drop(s);

    // Corrupt the first envelope's payload (magic 8 + header 5 + 1):
    // below both rebased watermarks.
    let meta = dir.path().join(META_LOG_FILE);
    let f = std::fs::OpenOptions::new().write(true).open(&meta).unwrap();
    f.write_at(b"\xff", 14).unwrap();
    drop(f);

    let s2 = reopen_pack(dir.path());
    assert_eq!(
        s2.read_ref("main").unwrap(),
        Some(root),
        "trusted prefix adopted (a full scan would lose the heads)"
    );
    assert_eq!(s2.read_blob(&blob).unwrap(), b"payload");
    drop(s2);
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(
        m2.read_record(b"chunk", &mh).unwrap(),
        b"mem payload",
        "the mem table's trusted prefix is adopted too"
    );
    drop(m2);

    // Negative control: with every cache removed the cold scan dies at the
    // corrupt envelope (the heads are gone).
    std::fs::remove_file(dir.path().join(DATA_IDX_FILE)).unwrap();
    std::fs::remove_file(dir.path().join(MEM_IDX_FILE)).unwrap();
    std::fs::remove_file(dir.path().join(INDEX_SNAP_FILE)).unwrap();
    let s3 = ObjectStore::new_pack_read_only(dir.path()).unwrap();
    assert_eq!(s3.read_ref("main").unwrap(), None, "cold scan stops at the corrupt envelope");
}

#[test]
fn compact_meta_refusals_and_noops() {
    // A layered child is refused outright (the parent holds read-only
    // snapshots of these pack files).
    let tmp = tempfile::tempdir().unwrap();
    let pdir = tmp.path().join("parent");
    let cdir = tmp.path().join("child");
    let parent = ObjectStore::new_pack(&pdir);
    parent.init_layout().unwrap();
    let child = ObjectStore::new_pack_layered(
        &cdir,
        ObjectStore::new_pack_read_only(&pdir).expect("read-only parent open"),
    );
    child.init_layout().unwrap();
    assert!(child.compact_meta(0).is_err(), "layered child refused");

    // Both tables present, but the reclaimable prefix is below the
    // threshold: a clean no-op — nothing changes, the version included.
    let (dir, s) = pack_store();
    let created_ver = store_version(dir.path()); // p117: the suite default
    let (_root, _blob) = commit_one_file(&s, b"/f", b"v");
    let mut m = MemStore::open(dir.path()).unwrap();
    m.write_record(b"chunk", b"x").unwrap();
    m.commit().unwrap();
    drop(m);
    let meta = dir.path().join(META_LOG_FILE);
    let meta0 = std::fs::read(&meta).unwrap();
    match s.compact_meta(u64::MAX).unwrap() {
        CompactMetaOutcome::Noop(_) => {}
        CompactMetaOutcome::Done(r) => panic!("below the threshold must no-op: {r:?}"),
    }
    assert_eq!(std::fs::read(&meta).unwrap(), meta0, "no-op: meta.log untouched");
    assert_eq!(store_version(dir.path()), created_ver, "no-op: version untouched");

    // A non-empty pending set is an error, never a partial run.
    let _pending = s.write_blob(b"pending").unwrap();
    assert!(s.compact_meta(0).is_err(), "pending set must be empty");
    checkpoint(&s);

    // One table missing: no provably dead prefix → clean no-op.
    std::fs::remove_file(dir.path().join(DATA_IDX_FILE)).unwrap();
    let meta1 = std::fs::read(&meta).unwrap();
    match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Noop(_) => {}
        CompactMetaOutcome::Done(r) => panic!("a missing table must no-op: {r:?}"),
    }
    assert_eq!(std::fs::read(&meta).unwrap(), meta1, "no-op: meta.log untouched");
    assert!(!dir.path().join(DATA_IDX_FILE).exists(), "a no-op writes nothing");
    assert_eq!(store_version(dir.path()), created_ver);
}

#[test]
fn compact_meta_recompact_after_more_writes() {
    // A compacted store keeps working and compacts again: the version
    // stays at its bumped value (no double-bump), and the second
    // compaction reclaims the new dead prefix.
    let (dir, s) = pack_store();
    // p117: read the suite-default created version; the compacted form is
    // its +4 transition, and the recompact must not double-bump.
    let created_ver = store_version(dir.path());
    let bumped = compacted_form(&created_ver);
    let (_r1, _b1) = commit_one_file(&s, b"/a", b"1");
    let mut m = MemStore::open(dir.path()).unwrap();
    m.write_record(b"chunk", b"mem 1").unwrap();
    m.commit().unwrap();
    drop(m);
    match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Done(r) => assert_eq!(
            r.version,
            (
                created_ver.trim_end().to_string(),
                bumped.trim_end().to_string()
            )
        ),
        CompactMetaOutcome::Noop(reason) => panic!("expected a compaction: {reason}"),
    }
    assert_eq!(store_version(dir.path()), bumped);

    // More writes on both halves; the small-store cadence re-merges both
    // tables past their rebased watermarks.
    let (r2, b2) = commit_one_file(&s, b"/b", b"2");
    let mut m = MemStore::open(dir.path()).unwrap();
    let mh2 = m.write_record(b"chunk", b"mem 2").unwrap();
    m.commit().unwrap();
    drop(m);

    let rep = match s.compact_meta(0).unwrap() {
        CompactMetaOutcome::Done(r) => r,
        CompactMetaOutcome::Noop(reason) => panic!("re-compaction must run: {reason}"),
    };
    assert!(rep.reclaimed > 0, "the new dead prefix is reclaimed");
    assert_eq!(rep.version, (bumped.trim_end().to_string(), bumped.trim_end().to_string()), "no double-bump");
    assert_eq!(store_version(dir.path()), bumped);
    assert_eq!(s.read_ref("main").unwrap(), Some(r2));
    assert_eq!(s.read_blob(&b2).unwrap(), b"2");
    drop(s);

    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("main").unwrap(), Some(r2));
    assert_eq!(s2.read_blob(&b2).unwrap(), b"2");
    drop(s2);
    let m2 = MemStore::open(dir.path()).unwrap();
    assert_eq!(m2.read_record(b"chunk", &mh2).unwrap(), b"mem 2");
}

// ---------------------------------------------------------------------------
// p70: the append epoch (begin_append_epoch) — the sibling-writer stale-
// cursor class: mem.pack's O_APPEND fd lands at the true file end while the
// writer's open-time cursor names the envelope offset. The serve legs'
// exit thints take the epoch; these drills pin the hazard shape and the fix.
// ---------------------------------------------------------------------------

/// Negative control: WITHOUT the epoch, a second writer corrupts the store
/// twice over — its envelope misnames its record (the open-time cursor), and
/// its per-commit merge then claims coverage over the SIBLING's envelopes
/// without carrying them. This is the shape the epoch repairs.
#[test]
fn mem_append_epoch_stale_cursor_misnames_without_epoch() {
    let (dir, _s) = pack_store();
    let mut a = MemStore::open(dir.path()).unwrap();
    let mut b = MemStore::open(dir.path()).unwrap();
    let body_a = b"alpha record - deliberately longer than beta".to_vec();
    let ha = a.write_record(b"chunk", &body_a).unwrap();
    a.commit().unwrap();
    // B's cursor froze before A's append: its envelope names the offset A's
    // record occupies (B's record is shorter, so the envelope resolves
    // within the prefix and is kept — pointing at A's frame), and B's merge
    // covers A's envelope without carrying it.
    let body_b = b"beta".to_vec();
    let hb = b.write_record(b"chunk", &body_b).unwrap();
    b.commit().unwrap();
    drop(a);
    drop(b);

    let m = MemStore::open(dir.path()).unwrap();
    assert!(
        matches!(m.read_record(b"chunk", &ha), Err(CasError::Missing(_))),
        "B's per-commit merge covers A's envelope without carrying it — A's record is lost"
    );
    assert_eq!(
        m.read_record(b"chunk", &hb).unwrap(),
        b"alph".to_vec(),
        "the stale-cursor envelope mis-maps B's hash onto a truncation of A's body \
         (reads trust the index entry; there is no content re-check at read)"
    );
}

/// The fix: an epoch writer resyncs before appending — the cursor extends
/// over the sibling's records, its envelopes fold into the delta (dedup
/// works across processes), and every record reads back its own bytes.
#[test]
fn mem_append_epoch_repairs_cursor_dedup_and_merges() {
    let (dir, _s) = pack_store();
    let root = dir.path();
    let mut a = MemStore::open(root).unwrap();
    let mut b = MemStore::open(root).unwrap();
    let body_a = b"alpha record - deliberately longer than beta".to_vec();
    let body_b = b"beta".to_vec();

    let ha = {
        let _e = a.begin_append_epoch().unwrap();
        let h = a.write_record(b"chunk", &body_a).unwrap();
        a.commit().unwrap();
        h
    };
    let hb = {
        let _e = b.begin_append_epoch().unwrap();
        assert_eq!(
            b.mem_len(),
            file_len(&root.join(MEM_PACK_FILE)),
            "the resync extended B's cursor over A's record before the append"
        );
        let h = b.write_record(b"chunk", &body_b).unwrap();
        b.commit().unwrap();
        h
    };
    // Dedup across processes: C opened before A's append; the epoch's
    // harvest folds A's envelope into C's delta, so a re-write dedups.
    let mut c = MemStore::open(root).unwrap();
    {
        let _e = c.begin_append_epoch().unwrap();
        assert!(c.contains(&ha), "the resync harvested A's envelope");
        let pack_len = file_len(&root.join(MEM_PACK_FILE));
        assert_eq!(c.write_record(b"chunk", &body_a).unwrap(), ha);
        c.commit().unwrap();
        assert_eq!(
            file_len(&root.join(MEM_PACK_FILE)),
            pack_len,
            "a foreign-known record dedups — no duplicate bytes appended"
        );
    }
    // The small store merges per commit: the on-disk table covers every
    // envelope (b_len == the meta.log end), siblings included.
    assert_eq!(
        idx_b_len(&root.join(MEM_IDX_FILE)),
        file_len(&root.join(META_LOG_FILE)),
        "per-commit merges carry the siblings' envelopes"
    );
    drop(a);
    drop(b);
    drop(c);

    let m = MemStore::open(root).unwrap();
    assert_eq!(m.read_record(b"chunk", &ha).unwrap(), body_a);
    assert_eq!(m.read_record(b"chunk", &hb).unwrap(), body_b);
}

/// The epoch lock serializes cross-process writers (std flock, per-fd): a
/// second begin_append_epoch blocks until the first guard drops.
#[test]
fn mem_append_epoch_lock_serializes_writers() {
    let (dir, _s) = pack_store();
    let root = dir.path().to_path_buf();
    let mut a = MemStore::open(dir.path()).unwrap();
    let epoch = a.begin_append_epoch().unwrap();

    let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&entered);
    let t = std::thread::spawn(move || {
        let mut b = MemStore::open(&root).unwrap();
        let _e = b.begin_append_epoch().unwrap(); // blocks on A's flock
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "the second writer is parked on the epoch lock"
    );
    drop(epoch);
    t.join().unwrap();
    assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
}

// ---- p112: branch deletion (the zero-root Head tombstone) ----

#[test]
fn p112_delete_ref_basic_reopen_and_snap() {
    let (dir, s) = pack_store();
    let h = s.write_blob(b"hello").unwrap();
    checkpoint(&s);
    s.write_ref("main", &h).unwrap();
    s.write_ref("exp/x", &h).unwrap();
    assert_eq!(s.read_ref("exp/x").unwrap(), Some(h));
    assert!(s.delete_ref("exp/x").unwrap(), "first delete reports true");
    assert_eq!(s.read_ref("exp/x").unwrap(), None);
    assert!(!s.delete_ref("exp/x").unwrap(), "second delete is a no-op");
    assert_eq!(s.read_ref("main").unwrap(), Some(h), "sibling ref untouched");
    assert!(s.list_refs().unwrap().iter().all(|(n, _)| n != "exp/x"));
    // Reopen: the tombstone replays over any adopted snap — still gone.
    drop(s);
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_ref("exp/x").unwrap(), None);
    assert_eq!(s2.read_ref("main").unwrap(), Some(h));
    // A same-named branch recreated after the delete is just a new head.
    let h2 = s2.write_blob(b"world").unwrap();
    checkpoint(&s2);
    s2.write_ref("exp/x", &h2).unwrap();
    assert_eq!(s2.read_ref("exp/x").unwrap(), Some(h2));
}

#[test]
fn p112_delete_ref_torn_tombstone_keeps_the_head() {
    // crash mid-tombstone: a partial envelope at the meta tail must be
    // truncated away by recovery, so the head survives (the safe direction).
    let (dir, s) = pack_store();
    let h = s.write_blob(b"hello").unwrap();
    checkpoint(&s);
    s.write_ref("main", &h).unwrap();
    let meta = dir.path().join(META_LOG_FILE);
    let before = file_len(&meta);
    {
        let mut f = std::fs::OpenOptions::new().append(true).open(&meta).unwrap();
        // a Head-kind envelope announcing 20 payload bytes, cut after 2
        f.write_all(&[2u8, 20, 0, 0, 0, 0xAA, 0xBB]).unwrap();
        f.sync_all().unwrap();
    }
    drop(s);
    let s2 = reopen_pack(dir.path());
    assert_eq!(
        s2.read_ref("main").unwrap(),
        Some(h),
        "torn tombstone truncated; the head survives"
    );
    assert_eq!(file_len(&meta), before, "tail truncated to the valid prefix");
}

#[test]
fn p112_delete_ref_dir_backend() {
    let (dir, s) = dir_store();
    let h = s.write_blob(b"hello").unwrap();
    s.write_ref("main", &h).unwrap();
    assert!(s.delete_ref("main").unwrap());
    assert_eq!(s.read_ref("main").unwrap(), None);
    assert!(!dir.path().join("refs/main").exists(), "ref file unlinked");
    assert!(!s.delete_ref("main").unwrap(), "unknown delete is a no-op");
}

// ---- p112c/d: the GC sweep (roots ∪ pins ∪ mem anchors) ----

use agentvfs::memsnap::{
    encode_manifest, encode_sparse_manifest, BlockManifest, Manifest, SparseBlock, SparseManifest,
    SparseRun, CHUNK_TAG, MANIFEST_VERSION_FC, MMAN_TAG, MTAIL_TAG,
};

/// Heads may name legacy tree roots or commits; this helper builds a tree
/// root, and tests choose which ref representation to exercise.
fn tree_root_with(s: &ObjectStore, entries: &[(&[u8], Hash)]) -> Hash {
    let mut wt = WorkingTree::new();
    wt.set_base(Default::default());
    for (name, h) in entries {
        wt.upsert(
            name,
            Entry {
                kind: EntryKind::Blob,
                hash: *h,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
    }
    let mut w = Vec::new();
    serialize_working_tree_v2(&wt, s, &mut w, None).unwrap()
}

fn page_body(fill: u8) -> Vec<u8> {
    let mut b = 4096u64.to_le_bytes().to_vec();
    b.extend_from_slice(&[fill; 4096]);
    b
}

fn write_manifest(
    mem: &mut MemStore,
    fs_root: Hash,
    chunks: &[Hash],
    tail: Hash,
) -> Hash {
    let m = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: b"fc-mem".to_vec(),
            used_length: chunks.len() as u64 * 4096,
            page_hashes: chunks.to_vec(),
        }],
        tail_hash: tail,
        branch: "main".into(),
        fs_root,
    };
    mem.write_record(MMAN_TAG, &encode_manifest(&m).unwrap()).unwrap()
}

#[test]
fn p112_gc_fs_only_after_branch_delete() {
    let (dir, s) = pack_store();
    let h_main = s.write_blob(b"main content").unwrap();
    let h_dead = s.write_blob(b"dead-branch-only content, sizeable enough to see".repeat(8).as_slice()).unwrap();
    let r_main = tree_root_with(&s, &[(b"/f", h_main)]);
    let r_dead = tree_root_with(&s, &[(b"/f", h_dead)]);
    checkpoint(&s);
    s.write_ref("main", &r_main).unwrap();
    s.write_ref("dead", &r_dead).unwrap();
    let before = std::fs::metadata(dir.path().join(DATA_PACK_FILE)).unwrap().len();
    s.delete_ref("dead").unwrap();
    let out = s.gc(false).unwrap();
    let after = std::fs::metadata(dir.path().join(DATA_PACK_FILE)).unwrap().len();
    assert!(after < before, "gc shrank the pack ({before} -> {after})");
    assert!(out.fs_objects_kept >= 2, "live tree + blob survive");
    assert_eq!(s.read_blob(&h_main).unwrap(), b"main content");
    assert!(s.read_blob(&h_dead).is_err(), "dead blob reclaimed");
    // reopen: the swept store stands on its own (the first writer drops
    // first — one live writer per store).
    drop(s);
    let s2 = reopen_pack(dir.path());
    assert_eq!(s2.read_blob(&h_main).unwrap(), b"main content");
}

#[test]
fn gc_retains_commit_ancestry_until_the_last_ref_is_deleted() {
    let (_dir, s) = pack_store();
    let b1 = s.write_blob(b"ancestor content").unwrap();
    let b2 = s.write_blob(b"head content").unwrap();
    let dead_blob = s.write_blob(b"unreachable content").unwrap();
    let r1 = tree_root_with(&s, &[(b"/f", b1)]);
    let r2 = tree_root_with(&s, &[(b"/f", b2)]);
    let dead_root = tree_root_with(&s, &[(b"/f", dead_blob)]);
    let c1 = s.write_commit(&Commit::new(r1, Vec::new(), 1)).unwrap();
    let c2 = s.write_commit(&Commit::new(r2, vec![c1], 2)).unwrap();
    let dead_commit = s
        .write_commit(&Commit::new(dead_root, Vec::new(), 3))
        .unwrap();
    checkpoint(&s);
    assert!(s.compare_and_swap_ref("main", None, &c2).unwrap());

    s.gc(false).unwrap();
    assert_eq!(s.read_commit(&c1).unwrap().tree, r1);
    assert_eq!(s.read_commit(&c2).unwrap().parents, vec![c1]);
    assert_eq!(s.read_blob(&b1).unwrap(), b"ancestor content");
    assert_eq!(s.read_blob(&b2).unwrap(), b"head content");
    assert!(s.read_commit(&dead_commit).is_err());
    assert!(s.read_blob(&dead_blob).is_err());

    s.delete_ref("main").unwrap();
    s.gc(false).unwrap();
    assert!(s.read_commit(&c1).is_err(), "unreferenced ancestry is collectable");
    assert!(s.read_commit(&c2).is_err());
    assert!(s.read_blob(&b1).is_err());
    assert!(s.read_blob(&b2).is_err());
}

#[test]
fn p112_gc_mem_sweep_by_anchor_reachability() {
    let (dir, s) = pack_store();
    // fs side: one commit head and one dead legacy tree head. The memory
    // anchors continue to name tree roots in both representations.
    let b_live = s.write_blob(b"live root content").unwrap();
    let b_dead = s.write_blob(b"dead root content").unwrap();
    let r_live = tree_root_with(&s, &[(b"/f", b_live)]);
    let r_dead = tree_root_with(&s, &[(b"/f", b_dead)]);
    let c_live = s.write_commit(&Commit::new(r_live, Vec::new(), 7)).unwrap();
    checkpoint(&s);
    s.write_ref("main", &c_live).unwrap();
    s.write_ref("old", &r_dead).unwrap();

    // mem side: two manifests, one per fs root
    let mut mem = MemStore::open(dir.path()).unwrap();
    let ca = mem.write_record(CHUNK_TAG, &page_body(1)).unwrap();
    let cb = mem.write_record(CHUNK_TAG, &page_body(2)).unwrap();
    let ta = mem.write_record(MTAIL_TAG, b"tail-live").unwrap();
    let tb = mem.write_record(MTAIL_TAG, b"tail-dead").unwrap();
    let ma = write_manifest(&mut mem, r_live, &[ca], ta);
    let mb = write_manifest(&mut mem, r_dead, &[cb], tb);
    mem.note_mem_anchor(&r_live, &ma).unwrap();
    mem.note_mem_anchor(&r_dead, &mb).unwrap();
    mem.commit().unwrap();
    drop(mem);

    let mem_before = std::fs::metadata(dir.path().join(MEM_PACK_FILE)).unwrap().len();
    s.delete_ref("old").unwrap();
    let out = s.gc(true).unwrap();
    let mem_after = std::fs::metadata(dir.path().join(MEM_PACK_FILE)).unwrap().len();
    assert!(mem_after < mem_before, "mem.pack swept ({mem_before} -> {mem_after})");
    assert!(out.mem_bytes_reclaimed > 0);

    // live half intact, dead half gone
    let mem = MemStore::open(dir.path()).unwrap();
    assert_eq!(mem.read_record(CHUNK_TAG, &ca).unwrap(), page_body(1));
    assert!(mem.read_record(MMAN_TAG, &ma).is_ok(), "live manifest intact");
    assert!(mem.read_record(CHUNK_TAG, &cb).is_err(), "dead manifest's chunk swept");
    assert!(mem.read_record(MMAN_TAG, &mb).is_err(), "dead manifest swept");
    assert!(mem.read_record(MTAIL_TAG, &tb).is_err(), "dead tail swept");
    // the anchors file keeps exactly the live anchor
    let raw = std::fs::read(dir.path().join("mem-anchors")).unwrap();
    let mut anchors = Vec::new();
    for rec in raw[8..].chunks_exact(64) {
        let mut r = [0u8; 32];
        let mut m = [0u8; 32];
        r.copy_from_slice(&rec[..32]);
        m.copy_from_slice(&rec[32..]);
        anchors.push((Hash(r), Hash(m)));
    }
    assert_eq!(anchors, vec![(r_live, ma)]);
}

#[test]
fn gc_mem_sweep_follows_commit_runtime_links() {
    let (dir, s) = pack_store();
    let b_live = s.write_blob(b"live root content").unwrap();
    let b_dead = s.write_blob(b"dead root content").unwrap();
    let r_live = tree_root_with(&s, &[(b"/f", b_live)]);
    let r_dead = tree_root_with(&s, &[(b"/f", b_dead)]);

    let mut mem = MemStore::open(dir.path()).unwrap();
    let ca = mem.write_record(CHUNK_TAG, &page_body(1)).unwrap();
    let cb = mem.write_record(CHUNK_TAG, &page_body(2)).unwrap();
    let ta = mem.write_record(MTAIL_TAG, b"tail-live").unwrap();
    let tb = mem.write_record(MTAIL_TAG, b"tail-dead").unwrap();
    let ma = write_manifest(&mut mem, r_live, &[ca], ta);
    let mb = write_manifest(&mut mem, r_dead, &[cb], tb);
    mem.note_mem_anchor(&r_dead, &mb).unwrap();
    mem.commit().unwrap();
    drop(mem);

    let mut commit = Commit::new(r_live, Vec::new(), 8);
    commit.runtime_snapshot_ref = Some(ma);
    let c_live = s.write_commit(&commit).unwrap();
    s.write_ref("main", &c_live).unwrap();
    checkpoint(&s);
    s.gc(true).unwrap();

    let mem = MemStore::open(dir.path()).unwrap();
    assert!(mem.read_record(MMAN_TAG, &ma).is_ok(), "commit-linked manifest survives");
    assert_eq!(mem.read_record(CHUNK_TAG, &ca).unwrap(), page_body(1));
    assert!(mem.read_record(MMAN_TAG, &mb).is_err(), "unlinked manifest swept");
    assert!(mem.read_record(CHUNK_TAG, &cb).is_err());
    assert!(mem.read_record(MTAIL_TAG, &tb).is_err());
    let raw = std::fs::read(dir.path().join("mem-anchors")).unwrap();
    let anchors: Vec<(Hash, Hash)> = raw[8..]
        .chunks_exact(64)
        .map(|rec| {
            let mut r = [0u8; 32];
            let mut m = [0u8; 32];
            r.copy_from_slice(&rec[..32]);
            m.copy_from_slice(&rec[32..]);
            (Hash(r), Hash(m))
        })
        .collect();
    assert_eq!(anchors, vec![(r_live, ma)]);
}

#[test]
fn p112_gc_mem_sweep_refuses_without_anchors() {
    // fail-closed: mem content but no anchors file at all (a pre-anchor
    // store) — the sweep must refuse rather than drop everything.
    let (dir, s) = pack_store();
    let b = s.write_blob(b"root").unwrap();
    let r = tree_root_with(&s, &[(b"/f", b)]);
    checkpoint(&s);
    s.write_ref("main", &r).unwrap();
    let mut mem = MemStore::open(dir.path()).unwrap();
    mem.write_record(CHUNK_TAG, &page_body(9)).unwrap();
    mem.commit().unwrap();
    drop(mem);
    let e = s.gc(true).unwrap_err();
    assert!(format!("{e}").contains("no mem-anchors"), "got: {e}");
}

/// A v4 anchor keeps its WHOLE parent chain: the sweep walks each layer's
/// own runs (grandchild → child → dense v3 root) and keeps every layer's
/// mman, mtail and named chunks — never just the newest anchor — while the
/// unanchored manifest's records still sweep.
#[test]
fn p112_gc_mem_sweep_keeps_the_v4_parent_chain() {
    let (dir, s) = pack_store();
    let b_live = s.write_blob(b"live root content").unwrap();
    let b_dead = s.write_blob(b"dead root content").unwrap();
    let r_live = tree_root_with(&s, &[(b"/f", b_live)]);
    let r_dead = tree_root_with(&s, &[(b"/f", b_dead)]);
    checkpoint(&s);
    s.write_ref("main", &r_live).unwrap();
    s.write_ref("old", &r_dead).unwrap();

    let mut mem = MemStore::open(dir.path()).unwrap();
    let zero = agentvfs::memsnap::zero_chunk_hash();
    // Chain chunks: c0/c1 live in the v3 root, c2 in the child, c3 in the
    // grandchild.
    let chunks: Vec<Hash> = (0..4u8)
        .map(|i| mem.write_record(CHUNK_TAG, &page_body(10 + i)).unwrap())
        .collect();
    let [c0, c1, c2, c3] = chunks[..] else { unreachable!() };
    let t0 = mem.write_record(MTAIL_TAG, b"tail-full").unwrap();
    let t1 = mem.write_record(MTAIL_TAG, b"tail-diff1").unwrap();
    let t2 = mem.write_record(MTAIL_TAG, b"tail-diff2").unwrap();
    // Every capture primes the zero chunk (the zero slots name it):
    // le64(4096) ‖ 4096 zero bytes.
    let mut zbody = 4096u64.to_le_bytes().to_vec();
    zbody.extend_from_slice(&[0u8; 4096]);
    mem.write_record(CHUNK_TAG, &zbody).unwrap();

    // The v3 full root: [c0, c1].
    let m0 = write_manifest(&mut mem, r_live, &[c0, c1], t0);
    // Child v4: slot 0 zero-overridden, slot 1 → c2 (depth 1, parent m0).
    let m1 = {
        let sp = SparseManifest {
            depth: 1,
            parent: m0,
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: 2 * 4096,
                nonzero_runs: vec![SparseRun { start: 1, len: 1 }],
                hashes: vec![c2],
                zero_runs: vec![SparseRun { start: 0, len: 1 }],
            },
            tail_hash: t1,
            branch: String::new(),
            fs_root: r_live,
        };
        mem.write_record(MMAN_TAG, &encode_sparse_manifest(&sp).unwrap())
            .unwrap()
    };
    // Grandchild v4: slot 0 → c3 (depth 2, parent m1).
    let m2 = {
        let sp = SparseManifest {
            depth: 2,
            parent: m1,
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: 2 * 4096,
                nonzero_runs: vec![SparseRun { start: 0, len: 1 }],
                hashes: vec![c3],
                zero_runs: vec![],
            },
            tail_hash: t2,
            branch: String::new(),
            fs_root: r_live,
        };
        mem.write_record(MMAN_TAG, &encode_sparse_manifest(&sp).unwrap())
            .unwrap()
    };
    // An unanchored v3 manifest with private records — swept.
    let cdead = mem.write_record(CHUNK_TAG, &page_body(99)).unwrap();
    let tdead = mem.write_record(MTAIL_TAG, b"tail-dead").unwrap();
    let mdead = write_manifest(&mut mem, r_dead, &[cdead], tdead);
    mem.note_mem_anchor(&r_live, &m2).unwrap();
    mem.note_mem_anchor(&r_dead, &mdead).unwrap();
    mem.commit().unwrap();
    drop(mem);

    let mem_before = std::fs::metadata(dir.path().join(MEM_PACK_FILE)).unwrap().len();
    s.delete_ref("old").unwrap();
    let out = s.gc(true).unwrap();
    let mem_after = std::fs::metadata(dir.path().join(MEM_PACK_FILE)).unwrap().len();
    assert!(mem_after < mem_before, "mem.pack swept ({mem_before} -> {mem_after})");
    assert!(out.mem_bytes_reclaimed > 0);

    let mem = MemStore::open(dir.path()).unwrap();
    // The whole chain survives on the grandchild's anchor alone.
    for (h, want) in [
        (m2, None),
        (m1, None),
        (m0, None),
        (c0, Some(page_body(10).as_slice())),
        (c1, Some(page_body(11).as_slice())),
        (c2, Some(page_body(12).as_slice())),
        (c3, Some(page_body(13).as_slice())),
    ] {
        assert!(mem.read_record(MMAN_TAG, &h).is_ok() || mem.read_record(CHUNK_TAG, &h).is_ok(),
            "chain record {h} must survive the sweep");
        if let Some(body) = want {
            assert_eq!(mem.read_record(CHUNK_TAG, &h).unwrap(), body);
        }
    }
    for t in [t0, t1, t2] {
        assert!(mem.read_record(MTAIL_TAG, &t).is_ok(), "every layer's tail survives ({t})");
    }
    assert!(mem.contains(&zero), "the zero chunk stays alive");
    // The dead manifest and its private records are gone.
    assert!(mem.read_record(MMAN_TAG, &mdead).is_err(), "dead manifest swept");
    assert!(mem.read_record(CHUNK_TAG, &cdead).is_err(), "dead chunk swept");
    assert!(mem.read_record(MTAIL_TAG, &tdead).is_err(), "dead tail swept");
}

/// A v4 anchor whose parent record is missing fails the sweep closed — the
/// chain can never be silently truncated to the newest layer.
#[test]
fn p112_gc_mem_sweep_refuses_a_v4_missing_parent() {
    let (dir, s) = pack_store();
    let b = s.write_blob(b"root").unwrap();
    let r = tree_root_with(&s, &[(b"/f", b)]);
    checkpoint(&s);
    s.write_ref("main", &r).unwrap();
    let mut mem = MemStore::open(dir.path()).unwrap();
    let c0 = mem.write_record(CHUNK_TAG, &page_body(20)).unwrap();
    let t0 = mem.write_record(MTAIL_TAG, b"tail").unwrap();
    let sp = SparseManifest {
        depth: 1,
        parent: object_hash(b"mman", b"never-landed-parent"),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        block: SparseBlock {
            name: b"fc-mem".to_vec(),
            used_length: 4096,
            nonzero_runs: vec![SparseRun { start: 0, len: 1 }],
            hashes: vec![c0],
            zero_runs: vec![],
        },
        tail_hash: t0,
        branch: String::new(),
        fs_root: r,
    };
    let m1 = mem
        .write_record(MMAN_TAG, &encode_sparse_manifest(&sp).unwrap())
        .unwrap();
    mem.note_mem_anchor(&r, &m1).unwrap();
    mem.commit().unwrap();
    drop(mem);
    let e = s.gc(true).unwrap_err();
    let msg = format!("{e}");
    assert!(
        msg.contains("parent manifest missing") || msg.contains("manifest missing"),
        "got: {msg}"
    );
}

#[test]
fn p112_gc_layered_child_sweeps_only_its_own() {
    // parent: blobA committed as main
    let (pdir, parent) = pack_store();
    let ha = parent.write_blob(b"parent-resident content").unwrap();
    checkpoint(&parent);
    parent.write_ref("main", &ha).unwrap();
    let parent_data_before = std::fs::read(pdir.path().join(DATA_PACK_FILE)).unwrap();
    let parent_meta_before = std::fs::read(pdir.path().join(META_LOG_FILE)).unwrap();

    // child: layered on the parent; its tree names the parent's blob AND a
    // child-local blob. The parent layer opens READ-ONLY (it is never
    // written through the layer, and its RW handle would hold the parent
    // store's writer lock that the reopen below needs). The RW setup
    // handle drops first.
    drop(parent);
    let parent_ro =
        ObjectStore::new_pack_read_only(pdir.path()).expect("read-only parent view");
    let cdir = tempfile::tempdir().unwrap();
    let child = ObjectStore::new_pack_layered(cdir.path(), parent_ro);
    child.init_layout().unwrap();
    let _hb = child.write_blob(b"child-local content, dead branch".repeat(4).as_slice()).unwrap();
    let hc = child.write_blob(b"child-local live").unwrap();
    checkpoint(&child);
    // a child tree naming BOTH the parent blob (through the layer) and the
    // child blob
    let mut wt = WorkingTree::new();
    wt.set_base(Default::default());
    let entry = |h: Hash| Entry {
        kind: EntryKind::Blob,
        hash: h,
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    wt.upsert(b"/from-parent", entry(ha));
    wt.upsert(b"/from-child", entry(hc));
    let mut w = Vec::new();
    let root = serialize_working_tree_v2(&wt, &child, &mut w, None).unwrap();
    child.write_ref("main", &root).unwrap();
    child.write_ref("dead", &root).unwrap();
    // dead branch additionally holds child-local garbage
    let garbage = child.write_blob(b"child garbage only on the dead branch".repeat(4).as_slice()).unwrap();
    let wt2 = wt.clone();
    wt2.upsert(b"/garbage", entry(garbage));
    let mut w2 = Vec::new();
    let root2 = serialize_working_tree_v2(&wt2, &child, &mut w2, None).unwrap();
    child.write_ref("dead", &root2).unwrap();

    child.delete_ref("dead").unwrap();
    checkpoint(&child); // drain the pending set: gc requires it empty
    let cout = child.gc(false).unwrap();
    assert!(cout.fs_objects_kept > 0);
    // parent byte-identical (not a byte swept)
    assert_eq!(
        std::fs::read(pdir.path().join(DATA_PACK_FILE)).unwrap(),
        parent_data_before,
        "parent data.pack untouched by the child's GC"
    );
    assert_eq!(
        std::fs::read(pdir.path().join(META_LOG_FILE)).unwrap(),
        parent_meta_before,
        "parent meta.log untouched"
    );
    // child reads still resolve through the layer
    assert_eq!(child.read_blob(&ha).unwrap(), b"parent-resident content");
    assert_eq!(child.read_blob(&hc).unwrap(), b"child-local live");
    assert!(child.read_blob(&garbage).is_err(), "child-local garbage swept");
    // child store reopens on the swept files (the swept child drops first
    // — one live writer per store).
    drop(child);
    let child2 = ObjectStore::new_pack_layered(cdir.path(), reopen_pack(pdir.path()));
    child2.init_layout().unwrap();
    assert_eq!(child2.read_blob(&ha).unwrap(), b"parent-resident content");
    assert_eq!(child2.read_blob(&hc).unwrap(), b"child-local live");
}

#[test]
fn p112_gc_pin_refusal_and_stale_pin_protection() {
    let (pdir, parent) = pack_store();
    let ha = parent.write_blob(b"shared at the fork point").unwrap();
    let ra = tree_root_with(&parent, &[(b"/f", ha)]);
    checkpoint(&parent);
    parent.write_ref("main", &ra).unwrap();

    // The parent layer is opened READ-ONLY (it is never written through
    // the layer, and the RW handle would hold the store's writer lock that
    // parent2 below needs). The RW setup handle drops first.
    drop(parent);
    let parent_ro =
        ObjectStore::new_pack_read_only(pdir.path()).expect("read-only parent view");
    let cdir = tempfile::tempdir().unwrap();
    let child = ObjectStore::new_pack_layered(cdir.path(), parent_ro);
    child.init_layout().unwrap();
    let _pin = child.pin_parent("child-1").unwrap(); // hold the pin File — dropping it releases the flock
    // the child's own gc is fine (no pins on the child); the PARENT's gc is
    // what the live pin blocks — reopen a handle to prove it.
    let err = child.gc(false);
    assert!(err.is_ok(), "child gc on its own store works: {err:?}");
    let parent2 = reopen_pack(pdir.path());
    let e = parent2.gc(false).unwrap_err();
    assert!(format!("{e}").contains("live child pin"), "got: {e}");

    // drop the child AND its pin File: the pin goes stale; its recorded
    // roots stay protected
    drop(child);
    drop(_pin);
    let out = parent2.gc(false).unwrap();
    assert!(out.fs_objects_kept >= 1, "stale pin's roots still protected");
    assert_eq!(parent2.read_blob(&ha).unwrap(), b"shared at the fork point");
}

// ---------- single-writer exclusion (writer.lock) ----------

#[test]
fn second_writer_fails_and_never_truncates_the_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = ObjectStore::new_pack(dir.path());
    a.init_layout().expect("first writer init");
    let ha = a.write_blob(b"first").expect("write");
    checkpoint(&a);
    let data_before = file_len(&dir.path().join(DATA_PACK_FILE));
    let meta_before = file_len(&dir.path().join(META_LOG_FILE));
    fn dir_names(p: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(p)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
    let entries_before = dir_names(dir.path());

    // A second independent writer instance on the same root fails the
    // exclusive flock immediately — no waiting, and nothing is created,
    // modified, or truncated (init fails before any store file is opened,
    // so recovery never runs for the loser).
    let b = ObjectStore::new_pack(dir.path());
    let err = b.init_layout().expect_err("second writer must fail");
    match &err {
        CasError::InvalidInput(m) => assert!(m.contains("writer.lock"), "got: {m}"),
        other => panic!("expected InvalidInput, got {other:?}"),
    }
    drop(b);
    assert_eq!(dir_names(dir.path()), entries_before, "failed open touched nothing");
    assert_eq!(file_len(&dir.path().join(DATA_PACK_FILE)), data_before);
    assert_eq!(file_len(&dir.path().join(META_LOG_FILE)), meta_before);

    // The first writer is unharmed and stays writable.
    assert_eq!(a.read_blob(&ha).unwrap(), b"first");
    let hb = a.write_blob(b"second").expect("append after the conflict");
    checkpoint(&a);
    assert_eq!(
        file_len(&dir.path().join(DATA_PACK_FILE)),
        data_before + blob_record_len(6)
    );
    assert_eq!(
        file_len(&dir.path().join(META_LOG_FILE)),
        meta_before + INDEX_RECORD_LEN
    );
    assert_eq!(a.read_blob(&hb).unwrap(), b"second");
}

#[test]
fn writer_lock_releases_on_drop_and_the_store_reopens() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = ObjectStore::new_pack(dir.path());
    a.init_layout().unwrap();
    let ha = a.write_blob(b"durable").unwrap();
    checkpoint(&a);
    a.write_ref("main", &ha).unwrap();
    drop(a);

    // Reopen on the same root: the dropped writer's flock is gone (the
    // lock fd died with the AppendState).
    let b = reopen_pack(dir.path());
    assert_eq!(b.read_blob(&ha).unwrap(), b"durable");
    assert_eq!(b.read_ref("main").unwrap(), Some(ha));
}

#[test]
fn read_only_snapshot_coexists_with_the_live_writer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = ObjectStore::new_pack(dir.path());
    a.init_layout().unwrap();
    let ha = a.write_blob(b"visible").unwrap();
    checkpoint(&a);

    // Read-only opens take no writer lock: the snapshot opens beside the
    // live writer and reads the frozen prefix.
    let ro =
        ObjectStore::new_pack_read_only(dir.path()).expect("read-only open beside the live writer");
    assert_eq!(ro.read_blob(&ha).unwrap(), b"visible");
    assert!(ro.write_blob(b"no").is_err(), "the snapshot stays read-only");

    // The writer is still unique: another writer instance still conflicts.
    let err = ObjectStore::new_pack(dir.path())
        .init_layout()
        .expect_err("the snapshot grants no writer role");
    assert!(matches!(err, CasError::InvalidInput(_)), "got {err:?}");
}

#[test]
fn reinit_on_an_initialized_instance_is_a_no_op() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = ObjectStore::new_pack(dir.path());
    a.init_layout().unwrap();
    let ha = a.write_blob(b"kept").unwrap();
    checkpoint(&a);
    let data_before = file_len(&dir.path().join(DATA_PACK_FILE));
    let meta_before = file_len(&dir.path().join(META_LOG_FILE));

    a.init_layout().expect("re-init on the same instance succeeds");
    assert_eq!(file_len(&dir.path().join(DATA_PACK_FILE)), data_before);
    assert_eq!(file_len(&dir.path().join(META_LOG_FILE)), meta_before);
    assert_eq!(a.read_blob(&ha).unwrap(), b"kept");
}

#[test]
fn failed_init_releases_the_writer_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A not-a-pack-store version file fails the init AFTER the flock is
    // taken: the failure path must release it, or the retry below would
    // conflict with a phantom writer.
    std::fs::write(dir.path().join("version"), b"bogus\n").unwrap();
    let a = ObjectStore::new_pack(dir.path());
    let err = a.init_layout().expect_err("not a pack store");
    assert!(matches!(err, CasError::InvalidInput(_)), "got {err:?}");

    // Fix the layout and retry: the same root opens cleanly.
    std::fs::write(dir.path().join("version"), b"2\n").unwrap();
    a.init_layout().expect("retry succeeds — the failed attempt unlocked");
}

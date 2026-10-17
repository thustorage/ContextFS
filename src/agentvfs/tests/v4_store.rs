//! Phase 23 (spec 2026-08-16-agentvfs-phase23-ranged-ingest-design.md):
//! the v4 chunk-list identity store mode — version matrix create/open,
//! refuse-unknown, dir-has-no-v4, round-trip, v3-vs-v4 root divergence with
//! read equivalence, and the "5\n" zstd cell.
//!
//! Env convention: creation-env cells serialize on a process-wide mutex and
//! remove the vars after each creation; every other cell PRE-SEEDS the
//! version file instead (lib tests share one process; the env would race —
//! the memsnap_fc.rs:633 caveat).
#![cfg(unix)]

use std::sync::Mutex;

use agentvfs::hash::object_hash;
use agentvfs::ingest::ingest_v2;
use agentvfs::object_store::{ObjectStore, CHUNK_SIZE};
use agentvfs::pack_store::MemStore;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::{EntryKind, WorkingTree};

/// Creation-env cells share one process: serialize them so a concurrent
/// test's store creation never observes another cell's vars.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A pack store whose `version` file is pre-seeded: init_layout adopts it
/// (the create_new branch never runs, so no env is consulted).
fn store_with_version(version: &[u8]) -> (tempfile::TempDir, ObjectStore) {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("version"), version).unwrap();
    let store = ObjectStore::new_pack(tmp.path());
    store.init_layout().unwrap();
    (tmp, store)
}

/// A compressible payload (text-like repetition with per-block variation).
fn compressible(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut i = 0u32;
    while v.len() < len {
        v.extend_from_slice(format!("line {i:06} of the agentvfs v4 identity fixture\n").as_bytes());
        i += 1;
    }
    v.truncate(len);
    v
}

/// The legacy whole-file stream hash: what v3 names a chunked blob by.
fn legacy_blob_hash(content: &[u8]) -> agentvfs::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"blob");
    hasher.update(&(content.len() as u64).to_le_bytes());
    hasher.update(content);
    agentvfs::Hash(*hasher.finalize().as_bytes())
}

#[test]
fn version_matrix_open_modes() {
    // (version, compress, identity_v4)
    for (ver, compress, v4) in [
        (b"2\n" as &[u8], false, false),
        (b"3\n" as &[u8], true, false),
        (b"4\n" as &[u8], false, true),
        (b"5\n" as &[u8], true, true),
    ] {
        let (tmp, store) = store_with_version(ver);
        assert_eq!(
            std::fs::read(tmp.path().join("version")).unwrap(),
            ver,
            "open never rewrites the version file"
        );
        assert_eq!(store.identity_v4(), v4, "mode from the version file");
        // The compression axis rides the same version file: a compressible
        // whole blob encodes as cblob exactly on the compressed versions.
        let data = compressible(200_000);
        let h = store.write_blob(&data).unwrap();
        assert_eq!(store.read_blob(&h).unwrap(), data);
        let pack = std::fs::read(tmp.path().join("data.pack")).unwrap();
        assert_eq!(
            pack.windows(5).any(|w| w == b"cblob"),
            compress,
            "compression axis of version {ver:?}"
        );
    }
}

#[test]
fn version_matrix_create_via_env() {
    let _guard = ENV_LOCK.lock().unwrap();
    // (zstd env, v4 env, expected version file). p117 flipped the creation
    // default: ZSTD unset == compressed; "0"/"off" are the opt-outs.
    for (zstd, v4, expect) in [
        (None, false, b"3\n" as &[u8]), // p117 flipped default
        (Some("0"), false, b"2\n" as &[u8]), // explicit opt-out
        (Some("off"), false, b"2\n" as &[u8]),
        (Some("1"), false, b"3\n" as &[u8]),
        (None, true, b"5\n" as &[u8]), // v4 + flipped default
        (Some("0"), true, b"4\n" as &[u8]),
        (Some("1"), true, b"5\n" as &[u8]),
    ] {
        // Fresh process state for each cell: remove first, set per case.
        std::env::remove_var("AGENTVFS_STORE_ZSTD");
        std::env::remove_var("AGENTVFS_STORE_V4");
        if let Some(z) = zstd {
            std::env::set_var("AGENTVFS_STORE_ZSTD", z);
        }
        if v4 {
            std::env::set_var("AGENTVFS_STORE_V4", "1");
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(tmp.path());
        store.init_layout().unwrap();
        std::env::remove_var("AGENTVFS_STORE_ZSTD");
        std::env::remove_var("AGENTVFS_STORE_V4");
        assert_eq!(
            std::fs::read(tmp.path().join("version")).unwrap(),
            expect,
            "creation env composes into the version file"
        );
        assert_eq!(store.identity_v4(), v4, "open mode matches the env choice");
    }
}

#[test]
fn refuse_unknown_version_at_open() {
    // The fail-closed arm: any version this binary does not know refuses
    // at open — the exact mechanism an old binary applies to "4\n"/"5\n"
    // (and, pre-p69, to "6\n".."9\n") stores, simulated here by editing
    // the version file past the known set. ("6\n".."9\n" themselves are
    // known since p69: the compacted-meta forms of "2\n".."5\n" — the
    // version_mode unit test covers their acceptance.)
    for ver in [b"1\n" as &[u8], b"10\n", b"99\n", b""] {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("version"), ver).unwrap();
        let store = ObjectStore::new_pack(tmp.path());
        assert!(
            store.init_layout().is_err(),
            "version {ver:?} must refuse a read-write open"
        );
        assert!(
            ObjectStore::new_pack_read_only(tmp.path()).is_err(),
            "version {ver:?} must refuse a read-only open"
        );
        assert!(
            MemStore::open(tmp.path()).is_err(),
            "version {ver:?} must refuse the mem-half open"
        );
    }

    // A live v4 store doctored to an unknown version refuses the reopen
    // (old-binary skew shape): content untouched, open fails closed.
    let (tmp, store) = store_with_version(b"4\n");
    let data = compressible(100_000);
    let h = store.write_blob(&data).unwrap();
    store.fsync_pending(&[h]).unwrap();
    drop(store);
    std::fs::write(tmp.path().join("version"), b"10\n").unwrap();
    let store = ObjectStore::new_pack(tmp.path());
    assert!(store.init_layout().is_err(), "doctored version refuses at open");
}

#[test]
fn dir_backend_has_no_v4() {
    let _guard = ENV_LOCK.lock().unwrap();
    // The dir layout is the conformance/oracle backend: it writes "1\n"
    // even when the v4 creation env is set, and its chunked blobs keep the
    // legacy whole-file identity.
    std::env::set_var("AGENTVFS_STORE_V4", "1");
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new(tmp.path());
    store.init_layout().unwrap();
    std::env::remove_var("AGENTVFS_STORE_V4");
    assert_eq!(std::fs::read(tmp.path().join("version")).unwrap(), b"1\n");
    assert!(!store.identity_v4(), "the dir backend has no v4 mode");

    let data = compressible(2 * CHUNK_SIZE + 17);
    let h = store.write_blob(&data).unwrap();
    assert_eq!(h, legacy_blob_hash(&data), "dir chunked identity stays legacy");
    assert_eq!(store.read_blob(&h).unwrap(), data);
}

#[test]
fn v4_roundtrip_and_content_identity() {
    let (_tmp, store) = store_with_version(b"4\n");
    let data = compressible(2 * CHUNK_SIZE + 123_457);

    // Identical content ⇒ identical identity (dedup semantics preserved).
    let h1 = store.write_blob(&data).unwrap();
    let h2 = store.write_blob(&data).unwrap();
    assert_eq!(h1, h2);
    // ...and the identity is NOT the legacy stream hash — the tree names
    // the chunk list now (manifest-body hash under its own tag).
    assert_ne!(h1, legacy_blob_hash(&data));

    // Byte-identical reads: whole and ranged across the chunk boundary.
    assert_eq!(store.read_blob(&h1).unwrap(), data);
    let view = store.open_blob(&h1).unwrap();
    assert!(view.chunks.is_some(), "chunked handle");
    let off = CHUNK_SIZE - 25_000;
    let mut buf = vec![0u8; 200_000];
    store.pread_blob(&view, off as u64, &mut buf).unwrap();
    assert_eq!(&buf[..], &data[off..off + 200_000]);

    // The identity is derivable from the chunk list ALONE (the splice's
    // foundation): re-writing the same chunks + manifest by hand lands the
    // same key the streaming write produced.
    let chunks: Vec<_> = data
        .chunks(CHUNK_SIZE)
        .map(|c| store.write_chunk(c).unwrap())
        .collect();
    assert_eq!(
        store.manifest_identity(data.len() as u64, &chunks, legacy_blob_hash(&data)),
        h1,
        "v4 identity composes from the chunk list"
    );
    store
        .write_manifest(data.len() as u64, &chunks, &h1)
        .unwrap();
    assert_eq!(store.read_blob(&h1).unwrap(), data);

    // manifest_identity on a v3 store passes the legacy hash through.
    let (_tmp3, store3) = store_with_version(b"3\n");
    let legacy = legacy_blob_hash(&data);
    assert_eq!(store3.manifest_identity(data.len() as u64, &chunks, legacy), legacy);
}

/// One fixture tree with a chunked file, ingested through both store modes.
fn ingest_fixture(store: &ObjectStore) -> (agentvfs::Hash, Vec<u8>) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("etc")).unwrap();
    let big = compressible(2 * CHUNK_SIZE + 4097);
    std::fs::write(src.join("big.bin"), &big).unwrap();
    std::fs::write(src.join("etc/issue"), b"v4 conformance\n").unwrap();
    std::fs::write(src.join("small.txt"), b"whole-blob record\n").unwrap();

    let wt = WorkingTree::new();
    ingest_v2(&src, store, &wt).expect("ingest_v2");
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize_v2");
    (root, big)
}

#[test]
fn v3_vs_v4_roots_differ_reads_equal() {
    // The conformance surface of the identity change: the SAME fixture
    // ingested under v3 and v4 yields different tree roots (the chunked
    // file's entry names a different key), while every byte reads back
    // identical under both. Small files keep the whole-blob record path in
    // both modes, so only the chunked entry diverges.
    let (_t3, store3) = store_with_version(b"2\n");
    let (_t4, store4) = store_with_version(b"4\n");
    let (root3, big) = ingest_fixture(&store3);
    let (root4, _) = ingest_fixture(&store4);
    assert_ne!(root3, root4, "v3/v4 roots of the same fixture differ by design");

    for (store, root) in [(&store3, &root3), (&store4, &root4)] {
        let wt = WorkingTree::new();
        rebuild_working_tree(root, store, &wt).expect("rebuild");
        let e = wt.lookup(b"/big.bin").expect("big.bin entry");
        assert_eq!(e.kind, EntryKind::Blob);
        assert_eq!(store.read_blob(&e.hash).unwrap(), big, "byte-identical read");
        let small = wt.lookup(b"/small.txt").expect("small.txt entry");
        assert_eq!(
            store.read_blob(&small.hash).unwrap(),
            b"whole-blob record\n".to_vec(),
            "small files unchanged in both modes"
        );
    }
    // The divergence is exactly the chunked entry's key: v3 names the
    // legacy stream hash, v4 the manifest-body hash.
    let wt3 = WorkingTree::new();
    rebuild_working_tree(&root3, &store3, &wt3).unwrap();
    assert_eq!(wt3.lookup(b"/big.bin").unwrap().hash, legacy_blob_hash(&big));
}

#[test]
fn v5_zstd_cell_identity_is_encoding_independent() {
    // "5\n" = v4 identity + compression: chunk records encode compressed,
    // reads decode transparently, and the ROOT equals the uncompressed v4
    // store's (identity rides the chunk list, never the encoding — the
    // Phase 20 identity_is_encoding_independent precedent, extended).
    let (_t4, store4) = store_with_version(b"4\n");
    let (t5, store5) = store_with_version(b"5\n");
    let (root4, big) = ingest_fixture(&store4);
    let (root5, _) = ingest_fixture(&store5);
    assert_eq!(root4, root5, "v4 and v5 roots agree: identity ignores encoding");

    let pack = std::fs::read(t5.path().join("data.pack")).unwrap();
    assert!(
        pack.windows(6).any(|w| w == b"cchunk"),
        "the compressible 1 MiB chunks must encode as cchunk on 5"
    );
    assert_eq!(store5.read_blob(&root_entry_hash(&store5, &root5)).unwrap(), big);
}

/// The /big.bin entry hash of a rebuilt root (read-equivalence helper).
fn root_entry_hash(store: &ObjectStore, root: &agentvfs::Hash) -> agentvfs::Hash {
    let wt = WorkingTree::new();
    rebuild_working_tree(root, store, &wt).unwrap();
    wt.lookup(b"/big.bin").unwrap().hash
}

#[test]
fn v4_manifest_body_hash_is_the_key() {
    // White-box anchor of the v4 route: the manifest record the store
    // appends is indexed under object_hash(b"bman", body) — recomputed
    // here from the manifest body layout, then resolved back by key.
    let (_tmp, store) = store_with_version(b"4\n");
    let data = compressible(CHUNK_SIZE + 999);
    let chunks: Vec<_> = data
        .chunks(CHUNK_SIZE)
        .map(|c| store.write_chunk(c).unwrap())
        .collect();
    let mut body = (data.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    for h in &chunks {
        body.extend_from_slice(&h.0);
    }
    let expect = object_hash(b"bman", &body);
    store.write_manifest(data.len() as u64, &chunks, &expect).unwrap();
    let view = store.open_blob(&expect).expect("the body hash resolves the manifest");
    assert_eq!(view.payload_size, data.len() as u64);
    assert_eq!(view.chunks.unwrap(), chunks);
}

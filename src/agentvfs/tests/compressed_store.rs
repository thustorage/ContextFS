//! Phase 20 (spec 2026-08-15-agentvfs-phase20-cas-compression-design.md):
//! seekable-compressed pack stores (version "3\n") — round-trip, fallback,
//! identity, reopen, layered fork, and the mem half.
#![cfg(unix)]

use agentvfs::object_store::{ObjectStore, CHUNK_SIZE};
use agentvfs::pack_store::MemStore;

/// A compressible payload: text-like repetition with per-block variation.
fn compressible(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut i = 0u32;
    while v.len() < len {
        v.extend_from_slice(format!("line {i:06} of the agentvfs compression fixture\n").as_bytes());
        i += 1;
    }
    v.truncate(len);
    v
}

/// xorshift64* PRNG bytes — incompressible.
fn random_bytes(len: usize) -> Vec<u8> {
    let mut x = 0x243F6A8885A308D3u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

fn v3_store() -> (tempfile::TempDir, ObjectStore) {
    std::env::set_var("AGENTVFS_STORE_ZSTD", "1");
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(tmp.path());
    store.init_layout().unwrap();
    (tmp, store)
}

fn pack_file(tmp: &tempfile::TempDir, name: &str) -> Vec<u8> {
    std::fs::read(tmp.path().join(name)).unwrap()
}

#[test]
fn version_gate_and_whole_blob_roundtrip() {
    let (tmp, store) = v3_store();
    assert_eq!(pack_file(&tmp, "version"), b"3\n");

    let data = compressible(200_000);
    let h = store.write_blob(&data).unwrap();
    // the record landed compressed...
    assert!(
        pack_file(&tmp, "data.pack").windows(5).any(|w| w == b"cblob"),
        "compressible 200 KB blob must encode as cblob"
    );
    // ...reads back whole, and ranged through the decoded handle
    assert_eq!(store.read_blob(&h).unwrap(), data);
    let view = store.open_blob(&h).unwrap();
    assert_eq!(view.payload_size, data.len() as u64);
    let mut buf = vec![0u8; 50_000];
    store.pread_blob(&view, 123_456, &mut buf).unwrap();
    assert_eq!(&buf[..], &data[123_456..173_456]);
}

#[test]
fn chunked_blob_roundtrip_across_chunk_boundary() {
    let (tmp, store) = v3_store();
    let data = compressible(2 * CHUNK_SIZE + 123_457);
    let hashes: Vec<_> = data
        .chunks(CHUNK_SIZE)
        .map(|c| store.write_chunk(c).unwrap())
        .collect();
    let blob_hash = store
        .blob_hash_from_chunks(data.len() as u64, &hashes)
        .unwrap();
    store
        .write_manifest(data.len() as u64, &hashes, &blob_hash)
        .unwrap();

    assert!(
        pack_file(&tmp, "data.pack").windows(6).any(|w| w == b"cchunk"),
        "1 MiB chunks must encode as cchunk"
    );
    let view = store.open_blob(&blob_hash).unwrap();
    assert!(view.chunks.is_some());
    // ranged read spanning the chunk boundary
    let off = CHUNK_SIZE - 25_000;
    let mut buf = vec![0u8; 200_000];
    store.pread_blob(&view, off as u64, &mut buf).unwrap();
    assert_eq!(&buf[..], &data[off..off + 200_000]);
    // and the whole reassembly
    assert_eq!(store.read_blob(&blob_hash).unwrap(), data);
}

/// 20-F4: sequential windowed re-reads across a chunked blob ride the
/// decoded-chunk cache; crossing the 32-entry eviction bound mid-pass must
/// stay correct (miss → re-decode).
#[test]
fn decode_cache_serves_sequential_rereads_across_eviction() {
    let (_tmp, store) = v3_store();
    let data = compressible(40 * CHUNK_SIZE); // 40 chunks > cap of 32
    let hashes: Vec<_> = data
        .chunks(CHUNK_SIZE)
        .map(|c| store.write_chunk(c).unwrap())
        .collect();
    let blob_hash = store
        .blob_hash_from_chunks(data.len() as u64, &hashes)
        .unwrap();
    store
        .write_manifest(data.len() as u64, &hashes, &blob_hash)
        .unwrap();
    let view = store.open_blob(&blob_hash).unwrap();
    let window = 128 * 1024;
    for pass in 0..2 {
        let mut off = 0u64;
        let mut buf = vec![0u8; window];
        while off < data.len() as u64 {
            let n = window.min(data.len() - off as usize);
            store.pread_blob(&view, off, &mut buf[..n]).unwrap();
            assert_eq!(
                &buf[..n],
                &data[off as usize..off as usize + n],
                "pass {pass} offset {off}"
            );
            off += n as u64;
        }
    }
}

#[test]
fn incompressible_content_falls_back_to_plain_records() {
    let (tmp, store) = v3_store();
    let data = random_bytes(100_000);
    let h = store.write_blob(&data).unwrap();
    let pack = pack_file(&tmp, "data.pack");
    assert!(pack.windows(4).any(|w| w == b"blob"), "plain blob record present");
    assert!(
        !pack.windows(5).any(|w| w == b"cblob"),
        "incompressible content must not encode as cblob"
    );
    assert_eq!(store.read_blob(&h).unwrap(), data);
}

#[test]
fn identity_is_encoding_independent() {
    // A v2 store (version file pre-seeded: init_layout adopts it and never
    // compresses, env regardless)...
    let tmp2 = tempfile::tempdir().unwrap();
    std::fs::write(tmp2.path().join("version"), b"2\n").unwrap();
    let plain_store = ObjectStore::new_pack(tmp2.path());
    plain_store.init_layout().unwrap();
    // ...and a v3 store hash the same plaintext identically.
    let (_tmp3, zstore) = v3_store();
    let data = compressible(150_000);
    assert_eq!(
        plain_store.write_blob(&data).unwrap(),
        zstore.write_blob(&data).unwrap(),
        "the index key is the plaintext hash in either encoding"
    );
}

#[test]
fn reopen_and_read_only_open_decode() {
    let (tmp, store) = v3_store();
    let data = compressible(300_000);
    let h = store.write_blob(&data).unwrap();
    store.fsync_pending(&[h]).unwrap();
    drop(store);

    let env_free = ObjectStore::new_pack(tmp.path()); // version file says v3
    env_free.init_layout().unwrap();
    assert_eq!(env_free.read_blob(&h).unwrap(), data);
    drop(env_free);

    let ro = ObjectStore::new_pack_read_only(tmp.path()).unwrap();
    assert_eq!(ro.read_blob(&h).unwrap(), data);
}

#[test]
fn layered_child_reads_parent_compressed_records() {
    let (ptmp, parent) = v3_store();
    let data = compressible(250_000);
    let h = parent.write_blob(&data).unwrap();
    parent.fsync_pending(&[h]).unwrap();

    let ctmp = tempfile::tempdir().unwrap();
    let child = ObjectStore::new_pack_layered(
        ctmp.path(),
        ObjectStore::new_pack_read_only(ptmp.path()).unwrap(),
    );
    child.init_layout().unwrap();
    assert_eq!(child.read_blob(&h).unwrap(), data);
}

#[test]
fn memstore_pages_roundtrip_and_reopen() {
    let (tmp, store) = v3_store();
    drop(store);

    let page = compressible(4096);
    let mut mem = MemStore::open(tmp.path()).unwrap();
    let h = mem.write_record(b"chunk", &page).unwrap();
    assert!(
        pack_file(&tmp, "mem.pack").windows(6).any(|w| w == b"cchunk"),
        "a 4 KiB page must encode as cchunk"
    );
    assert_eq!(mem.read_record(b"chunk", &h).unwrap(), page);
    mem.commit().unwrap();
    drop(mem);

    // reopen: recovery scans c-records (tag-agnostic) and reads decode
    let mem = MemStore::open(tmp.path()).unwrap();
    assert_eq!(mem.read_record(b"chunk", &h).unwrap(), page);
}

/// The pre-registered kill-during-append cell on a compressed store: a torn
/// tail (the expected crash signature) truncates away; committed c-records
/// decode; the store keeps accepting appends after recovery.
#[test]
fn kill_during_append_recovery_on_compressed_store() {
    let (tmp, store) = v3_store();
    let committed = compressible(120_000);
    let h = store.write_blob(&committed).unwrap();
    store.fsync_pending(&[h]).unwrap();
    let committed_data_len = pack_file(&tmp, "data.pack").len() as u64;
    let committed_meta_len = pack_file(&tmp, "meta.log").len() as u64;
    drop(store);

    // Crash signature: a half-written record/envelope at each tail.
    for name in ["data.pack", "meta.log"] {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(tmp.path().join(name))
            .unwrap();
        f.write_all(b"AVD1\xFF\x00partial").unwrap();
    }

    let store = ObjectStore::new_pack(tmp.path());
    store.init_layout().unwrap();
    assert_eq!(pack_file(&tmp, "data.pack").len() as u64, committed_data_len);
    assert_eq!(pack_file(&tmp, "meta.log").len() as u64, committed_meta_len);
    assert_eq!(store.read_blob(&h).unwrap(), committed);
    // still writable: a fresh append lands after the truncated prefix
    let more = compressible(60_000);
    let h2 = store.write_blob(&more).unwrap();
    store.fsync_pending(&[h2]).unwrap();
    assert_eq!(store.read_blob(&h2).unwrap(), more);
}

/// Same crash signature on the mem half: mem.pack's scan ends at the
/// consistent prefix and committed cchunk pages still decode.
#[test]
fn memstore_kill_during_append_recovery() {
    let (tmp, store) = v3_store();
    drop(store);
    let mut mem = MemStore::open(tmp.path()).unwrap();
    let page = compressible(4096);
    let h = mem.write_record(b"chunk", &page).unwrap();
    mem.commit().unwrap();
    let committed_len = pack_file(&tmp, "mem.pack").len() as u64;
    drop(mem);

    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(tmp.path().join("mem.pack"))
            .unwrap();
        f.write_all(b"AVD1\xFFtorn").unwrap();
    }

    let mem = MemStore::open(tmp.path()).unwrap();
    assert_eq!(mem.mem_len(), committed_len);
    assert_eq!(mem.read_record(b"chunk", &h).unwrap(), page);
}

//! Regression: a concurrent object write must never lose its index entry to
//! an index-table merge.
//!
//! merge() snapshots the delta under a read lock and clears it later under a
//! write lock, while the table's coverage watermarks were captured by the
//! caller before the merge started. An insert that lands in that window is
//! wiped from the delta, is absent from the table, and its meta.log envelope
//! is already behind the watermark — so the next open's tail replay skips it
//! and the hash is unknown forever: CAS dedup misses (every later write of
//! the same content re-appends bytes the store already holds) and reads of
//! that object fail.

use std::sync::Arc;

use agentvfs::hash::Hash;
use agentvfs::object_store::ObjectStore;

#[test]
fn concurrent_writes_and_merges_keep_every_object_indexed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("store");
    let store = Arc::new(ObjectStore::new_pack(&root));
    store.init_layout().expect("init layout");

    let writer = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            let mut hashes = Vec::new();
            for i in 0..600u32 {
                let body = format!("concurrent-body-{i}").into_bytes();
                hashes.push(store.write_blob(&body).expect("write blob"));
            }
            hashes
        })
    };
    let merger = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            let seed = store.write_blob(b"ref-anchor").expect("anchor blob");
            for i in 0..300u32 {
                // Each ref update runs the merge cadence; a small index merges
                // on every one, so this hammers snapshot/clear against the
                // writer's inserts.
                let name = format!("branch-{i}");
                store
                    .compare_and_swap_ref(&name, None, &seed)
                    .expect("create ref");
            }
        })
    };

    let hashes: Vec<Hash> = writer.join().expect("writer thread");
    merger.join().expect("merger thread");
    drop(store);

    // Reopen: the tail replay starts at the adopted table's watermark, so an
    // entry the merge dropped is gone for good.
    let reopened = ObjectStore::new_pack(&root);
    reopened.init_layout().expect("reopen store");

    let lost: Vec<&Hash> = hashes
        .iter()
        .filter(|hash| reopened.read_blob(hash).is_err())
        .collect();
    assert!(
        lost.is_empty(),
        "{} of {} objects lost their index entry across a concurrent merge",
        lost.len(),
        hashes.len()
    );
}

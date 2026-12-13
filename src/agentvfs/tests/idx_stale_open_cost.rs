//! Measures what an open pays when the on-disk data.idx table is stale.
//!
//! The commit-side cadence (`pack_idx_merge_due`) skips the table rewrite for
//! stores above `PACK_IDX_MERGE_SMALL` (8192 entries) until the meta.log delta
//! past the table's recorded coverage reaches `max(4 MiB, table_bytes/16)`.
//! The open then replays that delta: a sequential scan of the meta.log tail
//! plus a forward checksum scan of the data.pack tail.
//!
//! Env: AGENTVFS_BENCH_ROOT  store root (default: tempdir)
//!      AGENTVFS_BENCH_BLOB  payload bytes per object (default 800)
//!      AGENTVFS_BENCH_BASE  objects before the merge (default 70000)
//!      AGENTVFS_BENCH_TAIL  objects appended after the merge (default 60000)
//!      AGENTVFS_BENCH_COLD  1 = evict page cache before every open (default 1)

use std::os::unix::io::AsRawFd;
use std::time::Instant;

use agentvfs::ObjectStore;

fn rchar() -> u64 {
    let text = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("rchar: ") {
            return rest.trim().parse().unwrap_or(0);
        }
    }
    0
}

fn len_of(root: &std::path::Path, name: &str) -> u64 {
    std::fs::metadata(root.join(name)).map(|m| m.len()).unwrap_or(0)
}

/// Deterministic incompressible bytes (splitmix64), so the data.pack tail is
/// the size a real payload would produce instead of a compressed stub.
fn fill_random(buf: &mut [u8], mut state: u64) {
    for chunk in buf.chunks_mut(8) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let bytes = z.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

fn evict(root: &std::path::Path) {
    for name in ["data.pack", "meta.log", "data.idx"] {
        let path = root.join(name);
        if let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            let _ = file.sync_all();
            unsafe {
                libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
}

fn write_blobs(store: &ObjectStore, from: usize, count: usize, blob: usize) {
    let mut data = vec![0u8; blob];
    for index in from..from + count {
        fill_random(&mut data, index as u64 + 1);
        store.write_blob(&data).unwrap();
    }
    let pending: Vec<_> = store.drain_pending().into_iter().collect();
    store.fsync_pending(&pending).unwrap();
}

fn measure_open(root: &std::path::Path, label: &str, cold: bool) {
    if cold {
        evict(root);
    }
    let before = rchar();
    let started = Instant::now();
    let store = ObjectStore::new_pack_read_only(root).unwrap();
    let elapsed = started.elapsed();
    let read = rchar() - before;
    assert!(store.read_ref("main").unwrap().is_some());
    println!(
        "OPEN {label:12} cold={cold} wall={:>9.3} ms  rchar={:>12} B ({:>7.2} MiB)",
        elapsed.as_secs_f64() * 1000.0,
        read,
        read as f64 / 1048576.0
    );
}

#[test]
fn stale_index_open_cost() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::env::var("AGENTVFS_BENCH_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| tmp.path().join("store"));
    let blob: usize = std::env::var("AGENTVFS_BENCH_BLOB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(800);
    let base: usize = std::env::var("AGENTVFS_BENCH_BASE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(70_000);
    let tail: usize = std::env::var("AGENTVFS_BENCH_TAIL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    let cold = std::env::var("AGENTVFS_BENCH_COLD").as_deref() != Ok("0");

    std::fs::create_dir_all(&root).unwrap();
    println!(
        "root={} blob={blob}B base={base} tail={tail} cold={cold}",
        root.display()
    );

    // 1. Build past the 8192-entry band and past the 4 MiB lag floor, then let
    //    one ref update write the table (the merge the cadence owes).
    let store = ObjectStore::new_pack(&root);
    store.init_layout().unwrap();
    write_blobs(&store, 0, base, blob);
    let anchor = store.write_blob(b"anchor").unwrap();
    let merge_started = Instant::now();
    store.write_ref("main", &anchor).unwrap();
    let merge_ms = merge_started.elapsed().as_secs_f64() * 1000.0;
    let meta_at_merge = len_of(&root, "meta.log");
    let data_at_merge = len_of(&root, "data.pack");
    let idx_at_merge = len_of(&root, "data.idx");
    println!(
        "MERGE (table rewrite at {} entries) wall={merge_ms:.3} ms  data.idx={idx_at_merge} B ({:.2} MiB)",
        base + 1,
        idx_at_merge as f64 / 1048576.0
    );
    drop(store);

    // 2. Fresh table: the open has nothing to replay beyond verifying the table.
    measure_open(&root, "fresh", cold);

    // 3. Append a tail below the lag floor and never write a ref, so the table
    //    stays stale by exactly that delta.
    let store = ObjectStore::new_pack(&root);
    store.init_layout().unwrap();
    write_blobs(&store, base, tail, blob);
    drop(store);
    let meta_tail = len_of(&root, "meta.log") - meta_at_merge;
    let data_tail = len_of(&root, "data.pack") - data_at_merge;
    let idx_after = len_of(&root, "data.idx");
    println!(
        "STALE delta: meta.log={meta_tail} B ({:.2} MiB, floor 4 MiB)  data.pack={data_tail} B ({:.2} MiB)  table unchanged={}",
        meta_tail as f64 / 1048576.0,
        data_tail as f64 / 1048576.0,
        idx_after == idx_at_merge
    );
    assert_eq!(idx_after, idx_at_merge, "a merge fired; the tail is not stale");

    // 4. Stale table: the open replays both tails.
    measure_open(&root, "stale", cold);

    // 5. No table at all: the open replays the whole store.
    std::fs::remove_file(root.join("data.idx")).unwrap();
    measure_open(&root, "no-table", cold);
}

//! Pack backend conformance (spec: Testing/Conformance):
//!  - ingest the same fixture tree through both backends -> identical root
//!    hash, and the C++ `cas-digest` oracle agrees (tree hashes are
//!    storage-layout-independent by construction — tested, not asserted).
//!    Phase 23: this dir-vs-pack identical-roots oracle is v3-only by
//!    construction — the dir backend has no v4 mode, and v3/v4 pack roots
//!    of the same fixture differ by design (the v4 chunk-list identity;
//!    see the matrix cell below, spec 2026-08-16 §5);
//!  - proptest: random op sequences (write/commit/rollback/fork/compact)
//!    against pack, model-checked against an in-memory oracle.
//!
//! Requires the C++ oracle (`cmake --build build --target cas-digest`),
//! overridable via env CAS_DIGEST_CPP — same convention as conformance.rs.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use agentvfs::hash::{hash_to_hex, Hash};
use agentvfs::ingest::{ingest_v1, ingest_v2};
use agentvfs::object_store::{ObjectStore, CHUNK_SIZE};
use agentvfs::tree_serialize::{
    rebuild_working_tree, serialize_working_tree_v1, serialize_working_tree_v2,
};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};
use proptest::prelude::*;

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .nth(2)
        .unwrap_or_else(|| manifest.parent().unwrap())
        .to_path_buf()
}

fn cpp_digest() -> PathBuf {
    std::env::var("CAS_DIGEST_CPP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace_root().join("build/cas-digest"))
}

fn cpp(args: &[&str]) -> String {
    let out = Command::new(cpp_digest())
        .args(args)
        .output()
        .expect("run C++ cas-digest (build it: cmake --build build --target cas-digest)");
    assert!(
        out.status.success(),
        "C++ cas-digest failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

fn build_fixture(src: &std::path::Path) {
    std::fs::create_dir_all(src.join("bin")).unwrap();
    std::fs::create_dir_all(src.join("etc/empty.d")).unwrap();
    std::fs::write(src.join("empty"), b"").unwrap();
    std::fs::write(src.join("hello.txt"), b"hello pack\n").unwrap();
    let pattern: Vec<u8> = (0..=255u8).cycle().take(65536).collect();
    std::fs::write(src.join("bin/pattern.bin"), pattern).unwrap();
    std::fs::write(src.join("etc/issue"), b"pack conformance\n").unwrap();
    std::os::unix::fs::symlink("hello.txt", src.join("link")).unwrap();
}

fn ingest_and_serialize(
    store: &ObjectStore,
    src: &std::path::Path,
    v2: bool,
) -> Hash {
    let wt = WorkingTree::new();
    if v2 {
        ingest_v2(src, store, &wt).expect("ingest_v2");
        let mut written = Vec::new();
        serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize_v2")
    } else {
        ingest_v1(src, store, &wt).expect("ingest_v1");
        let mut written = Vec::new();
        serialize_working_tree_v1(&wt, store, &mut written, None).expect("serialize_v1")
    }
}

#[test]
fn dual_backend_root_hash_equality_and_cpp_oracle() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    build_fixture(&src);

    let dir_store = ObjectStore::new(&tmp.path().join("store-dir"));
    dir_store.init_layout().unwrap();
    let pack_store = ObjectStore::new_pack(&tmp.path().join("store-pack"));
    pack_store.init_layout().unwrap();

    // v1: both backends and the C++ oracle agree.
    let root_dir_v1 = ingest_and_serialize(&dir_store, &src, false);
    let root_pack_v1 = ingest_and_serialize(&pack_store, &src, false);
    assert_eq!(
        root_dir_v1, root_pack_v1,
        "v1 root hashes diverge across backends"
    );
    let cpp_root = cpp(&["--v1", src.to_str().expect("utf8 src path")]);
    assert_eq!(
        cpp_root.trim(),
        hash_to_hex(&root_pack_v1),
        "C++ cas-digest disagrees with the pack backend root"
    );

    // v2 (xattrs included; the C++ has no v2 write path, so the check is
    // dir-vs-pack only).
    xattr::set(src.join("etc/issue"), "user.pack", b"1").expect("set xattr");
    let root_dir_v2 = ingest_and_serialize(&dir_store, &src, true);
    let root_pack_v2 = ingest_and_serialize(&pack_store, &src, true);
    assert_eq!(
        root_dir_v2, root_pack_v2,
        "v2 root hashes diverge across backends"
    );
}

/// Phase 23 (§5): the pack arm matrix gains a v4 cell. v3 and v4 pack
/// roots of the SAME fixture differ BY DESIGN — the chunked file's entry
/// names a different key (legacy whole-file stream hash vs manifest-body
/// hash) — while every byte reads back equal under both roots. The v4
/// store is pre-seeded via its version file (creation env would race the
/// other cells — lib tests share one process).
#[test]
fn pack_v3_vs_v4_matrix_roots_differ_reads_equal() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    // A chunked file (> CHUNK_SIZE) — the identity divergence source —
    // plus a whole-blob file that stays mode-independent in both arms.
    let big: Vec<u8> = (0..=255u8).cycle().take(CHUNK_SIZE * 2 + 4097).collect();
    std::fs::write(src.join("big.bin"), &big).unwrap();
    std::fs::write(src.join("small.txt"), b"mode-independent\n").unwrap();

    let store3 = ObjectStore::new_pack(&tmp.path().join("store-v3"));
    store3.init_layout().unwrap();
    let root4 = tmp.path().join("store-v4");
    std::fs::create_dir_all(&root4).unwrap();
    std::fs::write(root4.join("version"), b"4\n").unwrap();
    let store4 = ObjectStore::new_pack(&root4);
    store4.init_layout().unwrap();

    let root_v3 = ingest_and_serialize(&store3, &src, true);
    let root_v4 = ingest_and_serialize(&store4, &src, true);
    assert_ne!(
        root_v3, root_v4,
        "v3/v4 roots of the same fixture differ by design (identity change)"
    );

    // Byte-level read equivalence across the two roots.
    for (store, root) in [(&store3, &root_v3), (&store4, &root_v4)] {
        let wt = WorkingTree::new();
        rebuild_working_tree(root, store, &wt).expect("rebuild");
        let big_e = wt.lookup(b"/big.bin").expect("big.bin entry");
        assert_eq!(
            store.read_blob(&big_e.hash).unwrap(),
            big,
            "chunked content reads byte-identical"
        );
        let small_e = wt.lookup(b"/small.txt").expect("small.txt entry");
        assert_eq!(
            store.read_blob(&small_e.hash).unwrap(),
            b"mode-independent\n".to_vec()
        );
    }
}

// ---------- proptest: op sequences model-checked against an oracle ----------

const BRANCHES: [&str; 4] = ["main", "dev", "exp/a", "tmp-1"];

#[derive(Debug, Clone)]
enum Op {
    /// Write a blob.
    Write(Vec<u8>),
    /// Build a flat v2 tree from up to 4 already-written blobs (chosen by
    /// `seed`) and point branch `branch` at it.
    Commit(u8, u8),
    /// Re-point branch `branch` at an older root from its history.
    Rollback(u8, u8),
    /// Point branch `dst` at branch `src`'s current root.
    Fork(u8, u8),
    /// Checkpoint + compact.
    Compact,
}

/// In-memory oracle. Trees are flat (root + blob members), so reachability
/// is: every current branch root plus its member blobs. Commits may only
/// reference blobs that are still alive in the store — a compact with no
/// branch covering a blob collects it, and committing a tree over collected
/// blobs would create a dangling tree (legal, but outside this oracle).
#[derive(Default)]
struct Model {
    /// Every distinct blob ever written (content oracle).
    blobs: BTreeMap<Hash, Vec<u8>>,
    /// Blobs currently present in the store.
    alive: std::collections::BTreeSet<Hash>,
    /// Tree root -> member blob hashes.
    trees: BTreeMap<Hash, Vec<Hash>>,
    /// Branch name -> root history; current root = last. Compaction prunes
    /// history to the current root (collected roots cannot be rolled back to).
    branches: BTreeMap<String, Vec<Hash>>,
}

impl Model {
    fn reachable(&self) -> std::collections::BTreeSet<Hash> {
        let mut out = std::collections::BTreeSet::new();
        for hist in self.branches.values() {
            if let Some(root) = hist.last() {
                out.insert(*root);
                if let Some(members) = self.trees.get(root) {
                    out.extend(members.iter().copied());
                }
            }
        }
        out
    }
}

fn apply_op(store: &ObjectStore, model: &mut Model, op: Op) -> Result<(), TestCaseError> {
    match op {
        Op::Write(data) => {
            let h = store.write_blob(&data).expect("write_blob");
            model.blobs.insert(h, data);
            model.alive.insert(h);
        }
        Op::Commit(branch, seed) => {
            let name = BRANCHES[(branch % 4) as usize];
            let members: Vec<Hash> = model
                .alive
                .iter()
                .cycle()
                .skip(seed as usize)
                .take(4)
                .copied()
                .collect();
            let wt = WorkingTree::new();
            wt.set_base(Default::default());
            for (i, h) in members.iter().enumerate() {
                let path = format!("/f{i}").into_bytes();
                wt.upsert(
                    &path,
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
            let mut written = Vec::new();
            let root =
                serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize_v2");
            store.write_ref(name, &root).expect("write_ref commit");
            model.trees.insert(root, members);
            model.branches.entry(name.to_string()).or_default().push(root);
        }
        Op::Rollback(branch, which) => {
            let name = BRANCHES[(branch % 4) as usize];
            if let Some(hist) = model.branches.get_mut(name) {
                let idx = (which as usize) % hist.len();
                let root = hist[idx];
                store.write_ref(name, &root).expect("write_ref rollback");
                hist.truncate(idx + 1);
            }
        }
        Op::Fork(dst, src) => {
            let dst = BRANCHES[(dst % 4) as usize];
            let src = BRANCHES[(src % 4) as usize];
            if dst != src {
                if let Some(hist) = model.branches.get(src) {
                    let root = *hist.last().expect("non-empty history");
                    store.write_ref(dst, &root).expect("write_ref fork");
                    model.branches.insert(dst.to_string(), vec![root]);
                }
            }
        }
        Op::Compact => {
            let pending: Vec<Hash> = store.drain_pending().into_iter().collect();
            store.fsync_pending(&pending).expect("fsync_pending");
            store.compact().expect("compact");
            for hist in model.branches.values_mut() {
                let last = *hist.last().expect("non-empty history");
                *hist = vec![last];
            }
            // Full liveness check against the oracle.
            let reachable = model.reachable();
            for (h, data) in &model.blobs {
                if reachable.contains(h) {
                    prop_assert_eq!(store.read_blob(h).expect("reachable blob read"), data.clone());
                } else {
                    prop_assert!(!store.object_exists(h), "unreachable blob collected");
                }
            }
            for h in model.trees.keys() {
                prop_assert_eq!(
                    store.object_exists(h),
                    reachable.contains(h),
                    "tree liveness matches oracle"
                );
            }
            let mut n = 0usize;
            store.for_each_object(&mut |_| n += 1).expect("for_each_object");
            prop_assert_eq!(n, reachable.len(), "store holds exactly the live set");
            // The compact just collected every blob outside the live set.
            model.alive = model
                .alive
                .intersection(&reachable)
                .copied()
                .collect();
        }
    }
    // Refs oracle after every op.
    for (name, hist) in &model.branches {
        prop_assert_eq!(
            store.read_ref(name).expect("read_ref"),
            Some(*hist.last().expect("non-empty history")),
            "ref {} matches oracle",
            name
        );
    }
    prop_assert_eq!(
        store.list_refs().expect("list_refs").len(),
        model.branches.len()
    );
    Ok(())
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => proptest::collection::vec(any::<u8>(), 0..48).prop_map(Op::Write),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(b, s)| Op::Commit(b, s)),
        1 => (any::<u8>(), any::<u8>()).prop_map(|(b, h)| Op::Rollback(b, h)),
        1 => (any::<u8>(), any::<u8>()).prop_map(|(d, s)| Op::Fork(d, s)),
        1 => Just(Op::Compact),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn pack_ops_match_in_memory_oracle(ops in proptest::collection::vec(arb_op(), 1..40)) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new_pack(dir.path());
        store.init_layout().expect("init_layout");
        let mut model = Model::default();
        for op in ops {
            apply_op(&store, &mut model, op)?;
        }
    }
}

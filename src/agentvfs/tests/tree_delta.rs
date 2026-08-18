//! tree_delta engine tests: two committed fixture trees per case, the op
//! list asserted exactly — content, order (deletes deep-first, creates
//! shallow-first), subtree-delete elision, tombstone filtering, and the
//! loud refusals (special files in the changed set, non-UTF-8 paths).

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use agentvfs::hash::{object_hash, ZERO_HASH};
use agentvfs::ingest::ingest_v2;
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_delta::{tree_delta, DeltaOp};
use agentvfs::tree_serialize::serialize_working_tree_v2;
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

fn commit(store: &ObjectStore, src: &Path, extra: impl FnOnce(&WorkingTree)) -> agentvfs::hash::Hash {
    let wt = WorkingTree::new();
    ingest_v2(src, store, &wt).expect("ingest_v2");
    extra(&wt);
    let mut written = Vec::new();
    serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize_v2")
}

/// (op, path, mode-if-any) — the uid/gid fields ride the fixture's real
/// ownership (spot-checked separately), not the oracle's business.
fn sig(ops: &[DeltaOp]) -> Vec<(&'static str, &str, Option<u32>)> {
    ops.iter()
        .map(|o| match o {
            DeltaOp::Delete { path } => ("delete", path.as_str(), None),
            DeltaOp::Mkdir { path, mode, .. } => ("mkdir", path.as_str(), Some(*mode)),
            DeltaOp::File { path, mode, .. } => ("file", path.as_str(), Some(*mode)),
            DeltaOp::Symlink { path, .. } => ("symlink", path.as_str(), None),
        })
        .collect()
}

fn build_fixture_a(dir: &Path) {
    std::fs::create_dir_all(dir.join("dir1")).unwrap();
    std::fs::write(dir.join("keep.txt"), b"keep\n").unwrap();
    std::fs::write(dir.join("mod.txt"), b"v1\n").unwrap();
    std::fs::write(dir.join("gone.txt"), b"gone\n").unwrap();
    std::fs::write(dir.join("dir1/sub.txt"), b"sub\n").unwrap();
    std::os::unix::fs::symlink("t1", dir.join("link1")).unwrap();
    std::fs::write(dir.join("mode.txt"), b"mode\n").unwrap();
    std::fs::metadata(dir.join("mode.txt")).unwrap();
    let mut p = std::fs::metadata(dir.join("mode.txt")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o600);
    std::fs::set_permissions(dir.join("mode.txt"), p).unwrap();
    std::fs::write(dir.join("tomb.txt"), b"tomb\n").unwrap();
}

fn build_fixture_b(dir: &Path) {
    std::fs::create_dir_all(dir.join("newdir")).unwrap();
    std::fs::write(dir.join("keep.txt"), b"keep\n").unwrap();
    std::fs::write(dir.join("mod.txt"), b"v2\n").unwrap();
    std::fs::write(dir.join("new.txt"), b"new\n").unwrap();
    std::fs::write(dir.join("newdir/inner.txt"), b"inner\n").unwrap();
    std::os::unix::fs::symlink("t2", dir.join("link1")).unwrap();
    std::fs::write(dir.join("mode.txt"), b"mode\n").unwrap();
}

#[test]
fn delta_create_delete_replace_elide() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().unwrap();
    let (da, db) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&da).unwrap();
    std::fs::create_dir_all(&db).unwrap();
    build_fixture_a(&da);
    build_fixture_b(&db);
    // tomb.txt is tombstoned at B (a Deleted entry — invisible to the
    // visible-tree comparison: it reads as absent).
    let tombstone = |wt: &WorkingTree| {
        wt.upsert(
            b"/tomb.txt",
            Entry {
                kind: EntryKind::Deleted,
                hash: ZERO_HASH,
                mode: 0,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
    };
    let ra = commit(&store, &da, |_| ());
    let rb = commit(&store, &db, tombstone);

    let ops = tree_delta(&store, &ra, &rb).expect("delta A->B");
    assert_eq!(
        sig(&ops),
        vec![
            ("delete", "/tomb.txt", None),
            ("delete", "/gone.txt", None),
            // /dir1/sub.txt is elided under the topmost delete
            ("delete", "/dir1", None),
            ("symlink", "/link1", None),
            ("file", "/mod.txt", Some(0o644)),
            ("file", "/mode.txt", Some(0o644)), // metadata-only change
            ("file", "/new.txt", Some(0o644)),
            ("mkdir", "/newdir", Some(0o755)),
            ("file", "/newdir/inner.txt", Some(0o644)),
        ],
        "ops: {ops:?}"
    );
    // a metadata-carrying op rides the fixture's real ownership
    let b_owner = std::fs::metadata(db.join("new.txt")).unwrap();
    for o in &ops {
        if let DeltaOp::File { path, uid, gid, .. } = o {
            if path == "/new.txt" {
                assert_eq!((*uid, *gid), (b_owner.uid(), b_owner.gid()));
            }
        }
    }

    // The inverse replays back: restores + the B-side additions deleted.
    let inv = tree_delta(&store, &rb, &ra).expect("delta B->A");
    assert_eq!(
        sig(&inv),
        vec![
            ("delete", "/newdir", None),
            ("delete", "/new.txt", None),
            ("mkdir", "/dir1", Some(0o755)),
            ("file", "/gone.txt", Some(0o644)),
            ("symlink", "/link1", None),
            ("file", "/mod.txt", Some(0o644)),
            ("file", "/mode.txt", Some(0o600)),
            ("file", "/tomb.txt", Some(0o644)),
            ("file", "/dir1/sub.txt", Some(0o644)),
        ],
        "inverse ops: {inv:?}"
    );

    // Identity: no ops.
    assert!(tree_delta(&store, &ra, &ra).expect("A->A").is_empty());
}

/// A kind REPLACEMENT is delete-then-create (a guest `cp` onto a symlink
/// would write through the link target — never an overwrite).
#[test]
fn delta_kind_replacement_is_delete_then_create() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().unwrap();
    let (da, db) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&da).unwrap();
    std::fs::create_dir_all(&db).unwrap();
    std::os::unix::fs::symlink("old-target", da.join("sw")).unwrap();
    std::fs::write(db.join("sw"), b"now a file\n").unwrap();
    let ra = commit(&store, &da, |_| ());
    let rb = commit(&store, &db, |_| ());
    let ops = tree_delta(&store, &ra, &rb).expect("delta");
    assert_eq!(
        sig(&ops),
        vec![("delete", "/sw", None), ("file", "/sw", Some(0o644))],
        "ops: {ops:?}"
    );
}

/// Special files in the changed set fail loudly (the guest apply cannot
/// replay them); special files present-and-equal in BOTH are untouched.
#[test]
fn delta_special_change_is_loud() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().unwrap();
    let (da, db) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&da).unwrap();
    std::fs::create_dir_all(&db).unwrap();
    std::fs::write(da.join("x"), b"x\n").unwrap();
    std::fs::write(db.join("x"), b"x\n").unwrap();
    let fifo = Entry {
        kind: EntryKind::Fifo,
        hash: ZERO_HASH,
        mode: 0o644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let ra = commit(&store, &da, |wt| wt.upsert(b"/pipe", fifo));
    let rb = commit(&store, &db, |_| ());
    let e = tree_delta(&store, &ra, &rb).expect_err("fifo delete must refuse");
    assert!(format!("{e}").contains("special"), "{e}");
    // present-and-equal in both: no op, no error.
    let rb2 = commit(&store, &db, |wt| wt.upsert(b"/pipe", fifo));
    assert!(tree_delta(&store, &ra, &rb2).expect("both-present").is_empty());
}

/// A non-UTF-8 path in the changed set fails loudly (the wire is text —
/// lossy-mangled names would apply to the wrong path).
#[test]
fn delta_non_utf8_is_loud() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().unwrap();
    let (da, db) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&da).unwrap();
    std::fs::create_dir_all(&db).unwrap();
    std::fs::write(da.join("x"), b"x\n").unwrap();
    std::fs::write(db.join("x"), b"x\n").unwrap();
    let blob = Entry {
        kind: EntryKind::Blob,
        hash: object_hash(b"blob", b"n\n"),
        mode: 0o644,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let ra = commit(&store, &da, |_| ());
    let rb = commit(&store, &db, |wt| wt.upsert(b"/bad\xff", blob));
    let e = tree_delta(&store, &ra, &rb).expect_err("non-UTF-8 must refuse");
    assert!(format!("{e}").contains("UTF-8"), "{e}");
}

/// The base-aware rule: a path live in the SOURCE overlay but absent from
/// the TARGET's restores the BASE entry when the base provides it (never
/// a delete); a target-side tombstone over a base path is a delete; the
/// None probe degrades to the delta-only oracle form.
#[test]
fn delta_base_aware_restore_and_hide() {
    use agentvfs::tree_delta::{delta_of, overlay_map, tree_delta_with_base, BaseMeta};
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().unwrap();
    let (da, db) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&da).unwrap();
    std::fs::create_dir_all(&db).unwrap();
    // A touched /bf (overlay entry, v2 content); B never did (no entry).
    std::fs::write(da.join("bf"), b"edited\n").unwrap();
    let ra = commit(&store, &da, |_| ());
    let rb = commit(&store, &db, |_| ());
    let tomb = commit(&store, &db, |wt| {
        wt.upsert(
            b"/bf",
            Entry {
                kind: EntryKind::Deleted,
                hash: ZERO_HASH,
                mode: 0,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
    });
    let probe = &mut |p: &[u8]| -> std::io::Result<Option<BaseMeta>> {
        Ok(if p == b"/bf" {
            Some(BaseMeta {
                mode: 0o100644,
                uid: 5,
                gid: 6,
            })
        } else {
            None
        })
    };
    // base provides /bf: A->B restores the BASE entry (mode/uid/gid from
    // the probe), it is NOT a delete.
    let ops = tree_delta_with_base(&store, &ra, &rb, probe).expect("base-aware delta");
    let [DeltaOp::File { path, mode, uid, gid, xattrs }] = ops.as_slice() else {
        panic!("want exactly one File op, got {ops:?}");
    };
    assert_eq!((path.as_str(), *mode, *uid, *gid), ("/bf", 0o644, 5, 6));
    assert!(xattrs.is_empty(), "base-restore carries no xattr payload");
    // the same pair under the None probe (tree_delta) is the oracle form:
    // a plain delete (verdict-equivalent for same-base comparisons).
    assert_eq!(
        sig(&tree_delta(&store, &ra, &rb).expect("delta-only")),
        vec![("delete", "/bf", None)]
    );
    // a target-side tombstone over the base path is a delete either way.
    let ops = tree_delta_with_base(&store, &ra, &tomb, probe).expect("tombstone delta");
    assert_eq!(sig(&ops), vec![("delete", "/bf", None)], "ops: {ops:?}");
    // B->A: /bf live at the target replays the overlay entry (probe-free).
    let ops = tree_delta_with_base(&store, &rb, &ra, probe).expect("inverse");
    assert_eq!(sig(&ops), vec![("file", "/bf", Some(0o644))], "ops: {ops:?}");
    // overlay_map keeps tombstones (the rule's input).
    let wt = agentvfs::working_tree::WorkingTree::new();
    agentvfs::tree_serialize::rebuild_working_tree(&tomb, &store, &wt).expect("rebuild");
    let m = overlay_map(&wt);
    assert_eq!(m.get(b"/bf".as_slice()).map(|e| e.kind), Some(EntryKind::Deleted));
    let _ = delta_of; // referenced via tree_delta_with_base above
}

/// xattrs: compared IDENTITY-FREE (an inode-id re-mint is not a change),
/// carried on the create ops as (name, hex), with the reserved agentvfs.*
/// names filtered out of the payload.
#[test]
fn delta_xattrs_identity_free_and_carried() {
    use agentvfs::attrs::{write_attrs_block, AttrsBlock};
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().unwrap();
    let (da, db) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&da).unwrap();
    std::fs::create_dir_all(&db).unwrap();
    std::fs::write(da.join("f"), b"same content\n").unwrap();
    std::fs::write(db.join("f"), b"same content\n").unwrap();

    let put_attrs = |pairs: Vec<(&[u8], &[u8])>, id_byte: u8| {
        write_attrs_block(
            &store,
            &AttrsBlock {
                xattrs: pairs
                    .into_iter()
                    .map(|(n, v)| (n.to_vec(), v.to_vec()))
                    .collect(),
                device: None,
                inode_id: Some(agentvfs::hash::Hash([id_byte; 32])),
            },
        )
        .expect("write attrs")
    };
    let with_attrs = |attrs: agentvfs::hash::Hash| {
        move |wt: &WorkingTree| {
            let e = wt.lookup(b"/f").expect("f ingested");
            wt.upsert(b"/f", Entry { attrs: Some(attrs), ..e });
        }
    };
    // A: user.x=v1 + a reserved agentvfs.* name (filtered everywhere);
    // B: user.x=v2, fresh inode id; A2: A's filtered set with yet another id.
    let a_id = put_attrs(vec![(b"user.x", b"v1"), (b"agentvfs.shared", b"")], 1);
    let b_id = put_attrs(vec![(b"user.x", b"v2")], 2);
    let a2_id = put_attrs(vec![(b"user.x", b"v1")], 3);
    let ra = commit(&store, &da, with_attrs(a_id));
    let rb = commit(&store, &db, with_attrs(b_id));
    let ra2 = commit(&store, &da, with_attrs(a2_id));

    // A -> B: the xattr changed — one File op carrying exactly (user.x, hex v2).
    let ops = tree_delta(&store, &ra, &rb).expect("delta A->B");
    let [DeltaOp::File { path, xattrs, .. }] = ops.as_slice() else {
        panic!("want exactly one File op, got {ops:?}");
    };
    assert_eq!(path, "/f");
    assert_eq!(
        xattrs.as_slice(),
        &[("user.x".to_string(), "7632".to_string())],
        "v2 as hex, reserved names filtered"
    );
    // A -> A2: same guest-visible set under a different inode id — NO op.
    assert!(
        tree_delta(&store, &ra, &ra2).expect("delta A->A2").is_empty(),
        "an inode-id re-mint is not a change"
    );
}

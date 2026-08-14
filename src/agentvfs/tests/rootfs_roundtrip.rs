//! Spec Test 5: ingest a rootfs with v2, serialize, rebuild, and diff every
//! path against the source filesystem — kind, mode, ownership, content,
//! link counts, xattrs, device numbers. This is the test that would have
//! caught all three format gaps.
use std::collections::HashMap;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use agentvfs::attrs::{read_attrs_block, read_inode_id, read_shared_id};
use agentvfs::hash::Hash;
use agentvfs::ingest::ingest_v2;
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::{link_count, EntryKind, WorkingTree};

// `cargo test` sets cwd to the package dir (src/agentvfs), so resolve the
// workspace-root-relative fixture script against CARGO_MANIFEST_DIR — the same
// convention used by conformance.rs and rafs_smoke.rs (the brief's bare
// `tests/fixtures/gen_mini_rootfs.sh` would otherwise be NotFound).
fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .nth(2)
        .unwrap_or_else(|| manifest.parent().unwrap())
        .to_path_buf()
}

fn fixture() -> PathBuf {
    if let Ok(p) = std::env::var("AGENTVFS_ROOTFS_PATH") {
        return PathBuf::from(p); // nightly: full downloaded rootfs
    }
    // Regenerate on every run so fixture changes (new special-file probes,
    // privileged mode, etc.) cannot be hidden by a stale shared /tmp tree.
    let dir = std::env::temp_dir().join(format!("agentvfs-mini-rootfs-{}", std::process::id()));
    let st = std::process::Command::new(workspace_root().join("tests/fixtures/gen_mini_rootfs.sh"))
        .arg(&dir)
        .status()
        .expect("run gen_mini_rootfs.sh");
    assert!(st.success());
    dir
}

fn list_xattrs(p: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let size = unsafe { libc::llistxattr(c.as_ptr(), std::ptr::null_mut(), 0) };
    assert!(
        size >= 0,
        "llistxattr({}): {}",
        p.display(),
        std::io::Error::last_os_error()
    );
    if size == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let n = unsafe { libc::llistxattr(c.as_ptr(), buf.as_mut_ptr() as *mut i8, buf.len()) };
    assert!(n >= 0);
    buf.truncate(n as usize);
    let mut out = Vec::new();
    for name in buf.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let cname = std::ffi::CString::new(name).unwrap();
        let vsz = unsafe { libc::lgetxattr(c.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0) };
        assert!(vsz >= 0);
        let mut val = vec![0u8; vsz as usize];
        let vn = unsafe {
            libc::lgetxattr(
                c.as_ptr(),
                cname.as_ptr(),
                val.as_mut_ptr() as *mut core::ffi::c_void,
                val.len(),
            )
        };
        assert_eq!(vn, vsz);
        out.push((name.to_vec(), val));
    }
    out.sort();
    out
}

#[test]
fn rootfs_roundtrip_preserves_everything() {
    let full_rootfs = std::env::var_os("AGENTVFS_ROOTFS_PATH").is_some();
    let src = fixture();
    let store_dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::new(store_dir.path());
    store.init_layout().unwrap();
    let wt = WorkingTree::new();
    ingest_v2(&src, &store, &wt).unwrap();
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&wt, &store, &mut written, None).unwrap();
    let rebuilt = WorkingTree::new();
    rebuild_working_tree(&root, &store, &rebuilt).unwrap();

    // walk the source, compare every path
    let mut ino_groups: HashMap<(u64, u64), Vec<Vec<u8>>> = HashMap::new();
    let mut group_inodes: HashMap<Hash, (u64, u64)> = HashMap::new();
    let mut stack = vec![src.clone()];
    let mut checked = 0usize;
    let mut xattr_paths = 0usize;
    let mut capability_paths = 0usize;
    let mut char_devices = 0usize;
    let mut block_devices = 0usize;
    let mut fifos = 0usize;
    let mut sockets = 0usize;
    while let Some(dir) = stack.pop() {
        for ent in std::fs::read_dir(&dir).unwrap() {
            let ent = ent.unwrap();
            let name = ent.file_name();
            if dir == src
                && (name.as_bytes() == b".agentvfs-store"
                    || name.as_bytes() == b".agentvfs-control")
            {
                continue;
            }
            let host_path = ent.path();
            let rel = host_path.strip_prefix(&src).unwrap();
            let mut vpath = b"/".to_vec();
            vpath.extend_from_slice(rel.as_os_str().as_bytes());
            let md = std::fs::symlink_metadata(&host_path).unwrap();
            let e = rebuilt.lookup(&vpath).unwrap_or_else(|| {
                panic!(
                    "{:?} missing after round-trip",
                    String::from_utf8_lossy(&vpath)
                )
            });

            // type bits + permissions
            assert_eq!(
                e.mode,
                md.mode() & 0o177777,
                "{:?} mode",
                String::from_utf8_lossy(&vpath)
            );
            // ownership
            assert_eq!(
                (e.uid, e.gid),
                (md.uid(), md.gid()),
                "{:?} owner",
                String::from_utf8_lossy(&vpath)
            );
            let ty = md.mode() & 0o170000;
            match ty {
                0o100000 => {
                    assert_eq!(e.kind, EntryKind::Blob);
                    let data = std::fs::read(&host_path).unwrap();
                    assert_eq!(
                        store.read_blob(&e.hash).unwrap(),
                        data,
                        "{:?} content",
                        String::from_utf8_lossy(&vpath)
                    );
                    if md.nlink() > 1 {
                        ino_groups
                            .entry((md.dev(), md.ino()))
                            .or_default()
                            .push(vpath.clone());
                    }
                    let shared_id = read_shared_id(&store, &e).unwrap();
                    if md.nlink() > 1 {
                        let gid = shared_id.expect("multi-link file missing shared group id");
                        if let Some(previous) = group_inodes.insert(gid, (md.dev(), md.ino())) {
                            assert_eq!(
                                previous,
                                (md.dev(), md.ino()),
                                "link group merged distinct source inodes"
                            );
                        }
                    } else {
                        assert!(
                            shared_id.is_none(),
                            "single-link file unexpectedly marked shared"
                        );
                        // Phase 14: every entry still carries its minted id
                        assert!(read_inode_id(&store, &e).unwrap().is_some());
                    }
                }
                0o040000 => {
                    assert_eq!(e.kind, EntryKind::Tree);
                    stack.push(host_path.clone());
                }
                0o120000 => {
                    assert_eq!(e.kind, EntryKind::Symlink);
                    let target = std::fs::read_link(&host_path).unwrap();
                    assert_eq!(
                        store.read_blob(&e.hash).unwrap(),
                        target.as_os_str().as_bytes()
                    );
                }
                0o020000 => {
                    assert_eq!(e.kind, EntryKind::Device);
                    let dev = read_attrs_block(&store, &e.attrs.expect("device attrs"))
                        .unwrap()
                        .device
                        .expect("device numbers");
                    assert_eq!(dev, (libc::major(md.rdev()), libc::minor(md.rdev())));
                    char_devices += 1;
                }
                0o060000 => {
                    assert_eq!(e.kind, EntryKind::Device);
                    let dev = read_attrs_block(&store, &e.attrs.expect("device attrs"))
                        .unwrap()
                        .device
                        .expect("device numbers");
                    assert_eq!(dev, (libc::major(md.rdev()), libc::minor(md.rdev())));
                    block_devices += 1;
                }
                0o010000 => {
                    assert_eq!(e.kind, EntryKind::Fifo);
                    fifos += 1;
                }
                0o140000 => {
                    assert_eq!(e.kind, EntryKind::Socket);
                    sockets += 1;
                }
                other => panic!("unexpected file type {other:o}"),
            }
            // Xattrs must match in both directions. An attrs block may exist
            // only for a device/link group, so compare its xattr subset even
            // when the source has none; this catches both dropped and invented
            // xattrs. Reserved `agentvfs.*` records (the Phase 14 shared
            // marker, mtime, anchors) are daemon-internal — the guest never
            // sees them — so they are excluded from the comparison.
            let expect_x = list_xattrs(&host_path);
            let mut got_x: Vec<(Vec<u8>, Vec<u8>)> = match e.attrs {
                Some(attrs) => read_attrs_block(&store, &attrs)
                    .unwrap()
                    .xattrs
                    .into_iter()
                    .filter(|(n, _)| !n.starts_with(b"agentvfs."))
                    .collect(),
                None => Vec::new(),
            };
            got_x.sort();
            assert_eq!(
                got_x,
                expect_x,
                "{:?} xattrs",
                String::from_utf8_lossy(&vpath)
            );
            if !expect_x.is_empty() {
                xattr_paths += 1;
                if expect_x
                    .iter()
                    .any(|(name, _)| name.as_slice() == b"security.capability")
                {
                    capability_paths += 1;
                }
            }
            checked += 1;
        }
    }
    assert!(checked > 5, "fixture sanity");
    let mut rebuilt_count = 0usize;
    rebuilt.for_each(&mut |_, _| rebuilt_count += 1);
    assert_eq!(rebuilt_count, checked, "round-trip produced extra entries");
    assert!(xattr_paths > 0, "fixture must contain at least one xattr");
    assert!(fifos > 0, "fixture must contain a FIFO");
    assert!(sockets > 0, "fixture must contain a Unix socket");

    // hardlink groups: same (dev,ino) -> same group id, nlink == group size
    let mut hardlink_groups_checked = 0usize;
    for paths in ino_groups.values() {
        if paths.len() < 2 {
            continue;
        }
        let gid = read_inode_id(&store, &rebuilt.lookup(&paths[0]).unwrap())
            .unwrap()
            .expect("link group");
        for p in &paths[1..] {
            assert_eq!(
                read_inode_id(&store, &rebuilt.lookup(p).unwrap()).unwrap(),
                Some(gid)
            );
        }
        let md = std::fs::symlink_metadata(src.join(std::path::PathBuf::from(
            std::ffi::OsString::from_vec(paths[0][1..].to_vec()),
        )))
        .unwrap();
        assert_eq!(
            link_count(&rebuilt, &store, &paths[0]).unwrap() as u64,
            md.nlink(),
            "st_nlink"
        );
        hardlink_groups_checked += 1;
    }
    assert!(
        hardlink_groups_checked > 0,
        "fixture must contain a hardlink group"
    );

    // The nightly fixture augments a real container rootfs with privileged
    // probes so the acceptance gate cannot go green without exercising device
    // numbers and a real security.capability value.
    if full_rootfs {
        assert!(
            char_devices > 0,
            "full rootfs fixture must contain a char device"
        );
        assert!(
            block_devices > 0,
            "full rootfs fixture must contain a block device"
        );
        assert!(
            capability_paths > 0,
            "full rootfs fixture must contain security.capability"
        );
    }

    // fixpoint: the rebuilt tree re-serializes to the same root hash
    let mut written2 = Vec::new();
    let root2 = serialize_working_tree_v2(&rebuilt, &store, &mut written2, None).unwrap();
    assert_eq!(root, root2);
}

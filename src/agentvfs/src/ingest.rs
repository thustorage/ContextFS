//! Directory ingestion with v1 semantics — a behavioral replica of
//! cas::Bootstrap's walk (src/cas/bootstrap.cpp), minus threading.
//! v2 ingestion (hardlinks, xattrs, devices) arrives in Task 14.

use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::error::{CasError, Result};
use crate::hash::ZERO_HASH;
use crate::object_store::ObjectStore;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

/// Map a POSIX `st_mode` into the mode word Bootstrap stores on
/// `WorkingTreeEntry` (bootstrap.cpp:37-46). The C++ helper takes
/// `fs::file_type` + `fs::perms`; in Rust we get the raw `st_mode` from
/// `MetadataExt::mode()`, so the perms are extracted with `& 0o7777` (the
/// same 12 bits `fs::perms` carries — owner/group/other rwx plus
/// setuid/setgid/sticky) and exactly one S_IF* type bit is OR'd back in.
/// Other file types (block/char/fifo/socket) yield just the perm bits with
/// no type bit set — they are skipped by the caller before this matters.
pub fn encode_mode_v1(st_mode: u32) -> u32 {
    let perms = st_mode & 0o7777;
    match st_mode & 0o170000 {
        0o100000 => perms | 0o100000, // S_IFREG
        0o040000 => perms | 0o040000, // S_IFDIR
        0o120000 => perms | 0o120000, // S_IFLNK
        _ => perms,
    }
}

fn is_reserved_root_name(name: &[u8]) -> bool {
    name == b".agentvfs-store" || name == b".agentvfs-control"
}

/// `ingest_v1` walks `source_root` and publishes every reachable entry into
/// `wt`, mirroring `Bootstrap::walk_bg` (src/cas/bootstrap.cpp). Threading,
/// stop-flag interruption, and `inode_map` plumbing are omitted — the v1
/// contract is a one-shot full walk that ends by folding the delta into an
/// authoritative base (`bootstrap.cpp:297-300`).
pub fn ingest_v1(source_root: &Path, store: &ObjectStore, wt: &WorkingTree) -> Result<()> {
    wt.begin_source_walk();
    // BFS like walk_bg (bootstrap.cpp:211-286). Iteration order does not
    // affect hashes: the working-tree map is byte-sorted at serialization.
    let mut queue: std::collections::VecDeque<Vec<u8>> = Default::default();
    queue.push_back(b"/".to_vec());
    while let Some(vpath) = queue.pop_front() {
        let abspath = if vpath == b"/" {
            source_root.to_path_buf()
        } else {
            // source_abs (bootstrap.cpp:18-20): root + vpath.
            let mut p = source_root.as_os_str().as_bytes().to_vec();
            p.extend_from_slice(&vpath);
            std::path::PathBuf::from(std::ffi::OsString::from_vec(p))
        };
        let read = match std::fs::read_dir(&abspath) {
            Ok(r) => r,
            Err(e) => return Err(CasError::Io(e)),
        };
        for entry in read {
            let entry = entry?;
            let name = entry.file_name();
            let name_b = name.as_bytes();
            // Reserved names skipped AT THE ROOT ONLY (bootstrap.cpp:14-16,241).
            if vpath == b"/" && is_reserved_root_name(name_b) {
                continue;
            }
            // child_v = (vpath == "/") ? "/" + name : vpath + "/" + name
            // (bootstrap.cpp:242-243). The separator is mandatory for non-root
            // vpaths — without it `/etc` + `hostname` would collide into
            // `/etchostname`. (The brief's verbatim snippet dropped the `/`;
            // restored here to match the C++ and the brief's own test.)
            let mut child_v = if vpath == b"/" {
                b"/".to_vec()
            } else {
                let mut v = vpath.clone();
                v.push(b'/');
                v
            };
            child_v.extend_from_slice(name_b);
            // symlink_metadata (never follows links), fetched once and used by
            // both branches — matches bootstrap's entry.symlink_status()
            // (bootstrap.cpp:245).
            let st = std::fs::symlink_metadata(entry.path())?;
            let mode = st.mode();
            let type_bits = mode & 0o170000;
            if wt.lookup_raw(&child_v).is_some() {
                // Already ingested (matches bootstrap's existing-entry branch,
                // bootstrap.cpp:255-259): a hardlink revisits a vpath whose
                // content is already in the tree. v1 records no link identity.
                if type_bits == 0o040000 {
                    queue.push_back(child_v);
                }
                continue;
            }
            match type_bits {
                0o040000 => {
                    // directory: {Tree, ZERO_HASH, mode} (bootstrap.cpp:81-83)
                    wt.insert_source(
                        &child_v,
                        Entry {
                            kind: EntryKind::Tree,
                            hash: ZERO_HASH,
                            mode: encode_mode_v1(mode),
                            uid: 0,
                            gid: 0,
                            attrs: None,
                        },
                    );
                    queue.push_back(child_v);
                }
                0o120000 => {
                    // symlink: target stored as a blob (bootstrap.cpp:86-103)
                    let target = std::fs::read_link(entry.path())?;
                    let h = store.write_blob(target.as_os_str().as_bytes())?;
                    wt.insert_source(
                        &child_v,
                        Entry {
                            kind: EntryKind::Symlink,
                            hash: h,
                            mode: encode_mode_v1(mode),
                            uid: 0,
                            gid: 0,
                            attrs: None,
                        },
                    );
                }
                0o100000 => {
                    // regular file: whole-read into a blob (bootstrap.cpp:105-141)
                    let data = std::fs::read(entry.path())?;
                    let h = store.write_blob(&data)?;
                    wt.insert_source(
                        &child_v,
                        Entry {
                            kind: EntryKind::Blob,
                            hash: h,
                            mode: encode_mode_v1(mode),
                            uid: 0,
                            gid: 0,
                            attrs: None,
                        },
                    );
                }
                _ => {
                    // Special files (block/char/fifo/socket) are silently
                    // skipped in v1 (bootstrap.cpp:143-148). The entry is
                    // neither inserted nor recursed into.
                }
            }
        }
    }
    // Freeze point (bootstrap.cpp:297-300): fold the delta into the immutable
    // shared base so the tree becomes authoritative and tombstone hygiene
    // activates.
    wt.fold_into_base();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::ObjectStore;
    use crate::working_tree::{EntryKind, WorkingTree};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }

    #[test]
    fn ingests_files_dirs_symlinks_skips_specials_and_reserved() {
        let (d, s) = tmp();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("etc")).unwrap();
        std::fs::write(src.join("etc/hostname"), b"vm1\n").unwrap();
        std::fs::write(src.join(".agentvfs-store"), b"reserved").unwrap();
        std::os::unix::fs::symlink("etc/hostname", src.join("hostlink")).unwrap();
        // fifo: unprivileged special file; v1 ingest must SKIP it silently
        let c = std::ffi::CString::new(src.join("pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let wt = WorkingTree::new();
        ingest_v1(&src, &s, &wt).unwrap();

        // "/" is NOT inserted (bootstrap never inserts it)
        assert!(wt.lookup_raw(b"/").is_none());
        assert_eq!(wt.lookup(b"/etc").unwrap().kind, EntryKind::Tree);
        let h = wt.lookup(b"/etc/hostname").unwrap();
        assert_eq!(h.kind, EntryKind::Blob);
        assert_eq!(h.mode & 0o170000, 0o100000);
        assert_eq!(s.read_blob(&h.hash).unwrap(), b"vm1\n");
        let link = wt.lookup(b"/hostlink").unwrap();
        assert_eq!(link.kind, EntryKind::Symlink);
        assert_eq!(s.read_blob(&link.hash).unwrap(), b"etc/hostname");
        assert_eq!(link.mode & 0o170000, 0o120000);
        assert!(wt.lookup(b"/pipe").is_none(), "special files skipped in v1");
        assert!(wt.lookup(b"/.agentvfs-store").is_none(), "reserved root name skipped");
        // fold_into_base ran: a remove of an ingested path leaves a whiteout
        wt.remove(b"/etc/hostname");
        let mut deleted = false;
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/etc/hostname" { deleted = e.kind == EntryKind::Deleted; }
        });
        assert!(deleted);
    }

    #[test]
    fn hardlinks_not_detected_in_v1() {
        let (d, s) = tmp();
        let src = d.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a"), b"same content").unwrap();
        std::fs::hard_link(src.join("a"), src.join("b")).unwrap();
        let wt = WorkingTree::new();
        ingest_v1(&src, &s, &wt).unwrap();
        // both present as independent Blob entries (same content hash via CAS,
        // but no link identity — that is the v2 gap, by design here)
        assert_eq!(wt.lookup(b"/a").unwrap().kind, EntryKind::Blob);
        assert_eq!(wt.lookup(b"/b").unwrap().kind, EntryKind::Blob);
        assert_eq!(wt.lookup(b"/a").unwrap().hash, wt.lookup(b"/b").unwrap().hash);
    }
}

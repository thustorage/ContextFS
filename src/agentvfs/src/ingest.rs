//! Directory ingestion with v1 semantics — a behavioral replica of
//! cas::Bootstrap's walk (src/cas/bootstrap.cpp), minus threading.
//! v2 ingestion (hardlinks, xattrs, devices) is `ingest_v2`.

use std::collections::{HashMap, VecDeque};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::attrs::{write_attrs_block, AttrsBlock};
use crate::error::{CasError, Result};
use crate::hash::{Hash, ZERO_HASH};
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

/// `ingest_v2` is the v2 analog of `ingest_v1`: the same BFS walk over
/// `source_root`, but it captures everything v1 could not — hardlink groups,
/// extended attributes, device/fifo/socket nodes, and uid/gid ownership. It is
/// the Rust reference for v2 ingestion (the C++ has no v2 write path).
///
/// Behavior per directory walk (BFS as in v1; `/` never inserted; reserved root
/// names still skipped; ends in `fold_into_base()`):
///
/// - **Regular files**: whole-read → `write_blob`; entry `{Blob, hash, mode,
///   uid, gid, attrs}`. `mode` keeps the FULL lstat type+perm bits
///   (`st_mode & 0o177777`). uid/gid from lstat. xattrs, if any, go into the
///   entry's attrs block.
/// - **Hardlinks**: during the walk, track `seen: HashMap<(dev,ino), Vec<u8>
///   first_path>`. When a file's `(dev, ino)` repeats, the content is NOT
///   re-read — the first path's entry (hash/mode/uid/gid) is cloned for the new
///   path. AFTER the walk, for every `(dev,ino)` group with >1 member AND
///   `st_nlink > 1`: `derive_link_group_id(content_hash, member_paths)` is
///   merged into each member's attrs block (preserving its xattrs/device),
///   `write_attrs_block` is called, and each member is upserted with the new
///   attrs hash.
/// - **Symlinks**: target → blob, plus uid/gid.
/// - **Directories**: `{Tree, ZERO_HASH, mode, uid, gid, attrs-from-xattrs}`.
/// - **Device nodes** (`S_IFCHR`/`S_IFBLK`): kind `Device`, hash `ZERO_HASH`,
///   mode from lstat, attrs block with `device: (major, minor)` from `st_rdev`.
/// - **FIFOs / sockets**: kinds `Fifo`/`Socket`, hash `ZERO_HASH`, no attrs
///   unless xattrs present.
///
/// Nothing is silently skipped in v2 (contrast v1, which skips specials).
pub fn ingest_v2(source_root: &Path, store: &ObjectStore, wt: &WorkingTree) -> Result<()> {
    wt.begin_source_walk();

    // first_path[(dev,ino)] = the vpath at which this inode was first seen. A
    // repeat visitor is a hardlink: clone the first entry's identity (no re-read).
    let mut first_path: HashMap<(u64, u64), Vec<u8>> = HashMap::new();
    // group[(dev,ino)] = every member vpath seen for that inode (in walk order).
    // Populated for ALL files; only groups with >1 member AND st_nlink>1 are
    // finalized into a link group after the walk.
    let mut group: HashMap<(u64, u64), Vec<Vec<u8>>> = HashMap::new();

    let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
    queue.push_back(b"/".to_vec());
    while let Some(vpath) = queue.pop_front() {
        let abspath = build_abspath(source_root, &vpath);
        let read = match std::fs::read_dir(&abspath) {
            Ok(r) => r,
            Err(e) => return Err(CasError::Io(e)),
        };
        for entry in read {
            let entry = entry?;
            let name = entry.file_name();
            let name_b = name.as_bytes();
            // Reserved names skipped AT THE ROOT ONLY (v1 parity).
            if vpath == b"/" && is_reserved_root_name(name_b) {
                continue;
            }
            let child_v = build_child_vpath(&vpath, name_b);
            // symlink_metadata (never follows links); fetched once, used by all
            // branches. mode keeps the FULL lstat bits in v2 (type+perm).
            let st = std::fs::symlink_metadata(entry.path())?;
            let mode = st.mode() & 0o177777;
            let uid = st.uid();
            let gid = st.gid();
            let type_bits = st.mode() & 0o170000;

            let entry_for = |kind: EntryKind, hash: Hash, attrs: Option<Hash>| -> Entry {
                Entry { kind, hash, mode, uid, gid, attrs }
            };

            match type_bits {
                0o100000 => {
                    // regular file: hardlink dedup on (dev,ino).
                    let key = (st.dev(), st.ino());
                    let (hash, attrs) = if let Some(first) = first_path.get(&key) {
                        // Repeat inode (hardlink): clone the first path's entry.
                        // Re-reading content would be wasteful AND would make
                        // determinism depend on read order.
                        let first_e = wt.lookup(first).ok_or_else(|| {
                            CasError::Corrupt(format!(
                                "ingest_v2: hardlink source {} vanished mid-walk",
                                String::from_utf8_lossy(first)
                            ))
                        })?;
                        (first_e.hash, first_e.attrs)
                    } else {
                        // First sighting: whole-read into a blob (v1 parity for
                        // the content path; v2 just keeps more metadata).
                        let data = std::fs::read(entry.path())?;
                        let h = store.write_blob(&data)?;
                        let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v))?;
                        (h, attrs)
                    };
                    first_path.entry(key).or_insert_with(|| child_v.clone());
                    wt.insert_source(&child_v, entry_for(EntryKind::Blob, hash, attrs));
                    group.entry(key).or_default().push(child_v);
                }
                0o040000 => {
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v))?;
                    wt.insert_source(&child_v, entry_for(EntryKind::Tree, ZERO_HASH, attrs));
                    queue.push_back(child_v);
                }
                0o120000 => {
                    // symlink: target stored as a blob (v1 parity), plus uid/gid.
                    let target = std::fs::read_link(entry.path())?;
                    let h = store.write_blob(target.as_os_str().as_bytes())?;
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v))?;
                    wt.insert_source(&child_v, entry_for(EntryKind::Symlink, h, attrs));
                }
                0o020000 | 0o060000 => {
                    // char/block device node: Device kind, ZERO_HASH, attrs carry
                    // (major, minor) from st_rdev. mode keeps S_IFCHR/S_IFBLK.
                    let major = dev_major(st.rdev());
                    let minor = dev_minor(st.rdev());
                    let mut xb = build_attrs_block_only(&abspath_of_child(source_root, &child_v))?;
                    xb.device = Some((major, minor));
                    let attrs = Some(write_attrs_block(store, &xb)?);
                    wt.insert_source(&child_v, entry_for(EntryKind::Device, ZERO_HASH, attrs));
                }
                0o010000 => {
                    // FIFO: kind Fifo, ZERO_HASH, no device record (xattrs only).
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v))?;
                    wt.insert_source(&child_v, entry_for(EntryKind::Fifo, ZERO_HASH, attrs));
                }
                0o140000 => {
                    // socket: kind Socket, ZERO_HASH, no device record.
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v))?;
                    wt.insert_source(&child_v, entry_for(EntryKind::Socket, ZERO_HASH, attrs));
                }
                _ => {
                    // Unknown type (shouldn't happen on Linux). v2 does NOT
                    // silently skip — surface it so the caller knows the source
                    // carries an entry v2 cannot represent.
                    return Err(CasError::InvalidInput(format!(
                        "ingest_v2: unsupported file type 0o{:07o} at {}",
                        type_bits,
                        String::from_utf8_lossy(&child_v)
                    )));
                }
            }
        }
    }

    // ---- hardlink grouping pass ----
    // For every (dev,ino) group with >1 member AND st_nlink>1: derive the group
    // id from (content_hash, sorted member paths), then MERGE link_group into
    // each member's existing attrs block (preserving xattrs/device), write a new
    // attrs block, and upsert each member with the new attrs hash. A member's
    // content hash is shared across the group (hardlinks share data), so we read
    // it from any one member.
    for ((_dev, _ino), members) in group.iter() {
        if members.len() < 2 {
            continue;
        }
        // st_nlink > 1 guard: excludes the pathological shared-inode/nlink==1
        // case (see task brief "Ambiguity I resolved for you").
        let first_meta = std::fs::symlink_metadata(abspath_of_child(source_root, &members[0]))?;
        if first_meta.nlink() < 2 {
            continue;
        }
        // Derive the deterministic group id. derive_link_group_id sorts the
        // paths itself; pass them in any order.
        let content_hash = wt.lookup(&members[0]).ok_or_else(|| {
            CasError::Corrupt(format!(
                "ingest_v2: group member {} vanished before finalize",
                String::from_utf8_lossy(&members[0])
            ))
        })?.hash;
        let gid = crate::attrs::derive_link_group_id(&content_hash, members);

        for mpath in members {
            let cur = wt.lookup(mpath).ok_or_else(|| {
                CasError::Corrupt(format!(
                    "ingest_v2: group member {} vanished during finalize",
                    String::from_utf8_lossy(mpath)
                ))
            })?;
            // MERGE link_group into the member's EXISTING attrs (preserving
            // xattrs/device), not replace. A member with no attrs gets a fresh
            // block carrying just the link_group.
            let mut block = match cur.attrs {
                Some(h) => crate::attrs::read_attrs_block(store, &h)?,
                None => AttrsBlock { xattrs: vec![], device: None, link_group: None },
            };
            block.link_group = Some(gid);
            let new_attrs = write_attrs_block(store, &block)?;
            wt.upsert(
                mpath,
                Entry { attrs: Some(new_attrs), ..cur },
            );
        }
    }

    wt.fold_into_base();
    Ok(())
}

/// source_abs (bootstrap.cpp:18-20): root + vpath. `/` maps to source_root
/// itself; any other vpath is `source_root || vpath`.
fn build_abspath(source_root: &Path, vpath: &[u8]) -> std::path::PathBuf {
    if vpath == b"/" {
        source_root.to_path_buf()
    } else {
        let mut p = source_root.as_os_str().as_bytes().to_vec();
        p.extend_from_slice(vpath);
        std::path::PathBuf::from(std::ffi::OsString::from_vec(p))
    }
}

/// child abspath for a child vpath (vpath is always non-root here).
fn abspath_of_child(source_root: &Path, child_v: &[u8]) -> std::path::PathBuf {
    build_abspath(source_root, child_v)
}

/// child_v = (vpath == "/") ? "/" + name : vpath + "/" + name. The separator is
/// mandatory for non-root vpaths (bootstrap.cpp:242-243) — shared with v1.
fn build_child_vpath(vpath: &[u8], name_b: &[u8]) -> Vec<u8> {
    let mut child_v = if vpath == b"/" {
        b"/".to_vec()
    } else {
        let mut v = vpath.to_vec();
        v.push(b'/');
        v
    };
    child_v.extend_from_slice(name_b);
    child_v
}

/// Reads xattrs of `path` (raw libc `llistxattr` + `lgetxattr`, NOT following
/// symlinks) into an `AttrsBlock` carrying ONLY the xattrs (no device, no
/// link_group). Returns `None` when the path has no xattrs (so no empty block is
/// written for xattr-less entries — directories and FIFOs stay attrs-free unless
/// they actually carry xattrs).
fn build_attrs(store: &ObjectStore, path: &Path) -> Result<Option<Hash>> {
    let block = build_attrs_block_only(path)?;
    if block.xattrs.is_empty() {
        return Ok(None);
    }
    Ok(Some(write_attrs_block(store, &block)?))
}

/// `build_attrs` without the write: collect the xattr records only.
fn build_attrs_block_only(path: &Path) -> Result<AttrsBlock> {
    Ok(AttrsBlock { xattrs: read_xattrs(path)?, device: None, link_group: None })
}

/// Reads xattrs of `path` via raw libc syscalls (`llistxattr` to list names,
/// `lgetxattr` to read each value). Does NOT follow symlinks (the `l`-prefix
/// variants). Returns `(name, value)` pairs in arbitrary order — the attrs
/// encoder sorts by name before hashing, so order does not affect determinism.
///
/// Library code uses `libc` directly (already a dependency); the `xattr` crate
/// is dev-dependency only and is reserved for tests.
fn read_xattrs(path: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    // Path keys are arbitrary bytes (deviation 3); CString requires no interior
    // NUL. A real Linux path cannot contain NUL, so this is a hard error.
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| CasError::InvalidInput(format!("ingest_v2: path with NUL byte: {e}")))?;

    // Probe pass: llistxattr with size 0 returns the required buffer length
    // (or 0 for "no xattrs"; -1 on error).
    let size = unsafe { libc::llistxattr(cpath.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        return Err(io_from_errno("llistxattr probe"));
    }
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut list_buf = vec![0u8; size as usize];
    // Single read pass at the probed size. There is no ERANGE retry loop:
    // the snapshot model assumes a quiescent tree, so a concurrent xattr
    // mutation between probe and read is a caller error (and `got` may then
    // be short or overlong, truncated to `got` below).
    let got = unsafe { libc::llistxattr(cpath.as_ptr(), list_buf.as_mut_ptr() as *mut _, list_buf.len()) };
    if got < 0 {
        return Err(io_from_errno("llistxattr read"));
    }
    list_buf.truncate(got as usize);

    // Names are NUL-separated in the buffer. Split on NUL, drop the trailing
    // empty slice the final NUL leaves.
    let mut out = Vec::new();
    for name in list_buf.split(|&b| b == 0) {
        if name.is_empty() {
            continue;
        }
        let cname = std::ffi::CString::new(name)
            .map_err(|e| CasError::InvalidInput(format!("ingest_v2: xattr name with NUL byte: {e}")))?;
        let vsize = unsafe {
            libc::lgetxattr(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0)
        };
        if vsize < 0 {
            return Err(io_from_errno("lgetxattr probe"));
        }
        let mut vbuf = vec![0u8; vsize as usize];
        let vgot = unsafe {
            libc::lgetxattr(cpath.as_ptr(), cname.as_ptr(), vbuf.as_mut_ptr() as *mut _, vbuf.len())
        };
        if vgot < 0 {
            return Err(io_from_errno("lgetxattr read"));
        }
        vbuf.truncate(vgot as usize);
        out.push((name.to_vec(), vbuf));
    }
    Ok(out)
}

/// Turn a failed libc syscall (`errno` set) into a `CasError::Io` carrying the
/// OS error string. `what` names the call for the message.
fn io_from_errno(what: &str) -> CasError {
    let e = std::io::Error::last_os_error();
    CasError::Io(std::io::Error::new(
        e.kind(),
        format!("ingest_v2: {what} failed: {e}"),
    ))
}

/// Linux `major(dev)` — the canonical `gnu_dev_major` formula (matches glibc
/// across the full realistic device-number range; verified against
/// `<sys/sysmacros.h>`). `libc::major` is not exposed on Linux, so this ports
/// the kernel `<uapi/linux/kdev_t.h>` extended layout.
fn dev_major(rdev: u64) -> u32 {
    ((rdev >> 8) & 0xfff) as u32 | ((rdev >> 32) as u32 & 0xfffff000)
}

/// Linux `minor(dev)` — the canonical `gnu_dev_minor` formula.
fn dev_minor(rdev: u64) -> u32 {
    (rdev as u32 & 0xff) | ((rdev >> 12) as u32 & 0xfff00)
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

    #[test]
    fn v2_ingest_preserves_hardlinks_xattrs_devices_ownership() {
        let (d, s) = tmp();
        let src = d.path().join("rootfs");
        std::fs::create_dir_all(src.join("usr/bin")).unwrap();
        std::fs::write(src.join("usr/bin/git"), b"#!/bin/sh\n").unwrap();
        std::fs::hard_link(src.join("usr/bin/git"), src.join("usr/bin/git-receive-pack")).unwrap();
        std::fs::hard_link(src.join("usr/bin/git"), src.join("usr/bin/git-upload-pack")).unwrap();
        xattr::set(src.join("usr/bin/git"), "user.test", b"v").unwrap();
        std::fs::write(src.join("solo"), b"alone").unwrap();
        let c = std::ffi::CString::new(src.join("pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);

        let wt = WorkingTree::new();
        ingest_v2(&src, &s, &wt).unwrap();

        // hardlinks: one group, three members, same content
        let git = wt.lookup(b"/usr/bin/git").unwrap();
        let grp = wt.lookup(b"/usr/bin/git-receive-pack").unwrap();
        let gup = wt.lookup(b"/usr/bin/git-upload-pack").unwrap();
        assert_eq!(git.hash, grp.hash);
        assert_eq!(git.attrs, grp.attrs);
        let gid = crate::attrs::read_link_group(&s, &git).unwrap().expect("group id");
        assert_eq!(crate::attrs::read_link_group(&s, &grp).unwrap(), Some(gid));
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/usr/bin/git").unwrap(), 3);
        // group id is the derived one (deterministic across ingests)
        let expect = crate::attrs::derive_link_group_id(&git.hash, &[
            b"/usr/bin/git".to_vec(),
            b"/usr/bin/git-receive-pack".to_vec(),
            b"/usr/bin/git-upload-pack".to_vec(),
        ]);
        assert_eq!(gid, expect);
        // xattr survived into the same attrs block
        let ab = crate::attrs::read_attrs_block(&s, &git.attrs.unwrap()).unwrap();
        assert!(ab.xattrs.iter().any(|(n, v)| n == b"user.test" && v == b"v"));
        // solo file has no group
        assert!(crate::attrs::read_link_group(&s, &wt.lookup(b"/solo").unwrap()).unwrap().is_none());
        // fifo kept with its kind
        assert_eq!(wt.lookup(b"/pipe").unwrap().kind, EntryKind::Fifo);
        // ownership recorded
        let st = std::fs::symlink_metadata(src.join("usr/bin/git")).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!((git.uid, git.gid), (st.uid(), st.gid()));
    }

    #[test]
    fn v2_ingest_is_deterministic_across_runs() {
        let (d, s) = tmp();
        let src = d.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f"), b"x").unwrap();
        std::fs::hard_link(src.join("f"), src.join("g")).unwrap();
        let root_of = |wt: &WorkingTree| {
            let mut w = Vec::new();
            crate::tree_serialize::serialize_working_tree_v2(wt, &s, &mut w, None).unwrap()
        };
        let wt1 = WorkingTree::new(); ingest_v2(&src, &s, &wt1).unwrap();
        let wt2 = WorkingTree::new(); ingest_v2(&src, &s, &wt2).unwrap();
        assert_eq!(root_of(&wt1), root_of(&wt2));
    }
}

//! Directory ingestion with v1 semantics — a behavioral replica of
//! cas::Bootstrap's walk (src/cas/bootstrap.cpp), minus threading.
//! v2 ingestion (hardlinks, xattrs, devices) is `ingest_v2`.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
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

/// Bootstrap snapshots `file_size()` before opening/reading a regular file and
/// consumes exactly that many bytes (bootstrap.cpp:105-133). This matters for
/// pseudo-files such as procfs entries: they may report size zero while still
/// yielding bytes when read to EOF. `std::fs::read` would ingest those bytes and
/// diverge from the C++ v1 oracle, so v1 uses this exact-size helper instead.
fn read_file_v1(path: &Path) -> Result<Vec<u8>> {
    let size = std::fs::metadata(path)?.len();
    if size > usize::MAX as u64 || size > i64::MAX as u64 {
        return Err(CasError::InvalidInput("file is too large to ingest".into()));
    }
    let expected = size as usize;
    let mut file = std::fs::File::open(path)?;
    let mut data = Vec::new();
    data.try_reserve_exact(expected)
        .map_err(|_| CasError::InvalidInput("file is too large to ingest".into()))?;
    data.resize(expected, 0);
    if expected != 0 {
        file.read_exact(&mut data)?;
    }
    Ok(data)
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
            if let Some(existing) = wt.lookup_raw(&child_v) {
                // Already ingested (matches bootstrap's existing-entry branch,
                // bootstrap.cpp:255-259). Descend only when BOTH the existing
                // working-tree entry and the live source entry are directories;
                // a Blob or Deleted whiteout at this path must hide the source
                // directory and all of its descendants.
                if existing.kind == EntryKind::Tree && type_bits == 0o040000 {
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
                    // regular file: snapshot file_size, then read exactly that
                    // many bytes (bootstrap.cpp:105-141).
                    let data = read_file_v1(&entry.path())?;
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
/// - **Hardlinks**: track every non-directory inode by `(dev,ino)`. When the key
///   repeats, the first path's complete entry (kind/hash/mode/uid/gid/attrs) is
///   cloned and content/metadata is not re-read. Phase 14: every entry's attrs
///   block carries a minted inode id (deterministic: content hash + creation
///   path), so the cloned members share the canonical path's id from the
///   start. AFTER the walk, every group with >1 member and the first lstat's
///   `st_nlink > 1` has the `agentvfs.shared` marker merged into the canonical
///   attrs block and re-published for all members — that's all the runtime
///   group scans discriminate on. No member pathname is re-statted during
///   finalization.
/// - **Symlinks**: target → blob, plus uid/gid.
/// - **Directories**: `{Tree, ZERO_HASH, mode, uid, gid, attrs-from-xattrs}`.
/// - **Device nodes** (`S_IFCHR`/`S_IFBLK`): kind `Device`, hash `ZERO_HASH`,
///   mode from lstat, attrs block with `device: (major, minor)` from `st_rdev`.
/// - **FIFOs / sockets**: kinds `Fifo`/`Socket`, hash `ZERO_HASH`, no attrs
///   unless xattrs present.
///
/// Nothing is silently skipped in v2 (contrast v1, which skips specials).
struct IngestedInode {
    /// Canonical entry captured from the first path. Every later hardlink must
    /// clone this entry wholesale so one inode cannot acquire per-path mode,
    /// ownership, content, or attrs under a concurrent metadata change.
    entry: Entry,
    /// `st_nlink` from the same first lstat snapshot. Finalization must not
    /// re-stat a pathname that may have been renamed or replaced meanwhile.
    nlink: u64,
    members: Vec<Vec<u8>>,
}

fn clone_seen_inode(
    inodes: &mut HashMap<(u64, u64), IngestedInode>,
    key: (u64, u64),
    path: &[u8],
) -> Option<Entry> {
    let inode = inodes.get_mut(&key)?;
    inode.members.push(path.to_vec());
    Some(inode.entry)
}

fn finalize_hardlink_groups(
    store: &ObjectStore,
    wt: &WorkingTree,
    inodes: &HashMap<(u64, u64), IngestedInode>,
) -> Result<()> {
    for inode in inodes.values() {
        if inode.members.len() < 2 || inode.nlink < 2 {
            continue;
        }

        // Phase 14: the canonical entry already carries the group's inode id
        // (minted at ingest from content + first path, cloned to every
        // member). Finalization adds only the `agentvfs.shared` marker so the
        // runtime group scans can discriminate members from plain files.
        let mut block = match inode.entry.attrs {
            Some(h) => crate::attrs::read_attrs_block(store, &h)?,
            None => AttrsBlock {
                xattrs: vec![],
                device: None,
                inode_id: None,
            },
        };
        if block.inode_id.is_none() {
            block.inode_id =
                Some(crate::attrs::derive_inode_id(&inode.entry.hash, &inode.members[0]));
        }
        if !block
            .xattrs
            .iter()
            .any(|(n, _)| n.as_slice() == crate::attrs::XATTR_SHARED)
        {
            block.xattrs.push((crate::attrs::XATTR_SHARED.to_vec(), vec![]));
        }
        let new_attrs = write_attrs_block(store, &block)?;
        let linked_entry = Entry {
            attrs: Some(new_attrs),
            ..inode.entry
        };
        for path in &inode.members {
            wt.upsert(path, linked_entry);
        }
    }
    Ok(())
}

pub fn ingest_v2(source_root: &Path, store: &ObjectStore, wt: &WorkingTree) -> Result<()> {
    wt.begin_source_walk();

    // Every non-directory inode is tracked by (dev,ino), including symlinks and
    // special files. A repeat visitor clones the first entry wholesale and does
    // not re-read content, xattrs, device numbers, or per-inode metadata.
    let mut inodes: HashMap<(u64, u64), IngestedInode> = HashMap::new();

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
                Entry {
                    kind,
                    hash,
                    mode,
                    uid,
                    gid,
                    attrs,
                }
            };

            if type_bits == 0o040000 {
                let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v), &ZERO_HASH, &child_v, &EntryKind::Tree, type_bits)?;
                wt.insert_source(&child_v, entry_for(EntryKind::Tree, ZERO_HASH, attrs));
                queue.push_back(child_v);
                continue;
            }

            let key = (st.dev(), st.ino());
            if let Some(first_entry) = clone_seen_inode(&mut inodes, key, &child_v) {
                wt.insert_source(&child_v, first_entry);
                continue;
            }

            let first_entry = match type_bits {
                0o100000 => {
                    // First regular-file sighting: whole-read into a blob. Later
                    // paths to this inode clone the complete entry above.
                    let data = std::fs::read(entry.path())?;
                    let h = store.write_blob(&data)?;
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v), &h, &child_v, &EntryKind::Blob, type_bits)?;
                    entry_for(EntryKind::Blob, h, attrs)
                }
                0o120000 => {
                    // Symlink target is inode content too: read it once and clone
                    // it for hardlinked symlink paths.
                    let target = std::fs::read_link(entry.path())?;
                    let h = store.write_blob(target.as_os_str().as_bytes())?;
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v), &h, &child_v, &EntryKind::Symlink, type_bits)?;
                    entry_for(EntryKind::Symlink, h, attrs)
                }
                0o020000 | 0o060000 => {
                    // char/block device node: Device kind, ZERO_HASH, attrs carry
                    // (major, minor) from st_rdev. mode keeps S_IFCHR/S_IFBLK.
                    let major = dev_major(st.rdev());
                    let minor = dev_minor(st.rdev());
                    let mut xb = build_attrs_block_only(&abspath_of_child(source_root, &child_v))?;
                    xb.device = Some((major, minor));
                    xb.inode_id = Some(crate::attrs::derive_special_inode_id(type_bits, &child_v));
                    let attrs = Some(write_attrs_block(store, &xb)?);
                    entry_for(EntryKind::Device, ZERO_HASH, attrs)
                }
                0o010000 => {
                    // FIFO: kind Fifo, ZERO_HASH, no device record (xattrs only).
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v), &ZERO_HASH, &child_v, &EntryKind::Fifo, type_bits)?;
                    entry_for(EntryKind::Fifo, ZERO_HASH, attrs)
                }
                0o140000 => {
                    // socket: kind Socket, ZERO_HASH, no device record.
                    let attrs = build_attrs(store, &abspath_of_child(source_root, &child_v), &ZERO_HASH, &child_v, &EntryKind::Socket, type_bits)?;
                    entry_for(EntryKind::Socket, ZERO_HASH, attrs)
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
            };
            wt.insert_source(&child_v, first_entry);
            inodes.insert(
                key,
                IngestedInode {
                    entry: first_entry,
                    nlink: st.nlink(),
                    members: vec![child_v],
                },
            );
        }
    }

    finalize_hardlink_groups(store, wt, &inodes)?;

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
/// symlinks) into an `AttrsBlock` and mints the entry's Phase 14 inode id
/// (frozen derivation inputs: kind tag + content hash + creation path —
/// deterministic across identical ingests, invariant under later renames;
/// the kind tag keeps ZERO_HASH kinds — dirs and special files — from
/// aliasing one identity key at a shared path). Every ingested entry
/// carries a block, so this always returns `Some`.
fn build_attrs(
    store: &ObjectStore,
    path: &Path,
    content_hash: &Hash,
    vpath: &[u8],
    kind: &EntryKind,
    type_bits: u32,
) -> Result<Option<Hash>> {
    let mut block = build_attrs_block_only(path)?;
    block.inode_id = Some(match kind {
        EntryKind::Tree => crate::attrs::derive_dir_inode_id(vpath),
        EntryKind::Device | EntryKind::Fifo | EntryKind::Socket => {
            crate::attrs::derive_special_inode_id(type_bits, vpath)
        }
        _ => crate::attrs::derive_inode_id(content_hash, vpath),
    });
    Ok(Some(write_attrs_block(store, &block)?))
}

/// `build_attrs` without the write: collect the xattr records only.
fn build_attrs_block_only(path: &Path) -> Result<AttrsBlock> {
    Ok(AttrsBlock {
        xattrs: read_xattrs(path)?,
        device: None,
        inode_id: None,
    })
}

/// Reads xattrs of `path` via raw libc syscalls (`llistxattr` to list names,
/// `lgetxattr` to read each value). Does NOT follow symlinks (the `l`-prefix
/// variants). Returns `(name, value)` pairs in arbitrary order — the attrs
/// encoder sorts by name before hashing, so order does not affect determinism.
///
/// Library code uses `libc` directly (already a dependency); the `xattr` crate
/// is dev-dependency only and is reserved for tests.
const XATTR_RETRY_LIMIT: usize = 8;

fn is_erange(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ERANGE)
}

/// Run a size-probe + buffer-read xattr syscall pair. If metadata grows between
/// the two calls, Linux reports ERANGE; retry the complete pair so the next
/// probe sees the new size. The bound prevents a continuously mutating inode
/// from spinning ingestion forever.
fn read_sized_xattr(
    probe_what: &str,
    read_what: &str,
    mut probe: impl FnMut() -> std::io::Result<usize>,
    mut read: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
) -> Result<Vec<u8>> {
    for _ in 0..XATTR_RETRY_LIMIT {
        let size = match probe() {
            Ok(size) => size,
            Err(error) if is_erange(&error) => continue,
            Err(error) => return Err(io_with_error(probe_what, error)),
        };
        if size == 0 {
            return Ok(Vec::new());
        }

        let mut buffer = vec![0u8; size];
        match read(&mut buffer) {
            Ok(got) if got <= buffer.len() => {
                buffer.truncate(got);
                return Ok(buffer);
            }
            Ok(got) => {
                return Err(CasError::Corrupt(format!(
                    "ingest_v2: {read_what} returned {got} bytes for a {}-byte buffer",
                    buffer.len()
                )))
            }
            Err(error) if is_erange(&error) => continue,
            Err(error) => return Err(io_with_error(read_what, error)),
        }
    }

    Err(CasError::Io(std::io::Error::other(format!(
        "ingest_v2: {read_what} retry limit exhausted"
    ))))
}

fn syscall_size(result: isize) -> std::io::Result<usize> {
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

fn read_xattrs(path: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    // Path keys are arbitrary bytes (deviation 3); CString requires no interior
    // NUL. A real Linux path cannot contain NUL, so this is a hard error.
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| CasError::InvalidInput(format!("ingest_v2: path with NUL byte: {e}")))?;

    let list_buf = read_sized_xattr(
        "llistxattr probe",
        "llistxattr read",
        || syscall_size(unsafe { libc::llistxattr(cpath.as_ptr(), std::ptr::null_mut(), 0) }),
        |buffer| {
            syscall_size(unsafe {
                libc::llistxattr(cpath.as_ptr(), buffer.as_mut_ptr() as *mut _, buffer.len())
            })
        },
    )?;

    // Names are NUL-separated in the buffer. Split on NUL, drop the trailing
    // empty slice the final NUL leaves.
    let mut out = Vec::new();
    for name in list_buf.split(|&b| b == 0) {
        if name.is_empty() {
            continue;
        }
        let cname = std::ffi::CString::new(name).map_err(|e| {
            CasError::InvalidInput(format!("ingest_v2: xattr name with NUL byte: {e}"))
        })?;
        let vbuf = read_sized_xattr(
            "lgetxattr probe",
            "lgetxattr read",
            || {
                syscall_size(unsafe {
                    libc::lgetxattr(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0)
                })
            },
            |buffer| {
                syscall_size(unsafe {
                    libc::lgetxattr(
                        cpath.as_ptr(),
                        cname.as_ptr(),
                        buffer.as_mut_ptr() as *mut _,
                        buffer.len(),
                    )
                })
            },
        )?;
        out.push((name.to_vec(), vbuf));
    }
    Ok(out)
}

/// Turn a captured libc error into a `CasError::Io`. Capturing immediately at
/// the syscall boundary is important because formatting or retry bookkeeping
/// may otherwise overwrite errno before it reaches the caller.
fn io_with_error(what: &str, e: std::io::Error) -> CasError {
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
    use crate::working_tree::{Entry, EntryKind, WorkingTree};
    use std::cell::Cell;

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
        assert!(
            wt.lookup(b"/.agentvfs-store").is_none(),
            "reserved root name skipped"
        );
        // fold_into_base ran: a remove of an ingested path leaves a whiteout
        wt.remove(b"/etc/hostname");
        let mut deleted = false;
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/etc/hostname" {
                deleted = e.kind == EntryKind::Deleted;
            }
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
        assert_eq!(
            wt.lookup(b"/a").unwrap().hash,
            wt.lookup(b"/b").unwrap().hash
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn v1_reads_exactly_the_snapshotted_file_size() {
        // procfs regular files report st_size=0 but yield bytes when read to
        // EOF. Bootstrap snapshots size zero and therefore stores an empty blob.
        let path = Path::new("/proc/self/cmdline");
        assert_eq!(std::fs::metadata(path).unwrap().len(), 0);
        assert!(!std::fs::read(path).unwrap().is_empty());
        assert!(read_file_v1(path).unwrap().is_empty());
    }

    #[test]
    fn v1_does_not_descend_through_existing_non_tree_entries() {
        let (d, s) = tmp();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("blob")).unwrap();
        std::fs::create_dir_all(src.join("deleted")).unwrap();
        std::fs::write(src.join("blob/x"), b"hidden by blob").unwrap();
        std::fs::write(src.join("deleted/x"), b"hidden by whiteout").unwrap();

        let wt = WorkingTree::new();
        let old_blob = s.write_blob(b"existing").unwrap();
        wt.insert_source(
            b"/blob",
            Entry {
                kind: EntryKind::Blob,
                hash: old_blob,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        wt.remove(b"/deleted");
        ingest_v1(&src, &s, &wt).unwrap();

        assert_eq!(wt.lookup(b"/blob").unwrap().hash, old_blob);
        assert!(wt.lookup(b"/blob/x").is_none());
        assert_eq!(wt.lookup_raw(b"/deleted").unwrap().kind, EntryKind::Deleted);
        assert!(wt.lookup(b"/deleted").is_none());
        assert!(
            wt.lookup(b"/deleted/x").is_none(),
            "Bootstrap does not traverse descendants hidden by non-Tree entries"
        );
    }

    #[test]
    fn v2_ingest_preserves_hardlinks_xattrs_devices_ownership() {
        let (d, s) = tmp();
        let src = d.path().join("rootfs");
        std::fs::create_dir_all(src.join("usr/bin")).unwrap();
        std::fs::write(src.join("usr/bin/git"), b"#!/bin/sh\n").unwrap();
        std::fs::hard_link(
            src.join("usr/bin/git"),
            src.join("usr/bin/git-receive-pack"),
        )
        .unwrap();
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
        assert_eq!(git, gup);
        let gid = crate::attrs::read_inode_id(&s, &git)
            .unwrap()
            .expect("group id");
        assert_eq!(crate::attrs::read_inode_id(&s, &grp).unwrap(), Some(gid));
        assert_eq!(
            crate::working_tree::link_count(&wt, &s, b"/usr/bin/git").unwrap(),
            3
        );
        // Phase 14: the group id is the canonical (first-walked) member's
        // minted inode id — one of the member paths' derivations
        let members: &[&[u8]] = &[b"/usr/bin/git", b"/usr/bin/git-receive-pack", b"/usr/bin/git-upload-pack"];
        assert!(
            members
                .iter()
                .any(|m| crate::attrs::derive_inode_id(&git.hash, m) == gid),
            "group id must be a member's minted inode id"
        );
        // the block carries the shared marker (group scan discrimination)
        let ab = crate::attrs::read_attrs_block(&s, &git.attrs.unwrap()).unwrap();
        assert!(crate::attrs::attrs_shared(&ab));
        // xattr survived into the same attrs block
        assert!(ab
            .xattrs
            .iter()
            .any(|(n, v)| n == b"user.test" && v == b"v"));
        // solo file carries an id but NO shared marker (never scans)
        let solo_block = crate::attrs::read_attrs_block(
            &s,
            &wt.lookup(b"/solo").unwrap().attrs.unwrap(),
        )
        .unwrap();
        assert!(solo_block.inode_id.is_some());
        assert!(!crate::attrs::attrs_shared(&solo_block));
        assert!(
            crate::attrs::read_shared_id(&s, &wt.lookup(b"/solo").unwrap())
                .unwrap()
                .is_none()
        );
        // fifo kept with its kind
        assert_eq!(wt.lookup(b"/pipe").unwrap().kind, EntryKind::Fifo);
        // ownership recorded
        let st = std::fs::symlink_metadata(src.join("usr/bin/git")).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!((git.uid, git.gid), (st.uid(), st.gid()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn v2_preserves_hardlinked_symlinks_fifos_and_sockets() {
        let (d, s) = tmp();
        let src = d.path().join("src");
        std::fs::create_dir_all(&src).unwrap();

        std::os::unix::fs::symlink("target", src.join("syma")).unwrap();
        std::fs::hard_link(src.join("syma"), src.join("symb")).unwrap();

        let fifo = std::ffi::CString::new(src.join("fifoa").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        std::fs::hard_link(src.join("fifoa"), src.join("fifob")).unwrap();

        let listener = std::os::unix::net::UnixListener::bind(src.join("socka")).unwrap();
        drop(listener);
        std::fs::hard_link(src.join("socka"), src.join("sockb")).unwrap();

        let wt = WorkingTree::new();
        ingest_v2(&src, &s, &wt).unwrap();

        let pairs: &[(&[u8], &[u8], EntryKind)] = &[
            (b"/syma", b"/symb", EntryKind::Symlink),
            (b"/fifoa", b"/fifob", EntryKind::Fifo),
            (b"/socka", b"/sockb", EntryKind::Socket),
        ];
        for (a, b, kind) in pairs {
            let ea = wt.lookup(a).unwrap();
            let eb = wt.lookup(b).unwrap();
            assert_eq!(ea.kind, *kind);
            assert_eq!(
                ea, eb,
                "all inode metadata must be cloned from the first path"
            );
            let gid = crate::attrs::read_inode_id(&s, &ea)
                .unwrap()
                .expect("non-directory hardlink group");
            assert_eq!(crate::attrs::read_inode_id(&s, &eb).unwrap(), Some(gid));
            assert_eq!(crate::working_tree::link_count(&wt, &s, a).unwrap(), 2);
        }
        let symlink = wt.lookup(b"/syma").unwrap();
        assert_eq!(s.read_blob(&symlink.hash).unwrap(), b"target");
    }

    #[test]
    fn hardlink_finalize_uses_captured_metadata_and_preserves_device_attrs() {
        let (_d, s) = tmp();
        let device_attrs = write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![(b"user.test".to_vec(), b"v".to_vec())],
                device: Some((1, 3)),
                inode_id: None,
            },
        )
        .unwrap();
        let first = Entry {
            kind: EntryKind::Device,
            hash: ZERO_HASH,
            mode: 0o020600,
            uid: 123,
            gid: 456,
            attrs: Some(device_attrs),
        };
        let key = (7, 11);
        let mut inodes = HashMap::new();
        inodes.insert(
            key,
            IngestedInode {
                entry: first,
                nlink: 2,
                members: vec![b"/deva".to_vec()],
            },
        );
        let cloned = clone_seen_inode(&mut inodes, key, b"/devb").unwrap();
        assert_eq!(cloned, first, "duplicates clone the complete first entry");

        let wt = WorkingTree::new();
        wt.insert_source(b"/deva", first);
        wt.insert_source(b"/devb", cloned);
        // No source path exists: finalization must rely only on captured nlink
        // and metadata, never a pathname re-stat.
        finalize_hardlink_groups(&s, &wt, &inodes).unwrap();

        let a = wt.lookup(b"/deva").unwrap();
        let b = wt.lookup(b"/devb").unwrap();
        assert_eq!(a, b);
        assert_eq!((a.mode, a.uid, a.gid), (0o020600, 123, 456));
        let block = crate::attrs::read_attrs_block(&s, &a.attrs.unwrap()).unwrap();
        assert_eq!(block.device, Some((1, 3)));
        assert!(block
            .xattrs
            .iter()
            .any(|(n, v)| n == b"user.test" && v == b"v"));
        // Phase 14: an id was minted (from the canonical member) and the
        // shared marker added — that's what finalization writes now
        assert!(block.inode_id.is_some());
        assert!(crate::attrs::attrs_shared(&block));
    }

    #[test]
    fn sized_xattr_reads_retry_erange_and_stop_at_the_bound() {
        let probe_calls = Cell::new(0usize);
        let read_calls = Cell::new(0usize);
        let data = read_sized_xattr(
            "probe",
            "read",
            || {
                let call = probe_calls.get() + 1;
                probe_calls.set(call);
                Ok(if call == 1 { 1 } else { 3 })
            },
            |buffer| {
                let call = read_calls.get() + 1;
                read_calls.set(call);
                if call == 1 {
                    Err(std::io::Error::from_raw_os_error(libc::ERANGE))
                } else {
                    buffer.copy_from_slice(b"abc");
                    Ok(3)
                }
            },
        )
        .unwrap();
        assert_eq!(data, b"abc");
        assert_eq!((probe_calls.get(), read_calls.get()), (2, 2));

        let bounded_reads = Cell::new(0usize);
        let error = read_sized_xattr(
            "probe",
            "read",
            || Ok(1),
            |_buffer| {
                bounded_reads.set(bounded_reads.get() + 1);
                Err(std::io::Error::from_raw_os_error(libc::ERANGE))
            },
        )
        .unwrap_err();
        assert!(matches!(error, CasError::Io(_)));
        assert_eq!(bounded_reads.get(), XATTR_RETRY_LIMIT);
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
        let wt1 = WorkingTree::new();
        ingest_v2(&src, &s, &wt1).unwrap();
        let wt2 = WorkingTree::new();
        ingest_v2(&src, &s, &wt2).unwrap();
        assert_eq!(root_of(&wt1), root_of(&wt2));
    }
}

//! Phase 9d: Firecracker memory snapshots — split a raw Firecracker mem
//! file into the store's content-addressed page chunks, and regenerate a
//! byte-equivalent mem file from the manifest for the stock `File`-backend
//! restore (the eager baseline; the uffd-served restore is Phase 9d's serve
//! half). Spec: docs/superpowers/specs/
//! 2026-08-02-agentvfs-phase9d-fc-memory-cas-design.md
//!
//! The mem file is headerless guest RAM (`file.set_len(mem_size)`; 4 KiB
//! pages; page p at file offset p*4096 — the same cumulative-offset
//! arithmetic Firecracker's uffd handshake `GuestRegionUffdMapping.offset`
//! uses, so this manifest's page indexing is uniform across split/join and
//! the future serve). Full snapshots physically contain zeros; Diff
//! snapshots and unplugged slots are seek-holes that read as zero — either
//! way the zero check collapses them to the shared zero chunk.
//!
//! Reused from Phase 9a (memsnap.rs), unchanged: MemStore (mem.pack +
//! IndexMem envelopes on the shared meta.log), the chunk record format
//! (`b"chunk"`, le64(4096) ‖ page — so identical pages dedup across QEMU
//! and Firecracker snapshots in one store), the zero-chunk collapse, the
//! `b"mtail"` record (here carrying the vmstate bytes verbatim — it embeds
//! the fs backend's DEVICE_STATE blob, so the memory↔filesystem pairing
//! stays structural), the `b"mman"` manifest record, and the v2
//! bitmap+hashes page map (manifest version 3 = the Firecracker form:
//! empty stream prefix, zeroed section framing, one block spanning the
//! whole file).
//!
//! The incremental split (split_firecracker_incremental) is the Diff
//! counterpart: a Diff mem file holds only the pages dirtied since the
//! previous snapshot, so the split walks present extents
//! (SEEK_DATA/SEEK_HOLE) instead of every page and completes the manifest
//! by inheriting hole slots from the parent snapshot's manifest.

use std::io::Read;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memsnap::{
    corrupt, decode_manifest, encode_manifest, hash_pool, zero_chunk_body, zero_chunk_hash,
    BlockManifest, Manifest, PageSink, CHUNK_TAG, MANIFEST_VERSION_FC, MMAN_TAG, MTAIL_TAG,
    PAGE_SIZE,
};
use crate::pack_store::MemStore;

/// The single manifest block's name: the mem file is one linear page space
/// (the vmstate's region layout is carried verbatim, not parsed), so there
/// is nothing per-region to name.
pub const FC_BLOCK_NAME: &[u8] = b"fc-mem";

/// Split a Firecracker mem file: walk all `mem_size / 4096` pages, dedup
/// each through the chunk index into mem.pack (all-zero pages — physically
/// written or seek-holes — collapse to the single zero chunk), store the
/// vmstate verbatim as the manifest's tail record, and commit the manifest
/// (IndexMem envelopes on the shared meta.log). `mem_size` is the file's
/// length as stated by its metadata; a short read means the file shrank
/// under us and fails loudly. Returns the manifest hash.
pub fn split_firecracker<R: Read>(
    r: &mut R,
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
) -> Result<Hash> {
    split_firecracker_with(r, mem_size, vmstate, fs_root, store, 1)
}

/// `split_firecracker` with a selectable hashing path (Phase 11 rider):
/// `hash_threads <= 1` is the original sequential loop; `>= 2` reuses the
/// QEMU split's hash pool (memsnap::hash_pool). Slots are visited exactly
/// once each, so parse-order application is trivially preserved and the
/// manifest is byte-identical for any width.
pub fn split_firecracker_with<R: Read>(
    r: &mut R,
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
) -> Result<Hash> {
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(CasError::InvalidInput(format!(
            "mem file size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
        )));
    }
    if vmstate.is_empty() {
        return Err(CasError::InvalidInput("empty vmstate file".into()));
    }

    let zero = zero_chunk_hash();
    store.write_record(CHUNK_TAG, &zero_chunk_body())?;

    let page_count = (mem_size / PAGE_SIZE) as usize;
    let page_hashes: Vec<Hash> = if hash_threads <= 1 {
        let mut page_hashes = Vec::with_capacity(page_count);
        let mut page = [0u8; PAGE_SIZE as usize];
        for _ in 0..page_count {
            r.read_exact(&mut page).map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    corrupt("mem file shorter than its declared size")
                } else {
                    CasError::Io(e)
                }
            })?;
            if page.iter().all(|b| *b == 0) {
                page_hashes.push(zero);
            } else {
                let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                body.extend_from_slice(&page);
                page_hashes.push(store.write_record(CHUNK_TAG, &body)?);
            }
        }
        page_hashes
    } else {
        let ((), block_hashes) = hash_pool(hash_threads, store, |sink| {
            let mut blk = BlockManifest {
                name: FC_BLOCK_NAME.to_vec(),
                used_length: mem_size,
                page_hashes: Vec::new(),
            };
            sink.declare(&mut blk)?;
            // The blocks slice exists for the inline sink's in-place slot
            // writes; the pool applies slots on the writer thread instead.
            let scratch: &mut [BlockManifest] = &mut [];
            let mut page = [0u8; PAGE_SIZE as usize];
            for slot in 0..page_count {
                r.read_exact(&mut page).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        corrupt("mem file shorter than its declared size")
                    } else {
                        CasError::Io(e)
                    }
                })?;
                if page.iter().all(|b| *b == 0) {
                    sink.zero(scratch, 0, slot)?;
                } else {
                    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                    body.extend_from_slice(&page);
                    sink.page(scratch, 0, slot, body)?;
                }
            }
            Ok(())
        })?;
        if block_hashes.len() != 1 {
            return Err(corrupt("hash pool: expected exactly one firecracker block"));
        }
        block_hashes.into_iter().next().expect("len checked")
    };

    commit_split(store, mem_size, vmstate, fs_root, page_hashes)
}

/// The shared commit half of both split paths. The vmstate rides the mtail
/// slot verbatim (le64(len) ‖ bytes, the 9a framing): it embeds the
/// DEVICE_STATE blob, the memory↔filesystem pairing. `fs_root` names the
/// paired tree (ZERO_HASH when explicitly unpaired); there is no QEMU-style
/// branch head here.
fn commit_split(
    store: &mut MemStore,
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    page_hashes: Vec<Hash>,
) -> Result<Hash> {
    let mut tbody = (vmstate.len() as u64).to_le_bytes().to_vec();
    tbody.extend_from_slice(vmstate);
    let tail_hash = store.write_record(MTAIL_TAG, &tbody)?;

    let manifest = Manifest {
        version: MANIFEST_VERSION_FC,
        prefix: Vec::new(),
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        blocks: vec![BlockManifest {
            name: FC_BLOCK_NAME.to_vec(),
            used_length: mem_size,
            page_hashes,
        }],
        tail_hash,
        branch: String::new(),
        fs_root,
    };
    let mbody = encode_manifest(&manifest)?;
    let mhash = store.write_record(MMAN_TAG, &mbody)?;
    store.commit()?;
    Ok(mhash)
}

/// lseek(SEEK_DATA/SEEK_HOLE) with the expected non-error outcomes folded
/// in: ENXIO = no further data (`None`), EINVAL = the filesystem does not
/// report sparse extents, which the incremental split cannot do without —
/// loud, never a silent full-file scan.
fn seek_extent(f: &std::fs::File, off: u64, whence: libc::c_int) -> Result<Option<u64>> {
    let r = unsafe { libc::lseek(f.as_raw_fd(), off as libc::off_t, whence) };
    if r >= 0 {
        return Ok(Some(r as u64));
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENXIO) => Ok(None),
        Some(libc::EINVAL) => Err(CasError::InvalidInput(
            "incremental split needs SEEK_DATA/SEEK_HOLE extent reporting from the mem file's filesystem"
                .into(),
        )),
        _ => Err(CasError::Io(e)),
    }
}

/// Walk the mem file's present (SEEK_DATA) extents within [0, mem_size),
/// reading every present page and handing (slot, bytes) to `visit` in file
/// order; return the present-slot set (Vec<bool> is bit-packed). Extents
/// that are not whole-page runs are rejected: Firecracker writes dirty
/// pages page-aligned and page-sized, so anything else is not a Diff mem
/// file this split can trust.
fn walk_present_pages(
    f: &std::fs::File,
    mem_size: u64,
    mut visit: impl FnMut(usize, &[u8]) -> Result<()>,
) -> Result<Vec<bool>> {
    let mut present = vec![false; (mem_size / PAGE_SIZE) as usize];
    let mut page = [0u8; PAGE_SIZE as usize];
    let mut off = 0u64;
    while off < mem_size {
        let Some(data) = seek_extent(f, off, libc::SEEK_DATA)? else {
            break; // holes to the end of the file
        };
        if data >= mem_size {
            break;
        }
        // SEEK_HOLE after a successful SEEK_DATA cannot ENXIO (the file end
        // is always a hole boundary) unless the file shrank under us.
        let hole = seek_extent(f, data, libc::SEEK_HOLE)?
            .ok_or_else(|| corrupt("mem file shrank during the extent walk"))?
            .min(mem_size);
        if data % PAGE_SIZE != 0 || hole % PAGE_SIZE != 0 {
            return Err(CasError::InvalidInput(format!(
                "mem file extent [{data}, {hole}) is not a whole-page run (not a Firecracker Diff mem file?)"
            )));
        }
        for pos in (data..hole).step_by(PAGE_SIZE as usize) {
            f.read_exact_at(&mut page, pos).map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    corrupt("mem file shorter than its declared size")
                } else {
                    CasError::Io(e)
                }
            })?;
            let slot = (pos / PAGE_SIZE) as usize;
            present[slot] = true;
            visit(slot, &page)?;
        }
        off = hole;
    }
    Ok(present)
}

/// The dirty-range-driven incremental split: the mem file is a Firecracker
/// Diff snapshot — `set_len(mem_size)` like the Full form but physically
/// holding only the pages dirtied since the previous snapshot
/// (track_dirty_pages); everything else is a seek-hole. Walk the present
/// extents and hash only those pages (`hash_threads >= 2` reuses the hash
/// pool, as in the full split); every hole slot inherits its chunk hash
/// from `parent`'s manifest. A present all-zero page maps to the shared
/// zero chunk (overriding the inherited slot); a present page whose content
/// is unchanged dedups through the chunk index, so no new chunk bytes are
/// written. The result is a COMPLETE v3 manifest — the same record a full
/// split of the merged memory contents produces. With `parent` None this
/// degenerates to a full split (holes are zero pages) with the hole reads
/// skipped.
///
/// `parent` must name a Firecracker manifest whose page space is exactly
/// this mem file's (a Diff names pages in the space of the snapshot it
/// derives from, so inheritance is a per-slot copy); anything else fails
/// loudly, as does a mem file shorter than its declared size.
pub fn split_firecracker_incremental(
    f: &std::fs::File,
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
) -> Result<Hash> {
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(CasError::InvalidInput(format!(
            "mem file size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
        )));
    }
    if vmstate.is_empty() {
        return Err(CasError::InvalidInput("empty vmstate file".into()));
    }
    if f.metadata().map_err(CasError::Io)?.len() < mem_size {
        return Err(corrupt("mem file shorter than its declared size"));
    }

    let parent_slots: Option<Vec<Hash>> = match parent {
        None => None,
        Some(ph) => {
            let pm = decode_manifest(&store.read_record(MMAN_TAG, ph)?)?;
            if pm.version != MANIFEST_VERSION_FC {
                return Err(CasError::InvalidInput(
                    "parent manifest is not a firecracker snapshot".into(),
                ));
            }
            let parent_pages: u64 = pm.blocks.iter().map(|b| b.used_length / PAGE_SIZE).sum();
            if pm.blocks.len() != 1 || parent_pages != mem_size / PAGE_SIZE {
                return Err(CasError::InvalidInput(format!(
                    "parent manifest page space ({parent_pages} pages) does not match this mem file's ({} pages)",
                    mem_size / PAGE_SIZE
                )));
            }
            Some(pm.blocks.into_iter().next().expect("len checked").page_hashes)
        }
    };

    let zero = zero_chunk_hash();
    store.write_record(CHUNK_TAG, &zero_chunk_body())?;

    // Hash the present pages. Slots the walk never visits stay zero-valued
    // in `walked` and are discarded — `present` decides the inheritance.
    let page_count = (mem_size / PAGE_SIZE) as usize;
    let (present, walked) = if hash_threads <= 1 {
        let mut walked = vec![zero; page_count];
        let present = walk_present_pages(f, mem_size, |slot, page| {
            if page.iter().all(|b| *b == 0) {
                walked[slot] = zero;
            } else {
                let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                body.extend_from_slice(page);
                walked[slot] = store.write_record(CHUNK_TAG, &body)?;
            }
            Ok(())
        })?;
        (present, walked)
    } else {
        let (present, block_hashes) = hash_pool(hash_threads, store, |sink| {
            let mut blk = BlockManifest {
                name: FC_BLOCK_NAME.to_vec(),
                used_length: mem_size,
                page_hashes: Vec::new(),
            };
            sink.declare(&mut blk)?;
            // As in the full split: the blocks slice exists for the inline
            // sink's in-place writes; the pool applies slots on the writer
            // thread instead.
            let scratch: &mut [BlockManifest] = &mut [];
            let present = walk_present_pages(f, mem_size, |slot, page| {
                if page.iter().all(|b| *b == 0) {
                    sink.zero(scratch, 0, slot)?;
                } else {
                    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                    body.extend_from_slice(page);
                    sink.page(scratch, 0, slot, body)?;
                }
                Ok(())
            })?;
            Ok(present)
        })?;
        if block_hashes.len() != 1 {
            return Err(corrupt("hash pool: expected exactly one firecracker block"));
        }
        (present, block_hashes.into_iter().next().expect("len checked"))
    };

    // Assemble the complete page map: present slots take the fresh chunk
    // (an all-zero present page the zero chunk — never the parent entry);
    // hole slots inherit the parent's chunk (or the zero chunk when there
    // is no parent, matching the full split's hole read).
    let mut page_hashes = parent_slots.unwrap_or_else(|| vec![zero; page_count]);
    for (slot, is_present) in present.iter().enumerate() {
        if *is_present {
            page_hashes[slot] = walked[slot];
        }
    }
    commit_split(store, mem_size, vmstate, fs_root, page_hashes)
}

/// Regenerate a mem file from a Firecracker manifest: `set_len` to the
/// recorded size (fresh pages are zero, matching the zero slots and the
/// original file's holes/zeros) and write every non-zero chunk's payload
/// at its page offset — zero slots stay holes. Byte-equivalence: reading
/// the regenerated file yields the original's bytes.
pub fn join_firecracker(store: &MemStore, manifest: &Hash, out: &std::fs::File) -> Result<()> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let m = decode_manifest(&mbody)?;
    if m.version != MANIFEST_VERSION_FC {
        return Err(corrupt(
            "not a firecracker manifest (use plain memsnap join for QEMU snapshots)",
        ));
    }
    let mem_size: u64 = m.blocks.iter().map(|b| b.used_length).sum();
    out.set_len(mem_size).map_err(CasError::Io)?;
    let zero = zero_chunk_hash();
    let mut base = 0u64;
    for blk in &m.blocks {
        for (i, h) in blk.page_hashes.iter().enumerate() {
            if *h == zero {
                continue;
            }
            let chunk = store.read_record(CHUNK_TAG, h)?;
            if chunk.len() != 8 + PAGE_SIZE as usize
                || u64::from_le_bytes(chunk[..8].try_into().unwrap_or([0u8; 8])) != PAGE_SIZE
            {
                return Err(corrupt(format!(
                    "chunk {h}: stored length is not one page"
                )));
            }
            out.write_all_at(&chunk[8..], base + (i as u64) * PAGE_SIZE)
                .map_err(CasError::Io)?;
        }
        base += blk.used_length;
    }
    Ok(())
}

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
//!
//! The live split (split_firecracker_live, the p46 spike) is the no-file
//! form: with any vhost-user device attached — always, in the agentvfs
//! shape — Firecracker backs guest RAM with one memfd named `guest_mem`
//! (vstate/memory.rs:memfd_backed/create_memfd, MAP_SHARED, sealed
//! shrink/grow), whose cumulative region offsets are exactly this
//! manifest's linear page space (memory.rs:create's running `offset`;
//! slot p == memfd offset p*4096). The split mmaps that memfd READ-ONLY
//! MAP_SHARED at each region's file offset and takes the present set
//! from mincore(2) on its OWN mapping — the same page-cache residency
//! Firecracker's own Diff fallback consults (vstate/vm.rs:
//! mincore_bitmap). The adapter (an ancestor of both Firecracker and
//! memsnap, the only role yama ptrace_scope=1 permits) brokers the fd
//! with pidfd_open/pidfd_getfd and passes it down, so no Diff mem file
//! is ever written to disk.

use std::fs::File;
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
    if f.metadata().map_err(CasError::Io)?.len() < mem_size {
        return Err(corrupt("mem file shorter than its declared size"));
    }
    split_present_pages(
        mem_size,
        vmstate,
        fs_root,
        store,
        hash_threads,
        parent,
        |visit| walk_present_pages(f, mem_size, visit),
    )
}

/// The shared body of the present-page splits (the incremental file walk
/// and the p46 live memfd walk): everything but the page source —
/// validation, parent-manifest inheritance, zero-chunk priming, the
/// sequential/hash-pool hashing arms, the present-over-parent assembly,
/// and commit_split. `walk` reports every present page as (slot, bytes)
/// in slot order and returns the present-slot set; absent slots inherit
/// `parent`'s chunk (or the zero chunk with no parent — the full split's
/// hole read).
fn split_present_pages(
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
    mut walk: impl FnMut(&mut dyn FnMut(usize, &[u8]) -> Result<()>) -> Result<Vec<bool>>,
) -> Result<Hash> {
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(CasError::InvalidInput(format!(
            "mem file size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
        )));
    }
    if vmstate.is_empty() {
        return Err(CasError::InvalidInput("empty vmstate file".into()));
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
        let present = walk(&mut |slot, page| {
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
            let present = walk(&mut |slot, page| {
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

// -- p46: the live (no-file) split — guest RAM read from the memfd itself ----

/// One guest-RAM region of a live Firecracker's `guest_mem` memfd: the
/// read-only mapping this split takes its pages (and their mincore
/// residency) from. `file_off` is the region's cumulative offset inside
/// the memfd — exactly the manifest's linear page space (slot p == memfd
/// offset p*4096, the arithmetic of the uffd handshake and
/// walk_present_pages alike).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRegion {
    pub file_off: u64,
    pub len: u64,
}

/// One guest-RAM region as Firecracker ITSELF maps it: the region plus
/// the FC process's mapping base. The p56 pre-fault census
/// (`memsnap_prefault`) reads `/proc/<pid>/pagemap` at FC's own VAs —
/// the PTE view belongs to the process that owns the guest memory; this
/// process's fresh mappings carry no PTEs to read — so the VA column of
/// the same maps lines is load-bearing there (the split path ignores it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRegionVa {
    pub region: LiveRegion,
    pub vbase: u64,
}

/// How `/memfd:guest_mem (deleted)` shows in /proc/<fc-pid>/maps: one
/// MAP_SHARED line per guest-RAM region of the single sealed memfd
/// (vstate/memory.rs:memfd_backed → create's running file offset).
pub(crate) const GUEST_MEM_MAPS_PATH: &str = "/memfd:guest_mem (deleted)";

/// Parse `/proc/<pid>/maps` for the guest-RAM regions and require them to
/// tile [0, mem_size) EXACTLY: every `/memfd:guest_mem (deleted)` line,
/// sorted by file offset, must start where the previous ended and cover
/// the whole declared size — nothing else is accepted, the same
/// never-a-guess discipline as seek_extent. This holds for the agentvfs
/// shape (a vhost-user fs device always attached → memfd-backed guest
/// RAM); an anonymous-memory Firecracker (no vhost-user device) has no
/// guest_mem lines at all and fails loudly here.
pub fn parse_guest_mem_maps(pid: u32, mem_size: u64) -> Result<Vec<LiveRegion>> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).map_err(|e| {
        CasError::InvalidInput(format!("read /proc/{pid}/maps: {e}"))
    })?;
    parse_guest_mem_maps_str(&maps, mem_size)
}

/// The maps-parse core over synthetic text (the unit-test seam, and the
/// p56c smaps guest-scope seam): [(file_off, len, ino, vbase)] for every
/// guest_mem line, validated to tile [0, mem_size) exactly, sorted by
/// offset — the plain parse drops the VA, the VA parse keeps it.
/// parse_guest_smaps_swap feeds it the guest_mem header lines lifted
/// out of a smaps text (identical line shape), so the guest scope is
/// identified by THIS parse, not a second heuristic.
pub(crate) fn parse_guest_mem_spans_str(maps: &str, mem_size: u64) -> Result<Vec<(u64, u64, u64, u64)>> {
    // addr perms off dev ino pathname — the pathname column is the filter.
    // The pathname itself contains a space ("... (deleted)"), so the line
    // splits into at most 6 whitespace-run fields: everything past the
    // inode is the name (splitn(6) alone would cut at each space).
    let mut spans: Vec<(u64, u64, u64, u64)> = Vec::new(); // (file_off, len, ino, vbase)
    for line in maps.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 6 || cols[5..].join(" ") != GUEST_MEM_MAPS_PATH {
            continue;
        }
        let (start, end) = cols[0]
            .split_once('-')
            .ok_or_else(|| corrupt(format!("unparsable maps address range {}", cols[0])))?;
        let Ok(start) = u64::from_str_radix(start, 16) else {
            return Err(corrupt(format!("unparsable maps start {start}")));
        };
        let Ok(end) = u64::from_str_radix(end, 16) else {
            return Err(corrupt(format!("unparsable maps end {end}")));
        };
        let Ok(off) = u64::from_str_radix(cols[2], 16) else {
            return Err(corrupt(format!("unparsable maps offset {}", cols[2])));
        };
        let Ok(ino) = cols[4].parse::<u64>() else {
            return Err(corrupt(format!("unparsable maps inode {}", cols[4])));
        };
        spans.push((off, end.saturating_sub(start), ino, start));
    }
    if spans.is_empty() {
        return Err(CasError::InvalidInput(format!(
            "no {GUEST_MEM_MAPS_PATH} mappings in /proc maps — guest RAM is not \
             memfd-backed (no vhost-user device attached?)"
        )));
    }
    // One memfd: all lines name the same inode.
    if spans.iter().any(|&(_, _, ino, _)| ino != spans[0].2) {
        return Err(corrupt(
            "guest_mem maps lines span more than one inode — not a single memfd",
        ));
    }
    spans.sort_by_key(|&(off, _, _, _)| off);
    let mut want = 0u64;
    for &(off, len, _, _) in &spans {
        if off != want || off % PAGE_SIZE != 0 || len % PAGE_SIZE != 0 {
            return Err(CasError::InvalidInput(format!(
                "guest_mem region at file offset {off:#x} (len {len:#x}) does not \
                 continue the tile at {want:#x} — the regions do not tile \
                 [0, {mem_size:#x}) exactly"
            )));
        }
        want += len;
    }
    if want != mem_size {
        return Err(CasError::InvalidInput(format!(
            "guest_mem regions tile {want:#x} bytes, expected the declared \
             mem_size {mem_size:#x}"
        )));
    }
    Ok(spans)
}

/// The spans core mapped to the split's region form: [(file_off, len)],
/// tiling validated.
fn parse_guest_mem_maps_str(maps: &str, mem_size: u64) -> Result<Vec<LiveRegion>> {
    Ok(parse_guest_mem_spans_str(maps, mem_size)?
        .into_iter()
        .map(|(off, len, _, _)| LiveRegion {
            file_off: off,
            len,
        })
        .collect())
}

/// The spans core mapped to the census's VA-keeping form (the
/// unit-test seam behind parse_guest_mem_maps_va).
fn parse_guest_mem_maps_va_str(maps: &str, mem_size: u64) -> Result<Vec<LiveRegionVa>> {
    Ok(parse_guest_mem_spans_str(maps, mem_size)?
        .into_iter()
        .map(|(off, len, _, vbase)| LiveRegionVa {
            region: LiveRegion {
                file_off: off,
                len,
            },
            vbase,
        })
        .collect())
}

/// parse_guest_mem_maps plus the FC-side mapping base of every region —
/// the p56 pre-fault census form (pagemap walks FC's VAs).
pub fn parse_guest_mem_maps_va(pid: u32, mem_size: u64) -> Result<Vec<LiveRegionVa>> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).map_err(|e| {
        CasError::InvalidInput(format!("read /proc/{pid}/maps: {e}"))
    })?;
    parse_guest_mem_maps_va_str(&maps, mem_size)
}

/// A read-only MAP_SHARED mapping of one region of the memfd, unmapped on
/// drop. mincore(2) reports residency only for the caller's OWN mappings,
/// so the live split maps each region itself instead of asking about
/// Firecracker's mapping — the page cache behind a shmem file is shared,
/// so residency is the same set Firecracker's own Diff fallback would
/// consult (vstate/vm.rs:mincore_bitmap).
struct LiveMapping {
    addr: *mut u8,
    len: usize,
}

impl LiveMapping {
    fn map(memfd: &File, file_off: u64, len: u64) -> Result<LiveMapping> {
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                memfd.as_raw_fd(),
                file_off as libc::off_t,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(CasError::Io(std::io::Error::last_os_error()));
        }
        Ok(LiveMapping {
            addr: addr.cast(),
            len: len as usize,
        })
    }

    /// One page's bytes at `page_off` inside this mapping.
    fn page(&self, page_off: u64) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.addr.add(page_off as usize), PAGE_SIZE as usize) }
    }
}

impl Drop for LiveMapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.addr.cast(), self.len) };
    }
}

/// The per-region mincore residency vector (one byte per page, bit 0 =
/// resident), via a private RO MAP_SHARED mapping of the memfd — the
/// same page-cache view walk_live_pages takes the split's present set
/// from. pub(crate) so the p56 pre-fault census (memsnap_prefault)
/// computes the split's miss set with the IDENTICAL view: absent for the
/// census and absent for the split can never drift apart.
pub(crate) fn mincore_region(memfd: &File, region: &LiveRegion) -> Result<Vec<u8>> {
    let map = LiveMapping::map(memfd, region.file_off, region.len)?;
    let n = (region.len / PAGE_SIZE) as usize;
    let mut vec = vec![0u8; n];
    let r = unsafe { libc::mincore(map.addr.cast(), map.len, vec.as_mut_ptr()) };
    if r != 0 {
        return Err(CasError::Io(std::io::Error::last_os_error()));
    }
    Ok(vec)
}

/// Walk the present (mincore-resident) pages of the live memfd within
/// `regions`, reading every present page and handing (slot, bytes) to
/// `visit` in slot order; return the present-slot set. The RO mapping
/// never writes, so the guest's memory content is untouched; a hole page
/// (an unplugged slot, or one never materialized) reads as zero — same
/// as the file walk's seek-holes. Each region's mapping is taken and
/// dropped inside its own loop iteration — `visit` runs under the
/// mapping's lifetime, never after it.
fn walk_live_pages(
    memfd: &File,
    regions: &[LiveRegion],
    mut visit: impl FnMut(usize, &[u8]) -> Result<()>,
) -> Result<Vec<bool>> {
    let pages: usize = regions.iter().map(|r| (r.len / PAGE_SIZE) as usize).sum();
    let mut present = vec![false; pages];
    let mut slot_base = 0usize;
    for region in regions {
        let map = LiveMapping::map(memfd, region.file_off, region.len)?;
        let n = (region.len / PAGE_SIZE) as usize;
        let mut vec = vec![0u8; n];
        let r = unsafe { libc::mincore(map.addr.cast(), map.len, vec.as_mut_ptr()) };
        if r != 0 {
            return Err(CasError::Io(std::io::Error::last_os_error()));
        }
        for (i, resident) in vec.iter().enumerate() {
            if resident & 1 != 0 {
                let slot = slot_base + i;
                present[slot] = true;
                visit(slot, map.page((i as u64) * PAGE_SIZE))?;
            }
        }
        slot_base += n;
    }
    Ok(present)
}

/// The live (no-file) split, the p46 spike's page source for
/// split_present_pages: guest RAM read directly from a paused
/// Firecracker's `guest_mem` memfd (mmap READ-ONLY MAP_SHARED at each
/// region's file offset; present = mincore-resident on that mapping)
/// instead of pread of a Diff mem file Firecracker wrote to disk
/// (present = SEEK_DATA extents). `memfd` is the brokered fd — an
/// ancestor of both processes (the adapter) pidfd_open+pidfd_getfd'd it
/// under yama ptrace_scope=1 and passed it down; `regions` came from
/// parse_guest_mem_maps. Everything else — validation, inheritance,
/// zero-collapse, commit — is the incremental split verbatim.
///
/// One caveat that matters for equivalence: mincore residency is the
/// page-cache residency of the memfd, a SUPERSET of KVM's dirty bitmap
/// (a page faulted in but not dirtied is resident-but-clean), so a live
/// split against a parent hashes a superset of the Diff's pages. That is
/// content-correct — same chunks or fresher ones — and identical when
/// the live split carries no parent (the full form): absent slots read
/// as zero, exactly the file walk's holes.
#[allow(clippy::too_many_arguments)] // the split-family signature shape
pub fn split_firecracker_live(
    memfd: &File,
    regions: &[LiveRegion],
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
) -> Result<Hash> {
    let tiled: u64 = regions.iter().map(|r| r.len).sum();
    if tiled != mem_size || regions.iter().any(|r| r.file_off >= mem_size) {
        return Err(CasError::InvalidInput(format!(
            "live regions tile {tiled:#x} bytes, expected the declared mem_size {mem_size:#x}"
        )));
    }
    split_present_pages(
        mem_size,
        vmstate,
        fs_root,
        store,
        hash_threads,
        parent,
        |visit| walk_live_pages(memfd, regions, visit),
    )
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

#[cfg(test)]
mod live_maps_tests {
    //! p46: parse_guest_mem_maps's tiling rule over synthetic /proc maps
    //! text — the two-region 4 GiB agentvfs shape, and every way the tile
    //! can break (never a guess).
    use super::*;

    /// One guest_mem maps line: VA span [va, va+len), file offset off.
    fn mkline(va: u64, len: u64, off: u64) -> String {
        format!(
            "{:016x}-{:016x} rw-s {:08x} 00:05 55885        /memfd:guest_mem (deleted)\n",
            va,
            va + len,
            off
        )
    }

    /// The real 4 GiB shape: guest-physical [0,3 GiB) at memfd offset 0
    /// and [4 GiB,5 GiB) at offset 3 GiB (the MMIO32 hole), one inode.
    fn two_region_maps() -> String {
        let mut s = String::new();
        s.push_str("7f0e00000000-7f0e00001000 rw-p 00000000 00:01 4242   /usr/bin/firecracker\n");
        s.push_str(&mkline(0x7f1000000000, 3 << 30, 0));
        s.push_str("7f1c00000000-7f1c00002000 rw-p 00000000 00:01 4242   /usr/bin/firecracker\n");
        s.push_str(&mkline(0x7f2000000000, 1 << 30, 3 << 30));
        s
    }

    #[test]
    fn parses_the_two_region_tiling() {
        let regions = parse_guest_mem_maps_str(&two_region_maps(), 4 << 30).unwrap();
        assert_eq!(
            regions,
            vec![
                LiveRegion { file_off: 0, len: 3 << 30 },
                LiveRegion { file_off: 3 << 30, len: 1 << 30 },
            ]
        );
    }

    /// The p56 census form keeps the FC-side mapping base of the same
    /// spans (pagemap walks FC's VAs, not this process's).
    #[test]
    fn va_parse_keeps_the_fc_mapping_bases() {
        let spans = parse_guest_mem_maps_va_str(&two_region_maps(), 4 << 30).unwrap();
        assert_eq!(
            spans,
            vec![
                LiveRegionVa {
                    region: LiveRegion { file_off: 0, len: 3 << 30 },
                    vbase: 0x7f1000000000,
                },
                LiveRegionVa {
                    region: LiveRegion { file_off: 3 << 30, len: 1 << 30 },
                    vbase: 0x7f2000000000,
                },
            ]
        );
        // and it rejects the same broken tiles as the plain parse
        assert!(parse_guest_mem_maps_va_str(
            &two_region_maps().replacen(" 55885 ", " 55886 ", 1),
            4 << 30
        )
        .is_err());
    }

    #[test]
    fn one_region_tiling_is_fine_too() {
        // mem_size_mib under 3 GiB (or aarch64): a single region.
        let s = "0000000100000000-0000000200000000 rw-s 00000000 00:05 7        /memfd:guest_mem (deleted)\n";
        let regions = parse_guest_mem_maps_str(s, 1 << 32).unwrap();
        assert_eq!(regions, vec![LiveRegion { file_off: 0, len: 1 << 32 }]);
    }

    #[test]
    fn rejects_every_broken_tile() {
        let four_gib = 4u64 << 30;
        // no guest_mem lines at all (anonymous-memory Firecracker)
        let anon = "7f0e00000000-7f0e00001000 rw-p 00000000 00:01 4242   /usr/bin/fc\n";
        assert!(parse_guest_mem_maps_str(anon, four_gib).is_err());
        // two inodes is not one memfd (replacen: only region 0's inode)
        let two_inodes = two_region_maps().replacen(" 55885 ", " 55886 ", 1);
        assert!(parse_guest_mem_maps_str(&two_inodes, four_gib).is_err());
        // a gap in the tile: region 1's file offset starts past the
        // cumulative end of region 0 (built directly — the offset column's
        // hex also appears inside region 0's end VA, so string surgery
        // would corrupt both).
        let gapped = format!(
            "{}{}",
            mkline(0x7f1000000000, 3 << 30, 0),
            mkline(0x7f2000000000, 1 << 30, (3 << 30) + PAGE_SIZE),
        );
        assert!(parse_guest_mem_maps_str(&gapped, four_gib).is_err());
        // wrong declared size (tile covers 4 GiB, caller says 2 GiB)
        assert!(parse_guest_mem_maps_str(&two_region_maps(), 2 << 30).is_err());
        // unpage-aligned region length
        let odd = format!(
            "0000000100000000-0000000100001000 rw-s {:08x} 00:05 7        /memfd:guest_mem (deleted)\n",
            3u64 * 1024 * 1024 * 1024 + 512
        );
        assert!(parse_guest_mem_maps_str(&odd, 4 * PAGE_SIZE).is_err());
    }
}

#[cfg(test)]
mod live_split_tests {
    //! p46: split_firecracker_live vs the file split — a memfd built in
    //! the FC shape (two regions, cumulative offsets, PUNCH_HOLE stretches,
    //! FC's seals) and an IDENTICAL mem file on disk must split to
    //! byte-identical manifests: full, incremental-unchanged, and
    //! incremental-with-dirt. mincore residency stands in for the Diff's
    //! dirty set: punched (never-materialized) pages are the holes.
    use super::*;
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::FromRawFd;

    const VMSTATE: &[u8] = b"p46 live-split vmstate";

    fn fs_root() -> Hash {
        crate::hash::object_hash(b"blob", b"p46-live-split-root")
    }

    /// A fresh pack-layout store root (MemStore::open requires one).
    fn init_store(dir: &std::path::Path) {
        std::fs::write(dir.join("version"), b"2\n").expect("seed version");
    }

    /// A memfd in the two-region FC shape, `pages` total 4 KiB slots with
    /// region 0 holding the first 3/4 (the scaled MMIO32-hole layout), the
    /// given (slot, fill) pages written and the given slots punched back
    /// out; sealed like FC's create_memfd.
    fn fc_memfd(pages: u64, writes: &[(u64, u8)], punched: &[u64]) -> File {
        // MFD_ALLOW_SEALING (0x2) — without it F_ADD_SEALS is EPERM; FC's
        // MemfdOptions::allow_sealing sets the same flag.
        const MFD_ALLOW_SEALING: u32 = 0x2;
        let fd = unsafe {
            libc::syscall(libc::SYS_memfd_create, c"guest_mem".as_ptr(), MFD_ALLOW_SEALING)
        };
        assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
        // SAFETY: fresh fd from the syscall above, owned from here on.
        let f = unsafe { File::from_raw_fd(fd as i32) };
        f.set_len(pages * PAGE_SIZE).expect("memfd set_len");
        for (slot, fill) in writes {
            f.write_all_at(&[*fill; PAGE_SIZE as usize], slot * PAGE_SIZE)
                .expect("memfd write");
        }
        for slot in punched {
            let r = unsafe {
                libc::fallocate(
                    f.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    (*slot * PAGE_SIZE) as libc::off_t,
                    PAGE_SIZE as libc::off_t,
                )
            };
            assert_eq!(r, 0, "punch hole: {}", std::io::Error::last_os_error());
        }
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
        let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, seals) };
        assert_eq!(r, 0, "F_ADD_SEALS shrink+grow: {}", std::io::Error::last_os_error());
        let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SEAL) };
        assert_eq!(r, 0, "F_ADD_SEALS seal: {}", std::io::Error::last_os_error());
        f
    }

    /// The same content as a sparse mem FILE (holes where the memfd was
    /// punched): the incremental file split's input.
    fn mem_file(dir: &std::path::Path, pages: u64, writes: &[(u64, u8)]) -> std::path::PathBuf {
        let path = dir.join("mem-file");
        let f = std::fs::File::create(&path).expect("create mem file");
        f.set_len(pages * PAGE_SIZE).expect("file set_len");
        for (slot, fill) in writes {
            f.write_all_at(&[*fill; PAGE_SIZE as usize], slot * PAGE_SIZE)
                .expect("file write");
        }
        path
    }

    /// The two-region decomposition the maps parse would produce for
    /// `pages` total slots in the scaled 3:1 shape.
    fn regions(pages: u64) -> Vec<LiveRegion> {
        let r0 = (pages * 3 / 4) * PAGE_SIZE;
        vec![
            LiveRegion { file_off: 0, len: r0 },
            LiveRegion { file_off: r0, len: pages * PAGE_SIZE - r0 },
        ]
    }

    fn split_live(
        dir: &std::path::Path,
        memfd: &File,
        pages: u64,
        parent: Option<&Hash>,
        threads: usize,
    ) -> Hash {
        let mut mem = MemStore::open(dir).expect("MemStore::open");
        split_firecracker_live(
            memfd,
            &regions(pages),
            pages * PAGE_SIZE,
            VMSTATE,
            fs_root(),
            &mut mem,
            threads,
            parent,
        )
        .expect("live split")
    }

    /// The headline equivalence: the live (memfd) split and the file split
    /// of the same content produce the IDENTICAL manifest — full form,
    /// incremental-unchanged (must equal full), and incremental-with-dirt
    /// (holes present in the parent, novel/dedup/zero pages present now).
    #[test]
    fn live_split_matches_the_file_split() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_store(dir.path());
        let pages = 64u64;
        let writes: Vec<(u64, u8)> = vec![(0, 0x11), (5, 0x55), (31, 0x99), (63, 0xEE)];
        let punched = vec![31u64]; // 31 written then punched: a hole again

        let memfd = fc_memfd(pages, &writes, &punched);
        // the file twin: identical content (slot 31 is a hole in both)
        let path = mem_file(dir.path(), pages, &[(0, 0x11), (5, 0x55), (63, 0xEE)]);

        // full: no parent — the live split's absent slots are zeros, the
        // file's holes are zeros, one manifest.
        let m_file_full = {
            let f = std::fs::File::open(&path).expect("open mem file");
            let mut r = std::io::BufReader::new(f);
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_firecracker_with(&mut r, pages * PAGE_SIZE, VMSTATE, fs_root(), &mut mem, 1)
                .expect("full file split")
        };
        assert_eq!(
            split_live(dir.path(), &memfd, pages, None, 1),
            m_file_full,
            "live full split == file full split"
        );
        // hash-pool width does not change it
        assert_eq!(
            split_live(dir.path(), &memfd, pages, None, 4),
            m_file_full,
            "live split: same manifest at any hash-pool width"
        );

        // incremental-unchanged: the same content against its own parent —
        // must equal the full split byte-for-byte (every chunk dedups).
        assert_eq!(
            split_live(dir.path(), &memfd, pages, Some(&m_file_full), 1),
            m_file_full,
            "live incremental (unchanged) == full"
        );

        // incremental-with-dirt: a fresh memfd with the same base content
        // plus novel/zero-dirtied pages — the Diff file's dirty set is the
        // memfd's still-resident set; the two paths see the same present
        // pages, so one manifest.
        let dirty_writes: Vec<(u64, u8)> = vec![
            (0, 0x11),
            (5, 0x55),
            (63, 0xEE),
            (20, 0xD4), // novel page over a hole
            (2, 0x00),  // dirtied back to zeros
        ];
        let memfd2 = fc_memfd(pages, &dirty_writes, &[]);
        let dirty_file_writes: Vec<(u64, u8)> =
            vec![(5, 0x55), (63, 0xEE), (20, 0xD4), (2, 0x00)];
        let m_live_inc = split_live(dir.path(), &memfd2, pages, Some(&m_file_full), 1);
        let path2 = mem_file(dir.path(), pages, &dirty_file_writes);
        let m_file_inc = {
            let f = std::fs::File::open(&path2).expect("open diff file");
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_firecracker_incremental(
                &f,
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                Some(&m_file_full),
            )
            .expect("file incremental split")
        };
        assert_eq!(
            m_live_inc, m_file_inc,
            "live incremental (with dirt) == file incremental split"
        );

        // Slot-level sanity on the dirt arm: novel page over a hole is not
        // its parent's (zero) entry; the zero-dirtied page IS the zero chunk.
        let mem = MemStore::open(dir.path()).expect("reopen");
        let im = decode_manifest(&mem.read_record(MMAN_TAG, &m_live_inc).expect("mman")).unwrap();
        let pm = decode_manifest(&mem.read_record(MMAN_TAG, &m_file_full).expect("parent")).unwrap();
        assert_ne!(im.blocks[0].page_hashes[20], pm.blocks[0].page_hashes[20]);
        assert_eq!(im.blocks[0].page_hashes[2], zero_chunk_hash());
        assert_eq!(im.blocks[0].page_hashes[31], zero_chunk_hash(), "hole stays zero");
    }

    /// A live split whose regions do not tile mem_size is a loud error,
    /// never a mis-split (the same discipline as the maps parse).
    #[test]
    fn live_split_rejects_a_broken_tiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_store(dir.path());
        let pages = 16u64;
        let memfd = fc_memfd(pages, &[(1, 0x11)], &[]);
        let mut mem = MemStore::open(dir.path()).expect("open");
        let short = vec![LiveRegion { file_off: 0, len: 8 * PAGE_SIZE }];
        assert!(
            split_firecracker_live(
                &memfd, &short, pages * PAGE_SIZE, VMSTATE, fs_root(), &mut mem, 1, None
            )
            .is_err(),
            "regions not tiling mem_size must fail"
        );
        // and the wrong page-space parent is refused as in the file split
        let mut mem2 = MemStore::open(dir.path()).expect("open2");
        let bogus = crate::hash::object_hash(b"mman", b"not a snapshot");
        assert!(
            split_firecracker_live(
                &memfd,
                &regions(pages),
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem2,
                1,
                Some(&bogus)
            )
            .is_err(),
            "absent parent must fail"
        );
    }
}

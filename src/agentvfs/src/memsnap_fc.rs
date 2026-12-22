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
//! is ever written to disk. On the hash-pool path the feed is
//! zero-copy (p64): the mappings stay up for the whole split, the walk
//! sends one slot reference per present page, and the hashers read and
//! hash the bytes in place — only dedup misses are ever copied.
//!
//! The dirty-bitmap contract (split_firecracker_live_dirty, the TRACK
//! arm): the present set may come from the vendored FC's
//! GET /vm/guest-dirty-log instead of mincore. The contract the bitmap
//! must uphold: it names a SUPERSET of the pages whose content changed
//! since the parent snapshot — and KVM's log does NOT, by itself,
//! guarantee that on this stack: it records only writes that faulted
//! through the guest's write-protected NPT/EPT (vCPU stores). Pages the
//! HOST writes into guest RAM on the guest's behalf — a vhost-user/DAX
//! backend (nydusd) copying file data through its own mapping of the
//! same memfd, or vring used-ring updates — never fault and never enter
//! the log, while mincore DOES see them (the page cache holds them).
//! Measured (2026-08-25, dc-pytest-reset-t1): a dirty-restricted live
//! split restores a VM whose first post-restore virtio-fs operation
//! deadlocks on a stale page — the reset cell wedges; the mincore split
//! under the same tracking config passes. So a bitmap-driven split is
//! ONLY sound when every host-side writer is covered by some other dirty
//! source (e.g. FC's DAX-window log unioned in), or when the lineage
//! never restores. A superset IS always content-correct (a clean page
//! named dirty just re-hashes into the chunk it already dedups to); a
//! bitmap MISSING a changed page silently inherits a stale chunk — the
//! observed failure mode — so the parse rejects anything not shaped
//! exactly like the API's output, and callers must not assume the log
//! alone is sufficient.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::sync::{Arc, Mutex};

use crate::error::{CasError, Result};
use crate::hash::{object_hash, Hash};
#[cfg(test)]
use crate::memsnap::MANIFEST_VERSION_FC_SPARSE;
use crate::memsnap::{
    corrupt, encode_manifest, encode_sparse_manifest, hash_pool, replay_deferred,
    runs_from_present_walked, zero_chunk_body, zero_chunk_hash, BlockManifest, DeferredArena,
    Manifest, MemoryRecordReader, PageSink, SparseManifest, CHUNK_TAG, MANIFEST_MAX_DEPTH,
    MANIFEST_VERSION_FC, MMAN_TAG, MTAIL_TAG, PAGE_SIZE,
};
use crate::pack_store::MemStore;

/// The single manifest block's name: the mem file is one linear page space
/// (the vmstate's region layout is carried verbatim, not parsed), so there
/// is nothing per-region to name.
pub const FC_BLOCK_NAME: &[u8] = b"fc-mem";

/// The Diff capture's format knob (AGENTVFS_MEM_SPARSE): `0`/`off`/`false`
/// keep the legacy dense v3 Diff; UNSET or any other value is the default —
/// a live/file Diff with a parent encodes as the sparse v4 form (fulls and
/// parentless captures stay dense v3 either way). Read at each split entry;
/// the tests drive both arms through the internal `sparse` flag instead of
/// the process env (no env races under cargo's parallel harness).
pub fn fc_sparse_enabled() -> bool {
    match std::env::var("AGENTVFS_MEM_SPARSE") {
        Ok(v) => !matches!(v.to_ascii_lowercase().as_str(), "0" | "off" | "false"),
        Err(_) => true,
    }
}

/// The parent's identity a Diff capture needs: its hash (the v4 `parent`
/// field) and the depth THIS manifest carries (the parent's + 1). Read from
/// the parent's head only — the capture never decodes (let alone clones) a
/// parent page map.
struct ParentRef {
    hash: Hash,
    depth: u32,
}

/// Validate a Diff's parent from its manifest head alone: FC form, the
/// single-block shape, and exactly this mem file's page space. Loud on
/// anything else. `cap_depth` is the SPARSE arm's depth gate: a v4 child
/// that would cross the resolver's MANIFEST_MAX_DEPTH hard cap fails at
/// capture, not at first resolve. The DENSE arm (knob off — or a dense
/// flatten over a v4 parent) carries no parent linkage at all: a
/// self-contained v3 is valid at any chain depth, so it passes
/// `cap_depth=false` and keeps working as the chain's opt-out/flatten.
fn validate_parent_head(
    store: &dyn MemoryRecordReader,
    ph: &Hash,
    mem_size: u64,
    cap_depth: bool,
) -> Result<ParentRef> {
    let head = crate::memserve::manifest_head_from_reader(store, ph)?;
    if !head.is_fc() {
        return Err(CasError::InvalidInput(
            "parent manifest is not a firecracker snapshot".into(),
        ));
    }
    if head.block_count != 1 {
        return Err(CasError::InvalidInput(
            "parent manifest is not the firecracker single-block shape".into(),
        ));
    }
    if head.page_count != mem_size / PAGE_SIZE {
        return Err(CasError::InvalidInput(format!(
            "parent manifest page space ({} pages) does not match this mem file's ({} pages)",
            head.page_count,
            mem_size / PAGE_SIZE
        )));
    }
    let depth = head.depth + 1;
    if cap_depth && depth > MANIFEST_MAX_DEPTH {
        return Err(CasError::InvalidInput(format!(
            "Diff depth {depth} would pass the {MANIFEST_MAX_DEPTH} manifest cap — \
             checkpoint a full first"
        )));
    }
    Ok(ParentRef { hash: *ph, depth })
}

/// Validate the Diff parent head nearest-first through the writable primary
/// store and any read-only parent layers.
fn validate_parent_head_layered(
    store: &MemStore,
    parent_layers: &[MemStore],
    ph: &Hash,
    mem_size: u64,
    cap_depth: bool,
) -> Result<ParentRef> {
    if parent_layers.is_empty() {
        validate_parent_head(store, ph, mem_size, cap_depth)
    } else {
        let reader = crate::memserve::layered_memory_reader(store, parent_layers)?;
        validate_parent_head(&reader, ph, mem_size, cap_depth)
    }
}

/// Resolve the parent manifest's dense page map nearest-first through the
/// primary store and read-only parent layers (v4 chains resolve across
/// layers; missing or corrupt records fail closed).
fn load_parent_manifest_layered(
    store: &MemStore,
    parent_layers: &[MemStore],
    ph: &Hash,
) -> Result<Manifest> {
    crate::memserve::load_manifest_layered(store, parent_layers, ph)
}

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
    let recs = assemble_split(mem_size, vmstate, fs_root, page_hashes)?;
    commit_records(store, &recs)
}

/// The store-mutating half of every landed capture, dense and sparse
/// alike. p112: the landed manifest's reachability edge goes in BEFORE the
/// commit — an anchor without its manifest makes a later mem sweep fail
/// closed (GC refuses); the reverse order would lose the RAM half silently.
/// The manifest names no store offsets, so its hash was already final at
/// assemble time.
fn commit_records(store: &mut MemStore, recs: &SplitRecords) -> Result<Hash> {
    store.note_mem_anchor(&recs.fs_root, &recs.mhash)?;
    store.write_record(MTAIL_TAG, &recs.tbody)?;
    store.write_record(MMAN_TAG, &recs.mbody)?;
    store.commit()?;
    Ok(recs.mhash)
}

/// The pure half of commit_split: frame the mtail body, build the v3
/// manifest and encode it, and take the manifest's identity hash —
/// WITHOUT touching the store. The manifest names no store offsets, so
/// the mhash is final before a single record lands: the --defer-land
/// capture reports it at `captured` and DeferredSplit::land writes these
/// exact bodies later (write_record's identity is object_hash(tag, body),
/// so the landed records name the same hashes). `fs_root` rides the
/// struct so land never has to decode the body back — a v4 body is not
/// dense-decodable by design.
#[derive(Debug)]
struct SplitRecords {
    tbody: Vec<u8>,
    mbody: Vec<u8>,
    mhash: Hash,
    fs_root: Hash,
}

fn assemble_split(
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    page_hashes: Vec<Hash>,
) -> Result<SplitRecords> {
    let mut tbody = (vmstate.len() as u64).to_le_bytes().to_vec();
    tbody.extend_from_slice(vmstate);
    let tail_hash = object_hash(MTAIL_TAG, &tbody);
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
    let mhash = object_hash(MMAN_TAG, &mbody);
    Ok(SplitRecords {
        tbody,
        mbody,
        mhash,
        fs_root,
    })
}

/// The sparse (v4) twin of assemble_split: the Diff's own records only —
/// the non-zero runs, the zero overrides, and the parent linkage. Same
/// contract: pure, mhash final at capture, fs_root carried for the
/// store-side land. The dense v3 assemblers stay the full/parentless
/// path byte-for-byte.
fn assemble_split_sparse(
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    parent: &ParentRef,
    nonzero_runs: Vec<crate::memsnap::SparseRun>,
    hashes: Vec<Hash>,
    zero_runs: Vec<crate::memsnap::SparseRun>,
) -> Result<SplitRecords> {
    let mut tbody = (vmstate.len() as u64).to_le_bytes().to_vec();
    tbody.extend_from_slice(vmstate);
    let tail_hash = object_hash(MTAIL_TAG, &tbody);
    let sparse = SparseManifest {
        depth: parent.depth,
        parent: parent.hash,
        section_id: 0,
        instance_id: 0,
        version_id: 0,
        block: crate::memsnap::SparseBlock {
            name: FC_BLOCK_NAME.to_vec(),
            used_length: mem_size,
            nonzero_runs,
            hashes,
            zero_runs,
        },
        tail_hash,
        branch: String::new(),
        fs_root,
    };
    let mbody = encode_sparse_manifest(&sparse)?;
    let mhash = object_hash(MMAN_TAG, &mbody);
    Ok(SplitRecords {
        tbody,
        mbody,
        mhash,
        fs_root,
    })
}

/// The live split's outcome. `Landed` is today's synchronous form: every
/// record appended and committed, the manifest hash is all that remains.
/// `Captured` is the --defer-land two-phase form: the capture left the
/// store UNTOUCHED (no appends, no envelopes — the dedup-miss chunk
/// records are buffered in memory) and the manifest hash is already final.
#[derive(Debug)]
pub enum LiveSplit {
    Landed(Hash),
    Captured(DeferredSplit),
}

impl LiveSplit {
    /// The synchronous form's hash; defer_land = false never captures.
    #[cfg(test)]
    pub(crate) fn unwrap_landed(self) -> Hash {
        match self {
            LiveSplit::Landed(h) => h,
            LiveSplit::Captured(_) => unreachable!("defer_land = false lands synchronously"),
        }
    }
}

/// The --defer-land capture's held state: the arena of buffered dedup-
/// MISS chunk records (one contiguous byte store, arrival order) plus the
/// pure mtail/manifest bodies. Guest-independent by construction — the
/// miss page bytes were copied at capture and the guest mappings are
/// dropped before this value reaches the caller. `land` finishes the
/// checkpoint against the SAME open store (its cursor, pending envelopes
/// and index are the ones the capture saw).
#[derive(Debug)]
pub struct DeferredSplit {
    recs: SplitRecords,
    deferred: DeferredArena,
}

impl DeferredSplit {
    /// The capture's manifest hash — final before land (the manifest names
    /// no store offsets).
    pub fn mhash(&self) -> Hash {
        self.recs.mhash
    }

    /// The land phase: one p70 append epoch (its resync repairs the cursor
    /// and the delta over anything sibling writers appended in the
    /// capture→land window — the stale-cursor class p70 fixed), the
    /// buffered misses replayed through the pool's own append calls (their
    /// dedup re-check absorbs a sibling's identical append), the
    /// zero-chunk prime the capture skipped, the mtail + manifest records,
    /// and the commit. A land-phase error leaves any partial appends
    /// torn-tail-safe by the store's existing rules.
    pub fn land(self, store: &mut MemStore) -> Result<Hash> {
        let profile = std::env::var_os("AGENTVFS_RUNTIME_PROFILE").is_some_and(|value| value == "1");
        let epoch_started = std::time::Instant::now();
        let _epoch = store.begin_append_epoch()?;
        let epoch_us = epoch_started.elapsed().as_micros();
        let replay_started = std::time::Instant::now();
        replay_deferred(store, &self.deferred)?;
        let replay_us = replay_started.elapsed().as_micros();
        store.write_record(CHUNK_TAG, &zero_chunk_body())?;
        store.write_record(MTAIL_TAG, &self.recs.tbody)?;
        // p112: the landed manifest's reachability edge, BEFORE the commit —
        // an anchor without its manifest makes a later mem sweep fail
        // closed (GC refuses); the reverse order would lose the RAM half
        // silently. fs_root rides SplitRecords: a v4 body is not dense-
        // decodable, and land never needs to read it back.
        let anchor_started = std::time::Instant::now();
        store.note_mem_anchor(&self.recs.fs_root, &self.recs.mhash)?;
        let anchor_us = anchor_started.elapsed().as_micros();
        store.write_record(MMAN_TAG, &self.recs.mbody)?;
        let commit_started = std::time::Instant::now();
        store.commit()?;
        if profile {
            eprintln!(
                "agentvfs-profile memsnap land epoch_us={epoch_us} replay_us={replay_us} anchor_us={anchor_us} commit_us={}",
                commit_started.elapsed().as_micros()
            );
        }
        Ok(self.recs.mhash)
    }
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
/// written. The result is a COMPLETE manifest — with the sparse knob on
/// (default) a v4 Diff whose body names only the present slots; the dense
/// v3 form (the same record a full split of the merged memory contents
/// produces) under AGENTVFS_MEM_SPARSE=0/off/false. With `parent` None this
/// degenerates to a full split (holes are zero pages) with the hole reads
/// skipped — always dense v3.
///
/// `parent` must name a Firecracker manifest whose page space is exactly
/// this mem file's (a Diff names pages in the space of the snapshot it
/// derives from, so inheritance is a per-slot copy); anything else fails
/// loudly, as does a mem file shorter than its declared size. The parent is
/// read at HEAD level only — never decoded or cloned page-map-first.
pub fn split_firecracker_incremental(
    f: &std::fs::File,
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
) -> Result<Hash> {
    split_firecracker_incremental_layered(
        f,
        mem_size,
        vmstate,
        fs_root,
        store,
        hash_threads,
        parent,
        &[],
    )
}

/// `split_firecracker_incremental` with optional read-only parent memory
/// layers (nearest-first after `store`, which stays the sole writer). The
/// parent manifest head and any dense-flatten resolve read nearest-first
/// through child then parents; all new records still append to `store` only.
#[allow(clippy::too_many_arguments)] // the split-family signature shape
pub fn split_firecracker_incremental_layered(
    f: &std::fs::File,
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
    parent_layers: &[MemStore],
) -> Result<Hash> {
    crate::memserve::ensure_read_only_parent_layers(parent_layers)?;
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
        parent_layers,
        fc_sparse_enabled(),
        |visit| walk_present_pages(f, mem_size, visit),
    )
}

/// The shared body of the file-backed present-page splits (the full
/// `--mem-file` walk and the incremental one): everything but the page
/// source — validation, parent-HEAD validation (never a parent page-map
/// decode/clone), zero-chunk priming, the sequential/hash-pool hashing
/// arms, the assembly (sparse v4 Diff over the parent; the dense
/// present-over-parent v3 map otherwise) and commit. `walk` reports every
/// present page as (slot, bytes) in slot order and returns the
/// present-slot set; absent slots inherit `parent`'s chunk (sparse) or the
/// zero chunk with no parent (the full split's hole read). The live (memfd)
/// split has its own sibling of this body, split_present_pages_live, whose
/// pool arm feeds slot references instead of page bytes (the p64 zero-copy
/// feed). `sparse` (the AGENTVFS_MEM_SPARSE knob) applies only when a
/// parent exists — a parentless capture is always the dense v3 full.
#[allow(clippy::too_many_arguments)] // the split-family signature shape
fn split_present_pages(
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
    parent_layers: &[MemStore],
    sparse: bool,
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

    // The sparse arm only runs with a parent; its depth cap gates exactly
    // that arm. The dense arm (knob off, or a dense flatten over a v4
    // parent) is depth-free.
    let sparse_arm = sparse && parent.is_some();
    // Parent validation reads the head only: FC form, single block, page
    // space (+ the sparse arm's depth cap). The parent's page map is never
    // touched on this path.
    let parent_ref = match parent {
        None => None,
        Some(ph) => Some(validate_parent_head_layered(
            &*store,
            parent_layers,
            ph,
            mem_size,
            sparse_arm,
        )?),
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
        (
            present,
            block_hashes.into_iter().next().expect("len checked"),
        )
    };

    // The assembly. Sparse (knob on, parent present): record ONLY the
    // present slots — non-zero runs (dedup-hit slots included, their hash
    // rides) plus zero overrides for present zero pages; absent slots
    // inherit through the parent chain. Dense: the complete page map —
    // present slots take the fresh chunk (an all-zero present page the
    // zero chunk — never the parent entry); hole slots inherit the
    // parent's chunk (or the zero chunk when there is no parent, matching
    // the full split's hole read).
    if let Some(pr) = parent_ref.as_ref().filter(|_| sparse) {
        let (nz_runs, hashes, z_runs) = runs_from_present_walked(&present, &walked, zero);
        let recs = assemble_split_sparse(mem_size, vmstate, fs_root, pr, nz_runs, hashes, z_runs)?;
        return commit_records(store, &recs);
    }
    let parent_slots: Option<Vec<Hash>> = match parent {
        None => None,
        Some(ph) => {
            // The dense arm needs the full parent map. The resolver (not
            // the dense decoder, which refuses v4) supplies it: a v3 parent
            // decodes exactly as before, a v4 parent flattens its chain —
            // the knob-off capture stays usable on a running lineage, and
            // the dense v3 Diff it emits is self-contained by construction.
            let pm = load_parent_manifest_layered(&*store, parent_layers, ph)?;
            if pm.version != MANIFEST_VERSION_FC {
                return Err(CasError::InvalidInput(
                    "parent manifest is not a firecracker snapshot".into(),
                ));
            }
            Some(
                pm.blocks
                    .into_iter()
                    .next()
                    .expect("len checked")
                    .page_hashes,
            )
        }
    };
    let mut page_hashes = parent_slots.unwrap_or_else(|| vec![zero; page_count]);
    for (slot, is_present) in present.iter().enumerate() {
        if *is_present {
            page_hashes[slot] = walked[slot];
        }
    }
    commit_split(store, mem_size, vmstate, fs_root, page_hashes)
}

/// p82: env-gated per-leg split timing (the reset-ck attribution). When
/// AGENTVFS_SPLIT_TIMING_LOG names a file, append `<tag> <ms>` per leg.
fn split_leg_log(tag: &str, t0: std::time::Instant) {
    if let Some(p) = std::env::var_os("AGENTVFS_SPLIT_TIMING_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{tag} {:.3}", t0.elapsed().as_secs_f64() * 1e3);
        }
    }
}

/// The live (memfd) sibling of split_present_pages (p64): same validation,
/// parent-head validation (never a parent page-map decode/clone), zero-
/// chunk priming, sparse/dense assembly and commit, but the page source is
/// `pages` — the split's own RO mappings of the paused VM's guest RAM — and
/// on the pool path NOTHING is copied per page: the feed sends one slot
/// reference per present page, the hashers read and hash the bytes in place
/// through the PageSource, and only dedup MISSES build a chunk body. The
/// serial arm (hash_threads <= 1) stays the copy-per-page shape — it is the
/// equivalence oracle the pool arm is measured against, and its per-page
/// store round-trip is not the hot path.
///
/// `defer_land` (the --defer-land capture) splits the checkpoint in two:
/// the store is mutated NOT AT ALL — the zero-chunk prime is skipped, the
/// dedup-MISS records are buffered in memory on BOTH hashing arms (the
/// serial arm classifies hit/miss with the read-only index probe, exactly
/// the pool's hasher-side rule), and the mtail/manifest bodies are built
/// pure — so the returned Captured's mhash is final and the guest can
/// resume; DeferredSplit::land does every store write later. The sparse
/// knob (`sparse`) applies only when a parent exists, defer-land or not.
#[allow(clippy::too_many_arguments)] // the split-family signature shape
fn split_present_pages_live(
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
    parent_layers: &[MemStore],
    pages: &Arc<LivePages>,
    dirty: Option<Vec<bool>>,
    defer_land: bool,
    sparse: bool,
) -> Result<LiveSplit> {
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(CasError::InvalidInput(format!(
            "mem file size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
        )));
    }
    if vmstate.is_empty() {
        return Err(CasError::InvalidInput("empty vmstate file".into()));
    }
    let mut leg_t = std::time::Instant::now();

    // The sparse arm's depth cap gates exactly that arm; the dense arm
    // (knob off, or a dense flatten over a v4 parent) is depth-free.
    let sparse_arm = sparse && parent.is_some();
    // Parent validation at HEAD level only: FC form, single block, page
    // space (+ the sparse arm's depth cap). The parent's page map is never
    // read on this path.
    let parent_ref = match parent {
        None => None,
        Some(ph) => Some(validate_parent_head_layered(
            &*store,
            parent_layers,
            ph,
            mem_size,
            sparse_arm,
        )?),
    };
    split_leg_log("parent_head", leg_t);
    leg_t = std::time::Instant::now();

    let zero = zero_chunk_hash();
    // --defer-land: the capture mutates nothing — the prime rides the land
    // epoch with the rest of the writes (DeferredSplit::land).
    if !defer_land {
        store.write_record(CHUNK_TAG, &zero_chunk_body())?;
    }

    let page_count = (mem_size / PAGE_SIZE) as usize;
    let present = match dirty {
        // The contract: the bitmap's set bits are exactly the present set
        // (see dirty_log_present_set — a superset of truly-dirty is all the
        // contract needs; here it is KVM's own log, so it IS the dirty set).
        Some(bitmap) => bitmap,
        None => pages.present_set()?,
    };
    // The defer arena's pre-reserve estimate (the c1 residual fix): the
    // present-page count — the dirty bitmap's set bits or mincore's
    // residency, whichever named the set — bounds the miss volume (dedup
    // HITs only shrink it). Computed in defer mode only.
    let miss_est = if defer_land {
        present.iter().filter(|p| **p).count()
    } else {
        0
    };
    split_leg_log("present_set", leg_t);
    split_leg_log(
        &format!(
            "meta present={} defer={}",
            present.iter().filter(|p| **p).count(),
            defer_land
        ),
        std::time::Instant::now(),
    );
    leg_t = std::time::Instant::now();
    let (deferred, walked): (DeferredArena, Vec<Hash>) = if hash_threads <= 1 {
        let mut deferred = if defer_land {
            DeferredArena::with_page_estimate(miss_est)
        } else {
            DeferredArena::default()
        };
        let mut walked = vec![zero; page_count];
        for (slot, is_present) in present.iter().enumerate() {
            if !is_present {
                continue;
            }
            let page = pages.page_bytes(slot);
            if page.iter().all(|b| *b == 0) {
                walked[slot] = zero;
            } else {
                let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                body.extend_from_slice(page);
                if defer_land {
                    // The serial defer arm buffers like the pool's writer:
                    // the read-only index probe classifies (a HIT buffers
                    // nothing, as the streaming arm appends nothing); a
                    // duplicate MISS dedups at the land replay.
                    let hash = object_hash(CHUNK_TAG, &body);
                    if !store.contains(&hash) {
                        deferred.push(hash, None, Some(&body));
                    }
                    walked[slot] = hash;
                } else {
                    walked[slot] = store.write_record(CHUNK_TAG, &body)?;
                }
            }
        }
        (deferred, walked)
    } else {
        let buf =
            defer_land.then(|| Arc::new(Mutex::new(DeferredArena::with_page_estimate(miss_est))));
        let source = Arc::clone(pages) as Arc<dyn crate::memsnap::PageSource>;
        let ((), block_hashes) = crate::memsnap::hash_pool_live(
            hash_threads,
            store,
            source,
            buf.as_ref().map(Arc::clone),
            |sink| {
                let mut blk = BlockManifest {
                    name: FC_BLOCK_NAME.to_vec(),
                    used_length: mem_size,
                    page_hashes: Vec::new(),
                };
                sink.declare(&mut blk)?;
                // As in the file splits: the blocks slice exists for the inline
                // sink's in-place writes; the pool applies slots on the writer
                // thread instead. The zero check lives in the hasher now — a
                // zero page ships as a bare slot ref and collapses there.
                let scratch: &mut [BlockManifest] = &mut [];
                for (slot, is_present) in present.iter().enumerate() {
                    if *is_present {
                        sink.page_ref(scratch, 0, slot)?;
                    }
                }
                Ok(())
            },
        )?;
        if block_hashes.len() != 1 {
            return Err(corrupt("hash pool: expected exactly one firecracker block"));
        }
        let deferred = match &buf {
            Some(buf) => std::mem::take(
                &mut *buf
                    .lock()
                    .map_err(|_| corrupt("hash pool: defer-land buffer lock poisoned"))?,
            ),
            None => DeferredArena::default(),
        };
        (
            deferred,
            block_hashes.into_iter().next().expect("len checked"),
        )
    };
    split_leg_log("hash_walk", leg_t);
    split_leg_log(
        &format!(
            "walk_misses={} miss_bytes={}",
            deferred.stats().0,
            deferred.stats().1
        ),
        std::time::Instant::now(),
    );
    leg_t = std::time::Instant::now();

    // The assembly, sparse or dense (see split_present_pages): sparse
    // records only the present slots (non-zero runs + zero overrides);
    // dense starts from the parent's full map (which the knob-off arm
    // decodes below) and overlays the present slots.
    let recs = if let Some(pr) = parent_ref.as_ref().filter(|_| sparse) {
        let (nz_runs, hashes, z_runs) = runs_from_present_walked(&present, &walked, zero);
        assemble_split_sparse(mem_size, vmstate, fs_root, pr, nz_runs, hashes, z_runs)?
    } else {
        let parent_slots: Option<Vec<Hash>> = match parent {
            None => None,
            Some(ph) => {
                // The knob-off dense arm's full parent map, via the
                // resolver: a v3 parent decodes exactly as before, a v4
                // parent flattens its chain — the opt-out keeps working on
                // a running lineage and emits a self-contained dense v3.
                let pm = load_parent_manifest_layered(&*store, parent_layers, ph)?;
                if pm.version != MANIFEST_VERSION_FC {
                    return Err(CasError::InvalidInput(
                        "parent manifest is not a firecracker snapshot".into(),
                    ));
                }
                Some(
                    pm.blocks
                        .into_iter()
                        .next()
                        .expect("len checked")
                        .page_hashes,
                )
            }
        };
        let mut page_hashes = parent_slots.unwrap_or_else(|| vec![zero; page_count]);
        for (slot, is_present) in present.iter().enumerate() {
            if *is_present {
                page_hashes[slot] = walked[slot];
            }
        }
        assemble_split(mem_size, vmstate, fs_root, page_hashes)?
    };
    split_leg_log("assemble_hashes", leg_t);
    leg_t = std::time::Instant::now();
    if defer_land {
        split_leg_log("assemble_recs", leg_t);
        Ok(LiveSplit::Captured(DeferredSplit { recs, deferred }))
    } else {
        let landed = commit_records(store, &recs)?;
        split_leg_log("commit", leg_t);
        Ok(LiveSplit::Landed(landed))
    }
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

// SAFETY: the mapping is PROT_READ MAP_SHARED — no thread can mutate
// through it, and the VM is paused for the split's whole duration, so the
// bytes it exposes are immutable while the hash pool reads them from any
// thread. Otherwise a raw mmap address is a plain shared read-only buffer.
unsafe impl Send for LiveMapping {}
unsafe impl Sync for LiveMapping {}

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

/// The live split's whole page space: every region's mapping held for the
/// split's entire lifetime (NOT dropped per region as the walk goes) — the
/// hash pool's hasher threads read pages straight out of these mappings
/// (the p64 zero-copy feed: no per-page Vec on the hash path), which is
/// sound because the VM is paused and the mappings are PROT_READ. `bases`
/// is the cumulative per-region slot base (`bases[i]` = first slot of
/// region i, `bases[len]` = total pages), so slot → page is the same
/// cumulative-offset arithmetic the manifest's linear page space uses.
struct LivePages {
    maps: Vec<LiveMapping>,
    bases: Vec<usize>,
}

impl LivePages {
    fn map(memfd: &File, regions: &[LiveRegion]) -> Result<LivePages> {
        let mut maps = Vec::with_capacity(regions.len());
        let mut bases = Vec::with_capacity(regions.len() + 1);
        bases.push(0);
        for r in regions {
            maps.push(LiveMapping::map(memfd, r.file_off, r.len)?);
            bases.push(bases.last().expect("seeded") + (r.len / PAGE_SIZE) as usize);
        }
        Ok(LivePages { maps, bases })
    }

    /// One page's bytes, read in place from the mapping (no copy).
    fn page_bytes(&self, slot: usize) -> &[u8] {
        // bases is strictly increasing with bases[0] = 0: the last region
        // whose base is <= slot owns the slot.
        let r = self.bases.partition_point(|&b| b <= slot) - 1;
        self.maps[r].page(((slot - self.bases[r]) as u64) * PAGE_SIZE)
    }

    /// The present (mincore-resident) slot set, one bool per page, taken
    /// over LivePages' own mappings — the same page-cache view Firecracker's
    /// Diff fallback consults. Computed once up front so both hashing arms
    /// (and the pool's zero-copy feed) share one present set.
    fn present_set(&self) -> Result<Vec<bool>> {
        let mut present = vec![false; *self.bases.last().expect("regions")];
        for (r, map) in self.maps.iter().enumerate() {
            let n = self.bases[r + 1] - self.bases[r];
            let mut vec = vec![0u8; n];
            let res = unsafe { libc::mincore(map.addr.cast(), map.len, vec.as_mut_ptr()) };
            if res != 0 {
                return Err(CasError::Io(std::io::Error::last_os_error()));
            }
            for (i, resident) in vec.iter().enumerate() {
                if resident & 1 != 0 {
                    present[self.bases[r] + i] = true;
                }
            }
        }
        Ok(present)
    }
}

impl crate::memsnap::PageSource for LivePages {
    fn page(&self, slot: usize) -> &[u8] {
        self.page_bytes(slot)
    }
}

/// The per-region mincore residency vector (one byte per page, bit 0 =
/// resident), via a private RO MAP_SHARED mapping of the memfd — the
/// same page-cache view LivePages::present_set takes the split's present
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

// -- the dirty-bitmap contract: KVM's log as the present set --------------

/// Parse the `GET /vm/guest-dirty-log` JSON body and map its set bits to
/// the split's linear page space (the memfd/manifest space, which skips the
/// MMIO32 hole the GPAs do not). The correspondence: the vendored FC builds
/// guest RAM as ONE KVM slot per memfd region from the same arch region
/// list (vstate/memory.rs `dram_from_mmap_region`), so the JSON's slots,
/// sorted by GPA, pair with `regions` in memfd order — a pair whose sizes
/// disagree is a loud error, never a guess. See the contract on
/// split_firecracker_live_dirty.
pub(crate) fn dirty_log_present_set(
    body: &[u8],
    regions: &[LiveRegion],
    mem_size: u64,
) -> Result<Vec<bool>> {
    #[derive(serde::Deserialize)]
    struct Slot {
        slot_id: u32,
        base_gpa: u64,
        size: u64,
        bitmap_hex: String,
    }
    #[derive(serde::Deserialize)]
    struct Log {
        slots: Vec<Slot>,
        page_size: usize,
    }

    let log: Log = serde_json::from_slice(body).map_err(|e| {
        CasError::InvalidInput(format!("dirty log: not the guest-dirty-log JSON: {e}"))
    })?;
    if log.page_size != PAGE_SIZE as usize {
        return Err(CasError::InvalidInput(format!(
            "dirty log: page_size {} is not {PAGE_SIZE}",
            log.page_size
        )));
    }
    let mut slots = log.slots;
    slots.sort_by_key(|s| s.base_gpa);
    if slots.len() != regions.len() {
        return Err(CasError::InvalidInput(format!(
            "dirty log: {} slots for {} guest-RAM regions — not the one-slot-per-region shape",
            slots.len(),
            regions.len()
        )));
    }

    let mut present = vec![false; (mem_size / PAGE_SIZE) as usize];
    let mut base = 0usize; // this region's first slot in the manifest's space
    for (slot, region) in slots.iter().zip(regions) {
        let slot_pages = (slot.size / PAGE_SIZE) as usize;
        if slot.base_gpa % PAGE_SIZE != 0
            || slot.size % PAGE_SIZE != 0
            || slot.size != region.len
        {
            return Err(CasError::InvalidInput(format!(
                "dirty log: slot {} GPA range [{:#x}, {:#x}) does not pair with the \
                 {:#x}-byte guest-RAM region at memfd offset {:#x}",
                slot.slot_id,
                slot.base_gpa,
                slot.base_gpa + slot.size,
                region.len,
                region.file_off
            )));
        }
        let bitmap = crate::dax_dirty::decode_hex_words(&slot.bitmap_hex).map_err(|e| {
            CasError::InvalidInput(format!(
                "dirty log: slot {}: {e}",
                slot.slot_id
            ))
        })?;
        if bitmap.len() != slot_pages.div_ceil(64) {
            return Err(CasError::InvalidInput(format!(
                "dirty log: slot {} bitmap is {} words for {slot_pages} pages",
                slot.slot_id,
                bitmap.len()
            )));
        }
        for (word_i, word) in bitmap.iter().enumerate() {
            let mut w = *word;
            while w != 0 {
                let page = word_i * 64 + w.trailing_zeros() as usize;
                w &= w - 1;
                if page >= slot_pages {
                    return Err(CasError::InvalidInput(format!(
                        "dirty log: slot {} names page {page} past its own {slot_pages}",
                        slot.slot_id
                    )));
                }
                present[base + page] = true;
            }
        }
        base += slot_pages;
    }
    debug_assert_eq!(base, present.len());
    Ok(present)
}


/// The live (no-file) split, the p46 spike's page source for
/// split_present_pages_live: guest RAM read directly from a paused
/// Firecracker's `guest_mem` memfd (mmap READ-ONLY MAP_SHARED at each
/// region's file offset; present = mincore-resident on those mappings)
/// instead of pread of a Diff mem file Firecracker wrote to disk
/// (present = SEEK_DATA extents). `memfd` is the brokered fd — an
/// ancestor of both processes (the adapter) pidfd_open+pidfd_getfd'd it
/// under yama ptrace_scope=1 and passed it down; `regions` came from
/// parse_guest_mem_maps. Everything else — validation, inheritance,
/// zero-collapse, commit — is the incremental split verbatim.
///
/// On the hash-pool path (`--hash-threads >= 2`, p64) the feed is
/// zero-copy end to end: the walk sends one 24-byte slot reference per
/// present page (no page bytes cross a channel), the hashers read the
/// bytes straight out of the shared mappings and hash them in place, and
/// only dedup MISSES — classified against the store's key set snapshotted
/// at split start — are copied into a chunk body at all.
///
/// One caveat that matters for equivalence: mincore residency is the
/// page-cache residency of the memfd, a SUPERSET of KVM's dirty bitmap
/// (a page faulted in but not dirtied is resident-but-clean), so a live
/// split against a parent hashes a superset of the Diff's pages. That is
/// content-correct — same chunks or fresher ones — and identical when
/// the live split carries no parent (the full form): absent slots read
/// as zero, exactly the file walk's holes.
///
/// `defer_land` (the --defer-land mode) returns LiveSplit::Captured
/// instead of committing: the capture mutates the store not at all, the
/// manifest hash is already final, and the guest mappings are dropped
/// before this function returns — the VM can resume while the caller
/// holds the capture; DeferredSplit::land finishes the checkpoint.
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
    defer_land: bool,
) -> Result<LiveSplit> {
    split_firecracker_live_layered(
        memfd,
        regions,
        mem_size,
        vmstate,
        fs_root,
        store,
        hash_threads,
        parent,
        defer_land,
        &[],
    )
}

/// `split_firecracker_live` with optional read-only parent memory layers
/// (nearest-first after `store`, which remains the sole writer). The
/// capture/land boundary is unchanged: a deferred capture only reads parent
/// manifests and buffers misses; `DeferredSplit::land` writes only `store`.
#[allow(clippy::too_many_arguments)] // the split-family signature shape
pub fn split_firecracker_live_layered(
    memfd: &File,
    regions: &[LiveRegion],
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
    defer_land: bool,
    parent_layers: &[MemStore],
) -> Result<LiveSplit> {
    crate::memserve::ensure_read_only_parent_layers(parent_layers)?;
    let tiled: u64 = regions.iter().map(|r| r.len).sum();
    if tiled != mem_size || regions.iter().any(|r| r.file_off >= mem_size) {
        return Err(CasError::InvalidInput(format!(
            "live regions tile {tiled:#x} bytes, expected the declared mem_size {mem_size:#x}"
        )));
    }
    let map_t = std::time::Instant::now();
    let pages = Arc::new(LivePages::map(memfd, regions)?);
    split_leg_log("map_guest_mem", map_t);
    let out = split_present_pages_live(
        mem_size,
        vmstate,
        fs_root,
        store,
        hash_threads,
        parent,
        parent_layers,
        &pages,
        None,
        defer_land,
        fc_sparse_enabled(),
    )?;
    // The guest mappings end with the capture: everything a Captured holds
    // is an owned copy, so the VM is free to resume here.
    drop(pages);
    Ok(out)
}

/// The dirty-bitmap-contract variant of the live split: `dirty_log` is the
/// JSON body of the vendored FC's `GET /vm/guest-dirty-log` (fetch-and-clear
/// per-slot KVM dirty bitmaps; the adapter fetches it inside the pause and
/// hands the saved body down). The present set is the bitmaps' set bits
/// mapped GPA→page-slot through the SAME region tiling the mincore census
/// walks — everything else (parent inheritance, zero-collapse, commit) is
/// the live split verbatim.
///
/// Correctness contract: the bitmap must be a SUPERSET of the pages whose
/// content changed since the parent snapshot, and a superset is always
/// content-correct — a bit naming a clean page just hashes it fresh into
/// the chunk it already dedups to. KVM's log alone provides that superset
/// ONLY for vCPU-written pages; since the leg-C LOG_SHMFD union the
/// vendored FC's GET /vm/guest-dirty-log also ORs in the vhost-user-fs
/// backend's dirty log (FUSE data fills, used-ring updates), closing the
/// measured stale-restore class on the fs arm. The converse is NOT
/// tolerated: a bitmap missing a changed page silently inherits a stale
/// chunk, so every structural mismatch (unknown field, wrong page size, a
/// slot outside the tiling, a mis-sized bitmap) fails loudly, never
/// guesses.
///
/// `defer_land` is the live split's two-phase form (see
/// split_firecracker_live): capture-only, LiveSplit::Captured, mappings
/// dropped before return.
#[allow(clippy::too_many_arguments)] // the split-family signature shape
pub fn split_firecracker_live_dirty(
    memfd: &File,
    regions: &[LiveRegion],
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
    dirty_log: &[u8],
    defer_land: bool,
) -> Result<LiveSplit> {
    split_firecracker_live_dirty_layered(
        memfd,
        regions,
        mem_size,
        vmstate,
        fs_root,
        store,
        hash_threads,
        parent,
        dirty_log,
        defer_land,
        &[],
    )
}

/// `split_firecracker_live_dirty` with optional read-only parent layers;
/// the dirty present-set contract and deferred-land ownership are unchanged.
#[allow(clippy::too_many_arguments)] // the split-family signature shape
pub fn split_firecracker_live_dirty_layered(
    memfd: &File,
    regions: &[LiveRegion],
    mem_size: u64,
    vmstate: &[u8],
    fs_root: Hash,
    store: &mut MemStore,
    hash_threads: usize,
    parent: Option<&Hash>,
    dirty_log: &[u8],
    defer_land: bool,
    parent_layers: &[MemStore],
) -> Result<LiveSplit> {
    crate::memserve::ensure_read_only_parent_layers(parent_layers)?;
    let tiled: u64 = regions.iter().map(|r| r.len).sum();
    if tiled != mem_size || regions.iter().any(|r| r.file_off >= mem_size) {
        return Err(CasError::InvalidInput(format!(
            "live regions tile {tiled:#x} bytes, expected the declared mem_size {mem_size:#x}"
        )));
    }
    let present = dirty_log_present_set(dirty_log, regions, mem_size)?;
    let pages = Arc::new(LivePages::map(memfd, regions)?);
    let out = split_present_pages_live(
        mem_size,
        vmstate,
        fs_root,
        store,
        hash_threads,
        parent,
        parent_layers,
        &pages,
        Some(present),
        defer_land,
        fc_sparse_enabled(),
    )?;
    // As in split_firecracker_live: the guest mappings end with the
    // capture; a Captured holds only owned copies.
    drop(pages);
    Ok(out)
}

/// Regenerate a mem file from a Firecracker manifest: `set_len` to the
/// recorded size (fresh pages are zero, matching the zero slots and the
/// original file's holes/zeros) and write every non-zero chunk's payload
/// at its page offset — zero slots stay holes. Byte-equivalence: reading
/// the regenerated file yields the original's bytes. A v4 sparse manifest
/// resolves through its parent chain first (a dense decoder would refuse
/// it, and must).
pub fn join_firecracker(store: &MemStore, manifest: &Hash, out: &std::fs::File) -> Result<()> {
    join_firecracker_layered(store, manifest, out, &[])
}

/// `join_firecracker` resolving the manifest chain and chunks nearest-first
/// through `store` and optional read-only parent layers.
pub fn join_firecracker_layered(
    store: &MemStore,
    manifest: &Hash,
    out: &std::fs::File,
    parent_layers: &[MemStore],
) -> Result<()> {
    crate::memserve::ensure_read_only_parent_layers(parent_layers)?;
    let m = load_parent_manifest_layered(store, parent_layers, manifest)?;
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
            let chunk = if parent_layers.is_empty() {
                store.read_record(CHUNK_TAG, h)?
            } else {
                crate::memserve::read_memory_record_layered(
                    store,
                    parent_layers,
                    CHUNK_TAG,
                    h,
                )?
            };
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
        fc_memfd_named(c"guest_mem", pages, writes, punched)
    }

    /// `fc_memfd` under another memfd name: tests that hold their mappings
    /// for longer than the p56 census test's 500 ms sibling-retry window
    /// (its parse matches the exact `/memfd:guest_mem (deleted)` pathname)
    /// must not present a second guest_mem inode to it.
    fn fc_memfd_named(
        name: &std::ffi::CStr,
        pages: u64,
        writes: &[(u64, u8)],
        punched: &[u64],
    ) -> File {
        // MFD_ALLOW_SEALING (0x2) — without it F_ADD_SEALS is EPERM; FC's
        // MemfdOptions::allow_sealing sets the same flag.
        const MFD_ALLOW_SEALING: u32 = 0x2;
        let fd = unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), MFD_ALLOW_SEALING) };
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
            false,
        )
        .expect("live split")
        .unwrap_landed()
    }

    /// The headline equivalence: the live (memfd) split and the file split
    /// of the same content produce the IDENTICAL manifest — full form,
    /// incremental-unchanged (its RESOLVED dense form equals the full), and
    /// incremental-with-dirt (holes present in the parent, novel/dedup/zero
    /// pages present now). With the sparse knob on (the default) the Diff
    /// manifests are v4: byte-comparisons hold between same-shape captures
    /// (live vs file), while a Diff vs its full compares RESOLVED-dense.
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
        // file's holes are zeros, one manifest (fulls stay dense v3).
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

        // incremental-unchanged (sparse on): a v4 Diff over the full — its
        // body is NOT the full's bytes (it names only its present slots),
        // but the resolved dense form must equal the full exactly.
        let m_inc_unchanged = split_live(dir.path(), &memfd, pages, Some(&m_file_full), 1);
        assert_ne!(
            m_inc_unchanged, m_file_full,
            "sparse Diff v4 bytes differ from the dense v3 full by construction"
        );
        {
            let mem = MemStore::open(dir.path()).expect("open");
            let resolved = crate::memsnap::load_manifest(&mem, &m_inc_unchanged).expect("resolve");
            let full = crate::memsnap::load_manifest(&mem, &m_file_full).expect("decode full");
            assert_eq!(
                resolved, full,
                "incremental-unchanged resolves to the full's exact dense page map"
            );
            // the head says what it is: v4, depth 1, parent = the full
            let head = crate::memsnap::manifest_head(&mem, &m_inc_unchanged).expect("head");
            assert_eq!(head.version, MANIFEST_VERSION_FC_SPARSE);
            assert_eq!(head.depth, 1);
            assert_eq!(head.parent, Some(m_file_full));
        }

        // incremental-with-dirt: a fresh memfd with the same base content
        // plus novel/zero-dirtied pages — the Diff file's dirty set is the
        // memfd's still-resident set; the two paths see the same present
        // pages, so one manifest (byte-for-byte: same parent, same depth).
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
        // The sparse form exposes a present-set difference the dense form
        // used to collapse: the zero-dirtied page is RESIDENT in the memfd
        // (mincore → present → a zero-OVERRIDE run) but reads as a
        // SEEK_DATA hole in the written-zero file (absent → inherit). The
        // bodies may therefore differ; the resolved CONTENT may not.
        {
            let mem = MemStore::open(dir.path()).expect("open");
            let live = crate::memsnap::load_manifest(&mem, &m_live_inc).expect("resolve live");
            let file = crate::memsnap::load_manifest(&mem, &m_file_inc).expect("resolve file");
            assert_eq!(live, file, "live and file Diff resolves agree slot for slot");
            let lhead = crate::memsnap::manifest_head(&mem, &m_live_inc).expect("head");
            let fhead = crate::memsnap::manifest_head(&mem, &m_file_inc).expect("head");
            assert_eq!(lhead.version, MANIFEST_VERSION_FC_SPARSE);
            assert_eq!(fhead.version, MANIFEST_VERSION_FC_SPARSE);
            assert_eq!(
                (lhead.depth, lhead.parent.as_ref()),
                (fhead.depth, fhead.parent.as_ref()),
                "same parent, same depth"
            );
        }

        // Slot-level sanity through the RESOLVER (a v4 body is not dense-
        // decodable): the novel page over a hole is not its parent's (zero)
        // entry; the zero-dirtied page IS the zero chunk; the punched hole
        // inherits zero as before. And the DEDUP-HIT slot (0: present in
        // the memfd with its parent content, absent in the Diff FILE) is
        // RECORDED in the live body — never masquerading as absent — while
        // both bodies resolve to the same map.
        let mem = MemStore::open(dir.path()).expect("reopen");
        let child = crate::memsnap::load_manifest(&mem, &m_live_inc).expect("resolve child");
        let parent = crate::memsnap::load_manifest(&mem, &m_file_full).expect("resolve parent");
        assert_ne!(
            child.blocks[0].page_hashes[20], parent.blocks[0].page_hashes[20],
            "novel page over a hole"
        );
        assert_eq!(
            child.blocks[0].page_hashes[2],
            zero_chunk_hash(),
            "zero-dirtied page is the zero chunk"
        );
        assert_eq!(
            child.blocks[0].page_hashes[31],
            zero_chunk_hash(),
            "absent hole inherits the parent's zero"
        );
        assert_eq!(
            child.blocks[0].page_hashes[0], parent.blocks[0].page_hashes[0],
            "the dedup-hit slot resolves to the parent's chunk"
        );
        {
            let body = mem.read_record(MMAN_TAG, &m_live_inc).expect("v4 body");
            let sp = crate::memsnap::decode_sparse_manifest(&body).expect("decode v4");
            let covered = |slot: u64, runs: &[crate::memsnap::SparseRun]| {
                runs.iter().any(|r| slot >= r.start && slot < r.start + r.len)
            };
            assert!(
                covered(0, &sp.block.nonzero_runs),
                "the dedup-hit slot must be RECORDED, not absent"
            );
            assert!(
                !covered(31, &sp.block.nonzero_runs) && !covered(31, &sp.block.zero_runs),
                "the punched hole stays absent (inherits)"
            );
            assert!(
                !covered(20, &sp.block.zero_runs) && covered(20, &sp.block.nonzero_runs),
                "the novel slot is non-zero, not a zero override"
            );
        }

        // The knob-off arm (AGENTVFS_MEM_SPARSE=0/off/false): the legacy
        // dense Diff path. incremental-UNCHANGED stays byte-identical to
        // the full (the pre-v4 byte-oracle), and incremental-with-dirt is
        // still live==file. Driven through the internal `sparse` flag — no
        // env mutation under the parallel harness.
        let dense_unchanged = {
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_present_pages_live(
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                Some(&m_file_full),
                &[],
                &Arc::new(LivePages::map(&memfd, &regions(pages)).expect("map")),
                None,
                false,
                false, // sparse OFF: the legacy dense Diff
            )
            .expect("dense live split")
            .unwrap_landed()
        };
        assert_eq!(
            dense_unchanged, m_file_full,
            "knob-off: incremental-unchanged is byte-identical to the full (the legacy oracle)"
        );
        let dense_live = {
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_present_pages_live(
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                Some(&m_file_full),
                &[],
                &Arc::new(
                    LivePages::map(&fc_memfd(pages, &dirty_writes, &[]), &regions(pages))
                        .expect("map"),
                ),
                None,
                false,
                false, // sparse OFF
            )
            .expect("dense live split")
            .unwrap_landed()
        };
        let dense_file = {
            let f = std::fs::File::open(&path2).expect("open diff file");
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_present_pages(
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                Some(&m_file_full),
                &[],
                false, // sparse OFF
                |visit| walk_present_pages(&f, pages * PAGE_SIZE, visit),
            )
            .expect("dense file split")
        };
        assert_eq!(dense_live, dense_file, "knob-off: live == file, dense");
        // ...and the dense Diff's bytes equal the sparse Diff's RESOLVED
        // form re-encoded — one memory content, one dense map.
        {
            let mem = MemStore::open(dir.path()).expect("open");
            let resolved = crate::memsnap::load_manifest(&mem, &m_live_inc).expect("resolve");
            assert_eq!(
                crate::memsnap::encode_manifest(&resolved).unwrap(),
                mem.read_record(MMAN_TAG, &dense_live).expect("dense mman"),
                "sparse Diff resolves to exactly the dense Diff's map"
            );
        }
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
                &memfd, &short, pages * PAGE_SIZE, VMSTATE, fs_root(), &mut mem, 1, None, false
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
                Some(&bogus),
                false
            )
            .is_err(),
            "absent parent must fail"
        );
    }

    /// p64: the zero-copy pool feed against a store that already holds
    /// every page's chunk (the incremental-unchanged shape, the worst HIT
    /// case). The manifest must be byte-identical across every pool width
    /// AND across sequential re-splits whose mincore present sets differ
    /// (each split's reads cache more hole pages) — and a re-split must
    /// append NOTHING: full dedup, zero mem.pack growth.
    #[test]
    fn live_split_pool_widths_are_stable_and_dedup_appends_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_store(dir.path());
        let pages = 96u64;
        // novel fills, one big duplicate class, present zeros, never-written
        // holes, and a punched slot — every page shape the feed classifies.
        let writes: Vec<(u64, u8)> = (0..pages)
            .filter_map(|p| match p % 5 {
                0 => Some((p, (p % 7 + 1) as u8)),
                1 => Some((p, 0x40)),
                3 => Some((p, 0x00)),
                _ => None,
            })
            .collect();
        let punched = vec![5u64];
        let memfd = fc_memfd(pages, &writes, &punched);
        let mut mem = MemStore::open(dir.path()).expect("open");
        let mut first = None;
        for (i, width) in [1usize, 2, 3, 5, 8].into_iter().enumerate() {
            let len_before = mem.mem_len();
            let h = split_firecracker_live(
                &memfd,
                &regions(pages),
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                width,
                None,
                false,
            )
            .expect("live split")
            .unwrap_landed();
            match first {
                None => first = Some(h),
                Some(f) => assert_eq!(h, f, "width {width}: manifest must be byte-identical"),
            }
            if i > 0 {
                assert_eq!(
                    mem.mem_len(),
                    len_before,
                    "re-split {i} (width {width}) must append nothing: every chunk, \
                     the mtail and the mman are already in the store"
                );
            }
        }
    }

    /// p64: chunks stored through the zero-copy path are byte-intact — the
    /// joined mem file equals the memfd's own bytes (punched holes read as
    /// zeros in both).
    #[test]
    fn live_split_zero_copy_chunks_round_trip_through_join() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_store(dir.path());
        let pages = 64u64;
        // slots on both sides of the region-1 boundary (3/4 of 64 = 48)
        let writes: Vec<(u64, u8)> =
            vec![(0, 0x11), (5, 0x55), (47, 0x77), (48, 0x88), (63, 0xEE), (20, 0xD4)];
        let punched = vec![5u64];
        let memfd = fc_memfd(pages, &writes, &punched);
        let h = split_live(dir.path(), &memfd, pages, None, 4); // the pool path

        let out = std::fs::File::create(dir.path().join("joined.mem")).expect("create joined");
        let mem = MemStore::open(dir.path()).expect("reopen");
        join_firecracker(&mem, &h, &out).expect("join");
        let joined = std::fs::read(dir.path().join("joined.mem")).expect("read joined");
        let mut expect = vec![0u8; (pages * PAGE_SIZE) as usize];
        for (slot, fill) in &writes {
            if punched.contains(slot) {
                continue; // punched back out: reads as zero
            }
            expect[(slot * PAGE_SIZE) as usize..][..PAGE_SIZE as usize]
                .fill(*fill);
        }
        assert_eq!(joined.len(), expect.len());
        assert_eq!(joined, expect, "joined file must equal the memfd's bytes");
    }

    /// --defer-land: the capture mutates the store NOT AT ALL (mem_len
    /// frozen) yet its mhash is already the synchronous split's final
    /// hash; land then replays into the SAME open store and the landed
    /// manifest reads back byte-intact — on both hashing arms (the serial
    /// arm buffers too).
    #[test]
    fn defer_land_capture_lands_the_same_manifest() {
        let pages = 64u64;
        // slots on both sides of the region boundary (3/4 of 64 = 48)
        let writes: Vec<(u64, u8)> =
            vec![(0, 0x11), (5, 0x55), (47, 0x77), (48, 0x88), (63, 0xEE), (20, 0xD4)];
        let memfd = fc_memfd(pages, &writes, &[]);
        for threads in [1usize, 4] {
            // the synchronous oracle, its own store
            let d1 = tempfile::tempdir().expect("tempdir");
            init_store(d1.path());
            let mut mem = MemStore::open(d1.path()).expect("open");
            let h_sync = split_firecracker_live(
                &memfd,
                &regions(pages),
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                threads,
                None,
                false,
            )
            .expect("sync split")
            .unwrap_landed();

            let d2 = tempfile::tempdir().expect("tempdir");
            init_store(d2.path());
            let mut mem2 = MemStore::open(d2.path()).expect("open");
            let before = mem2.mem_len();
            let capture = match split_firecracker_live(
                &memfd,
                &regions(pages),
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem2,
                threads,
                None,
                true,
            )
            .expect("deferred capture")
            {
                LiveSplit::Captured(c) => c,
                LiveSplit::Landed(_) => panic!("defer_land = true must capture"),
            };
            assert_eq!(
                capture.mhash(),
                h_sync,
                "threads {threads}: the captured mhash is final before land"
            );
            assert_eq!(
                mem2.mem_len(),
                before,
                "threads {threads}: the capture must not grow mem.pack"
            );
            let h_landed = capture.land(&mut mem2).expect("land");
            assert_eq!(h_landed, h_sync, "threads {threads}: land returns the capture's mhash");
            // and the landed store reads the snapshot back byte-intact
            let out = std::fs::File::create(d2.path().join("joined.mem")).expect("create joined");
            join_firecracker(&mem2, &h_landed, &out).expect("join");
            let joined = std::fs::read(d2.path().join("joined.mem")).expect("read joined");
            let mut expect = vec![0u8; (pages * PAGE_SIZE) as usize];
            for (slot, fill) in &writes {
                expect[(slot * PAGE_SIZE) as usize..][..PAGE_SIZE as usize].fill(*fill);
            }
            assert_eq!(joined, expect, "threads {threads}: joined file must equal the memfd's bytes");
        }
    }

    /// The capture→land window's sibling-writer case (the fanout shape
    /// p70's append epoch exists for): a second writer lands one of the
    /// capture's MISS chunks — plus an unrelated record that shifts the
    /// file end — between capture and land. Land must resync past the
    /// sibling's records, its dedup re-check must NOT double-append the
    /// shared chunk, and the sibling's bytes must survive intact.
    #[test]
    fn defer_land_replay_dedups_a_sibling_append() {
        let pages = 64u64;
        let writes: Vec<(u64, u8)> = vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE)];
        let memfd = fc_memfd(pages, &writes, &[]);
        let capture = |dir: &std::path::Path| {
            let mut mem = MemStore::open(dir).expect("open");
            let c = match split_firecracker_live(
                &memfd,
                &regions(pages),
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                4,
                None,
                true,
            )
            .expect("deferred capture")
            {
                LiveSplit::Captured(c) => c,
                LiveSplit::Landed(_) => panic!("defer_land = true must capture"),
            };
            (mem, c)
        };
        // dir_a sees a sibling write in the window; dir_b is the no-sibling
        // reference run of the same content.
        let dir_a = tempfile::tempdir().expect("tempdir");
        init_store(dir_a.path());
        let (mut mem_a, cap_a) = capture(dir_a.path());
        let dir_b = tempfile::tempdir().expect("tempdir");
        init_store(dir_b.path());
        let (mut mem_b, cap_b) = capture(dir_b.path());
        assert_eq!(cap_a.mhash(), cap_b.mhash(), "same content, one capture hash");

        // The sibling: a second handle on dir_a's store appends the
        // capture's 0x55 chunk (a buffered MISS) and an unrelated record,
        // and commits — moving mem.pack's end past our stale cursor.
        let mut body55 = PAGE_SIZE.to_le_bytes().to_vec();
        body55.extend_from_slice(&[0x55u8; PAGE_SIZE as usize]);
        let mut sibling = MemStore::open(dir_a.path()).expect("sibling open");
        let h55 = sibling.write_record(CHUNK_TAG, &body55).expect("sibling chunk");
        let unrel_before = sibling.mem_len();
        let h_unrel = sibling
            .write_record(CHUNK_TAG, b"sibling-unrelated")
            .expect("sibling unrelated");
        let unrel_size = sibling.mem_len() - unrel_before;
        sibling.commit().expect("sibling commit");
        drop(sibling);

        let h_a = cap_a.land(&mut mem_a).expect("land with sibling");
        let h_b = cap_b.land(&mut mem_b).expect("land reference");
        assert_eq!(h_a, h_b, "the sibling's identical chunk does not change the manifest");
        assert_eq!(
            mem_a.mem_len(),
            mem_b.mem_len() + unrel_size,
            "land must resync past the sibling's records and not double-append the shared chunk"
        );
        // The on-disk state is consistent for a fresh reader: the sibling's
        // records (their envelopes harvested at the epoch resync) and the
        // landed snapshot alike.
        let check = MemStore::open(dir_a.path()).expect("reopen");
        assert_eq!(check.read_record(CHUNK_TAG, &h55).expect("h55"), body55);
        assert_eq!(
            check.read_record(CHUNK_TAG, &h_unrel).expect("unrelated"),
            b"sibling-unrelated",
            "the sibling's record must survive our land intact"
        );
        let out = std::fs::File::create(dir_a.path().join("joined.mem")).expect("create joined");
        join_firecracker(&check, &h_a, &out).expect("join");
        let joined = std::fs::read(dir_a.path().join("joined.mem")).expect("read joined");
        let mut expect = vec![0u8; (pages * PAGE_SIZE) as usize];
        for (slot, fill) in &writes {
            expect[(slot * PAGE_SIZE) as usize..][..PAGE_SIZE as usize].fill(*fill);
        }
        assert_eq!(joined, expect, "joined file must equal the memfd's bytes");
    }

    /// The sparse v4 chain under --defer-land: a Diff capture whose parent
    /// is a v4 Diff. The capture's mhash is final before land (sync and
    /// defer agree byte-for-byte), land promotes only at LANDED (the store
    /// stays untouched before it), and the landed chain resolves + joins
    /// byte-intact across BOTH links.
    #[test]
    fn sparse_v4_defer_land_chain_matches_the_sync_split() {
        let pages = 64u64;
        let base: Vec<(u64, u8)> = vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE)];
        let dirt1: Vec<(u64, u8)> = vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE), (20, 0xD4)];
        let dirt2: Vec<(u64, u8)> = vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE), (30, 0x77), (20, 0x00)];
        let nm = c"v4-defer-chain";
        let memfd0 = fc_memfd_named(nm, pages, &base, &[]);
        let memfd1 = fc_memfd_named(nm, pages, &dirt1, &[]);
        let memfd2 = fc_memfd_named(nm, pages, &dirt2, &[]);

        let dir_s = tempfile::tempdir().expect("tempdir");
        init_store(dir_s.path());
        let h0 = split_live(dir_s.path(), &memfd0, pages, None, 4);
        let h1 = split_live(dir_s.path(), &memfd1, pages, Some(&h0), 4);
        let h2_sync = split_live(dir_s.path(), &memfd2, pages, Some(&h1), 4);

        // The defer arm over the SAME two-link chain: capture c2 without
        // touching the store, land it, hashes identical to sync. Every
        // step opens its OWN handle (a stale outer index would not see the
        // previous step's commit).
        let dir_d = tempfile::tempdir().expect("tempdir");
        init_store(dir_d.path());
        let h0d = split_live(dir_d.path(), &memfd0, pages, None, 4);
        let h1d = split_live(dir_d.path(), &memfd1, pages, Some(&h0d), 4);
        assert_eq!(h0d, h0);
        assert_eq!(h1d, h1);
        let before = MemStore::open(dir_d.path()).expect("open").mem_len();
        let mut mem = MemStore::open(dir_d.path()).expect("open");
        let capture = match split_firecracker_live(
            &memfd2,
            &regions(pages),
            pages * PAGE_SIZE,
            VMSTATE,
            fs_root(),
            &mut mem,
            4,
            Some(&h1d),
            true, // defer
        )
        .expect("deferred capture")
        {
            LiveSplit::Captured(c) => c,
            LiveSplit::Landed(_) => panic!("defer_land = true must capture"),
        };
        assert_eq!(
            capture.mhash(),
            h2_sync,
            "the v4 capture's mhash is final before land"
        );
        assert_eq!(
            MemStore::open(dir_d.path()).expect("open").mem_len(),
            before,
            "the capture must not grow mem.pack"
        );
        let h2d = capture.land(&mut mem).expect("land");
        assert_eq!(h2d, h2_sync);

        // The landed two-link chain resolves and joins byte-intact.
        let mem = MemStore::open(dir_d.path()).expect("reopen");
        let m = crate::memsnap::load_manifest(&mem, &h2d).expect("resolve chain");
        let expected30 = crate::hash::object_hash_parts(
            CHUNK_TAG,
            &PAGE_SIZE.to_le_bytes(),
            &[0x77; PAGE_SIZE as usize],
        );
        assert_eq!(
            m.blocks[0].page_hashes[30], expected30,
            "the grandchild's novel slot carries its own nonzero page, not an inherited slot"
        );
        let out = std::fs::File::create(dir_d.path().join("joined.mem")).expect("create");
        join_firecracker(&mem, &h2d, &out).expect("join");
        let joined = std::fs::read(dir_d.path().join("joined.mem")).expect("read");
        let mut expect = vec![0u8; (pages * PAGE_SIZE) as usize];
        for (slot, fill) in &dirt2 {
            expect[(slot * PAGE_SIZE) as usize..][..PAGE_SIZE as usize].fill(*fill);
        }
        assert_eq!(joined, expect, "the landed chain joins to the newest content");
    }

    /// The knob-off arm (AGENTVFS_MEM_SPARSE=0) stays usable on a RUNNING
    /// v4 lineage: a dense Diff over a v4 parent resolves the chain and
    /// emits a SELF-CONTAINED dense v3 — content equal to the merged full,
    /// depth reset to 0, no parent linkage. Both the file and the live
    /// (memfd) split arms.
    #[test]
    fn knob_off_dense_diff_flattens_a_v4_parent() {
        let pages = 64u64;
        let base: Vec<(u64, u8)> = vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE)];
        let dirt1: Vec<(u64, u8)> =
            vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE), (20, 0xD4)];
        let dirt2: Vec<(u64, u8)> =
            vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE), (30, 0x77), (20, 0x00)];
        let merged: Vec<(u64, u8)> =
            vec![(0, 0x11), (5, 0x55), (48, 0x88), (63, 0xEE), (30, 0x77), (20, 0x00)];
        let memfd0 = fc_memfd(pages, &base, &[]);
        let memfd1 = fc_memfd(pages, &dirt1, &[]);
        let memfd2 = fc_memfd(pages, &dirt2, &[]);
        let memfd_merged = fc_memfd(pages, &merged, &[]);

        let dir = tempfile::tempdir().expect("tempdir");
        init_store(dir.path());
        let h0 = split_live(dir.path(), &memfd0, pages, None, 4);
        // Sparse v4 child (the default public path).
        let h1 = split_live(dir.path(), &memfd1, pages, Some(&h0), 4);
        {
            let mem = MemStore::open(dir.path()).expect("open");
            let head = crate::memsnap::manifest_head(&mem, &h1).expect("head");
            assert_eq!(head.version, MANIFEST_VERSION_FC_SPARSE);
            assert_eq!(head.depth, 1);
        }

        // Knob-off dense grandchild over the v4 parent — FILE arm.
        let h2_file = {
            // A sparse mem FILE with exactly the dirt2 extents (slot 20's
            // written zeros may present as data or hole — the dense form
            // collapses either way, see the knob-off oracle below).
            let f = std::fs::File::create(dir.path().join("mem-knoboff-d2"))
                .expect("create diff");
            f.set_len(pages * PAGE_SIZE).expect("set_len");
            for (slot, fill) in &dirt2 {
                use std::os::unix::fs::FileExt;
                f.write_all_at(&[*fill; PAGE_SIZE as usize], slot * PAGE_SIZE)
                    .expect("write");
            }
            let f = std::fs::File::open(dir.path().join("mem-knoboff-d2")).expect("open diff");
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_present_pages(
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                Some(&h1),
                &[],
                false, // sparse OFF: the dense flatten
                |visit| walk_present_pages(&f, pages * PAGE_SIZE, visit),
            )
            .expect("dense file Diff over v4")
        };
        // ... and the LIVE arm, same shape.
        let h2_live = {
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_present_pages_live(
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                4,
                Some(&h1),
                &[],
                &Arc::new(LivePages::map(&memfd2, &regions(pages)).expect("map")),
                None,
                false,
                false, // sparse OFF
            )
            .expect("dense live Diff over v4")
            .unwrap_landed()
        };

        // Both are self-contained dense v3: depth 0, no parent — the chain
        // is CUT, and a load needs no resolver walk.
        for (name, h) in [("file", h2_file), ("live", h2_live)] {
            let mem = MemStore::open(dir.path()).expect("open");
            let head = crate::memsnap::manifest_head(&mem, &h).expect("head");
            assert_eq!(head.version, MANIFEST_VERSION_FC, "{name}: dense v3");
            assert_eq!(head.depth, 0, "{name}: depth reset");
            assert_eq!(head.parent, None, "{name}: no parent linkage");
            let m = crate::memsnap::load_manifest(&mem, &h).expect("load");
            assert_eq!(
                m.blocks[0].page_hashes[20],
                zero_chunk_hash(),
                "{name}: the zero-dirtied slot is the zero chunk"
            );
            assert_ne!(
                m.blocks[0].page_hashes[30],
                zero_chunk_hash(),
                "{name}: the novel slot carries its chunk"
            );
        }
        assert_eq!(h2_file, h2_live, "the two arms flatten identically");

        // Content: the dense flatten equals the FULL split of the merged
        // contents (a self-contained manifest of the same memory).
        let h_merged = split_live(dir.path(), &memfd_merged, pages, None, 4);
        {
            let mem = MemStore::open(dir.path()).expect("open");
            let m_flat = crate::memsnap::load_manifest(&mem, &h2_file).expect("load flatten");
            let m_full = crate::memsnap::load_manifest(&mem, &h_merged).expect("load merged full");
            assert_eq!(
                m_flat.blocks[0].page_hashes, m_full.blocks[0].page_hashes,
                "dense flatten == full(merged contents)"
            );
        }
        // And the flattened manifest joins byte-intact on its own.
        let out = std::fs::File::create(dir.path().join("joined.mem")).expect("create");
        let mem = MemStore::open(dir.path()).expect("open");
        join_firecracker(&mem, &h2_file, &out).expect("join");
        let joined = std::fs::read(dir.path().join("joined.mem")).expect("read");
        let mut expect = vec![0u8; (pages * PAGE_SIZE) as usize];
        for (slot, fill) in &merged {
            expect[(slot * PAGE_SIZE) as usize..][..PAGE_SIZE as usize].fill(*fill);
        }
        assert_eq!(joined, expect, "the flattened Diff joins to the merged content");
    }

    /// The depth cap bites at CAPTURE: a 64-deep v4 chain is the last
    /// legal Diff; the 65th fails loudly at parent validation instead of
    /// producing a manifest no resolver will ever expand.
    #[test]
    fn capture_refuses_a_diff_past_the_depth_cap() {
        let pages = 16u64;
        let writes: Vec<(u64, u8)> = vec![(1, 0x11), (9, 0x99)];
        let dir = tempfile::tempdir().expect("tempdir");
        init_store(dir.path());
        // Held mapped across 65 splits — well past the census test's
        // sibling-retry window — so it rides a non-guest_mem name.
        let memfd = fc_memfd_named(c"v4-depth-cap", pages, &writes, &[]);
        let h0 = split_live(dir.path(), &memfd, pages, None, 1);
        let mut parent = h0;
        for depth in 1..=MANIFEST_MAX_DEPTH {
            let mut mem = MemStore::open(dir.path()).expect("open");
            parent = split_firecracker_live(
                &memfd,
                &regions(pages),
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                Some(&parent),
                false,
            )
            .expect("chain link")
            .unwrap_landed();
            let head = {
                let mem = MemStore::open(dir.path()).expect("open");
                crate::memsnap::manifest_head(&mem, &parent).expect("head")
            };
            assert_eq!(head.depth, depth);
        }
        // The next sparse Diff would be depth MAX+1: loud refusal at capture.
        let mut mem = MemStore::open(dir.path()).expect("open");
        let e = split_firecracker_live(
            &memfd,
            &regions(pages),
            pages * PAGE_SIZE,
            VMSTATE,
            fs_root(),
            &mut mem,
            1,
            Some(&parent),
            false,
        )
        .expect_err("must refuse");
        assert!(format!("{e}").contains("manifest cap"), "got: {e}");
        // The DENSE arm carries no chain linkage: a knob-off Diff at depth
        // MAX+1 is a self-contained v3 and must be allowed (the opt-out
        // works on a chain at the cap).
        let flattened = {
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_present_pages_live(
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                Some(&parent),
                &[],
                &Arc::new(LivePages::map(&memfd, &regions(pages)).expect("map")),
                None,
                false,
                false, // sparse OFF: dense flatten
            )
            .expect("dense flatten at the cap")
            .unwrap_landed()
        };
        let mem = MemStore::open(dir.path()).expect("open");
        let head = crate::memsnap::manifest_head(&mem, &flattened).expect("head");
        assert_eq!(head.version, MANIFEST_VERSION_FC, "dense v3 at the cap");
        assert_eq!(head.depth, 0, "the flatten resets the depth");
    }
}

#[cfg(test)]
mod dirty_log_tests {
    //! The dirty-bitmap contract: GET /vm/guest-dirty-log as the live
    //! split's present set — the bitmap→present-set mapping over the
    //! multi-region tiling (GPA space ≠ memfd space across the MMIO32
    //! hole), the constructive byte-identity oracle (a dirty-restricted
    //! split == a mincore split restricted to the same subset), and every
    //! parse that must stay loud.
    use super::*;

    const VMSTATE: &[u8] = b"dirty-log contract vmstate";

    fn fs_root() -> Hash {
        crate::hash::object_hash(b"blob", b"dirty-log-root")
    }

    fn init_store(dir: &std::path::Path) {
        std::fs::write(dir.join("version"), b"2\n").expect("seed version");
    }

    /// A memfd like live_split_tests::fc_memfd (sealed, no punches needed
    /// here — the present set comes from the bitmap, not mincore).
    fn memfd(pages: u64, writes: &[(u64, u8)]) -> File {
        use std::os::unix::io::FromRawFd;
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
        f
    }

    /// The two-region shape over `pages` slots: 3/4 then 1/4, memfd offsets
    /// cumulative, GPAs shaped like x86_64 (region 1 above the 3 GiB
    /// MMIO32 hole — the mapping that must NOT be a naive offset copy).
    fn regions(pages: u64) -> Vec<LiveRegion> {
        let r0 = (pages * 3 / 4) * PAGE_SIZE;
        vec![
            LiveRegion { file_off: 0, len: r0 },
            LiveRegion { file_off: r0, len: pages * PAGE_SIZE - r0 },
        ]
    }

    /// The GPAs those regions hold in the real 4 GiB guest shape, scaled:
    /// region 0 at 0, region 1 after a hole of region 0's size (the scaled
    /// MMIO32 hole — the point where GPA space and memfd space diverge).
    fn gpas(pages: u64) -> Vec<u64> {
        let hole = (pages * 3 / 4) * PAGE_SIZE;
        vec![0, hole + hole]
    }

    /// Hex for a bitmap of `words` zero u64 words.
    fn zeros_hex(words: usize) -> String {
        "0".repeat(words * 16)
    }

    /// One API JSON body: `dirty` = (region index, page-within-region) set.
    fn api_json(pages: u64, dirty: &[(usize, usize)]) -> Vec<u8> {
        let gp = gpas(pages);
        let rg = regions(pages);
        let mut slots_json = Vec::new();
        for r in 0..2 {
            let rpages = (rg[r].len / PAGE_SIZE) as usize;
            let mut bitmap = vec![0u64; rpages.div_ceil(64)];
            for &(reg, p) in dirty {
                if reg == r {
                    bitmap[p / 64] |= 1u64 << (p % 64);
                }
            }
            let hex: String = bitmap
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .map(|b| format!("{b:02x}"))
                .collect();
            slots_json.push(format!(
                "{{\"slot_id\":{r},\"base_gpa\":{},\"size\":{},\"bitmap_hex\":\"{hex}\"}}",
                gp[r], rg[r].len
            ));
        }
        format!(
            "{{\"slots\":[{}],\"page_size\":{}}}",
            slots_json.join(","),
            PAGE_SIZE
        )
        .into_bytes()
    }

    /// Bitmap→present-set over the two-region tiling: a page in region 1
    /// lands at slot base_of_region_1 + p — NOT at its GPA-derived offset
    /// (which would land `hole` pages too high, inside/past region 1).
    #[test]
    fn maps_bitmaps_through_the_tiling() {
        let pages = 128u64; // region 0: 96 pages, region 1: 32 pages
        let r1_base = 96usize;
        let body = api_json(pages, &[(0, 1), (0, 95), (1, 0), (1, 31)]);
        let present = dirty_log_present_set(&body, &regions(pages), pages * PAGE_SIZE).unwrap();
        let set: Vec<usize> = present
            .iter()
            .enumerate()
            .filter(|(_, p)| **p)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(set, vec![1, 95, r1_base, r1_base + 31]);
    }

    /// The constructive oracle: a dirty-restricted live split == the mincore
    /// live split of a memfd whose content is restricted to the same subset
    /// (parent slots elsewhere). Byte-identical manifests, both hashing
    /// arms.
    #[test]
    fn dirty_split_matches_mincore_split_restricted_to_the_same_subset() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_store(dir.path());
        let pages = 64u64;
        // parent: full split of a base content
        let base_writes: Vec<(u64, u8)> = vec![(0, 0x11), (5, 0x55), (63, 0xEE)];
        let memfd_base = memfd(pages, &base_writes);
        let parent = {
            let mut mem = MemStore::open(dir.path()).expect("open");
            split_firecracker_live(
                &memfd_base,
                &regions(pages),
                pages * PAGE_SIZE,
                VMSTATE,
                fs_root(),
                &mut mem,
                1,
                None,
                false,
            )
            .expect("parent full split")
            .unwrap_landed()
        };

        // The dirt: pages 0 (re-dirtied, novel content), 20 (novel over a
        // hole), 40 in region 0 and 50 in region 1 (r1_base=48 → GPA-mapped
        // correctly only through the tiling), plus 2 dirtied back to zeros.
        let dirt: Vec<(u64, u8)> = vec![(0, 0xAA), (20, 0xD4), (40, 0x40), (50, 0x50), (2, 0x00)];
        let memfd_dirty = memfd(pages, &{
            let mut w = base_writes.clone();
            w.extend(dirt.iter().copied());
            w
        });

        // region/page form of the dirt for the JSON: slot < 48 → region 0,
        // else region 1 page slot-48. Slot 2 (zeroed) IS in the bitmap — a
        // dirty page whose content is zeros.
        let dirty_set: Vec<(usize, usize)> = [0u64, 2, 20, 40, 50]
            .iter()
            .map(|&s| {
                if s < 48 {
                    (0, s as usize)
                } else {
                    (1, (s - 48) as usize)
                }
            })
            .collect();
        let body = api_json(pages, &dirty_set);

        // dirty-contract split of the full memfd (parent + dirt applied)
        let mut mem = MemStore::open(dir.path()).expect("open");
        let h_dirty = split_firecracker_live_dirty(
            &memfd_dirty,
            &regions(pages),
            pages * PAGE_SIZE,
            VMSTATE,
            fs_root(),
            &mut mem,
            1,
            Some(&parent),
            &body,
            false,
        )
        .expect("dirty split")
        .unwrap_landed();

        // the mincore oracle: the same dirt pages are the only PRESENT ones
        // — a memfd written at exactly those slots, everything else never
        // touched. mincore then reports exactly the written slots (fresh
        // memfd pages are absent until written), and the split walks them.
        let oracle_writes: Vec<(u64, u8)> = dirt;
        let memfd_oracle = memfd(pages, &oracle_writes);
        let mut mem = MemStore::open(dir.path()).expect("open");
        let h_oracle = split_firecracker_live(
            &memfd_oracle,
            &regions(pages),
            pages * PAGE_SIZE,
            VMSTATE,
            fs_root(),
            &mut mem,
            1,
            Some(&parent),
            false,
        )
        .expect("mincore oracle split")
        .unwrap_landed();

        assert_eq!(h_dirty, h_oracle, "the contract split must be byte-identical to the mincore split restricted to the same subset");

        // and the pool arm of the dirty split agrees with its serial arm
        let mut mem = MemStore::open(dir.path()).expect("open");
        let h_pool = split_firecracker_live_dirty(
            &memfd_dirty,
            &regions(pages),
            pages * PAGE_SIZE,
            VMSTATE,
            fs_root(),
            &mut mem,
            4,
            Some(&parent),
            &body,
            false,
        )
        .expect("dirty split, pool width 4")
        .unwrap_landed();
        assert_eq!(h_pool, h_dirty, "hash-pool width must not change the manifest");
    }

    /// Every malformed or shape-mismatched input is a loud error — the
    /// contract never guesses (a missing dirty page would inherit a stale
    /// chunk silently).
    #[test]
    fn rejects_every_broken_log() {
        let pages = 64u64;
        let rg = regions(pages);
        let mem_size = pages * PAGE_SIZE;
        let r0_pages = (rg[0].len / PAGE_SIZE) as usize;
        let r1_pages = (rg[1].len / PAGE_SIZE) as usize;
        let z0 = zeros_hex(r0_pages.div_ceil(64));
        let z1 = zeros_hex(r1_pages.div_ceil(64));

        // not JSON at all
        assert!(dirty_log_present_set(b"not json", &rg, mem_size).is_err());
        // wrong page size
        let bad_ps = format!("{{\"slots\":[],\"page_size\":{}}}", PAGE_SIZE * 2);
        assert!(dirty_log_present_set(bad_ps.as_bytes(), &rg, mem_size).is_err());
        // slot count != region count
        let one_slot = format!(
            "{{\"slots\":[{{\"slot_id\":0,\"base_gpa\":0,\"size\":{},\"bitmap_hex\":\"{}\"}}],\"page_size\":{}}}",
            rg[0].len, z0, PAGE_SIZE
        );
        assert!(dirty_log_present_set(one_slot.as_bytes(), &rg, mem_size).is_err());
        // a slot whose size does not pair with the region (one page short)
        let mismatched = format!(
            "{{\"slots\":[{{\"slot_id\":0,\"base_gpa\":0,\"size\":{},\"bitmap_hex\":\"{}\"}},\
             {{\"slot_id\":1,\"base_gpa\":{},\"size\":{},\"bitmap_hex\":\"{}\"}}],\"page_size\":{}}}",
            rg[0].len - PAGE_SIZE, z0, gpas(pages)[1], rg[1].len, z1, PAGE_SIZE
        );
        assert!(
            dirty_log_present_set(mismatched.as_bytes(), &rg, mem_size).is_err(),
            "a slot that does not pair with its region must fail, never guess"
        );
        // bitmap word count != slot pages / 64
        let short_bitmap = format!(
            "{{\"slots\":[{{\"slot_id\":0,\"base_gpa\":0,\"size\":{},\"bitmap_hex\":\"00\"}},\
             {{\"slot_id\":1,\"base_gpa\":{},\"size\":{},\"bitmap_hex\":\"{}\"}}],\"page_size\":{}}}",
            rg[0].len, gpas(pages)[1], rg[1].len, z1, PAGE_SIZE
        );
        assert!(dirty_log_present_set(short_bitmap.as_bytes(), &rg, mem_size).is_err());
        // a bit naming a page past its own slot's end: region 1's full zero
        // words plus one extra word with bit 0 set (page 64 of a small slot)
        let past_end = format!(
            "{{\"slots\":[{{\"slot_id\":0,\"base_gpa\":0,\"size\":{},\"bitmap_hex\":\"{}\"}},\
             {{\"slot_id\":1,\"base_gpa\":{},\"size\":{},\"bitmap_hex\":\"{}0000000000000001\"}}],\"page_size\":{}}}",
            rg[0].len, z0, gpas(pages)[1], rg[1].len, z1, PAGE_SIZE
        );
        assert!(dirty_log_present_set(past_end.as_bytes(), &rg, mem_size).is_err());
    }
}

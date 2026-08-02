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

use std::io::Read;
use std::os::unix::fs::FileExt;

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memsnap::{
    corrupt, decode_manifest, encode_manifest, zero_chunk_body, zero_chunk_hash, BlockManifest,
    Manifest, CHUNK_TAG, MANIFEST_VERSION_FC, MMAN_TAG, MTAIL_TAG, PAGE_SIZE,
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

    // The vmstate rides the mtail slot verbatim (le64(len) ‖ bytes, the 9a
    // framing): it embeds the DEVICE_STATE blob, the memory↔filesystem
    // pairing. `fs_root` names the paired tree (ZERO_HASH when explicitly
    // unpaired); there is no QEMU-style branch head here.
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

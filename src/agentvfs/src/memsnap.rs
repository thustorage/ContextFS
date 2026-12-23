//! Phase 9a: CAS-shaped memory snapshots — split a QEMU migration stream
//! into content-addressed 4 KiB page chunks in mem.pack plus a manifest,
//! and regenerate a valid migration stream from that manifest for stock
//! `-incoming`. Pinned to QEMU 8.2.2's wire format, same binary on both
//! ends (the fork design's standing assumption). Spec:
//! docs/superpowers/specs/2026-07-31-agentvfs-phase9a-memory-snapshots-design.md
//!
//! Wire facts relied on (cross-checked against v8.2.2 sources):
//! - file = be32 magic 0x5145564d ‖ be32 version 3 ‖ 0x07 config section ‖
//!   ram sections ‖ device FULL sections ‖ 0x00 EOF ‖ optional vmdesc;
//!   every section ends with a 0x7e ‖ be32 section_id footer; no lengths,
//!   no checksums (migration/savevm.c).
//! - ram section idstr "ram"; first body = MEM_SIZE record (be64
//!   total|0x04, then per ramblock u8 len ‖ idstr ‖ be64 used_length, then
//!   be64 EOS 0x10); page records be64 offset|flags with PAGE 0x08 → 4096
//!   bytes, ZERO 0x02 → one 0x00 byte, CONTINUE 0x20 = same block as the
//!   previous record; placement/order-free, duplicates legal (ram.c).
//! - ram sections structurally precede all device sections in precopy, so
//!   the tail (device state, including the AVFSST01 blob) is copied
//!   verbatim from the first non-ram section header to end of stream and
//!   never parsed.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::error::{CasError, Result};
use crate::hash::{hex_to_hash_strict, object_hash, Hash, ZERO_HASH};
use crate::pack_store::{LandProbe, MemStore, TieredIndex};

pub const PAGE_SIZE: u64 = 4096;
pub const CHUNK_TAG: &[u8] = b"chunk";
pub const MTAIL_TAG: &[u8] = b"mtail";
pub const MMAN_TAG: &[u8] = b"mman";
/// Phase 11's touched-set record (Design item 4): which slots a serve
/// filled via UFFDIO_COPY, pinned to the manifest they were served from.
pub const THINT_TAG: &[u8] = b"thint";

// pub(crate): Phase 11's mapped-ram codec (memsnap_mapped.rs) frames and
// parses the same savevm section level.
pub(crate) const VM_FILE_MAGIC: u32 = 0x5145_564d; // "QEVM"
pub(crate) const VM_FILE_VERSION: u32 = 3;
pub(crate) const SECTION_START: u8 = 0x01;
pub(crate) const SECTION_PART: u8 = 0x02;
pub(crate) const SECTION_END: u8 = 0x03;
pub(crate) const SECTION_FULL: u8 = 0x04;
pub(crate) const SUBSECTION: u8 = 0x05;
pub(crate) const CONFIGURATION: u8 = 0x07;
/// QEMU_VM_COMMAND (savevm.h:31): a destination DIRECTIVE, not state. QEMU
/// 11 emits MIG_CMD_SWITCHOVER_START between ram sections at the end of
/// every precopy by default (migration/options.c: send-switchover-start
/// defaults true) — both capture paths must skip it.
pub(crate) const QEMU_VM_COMMAND: u8 = 0x08;
/// MIG_CMD_SWITCHOVER_START (savevm.c:96, qemu_vm_cmd): the only command a
/// plain precopy `migrate file:` emits; wire form be16 cmd ‖ be16 len ‖
/// data (len 0).
pub(crate) const MIG_CMD_SWITCHOVER_START: u16 = 11;
pub(crate) const SECTION_FOOTER: u8 = 0x7e;

const RAM_SAVE_FLAG_ZERO: u64 = 0x02;
pub(crate) const RAM_SAVE_FLAG_MEM_SIZE: u64 = 0x04;
const RAM_SAVE_FLAG_PAGE: u64 = 0x08;
pub(crate) const RAM_SAVE_FLAG_EOS: u64 = 0x10;
const RAM_SAVE_FLAG_CONTINUE: u64 = 0x20;
/// Flags live in the low page-offset bits of the be64 record header.
pub(crate) const FLAG_MASK: u64 = PAGE_SIZE - 1;

/// v1: the original flat form (page_count × 32B hashes, in slot order).
/// Read-only on decode — encode writes v2.
pub const MANIFEST_VERSION: u32 = 1;
/// v2: per-block slot bitmap + non-zero hashes in slot order (replaces the
/// flat page_count × 32B array). Chosen over literal RLE (hash‖run): a
/// bitmap encoding is bounded at page_count/8 + nonzero×32 bytes — never
/// worse than flat 32 B/slot — while alternating slots make RLE *larger*
/// (40 B/slot). For a boot snapshot (mostly zero slots with scattered
/// dirty pages) this is ~1.3 MB vs ~4.3 MB flat.
pub const MANIFEST_VERSION_BITMAP: u32 = 2;
/// v3: the Firecracker form (Phase 9d). Body layout identical to v2, with
/// an empty prefix, zeroed section framing, one block spanning the mem
/// file's linear page space (slot p = file page p at offset p*4096 — the
/// same cumulative-offset arithmetic Firecracker's uffd handshake region
/// descriptors use), and the tail slot carrying the vmstate bytes verbatim.
pub const MANIFEST_VERSION_FC: u32 = 3;
/// v4: the sparse Firecracker Diff form. A v4 body names only the slots the
/// capture PRESENT (non-zero runs + zero-override runs); every other slot
/// inherits its parent manifest's chunk, so the body never grows with the
/// snapshot's size — only with the Diff. Parent chain: `parent_mhash` names
/// the manifest this Diff derives from (a v3 full at the chain root, v4
/// above it); `depth` counts v4 links (a v3 full is depth 0, its first Diff
/// 1). Only the FC Diff capture writes v4 — fulls stay v3 — and the dense
/// decoder refuses v4 loudly: the page map lives on the parent chain and is
/// materialized only through `load_manifest`'s resolver.
pub const MANIFEST_VERSION_FC_SPARSE: u32 = 4;
/// The parent-chain hard cap (`load_manifest`/`manifest_gc_live`/capture
/// all enforce it): a longer v4 chain fails closed instead of walking (or
/// materializing) without bound. The adapter's full cadence
/// (AGENTVFS_FC_FULL_EVERY, default 16) keeps real chains far below this;
/// the cap is the backstop for other callers.
pub const MANIFEST_MAX_DEPTH: u32 = 64;
const STATE_BLOB_MAGIC: &[u8] = b"AVFSST01";

pub(crate) fn corrupt(what: impl Into<String>) -> CasError {
    CasError::Corrupt(format!("memsnap: {}", what.into()))
}

/// The chunk identity of an all-zero page: `object_hash(b"chunk",
/// le64(4096) ‖ 4096 zero bytes)` — stored once per store, named by every
/// zero slot in every manifest, and never emitted on join (a fresh
/// destination RAMBlock is zero-filled).
pub fn zero_chunk_hash() -> Hash {
    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
    body.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
    object_hash(CHUNK_TAG, &body)
}

pub(crate) fn zero_chunk_body() -> Vec<u8> {
    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
    body.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
    body
}

/// One ramblock's contribution to a snapshot: geometry plus one chunk hash
/// per page slot (zero slots name `zero_chunk_hash()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockManifest {
    pub name: Vec<u8>,
    pub used_length: u64,
    pub page_hashes: Vec<Hash>,
}

/// The self-describing snapshot artifact (spec: the `mman` record): stream
/// prefix and ram-section framing captured verbatim, ramblock geometry,
/// every page's chunk hash, the device tail's hash, and the Phase 6
/// structural pairing (fs_root, branch) as first-class fields. `version` is
/// the manifest format: 1/2 name QEMU migration-stream snapshots (v1 flat
/// is read-only; encode always writes v2), 3 the Phase 9d Firecracker
/// raw-mem-file form (memsnap_fc.rs), 4 the sparse Firecracker Diff form —
/// which decode_manifest refuses (the dense page map only exists after the
/// parent-chain resolve) and `load_manifest` materializes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    pub prefix: Vec<u8>,
    pub section_id: u32,
    pub instance_id: u32,
    pub version_id: u32,
    pub blocks: Vec<BlockManifest>,
    pub tail_hash: Hash,
    pub branch: String,
    pub fs_root: Hash,
}

// -- little readers ----------------------------------------------------------

// pub(crate): the mapped-ram parser (memsnap_mapped.rs) reads the same
// cursor-level fields.
pub(crate) fn rd_exact<R: Read>(r: &mut R, n: usize, what: &str) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            corrupt(format!("{what}: truncated stream"))
        } else {
            CasError::Io(e)
        }
    })?;
    Ok(buf)
}

pub(crate) fn rd_u8<R: Read>(r: &mut R, what: &str) -> Result<u8> {
    Ok(rd_exact(r, 1, what)?[0])
}

pub(crate) fn rd_be32<R: Read>(r: &mut R, what: &str) -> Result<u32> {
    let b = rd_exact(r, 4, what)?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

pub(crate) fn rd_be16<R: Read>(r: &mut R, what: &str) -> Result<u16> {
    let b = rd_exact(r, 2, what)?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}

pub(crate) fn rd_be64<R: Read>(r: &mut R, what: &str) -> Result<u64> {
    let b = rd_exact(r, 8, what)?;
    Ok(u64::from_be_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

// -- manifest codec ----------------------------------------------------------

/// Encode as v2 (bitmap form; v1 flat bodies remain readable on decode) or
/// v3 (the Firecracker form: same layout, empty prefix):
/// `le32 version ‖ le32 page_bits ‖ le32 prefix_len ‖ prefix ‖
///  be32 section_id ‖ be32 instance_id ‖ be32 version_id ‖
///  le32 block_count ‖ per block { u8 name_len ‖ name ‖ le64 used_length ‖
///  le64 page_count ‖ ceil(page_count/8) bitmap (bit i = slot i non-zero,
///  LSB first) ‖ nonzero_count × 32B hashes in slot order } ‖
///  32B tail_hash ‖ u8 branch_len ‖ branch ‖ 32B fs_root`
pub fn encode_manifest(m: &Manifest) -> Result<Vec<u8>> {
    if m.version != MANIFEST_VERSION_BITMAP && m.version != MANIFEST_VERSION_FC {
        return Err(CasError::InvalidInput(format!(
            "manifest version {} (encode writes {MANIFEST_VERSION_BITMAP} or {MANIFEST_VERSION_FC})",
            m.version
        )));
    }
    if m.version == MANIFEST_VERSION_FC && !m.prefix.is_empty() {
        return Err(CasError::InvalidInput(
            "firecracker manifest must have an empty stream prefix".into(),
        ));
    }
    if m.prefix.len() > u32::MAX as usize || m.blocks.len() > u32::MAX as usize {
        return Err(CasError::InvalidInput("manifest field too large".into()));
    }
    let zero = zero_chunk_hash();
    let mut b = Vec::new();
    b.extend_from_slice(&m.version.to_le_bytes());
    b.extend_from_slice(&12u32.to_le_bytes()); // page_bits
    b.extend_from_slice(&(m.prefix.len() as u32).to_le_bytes());
    b.extend_from_slice(&m.prefix);
    b.extend_from_slice(&m.section_id.to_be_bytes());
    b.extend_from_slice(&m.instance_id.to_be_bytes());
    b.extend_from_slice(&m.version_id.to_be_bytes());
    b.extend_from_slice(&(m.blocks.len() as u32).to_le_bytes());
    for blk in &m.blocks {
        if blk.name.is_empty() || blk.name.len() > u8::MAX as usize {
            return Err(CasError::InvalidInput("ramblock name length".into()));
        }
        if blk.used_length % PAGE_SIZE != 0
            || blk.page_hashes.len() as u64 != blk.used_length / PAGE_SIZE
        {
            return Err(CasError::InvalidInput(format!(
                "ramblock '{}': geometry does not match page slots",
                String::from_utf8_lossy(&blk.name)
            )));
        }
        b.push(blk.name.len() as u8);
        b.extend_from_slice(&blk.name);
        b.extend_from_slice(&blk.used_length.to_le_bytes());
        b.extend_from_slice(&(blk.page_hashes.len() as u64).to_le_bytes());
        let mut bitmap = vec![0u8; blk.page_hashes.len().div_ceil(8)];
        let mut nonzero: Vec<&Hash> = Vec::new();
        for (i, h) in blk.page_hashes.iter().enumerate() {
            if *h != zero {
                bitmap[i / 8] |= 1 << (i % 8);
                nonzero.push(h);
            }
        }
        b.extend_from_slice(&bitmap);
        for h in nonzero {
            b.extend_from_slice(&h.0);
        }
    }
    b.extend_from_slice(&m.tail_hash.0);
    if m.branch.len() > u8::MAX as usize {
        return Err(CasError::InvalidInput("branch name too long".into()));
    }
    b.push(m.branch.len() as u8);
    b.extend_from_slice(m.branch.as_bytes());
    b.extend_from_slice(&m.fs_root.0);
    Ok(b)
}

/// Content identity used by FC touched-set hints and expanded export artifacts.
/// A sparse v4 manifest resolves to this dense v3 body, so a local serve and a
/// cross-host serve pin the same pages to the same hint record.
pub fn manifest_content_hash(m: &Manifest) -> Result<Hash> {
    Ok(object_hash(MMAN_TAG, &encode_manifest(m)?))
}

/// Strict decode; every length is checked before it is trusted.
pub fn decode_manifest(body: &[u8]) -> Result<Manifest> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize, what: &str| -> Result<&[u8]> {
        if body.len() - *pos < n {
            return Err(corrupt(format!("manifest: short {what}")));
        }
        let s = &body[*pos..*pos + n];
        *pos += n;
        Ok(s)
    };
    let le32 = |pos: &mut usize, what: &str| -> Result<u32> {
        let s = take(pos, 4, what)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };
    let le64 = |pos: &mut usize, what: &str| -> Result<u64> {
        let s = take(pos, 8, what)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    };
    let version = le32(&mut pos, "version")?;
    if version != MANIFEST_VERSION
        && version != MANIFEST_VERSION_BITMAP
        && version != MANIFEST_VERSION_FC
    {
        if version == MANIFEST_VERSION_FC_SPARSE {
            // Never a silent empty page map: a v4 body names only its Diff
            // slots — the dense form exists solely through the parent-chain
            // resolve (load_manifest).
            return Err(corrupt(format!(
                "manifest: version {version} is the sparse firecracker form; \
                 resolve it through the parent chain (memsnap::load_manifest), \
                 never decode it dense"
            )));
        }
        return Err(corrupt(format!("manifest: version {version}")));
    }
    let page_bits = le32(&mut pos, "page_bits")?;
    if page_bits != 12 {
        return Err(corrupt(format!("manifest: page_bits {page_bits}")));
    }
    let prefix_len = le32(&mut pos, "prefix_len")? as usize;
    let prefix = take(&mut pos, prefix_len, "prefix")?.to_vec();
    if version == MANIFEST_VERSION_FC {
        // Firecracker mem files are headerless: no stream prefix exists.
        if !prefix.is_empty() {
            return Err(corrupt("manifest: firecracker form with a stream prefix"));
        }
    } else if prefix.len() < 8
        || be32_at(&prefix, 0)? != VM_FILE_MAGIC
        || be32_at(&prefix, 4)? != VM_FILE_VERSION
    {
        return Err(corrupt("manifest: prefix is not a v3 stream header"));
    }
    let section_id = be32_at(take(&mut pos, 4, "section_id")?, 0)?;
    let instance_id = be32_at(take(&mut pos, 4, "instance_id")?, 0)?;
    let version_id = be32_at(take(&mut pos, 4, "version_id")?, 0)?;
    let block_count = le32(&mut pos, "block_count")? as usize;
    if block_count == 0 {
        return Err(corrupt("manifest: no ramblocks"));
    }
    let zero = zero_chunk_hash();
    let mut blocks = Vec::with_capacity(block_count);
    for _ in 0..block_count {
        let name_len = take(&mut pos, 1, "name_len")?[0] as usize;
        let name = take(&mut pos, name_len, "name")?.to_vec();
        let used_length = le64(&mut pos, "used_length")?;
        let page_count = le64(&mut pos, "page_count")?;
        if used_length % PAGE_SIZE != 0 || page_count != used_length / PAGE_SIZE {
            return Err(corrupt(format!(
                "manifest: ramblock geometry {used_length}/{page_count}"
            )));
        }
        let mut page_hashes = Vec::with_capacity(page_count as usize);
        if version == MANIFEST_VERSION {
            // v1 flat: every slot's hash in order (zero slots name the
            // zero chunk like any other entry).
            for _ in 0..page_count {
                let mut h = [0u8; 32];
                h.copy_from_slice(take(&mut pos, 32, "page hash")?);
                page_hashes.push(Hash(h));
            }
        } else {
            // v2 bitmap: bit set -> next hash in the non-zero list.
            let bitmap = take(&mut pos, (page_count as usize).div_ceil(8), "slot bitmap")?;
            page_hashes.resize(page_count as usize, zero);
            for (i, h) in page_hashes.iter_mut().enumerate() {
                if bitmap[i / 8] >> (i % 8) & 1 == 1 {
                    let mut b = [0u8; 32];
                    b.copy_from_slice(take(&mut pos, 32, "page hash")?);
                    *h = Hash(b);
                }
            }
        }
        blocks.push(BlockManifest {
            name,
            used_length,
            page_hashes,
        });
    }
    let mut tail_hash = [0u8; 32];
    tail_hash.copy_from_slice(take(&mut pos, 32, "tail_hash")?);
    let branch_len = take(&mut pos, 1, "branch_len")?[0] as usize;
    let branch = String::from_utf8(take(&mut pos, branch_len, "branch")?.to_vec())
        .map_err(|_| corrupt("manifest: branch is not utf-8"))?;
    let mut fs_root = [0u8; 32];
    fs_root.copy_from_slice(take(&mut pos, 32, "fs_root")?);
    if pos != body.len() {
        return Err(corrupt("manifest: trailing bytes"));
    }
    Ok(Manifest {
        version,
        prefix,
        section_id,
        instance_id,
        version_id,
        blocks,
        tail_hash: Hash(tail_hash),
        branch,
        fs_root: Hash(fs_root),
    })
}

pub(crate) fn be32_at(b: &[u8], off: usize) -> Result<u32> {
    if b.len() < off + 4 {
        return Err(corrupt("be32: short buffer"));
    }
    Ok(u32::from_be_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
    ]))
}

// -- manifest v4: the sparse firecracker Diff codec ---------------------------
//
// A v4 body records only the slots its capture PRESENTED. `absent` slots
// inherit the parent manifest's chunk; `present && dedup-hit` slots are
// recorded like any other non-zero slot (they must never masquerade as
// absent — the parent's chunk may be GC-reachable only through them); a
// present slot that hashed to the zero chunk rides a ZERO-OVERRIDE run: the
// parent's slot there may be non-zero, and "absent" would inherit stale
// bytes. Body layout (all integers little-endian, hashes 32B):
//
//   le32 version=4 ‖ le32 page_bits ‖ le32 prefix_len ‖ (empty prefix) ‖
//   be32 section_id ‖ be32 instance_id ‖ be32 version_id ‖
//   le32 depth ‖ 32B parent_mhash ‖
//   u8 block_name_len ‖ name ‖ le64 used_length ‖ le64 page_count ‖
//   le32 nonzero_run_count ‖ runs { le64 start ‖ le64 len } ‖
//     (Σ run len) × 32B hashes in run order ‖
//   le32 zero_run_count ‖ runs { le64 start ‖ le64 len } ‖
//   32B tail_hash ‖ u8 branch_len ‖ branch ‖ 32B fs_root
//
// Run discipline (decode AND encode enforce it): strictly ascending, non-
// overlapping, within [0, page_count), and the zero runs must not collide
// with the non-zero runs — the two lists' union is itself strictly
// ascending and disjoint.

/// One inclusive-exclusive `(start, start + len)` run of page slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparseRun {
    pub start: u64,
    pub len: u64,
}

/// The single FC block's sparse map: geometry, the non-zero runs with their
/// per-slot hashes, and the zero-override runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SparseBlock {
    pub name: Vec<u8>,
    pub used_length: u64,
    pub nonzero_runs: Vec<SparseRun>,
    /// Exactly Σ(nonzero run len) hashes, in run order.
    pub hashes: Vec<Hash>,
    pub zero_runs: Vec<SparseRun>,
}

impl SparseBlock {
    /// The block's page-space size in slots.
    pub fn page_count(&self) -> u64 {
        self.used_length / PAGE_SIZE
    }
}

/// A decoded v4 body: the Diff's own records plus the parent linkage
/// (`parent`, `depth`) the resolver walks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SparseManifest {
    pub depth: u32,
    pub parent: Hash,
    pub section_id: u32,
    pub instance_id: u32,
    pub version_id: u32,
    pub block: SparseBlock,
    pub tail_hash: Hash,
    pub branch: String,
    pub fs_root: Hash,
}

/// What `manifest_head` reports for any manifest version — the fields
/// capture validation, GC and the adapter's depth tracking need, without
/// expanding any PARENT dense page map (v1–v3 hash regions are
/// seek-skipped; a v4 body is strictly decoded, materializing its OWN
/// layer's run+hash Vecs — O(that layer's present slots), never the parent
/// chain's dense map).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestHead {
    pub version: u32,
    /// v4 only: the parent-chain depth (a v1–v3 manifest is a full: 0).
    pub depth: u32,
    /// v4 only.
    pub parent: Option<Hash>,
    pub tail_hash: Hash,
    pub fs_root: Hash,
    pub branch: String,
    /// Total page slots across blocks.
    pub page_count: u64,
    pub block_count: u32,
}

impl ManifestHead {
    /// The manifest names a firecracker page space (the dense v3 form or
    /// the sparse v4 form).
    pub fn is_fc(&self) -> bool {
        self.version == MANIFEST_VERSION_FC || self.version == MANIFEST_VERSION_FC_SPARSE
    }
}

/// Validate one run list: strictly ascending, non-overlapping, inside
/// [0, page_count). Returns the runs and their total slot count.
fn parse_sparse_runs(
    body: &[u8],
    pos: &mut usize,
    count: usize,
    page_count: u64,
) -> Result<(Vec<SparseRun>, u64)> {
    if count > (body.len() - *pos) / 16 {
        return Err(corrupt("manifest v4: run count exceeds the remaining body"));
    }
    let mut runs = Vec::with_capacity(count);
    let mut total = 0u64;
    let mut next_free = 0u64;
    for _ in 0..count {
        if body.len() - *pos < 16 {
            return Err(corrupt("manifest v4: short sparse run"));
        }
        let raw = &body[*pos..*pos + 16];
        *pos += 16;
        let start = u64::from_le_bytes(raw[..8].try_into().unwrap());
        let len = u64::from_le_bytes(raw[8..].try_into().unwrap());
        if len == 0 {
            return Err(corrupt("manifest v4: empty run"));
        }
        let end = start
            .checked_add(len)
            .ok_or_else(|| corrupt("manifest v4: run overflows"))?;
        if start < next_free {
            return Err(corrupt(format!(
                "manifest v4: run [{start}, {end}) overlaps or precedes its predecessor"
            )));
        }
        if end > page_count {
            return Err(corrupt(format!(
                "manifest v4: run [{start}, {end}) outside the {}-slot page space",
                page_count
            )));
        }
        next_free = end;
        total += len;
        runs.push(SparseRun { start, len });
    }
    Ok((runs, total))
}

/// Strict v4 decode: every length, run and count is checked before it is
/// trusted; trailing bytes are an error.
pub fn decode_sparse_manifest(body: &[u8]) -> Result<SparseManifest> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize, what: &str| -> Result<&[u8]> {
        if body.len() - *pos < n {
            return Err(corrupt(format!("manifest v4: short {what}")));
        }
        let s = &body[*pos..*pos + n];
        *pos += n;
        Ok(s)
    };
    let le32 = |pos: &mut usize, what: &str| -> Result<u32> {
        Ok(u32::from_le_bytes(take(pos, 4, what)?.try_into().unwrap()))
    };
    let le64 = |pos: &mut usize, what: &str| -> Result<u64> {
        Ok(u64::from_le_bytes(take(pos, 8, what)?.try_into().unwrap()))
    };
    let version = le32(&mut pos, "version")?;
    if version != MANIFEST_VERSION_FC_SPARSE {
        return Err(corrupt(format!("manifest v4: version {version}")));
    }
    let page_bits = le32(&mut pos, "page_bits")?;
    if page_bits != 12 {
        return Err(corrupt(format!("manifest v4: page_bits {page_bits}")));
    }
    let prefix_len = le32(&mut pos, "prefix_len")? as usize;
    // Firecracker mem files are headerless: no stream prefix exists.
    if prefix_len != 0 {
        return Err(corrupt("manifest v4: sparse form with a stream prefix"));
    }
    let section_id = be32_at(take(&mut pos, 4, "section_id")?, 0)?;
    let instance_id = be32_at(take(&mut pos, 4, "instance_id")?, 0)?;
    let version_id = be32_at(take(&mut pos, 4, "version_id")?, 0)?;
    let depth = le32(&mut pos, "depth")?;
    if depth == 0 {
        return Err(corrupt(
            "manifest v4: depth 0 (a parentless capture is a dense v3 full, never sparse)",
        ));
    }
    if depth > MANIFEST_MAX_DEPTH {
        return Err(corrupt(format!(
            "manifest v4: depth {depth} past the {MANIFEST_MAX_DEPTH} hard cap"
        )));
    }
    let parent = Hash(take(&mut pos, 32, "parent_mhash")?.try_into().unwrap());
    if parent == ZERO_HASH {
        return Err(corrupt(
            "manifest v4: parent_mhash is ZERO (a v4 manifest always has a parent)",
        ));
    }
    let name_len = take(&mut pos, 1, "name_len")?[0] as usize;
    let name = take(&mut pos, name_len, "name")?.to_vec();
    if name.is_empty() {
        return Err(corrupt("manifest v4: empty ramblock name"));
    }
    let used_length = le64(&mut pos, "used_length")?;
    let page_count = le64(&mut pos, "page_count")?;
    if used_length == 0 || used_length % PAGE_SIZE != 0 || page_count != used_length / PAGE_SIZE {
        return Err(corrupt(format!(
            "manifest v4: ramblock geometry {used_length}/{page_count}"
        )));
    }
    let nz_count = le32(&mut pos, "nonzero_run_count")? as usize;
    let (nonzero_runs, nz_slots) = parse_sparse_runs(body, &mut pos, nz_count, page_count)?;
    if nz_slots > ((body.len() - pos) / 32) as u64 {
        return Err(corrupt(
            "manifest v4: hash count exceeds the remaining body",
        ));
    }
    let mut hashes = Vec::with_capacity(nz_slots as usize);
    for _ in 0..nz_slots {
        hashes.push(Hash(take(&mut pos, 32, "page hash")?.try_into().unwrap()));
    }
    let z_count = le32(&mut pos, "zero_run_count")? as usize;
    let (zero_runs, _z_slots) = parse_sparse_runs(body, &mut pos, z_count, page_count)?;
    // Zero runs must not collide with the non-zero runs: both lists are
    // internally ascending, so a merge-walk decides disjointness in one pass.
    {
        let (mut i, mut j) = (0usize, 0usize);
        let mut zfree = 0u64;
        while j < zero_runs.len() {
            let z = &zero_runs[j];
            if z.start < zfree {
                return Err(corrupt("manifest v4: zero runs overlap"));
            }
            while i < nonzero_runs.len() && nonzero_runs[i].start + nonzero_runs[i].len <= z.start {
                i += 1;
            }
            if i < nonzero_runs.len() && nonzero_runs[i].start < z.start + z.len {
                return Err(corrupt(format!(
                    "manifest v4: zero run [{}, {}) collides with a non-zero run",
                    z.start,
                    z.start + z.len
                )));
            }
            zfree = z.start + z.len;
            j += 1;
        }
    }
    let tail_hash = Hash(take(&mut pos, 32, "tail_hash")?.try_into().unwrap());
    let branch_len = take(&mut pos, 1, "branch_len")?[0] as usize;
    let branch = String::from_utf8(take(&mut pos, branch_len, "branch")?.to_vec())
        .map_err(|_| corrupt("manifest v4: branch is not utf-8"))?;
    let fs_root = Hash(take(&mut pos, 32, "fs_root")?.try_into().unwrap());
    if pos != body.len() {
        return Err(corrupt("manifest v4: trailing bytes"));
    }
    Ok(SparseManifest {
        depth,
        parent,
        section_id,
        instance_id,
        version_id,
        block: SparseBlock {
            name,
            used_length,
            nonzero_runs,
            hashes,
            zero_runs,
        },
        tail_hash,
        branch,
        fs_root,
    })
}

/// Encode the sparse v4 form, enforcing the same run discipline decode
/// checks (the capture assembles runs in ascending slot order, so this is
/// belt-and-braces — but the encoder is public and stands alone).
pub fn encode_sparse_manifest(sp: &SparseManifest) -> Result<Vec<u8>> {
    if sp.depth == 0 {
        return Err(CasError::InvalidInput(
            "manifest v4: depth 0 (a parentless capture is a dense v3 full, never sparse)".into(),
        ));
    }
    if sp.depth > MANIFEST_MAX_DEPTH {
        return Err(CasError::InvalidInput(format!(
            "manifest v4: depth {} past the {MANIFEST_MAX_DEPTH} hard cap",
            sp.depth
        )));
    }
    if sp.parent == ZERO_HASH {
        return Err(CasError::InvalidInput(
            "manifest v4: parent_mhash is ZERO (a v4 manifest always has a parent)".into(),
        ));
    }
    let blk = &sp.block;
    if blk.name.is_empty() || blk.name.len() > u8::MAX as usize {
        return Err(CasError::InvalidInput(
            "manifest v4: ramblock name length".into(),
        ));
    }
    let page_count = blk.page_count();
    if blk.used_length == 0 || !blk.used_length.is_multiple_of(PAGE_SIZE) || page_count == 0 {
        return Err(CasError::InvalidInput(format!(
            "manifest v4: ramblock geometry {}/{}",
            blk.used_length, page_count
        )));
    }
    let validate = |runs: &[SparseRun], what: &str| -> Result<u64> {
        let mut total = 0u64;
        let mut next_free = 0u64;
        for r in runs {
            if r.len == 0 {
                return Err(CasError::InvalidInput(format!(
                    "manifest v4: empty {what} run"
                )));
            }
            let end = r
                .start
                .checked_add(r.len)
                .ok_or_else(|| CasError::InvalidInput("manifest v4: run overflows".into()))?;
            if r.start < next_free {
                return Err(CasError::InvalidInput(format!(
                    "manifest v4: {what} run [{}, {}) overlaps or precedes its predecessor",
                    r.start, end
                )));
            }
            if end > page_count {
                return Err(CasError::InvalidInput(format!(
                    "manifest v4: {what} run [{}, {}) outside the {page_count}-slot page space",
                    r.start, end
                )));
            }
            next_free = end;
            total += r.len;
        }
        Ok(total)
    };
    let nz_slots = validate(&blk.nonzero_runs, "nonzero")?;
    validate(&blk.zero_runs, "zero")?;
    // Cross-list disjointness (zero must not overwrite a recorded non-zero
    // slot) by merge-walk, exactly as decode checks it.
    {
        let (mut i, mut j) = (0usize, 0usize);
        while j < blk.zero_runs.len() {
            let z = &blk.zero_runs[j];
            while i < blk.nonzero_runs.len()
                && blk.nonzero_runs[i].start + blk.nonzero_runs[i].len <= z.start
            {
                i += 1;
            }
            if i < blk.nonzero_runs.len() && blk.nonzero_runs[i].start < z.start + z.len {
                return Err(CasError::InvalidInput(
                    "manifest v4: zero run collides with a non-zero run".into(),
                ));
            }
            j += 1;
        }
    }
    if nz_slots != blk.hashes.len() as u64 {
        return Err(CasError::InvalidInput(format!(
            "manifest v4: {} hashes for {} non-zero slots",
            blk.hashes.len(),
            nz_slots
        )));
    }
    if sp.branch.len() > u8::MAX as usize {
        return Err(CasError::InvalidInput(
            "manifest v4: branch name too long".into(),
        ));
    }
    let mut b = Vec::new();
    b.extend_from_slice(&MANIFEST_VERSION_FC_SPARSE.to_le_bytes());
    b.extend_from_slice(&12u32.to_le_bytes()); // page_bits
    b.extend_from_slice(&0u32.to_le_bytes()); // prefix_len: FC form is headerless
    b.extend_from_slice(&sp.section_id.to_be_bytes());
    b.extend_from_slice(&sp.instance_id.to_be_bytes());
    b.extend_from_slice(&sp.version_id.to_be_bytes());
    b.extend_from_slice(&sp.depth.to_le_bytes());
    b.extend_from_slice(&sp.parent.0);
    b.push(blk.name.len() as u8);
    b.extend_from_slice(&blk.name);
    b.extend_from_slice(&blk.used_length.to_le_bytes());
    b.extend_from_slice(&page_count.to_le_bytes());
    b.extend_from_slice(&(blk.nonzero_runs.len() as u32).to_le_bytes());
    for r in &blk.nonzero_runs {
        b.extend_from_slice(&r.start.to_le_bytes());
        b.extend_from_slice(&r.len.to_le_bytes());
    }
    for h in &blk.hashes {
        b.extend_from_slice(&h.0);
    }
    b.extend_from_slice(&(blk.zero_runs.len() as u32).to_le_bytes());
    for r in &blk.zero_runs {
        b.extend_from_slice(&r.start.to_le_bytes());
        b.extend_from_slice(&r.len.to_le_bytes());
    }
    b.extend_from_slice(&sp.tail_hash.0);
    b.push(sp.branch.len() as u8);
    b.extend_from_slice(sp.branch.as_bytes());
    b.extend_from_slice(&sp.fs_root.0);
    Ok(b)
}

/// Read a manifest's head fields from its body — version, depth, parent,
/// tail, fs_root, branch and page geometry — for ANY of v1–v4, without
/// expanding a parent dense page map: v1–v3 hash regions are seek-skipped;
/// a v4 body is strictly decoded (validating runs and counts), which
/// materializes that layer's own hash Vec — O(its present slots), never
/// the parent chain's map. Malformed bodies fail loudly at exactly the
/// field that is wrong.
pub fn manifest_head_body(body: &[u8]) -> Result<ManifestHead> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize, what: &str| -> Result<&[u8]> {
        if body.len() - *pos < n {
            return Err(corrupt(format!("manifest head: short {what}")));
        }
        let s = &body[*pos..*pos + n];
        *pos += n;
        Ok(s)
    };
    let le32 = |pos: &mut usize, what: &str| -> Result<u32> {
        Ok(u32::from_le_bytes(take(pos, 4, what)?.try_into().unwrap()))
    };
    let le64 = |pos: &mut usize, what: &str| -> Result<u64> {
        Ok(u64::from_le_bytes(take(pos, 8, what)?.try_into().unwrap()))
    };
    let version = le32(&mut pos, "version")?;
    if version == MANIFEST_VERSION_FC_SPARSE {
        // The sparse form: the head IS the body's leading fields — parse it
        // through the strict codec (which validates runs and counts) and
        // project the head. The codec materializes this layer's own
        // run+hash Vecs (O(this layer's present slots)); what the head
        // never touches is the PARENT chain's dense page map.
        let sp = decode_sparse_manifest(body)?;
        return Ok(ManifestHead {
            version,
            depth: sp.depth,
            parent: Some(sp.parent),
            tail_hash: sp.tail_hash,
            fs_root: sp.fs_root,
            branch: sp.branch,
            page_count: sp.block.page_count(),
            block_count: 1,
        });
    }
    if version != MANIFEST_VERSION
        && version != MANIFEST_VERSION_BITMAP
        && version != MANIFEST_VERSION_FC
    {
        return Err(corrupt(format!("manifest head: version {version}")));
    }
    let page_bits = le32(&mut pos, "page_bits")?;
    if page_bits != 12 {
        return Err(corrupt(format!("manifest head: page_bits {page_bits}")));
    }
    let prefix_len = le32(&mut pos, "prefix_len")? as usize;
    take(&mut pos, prefix_len, "prefix")?;
    take(&mut pos, 4, "section_id")?;
    take(&mut pos, 4, "instance_id")?;
    take(&mut pos, 4, "version_id")?;
    let block_count = le32(&mut pos, "block_count")? as usize;
    if block_count == 0 {
        return Err(corrupt("manifest head: no ramblocks"));
    }
    let mut page_count = 0u64;
    for _ in 0..block_count {
        let name_len = take(&mut pos, 1, "name_len")?[0] as usize;
        take(&mut pos, name_len, "name")?;
        let used_length = le64(&mut pos, "used_length")?;
        let pages = le64(&mut pos, "page_count")?;
        if used_length % PAGE_SIZE != 0 || pages != used_length / PAGE_SIZE {
            return Err(corrupt(format!(
                "manifest head: ramblock geometry {used_length}/{pages}"
            )));
        }
        if version == MANIFEST_VERSION {
            // v1 flat: every slot's hash in order.
            take(&mut pos, pages as usize * 32, "page hashes")?;
        } else {
            // v2/v3 bitmap: ceil(pages/8) bitmap bytes, then one hash per
            // set bit.
            let bitmap = take(&mut pos, (pages as usize).div_ceil(8), "slot bitmap")?;
            let nonzero = bitmap.iter().map(|b| b.count_ones() as u64).sum::<u64>();
            take(&mut pos, nonzero as usize * 32, "page hashes")?;
        }
        page_count += pages;
    }
    let tail_hash = Hash(take(&mut pos, 32, "tail_hash")?.try_into().unwrap());
    let branch_len = take(&mut pos, 1, "branch_len")?[0] as usize;
    let branch = String::from_utf8(take(&mut pos, branch_len, "branch")?.to_vec())
        .map_err(|_| corrupt("manifest head: branch is not utf-8"))?;
    let fs_root = Hash(take(&mut pos, 32, "fs_root")?.try_into().unwrap());
    if pos != body.len() {
        return Err(corrupt("manifest head: trailing bytes"));
    }
    Ok(ManifestHead {
        version,
        depth: 0,
        parent: None,
        tail_hash,
        fs_root,
        branch,
        page_count,
        block_count: block_count as u32,
    })
}

/// `manifest_head_body` over the store's mman record.
pub fn manifest_head(store: &MemStore, hash: &Hash) -> Result<ManifestHead> {
    manifest_head_body(&store.read_record(MMAN_TAG, hash)?)
}

/// Build the dense page map one sparse layer contributes over its parent's:
/// the parent's slots with the layer's non-zero runs and zero overrides
/// applied. The geometry (page space and block name) must match the parent
/// exactly — a Diff names pages in the space of the snapshot it derives
/// from.
fn apply_sparse_layer(parent: &mut Manifest, sp: &SparseManifest) -> Result<()> {
    if parent.blocks.len() != 1 {
        return Err(corrupt(
            "manifest v4: parent of a sparse manifest is not the single-block firecracker shape",
        ));
    }
    let blk = &mut parent.blocks[0];
    if blk.name != sp.block.name || blk.page_hashes.len() as u64 != sp.block.page_count() {
        return Err(corrupt(format!(
            "manifest v4: parent page space ({} slots, block '{}') does not match the child's ({} slots, block '{}')",
            blk.page_hashes.len(),
            String::from_utf8_lossy(&blk.name),
            sp.block.page_count(),
            String::from_utf8_lossy(&sp.block.name),
        )));
    }
    let zero = zero_chunk_hash();
    let mut hiter = sp.block.hashes.iter();
    for r in &sp.block.nonzero_runs {
        for slot in r.start..r.start + r.len {
            blk.page_hashes[slot as usize] = *hiter
                .next()
                .ok_or_else(|| corrupt("manifest v4: hash region exhausted"))?;
        }
    }
    for r in &sp.block.zero_runs {
        for slot in r.start..r.start + r.len {
            blk.page_hashes[slot as usize] = zero;
        }
    }
    // The leaf's identity fields win: each Diff carries its own vmstate
    // tail and pairing.
    parent.tail_hash = sp.tail_hash;
    parent.branch = sp.branch.clone();
    parent.fs_root = sp.fs_root;
    parent.section_id = sp.section_id;
    parent.instance_id = sp.instance_id;
    parent.version_id = sp.version_id;
    Ok(())
}

/// Resolve a manifest hash to the dense form: v1–v3 decode directly; a v4
/// body walks its parent chain (v4 layers on a dense v3 full root) and
/// composes the complete page map. Chain discipline, all fail-closed:
/// a missing parent record, a revisited manifest (cycle), a depth field
/// that does not decrease by exactly one per link, a chain deeper than
/// MANIFEST_MAX_DEPTH, a parent/child geometry mismatch, or — only when a
/// v4 chain was actually walked — a non-firecracker dense root, is a loud
/// error — never a partial or empty page map. A dense anchor with no v4
/// above it (any of v1/v2/v3, QEMU or Firecracker) resolves to itself.
/// `read` fetches one mman body by hash (the store for production callers;
/// tests substitute their own mapping).
pub(crate) fn resolve_manifest(
    read: &mut dyn FnMut(&Hash) -> Result<Vec<u8>>,
    anchor: &Hash,
) -> Result<Manifest> {
    let mut visited = std::collections::BTreeSet::new();
    let mut chain: Vec<(Hash, SparseManifest)> = Vec::new();
    let mut cur = *anchor;
    // The depth the next link must carry: None at the anchor (any valid
    // depth), then parent depth − 1 per link down.
    let mut expect_depth: Option<u32> = None;
    let root = loop {
        if !visited.insert(cur) {
            return Err(corrupt(format!(
                "manifest: parent chain revisits {} — a cycle, not a lineage",
                crate::hash::hash_to_hex(&cur)
            )));
        }
        let body = read(&cur)?;
        let head = manifest_head_body(&body)?;
        if let Some(d) = expect_depth {
            if head.depth != d {
                return Err(corrupt(format!(
                    "manifest: parent chain depth breaks at {} (want {d}, got {})",
                    crate::hash::hash_to_hex(&cur),
                    head.depth
                )));
            }
        }
        if head.version == MANIFEST_VERSION_FC_SPARSE {
            if head.depth > MANIFEST_MAX_DEPTH {
                return Err(corrupt(format!(
                    "manifest: parent chain deeper than the {MANIFEST_MAX_DEPTH} hard cap at {}",
                    crate::hash::hash_to_hex(&cur)
                )));
            }
            let sp = decode_sparse_manifest(&body)?;
            let this = cur;
            cur = sp.parent;
            chain.push((this, sp));
            expect_depth = Some(head.depth - 1);
            continue;
        }
        break decode_manifest(&body)?;
    };
    // Only a walked v4 chain roots at a firecracker full — the FC capture
    // refuses any other parent. A dense anchor reached directly (a QEMU
    // v1/v2 snapshot, a dense v3 full) is a complete answer on its own.
    if !chain.is_empty() && root.version != MANIFEST_VERSION_FC {
        return Err(corrupt(
            "sparse manifest chain root is not a firecracker manifest",
        ));
    }
    // chain is leaf-first (the walk pushed parent-ward); apply root-ward
    // layers first so each layer overrides exactly its parent.
    let mut m = root;
    for (_, sp) in chain.iter().rev() {
        apply_sparse_layer(&mut m, sp)?;
    }
    Ok(m)
}

/// Read-only access to a memory-record store or one layer of a layered store.
pub trait MemoryRecordReader: Sync {
    fn read_memory_record(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>>;
    fn read_memory_record_raw(&self, hash: &Hash) -> Result<Vec<u8>>;
    fn contains_memory_record(&self, hash: &Hash) -> bool;
}

impl MemoryRecordReader for MemStore {
    fn read_memory_record(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        MemStore::read_record(self, tag, hash)
    }

    fn read_memory_record_raw(&self, hash: &Hash) -> Result<Vec<u8>> {
        MemStore::read_record_raw(self, hash)
    }

    fn contains_memory_record(&self, hash: &Hash) -> bool {
        self.contains(hash)
    }
}

/// A nearest-first stack of memory stores. Missing records fall through to
/// parent layers; corruption and I/O errors never do.
pub struct LayeredMemoryReader<'a> {
    layers: Vec<&'a dyn MemoryRecordReader>,
}

impl<'a> LayeredMemoryReader<'a> {
    pub fn new(layers: Vec<&'a dyn MemoryRecordReader>) -> Result<Self> {
        if layers.is_empty() {
            return Err(CasError::InvalidInput(
                "layered memory reader requires at least one layer".into(),
            ));
        }
        Ok(Self { layers })
    }
}

fn open_memory_layers_with_primary_mode(
    store: &crate::object_store::ObjectStore,
    writable_primary: bool,
) -> Result<Option<Vec<MemStore>>> {
    if !store
        .root()
        .join(crate::pack_store::DATA_PACK_FILE)
        .exists()
    {
        return Ok(None);
    }
    let mut roots = vec![store.root().to_path_buf()];
    let mut cursor = store.transfer_parent();
    while let Some(parent) = cursor {
        roots.push(parent.root().to_path_buf());
        cursor = parent.transfer_parent();
    }
    let mut layers = Vec::with_capacity(roots.len());
    for (index, root) in roots.iter().enumerate() {
        if writable_primary && index == 0 {
            layers.push(MemStore::open(root)?);
        } else {
            layers.push(MemStore::open_read_only(root)?);
        }
    }
    Ok(Some(layers))
}

/// Open a store's memory half and every FS parent layer read-only,
/// nearest-first. Directory-layout stores have no memory half and return
/// `None`.
pub fn open_memory_layers(
    store: &crate::object_store::ObjectStore,
) -> Result<Option<Vec<MemStore>>> {
    open_memory_layers_with_primary_mode(store, false)
}

/// Open the primary memory half once for runtime publication: the same handle
/// verifies the closure and later records/commits the anchor. Parent layers
/// remain read-only.
pub(crate) fn open_memory_layers_for_publication(
    store: &crate::object_store::ObjectStore,
) -> Result<Option<Vec<MemStore>>> {
    open_memory_layers_with_primary_mode(store, true)
}

impl MemoryRecordReader for LayeredMemoryReader<'_> {
    fn read_memory_record(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        for layer in &self.layers {
            match layer.read_memory_record(tag, hash) {
                Ok(body) => return Ok(body),
                Err(CasError::Missing(_)) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(CasError::Missing(format!(
            "mem record missing: {}",
            crate::hash::hash_to_hex(hash)
        )))
    }

    fn read_memory_record_raw(&self, hash: &Hash) -> Result<Vec<u8>> {
        for layer in &self.layers {
            match layer.read_memory_record_raw(hash) {
                Ok(raw) => return Ok(raw),
                Err(CasError::Missing(_)) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(CasError::Missing(format!(
            "mem record missing: {}",
            crate::hash::hash_to_hex(hash)
        )))
    }

    fn contains_memory_record(&self, hash: &Hash) -> bool {
        self.layers
            .iter()
            .any(|layer| layer.contains_memory_record(hash))
    }
}

/// Load a manifest by hash, resolving a v4 sparse chain to the dense form.
pub fn load_manifest_from_reader(
    store: &dyn MemoryRecordReader,
    manifest: &Hash,
) -> Result<Manifest> {
    let mut read = |h: &Hash| -> Result<Vec<u8>> {
        store.read_memory_record(MMAN_TAG, h).map_err(|e| match e {
            CasError::Missing(_) => CasError::Missing(format!(
                "manifest: parent manifest missing: {}",
                crate::hash::hash_to_hex(h)
            )),
            other => other,
        })
    };
    resolve_manifest(&mut read, manifest)
}

/// Load a manifest by hash, resolving a v4 sparse chain to the dense form.
/// v1–v3 decode directly; v4 resolves through the parent chain with the
/// fail-closed discipline of `resolve_manifest`. The result is read-only
/// material for consumers — it is never re-encoded or written back.
pub fn load_manifest(store: &MemStore, manifest: &Hash) -> Result<Manifest> {
    load_manifest_from_reader(store, manifest)
}

/// The mem-GC liveness walk for one anchor manifest: the anchor mman, its
/// mtail, its page chunks, and — through the v4 parent chain — every
/// ancestor's mman/mtail/chunks as well. The chain walk resolves only each
/// layer's own runs (no dense page map is ever built); the same fail-closed
/// discipline as `resolve_manifest` applies (missing parent, cycle, broken
/// depth, over-deep chain: loud error — the sweep refuses, nothing is
/// partially collected), and a walked v4 chain must root at a firecracker
/// full exactly as the resolver requires. A dense anchor with no v4 above
/// it stays usable on v1/v2/v3 as before. The zero chunk is the caller's
/// pre-inserted live entry, as before.
pub fn manifest_gc_live(
    read: &mut dyn FnMut(&Hash) -> Result<Vec<u8>>,
    anchor: &Hash,
) -> Result<Vec<Hash>> {
    let mut live = Vec::new();
    let mut visited = std::collections::BTreeSet::new();
    let mut cur = *anchor;
    let mut expect_depth: Option<u32> = None;
    let mut sparse_seen = false;
    loop {
        if !visited.insert(cur) {
            return Err(corrupt(format!(
                "mem gc: manifest parent chain revisits {} — a cycle, not a lineage",
                crate::hash::hash_to_hex(&cur)
            )));
        }
        let body = read(&cur)?;
        let head = manifest_head_body(&body)?;
        if let Some(d) = expect_depth {
            if head.depth != d {
                return Err(corrupt(format!(
                    "mem gc: parent chain depth breaks at {} (want {d}, got {})",
                    crate::hash::hash_to_hex(&cur),
                    head.depth
                )));
            }
        }
        live.push(cur);
        live.push(head.tail_hash);
        if head.version == MANIFEST_VERSION_FC_SPARSE {
            if head.depth > MANIFEST_MAX_DEPTH {
                return Err(corrupt(format!(
                    "mem gc: parent chain deeper than the {MANIFEST_MAX_DEPTH} hard cap at {}",
                    crate::hash::hash_to_hex(&cur)
                )));
            }
            sparse_seen = true;
            // This layer's own records only: the named (non-zero) chunk
            // hashes. Zero-run slots name the zero chunk (pre-inserted).
            let sp = decode_sparse_manifest(&body)?;
            live.extend(sp.block.hashes.iter().copied());
            cur = sp.parent;
            expect_depth = Some(head.depth - 1);
            continue;
        }
        // The dense chain end (v1–v3): every slot's chunk rides along. A
        // walked v4 chain must root at a firecracker full — the capture
        // refuses any other parent — while a directly anchored dense
        // manifest (QEMU v1/v2 included) is fine on its own.
        let m = decode_manifest(&body)?;
        if sparse_seen && m.version != MANIFEST_VERSION_FC {
            return Err(corrupt(
                "mem gc: sparse manifest chain root is not a firecracker manifest",
            ));
        }
        for b in &m.blocks {
            live.extend(b.page_hashes.iter().copied());
        }
        return Ok(live);
    }
}

/// One memory-closure record: its identity hash, its record tag
/// (`mman`/`mtail`/`chunk`) and its plaintext body. The bundle export
/// carries exactly these — identity-preserving, so a destination that
/// adopts them reproduces the source hashes byte for byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemClosureRecord {
    pub hash: Hash,
    pub tag: Vec<u8>,
    pub body: Vec<u8>,
}

/// Whether `tag` names a memory-closure record (the only tags a runtime
/// snapshot closure may contain — thint records are post-restore hints and
/// never ride the closure).
pub fn is_mem_closure_tag(tag: &[u8]) -> bool {
    tag == MMAN_TAG || tag == MTAIL_TAG || tag == CHUNK_TAG
}

/// A stored record's plaintext (tag, body), whatever encoding the store
/// keeps on the wire: a compressed-store c-record decodes exactly like the
/// fetch paths' `adopt` (identity is the plaintext hash either way).
fn closure_record_from_raw(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let (tag, body) = crate::pack_store::parse_mem_record(raw)?;
    match crate::compress::plain_tag(&tag) {
        Some(plain) => Ok((plain.to_vec(), crate::compress::decode(&body)?)),
        None => Ok((tag, body)),
    }
}

fn closure_identity_from_record<'a>(
    record: &crate::pack_store::MemRecordRef<'a>,
) -> Result<(&'a [u8], Option<Vec<u8>>)> {
    match crate::compress::plain_tag(record.tag) {
        Some(plain) => Ok((
            plain,
            Some(crate::compress::decode_with_prefix(record.body, plain)?),
        )),
        None => Ok((record.tag, None)),
    }
}

#[cfg(test)]
mod closure_identity_tests {
    use super::*;

    #[test]
    fn borrowed_and_prefixed_inputs_match_the_owned_identity() {
        let mut body = PAGE_SIZE.to_le_bytes().to_vec();
        body.extend_from_slice(&[0xab; PAGE_SIZE as usize]);
        let plain = crate::pack_store::encode_mem_record(CHUNK_TAG, &body).unwrap();
        let (ctag, cbody) =
            crate::compress::maybe_encode_with(CHUNK_TAG, &body, crate::compress::ALGO_LZ4)
                .expect("compressible page");
        let compressed = crate::pack_store::encode_mem_record(&ctag, &cbody).unwrap();
        for raw in [plain, compressed] {
            let record = crate::pack_store::parse_mem_record_ref(&raw).unwrap();
            let (owned_tag, owned_body) = crate::pack_store::parse_mem_record(&raw).unwrap();
            assert_eq!(record.tag, owned_tag);
            assert_eq!(record.body, owned_body);
            assert_eq!(record.tag_body, [owned_tag, owned_body].concat());

            let (tag, decoded) = closure_identity_from_record(&record).unwrap();
            let identity =
                Hash(*blake3::hash(decoded.as_deref().unwrap_or(record.tag_body)).as_bytes());
            let (plain_tag, plain_body) = closure_record_from_raw(&raw).unwrap();
            assert_eq!(tag, plain_tag);
            assert_eq!(identity, object_hash(&plain_tag, &plain_body));
        }
    }

    #[test]
    fn borrowed_parser_retains_checksum_and_framing_failures() {
        let raw =
            crate::pack_store::encode_mem_record(CHUNK_TAG, &PAGE_SIZE.to_le_bytes()).unwrap();
        for index in [0, raw.len() - 1] {
            let mut damaged = raw.clone();
            damaged[index] ^= 1;
            assert!(crate::pack_store::parse_mem_record_ref(&damaged).is_err());
            assert!(crate::pack_store::parse_mem_record(&damaged).is_err());
        }
    }
}

/// Collect one snapshot's complete memory closure as identity-preserving
/// records: the anchor mman, its mtail, its page chunks, and — through a
/// v4 sparse parent chain — every ancestor layer's mman/mtail/chunks as
/// well, plus the zero chunk every zero slot names. Records are deduped
/// and ordered by hash, so the result is a deterministic function of the
/// closure's content. Every record is read from the store, framed and
/// checksum-verified (`parse_mem_record`), tag-checked against the closure
/// whitelist, and re-hashed against its identity — a corrupted or
/// mis-tagged source record is a loud error, never an exported one. The
/// walk is `manifest_gc_live`'s, so the same fail-closed chain discipline
/// applies (missing parent, cycle, broken depth, over-deep chain).
pub fn memory_closure_records(
    store: &dyn MemoryRecordReader,
    anchor: &Hash,
) -> Result<Vec<MemClosureRecord>> {
    let mut live = manifest_gc_live(
        &mut |h: &Hash| store.read_memory_record(MMAN_TAG, h),
        anchor,
    )?;
    // The zero chunk is the caller's pre-inserted live entry: every zero
    // slot in every manifest names it.
    live.push(zero_chunk_hash());
    let mut hashes = live;
    hashes.sort_unstable();
    hashes.dedup();
    let mut out = Vec::with_capacity(hashes.len());
    for hash in hashes {
        let raw = store.read_memory_record_raw(&hash)?;
        let (tag, body) = closure_record_from_raw(&raw)?;
        if !is_mem_closure_tag(&tag) {
            return Err(corrupt(format!(
                "memory closure: record {} carries tag '{}' outside the closure whitelist",
                crate::hash::hash_to_hex(&hash),
                String::from_utf8_lossy(&tag)
            )));
        }
        let identity = object_hash(&tag, &body);
        if identity != hash {
            return Err(corrupt(format!(
                "memory closure: record {} re-hashes to {identity}",
                crate::hash::hash_to_hex(&hash)
            )));
        }
        out.push(MemClosureRecord { hash, tag, body });
    }
    Ok(out)
}

/// Verify that `store` holds the complete memory closure for every anchor
/// in `refs`: each anchor's chain resolves fail-closed (missing parent,
/// cycle, broken depth, over-deep chain, non-FC root under a walked chain),
/// every closure record — mman/mtail/chunk, plus the zero chunk — is
/// present, tag-correct, checksum-clean and re-hashes to its identity.
/// Returns the number of distinct records verified. A runtime snapshot
/// whose memory is incomplete is a loud error: callers must never publish
/// a commit naming it.
pub fn verify_memory_closure(store: &dyn MemoryRecordReader, refs: &[Hash]) -> Result<usize> {
    #[derive(Default)]
    struct ClosureProfile {
        read_us: std::sync::atomic::AtomicU64,
        decode_us: std::sync::atomic::AtomicU64,
        hash_us: std::sync::atomic::AtomicU64,
    }

    let profile_enabled =
        std::env::var_os("AGENTVFS_RUNTIME_PROFILE").is_some_and(|value| value == "1");
    let profile = ClosureProfile::default();
    let total_started = std::time::Instant::now();
    fn verify_record(
        store: &dyn MemoryRecordReader,
        hash: &Hash,
        profile: &ClosureProfile,
        enabled: bool,
    ) -> Result<()> {
        let read_started = enabled.then(std::time::Instant::now);
        let raw = store.read_memory_record_raw(hash)?;
        let decode_started = enabled.then(std::time::Instant::now);
        if let Some(started) = read_started {
            profile.read_us.fetch_add(
                started.elapsed().as_micros() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        let record = crate::pack_store::parse_mem_record_ref(&raw)?;
        let (tag, decoded) = closure_identity_from_record(&record)?;
        let hash_started = enabled.then(std::time::Instant::now);
        if let Some(started) = decode_started {
            profile.decode_us.fetch_add(
                started.elapsed().as_micros() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        if !is_mem_closure_tag(tag) {
            return Err(corrupt(format!(
                "memory closure: record {} carries tag '{}' outside the closure whitelist",
                crate::hash::hash_to_hex(hash),
                String::from_utf8_lossy(tag)
            )));
        }
        let identity =
            Hash(*blake3::hash(decoded.as_deref().unwrap_or(record.tag_body)).as_bytes());
        if let Some(started) = hash_started {
            profile.hash_us.fetch_add(
                started.elapsed().as_micros() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        if identity != *hash {
            return Err(corrupt(format!(
                "memory closure: record {} re-hashes to {identity}",
                crate::hash::hash_to_hex(hash)
            )));
        }
        Ok(())
    }

    let mut all: std::collections::BTreeSet<Hash> = std::collections::BTreeSet::new();
    for anchor in refs {
        let live = manifest_gc_live(
            &mut |h: &Hash| store.read_memory_record(MMAN_TAG, h),
            anchor,
        )?;
        all.extend(live);
    }
    all.insert(zero_chunk_hash());
    let hashes: Vec<Hash> = all.iter().copied().collect();
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(8)
        .min(hashes.len());
    if workers <= 1 {
        for hash in &hashes {
            verify_record(store, hash, &profile, profile_enabled)?;
        }
        return Ok(all.len());
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel();
    let profile = &profile;
    let mut results = std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let next = &next;
            let hashes = &hashes;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(hash) = hashes.get(index) else {
                    break;
                };
                if tx
                    .send((index, verify_record(store, hash, profile, profile_enabled)))
                    .is_err()
                {
                    break;
                }
            });
        }
        drop(tx);
        rx.into_iter().collect::<Vec<_>>()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    for (_, result) in results {
        result?;
    }
    if profile_enabled {
        eprintln!(
            "agentvfs-profile closure records={} read_us={} decode_us={} hash_us={} total_us={}",
            all.len(),
            profile.read_us.load(std::sync::atomic::Ordering::Relaxed),
            profile.decode_us.load(std::sync::atomic::Ordering::Relaxed),
            profile.hash_us.load(std::sync::atomic::Ordering::Relaxed),
            total_started.elapsed().as_micros()
        );
    }
    Ok(all.len())
}

/// The sparse capture's run builder: fold `(present, walked)` — the walk's
/// per-slot present bits and chunk hashes — into merged ascending runs.
/// A present slot whose hash is the zero chunk rides a ZERO-OVERRIDE run
/// (the parent's slot there may be non-zero; absent would inherit stale
/// bytes); a present dedup-HIT slot records its hash like any other
/// non-zero slot; an absent slot produces no record at all. The two lists
/// come out globally ascending and disjoint.
pub(crate) fn runs_from_present_walked(
    present: &[bool],
    walked: &[Hash],
    zero: Hash,
) -> (Vec<SparseRun>, Vec<Hash>, Vec<SparseRun>) {
    debug_assert_eq!(present.len(), walked.len());
    let mut nz_runs: Vec<SparseRun> = Vec::new();
    let mut hashes: Vec<Hash> = Vec::new();
    let mut z_runs: Vec<SparseRun> = Vec::new();
    for (slot, (&is_present, &h)) in present.iter().zip(walked.iter()).enumerate() {
        if !is_present {
            continue;
        }
        let slot = slot as u64;
        if h == zero {
            match z_runs.last_mut() {
                Some(r) if r.start + r.len == slot => r.len += 1,
                _ => z_runs.push(SparseRun {
                    start: slot,
                    len: 1,
                }),
            }
        } else {
            match nz_runs.last_mut() {
                Some(r) if r.start + r.len == slot => r.len += 1,
                _ => nz_runs.push(SparseRun {
                    start: slot,
                    len: 1,
                }),
            }
            hashes.push(h);
        }
    }
    (nz_runs, hashes, z_runs)
}

// -- thint codec (Phase 11 Design item 4) --------------------------------------
//
// The serve's touched-set, recorded so a later restore of the SAME snapshot
// can prefetch the pages a previous run actually used. Zero-served slots are
// never recorded: there is nothing to prefetch for them, and the zero chunk
// is not in the export artifact's chunk sequence, so a hinted fetch of it
// would fail loudly. Discovery is explicit (the orchestrator threads the
// hash) — the manifest is not trailing-extensible, so the hints ride their
// own record named by content like every other record.

/// One block's slice of a `thint` record: the ramblock name and its
/// COPY-served slot bitmap (bit i = slot i was filled via UFFDIO_COPY).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThintBlock {
    pub name: Vec<u8>,
    pub bitmap: Vec<u8>,
}

/// A decoded `thint` record: the touched-set plus the manifest hash it was
/// recorded against (the serve-side loader refuses a record naming any
/// other manifest — a mismatched hint set would prefetch the wrong pages).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thint {
    pub manifest: Hash,
    pub blocks: Vec<ThintBlock>,
}

/// Encode: `manifest_hash(32) ‖ le32 block_count ‖ per block { u8 name_len
/// ‖ name ‖ le32 bitmap_len ‖ bitmap }`. `bitmaps` lines up with
/// `m.blocks` by index, one ceil(page_count/8) bitmap per block.
pub fn encode_thint(manifest: &Hash, m: &Manifest, bitmaps: &[Vec<u8>]) -> Result<Vec<u8>> {
    if bitmaps.len() != m.blocks.len() {
        return Err(CasError::InvalidInput(format!(
            "thint: {} bitmaps for {} manifest blocks",
            bitmaps.len(),
            m.blocks.len()
        )));
    }
    if m.blocks.len() > u32::MAX as usize {
        return Err(CasError::InvalidInput("thint: too many ramblocks".into()));
    }
    let mut b = Vec::new();
    b.extend_from_slice(&manifest.0);
    b.extend_from_slice(&(m.blocks.len() as u32).to_le_bytes());
    for (blk, bitmap) in m.blocks.iter().zip(bitmaps) {
        if blk.name.is_empty() || blk.name.len() > u8::MAX as usize {
            return Err(CasError::InvalidInput("thint: ramblock name length".into()));
        }
        let want = blk.page_hashes.len().div_ceil(8);
        if bitmap.len() != want {
            return Err(CasError::InvalidInput(format!(
                "thint: ramblock '{}' bitmap {} bytes, want {want}",
                String::from_utf8_lossy(&blk.name),
                bitmap.len()
            )));
        }
        b.push(blk.name.len() as u8);
        b.extend_from_slice(&blk.name);
        b.extend_from_slice(&(bitmap.len() as u32).to_le_bytes());
        b.extend_from_slice(bitmap);
    }
    Ok(b)
}

/// Strict decode, the manifest codec's discipline: every length is checked
/// before it is trusted and trailing bytes are rejected (no in-place
/// extension — a format change is a new record, not a parser guess).
pub fn decode_thint(body: &[u8]) -> Result<Thint> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize, what: &str| -> Result<&[u8]> {
        if body.len() - *pos < n {
            return Err(corrupt(format!("thint: short {what}")));
        }
        let s = &body[*pos..*pos + n];
        *pos += n;
        Ok(s)
    };
    let mut manifest = [0u8; 32];
    manifest.copy_from_slice(take(&mut pos, 32, "manifest hash")?);
    let block_count = {
        let s = take(&mut pos, 4, "block_count")?;
        u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize
    };
    let mut blocks = Vec::with_capacity(block_count.min(64));
    for _ in 0..block_count {
        let name_len = take(&mut pos, 1, "name_len")?[0] as usize;
        let name = take(&mut pos, name_len, "name")?.to_vec();
        let bitmap_len = {
            let s = take(&mut pos, 4, "bitmap_len")?;
            u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize
        };
        let bitmap = take(&mut pos, bitmap_len, "bitmap")?.to_vec();
        blocks.push(ThintBlock { name, bitmap });
    }
    if pos != body.len() {
        return Err(corrupt("thint: trailing bytes"));
    }
    Ok(Thint {
        manifest: Hash(manifest),
        blocks,
    })
}

/// The serve-side hints loader: read the record, strict-decode it, then pin
/// it to the manifest being served. The embedded manifest hash must match
/// (loud, per P5's spirit — better no prefetch than a silently wrong one)
/// and every named block must line up with the manifest's geometry.
pub fn load_thint(store: &MemStore, hints: &Hash, manifest: &Hash, m: &Manifest) -> Result<Thint> {
    let body = store.read_record(THINT_TAG, hints)?;
    let t = decode_thint(&body)?;
    if t.manifest != *manifest {
        return Err(corrupt(format!(
            "thint {hints}: recorded against manifest {}, serving {manifest}",
            t.manifest
        )));
    }
    for tb in &t.blocks {
        let Some(blk) = m.blocks.iter().find(|b| b.name == tb.name) else {
            return Err(corrupt(format!(
                "thint: ramblock '{}' not in the served manifest",
                String::from_utf8_lossy(&tb.name)
            )));
        };
        let want = blk.page_hashes.len().div_ceil(8);
        if tb.bitmap.len() != want {
            return Err(corrupt(format!(
                "thint: ramblock '{}' bitmap {} bytes, the manifest wants {want}",
                String::from_utf8_lossy(&tb.name),
                tb.bitmap.len()
            )));
        }
    }
    Ok(t)
}

/// Export a thint record in its self-framing wire form (Phase 11 R2:
/// discovery is explicit — the orchestrator moves the touched-set record
/// to the origin as a plain file, and a fetching serve on a fresh store
/// adopts it back with `adopt_thint_record` (the serve's `--hints-file`).
/// The export artifact itself stays manifest-keyed (mman ‖ mtail ‖
/// chunks); post-restore records never ride it.
pub fn export_thint_record<W: Write>(store: &MemStore, thint: &Hash, w: &mut W) -> Result<u64> {
    let body = store.read_record(THINT_TAG, thint)?;
    let rec = crate::pack_store::encode_mem_record(THINT_TAG, &body)?;
    w.write_all(&rec).map_err(CasError::Io)?;
    w.flush().map_err(CasError::Io)?;
    Ok(rec.len() as u64)
}

/// Verify and adopt a thint record's wire form (a serve `--hints-file`):
/// exact framing + blake3 checksum (`parse_mem_record`), the tag pinned,
/// then a dedup-safe store append. Returns the record's identity hash for
/// `load_thint` — the manifest pinning happens there, against the
/// manifest being served (a hints file recorded against another manifest
/// is that loader's loud error).
pub fn adopt_thint_record(store: &mut MemStore, bytes: &[u8]) -> Result<Hash> {
    let (tag, body) = crate::pack_store::parse_mem_record(bytes)?;
    if tag != THINT_TAG {
        return Err(CasError::InvalidInput(format!(
            "thint record file: tag mismatch (want '{}', got '{}')",
            String::from_utf8_lossy(THINT_TAG),
            String::from_utf8_lossy(&tag)
        )));
    }
    store.write_record(THINT_TAG, &body)
}

// -- split -------------------------------------------------------------------

/// Parse a stopped-VM `migrate file:` stream, append its pages/tail/manifest
/// to the store (deduplicated), commit, and return the manifest hash.
/// Strict: anything outside the documented 8.2.2 shape (unknown flags,
/// config subsections, compression/multifd capabilities, truncation) is a
/// loud error, never a guess. The single-threaded form of
/// `split_stream_with` (`--hash-threads 1`).
pub fn split_stream<R: Read>(r: &mut R, store: &mut MemStore) -> Result<Hash> {
    split_stream_with(r, store, 1)
}

/// The default hash-pool width (Phase 11): one hasher per core, capped at 8.
/// Past that the single writer thread (append + index, no hashing) is the
/// bottleneck and extra hashers only grow the bounded queues.
pub fn default_hash_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8)
}

/// `split_stream` with a selectable hashing path (Phase 11 Design item 2).
/// `hash_threads <= 1` is the original sequential parse — hashing fused
/// into the store append, no channels; `>= 2` runs the parse → hasher pool
/// → writer pipeline (`hash_pool`). Same input stream → byte-identical
/// manifest for any width: chunk identity is content, and slot assignments
/// are applied in parse order even though pages complete out of order. Only
/// mem.pack's append order (semantically void — all reads are by-hash
/// positional) may differ across widths.
pub fn split_stream_with<R: Read>(
    r: &mut R,
    store: &mut MemStore,
    hash_threads: usize,
) -> Result<Hash> {
    let zero = zero_chunk_hash();
    store.write_record(CHUNK_TAG, &zero_chunk_body())?;
    if hash_threads <= 1 {
        let mut sink = InlineSink { store, zero };
        let parsed = parse_stream(r, &mut sink)?;
        return finish_split(store, parsed);
    }
    let (mut parsed, page_hashes) = hash_pool(hash_threads, store, |sink| parse_stream(r, sink))?;
    // The writer thread filled the slot vectors (sized by Declare messages
    // at MEM_SIZE); the parse thread owns the rest of the block geometry.
    if page_hashes.len() != parsed.blocks.len() {
        return Err(corrupt("hash pool: block count changed mid-parse"));
    }
    for (blk, hashes) in parsed.blocks.iter_mut().zip(page_hashes) {
        blk.page_hashes = hashes;
    }
    finish_split(store, parsed)
}

/// What the parse phase extracts from a migration stream: everything the
/// manifest needs, minus what went straight to the store (page chunks flow
/// through the PageSink; tail/manifest records through finish_split).
/// pub(crate): memsnap_mapped's parse produces the same epilogue input.
pub(crate) struct ParsedStream {
    pub(crate) prefix: Vec<u8>,
    pub(crate) section_id: u32,
    pub(crate) instance_id: u32,
    pub(crate) version_id: u32,
    pub(crate) blocks: Vec<BlockManifest>,
    pub(crate) tail: Vec<u8>,
}

fn parse_stream<R: Read>(r: &mut R, sink: &mut dyn PageSink) -> Result<ParsedStream> {
    // Prefix: magic ‖ version ‖ config section, captured verbatim.
    let mut prefix = rd_exact(r, 8, "stream header")?;
    if be32_at(&prefix, 0)? != VM_FILE_MAGIC {
        return Err(corrupt("bad stream magic (not a QEMU vmstate)"));
    }
    if be32_at(&prefix, 4)? != VM_FILE_VERSION {
        return Err(corrupt("stream version != 3"));
    }
    // The configuration section is special-cased in QEMU: 0x07 followed by
    // the bare vmstate body (be32 name_len ‖ machine name ‖ subsections) —
    // NO section_id/idstr/instance/version header and NO 0x7e footer
    // (qemu_savevm_send_configuration does not go through
    // save_section_header/footer; confirmed against the gate's real 8.2.2
    // stream — the first parser revision wrongly demanded a full header).
    let t = rd_u8(r, "config section")?;
    if t != CONFIGURATION {
        return Err(corrupt(format!(
            "expected config section 0x07, got 0x{t:02x}"
        )));
    }
    prefix.push(t);
    let nlen = rd_be32(r, "machine name len")?;
    prefix.extend_from_slice(&nlen.to_be_bytes());
    if nlen == 0 || nlen > 4096 {
        return Err(corrupt(format!("machine name length {nlen}")));
    }
    let name = rd_exact(r, nlen as usize, "machine name")?;
    prefix.extend_from_slice(&name);
    // Subsections (target-page-bits / capabilities / uuid) appear only with
    // non-default migration options; refuse them loudly. Any other byte is
    // the NEXT section's type — hand it to the section loop.
    let pending = rd_u8(r, "config subsections or next section")?;
    if pending == SUBSECTION {
        return Err(corrupt(
            "config subsections unsupported (a migration capability is enabled)",
        ));
    }

    // Ram sections, then the verbatim device tail.
    let mut section_id = None;
    let mut instance_id = 0u32;
    let mut version_id = 0u32;
    let mut blocks: Vec<BlockManifest> = Vec::new();
    let mut mem_size_seen = false;
    // The current ramblock context persists ACROSS ram sections: QEMU's
    // CONTINUE flag means "same block as the previous record" even when the
    // previous record was in an earlier section (sections split mid-run).
    let mut cur_block: Option<usize> = None;
    let mut ram_done = false;
    let tail: Vec<u8>;
    // The byte after the config body is the first section's type (already
    // read; it belongs to the ram sections / tail, not to the prefix).
    let mut next_type = Some(pending);
    loop {
        let t = match next_type.take() {
            Some(t) => t,
            None => rd_u8(r, "section header")?,
        };
        match t {
            SECTION_START | SECTION_FULL => {
                let sid = rd_be32(r, "section id")?;
                let ilen = rd_u8(r, "section idstr len")?;
                let idstr = rd_exact(r, ilen as usize, "section idstr")?;
                let inst = rd_be32(r, "section instance")?;
                let ver = rd_be32(r, "section version")?;
                if idstr == b"ram" && section_id.is_none() && !ram_done {
                    section_id = Some(sid);
                    instance_id = inst;
                    version_id = ver;
                    parse_ram_body(
                        r,
                        sid,
                        true,
                        &mut mem_size_seen,
                        &mut blocks,
                        &mut cur_block,
                        sink,
                    )?;
                } else {
                    // First non-ram section header: the device tail starts
                    // here and runs to end of stream, never parsed.
                    let mut tailb = vec![t];
                    tailb.extend_from_slice(&sid.to_be_bytes());
                    tailb.push(ilen);
                    tailb.extend_from_slice(&idstr);
                    tailb.extend_from_slice(&inst.to_be_bytes());
                    tailb.extend_from_slice(&ver.to_be_bytes());
                    r.read_to_end(&mut tailb).map_err(CasError::Io)?;
                    tail = tailb;
                    break;
                }
            }
            SECTION_PART | SECTION_END => {
                let sid = rd_be32(r, "section id")?;
                match section_id {
                    Some(ram_sid) if sid == ram_sid && !ram_done => {
                        parse_ram_body(
                            r,
                            sid,
                            false,
                            &mut mem_size_seen,
                            &mut blocks,
                            &mut cur_block,
                            sink,
                        )?;
                        if t == SECTION_END {
                            ram_done = true;
                        }
                    }
                    _ => {
                        return Err(corrupt(format!(
                            "ram part/end section with unexpected id {sid}"
                        )))
                    }
                }
            }
            QEMU_VM_COMMAND => {
                // QEMU 11 emits this between ram sections at the end of a
                // default precopy: a destination directive, not state —
                // skip it (the join's regenerated stream is loadable
                // without it). Any other command is off the supported
                // path, loud.
                let cmd = rd_be16(r, "migration command id")?;
                let len = rd_be16(r, "migration command len")?;
                let _data = rd_exact(r, len as usize, "migration command data")?;
                if cmd != MIG_CMD_SWITCHOVER_START {
                    return Err(corrupt(format!(
                        "unsupported migration command {cmd} (len {len})"
                    )));
                }
            }
            0x00 => {
                // EOF where a section header was expected: legal only with
                // no device sections at all (not the gate's shape, but the
                // loader accepts it).
                let mut tailb = vec![0x00u8];
                r.read_to_end(&mut tailb).map_err(CasError::Io)?;
                tail = tailb;
                break;
            }
            other => {
                return Err(corrupt(format!(
                    "unexpected section type 0x{other:02x} (mapped-ram streams \
                     belong to the mapped parser; newer section types are off \
                     the supported path)"
                )))
            }
        }
    }
    if section_id.is_none() || !mem_size_seen {
        return Err(corrupt("stream holds no ram section"));
    }
    if blocks.is_empty() {
        return Err(corrupt("ram section declares no ramblocks"));
    }
    Ok(ParsedStream {
        prefix,
        section_id: section_id.unwrap_or(0),
        instance_id,
        version_id,
        blocks,
        tail,
    })
}

/// Shared split epilogue: the device tail as one `mtail` record, the
/// manifest, and the single commit (P3's durability shape: a crash mid-split
/// leaves unindexed bytes recovery ignores). pub(crate): the mapped-ram
/// split (memsnap_mapped.rs) lands the identical record set.
pub(crate) fn finish_split(store: &mut MemStore, parsed: ParsedStream) -> Result<Hash> {
    let ParsedStream {
        prefix,
        section_id,
        instance_id,
        version_id,
        blocks,
        tail,
    } = parsed;
    // The tail object and the paired FS root (Phase 6's structural claim,
    // lifted out of the tail's AVFSST01 blob into first-class fields).
    let (branch, fs_root) = extract_fs_pair(&tail);
    let mut tbody = (tail.len() as u64).to_le_bytes().to_vec();
    tbody.extend_from_slice(&tail);
    let tail_hash = store.write_record(MTAIL_TAG, &tbody)?;

    let manifest = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix,
        section_id,
        instance_id,
        version_id,
        blocks,
        tail_hash,
        branch,
        fs_root,
    };
    let mbody = encode_manifest(&manifest)?;
    let mhash = store.write_record(MMAN_TAG, &mbody)?;
    store.commit()?;
    Ok(mhash)
}

/// One ram section body: MEM_SIZE (first section only) then page records to
/// EOS, then the section footer. Page content and slot assignments go
/// through the sink: the inline store append, or Phase 11's hash pool.
fn parse_ram_body<R: Read>(
    r: &mut R,
    sid: u32,
    first: bool,
    mem_size_seen: &mut bool,
    blocks: &mut Vec<BlockManifest>,
    cur: &mut Option<usize>,
    sink: &mut dyn PageSink,
) -> Result<()> {
    loop {
        let v = rd_be64(r, "ram record")?;
        let flags = v & FLAG_MASK;
        let off = v & !FLAG_MASK;
        match flags {
            f if f == RAM_SAVE_FLAG_MEM_SIZE => {
                if !first || *mem_size_seen {
                    return Err(corrupt("misplaced MEM_SIZE record"));
                }
                *mem_size_seen = true;
                let mut remaining = off; // the record's address field = total bytes
                while remaining > 0 {
                    let nlen = rd_u8(r, "ramblock name len")?;
                    let name = rd_exact(r, nlen as usize, "ramblock name")?;
                    let used = rd_be64(r, "ramblock length")?;
                    if used == 0 || used % PAGE_SIZE != 0 || used > remaining {
                        return Err(corrupt(format!("ramblock geometry {used}")));
                    }
                    blocks.push(BlockManifest {
                        name,
                        used_length: used,
                        page_hashes: Vec::new(), // the sink sizes and fills it
                    });
                    sink.declare(blocks.last_mut().expect("just pushed"))?;
                    remaining -= used;
                }
            }
            f if f == RAM_SAVE_FLAG_EOS => {
                let ft = rd_u8(r, "section footer")?;
                if ft != SECTION_FOOTER {
                    return Err(corrupt(format!("bad section footer 0x{ft:02x}")));
                }
                let fsid = rd_be32(r, "section footer id")?;
                if fsid != sid {
                    return Err(corrupt("section footer id mismatch"));
                }
                return Ok(());
            }
            f if f & !(RAM_SAVE_FLAG_CONTINUE) == RAM_SAVE_FLAG_PAGE
                || f & !(RAM_SAVE_FLAG_CONTINUE) == RAM_SAVE_FLAG_ZERO =>
            {
                let is_page = f & RAM_SAVE_FLAG_PAGE != 0;
                if f & RAM_SAVE_FLAG_CONTINUE == 0 {
                    let nlen = rd_u8(r, "page block name len")?;
                    let name = rd_exact(r, nlen as usize, "page block name")?;
                    *cur = blocks.iter().position(|b| b.name == name);
                    if cur.is_none() {
                        return Err(corrupt(format!(
                            "page in undeclared ramblock '{}'",
                            String::from_utf8_lossy(&name)
                        )));
                    }
                }
                let bi = (*cur).ok_or_else(|| corrupt("page record before any block"))?;
                if off >= blocks[bi].used_length {
                    return Err(corrupt(format!(
                        "page offset {off} past ramblock '{}'",
                        String::from_utf8_lossy(&blocks[bi].name)
                    )));
                }
                let slot = (off / PAGE_SIZE) as usize;
                if is_page {
                    let page = rd_exact(r, PAGE_SIZE as usize, "page payload")?;
                    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                    body.extend_from_slice(&page);
                    sink.page(blocks, bi, slot, body)?;
                } else {
                    let zb = rd_u8(r, "zero record")?;
                    if zb != 0 {
                        return Err(corrupt("ZERO record with nonzero byte"));
                    }
                    sink.zero(blocks, bi, slot)?;
                }
            }
            other => {
                return Err(corrupt(format!(
                    "unsupported ram record flags 0x{other:x} (xbzrle/compress/\
                     multifd/rdma are off the supported path)"
                )))
            }
        }
    }
}

/// Where a parsed page goes. The sequential split (`InlineSink`) appends to
/// the store and fills the manifest slot in place; the Phase 11 parallel
/// split (`PoolSink`) ships the body to the hash pool and lets the writer
/// thread apply the slot in parse order. `blocks` is the parse thread's
/// BlockManifest vec — only the inline sink writes into it (the pool's
/// writer owns the real slot vectors; the parse-side page_hashes stay empty
/// until final assembly in split_stream_with).
pub(crate) trait PageSink {
    /// A ramblock declaration from MEM_SIZE: the sink sizes the slot storage.
    fn declare(&mut self, block: &mut BlockManifest) -> Result<()>;
    /// A non-zero page record; body = le64(4096) ‖ page bytes.
    fn page(
        &mut self,
        blocks: &mut [BlockManifest],
        block: usize,
        slot: usize,
        body: Vec<u8>,
    ) -> Result<()>;
    /// A zero slot assignment (ZERO record); never hashed, never stored.
    fn zero(&mut self, blocks: &mut [BlockManifest], block: usize, slot: usize) -> Result<()>;
}

/// The original split path (`--hash-threads 1`): hashing fused into the
/// store append, slots filled in place, no channels. pub(crate): the
/// mapped-ram split uses it for its own single-threaded form.
pub(crate) struct InlineSink<'a> {
    pub(crate) store: &'a mut MemStore,
    pub(crate) zero: Hash,
}

impl PageSink for InlineSink<'_> {
    fn declare(&mut self, block: &mut BlockManifest) -> Result<()> {
        block.page_hashes = vec![self.zero; (block.used_length / PAGE_SIZE) as usize];
        Ok(())
    }

    fn page(
        &mut self,
        blocks: &mut [BlockManifest],
        block: usize,
        slot: usize,
        body: Vec<u8>,
    ) -> Result<()> {
        let h = self.store.write_record(CHUNK_TAG, &body)?;
        blocks[block].page_hashes[slot] = h; // duplicates: last writer wins
        Ok(())
    }

    fn zero(&mut self, blocks: &mut [BlockManifest], block: usize, slot: usize) -> Result<()> {
        blocks[block].page_hashes[slot] = self.zero;
        Ok(())
    }
}

// -- Phase 11: the parallel hash pool -----------------------------------------
//
// Three-stage pipeline over std::thread + mpsc (no new crates; spec Design
// item 2). The parse thread (unchanged cursor logic) hands each non-zero
// page's chunk body to N hasher threads through a bounded sync_channel; the
// hashers compute blake3(tag ‖ body) — and, on a compressed store, encode
// the record (P20-F1: lz4, the mem policy codec) — the only pure work — and
// forward (seq, hash, body, record?) to a single writer thread; the writer
// alone touches the
// store (append order is unconstrained: every read is by-hash positional)
// and applies slot assignments directly under a per-slot max-seq gate
// (p84): highest seq = parse-last, so duplicate slots stay last-writer-
// wins in PARSE order regardless of completion order. Zero records bypass
// the pool (never hashed) but still carry a seq straight to the writer,
// keeping the seq space total over every slot assignment — a page→zero
// duplicate pair
// resolves the same as under the inline path. mem.pack's byte order may
// differ across pool widths; the record content set and the manifest bytes
// cannot.
//
// The live split's zero-copy feed (WorkMsg::RefBatch) rides the same pipeline
// with a different work item: no body crosses either channel up-front —
// the feed names a page by its slot, the hashers read the bytes in place
// through the shared PageSource (the paused VM's read-only guest mapping)
// and hash them incrementally (tag ‖ le64(4096) ‖ page — the identical
// digest), and a body is built (the ONE 4 KiB copy) only for a dedup MISS,
// classified against the store's live index (the p66 two-tier handle — the
// small delta map, then a lock-free binary search over the mmap'd base
// table; no store-sized key-set clone, no per-page lock against a
// store-sized map — and the writer's appends are visible to the next
// lookup). Hits ship the bare hash; the writer appends nothing — the same
// decision its own index check would make. p82: on the defer-land arm the
// miss copy moves INTO the hashers (each writes a reserved defer-arena
// span; the writer only indexes it) — the GiB-scale miss volume copies at
// pool width instead of one serial writer memcpy. p85: with the copies
// parallel, the per-page channel handoffs became the contention floor
// (the p84 width probe: c2 2750→596 ms t1→t16, a 3.5× per-hasher
// degradation) — Refs now cross the work channel as REF_BATCH runs and
// completions return as DoneMsg::Batch; dispatch order never affects
// semantics (the p84 max-seq gate is arrival-order-independent).

/// Where a work item's page bytes live on the mapped live path: slot →
/// mapped bytes. The mapping is PROT_READ MAP_SHARED over the paused VM's
/// guest_mem memfd — content frozen for the split's duration (the VM is
/// paused; the mapping is read-only), valid from any thread — so hashers
/// borrow the bytes in place instead of receiving an owned copy through
/// the channel. (memsnap_fc::LivePages is the only implementation.)
pub(crate) trait PageSource: Send + Sync {
    fn page(&self, slot: usize) -> &[u8];
}

/// One non-zero page's work item in parse order. `Body` is the copy path
/// (the QEMU and file splits): the chunk body le64(4096) ‖ page bytes,
/// owned. `RefBatch` is the mapped live path: just the slots — the
/// hasher resolves the bytes through the pool's shared PageSource, reuses a
/// contiguous hash input, and copies a dedup MISS for landing.
/// p85: refs ride ONE channel message per REF_BATCH run — the p84 width
/// probe (c2 hash_walk 2750→596 ms t1→t16, a 3.5× per-hasher degradation)
/// showed the per-page handoffs (shared-mutex dequeue + sync_channel
/// send/recv, ~1 µs/page each side) are the pool's contention floor;
/// batching cuts both 64×. Dispatch order never affects semantics: the
/// writer's per-slot max-seq gate (p84) is arrival-order-independent.
enum WorkMsg {
    Body {
        seq: u64,
        block: usize,
        slot: usize,
        body: Vec<u8>,
    },
    /// (seq, block, slot) run, parse order preserved within the batch.
    RefBatch(Vec<(u64, usize, usize)>),
}

/// The hasher-side context of the mapped live feed: where a slot's bytes
/// live and the live-or-snapshot index that classifies hit/miss before any
/// MISS is copied for landing. The writer remains the append-time dedup authority.
#[derive(Clone)]
enum CaptureIndex {
    Live(Arc<TieredIndex>),
    Snapshot(Arc<LandProbe>),
}

impl CaptureIndex {
    fn contains(&self, hash: &Hash) -> bool {
        match self {
            Self::Live(index) => index.contains(hash),
            Self::Snapshot(index) => index.contains(hash),
        }
    }
}

#[derive(Clone)]
struct LiveCtx {
    pages: Arc<dyn PageSource>,
    index: CaptureIndex,
    miss_claims: Option<Arc<Mutex<std::collections::HashSet<Hash>>>>,
}

impl LiveCtx {
    fn miss_needs_record(&self, hash: &Hash) -> bool {
        if self.index.contains(hash) {
            return false;
        }
        match &self.miss_claims {
            Some(claims) => claims
                .lock()
                .expect("hash pool: deferred MISS claims poisoned")
                .insert(*hash),
            None => true,
        }
    }
}

#[derive(Clone, Copy)]
struct RefCacheEntry {
    fingerprint: u64,
    source_slot: usize,
    hash: Hash,
    miss: bool,
}

/// Per-hasher hash reuse for one uncompressed deferred capture. Slots name
/// immutable source pages; a fingerprint selects a candidate, but only a full
/// page comparison permits reuse. Cached MISSes are claimed again so repeated
/// content does not allocate duplicate arena spans.
struct RefCache {
    entries: [Option<RefCacheEntry>; 32],
}

impl RefCache {
    fn new() -> Self {
        Self {
            entries: [None; 32],
        }
    }

    fn get(&self, pages: &dyn PageSource, slot: usize, fingerprint: u64) -> Option<RefCacheEntry> {
        let entry = self.entries[fingerprint as usize & 31]?;
        if entry.fingerprint == fingerprint && pages.page(entry.source_slot) == pages.page(slot) {
            Some(entry)
        } else {
            None
        }
    }

    fn insert(&mut self, slot: usize, fingerprint: u64, hash: Hash, miss: bool) {
        self.entries[fingerprint as usize & 31] = Some(RefCacheEntry {
            fingerprint,
            source_slot: slot,
            hash,
            miss,
        });
    }
}

fn ref_fingerprint(page: &[u8]) -> u64 {
    let mut fingerprint = 0xcbf29ce484222325u64;
    for (i, off) in [0, 1024, 2048, 3072, PAGE_SIZE as usize - 8]
        .into_iter()
        .enumerate()
    {
        let word = u64::from_le_bytes(page[off..off + 8].try_into().expect("page word"));
        fingerprint ^= word.rotate_left((i * 13) as u32);
        fingerprint = fingerprint.wrapping_mul(0x100000001b3);
    }
    fingerprint
}

/// Everything the writer thread learns, over one bounded channel. Block
/// geometry rides Declare messages from the parse thread: MEM_SIZE
/// structurally precedes every page record, and a Declare's send precedes
/// every work send in the parse thread's program order, so it dequeues
/// before any completion can name the block (the application drain still
/// guards, keeping the invariant explicit rather than a channel accident).
/// A completion with body None is a zero slot assignment.
/// p85: `Batch` packs hasher completions into one channel message (the
/// mirror of WorkMsg::RefBatch — the handoff, not the work, was the floor).
/// The writer flattens batches into the same Declare/ZeroBatch/Completion
/// handling; the dense-seq loudness count covers batched completions identically.
enum DoneMsg {
    Declare {
        pages: usize,
    },
    /// Compressed zero-page completions. The default zero-filled slot map
    /// needs no per-slot write, but count and max-seq still cover every page.
    ZeroBatch {
        count: u64,
        last_seq: u64,
    },
    /// p82: on the defer arm a MISS ships `span` — the bytes are already
    /// in the arena (hasher-written) and body/record stay None; the
    /// streaming arms ship bytes as before.
    Completion {
        seq: u64,
        block: usize,
        slot: usize,
        hash: Hash,
        body: Option<Vec<u8>>,
        record: Option<Vec<u8>>,
        span: Option<ArenaSpan>,
    },
    Batch(Vec<DoneMsg>),
}

/// The pre-reserve ceiling for `DeferredArena::with_page_estimate`: the
/// reservation is virtual-only (untouched pages cost nothing), so this
/// exists only to bound a miscount's overcommit, never real memory —
/// 8 GiB of records.
const DEFER_RESERVE_MAX_PAGES: usize = ((8u64 << 30) / (8 + PAGE_SIZE)) as usize;

/// One buffered record's span in the defer arena: its hash, byte range and
/// encoding state — exactly what writer_loop's append match would have
/// used (`pre_encoded` = the pool's lz4-framed record, appended verbatim;
/// a plaintext body encodes at land, as the streaming arm's write_record
/// does inline). Fixed-size: the index Vec is the only per-record
/// metadata. `spilled`: the bytes live in `DeferredArena::spill` (the p82
/// overflow fallback) and `off` is the spill index.
#[derive(Debug)]
struct DeferredSlot {
    hash: Hash,
    off: u64,
    len: u32,
    pre_encoded: bool,
    spilled: bool,
}

/// p82 (copy in the hasher): a hasher-written arena span, shipped in a
/// completion INSTEAD of the bytes — the miss-body copy moves into the
/// hashers and no bulk bytes cross the done channel. Copy: it is three
/// scalars. `spilled` spans name a `DeferredArena::spill` entry by `off`.
#[derive(Clone, Copy)]
struct ArenaSpan {
    off: u64,
    len: u32,
    pre_encoded: bool,
    spilled: bool,
}

/// The --defer-land capture's miss arena (the c1 fix): every buffered
/// dedup-MISS record's bytes appended back-to-back into ONE growing Vec —
/// a handful of amortized doubling allocations for the whole capture
/// instead of one heap box per ~4 KiB record (the measured c1 regression:
/// ~700k misses ≈ 3 GB in per-record boxes cost the capture ~300-400 ms)
/// — plus the small fixed-size index, in arrival order. HITs and zero
/// pages buffer nothing — the streaming arm's no-append cases.
///
/// p82 (copy in the hasher): in the pool arm the byte region is written by
/// the HASHERS, not the writer — each reserves a span on the atomic
/// `cursor` (capacity-checked CAS) and copies the miss body in directly,
/// while the writer pushes index entries only (the reset-ck attribution:
/// the writer's serial GiB-scale memcpy was the hash_walk bound, thread
/// width aside). Physical byte order becomes nondeterministic (hasher
/// arrival order); the `index` stays in the writer's arrival order, and
/// replay_deferred's per-write dedup re-check makes the order irrelevant.
/// Lifetime rule: a span's write completes before its DoneMsg send, and
/// the pool joins before the capture returns (the guest mappings drop
/// afterwards), so no arena byte is ever read unwritten or after the
/// mappings die. A reservation that would overflow the capacity spills to
/// the mutex-guarded `spill` list — never past the capacity.
#[derive(Debug)]
pub(crate) struct DeferredArena {
    bytes: Vec<u8>,
    index: Vec<DeferredSlot>,
    /// p82: parallel reservation frontier over `bytes` — hasher spans are
    /// reserved by CAS on this counter and finalized into `bytes.len()` by
    /// writer_loop's tail (the last thread standing). Serial-shape arenas
    /// never move it.
    cursor: AtomicU64,
    /// p82: overflow spill — spans the pre-reserved capacity could not hold
    /// (an under-estimate, or lz4 framing inflating past 4104 B/page on a
    /// compressed store). One Vec per spilled record, indexed by
    /// `DeferredSlot::off` when `spilled`.
    spill: Vec<Vec<u8>>,
}

impl Default for DeferredArena {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            index: Vec::new(),
            cursor: AtomicU64::new(0),
            spill: Vec::new(),
        }
    }
}

impl DeferredArena {
    /// An arena pre-reserved for up to `pages` MISSed page records
    /// (le64 ‖ page = 4104 B each): the high-miss capture's single
    /// up-front allocation — without it a multi-GiB arena pays ~11
    /// doublings of realloc memcpy (~3 GB cumulatively at the c1 volume,
    /// the measured residual). The reservation is virtual-only (untouched
    /// pages cost nothing), so an over-estimate is overcommit, never
    /// memory pressure; DEFER_RESERVE_MAX_PAGES caps a miscount.
    pub(crate) fn with_page_estimate(pages: usize) -> Self {
        let pages = pages.min(DEFER_RESERVE_MAX_PAGES);
        let mut arena = DeferredArena::default();
        arena.bytes.reserve(pages * (8 + PAGE_SIZE as usize));
        arena.index.reserve(pages);
        arena
    }

    /// Buffer one dedup MISS: copy its bytes into the arena and index the
    /// span. `record`/`body` are exactly writer_loop's append payload (the
    /// hasher's pre-encoded record when present, else the plaintext chunk
    /// body); neither means a HIT or zero page — nothing is buffered.
    /// Serial-shape paths only — the pool arm's bytes are hasher-written
    /// spans (see `ArenaFace`/`push_span`).
    pub(crate) fn push(&mut self, hash: Hash, record: Option<&[u8]>, body: Option<&[u8]>) {
        let (bytes, pre_encoded) = match (record, body) {
            (Some(rec), _) => (rec, true),
            (None, Some(body)) => (body, false),
            (None, None) => return,
        };
        let off = self.bytes.len() as u64;
        self.bytes.extend_from_slice(bytes);
        self.index.push(DeferredSlot {
            hash,
            off,
            len: bytes.len() as u32, // record framing is u32-length-bounded
            pre_encoded,
            spilled: false,
        });
    }

    /// p82: index a hasher-written span — the pool arm's push. The bytes
    /// are already in the arena region (`spilled`: in `spill`); only the
    /// fixed-size index entry is appended here, in arrival order.
    fn push_span(&mut self, hash: Hash, span: ArenaSpan) {
        self.index.push(DeferredSlot {
            hash,
            off: span.off,
            len: span.len,
            pre_encoded: span.pre_encoded,
            spilled: span.spilled,
        });
    }

    /// p82: publish the parallel writes — set `bytes.len()` to the
    /// reservation frontier. writer_loop's tail calls it: the done channel
    /// has closed, which needs every hasher exited, which needs every
    /// reserved span fully written.
    fn finalize(&mut self) {
        let filled = *self.cursor.get_mut() as usize;
        debug_assert!(filled <= self.bytes.capacity(), "cursor past capacity");
        if filled > self.bytes.len() {
            // SAFETY: every byte below the frontier was written by exactly
            // one hasher (CAS reservations are disjoint and capacity-
            // checked), and each write happened-before its hasher's exit,
            // which happened-before this call (thread join order).
            unsafe { self.bytes.set_len(filled) };
        }
    }

    /// p82 attribution: (buffered record count, total buffered bytes).
    pub(crate) fn stats(&self) -> (usize, usize) {
        let spilled = self.spill.iter().map(Vec::len).sum::<usize>();
        (self.index.len(), self.bytes.len() + spilled)
    }

    /// One buffered record's bytes.
    fn slice(&self, slot: &DeferredSlot) -> &[u8] {
        if slot.spilled {
            &self.spill[slot.off as usize][..slot.len as usize]
        } else {
            &self.bytes[slot.off as usize..(slot.off + u64::from(slot.len)) as usize]
        }
    }
}

/// The --defer-land capture's shared miss buffer: the arena behind the
/// pool writer thread's mutex, drained by the caller once the pool has
/// joined (single-threaded from then on).
pub(crate) type DeferredBuf = Arc<Mutex<DeferredArena>>;

/// p82: a hasher's write face on a pre-reserved defer arena. The miss-body
/// copy moves from the writer into the hashers: each reserves a span on
/// the arena's atomic cursor (lock-free, capacity-checked CAS) and writes
/// the record bytes straight into the Vec's reserved spare capacity —
/// data-race free because reserved spans are disjoint. Overflow spills
/// under the arena mutex instead of writing past the capacity.
///
/// SAFETY: `base` and `cursor` point into the Arc-held arena's
/// allocations, valid while the arena lives, and the face holds that Arc.
/// The arena must not be moved (`std::mem::take`) or dropped until the
/// pool has joined — callers drain only after `hash_pool_live` returns.
#[derive(Clone)]
struct ArenaFace {
    arena: DeferredBuf,
    base: *mut u8,
    cap: usize,
    cursor: *const AtomicU64,
}

// The raw handles reference the Arc-held arena and travel with it.
unsafe impl Send for ArenaFace {}

impl ArenaFace {
    /// Lift the write face out of the arena (one brief lock: the region
    /// and the cursor are stable for the arena's lifetime).
    fn new(buf: &DeferredBuf) -> Self {
        let mut held = buf.lock().expect("defer-land buffer lock poisoned");
        Self {
            base: held.bytes.as_mut_ptr(),
            cap: held.bytes.capacity(),
            cursor: &held.cursor as *const AtomicU64,
            arena: Arc::clone(buf),
        }
    }

    /// Reserve `len` bytes of the region; None = overflow, caller spills.
    fn reserve(&self, len: usize) -> Option<u64> {
        // SAFETY: the cursor lives in the Arc-held arena, alive here.
        let cursor = unsafe { &*self.cursor };
        let mut cur = cursor.load(Ordering::Relaxed);
        loop {
            let end = cur.checked_add(len as u64)?;
            if end > self.cap as u64 {
                return None; // never past capacity — the spill absorbs it
            }
            match cursor.compare_exchange_weak(cur, end, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(cur),
                Err(actual) => cur = actual,
            }
        }
    }

    /// One MISS body into a reserved span; the span rides the completion.
    /// `record` = an already-encoded record (compressed stores, copied
    /// verbatim — variable-size spans); absent = the plaintext chunk body
    /// built from `page` (le64(4096) ‖ page — the fixed 4104 B span of the
    /// uncompressed mem policy).
    fn write(&self, page: &[u8], record: Option<&[u8]>) -> ArenaSpan {
        let (total, pre_encoded) = match record {
            Some(rec) => (rec.len(), true),
            None => (8 + PAGE_SIZE as usize, false),
        };
        if let Some(off) = self.reserve(total) {
            // SAFETY: [off, off+total) sits inside the reserved capacity
            // and is exclusively ours (the CAS reservation); the arena
            // outlives the face and no other thread touches this span.
            unsafe {
                let dst = self.base.add(off as usize);
                match record {
                    Some(rec) => dst.copy_from_nonoverlapping(rec.as_ptr(), total),
                    None => {
                        dst.copy_from_nonoverlapping(PAGE_SIZE.to_le_bytes().as_ptr(), 8);
                        dst.add(8)
                            .copy_from_nonoverlapping(page.as_ptr(), PAGE_SIZE as usize);
                    }
                }
            }
            return ArenaSpan {
                off,
                len: total as u32, // record framing is u32-length-bounded
                pre_encoded,
                spilled: false,
            };
        }
        // Overflow: heap copy + spill under the arena mutex.
        let bytes = match record {
            Some(rec) => rec.to_vec(),
            None => {
                let mut v = Vec::with_capacity(8 + PAGE_SIZE as usize);
                v.extend_from_slice(&PAGE_SIZE.to_le_bytes());
                v.extend_from_slice(page);
                v
            }
        };
        let mut held = self.arena.lock().expect("defer-land buffer lock poisoned");
        let off = held.spill.len() as u64;
        let len = bytes.len() as u32;
        held.spill.push(bytes);
        ArenaSpan {
            off,
            len,
            pre_encoded,
            spilled: true,
        }
    }
}

/// The parse thread's handle to the pool: one seq per slot-assigning record
/// (pages and zeros share the space, preserving their interleave).
/// p85: `ref_buf` batches page_ref items into one RefBatch send per
/// REF_BATCH refs — the per-page work-channel handoff was the pool's
/// contention floor (the p84 width probe). Seqs are still assigned in
/// parse order at push time; batching changes dispatch order only.
pub(crate) struct PoolSink {
    seq: u64,
    zero: Hash,
    work: mpsc::SyncSender<WorkMsg>,
    done: mpsc::SyncSender<DoneMsg>,
    ref_buf: Vec<(u64, usize, usize)>,
}

/// p85: pages per batched channel message, both directions. 64 keeps the
/// bounded queues' in-flight footprint at workers*4 batches ≈ a few
/// hundred KB while cutting the handoff count 64×.
const REF_BATCH: usize = 64;

impl PageSink for PoolSink {
    fn declare(&mut self, block: &mut BlockManifest) -> Result<()> {
        let pages = (block.used_length / PAGE_SIZE) as usize;
        self.done
            .send(DoneMsg::Declare { pages })
            .map_err(|_| corrupt("hash pool: writer thread gone"))
    }

    fn page(
        &mut self,
        _blocks: &mut [BlockManifest],
        block: usize,
        slot: usize,
        body: Vec<u8>,
    ) -> Result<()> {
        let seq = self.seq;
        self.seq += 1;
        self.work
            .send(WorkMsg::Body {
                seq,
                block,
                slot,
                body,
            })
            .map_err(|_| corrupt("hash pool: hasher threads gone"))
    }

    fn zero(&mut self, _blocks: &mut [BlockManifest], block: usize, slot: usize) -> Result<()> {
        let seq = self.seq;
        self.seq += 1;
        self.done
            .send(DoneMsg::Completion {
                seq,
                block,
                slot,
                hash: self.zero,
                body: None,
                record: None,
                span: None,
            })
            .map_err(|_| corrupt("hash pool: writer thread gone"))
    }
}

impl PoolSink {
    /// The mapped live path: name a page by its slot. The pool's shared
    /// PageSource holds the bytes; the hashers scan for zero, hash through a
    /// per-worker reused input, and copy a dedup MISS for landing. Same seq
    /// space as page/zero.
    /// p85: buffered — refs cross the work channel as RefBatch runs of
    /// REF_BATCH; the pool scope calls flush_refs() when the feed ends.
    pub(crate) fn page_ref(
        &mut self,
        _blocks: &mut [BlockManifest],
        block: usize,
        slot: usize,
    ) -> Result<()> {
        let seq = self.seq;
        self.seq += 1;
        self.ref_buf.push((seq, block, slot));
        if self.ref_buf.len() >= REF_BATCH {
            self.flush_refs()?;
        }
        Ok(())
    }

    /// Send the buffered refs as one RefBatch. Idempotent on an empty
    /// buffer; a send failure means the hashers are gone — the writer's
    /// join surfaces the primary error.
    pub(crate) fn flush_refs(&mut self) -> Result<()> {
        if self.ref_buf.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.ref_buf);
        self.work
            .send(WorkMsg::RefBatch(batch))
            .map_err(|_| corrupt("hash pool: hasher threads gone"))
    }
}

/// A hasher: pull work items, compute their chunk hash, forward to the
/// writer. P20-F1: on a compressed store the hasher also encodes the record
/// (lz4, the mem policy codec) — compression rides the pool like blake3 did
/// in Phase 11, off the single writer thread. An encode failure degrades to
/// `record: None`; the writer's own encode point then retries and latches
/// any error properly. The single work queue is shared under a mutex (std
/// mpsc receivers are single-consumer); the lock is held only for the
/// dequeue, never across the hash. Shutdown is channel close; a peer's
/// panic poisons the lock and breaks the loop, and the lost completion
/// turns the writer's final drain into a loud error.
///
/// A `Ref` item (the mapped live feed) resolves the page bytes through
/// `live`'s PageSource: an all-zero page collapses to the shared zero chunk
/// (never hashed, never copied — the zero check runs on the mapped bytes);
/// otherwise the page rides a per-hasher reused tag‖length‖page buffer for
/// one-shot hashing, then is classified against the store's live index and
/// shared deferred-MISS claims: a HIT ships the bare hash (nothing to append),
/// a MISS builds
/// the 4104-byte body — the one copy. p82: with a defer arena the hasher
/// writes that copy into its reserved span DIRECTLY (the writer indexes
/// the span; no bulk bytes cross the done channel, no writer memcpy);
/// without one, the body rides the completion for the writer to append.
fn hasher_loop(
    work: Arc<Mutex<mpsc::Receiver<WorkMsg>>>,
    done: mpsc::SyncSender<DoneMsg>,
    compress: bool,
    live: Option<LiveCtx>,
    defer: Option<ArenaFace>,
) {
    // p85: completions cross the done channel in batches of REF_BATCH —
    // the p84 width probe priced the per-message handoff, not the hashing,
    // as the pool's contention floor. Flushed at capacity and once more
    // after the loop drains (no completion lost; the writer's dense-seq
    // count stays exact).
    let mut out: Vec<DoneMsg> = Vec::with_capacity(REF_BATCH);
    let mut ref_cache = RefCache::new();
    let mut chunk_hash_input = Vec::with_capacity(CHUNK_TAG.len() + 8 + PAGE_SIZE as usize);
    chunk_hash_input.extend_from_slice(CHUNK_TAG);
    chunk_hash_input.extend_from_slice(&PAGE_SIZE.to_le_bytes());
    // One Ref work item → its completion. None: the impossible live-less
    // Ref (the caller breaks).
    let mut ref_completion = |live: &Option<LiveCtx>,
                          defer: &Option<ArenaFace>,
                          seq: u64,
                          block: usize,
                          slot: usize|
     -> Option<DoneMsg> {
        let live = live.as_ref()?;
        let page = live.pages.page(slot);
        let zero_page = page.iter().all(|&b| b == 0);
        Some(if zero_page {
            DoneMsg::ZeroBatch {
                count: 1,
                last_seq: seq,
            }
        } else {
            let fingerprint = defer
                .as_ref()
                .filter(|_| !compress)
                .map(|_| ref_fingerprint(page));
            if let Some(fingerprint) = fingerprint {
                if let Some(cached) = ref_cache.get(live.pages.as_ref(), slot, fingerprint) {
                    let span = if cached.miss && live.miss_needs_record(&cached.hash) {
                        Some(defer.as_ref()?.write(page, None))
                    } else {
                        None
                    };
                    return Some(DoneMsg::Completion {
                        seq,
                        block,
                        slot,
                        hash: cached.hash,
                        body: None,
                        record: None,
                        span,
                    });
                }
            }
            chunk_hash_input.truncate(CHUNK_TAG.len() + 8);
            chunk_hash_input.extend_from_slice(page);
            let hash = Hash(*blake3::hash(&chunk_hash_input).as_bytes());
            let hit = !live.miss_needs_record(&hash);
            if hit {
                if let Some(fingerprint) = fingerprint {
                    ref_cache.insert(slot, fingerprint, hash, false);
                }
                DoneMsg::Completion {
                    seq,
                    block,
                    slot,
                    hash,
                    body: None,
                    record: None,
                    span: None,
                }
            } else {
                let result = if let Some(face) = &defer {
                // p82: the miss copy happens HERE, in the hasher — one
                // reserved arena span, no body through the channel, no
                // writer memcpy.
                let record = if compress {
                    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                    body.extend_from_slice(page);
                        crate::compress::maybe_encode_with(
                            CHUNK_TAG,
                            &body,
                            crate::compress::ALGO_LZ4,
                        )
                        .and_then(|(ctag, cbody)| {
                            crate::pack_store::encode_data_record(&ctag, &cbody).ok()
                        })
                } else {
                    None
                };
                // An encode failure degrades exactly as before: a
                // plaintext span, encoded at land by write_record_hashed's
                // own encode point.
                let span = face.write(page, record.as_deref());
                    DoneMsg::Completion {
                        seq,
                        block,
                        slot,
                        hash,
                        body: None,
                        record: None,
                        span: Some(span),
                    }
            } else {
                let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                body.extend_from_slice(page);
                let record = if compress {
                        crate::compress::maybe_encode_with(
                            CHUNK_TAG,
                            &body,
                            crate::compress::ALGO_LZ4,
                        )
                        .and_then(|(ctag, cbody)| {
                            crate::pack_store::encode_data_record(&ctag, &cbody).ok()
                        })
                } else {
                    None
                };
                    DoneMsg::Completion {
                        seq,
                        block,
                        slot,
                        hash,
                        body: Some(body),
                        record,
                        span: None,
                    }
                };
                if let Some(fingerprint) = fingerprint {
                    let miss = matches!(&result, DoneMsg::Completion { span: Some(_), .. });
                    ref_cache.insert(slot, fingerprint, hash, miss);
                }
                result
            }
        })
    };
    'work: loop {
        let msg = {
            let guard = match work.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            guard.recv()
        };
        let Ok(msg) = msg else {
            break;
        };
        match msg {
            WorkMsg::Body {
                seq,
                block,
                slot,
                body,
            } => {
                let hash = object_hash(CHUNK_TAG, &body);
                // P20-F1: on a compressed store the hasher also encodes the
                // record (lz4, the mem policy codec). An encode failure
                // degrades to `record: None`; the writer's own encode point
                // retries and latches any error properly.
                let record = if compress {
                    crate::compress::maybe_encode_with(CHUNK_TAG, &body, crate::compress::ALGO_LZ4)
                        .and_then(|(ctag, cbody)| {
                            crate::pack_store::encode_data_record(&ctag, &cbody).ok()
                        })
                } else {
                    None
                };
                out.push(DoneMsg::Completion {
                    seq,
                    block,
                    slot,
                    hash,
                    body: Some(body),
                    record,
                    span: None,
                });
            }
            WorkMsg::RefBatch(refs) => {
                for (seq, block, slot) in refs {
                    match ref_completion(&live, &defer, seq, block, slot) {
                        Some(DoneMsg::ZeroBatch { count, last_seq }) => {
                            if let Some(DoneMsg::ZeroBatch {
                                count: previous,
                                last_seq: previous_last,
                            }) = out.last_mut()
                            {
                                *previous += count;
                                *previous_last = last_seq;
                            } else {
                                out.push(DoneMsg::ZeroBatch { count, last_seq });
                            }
                        }
                        Some(c) => out.push(c),
                        None => break 'work,
                    }
                    if out.len() >= REF_BATCH {
                        let batch = std::mem::replace(&mut out, Vec::with_capacity(REF_BATCH));
                        if done.send(DoneMsg::Batch(batch)).is_err() {
                            break 'work; // the writer is gone; its join surfaces the failure
                        }
                    }
                }
            }
        }
        if out.len() >= REF_BATCH {
            let batch = std::mem::replace(&mut out, Vec::with_capacity(REF_BATCH));
            if done.send(DoneMsg::Batch(batch)).is_err() {
                break; // the writer is gone; its join surfaces the failure
            }
        }
    }
    // p85 tail flush: the partial batch rides one last send so no
    // completion is lost. A send error means the writer is gone — its
    // join surfaces the failure.
    if !out.is_empty() {
        let _ = done.send(DoneMsg::Batch(out));
    }
}

/// The writer: the only thread touching the store. Appends each completed
/// body (dedup keyed by the hasher's precomputed hash — re-hashing here
/// would put the whole blake3 cost back on one thread), buffers slot
/// assignments by seq, and applies the contiguous in-order prefix so the
/// manifest sees parse order. A store error is latched, not fatal to the
/// drain: stopping the reads would deadlock the parse thread against the
/// bounded channels. Returns the filled per-block slot vectors.
///
/// The mapped live feed's dedup side needs no bookkeeping here: the
/// store's own append path inserts into the shared index's delta, so a
/// later hasher classifies an identical page as a HIT instead of copying
/// it again — and the writer-side index check remains the authority either
/// way.
///
/// With `defer` (the --defer-land capture) the writer appends NOTHING:
/// each MISS completion's record-or-body is pushed to the shared buffer in
/// arrival order for the land replay (replay_deferred), and the store is
/// left untouched — mem_len, pending envelopes and the index all unmoved.
/// p82: on the pool arm the miss bytes arrive ALREADY copied — the hasher
/// wrote its reserved arena span — and the writer's defer bookkeeping is
/// the fixed-size index entry alone (the arena's tail finalize publishes
/// the byte frontier once every hasher has exited).
fn writer_loop(
    store: &mut MemStore,
    done: mpsc::Receiver<DoneMsg>,
    zero: Hash,
    defer: Option<DeferredBuf>,
) -> Result<Vec<Vec<Hash>>> {
    let mut page_hashes: Vec<Vec<Hash>> = Vec::new();
    // p84: direct slot fill with a per-slot max-seq gate replaces the
    // per-seq BTreeMap in-order-prefix drain: the gate is EXACTLY the
    // parse-order last-writer-wins the drain applied (highest seq =
    // parse-last), minus a tree insert/lookup per completion (the ~0.5-1
    // us x 566k serial floor under p82's hasher-direct copies). Seqs are
    // dense from 0 (PoolSink), so arrival order is irrelevant to the fill.
    let mut last_seq: Vec<Vec<u64>> = Vec::new();
    let mut received = 0u64;
    let mut max_seq: Option<u64> = None;
    let mut first_err: Option<CasError> = None;
    // p85: hasher completions arrive as DoneMsg::Batch runs (the
    // handoff-reduction flip); flatten into a reused inbox and drain —
    // the per-message handling below is the p84 logic unchanged.
    let mut inbox: std::collections::VecDeque<DoneMsg> = std::collections::VecDeque::new();
    while let Ok(msg) = done.recv() {
        match msg {
            DoneMsg::Batch(batch) => inbox.extend(batch),
            other => inbox.push_back(other),
        }
        while let Some(msg) = inbox.pop_front() {
            match msg {
                DoneMsg::Declare { pages } => {
                    page_hashes.push(vec![zero; pages]);
                    last_seq.push(vec![0; pages]);
                }
                DoneMsg::ZeroBatch { count, last_seq } => {
                    received += count;
                    max_seq = Some(max_seq.map_or(last_seq, |m| m.max(last_seq)));
                }
                DoneMsg::Completion {
                    seq,
                    block,
                    slot,
                    hash,
                    body,
                    record,
                    span,
                } => {
                    received += 1;
                    max_seq = Some(max_seq.map_or(seq, |m| m.max(seq)));
                    if first_err.is_none() {
                        // P20-F1: a pre-encoded record appends verbatim; the
                        // writer never re-compresses the pool's work.
                        // No-bytes completions (dedup HITS) append nothing:
                        // the all-hit incremental workload takes this arm for
                        // every page. Zero pages use ZeroBatch.
                        let appended_ok = match (&defer, span, record, body) {
                            // p82: the miss bytes are ALREADY in the arena —
                            // the hasher wrote its reserved span. The writer
                            // only appends the fixed-size index entry (arrival
                            // order; the replay's dedup re-check absorbs
                            // duplicates and sibling appends).
                            (Some(buf), Some(span), _, _) => match buf.lock() {
                                Ok(mut held) => {
                                    held.push_span(hash, span);
                                    Ok(hash)
                                }
                                Err(_) => {
                                    Err(corrupt("hash pool: defer-land buffer lock poisoned"))
                                }
                            },
                            // --defer-land capture, writer-copied shape (a Body
                            // item on a live pool): no store mutation — the
                            // miss's bytes are copied into the arena for the
                            // land replay. HITs carry no bytes and buffer
                            // nothing; zero pages use ZeroBatch.
                            (Some(buf), None, record, body) => match buf.lock() {
                                Ok(mut held) => {
                                    held.push(hash, record.as_deref(), body.as_deref());
                                    Ok(hash)
                                }
                                Err(_) => {
                                    Err(corrupt("hash pool: defer-land buffer lock poisoned"))
                                }
                            },
                            (None, _, Some(rec), _) => store.write_record_pre_encoded(hash, &rec),
                            (None, _, None, Some(body)) => {
                                store.write_record_hashed(CHUNK_TAG, &body, hash)
                            }
                            (None, _, None, None) => Ok(hash), // zero/dedup-hit slot: nothing to append
                        };
                        if let Err(e) = appended_ok {
                            first_err = Some(e);
                        }
                    }
                    // p84: direct fill under the max-seq gate. The block/slot
                    // guard stays loud — Declare structurally precedes its
                    // block's completions (same-channel order), so any
                    // violation is corruption, never a guess.
                    if block >= page_hashes.len() || slot >= page_hashes[block].len() {
                        first_err.get_or_insert(corrupt(
                            "hash pool: completion names an undeclared slot",
                        ));
                    } else if seq >= last_seq[block][slot] {
                        page_hashes[block][slot] = hash;
                        last_seq[block][slot] = seq;
                    }
                }
                // Hashers never nest batches — loud, never a guess.
                DoneMsg::Batch(_) => {
                    first_err.get_or_insert(corrupt("hash pool: nested completion batch"));
                }
            }
        }
    }
    // p82: the done channel closing means every hasher has exited, so every
    // reserved arena span is fully written — publish the byte frontier now;
    // the arena is single-threaded from here (the pool joins before the
    // capture returns, and the replay reads only after that).
    if let Some(buf) = &defer {
        match buf.lock() {
            Ok(mut held) => held.finalize(),
            Err(_) => return Err(corrupt("hash pool: defer-land buffer lock poisoned")),
        }
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    // p84: seqs are dense from 0 (PoolSink), so a lost completion (a hasher
    // dead between recv and send — the stuck-drain check's exact intent)
    // breaks the count. Loud, never a guess.
    if received != max_seq.map_or(0, |m| m + 1) {
        return Err(corrupt("hash pool: lost page completions"));
    }
    Ok(page_hashes)
}

/// Run `feed` (the parse phase) against a PoolSink wired to `workers`
/// hasher threads and one writer thread; return the feed's output plus the
/// writer's per-block slot vectors. Scoped threads: the writer borrows the
/// store for exactly the pipeline's lifetime, and every shutdown order is
/// deadlock-free — dropping the sink closes both send halves so hashers
/// drain then the writer; the last hasher's exit drops the shared work
/// receiver, so a parse thread blocked on a full queue fails its send
/// instead of hanging (writer-death path).
pub(crate) fn hash_pool<T>(
    workers: usize,
    store: &mut MemStore,
    feed: impl FnOnce(&mut PoolSink) -> Result<T>,
) -> Result<(T, Vec<Vec<Hash>>)> {
    let zero = zero_chunk_hash();
    // P20-F1: the store's compression property is read once, before the
    // scope borrows the store for the writer thread alone.
    let compress = store.compressed();
    // Bounded queues: back-pressure caps in-flight page bodies at 4×N per
    // direction (~128 KiB each at the default width).
    let (work_tx, work_rx) = mpsc::sync_channel::<WorkMsg>(workers * 4);
    let (done_tx, done_rx) = mpsc::sync_channel::<DoneMsg>(workers * 4);
    let shared_work = Arc::new(Mutex::new(work_rx));
    std::thread::scope(|s| {
        let store_ref = &mut *store;
        let writer = s.spawn(move || writer_loop(store_ref, done_rx, zero, None));
        let mut hashers = Vec::with_capacity(workers);
        for _ in 0..workers {
            let rx = Arc::clone(&shared_work);
            let tx = done_tx.clone();
            hashers.push(s.spawn(move || hasher_loop(rx, tx, compress, None, None)));
        }
        // The frame's queue handle is no longer needed: once every hasher
        // is gone the receiver drops and blocked sends start failing.
        drop(shared_work);
        let mut sink = PoolSink {
            seq: 0,
            zero,
            work: work_tx,
            done: done_tx,
            ref_buf: Vec::new(),
        };
        let parsed = feed(&mut sink);
        // p85: flush the buffered Ref tail (a partial batch) before closing
        // the send halves. A send error here means the hashers are gone —
        // the writer's dense-seq count and the joins below stay loud.
        let _ = sink.flush_refs();
        drop(sink); // close both send halves: hashers drain, then the writer
        let hashes = writer
            .join()
            .unwrap_or_else(|_| Err(corrupt("hash pool: writer thread panicked")));
        let hasher_panicked = hashers.into_iter().any(|h| h.join().is_err());
        match (parsed, hashes, hasher_panicked) {
            (Err(e), _, _) => Err(e), // the parse error is the primary cause
            (Ok(_), Err(e), _) => Err(e),
            (Ok(_), Ok(_), true) => Err(corrupt("hash pool: hasher thread panicked")),
            (Ok(parsed), Ok(hashes), false) => Ok((parsed, hashes)),
        }
    })
}

/// `hash_pool`'s mapped live form (the p64 feed): the feed names pages by
/// slot (`PoolSink::page_ref`), and hashers read them through `pages` using a
/// per-worker reused contiguous hash input. Dedup MISSES are classified against
/// the store snapshot and shared deferred-MISS claims, with the writer's live
/// check as the append authority. Same pipeline, same seq
/// discipline, same byte-identical-manifest-for-any-width invariant;
/// `feed`'s output rides through unchanged. With `defer` (the --defer-land
/// capture) the writer appends nothing: each MISS lands in the shared
/// buffer instead — p82: copied there by the HASHER into a reserved arena
/// span (the writer only indexes it; see ArenaFace), the store untouched.
pub(crate) fn hash_pool_live<T>(
    workers: usize,
    store: &mut MemStore,
    pages: Arc<dyn PageSource>,
    defer: Option<DeferredBuf>,
    feed: impl FnOnce(&mut PoolSink) -> Result<T>,
) -> Result<(T, Vec<Vec<Hash>>)> {
    let zero = zero_chunk_hash();
    let compress = store.compressed();
    let live = LiveCtx {
        pages,
        index: if workers > 1 {
            CaptureIndex::Snapshot(Arc::new(store.capture_probe()?))
        } else {
            CaptureIndex::Live(store.shared_index())
        },
        miss_claims: defer
            .as_ref()
            .map(|_| Arc::new(Mutex::new(std::collections::HashSet::new()))),
    };
    let (work_tx, work_rx) = mpsc::sync_channel::<WorkMsg>(workers * 4);
    let (done_tx, done_rx) = mpsc::sync_channel::<DoneMsg>(workers * 4);
    let shared_work = Arc::new(Mutex::new(work_rx));
    // p82: the defer arm's write face — the miss-body copy rides the
    // hashers' threads instead of the writer's (the arena must already be
    // pre-reserved-shaped by the caller; the face borrows its region).
    let face = defer.as_ref().map(ArenaFace::new);
    std::thread::scope(|s| {
        let store_ref = &mut *store;
        let writer = s.spawn(move || writer_loop(store_ref, done_rx, zero, defer));
        let mut hashers = Vec::with_capacity(workers);
        for _ in 0..workers {
            let rx = Arc::clone(&shared_work);
            let tx = done_tx.clone();
            let live = live.clone();
            let face = face.clone();
            hashers.push(s.spawn(move || hasher_loop(rx, tx, compress, Some(live), face)));
        }
        // The frame's queue handle is no longer needed: once every hasher
        // is gone the receiver drops and blocked sends start failing.
        drop(shared_work);
        let mut sink = PoolSink {
            seq: 0,
            zero,
            work: work_tx,
            done: done_tx,
            ref_buf: Vec::new(),
        };
        let parsed = feed(&mut sink);
        // p85: flush the buffered Ref tail (a partial batch) before closing
        // the send halves. A send error here means the hashers are gone —
        // the writer's dense-seq count and the joins below stay loud.
        let _ = sink.flush_refs();
        drop(sink); // close both send halves: hashers drain, then the writer
        let hashes = writer
            .join()
            .unwrap_or_else(|_| Err(corrupt("hash pool: writer thread panicked")));
        let hasher_panicked = hashers.into_iter().any(|h| h.join().is_err());
        match (parsed, hashes, hasher_panicked) {
            (Err(e), _, _) => Err(e), // the parse error is the primary cause
            (Ok(_), Err(e), _) => Err(e),
            (Ok(_), Ok(_), true) => Err(corrupt("hash pool: hasher thread panicked")),
            (Ok(parsed), Ok(hashes), false) => Ok((parsed, hashes)),
        }
    })
}

/// The --defer-land replay: append every capture-buffered MISS through the
/// p86 vectored batch appender (framing computed over the arena's pieces,
/// one writev per ~1 MiB batch — the per-record write(2), record-Vec
/// alloc, and body memcpy of the old per-record loop all go away). The
/// per-write dedup re-check rides each push, unchanged — the authority
/// that absorbs duplicates within the arena (two hashers can classify the
/// same page a MISS when nothing was appended at capture) as well as any
/// record a sibling writer appended in the capture→land window. The caller
/// holds the p70 append epoch across this AND the zero-chunk prime,
/// mtail/manifest writes and commit that follow, so the whole land is one
/// serialized epoch (memsnap_fc::DeferredSplit::land is that caller).
///
/// p108: dispatches to the parallel framing replay when the arena is big
/// enough; see replay_deferred_par. AGENTVFS_LAND_THREADS=0|1 forces the
/// serial path.
pub(crate) fn replay_deferred(store: &mut MemStore, deferred: &DeferredArena) -> Result<()> {
    let threads = land_threads();
    if threads <= 1 || deferred.index.len() < LAND_PAR_MIN_RECS {
        return replay_deferred_serial(store, deferred);
    }
    replay_deferred_par(store, deferred, threads)
}

/// p108: land worker count. Unset = min(4, available parallelism); 0 or 1
/// (or an unparseable value — conservative) forces the serial replay.
fn land_threads() -> usize {
    match std::env::var("AGENTVFS_LAND_THREADS") {
        Ok(v) => v.parse().unwrap_or(1),
        Err(_) => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(4),
    }
}

/// Below this many buffered records the serial path wins — the parallel
/// fixed costs (thread spawn, channel) dominate the probe+frame work.
const LAND_PAR_MIN_RECS: usize = 1024;
/// Slots per work chunk; 64 × ~4 KiB records bounds one in-flight chunk at
/// ~270 KiB and matches the capture side's REF_BATCH granularity.
const LAND_CHUNK_RECS: usize = 64;

fn replay_deferred_serial(store: &mut MemStore, deferred: &DeferredArena) -> Result<()> {
    let mut batch = store.mem_batch_appender();
    for slot in &deferred.index {
        let bytes = deferred.slice(slot);
        if slot.pre_encoded {
            batch.push_pre_encoded(slot.hash, bytes)?;
        } else {
            batch.push_record(CHUNK_TAG, bytes, slot.hash)?;
        }
    }
    batch.finish()
}

/// p108: one worker's output for a LAND_CHUNK_RECS-sized slice of the
/// arena index — the framed bytes in one buffer plus the per-slot outcome.
struct LandChunkOut {
    /// Chunk id = arena index position / LAND_CHUNK_RECS (the writer's
    /// reorder key — appends must happen in arena order).
    id: u64,
    buf: Vec<u8>,
    items: Vec<LandSlotOut>,
}

enum LandSlotOut {
    /// The dedup probe found the record already indexed — nothing to frame.
    ProbeHit,
    /// Frame bytes sit at buf[off..off+len] (a verbatim pre-encoded span or
    /// a freshly framed plaintext record — byte-identical either way, both
    /// produced by pack_store's shared framer).
    Framed { off: u32, len: u32 },
}

/// p108 worker: claim 64-slot chunks off the ticket (bounded by `end`),
/// dedup-probe each slot against the land-start snapshot (lock-free — the
/// p88 probe-width bench showed the live TieredIndex not scaling), frame
/// the misses into one chunk buffer, return the chunks produced. The probe
/// is advisory only for SAME-land duplicates — the writer's replay-wide
/// dedup set is the authority there (two workers can frame the same new
/// hash; the first in arena order lands). The writer joins the workers
/// before touching their output, so no channel or lock is involved.
fn land_worker(
    deferred: &DeferredArena,
    probe: &crate::pack_store::LandProbe,
    ticket: &AtomicUsize,
    end: usize,
) -> Vec<LandChunkOut> {
    let mut outs = Vec::new();
    let mut chunk = ticket.fetch_add(1, Ordering::Relaxed);
    while chunk < end {
        let start = chunk * LAND_CHUNK_RECS;
        let stop = ((chunk + 1) * LAND_CHUNK_RECS).min(deferred.index.len());
        let slots = &deferred.index[start..stop];
        let mut out = LandChunkOut {
            id: chunk as u64,
            buf: Vec::with_capacity(slots.iter().map(|s| s.len as usize + 16).sum()),
            items: Vec::with_capacity(slots.len()),
        };
        for slot in slots {
            if probe.contains(&slot.hash) {
                out.items.push(LandSlotOut::ProbeHit);
                continue;
            }
            let off = out.buf.len() as u32;
            if slot.pre_encoded {
                out.buf.extend_from_slice(deferred.slice(slot));
            } else {
                // Lengths were bounded at capture; the framer cannot fail.
                crate::pack_store::frame_data_record_into(
                    CHUNK_TAG,
                    deferred.slice(slot),
                    &mut out.buf,
                )
                    .expect("deferred slot exceeds the record framing bounds");
            }
            let len = out.buf.len() as u32 - off;
            out.items.push(LandSlotOut::Framed { off, len });
        }
        outs.push(out);
        chunk = ticket.fetch_add(1, Ordering::Relaxed);
    }
    outs
}

/// Chunks per window: in-flight framed bytes stay bounded (~128 × 64 ×
/// ~4.1 KiB ≈ 33 MiB) instead of doubling the arena — the p71 arena exists
/// precisely to avoid a second full-size copy. The writer spawns window
/// k+1's workers BEFORE appending window k, so framing and appending
/// overlap (the pipeline, not the window, is the unit of parallelism).
const LAND_PAR_WINDOW_CHUNKS: usize = 128;

/// p108: the parallel land replay. Workers frame chunks of the arena index
/// concurrently (the serial land's probe+encode half — p86's measured
/// bulk) against the land-start index snapshot; ONE writer thread (the
/// caller) appends each window's frames in strict arena order through
/// MemStore::mem_append_framed, whose replay-wide dedup set stays the
/// append authority for same-land duplicates. The appended record
/// sequence, the deterministic framing, and the record bytes are
/// unchanged, so the landed mem.pack bytes and index envelopes are
/// byte-identical to the serial replay — the parallelism is invisible to
/// the store.
fn replay_deferred_par(
    store: &mut MemStore,
    deferred: &DeferredArena,
    threads: usize,
) -> Result<()> {
    let total_chunks = deferred.index.len().div_ceil(LAND_CHUNK_RECS);
    let probe = store.land_probe()?;
    let mut seen = std::collections::HashSet::new();
    std::thread::scope(|s| -> Result<()> {
        // Spawn the workers of one window; each returns its chunks via the
        // join handles (no channel). The ticket is shared and window-local.
        let spawn = |start: usize, end: usize| {
            let ticket = Arc::new(AtomicUsize::new(start));
            let mut handles = Vec::with_capacity(threads);
            for _ in 0..threads {
                let (ticket, probe) = (Arc::clone(&ticket), &probe);
                handles.push(s.spawn(move || land_worker(deferred, probe, &ticket, end)));
            }
            handles
        };
        let mut done_end = LAND_PAR_WINDOW_CHUNKS.min(total_chunks);
        let mut inflight = spawn(0, done_end);
        loop {
            let mut outcomes = Vec::new();
            let mut panicked = false;
            for h in inflight.drain(..) {
                match h.join() {
                    Ok(chunks) => outcomes.extend(chunks),
                    Err(_) => panicked = true,
                }
            }
            if panicked {
                return Err(corrupt("parallel land: a worker thread panicked"));
            }
            // Overlap: frame the next window while this one appends.
            let mut next_inflight = None;
            if done_end < total_chunks {
                let nend = (done_end + LAND_PAR_WINDOW_CHUNKS).min(total_chunks);
                next_inflight = Some(spawn(done_end, nend));
                done_end = nend;
            }
            outcomes.sort_unstable_by_key(|o| o.id);
            store.mem_append_framed(
                &mut seen,
                outcomes.iter().flat_map(|out| {
                let base = out.id as usize * LAND_CHUNK_RECS;
                out.items.iter().enumerate().filter_map(move |(i, item)| {
                    let LandSlotOut::Framed { off, len } = *item else {
                        return None;
                    };
                    let hash = deferred.index[base + i].hash;
                    Some((hash, &out.buf[off as usize..(off + len) as usize]))
                })
                }),
            )?;
            match next_inflight {
                Some(handles) => inflight = handles,
                None => return Ok(()),
            }
        }
    })
}

/// Lift (branch, root) out of the tail's AVFSST01 blob. The blob is
/// be32-framed inside the vhost-user-fs device section; the JSON document
/// starts right after the 8-byte magic. Absent or unparsable → the zero
/// pairing (a plain-VM snapshot has no FS pair; the manifest still stands).
fn extract_fs_pair(tail: &[u8]) -> (String, Hash) {
    let Some(pos) = tail
        .windows(STATE_BLOB_MAGIC.len())
        .position(|w| w == STATE_BLOB_MAGIC)
    else {
        return (String::new(), ZERO_HASH);
    };
    let json = &tail[pos + STATE_BLOB_MAGIC.len()..];
    let mut stream = serde_json::Deserializer::from_slice(json).into_iter::<serde_json::Value>();
    let doc = match stream.next() {
        Some(Ok(v)) => v,
        _ => return (String::new(), ZERO_HASH),
    };
    let branch = doc
        .get("branch")
        .and_then(|b| b.as_str())
        .unwrap_or("")
        .to_string();
    let root = doc
        .get("root")
        .and_then(|h| h.as_str())
        .and_then(hex_to_hash_strict)
        .unwrap_or(ZERO_HASH);
    (branch, root)
}

// -- join --------------------------------------------------------------------

/// Regenerate a valid migration stream from a manifest: prefix verbatim,
/// the ram START section (MEM_SIZE + block list + EOS), one END section
/// with a PAGE record per non-zero slot (block-ascending, page-ascending,
/// never CONTINUE — arbitrary order and missing ZERO records are both
/// legal), then the verbatim tail (which ends with 0x00 EOF).
pub fn join_stream<W: Write>(store: &MemStore, manifest: &Hash, w: &mut W) -> Result<()> {
    join_impl(store, manifest, w, None)
}

/// The lazy block's sub-1 MiB pages ride the light stream verbatim: the
/// device-state load itself reads guest RAM below the 1 MiB line (kvm-
/// tpr-opt's vapic_post_load reads and patches the option-ROM area —
/// kvmvapic.c), long before the serve's registration could be live.
pub const LAZY_LOW_BYTES: u64 = 1 << 20;

/// Phase 9b's page-light stream: identical to `join_stream` but the
/// page-record END section emits only the LAZY ramblock's sub-1 MiB pages
/// (see LAZY_LOW_BYTES) — the rest of the lazy block arrives on demand
/// through the uffd serve. All other (small, ROM-ish/device) blocks' pages
/// ride the stream exactly as in the full join, so the restore is
/// byte-equivalent outside the lazy block's demand region. A complete
/// stock-consumable stream: prefix, ram START, END with those pages, and
/// the verbatim tail (EOF incl.).
pub fn join_stream_light<W: Write>(
    store: &MemStore,
    manifest: &Hash,
    lazy_block: &[u8],
    w: &mut W,
) -> Result<()> {
    join_impl(store, manifest, w, Some(lazy_block))
}

/// Read one page-chunk record and validate its fixed shape (le64(4096) ‖
/// 4096 bytes); returns the full record body (callers emit `[8..]`).
/// pub(crate): the mapped-ram join (memsnap_mapped.rs) reads the same
/// records.
pub(crate) fn read_page_chunk(store: &MemStore, h: &Hash) -> Result<Vec<u8>> {
    let chunk = store.read_record(CHUNK_TAG, h)?;
    if chunk.len() != 8 + PAGE_SIZE as usize
        || u64::from_le_bytes(chunk[..8].try_into().unwrap_or([0u8; 8])) != PAGE_SIZE
    {
        return Err(corrupt(format!("chunk {h}: stored length is not one page")));
    }
    Ok(chunk)
}

/// The manifest's tail payload bytes (Phase 29 rider: the `extract-tail`
/// verb's library half). For a Firecracker snapshot this is the vmstate
/// file verbatim (commit_split's mtail slot carries it, DEVICE_STATE blob
/// and all); for a QEMU snapshot the post-RAM migration stream tail. A
/// cross-host consumer regenerates the vmstate from its fetched store
/// alone — no out-of-band file copy next to the mem.pack chunks.
pub fn extract_tail(store: &MemStore, manifest: &Hash) -> Result<Vec<u8>> {
    // The resolver, not the dense decoder: a v4 Diff's tail is its own (the
    // vmstate it captured), and the chain resolve is how a v4 body is read.
    let m = load_manifest(store, manifest)?;
    read_tail(store, &m.tail_hash)
}

/// Read the `mtail` record and return the tail bytes (length-checked).
/// pub(crate): shared by the legacy and mapped-ram joins.
pub(crate) fn read_tail(store: &MemStore, hash: &Hash) -> Result<Vec<u8>> {
    let tail = store.read_record(MTAIL_TAG, hash)?;
    let Some(hdr) = tail.get(..8) else {
        return Err(corrupt("tail record: short length"));
    };
    let tlen = u64::from_le_bytes(hdr.try_into().expect("8 bytes")) as usize;
    if tail.len() != 8 + tlen {
        return Err(corrupt("tail record: length mismatch"));
    }
    Ok(tail[8..].to_vec())
}

fn join_impl<W: Write>(
    store: &MemStore,
    manifest: &Hash,
    w: &mut W,
    skip_block: Option<&[u8]>,
) -> Result<()> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let m = decode_manifest(&mbody)?;
    if m.version == MANIFEST_VERSION_FC {
        return Err(corrupt(
            "firecracker manifest; use memsnap join --firecracker",
        ));
    }

    w.write_all(&m.prefix).map_err(CasError::Io)?;

    let total: u64 = m.blocks.iter().map(|b| b.used_length).sum();
    let mut out = Vec::new();
    out.push(SECTION_START);
    out.extend_from_slice(&m.section_id.to_be_bytes());
    out.push(3u8);
    out.extend_from_slice(b"ram");
    out.extend_from_slice(&m.instance_id.to_be_bytes());
    out.extend_from_slice(&m.version_id.to_be_bytes());
    out.extend_from_slice(&(total | RAM_SAVE_FLAG_MEM_SIZE).to_be_bytes());
    for blk in &m.blocks {
        out.push(blk.name.len() as u8);
        out.extend_from_slice(&blk.name);
        out.extend_from_slice(&blk.used_length.to_be_bytes());
    }
    out.extend_from_slice(&RAM_SAVE_FLAG_EOS.to_be_bytes());
    out.push(SECTION_FOOTER);
    out.extend_from_slice(&m.section_id.to_be_bytes());
    w.write_all(&out).map_err(CasError::Io)?;

    if let Some(lazy) = skip_block {
        if !m.blocks.iter().any(|b| b.name == lazy) {
            return Err(corrupt(format!(
                "lazy ramblock '{}' not in the manifest",
                String::from_utf8_lossy(lazy)
            )));
        }
    }
    if skip_block.is_none() || m.blocks.len() > 1 {
        let zero = zero_chunk_hash();
        let mut body = Vec::new();
        body.push(SECTION_END);
        body.extend_from_slice(&m.section_id.to_be_bytes());
        for blk in &m.blocks {
            let lazy_here = skip_block == Some(blk.name.as_slice());
            for (i, h) in blk.page_hashes.iter().enumerate() {
                if lazy_here && (i as u64) * PAGE_SIZE >= LAZY_LOW_BYTES {
                    continue;
                }
                if *h == zero {
                    continue;
                }
                let chunk = read_page_chunk(store, h)?;
                let off = (i as u64) * PAGE_SIZE;
                body.extend_from_slice(&(off | RAM_SAVE_FLAG_PAGE).to_be_bytes());
                body.push(blk.name.len() as u8);
                body.extend_from_slice(&blk.name);
                body.extend_from_slice(&chunk[8..]);
            }
        }
        body.extend_from_slice(&RAM_SAVE_FLAG_EOS.to_be_bytes());
        body.push(SECTION_FOOTER);
        body.extend_from_slice(&m.section_id.to_be_bytes());
        w.write_all(&body).map_err(CasError::Io)?;
    }

    let tail = read_tail(store, &m.tail_hash)?;
    w.write_all(&tail).map_err(CasError::Io)?;
    w.flush().map_err(CasError::Io)?;
    Ok(())
}

/// Convenience: split a vmstate file into the store at `root`.
pub fn split_file<R: Read>(r: &mut R, root: &Path) -> Result<Hash> {
    let mut store = MemStore::open(root)?;
    split_stream(r, &mut store)
}

// ---------------------------------------------------------------------------
// Phase 9.5: cross-host memory fetch
// ---------------------------------------------------------------------------

/// The transport half of the fetch: whole-file and ranged HTTP GETs.
/// Implementations must return exactly the requested bytes for a ranged
/// GET (an origin without Range support returns more and is rejected).
pub trait RangeSource {
    fn get_all(&self, path: &str) -> Result<Vec<u8>>;
    fn get_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>>;
}

/// What a fetch moved (gate accounting): bytes and records pulled from
/// the origin, and records the target store already held (the dedup win).
#[derive(Default)]
pub struct FetchStats {
    pub bytes_fetched: u64,
    pub records_fetched: u64,
    pub already_present: u64,
}

/// The chunk record's fixed wire length (16 framing + 1 + 5 tag + 8 len
/// + 4096 payload).
pub const CHUNK_RECORD_LEN: u64 = 4126;

/// Artifact-v2 magic (Phase 20, spec §20-S2): the leading 8 bytes that
/// distinguish the compressed-store artifact layout (verbatim stored
/// records + lengths table) from v1 (re-encoded plaintext records,
/// fixed-length chunk arithmetic).
pub const ARTIFACT_V2_MAGIC: &[u8; 8] = b"avsnp2\0\0";

/// The artifact's chunk-area geometry shared by every fetch path: record
/// `i` sits at `base + Σ lens[..i]` — offsets are dense prefix-sum
/// arithmetic in BOTH layouts (v1: uniform `CHUNK_RECORD_LEN` lens; v2:
/// the artifact's per-record lengths table). The prefix sums are cached
/// at construction so run offsets are O(1). Construction is checked
/// (`try_new`; `new` is the trusted-local wrapper): the sums and
/// `base + Σ lens` must fit u64, since both come straight from artifact
/// bytes on the fetch paths.
#[derive(Clone, Debug)]
pub struct ChunkArea {
    /// The chunk area's base offset in the artifact (record 0's offset).
    pub base: u64,
    /// Per-record wire lengths in artifact order.
    pub lens: Vec<u64>,
    /// Cached prefix sums of `lens`: `sums[i] = Σ lens[..i]`.
    sums: Vec<u64>,
}

impl ChunkArea {
    /// The trusted-local constructor: `try_new` plus an expect — a local
    /// artifact's geometry cannot overflow u64 offsets, and if it ever did
    /// the panic is the right loudness. Remote (artifact-fetch) input must
    /// use `try_new`.
    pub fn new(base: u64, lens: Vec<u64>) -> Self {
        Self::try_new(base, lens).expect("ChunkArea: record offsets overflow u64")
    }

    /// The remote-input constructor: every prefix sum AND `base` plus the
    /// total are checked, so a forged lengths table can never wrap the
    /// record offsets into bogus (possibly small) byte ranges. With the
    /// checks passed, every `offset(i) = base + sums[i]` fits u64.
    pub fn try_new(base: u64, lens: Vec<u64>) -> Result<Self> {
        let mut sums = Vec::with_capacity(lens.len() + 1);
        sums.push(0u64);
        let mut total = 0u64;
        for l in &lens {
            total = total
                .checked_add(*l)
                .ok_or_else(|| corrupt("chunk area: record length prefix sum overflows u64"))?;
            sums.push(total);
        }
        base.checked_add(total)
            .ok_or_else(|| corrupt("chunk area: base + record lengths overflow u64"))?;
        Ok(Self { base, lens, sums })
    }

    /// Record `i`'s byte offset in the artifact.
    pub fn offset(&self, i: usize) -> u64 {
        self.base + self.sums[i]
    }

    /// Record `i`'s wire length.
    pub fn record_len(&self, i: usize) -> u64 {
        self.lens[i]
    }

    /// The byte range covering records `[start, start+n)`: (offset, len).
    pub fn run(&self, start: usize, n: usize) -> (u64, u64) {
        (self.offset(start), self.sums[start + n] - self.sums[start])
    }

    /// The record count.
    pub fn len(&self) -> usize {
        self.lens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lens.is_empty()
    }
}

/// What an export produced: the artifact's byte length and the manifest
/// hash the artifact's mman record actually carries. For a v1/v2/v3 source
/// these are pass-throughs and the hash IS the source's; a v4 source is
/// resolved to its dense v3 form first, so the artifact's mman hash is the
/// DENSE body's — deliberately different from the source mhash (the
/// explicit cross-host contract: source-side identities keep the source
/// hash, artifact filenames / fetch URLs / fetch adoption use the exported
/// one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportedArtifact {
    pub bytes: u64,
    pub manifest: Hash,
}

/// Export a snapshot's record set as the immutable fetch artifact, in the
/// layout the store's version selects. v1 (an uncompressed store; spec:
/// `snap-<manifest-hex> = mman ‖ mtail ‖ non-zero chunk records,
/// distinct in first-appearance order, every record in its self-framing
/// wire form`). v2 (a compressed store, Phase 20 §20-S2): `ARTIFACT_V2_MAGIC ‖
/// mman ‖ mtail ‖ le32 count ‖ count × le32 record_len ‖ chunk records` —
/// the VERBATIM stored records (c-records ride the wire compressed — the
/// wire saving) plus the lengths table the fetch side needs, since
/// records are variable-length. A v4 (sparse firecracker) source is
/// resolved through its parent chain and exported as the existing
/// self-contained dense-v3 artifact — the remote side learns no new
/// format. Exported at fork time, served statically, cached piece-wise by
/// the fabric. Returns the byte length and the artifact's manifest hash.
pub fn export_artifact(
    store: &MemStore,
    manifest: &Hash,
    w: &mut dyn Write,
) -> Result<ExportedArtifact> {
    if store.compressed() {
        return export_artifact_v2(store, manifest, w);
    }
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let head = manifest_head_body(&mbody)?;
    let (m, mbody, art_manifest) = if head.version == MANIFEST_VERSION_FC_SPARSE {
        let dense = load_manifest(store, manifest)?;
        let body = encode_manifest(&dense)?;
        let h = object_hash(MMAN_TAG, &body);
        (dense, body, h)
    } else {
        let m = decode_manifest(&mbody)?;
        (m, mbody, *manifest)
    };
    let mut total = 0u64;
    let mut put = |tag: &[u8], body: &[u8]| -> Result<()> {
        let rec = crate::pack_store::encode_mem_record(tag, body)?;
        total += rec.len() as u64;
        w.write_all(&rec).map_err(CasError::Io)
    };
    put(MMAN_TAG, &mbody)?;
    let tbody = store.read_record(MTAIL_TAG, &m.tail_hash)?;
    put(MTAIL_TAG, &tbody)?;
    for h in distinct_chunk_order(&m) {
        let cbody = store.read_record(CHUNK_TAG, &h)?;
        put(CHUNK_TAG, &cbody)?;
    }
    w.flush().map_err(CasError::Io)?;
    Ok(ExportedArtifact {
        bytes: total,
        manifest: art_manifest,
    })
}

/// The v2 writer: verbatim stored records + lengths table (see
/// `export_artifact`). mman/mtail are never compressed, so their verbatim
/// bytes ARE the plain records; chunk records may carry c-records — the
/// fetch side verifies identity by plaintext re-hash (`adopt`). A v4
/// source resolves to its dense v3 form first (the artifact stays
/// self-contained v3).
fn export_artifact_v2(
    store: &MemStore,
    manifest: &Hash,
    w: &mut dyn Write,
) -> Result<ExportedArtifact> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let head = manifest_head_body(&mbody)?;
    let (mman_rec, tail_hash, order, art_manifest) = if head.version == MANIFEST_VERSION_FC_SPARSE {
        let dense = load_manifest(store, manifest)?;
        let body = encode_manifest(&dense)?;
        let h = object_hash(MMAN_TAG, &body);
        // mman records are never compressed, so the re-encoded record
        // IS the verbatim stored form the v2 artifact carries.
        let rec = crate::pack_store::encode_mem_record(MMAN_TAG, &body)?;
        let order = distinct_chunk_order(&dense);
        let tail = dense.tail_hash;
        (rec, tail, order, h)
    } else {
        let m = decode_manifest(&mbody)?;
        store.read_record(MTAIL_TAG, &m.tail_hash)?; // tag check; bytes ship verbatim
        let order = distinct_chunk_order(&m);
        let rec = store.read_record_raw(manifest)?;
        let tail = m.tail_hash;
        (rec, tail, order, *manifest)
    };
    let chunk_recs: Vec<Vec<u8>> = order
        .iter()
        .map(|h| store.read_record_raw(h))
        .collect::<Result<_>>()?;
    let mut total = 0u64;
    let mut put = |bytes: &[u8]| -> Result<()> {
        total += bytes.len() as u64;
        w.write_all(bytes).map_err(CasError::Io)
    };
    put(ARTIFACT_V2_MAGIC)?;
    put(&mman_rec)?;
    put(&store.read_record_raw(&tail_hash)?)?;
    put(&(order.len() as u32).to_le_bytes())?;
    for rec in &chunk_recs {
        put(&(rec.len() as u32).to_le_bytes())?;
    }
    for rec in &chunk_recs {
        put(rec)?;
    }
    w.flush().map_err(CasError::Io)?;
    Ok(ExportedArtifact {
        bytes: total,
        manifest: art_manifest,
    })
}

/// Distinct non-zero chunk hashes in first-appearance order — the
/// artifact's chunk sequence; export and fetch share this construction.
/// pub(crate): Phase 9.7's FetchingChunks (memserve.rs) builds its
/// hash→artifact-offset index from it.
pub(crate) fn distinct_chunk_order(m: &Manifest) -> Vec<Hash> {
    let zero = zero_chunk_hash();
    let mut seen = std::collections::BTreeSet::new();
    let mut order = Vec::new();
    for blk in &m.blocks {
        for h in &blk.page_hashes {
            if *h != zero && seen.insert(*h) {
                order.push(*h);
            }
        }
    }
    order
}

/// The fetch prefix's per-record wire cap, framing included: an mman/mtail
/// record whose "AVD1" header claims more than this is refused before any
/// ranged GET is issued. Sized by the largest LEGAL records, not guesswork:
/// - mtail carries the vmstate verbatim. The vendored Firecracker fork
///   deserializes snapshots up to SNAPSHOT_DESERIALIZATION_BYTES_LIMIT =
///   256_000_000 bytes (thirdparty/firecracker/src/vmm/src/snapshot/mod.rs),
///   so a legal mtail record is ≤ 16 B record framing + 8 B le64 length
///   prefix + 256 MB ≈ 256.0 MB.
/// - mman scales with guest RAM at ~32.1 B per 4 KiB slot in the dense
///   v2/v3 form's worst case (page_count/8 slot bitmap + 32 B per non-zero
///   slot + the small QEMU stream prefix) ≈ 0.78% of RAM: ~33 MiB for the
///   adapter's default 4 GiB guest, still under 1 GiB for a fully-dirty
///   128 GiB guest.
///
/// The header's u32 length field can claim ~4 GiB; 1 GiB keeps 4× headroom
/// over the Firecracker bound and every manifest this system produces,
/// while forged claims die at the 8-byte probe instead of driving a giant
/// GET or allocation.
pub const FETCH_RECORD_WIRE_MAX: u64 = 1 << 30;

/// The record's total wire length from its first 8 bytes ("AVD1" ‖
/// payload_len u32 LE): 16 (framing) + payload_len — refused past
/// FETCH_RECORD_WIRE_MAX. This is the only guard between the 8-byte probe
/// GET and the record GET on the remote fetch paths: the artifact header is
/// unauthenticated bytes, so the length must be bounded before it can shape
/// a request (CurlSource additionally caps the response size per GET).
fn record_len_from_header(hdr: &[u8]) -> Result<u64> {
    if hdr.len() < 8 || hdr[..4] != *b"AVD1" {
        return Err(corrupt("artifact: bad record header"));
    }
    let len = 16 + u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    if len > FETCH_RECORD_WIRE_MAX {
        return Err(corrupt(format!(
            "artifact: record length {len} past the {FETCH_RECORD_WIRE_MAX} wire cap"
        )));
    }
    Ok(len)
}

/// Fetch the artifact's prefix records (mman + mtail) into the store,
/// each verified against its expected hash before adoption. Returns the
/// decoded manifest, the artifact's chunk area (record layout — v1
/// uniform or v2 lengths table), and the prefix stats. Shared by
/// `fetch_snapshot` (eager whole-snapshot fetch, 9.5) and Phase 9.7's
/// pre-warm (manifest + tail eagerly, chunks lazily). Layout detection
/// reads the artifact's first 8 bytes: `ARTIFACT_V2_MAGIC` selects the v2
/// flow, anything else must frame as the v1 mman record header. Remote-
/// input discipline: the artifact's unauthenticated record headers are
/// length-capped (`FETCH_RECORD_WIRE_MAX`) and the chunk area is the
/// checked `ChunkArea::try_new`, so a forged artifact can neither drive a
/// huge GET nor wrap the record offsets. Fast
/// path: both records already local — the mman/mtail record lengths come
/// from re-encoding (valid for both layouts: mman/mtail are never
/// compressed), but the artifact's layout version is only the artifact's
/// to tell, so ONE tiny 8-byte probe GET still rides even on the fast
/// path, and a v2 artifact's lengths table is fetched too; a failure
/// there propagates (the caller needs the area).
pub fn fetch_prefix<S: RangeSource>(
    manifest: &Hash,
    artifact_path: &str,
    source: &S,
    store: &mut MemStore,
) -> Result<(Manifest, ChunkArea, FetchStats)> {
    if store.contains(manifest) {
        let mbody = store.read_record(MMAN_TAG, manifest)?;
        let m = decode_manifest(&mbody)?;
        if store.contains(&m.tail_hash) {
            let tbody = store.read_record(MTAIL_TAG, &m.tail_hash)?;
            let prefix_len = crate::pack_store::encode_mem_record(MMAN_TAG, &mbody)?.len() as u64
                + crate::pack_store::encode_mem_record(MTAIL_TAG, &tbody)?.len() as u64;
            let count = distinct_chunk_order(&m).len();
            let probe = source.get_range(artifact_path, 0, 8)?;
            if is_v2_probe(&probe) {
                // v2: the lengths table sits right past the prefix records.
                let table_len = 4 + 4 * count as u64;
                let table = source.get_range(artifact_path, 8 + prefix_len, table_len)?;
                let lens = parse_lengths_table(&table, count)?;
                return Ok((
                    m,
                    ChunkArea::try_new(8 + prefix_len + table_len, lens)?,
                    FetchStats {
                        already_present: 2,
                        bytes_fetched: 8 + table_len,
                        ..FetchStats::default()
                    },
                ));
            }
            return Ok((
                m,
                ChunkArea::try_new(prefix_len, vec![CHUNK_RECORD_LEN; count])?,
                FetchStats {
                    already_present: 2,
                    ..FetchStats::default()
                },
            ));
        }
    }

    let mut stats = FetchStats::default();

    // --- layout probe: the first 8 bytes name the artifact version. In v1
    //     they ARE the mman record header, so the probe doubles below.
    let probe = source.get_range(artifact_path, 0, 8)?;
    stats.bytes_fetched += 8;
    if is_v2_probe(&probe) {
        return fetch_prefix_v2(manifest, artifact_path, source, store, stats);
    }

    // --- v1 prefix: mman then mtail (two tiny header probes + two reads).
    let mman_len = record_len_from_header(&probe)?;
    let mrec = source.get_range(artifact_path, 0, mman_len)?;
    stats.bytes_fetched += mman_len;
    let (tag, mbody) = crate::pack_store::parse_mem_record(&mrec)?;
    adopt_check(&tag, &mbody, manifest, MMAN_TAG)?;
    let m = decode_manifest(&mbody)?;

    let thdr = source.get_range(artifact_path, mman_len, 8)?;
    let mtail_len = record_len_from_header(&thdr)?;
    let trec = source.get_range(artifact_path, mman_len, mtail_len)?;
    stats.bytes_fetched += 8 + mtail_len;
    let (ttag, tbody) = crate::pack_store::parse_mem_record(&trec)?;
    adopt_check(&ttag, &tbody, &m.tail_hash, MTAIL_TAG)?;
    let count = distinct_chunk_order(&m).len();
    let area = ChunkArea::try_new(mman_len + mtail_len, vec![CHUNK_RECORD_LEN; count])?;

    // --- adopt the prefix records (dedup-safe).
    if store.contains(manifest) {
        stats.already_present += 1;
    } else {
        store.write_record(MMAN_TAG, &mbody)?;
        stats.records_fetched += 1;
    }
    if store.contains(&m.tail_hash) {
        stats.already_present += 1;
    } else {
        store.write_record(MTAIL_TAG, &tbody)?;
        stats.records_fetched += 1;
    }
    Ok((m, area, stats))
}

/// The first-8-bytes artifact-version test.
fn is_v2_probe(probe: &[u8]) -> bool {
    probe.len() == 8 && probe == ARTIFACT_V2_MAGIC
}

/// The v2 prefix flow (`fetch_prefix` ran the magic probe already): mman
/// header probe at offset 8, then the mman record; the mman decodes
/// BEFORE the mtail GET, so the chunk count is known and the mtail record
/// + lengths table ride ONE combined GET.
fn fetch_prefix_v2<S: RangeSource>(
    manifest: &Hash,
    artifact_path: &str,
    source: &S,
    store: &mut MemStore,
    mut stats: FetchStats,
) -> Result<(Manifest, ChunkArea, FetchStats)> {
    let hdr = source.get_range(artifact_path, 8, 8)?;
    let mman_len = record_len_from_header(&hdr)?;
    let mrec = source.get_range(artifact_path, 8, mman_len)?;
    stats.bytes_fetched += 8 + mman_len;
    let (tag, mbody) = crate::pack_store::parse_mem_record(&mrec)?;
    adopt_check(&tag, &mbody, manifest, MMAN_TAG)?;
    let m = decode_manifest(&mbody)?;
    let count = distinct_chunk_order(&m).len();

    let thdr = source.get_range(artifact_path, 8 + mman_len, 8)?;
    let mtail_len = record_len_from_header(&thdr)?;
    let table_len = 4 + 4 * count as u64;
    let combined = source.get_range(artifact_path, 8 + mman_len, mtail_len + table_len)?;
    stats.bytes_fetched += 8 + mtail_len + table_len;
    let mtail_len = mtail_len as usize;
    let (ttag, tbody) = crate::pack_store::parse_mem_record(
        combined
            .get(..mtail_len)
            .ok_or_else(|| corrupt("artifact v2: short mtail record in combined GET"))?,
    )?;
    adopt_check(&ttag, &tbody, &m.tail_hash, MTAIL_TAG)?;
    let lens = parse_lengths_table(&combined[mtail_len..], count)?;

    // --- adopt the prefix records (dedup-safe).
    if store.contains(manifest) {
        stats.already_present += 1;
    } else {
        store.write_record(MMAN_TAG, &mbody)?;
        stats.records_fetched += 1;
    }
    if store.contains(&m.tail_hash) {
        stats.already_present += 1;
    } else {
        store.write_record(MTAIL_TAG, &tbody)?;
        stats.records_fetched += 1;
    }
    let area = ChunkArea::try_new(8 + mman_len as u64 + mtail_len as u64 + table_len, lens)?;
    Ok((m, area, stats))
}

/// The v2 lengths table: `le32 count ‖ count × le32 record_len`. The
/// count must equal the manifest's distinct chunk order — the table is
/// per-artifact, the manifest is the only other witness.
fn parse_lengths_table(bytes: &[u8], expected: usize) -> Result<Vec<u64>> {
    if bytes.len() != 4 + 4 * expected {
        return Err(corrupt(format!(
            "artifact v2: lengths table is {} bytes, want {}",
            bytes.len(),
            4 + 4 * expected
        )));
    }
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    if count != expected {
        return Err(corrupt(format!(
            "artifact v2: lengths table names {count} records, manifest names {expected}"
        )));
    }
    let mut lens = Vec::with_capacity(count);
    for i in 0..count {
        let o = 4 + i * 4;
        lens.push(u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap()) as u64);
    }
    Ok(lens)
}

/// Fetch a snapshot's missing records from an immutable export artifact
/// (spec: docs/superpowers/specs/
/// 2026-07-31-agentvfs-phase9-5-cross-host-memory-fetch-design.md).
/// mman/mtail come from the artifact's prefix (`fetch_prefix`); missing
/// chunks are coalesced over CONSECUTIVE RECORD INDICES into runs (the
/// chunk area is dense in both artifact layouts, so consecutive indices
/// are contiguous bytes) and adopted after frame + checksum + re-hash
/// verification. Records the target already holds are skipped.
pub fn fetch_snapshot<S: RangeSource>(
    manifest: &Hash,
    artifact_path: &str,
    source: &S,
    store: &mut MemStore,
) -> Result<FetchStats> {
    let (m, area, mut stats) = fetch_prefix(manifest, artifact_path, source, store)?;

    // --- missing chunks: coalesce consecutive record indices into runs.
    let order = distinct_chunk_order(&m);
    let mut runs: Vec<(usize, usize, Vec<Hash>)> = Vec::new(); // start, count, hashes
    for (i, h) in order.iter().enumerate() {
        if store.contains(h) {
            stats.already_present += 1;
            continue;
        }
        match runs.last_mut() {
            Some((start, count, hs)) if *start + *count == i => {
                *count += 1;
                hs.push(*h);
            }
            _ => runs.push((i, 1, vec![*h])),
        }
    }
    for (start, count, hashes) in runs {
        let (off, total) = area.run(start, count);
        let bytes = source.get_range(artifact_path, off, total)?;
        stats.bytes_fetched += total;
        let mut pos = 0usize;
        for (j, h) in hashes.iter().enumerate() {
            let end = pos + area.record_len(start + j) as usize;
            let slice = bytes
                .get(pos..end)
                .ok_or_else(|| corrupt("coalesced fetch: short body for declared records"))?;
            adopt(slice, h, CHUNK_TAG, store)?;
            stats.records_fetched += 1;
            pos = end;
        }
        if pos != bytes.len() {
            return Err(corrupt(
                "coalesced fetch: trailing bytes past declared records",
            ));
        }
    }
    store.commit()?;
    Ok(stats)
}

/// Verify one fetched record slice and append it to the store.
/// pub(crate): Phase 9.7's FetchingChunks adopts its fetch batches with it.
pub(crate) fn adopt(
    slice: &[u8],
    hash: &Hash,
    want_tag: &[u8],
    store: &mut MemStore,
) -> Result<()> {
    let (tag, body) = crate::pack_store::parse_mem_record(slice)?;
    // Phase 20: a fetched c-record carries compressed bytes (the wire
    // saving); identity is verified over the DECODED plaintext, then the
    // local store's own encode point re-encodes it for this store.
    let (tag, body) = match crate::compress::plain_tag(&tag) {
        Some(plain) => (plain.to_vec(), crate::compress::decode(&body)?),
        None => (tag, body),
    };
    adopt_check(&tag, &body, hash, want_tag)?;
    store.write_record(&tag, &body)?;
    Ok(())
}

fn adopt_check(tag: &[u8], body: &[u8], hash: &Hash, want_tag: &[u8]) -> Result<()> {
    if tag != want_tag {
        return Err(corrupt(format!(
            "record {hash}: tag mismatch (want '{}', got '{}')",
            String::from_utf8_lossy(want_tag),
            String::from_utf8_lossy(tag)
        )));
    }
    let actual = object_hash(tag, body);
    if actual != *hash {
        return Err(corrupt(format!(
            "record {hash}: content hash mismatch (fetched {actual})"
        )));
    }
    Ok(())
}

/// Tool-side HTTP source (curl subprocess; the daemon never touches this).
/// `base` is the origin URL prefix serving the store directory;
/// `proxy`, when set, is passed to curl's `--proxy` (the Dragonfly
/// dfdaemon proxy in the gate/production fabric).
///
/// Range discipline: the requested byte range is checked before curl is
/// spawned (zero-length and overflowing `off + len - 1` are errors, never
/// nonsense requests), and each ranged GET carries `--max-filesize` so an
/// origin that ignores the Range header cannot push a huge response onto
/// the wire — curl refuses to start past the declared size (Content-Length)
/// or aborts mid-transfer once the downloaded size passes it. The
/// exact-length check on the response stays as the second line of defense.
pub struct CurlSource {
    pub base: String,
    pub proxy: Option<String>,
}

impl CurlSource {
    fn curl(&self, path: &str, range: Option<(u64, u64)>) -> Result<Vec<u8>> {
        let url = if path.is_empty() {
            self.base.trim_end_matches('/').to_string()
        } else {
            format!("{}/{}", self.base.trim_end_matches('/'), path)
        };
        let mut cmd = std::process::Command::new("curl");
        cmd.arg("-sfS").arg("--max-time").arg("300");
        if let Some(p) = &self.proxy {
            cmd.arg("--proxy").arg(p);
        }
        if let Some((off, len)) = range {
            // Checked range arithmetic: a zero length has no inclusive end
            // byte, and `off + len - 1` must not wrap — either would send a
            // nonsense byte range.
            if len == 0 {
                return Err(CasError::InvalidInput(format!(
                    "range fetch {url}: zero-length range (offset {off})"
                )));
            }
            let end = off.checked_add(len - 1).ok_or_else(|| {
                CasError::InvalidInput(format!(
                    "range fetch {url}: range end overflows u64 (offset {off}, len {len})"
                ))
            })?;
            // Same bound on the RESPONSE: if the origin ignores the Range
            // header it may answer with the whole (much larger) file — cap
            // the download at the requested span (this environment's curl
            // 8.5.0 supports --max-filesize; exit 63 on excess).
            cmd.arg("-r").arg(format!("{off}-{end}"));
            cmd.arg("--max-filesize").arg(len.to_string());
        }
        let out = cmd
            .arg(&url)
            .output()
            .map_err(|e| CasError::InvalidInput(format!("curl: {e}")))?;
        if !out.status.success() {
            return Err(CasError::Missing(format!(
                "curl {}: exit {}: {}",
                url,
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        if let Some((_, len)) = range {
            if out.stdout.len() as u64 != len {
                return Err(corrupt(format!(
                    "range fetch {url}: got {} bytes, want {len} (origin lacks Range support?)",
                    out.stdout.len()
                )));
            }
        }
        Ok(out.stdout)
    }
}

impl RangeSource for CurlSource {
    fn get_all(&self, path: &str) -> Result<Vec<u8>> {
        self.curl(path, None)
    }

    fn get_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.curl(path, Some((offset, len)))
    }
}

#[cfg(test)]
mod layer_open_tests {
    use super::*;

    #[test]
    fn readers_are_read_only_and_publication_reuses_only_a_writable_primary() {
        let dir = tempfile::tempdir().unwrap();
        let objects = crate::object_store::ObjectStore::new_pack(dir.path());
        objects.init_layout().unwrap();
        let mut memory = MemStore::open(dir.path()).unwrap();
        memory.write_record(b"chunk", b"page").unwrap();
        memory.commit().unwrap();
        drop(memory);
        let orphan = dir
            .path()
            .join(format!("{}.tmp.4194304.7", crate::pack_store::MEM_IDX_FILE));
        std::fs::write(&orphan, b"orphan").unwrap();

        let layers = open_memory_layers(&objects).unwrap().unwrap();
        assert!(!layers.is_empty());
        assert!(layers.iter().all(MemStore::is_read_only));
        assert!(
            orphan.exists(),
            "readers must not sweep writer temporary files"
        );
        drop(layers);

        let layers = open_memory_layers_for_publication(&objects)
            .unwrap()
            .unwrap();
        assert!(!layers[0].is_read_only());
        assert!(layers[1..].iter().all(MemStore::is_read_only));
        assert!(
            !orphan.exists(),
            "the publication primary keeps writer-open semantics"
        );
    }
}

#[cfg(test)]
mod pool_compress_tests {
    //! P20-F1: on a compressed (version "3\n") store the hash pool's hasher
    //! threads lz4-encode page records off the writer thread; the writer
    //! appends the pre-encoded record verbatim.
    use super::*;

    #[test]
    fn hashers_compress_off_the_writer_thread_on_v3_stores() {
        let tmp = tempfile::tempdir().unwrap();
        // Pre-seed a v3 store root (no env — lib tests share one process).
        std::fs::write(tmp.path().join("version"), b"3\n").unwrap();
        let mut mem = MemStore::open(tmp.path()).unwrap();
        assert!(mem.compressed());
        let ((), slots) = hash_pool(4, &mut mem, |sink| {
            let mut blocks = vec![BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: 4 * PAGE_SIZE,
                page_hashes: vec![],
            }];
            sink.declare(&mut blocks[0])?;
            for i in 0..4u64 {
                let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                body.extend_from_slice(&vec![i as u8 + 1; PAGE_SIZE as usize]);
                sink.page(&mut blocks, 0, i as usize, body)?;
            }
            Ok(())
        })
        .expect("hash_pool");
        assert_eq!(slots.len(), 1);
        assert!(slots[0].iter().all(|h| *h != zero_chunk_hash()));
        // The records landed as lz4 cchunks: find one and check the algo byte.
        let pack = std::fs::read(tmp.path().join("mem.pack")).unwrap();
        let pos = pack
            .windows(6)
            .position(|w| w == b"cchunk")
            .expect("a cchunk record in mem.pack");
        assert_eq!(
            pack[pos + 6 + 8],
            crate::compress::ALGO_LZ4,
            "mem policy codec"
        );
        // Reads decode to the plaintext chunk bodies.
        for (i, h) in slots[0].iter().enumerate() {
            let body = mem.read_record(CHUNK_TAG, h).unwrap();
            assert_eq!(body.len(), 8 + PAGE_SIZE as usize);
            assert_eq!(&body[..8], &PAGE_SIZE.to_le_bytes());
            assert_eq!(body[8], i as u8 + 1);
            assert!(body[8..].iter().all(|&b| b == i as u8 + 1));
        }
        mem.commit().unwrap();
        // Reopen: recovery scans the c-records, reads still decode.
        drop(mem);
        let mem = MemStore::open(tmp.path()).unwrap();
        let body = mem.read_record(CHUNK_TAG, &slots[0][2]).unwrap();
        assert_eq!(body[8], 3);
    }
}

#[cfg(test)]
mod pool_live_tests {
    //! p64: the mapped live feed — slot refs in, per-worker contiguous hash
    //! inputs, zero collapse on the mapped bytes, and the dedup
    //! preclassification: a HIT ships the bare hash and appends nothing, a
    //! MISS alone builds the 4 KiB body.
    use super::*;

    /// A flat in-memory page space (the PageSource seam's fake: what
    /// memsnap_fc::LivePages does over the guest mappings, minus the mmap).
    struct VecPages(Vec<u8>);

    impl PageSource for VecPages {
        fn page(&self, slot: usize) -> &[u8] {
            &self.0[slot * PAGE_SIZE as usize..(slot + 1) * PAGE_SIZE as usize]
        }
    }

    fn pages_from(fills: &[u8]) -> Arc<VecPages> {
        let mut flat = Vec::with_capacity(fills.len() * PAGE_SIZE as usize);
        for &f in fills {
            flat.extend(
                std::iter::repeat_n([f; 8], PAGE_SIZE as usize / 8)
                    .into_iter()
                    .flatten(),
            );
        }
        Arc::new(VecPages(flat))
    }

    #[test]
    fn ref_cache_reuses_only_byte_identical_pages() {
        let mut pages = pages_from(&[7, 7, 7]);
        let fingerprint = ref_fingerprint(pages.page(0));
        let hash = Hash([9; 32]);
        let mut cache = RefCache::new();
        cache.insert(0, fingerprint, hash, true);
        let hit = cache
            .get(pages.as_ref(), 1, fingerprint)
            .expect("same bytes");
        assert_eq!(hit.hash, hash);
        assert!(hit.miss);

        Arc::get_mut(&mut pages).expect("unique page source").0[2 * PAGE_SIZE as usize + 16] ^= 1;
        assert_eq!(ref_fingerprint(pages.page(2)), fingerprint);
        assert!(cache.get(pages.as_ref(), 2, fingerprint).is_none());
    }

    fn seed_store(dir: &std::path::Path) -> MemStore {
        std::fs::write(dir.join("version"), b"2\n").expect("seed version");
        MemStore::open(dir).expect("MemStore::open")
    }

    /// The ref feed and the body feed name the same pages: identical slots,
    /// at every pool width.
    #[test]
    fn page_ref_feed_matches_the_body_feed() {
        // fills: distinct pages, repeats (dedup within the run), zero pages
        let fills: Vec<u8> = vec![1, 0, 2, 1, 0, 3, 2, 0, 4, 1, 3, 0];
        let zero = zero_chunk_hash();
        for width in [2usize, 3, 5] {
            let tmp = tempfile::tempdir().unwrap();
            let mut mem = seed_store(tmp.path());
            let ((), body_slots) = hash_pool(width, &mut mem, |sink| {
                let mut blocks = vec![BlockManifest {
                    name: b"pc.ram".to_vec(),
                    used_length: fills.len() as u64 * PAGE_SIZE,
                    page_hashes: vec![],
                }];
                sink.declare(&mut blocks[0])?;
                for (i, &f) in fills.iter().enumerate() {
                    if f == 0 {
                        sink.zero(&mut blocks, 0, i)?;
                    } else {
                        let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                        body.extend_from_slice(&[f; PAGE_SIZE as usize]);
                        sink.page(&mut blocks, 0, i, body)?;
                    }
                }
                Ok(())
            })
            .expect("body feed");

            let tmp2 = tempfile::tempdir().unwrap();
            let mut mem2 = seed_store(tmp2.path());
            let src = pages_from(&fills);
            let ((), ref_slots) = hash_pool_live(width, &mut mem2, src, None, |sink| {
                    let mut blocks = vec![BlockManifest {
                        name: b"pc.ram".to_vec(),
                        used_length: fills.len() as u64 * PAGE_SIZE,
                        page_hashes: vec![],
                    }];
                    sink.declare(&mut blocks[0])?;
                    for (i, _) in fills.iter().enumerate() {
                        sink.page_ref(&mut blocks, 0, i)?;
                    }
                    Ok(())
                })
                .expect("ref feed");
            assert_eq!(body_slots, ref_slots, "width {width}: slots must match");
            // zero fills collapsed to the shared zero chunk
            for (i, &f) in fills.iter().enumerate() {
                assert_eq!(ref_slots[0][i] == zero, f == 0, "width {width} slot {i}");
            }
        }
    }

    /// Dedup preclassification: against a store that already holds a page's
    /// chunk (the HIT case) the ref feed appends NOTHING — mem.pack does not
    /// grow — while a MISS alone appends its record once.
    #[test]
    fn dedup_hits_append_nothing_and_misses_append_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = seed_store(tmp.path());
        // Prefill the store with fill-7's chunk: every later 7-page is a HIT.
        let mut body7 = PAGE_SIZE.to_le_bytes().to_vec();
        body7.extend_from_slice(&[7u8; PAGE_SIZE as usize]);
        let h7 = mem.write_record(CHUNK_TAG, &body7).unwrap();
        mem.commit().unwrap();
        let before = mem.mem_len();
        drop(mem);

        let fills: Vec<u8> = vec![7, 7, 9, 7, 0, 9, 8];
        let mut mem = MemStore::open(tmp.path()).unwrap();
        let src = pages_from(&fills);
        let ((), slots) = hash_pool_live(4, &mut mem, src, None, |sink| {
            let mut blocks = vec![BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: fills.len() as u64 * PAGE_SIZE,
                page_hashes: vec![],
            }];
            sink.declare(&mut blocks[0])?;
            for (i, _) in fills.iter().enumerate() {
                sink.page_ref(&mut blocks, 0, i)?;
            }
            Ok(())
        })
        .expect("ref feed");

        // Exactly two novel chunks (fills 9 and 8) were appended: the three
        // HIT 7-pages and the zero page appended nothing. (One novel record's
        // size is probed by appending a fresh fill after the feed.)
        let grew = mem.mem_len() - before;
        let probe_before = mem.mem_len();
        let mut probe = PAGE_SIZE.to_le_bytes().to_vec();
        probe.extend_from_slice(&[0xABu8; PAGE_SIZE as usize]);
        mem.write_record(CHUNK_TAG, &probe).unwrap();
        let rec_size = mem.mem_len() - probe_before;
        mem.commit().unwrap();
        assert_eq!(
            grew, 2 * rec_size,
            "expected exactly the two novel chunk records, grew {grew} bytes (one record = {rec_size})"
        );
        assert_eq!(slots[0][0], h7, "the HIT page resolves to the stored chunk");
        assert_eq!(slots[0][1], h7);
        assert_eq!(slots[0][3], h7);
        assert_eq!(slots[0][4], zero_chunk_hash());
        assert_eq!(
            slots[0][2], slots[0][5],
            "duplicate MISS dedups to one chunk"
        );
        // and every named hash reads back its page bytes
        for (i, &f) in fills.iter().enumerate() {
            if f == 0 {
                continue;
            }
            let body = mem.read_record(CHUNK_TAG, &slots[0][i]).unwrap();
            assert_eq!(&body[8..], &[f; PAGE_SIZE as usize][..], "slot {i}");
        }
    }

    /// The --defer-land pool arm against the same warm store twice: the
    /// deferred capture appends NOTHING (mem_len frozen) yet produces the
    /// same slot map — and after the land replay the two stores hold the
    /// same records, the same index membership and the same manifest hash
    /// as the streaming arm.
    #[test]
    fn deferred_capture_buffers_then_lands_identically() {
        let fills: Vec<u8> = vec![7, 7, 9, 7, 0, 9, 8];
        let feed = |sink: &mut PoolSink| {
            let mut blocks = vec![BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: fills.len() as u64 * PAGE_SIZE,
                page_hashes: vec![],
            }];
            sink.declare(&mut blocks[0])?;
            for (i, _) in fills.iter().enumerate() {
                sink.page_ref(&mut blocks, 0, i)?;
            }
            Ok(())
        };
        // The defer path's warm-store shape: the zero chunk and fill-7's
        // chunk already landed — every 7-page is a HIT, 9/8 are MISSes.
        let prep = |dir: &std::path::Path| {
            let mut mem = seed_store(dir);
            let mut body7 = PAGE_SIZE.to_le_bytes().to_vec();
            body7.extend_from_slice(&[7u8; PAGE_SIZE as usize]);
            mem.write_record(CHUNK_TAG, &body7).unwrap();
            mem.write_record(CHUNK_TAG, &zero_chunk_body()).unwrap();
            mem.commit().unwrap();
            mem
        };

        let tmp = tempfile::tempdir().unwrap();
        let mut mem = prep(tmp.path());
        let before = mem.mem_len();
        let ((), slots_stream) =
            hash_pool_live(2, &mut mem, pages_from(&fills), None, feed).expect("streaming arm");
        mem.commit().unwrap();

        let tmp2 = tempfile::tempdir().unwrap();
        let mut mem2 = prep(tmp2.path());
        assert_eq!(mem2.mem_len(), before, "identical warm stores");
        let buf: DeferredBuf = Arc::new(Mutex::new(DeferredArena::default()));
        let ((), slots_defer) = hash_pool_live(
            2,
            &mut mem2,
            pages_from(&fills),
            Some(Arc::clone(&buf)),
            feed,
        )
                .expect("deferred capture");
        // The capture is pure: no appends, no growth.
        assert_eq!(
            mem2.mem_len(),
            before,
            "the deferred capture must not grow mem.pack"
        );
        assert_eq!(
            slots_defer, slots_stream,
            "the slot map is final at capture"
        );
        // Land: one append epoch, the replay, the capture-skipped zero
        // prime (a dedup no-op in this warm store), the commit.
        let held = std::mem::take(&mut *buf.lock().unwrap());
        {
            let _epoch = mem2.begin_append_epoch().unwrap();
            replay_deferred(&mut mem2, &held).unwrap();
            mem2.write_record(CHUNK_TAG, &zero_chunk_body()).unwrap();
            mem2.commit().unwrap();
        }
        assert_eq!(
            mem2.mem_len(),
            mem.mem_len(),
            "land appends exactly what the streaming arm appended"
        );
        // Same pack contents and the same index: every slot's record is a
        // member of both stores with byte-identical wire bytes.
        for h in slots_stream[0].iter() {
            assert!(mem2.contains(h), "landed store must index {h}");
            assert_eq!(
                mem.read_record_raw(h).unwrap(),
                mem2.read_record_raw(h).unwrap(),
                "record bytes for {h}"
            );
        }
        // The manifest is a pure function of the slot map, so the mhash a
        // deferred capture prints at `captured` IS the streaming split's
        // final hash (the fixed fields mirror commit_split's).
        let mhash = |slots: &[Vec<Hash>]| {
            let m = Manifest {
                version: MANIFEST_VERSION_FC,
                prefix: Vec::new(),
                section_id: 0,
                instance_id: 0,
                version_id: 0,
                blocks: vec![BlockManifest {
                    name: b"fc-mem".to_vec(),
                    used_length: fills.len() as u64 * PAGE_SIZE,
                    page_hashes: slots[0].clone(),
                }],
                tail_hash: ZERO_HASH,
                branch: String::new(),
                fs_root: ZERO_HASH,
            };
            object_hash(MMAN_TAG, &encode_manifest(&m).unwrap())
        };
        assert_eq!(mhash(&slots_defer), mhash(&slots_stream));
    }

    /// The c1 regression guard: a high-miss deferred capture buffers into
    /// ONE growing arena, not per-record heap boxes — the byte store holds
    /// exactly the record bytes back-to-back with an amortized-bounded
    /// capacity, and the index is one fixed-size slot per miss. (Not a
    /// wall-clock assertion: the allocation SHAPE is what regressed.)
    #[test]
    fn deferred_capture_arena_has_no_per_record_allocs() {
        let n = 10_000usize;
        // Every page distinct and non-zero (the slot number + 1 in its
        // first 8 bytes — slot 0's page must not zero-collapse): all
        // MISSes, no dedup collapse anywhere.
        let mut flat = vec![0u8; n * PAGE_SIZE as usize];
        for slot in 0..n {
            flat[slot * PAGE_SIZE as usize..][..8]
                .copy_from_slice(&((slot + 1) as u64).to_le_bytes());
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = seed_store(tmp.path());
        let body_len = 8 + PAGE_SIZE as usize; // le64(4096) ‖ page, uncompressed store
        // The pre-reserved form the split now uses: capacity covers the
        // estimate up front and must never grow mid-capture.
        let buf: DeferredBuf = Arc::new(Mutex::new(DeferredArena::with_page_estimate(n)));
        let (reserved_bytes, reserved_index) = {
            let held = buf.lock().unwrap();
            (held.bytes.capacity(), held.index.capacity())
        };
        assert!(
            reserved_bytes >= n * body_len,
            "the pre-reserve covers the estimate ({reserved_bytes} vs {})",
            n * body_len
        );
        assert!(reserved_index >= n);
        let ((), slots) = hash_pool_live(
            4,
            &mut mem,
            Arc::new(VecPages(flat)),
            Some(Arc::clone(&buf)),
            |sink| {
                let mut blocks = vec![BlockManifest {
                    name: b"pc.ram".to_vec(),
                    used_length: n as u64 * PAGE_SIZE,
                    page_hashes: vec![],
                }];
                sink.declare(&mut blocks[0])?;
                for i in 0..n {
                    sink.page_ref(&mut blocks, 0, i)?;
                }
                Ok(())
            },
        )
        .expect("deferred capture");
        assert_eq!(slots[0].len(), n);
        let held = std::mem::take(&mut *buf.lock().unwrap());
        assert_eq!(held.index.len(), n, "one fixed-size index slot per miss");
        assert_eq!(
            held.bytes.len(),
            n * body_len,
            "the record bytes back-to-back, zero per-record allocator overhead"
        );
        assert_eq!(
            held.bytes.capacity(),
            reserved_bytes,
            "the estimate covered every miss: the arena never grew mid-capture"
        );
        assert_eq!(held.index.capacity(), reserved_index);
        assert!(
            held.bytes.capacity() < 2 * held.bytes.len().max(1),
            "one amortized arena, not per-record boxes (capacity {}, len {})",
            held.bytes.capacity(),
            held.bytes.len()
        );
        // and the replay still lands every record exactly once, readable
        let before = mem.mem_len();
        {
            let _epoch = mem.begin_append_epoch().unwrap();
            replay_deferred(&mut mem, &held).unwrap();
            mem.commit().unwrap();
        }
        assert!(mem.mem_len() > before, "10k novel records landed");
        for slot in [0usize, n / 2, n - 1] {
            let body = mem.read_record(CHUNK_TAG, &slots[0][slot]).unwrap();
            assert_eq!(
                &body[8..16],
                &((slot + 1) as u64).to_le_bytes(),
                "slot {slot}"
            );
        }
    }

    /// p82 (copy in the hasher): a defer-land capture whose miss bodies are
    /// hasher-written arena spans lands byte-identically to the streaming
    /// arm — same slot map, same record wire bytes, same mem_len — over
    /// duplicate content classes, zero pages and distinct pages, and the
    /// replay is idempotent (a re-land appends nothing).
    #[test]
    fn defer_pool_hasher_copy_matches_the_streaming_arm() {
        // 48 pages: three duplicate classes, zero pages, and eight distinct
        // pages. Repeated content is claimed once for the deferred arena.
        let fills: Vec<u8> = (0..48u8)
            .map(|i| match i % 6 {
                0 => 11,
                1 => 0,
                2 => 22,
                3 => i / 6 + 40,
                4 => 11,
                _ => 33,
            })
            .collect();
        let feed = |sink: &mut PoolSink| {
            let mut blocks = vec![BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: fills.len() as u64 * PAGE_SIZE,
                page_hashes: vec![],
            }];
            sink.declare(&mut blocks[0])?;
            for (i, _) in fills.iter().enumerate() {
                sink.page_ref(&mut blocks, 0, i)?;
            }
            Ok(())
        };
        // The streaming arm (the pool's equivalence oracle): its MISS
        // records append straight to the store.
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = seed_store(tmp.path());
        let ((), slots_stream) =
            hash_pool_live(8, &mut mem, pages_from(&fills), None, feed).expect("streaming arm");
        let streamed_len = mem.mem_len();
        mem.commit().unwrap();

        // The defer arm at width 8: capture into a pre-reserved arena (the
        // production shape), then land through the replay.
        let tmp2 = tempfile::tempdir().unwrap();
        let mut mem2 = seed_store(tmp2.path());
        let buf: DeferredBuf = Arc::new(Mutex::new(DeferredArena::with_page_estimate(fills.len())));
        let before = mem2.mem_len();
        let ((), slots_defer) = hash_pool_live(
            8,
            &mut mem2,
            pages_from(&fills),
            Some(Arc::clone(&buf)),
            feed,
        )
                .expect("defer capture");
        assert_eq!(
            mem2.mem_len(),
            before,
            "the capture leaves the store untouched"
        );
        assert_eq!(slots_defer, slots_stream, "the slot map is arm-invariant");
        let held = std::mem::take(&mut *buf.lock().unwrap());
        // Each unique nonzero content is buffered once in the uncompressed
        // mem policy's FIXED 4104 B span (le64 ‖ page).
        let (recs, bytes) = held.stats();
        assert_eq!(recs, 11, "three repeated classes and eight distinct pages");
        assert_eq!(
            bytes,
            recs * (8 + PAGE_SIZE as usize),
            "fixed-size spans, none spilled"
        );
        replay_deferred(&mut mem2, &held).unwrap();
        mem2.commit().unwrap();
        assert_eq!(
            mem2.mem_len(),
            streamed_len,
            "land appends exactly the streaming arm's record bytes"
        );
        // Byte-identical store content: every slot's record is a member of
        // both stores with the same wire bytes (zero slots carry the zero
        // hash but append no record — neither arm primes it here).
        for h in slots_stream[0].iter() {
            if *h == zero_chunk_hash() {
                continue;
            }
            assert!(mem2.contains(h), "landed store must index {h}");
            assert_eq!(
                mem.read_record_raw(h).unwrap(),
                mem2.read_record_raw(h).unwrap(),
                "record wire bytes for {h}"
            );
        }
        // Replay idempotent: re-landing the same arena dedups to nothing.
        let after = mem2.mem_len();
        replay_deferred(&mut mem2, &held).unwrap();
        assert_eq!(mem2.mem_len(), after, "a re-land appends nothing");
    }

    /// p82 on a compressed (version "3\n") store: defer MISSes ride
    /// VARIABLE-SIZE pre-encoded spans — the hasher lz4-encodes, reserves
    /// the exact encoded length in the arena, and the land still matches
    /// the streaming arm byte for byte.
    #[test]
    fn defer_pool_variable_spans_on_a_compressed_store() {
        let fills: Vec<u8> = vec![1, 0, 2, 1, 0, 3, 2, 0, 4, 1, 3, 5];
        let feed = |sink: &mut PoolSink| {
            let mut blocks = vec![BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: fills.len() as u64 * PAGE_SIZE,
                page_hashes: vec![],
            }];
            sink.declare(&mut blocks[0])?;
            for (i, _) in fills.iter().enumerate() {
                sink.page_ref(&mut blocks, 0, i)?;
            }
            Ok(())
        };
        let open_v3 = |dir: &std::path::Path| {
            std::fs::write(dir.join("version"), b"3\n").expect("seed version");
            MemStore::open(dir).expect("MemStore::open")
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = open_v3(tmp.path());
        assert!(mem.compressed());
        let ((), slots_stream) =
            hash_pool_live(4, &mut mem, pages_from(&fills), None, feed).expect("streaming arm");
        let streamed_len = mem.mem_len();
        mem.commit().unwrap();

        let tmp2 = tempfile::tempdir().unwrap();
        let mut mem2 = open_v3(tmp2.path());
        let buf: DeferredBuf = Arc::new(Mutex::new(DeferredArena::with_page_estimate(fills.len())));
        let ((), slots_defer) = hash_pool_live(
            4,
            &mut mem2,
            pages_from(&fills),
            Some(Arc::clone(&buf)),
            feed,
        )
                .expect("defer capture");
        assert_eq!(slots_defer, slots_stream, "the slot map is arm-invariant");
        let held = std::mem::take(&mut *buf.lock().unwrap());
        let (recs, bytes) = held.stats();
        assert_eq!(recs, 5, "each unique nonzero content buffers one MISS");
        // lz4 crushes constant-fill pages: the encoded spans are far
        // smaller than the 4104 B plaintext shape (variable-size spans).
        assert!(
            bytes < recs * (8 + PAGE_SIZE as usize),
            "pre-encoded spans are variable-size ({bytes} B for {recs} records)"
        );
        replay_deferred(&mut mem2, &held).unwrap();
        mem2.commit().unwrap();
        assert_eq!(
            mem2.mem_len(),
            streamed_len,
            "land appends exactly the streaming arm's encoded record bytes"
        );
        for h in slots_stream[0].iter() {
            if *h == zero_chunk_hash() {
                continue; // zero slots append no record in either arm
            }
            assert!(mem2.contains(h), "landed store must index {h}");
            assert_eq!(
                mem.read_record_raw(h).unwrap(),
                mem2.read_record_raw(h).unwrap(),
                "encoded record wire bytes for {h}"
            );
            // and the landed c-records decode to the plaintext chunk body
            let body = mem2.read_record(CHUNK_TAG, h).unwrap();
            assert_eq!(body.len(), 8 + PAGE_SIZE as usize);
        }
    }
}

#[cfg(test)]
mod pool_writer_gate_tests {
    //! p84: the writer's direct slot fill + per-slot max-seq gate. Two
    //! drills against writer_loop itself (no threads): permuted-arrival
    //! fill must be byte-identical to parse-order last-writer-wins, and
    //! the dense-seq count must stay loud on a lost completion.
    use super::*;

    fn store(dir: &std::path::Path) -> MemStore {
        std::fs::write(dir.join("version"), b"2\n").expect("seed version");
        MemStore::open(dir).expect("MemStore::open")
    }

    fn completion(seq: u64, block: usize, slot: usize, hash: Hash) -> DoneMsg {
        DoneMsg::Completion {
            seq,
            block,
            slot,
            hash,
            body: None,
            record: None,
            span: None,
        }
    }

    /// Permuted arrival with duplicate-slot re-assignments: every slot
    /// lands on its PARSE-LAST (max-seq) value — exactly the old
    /// in-order-drain outcome, arrival order irrelevant.
    #[test]
    fn writer_gate_permuted_arrival_is_parse_last_writer_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = store(tmp.path());
        let (tx, rx) = mpsc::sync_channel::<DoneMsg>(16);
        // Parse order (seq): slot0=A, slot1=B, slot0=C (re-assign),
        // slot2=zero, slot1=D (re-assign), slot3=E.
        let h = |tag: &[u8]| object_hash(CHUNK_TAG, tag);
        let (a, b, c, d, e) = (h(b"A"), h(b"B"), h(b"C"), h(b"D"), h(b"E"));
        let zero = zero_chunk_hash();
        tx.send(DoneMsg::Declare { pages: 4 }).unwrap();
        // Arrive deliberately out of order (a hasher race).
        for m in [
            completion(4, 0, 1, d),
            completion(0, 0, 0, a),
            completion(5, 0, 3, e),
            completion(2, 0, 0, c),
            completion(1, 0, 1, b),
            completion(3, 0, 2, zero),
        ] {
            tx.send(m).unwrap();
        }
        drop(tx);
        let slots = writer_loop(&mut mem, rx, zero, None).expect("writer");
        // slot0: A(seq0) then C(seq2) -> C; slot1: B(seq1) then D(seq4) -> D.
        assert_eq!(
            slots,
            vec![vec![c, d, zero, e]],
            "every slot lands on its max-seq (parse-last) assignment"
        );
    }

    /// The dense-seq count is the lost-completion alarm: a gap in the
    /// from-0 seq space fails LOUD, and a complete run stays green.
    #[test]
    fn writer_gate_lost_completion_stays_loud() {
        let zero = zero_chunk_hash();
        // Missing seq 2 of {0..=3}: a hasher died between recv and send.
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = store(tmp.path());
        let (tx, rx) = mpsc::sync_channel::<DoneMsg>(8);
        tx.send(DoneMsg::Declare { pages: 4 }).unwrap();
        for (seq, slot) in [(0u64, 0usize), (1, 1), (3, 3)] {
            tx.send(completion(seq, 0, slot, zero)).unwrap();
        }
        drop(tx);
        let err = writer_loop(&mut mem, rx, zero, None).unwrap_err();
        assert!(
            matches!(err, CasError::Corrupt(_)),
            "lost completion must stay loud, got {err:?}"
        );
        // Complete dense set {0..=3}: green.
        let tmp2 = tempfile::tempdir().unwrap();
        let mut mem2 = store(tmp2.path());
        let (tx, rx) = mpsc::sync_channel::<DoneMsg>(8);
        tx.send(DoneMsg::Declare { pages: 4 }).unwrap();
        for (seq, slot) in [(0u64, 0usize), (1, 1), (2, 2), (3, 3)] {
            tx.send(completion(seq, 0, slot, zero)).unwrap();
        }
        drop(tx);
        let slots = writer_loop(&mut mem2, rx, zero, None).expect("writer");
        assert_eq!(slots, vec![vec![zero; 4]]);
    }

    #[test]
    fn writer_zero_batches_keep_slots_and_dense_count() {
        let zero = zero_chunk_hash();
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = store(tmp.path());
        let (tx, rx) = mpsc::sync_channel::<DoneMsg>(8);
        let hash = object_hash(CHUNK_TAG, b"nonzero");
        tx.send(DoneMsg::Declare { pages: 3 }).unwrap();
        tx.send(DoneMsg::Batch(vec![
            DoneMsg::ZeroBatch {
                count: 2,
                last_seq: 1,
            },
            completion(2, 0, 2, hash),
        ]))
        .unwrap();
        drop(tx);
        let slots = writer_loop(&mut mem, rx, zero, None).expect("writer");
        assert_eq!(slots, vec![vec![zero, zero, hash]]);

        let tmp = tempfile::tempdir().unwrap();
        let mut mem = store(tmp.path());
        let (tx, rx) = mpsc::sync_channel::<DoneMsg>(8);
        tx.send(DoneMsg::Declare { pages: 2 }).unwrap();
        tx.send(DoneMsg::ZeroBatch {
            count: 2,
            last_seq: 1,
        })
        .unwrap();
        drop(tx);
        let slots = writer_loop(&mut mem, rx, zero, None).expect("zero-only writer");
        assert_eq!(slots, vec![vec![zero; 2]]);
    }

    /// A completion naming an undeclared block is corruption, never a
    /// silent drop (the old drain would have wedged then errored).
    #[test]
    fn writer_gate_undeclared_block_is_loud() {
        let zero = zero_chunk_hash();
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = store(tmp.path());
        let (tx, rx) = mpsc::sync_channel::<DoneMsg>(8);
        tx.send(DoneMsg::Declare { pages: 1 }).unwrap();
        tx.send(completion(0, 5, 0, zero)).unwrap(); // block 5 never declared
        drop(tx);
        let err = writer_loop(&mut mem, rx, zero, None).unwrap_err();
        assert!(
            matches!(err, CasError::Corrupt(_)),
            "undeclared block must stay loud, got {err:?}"
        );
    }

    /// p85: the writer flattens DoneMsg::Batch into the same per-message
    /// handling — a batched permuted arrival lands parse-last (max-seq)
    /// exactly like singletons.
    #[test]
    fn writer_flattens_batches_parse_last_wins() {
        let zero = zero_chunk_hash();
        let tmp = tempfile::tempdir().unwrap();
        let mut mem = store(tmp.path());
        let (tx, rx) = mpsc::sync_channel::<DoneMsg>(8);
        let h = |tag: &[u8]| object_hash(CHUNK_TAG, tag);
        let (a, b, c) = (h(b"A"), h(b"B"), h(b"C"));
        tx.send(DoneMsg::Declare { pages: 2 }).unwrap();
        // Batch first, then a singleton: slot0 gets A(seq0) then C(seq2),
        // slot1 gets B(seq1).
        tx.send(DoneMsg::Batch(vec![
            completion(2, 0, 0, c),
            completion(0, 0, 0, a),
        ]))
        .unwrap();
        tx.send(completion(1, 0, 1, b)).unwrap();
        drop(tx);
        let slots = writer_loop(&mut mem, rx, zero, None).expect("writer");
        assert_eq!(
            slots,
            vec![vec![c, b]],
            "batch flattening keeps parse-last (max-seq) semantics"
        );
    }

    /// p85: the batched ref feed (150 pages = 2×REF_BATCH + 22, crossing
    /// the capacity-flush and tail-flush paths) lands byte-identical slots
    /// to the body feed.
    #[test]
    fn batched_ref_feed_matches_body_feed_across_batch_tails() {
        struct VecPages(Vec<u8>);
        impl PageSource for VecPages {
            fn page(&self, slot: usize) -> &[u8] {
                &self.0[slot * PAGE_SIZE as usize..(slot + 1) * PAGE_SIZE as usize]
            }
        }
        // A zero run longer than REF_BATCH exercises merging across sends.
        let fills: Vec<u8> = (0..150u32)
            .map(|i| {
                if (20..140).contains(&i) {
                    0
                } else {
                    ((i * 7 + 3) % 11) as u8
                }
            })
            .collect();
        let mut flat = Vec::with_capacity(fills.len() * PAGE_SIZE as usize);
        for &f in &fills {
            flat.extend(
                std::iter::repeat_n([f; 8], PAGE_SIZE as usize / 8)
                    .into_iter()
                    .flatten(),
            );
        }
        let src = Arc::new(VecPages(flat));
        let blocks = || {
            vec![BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: fills.len() as u64 * PAGE_SIZE,
                page_hashes: vec![],
            }]
        };

        let tmp = tempfile::tempdir().unwrap();
        let mut mem = store(tmp.path());
        let ((), body_slots) = hash_pool(3, &mut mem, |sink| {
            let mut blocks = blocks();
            sink.declare(&mut blocks[0])?;
            for (i, &f) in fills.iter().enumerate() {
                if f == 0 {
                    sink.zero(&mut blocks, 0, i)?;
                } else {
                    let mut b = PAGE_SIZE.to_le_bytes().to_vec();
                    b.extend_from_slice(&[f; PAGE_SIZE as usize]);
                    sink.page(&mut blocks, 0, i, b)?;
                }
            }
            Ok(())
        })
        .expect("body feed");

        let tmp2 = tempfile::tempdir().unwrap();
        let mut mem2 = store(tmp2.path());
        let ((), ref_slots) = hash_pool_live(3, &mut mem2, src, None, |sink| {
            let mut blocks = blocks();
            sink.declare(&mut blocks[0])?;
            for (i, _) in fills.iter().enumerate() {
                sink.page_ref(&mut blocks, 0, i)?;
            }
            Ok(())
        })
        .expect("ref feed");

        assert_eq!(body_slots, ref_slots,
            "the batched ref feed must land the body feed's slots (2 full batches + a 22-page tail)");
    }
}

#[cfg(test)]
mod p86_land_bench {
    //! p86: the land-replay cost decomposition bench — NOT a correctness
    //! test (ignored; run `cargo test -p agentvfs --release
    //! land_replay_decomposition -- --ignored --nocapture`). Prices the
    //! serial replay loop's phases on a synthetic 500k-record arena
    //! (~2.05 GiB, the c2 land shape): pure probe (all-HIT replay),
    //! encode-only (the per-record frame + blake3 checksum pass), the full
    //! all-MISS replay, and the commit's fsync floor. The p84 lesson
    //! applies: measure before building the coalescing lever.
    use super::*;
    use crate::pack_store::encode_data_record;
    use std::time::Instant;

    const N: usize = 500_000;

    fn bench_store(dir: &std::path::Path) -> MemStore {
        std::fs::write(dir.join("version"), b"2\n").expect("seed version");
        MemStore::open(dir).expect("MemStore::open")
    }

    /// Distinct page bodies: the slot index in the first 8 payload bytes,
    /// the rest zero — every record is a distinct chunk, no rng needed.
    fn synth_body(i: usize) -> Vec<u8> {
        let mut b = PAGE_SIZE.to_le_bytes().to_vec();
        b.extend_from_slice(&(i as u64).to_le_bytes());
        b.resize(8 + PAGE_SIZE as usize, 0);
        b
    }

    #[test]
    #[ignore]
    fn land_replay_decomposition_bench() {
        let t = Instant::now();
        let mut arena = DeferredArena::with_page_estimate(N);
        for i in 0..N {
            let body = synth_body(i);
            let h = object_hash(CHUNK_TAG, &body);
            arena.push(h, None, Some(&body));
        }
        let (recs, bytes) = arena.stats();
        println!(
            "build: {:.1} ms ({} records, {} MiB arena)",
            t.elapsed().as_secs_f64() * 1e3,
            recs,
            bytes >> 20
        );

        // Encode-only: the per-record frame + blake3 checksum pass over
        // the arena bytes (no store, no syscall).
        let t = Instant::now();
        let mut sink = 0usize;
        for i in 0..N {
            let rec = encode_data_record(CHUNK_TAG, arena.slice(&arena.index[i])).unwrap();
            sink += rec.len();
        }
        std::hint::black_box(sink);
        let encode_ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "encode-only: {encode_ms:.1} ms ({:.2} us/record)",
            encode_ms / N as f64 * 1e3
        );

        // p86 ablations: the batcher's per-record primitives in isolation
        // (50k samples each — the arena head exceeds L3, so the body reads
        // are DRAM-cold for every variant alike).
        let m = N.min(50_000);
        // (a) incremental blake3 over header‖body (the piecewise checksum)
        let hdr = [7u8; 14];
        let mut acc = 0u64;
        let t = Instant::now();
        for i in 0..m {
            let mut h = blake3::Hasher::new();
            h.update(&hdr);
            h.update(arena.slice(&arena.index[i]));
            acc ^= u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap());
        }
        let incr_ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "(a) incremental blake3: {incr_ms:.1} ms ({:.2} us/record)",
            incr_ms / m as f64 * 1e3
        );
        std::hint::black_box(acc);
        // (b) one-shot blake3 over the same bodies (checksum8's shape)
        let t = Instant::now();
        for i in 0..m {
            let d = blake3::hash(arena.slice(&arena.index[i]));
            acc ^= u64::from_le_bytes(d.as_bytes()[..8].try_into().unwrap());
        }
        let oneshot_ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "(b) one-shot blake3: {oneshot_ms:.1} ms ({:.2} us/record)",
            oneshot_ms / m as f64 * 1e3
        );
        std::hint::black_box(acc);
        // (c) the intra-batch pending set: insert+contains per record
        let mut set = std::collections::HashSet::new();
        let t = Instant::now();
        for i in 0..m {
            set.insert(arena.index[i].hash);
            if set.len() >= 256 {
                set.clear();
            }
        }
        let set_ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "(c) pending-set insert: {set_ms:.1} ms ({:.2} us/record)",
            set_ms / m as f64 * 1e3
        );
        std::hint::black_box(set.len());
        // (d) the write shape on this fs: 200 MiB as 1 MiB writes vs 4104 B writes
        let tmpw = tempfile::tempdir_in("/mnt/disk/tmp").unwrap();
        let wpath = tmpw.path().join("w.bin");
        let mut w = std::fs::OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(&wpath)
            .unwrap();
        let mib = vec![7u8; 1 << 20];
        let t = Instant::now();
        for _ in 0..200 {
            std::io::Write::write_all(&mut w, &mib).unwrap();
        }
        let big_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        for _ in 0..(200 * (1 << 20) / 4104) {
            std::io::Write::write_all(&mut w, &mib[..4104]).unwrap();
        }
        let small_ms = t.elapsed().as_secs_f64() * 1e3;
        println!("(d) 200 MiB append: 1 MiB writes {big_ms:.1} ms vs 4104 B writes {small_ms:.1} ms ({:.2} us/write)", small_ms / (200.0 * (1 << 20) as f64 / 4104.0) * 1e3);
        drop(w);

        // All-MISS replay against an empty store: probe + encode + append
        // + envelope + insert. /mnt/disk, NOT /tmp — the root LV is tight.
        let tmp = tempfile::tempdir_in("/mnt/disk/tmp").unwrap();
        let mut mem = bench_store(tmp.path());
        let _epoch = mem.begin_append_epoch().unwrap();
        let t = Instant::now();
        replay_deferred(&mut mem, &arena).unwrap();
        let full_ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "all-MISS replay: {full_ms:.1} ms ({:.2} us/record)",
            full_ms / N as f64 * 1e3
        );

        // The commit = the fsync floor at ~2 GiB appended.
        let t = Instant::now();
        mem.commit().unwrap();
        let commit_ms = t.elapsed().as_secs_f64() * 1e3;
        println!("commit (fsync floor): {commit_ms:.1} ms");

        // All-HIT replay (everything now present): the pure probe cost.
        let t = Instant::now();
        replay_deferred(&mut mem, &arena).unwrap();
        let hit_ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "all-HIT replay (pure probe): {hit_ms:.1} ms ({:.2} us/record)",
            hit_ms / N as f64 * 1e3
        );

        println!(
            "derived per-record: write-side {:.2} us = encode {:.2} + syscalls/envelope/insert ~{:.2} (us)",
            (full_ms - hit_ms) / N as f64 * 1e3,
            encode_ms / N as f64 * 1e3,
            (full_ms - hit_ms - encode_ms) / N as f64 * 1e3
        );
    }
}

#[cfg(test)]
mod p88_capture_bench {
    //! p88: pricing probes for the post-p85 capture residual — NOT
    //! correctness tests (ignored; run `cargo test -p agentvfs --release
    //! p88 -- --ignored --nocapture`). The open question: c2's hash_walk
    //! runs 435 ms at t16 (12 µs/miss/hasher) vs 2750 ms at t1 (4.9
    //! µs/miss) — what degrades 2.5× per hasher? The remaining per-page
    //! shared state after p85's channel batching is the TieredIndex probe:
    //! delta RwLock read + base RwLock read + Arc clone per lookup. Two
    //! instruments: (1) the probe's threaded throughput in isolation,
    //! (2) the full capture pool's width curve in-process (synthetic page
    //! source, no VM, defer-land shape — the c2 capture's exact pipeline).
    use super::*;
    use std::time::Instant;

    const P: usize = 100_000;

    fn bench_store(dir: &std::path::Path) -> MemStore {
        std::fs::write(dir.join("version"), b"2\n").expect("seed version");
        MemStore::open(dir).expect("MemStore::open")
    }

    /// (1) TieredIndex::contains threaded throughput over a 100k-entry
    /// store, 50% present / 50% absent hashes per thread.
    #[test]
    #[ignore]
    fn p88_index_probe_scaling() {
        let tmp = tempfile::tempdir_in("/mnt/disk/tmp").unwrap();
        {
            let mut mem = bench_store(tmp.path());
            for i in 0..P {
                mem.write_record(b"tst", format!("probe-seed-{i}").as_bytes())
                    .unwrap();
            }
            mem.commit().unwrap();
        }
        // Reopen: the seeded records sit behind the adopted base table.
        let mem = bench_store(tmp.path());
        let index = mem.shared_index();
        let present: Vec<Hash> = (0..P)
            .map(|i| object_hash(b"tst", format!("probe-seed-{i}").as_bytes()))
            .collect();
        let absent: Vec<Hash> = (0..P)
            .map(|i| object_hash(b"tst", format!("probe-absent-{i}").as_bytes()))
            .collect();
        for width in [1usize, 4, 16] {
            let t = Instant::now();
            std::thread::scope(|s| {
                for tno in 0..width {
                    let index = Arc::clone(&index);
                    let present = &present[..];
                    let absent = &absent[..];
                    s.spawn(move || {
                        let mut hits = 0usize;
                        for i in 0..P {
                            let h = if i % 2 == 0 {
                                &present[(i * 7919 + tno * 31) % P]
                            } else {
                                &absent[(i * 104729 + tno * 17) % P]
                            };
                            hits += index.contains(h) as usize;
                        }
                        std::hint::black_box(hits);
                    });
                }
            });
            let ms = t.elapsed().as_secs_f64() * 1e3;
            println!(
                "probe width {width}: {ms:.1} ms, {:.2} Mprobes/s",
                (P * width) as f64 / ms / 1000.0
            );
        }
    }

    /// (2) The capture pool's width curve over 200k distinct non-zero
    /// pages (~820 MiB), defer-land shape, empty store (all MISS).
    #[test]
    #[ignore]
    fn p88_pool_capture_scaling() {
        struct VecPages(Vec<u8>);
        impl PageSource for VecPages {
            fn page(&self, slot: usize) -> &[u8] {
                &self.0[slot * PAGE_SIZE as usize..(slot + 1) * PAGE_SIZE as usize]
            }
        }
        const PAGES: usize = 200_000;
        let mut flat = Vec::with_capacity(PAGES * PAGE_SIZE as usize);
        for i in 0..PAGES {
            flat.extend_from_slice(&(i as u64).to_le_bytes());
            flat.resize(flat.len() + PAGE_SIZE as usize - 8, (i % 251) as u8);
        }
        let src = Arc::new(VecPages(flat));
        for width in [1usize, 4, 16] {
            let tmp = tempfile::tempdir_in("/mnt/disk/tmp").unwrap();
            let mut mem = bench_store(tmp.path());
            let buf: DeferredBuf = Arc::new(Mutex::new(DeferredArena::with_page_estimate(PAGES)));
            let src = Arc::clone(&src);
            let t = Instant::now();
            let ((), slots) = hash_pool_live(width, &mut mem, src, Some(buf), |sink| {
                let mut blocks = vec![BlockManifest {
                    name: b"pc.ram".to_vec(),
                    used_length: PAGES as u64 * PAGE_SIZE,
                    page_hashes: vec![],
                }];
                sink.declare(&mut blocks[0])?;
                for i in 0..PAGES {
                    sink.page_ref(&mut blocks, 0, i)?;
                }
                Ok(())
            })
            .expect("capture");
            let ms = t.elapsed().as_secs_f64() * 1e3;
            let per = ms / PAGES as f64 * 1e3;
            std::hint::black_box(&slots);
            println!("pool width {width}: {ms:.1} ms ({per:.2} us/miss)");
        }
    }
}

#[cfg(test)]
mod p108_parallel_land_tests {
    //! p108: the parallel land replay must land byte-identical mem.pack and
    //! meta.log bytes to the serial replay — the appended record sequence
    //! (first-occurrence order over the arena index), the deterministic
    //! framing, and the dedup authority are all unchanged; only who frames
    //! (workers) and when (windowed rounds) differs. These tests build one
    //! arena mixing every slot shape — plaintext, pre-encoded, spilled,
    //! intra-arena duplicates, already-in-store — and compare whole files.
    use super::*;

    fn chunk_body(fill: u8, i: usize) -> Vec<u8> {
        let mut b = PAGE_SIZE.to_le_bytes().to_vec();
        let mut page = vec![fill; PAGE_SIZE as usize];
        page[..8].copy_from_slice(&(i as u64).to_le_bytes());
        page[8..16].copy_from_slice(&(i as u64).rotate_left(17).to_le_bytes());
        b.extend_from_slice(&page);
        b
    }

    fn p108_seed(dir: &std::path::Path) -> MemStore {
        std::fs::write(dir.join("version"), b"2\n").expect("seed version");
        MemStore::open(dir).expect("MemStore::open")
    }

    /// One arena with every shape; returns (arena, pre-landed body) — the
    /// pre-landed record is written to the store BEFORE the replay, so both
    /// paths meet it as a dedup HIT.
    fn build_arena(unique: usize, store: &mut MemStore) -> DeferredArena {
        let mut arena = DeferredArena::default();
        for i in 0..unique {
            let body = chunk_body((i % 250 + 1) as u8, i);
            let h = object_hash(CHUNK_TAG, &body);
            if i % 3 == 0 {
                // pre-encoded arm: the compressed-store capture's shape
                let rec = crate::pack_store::encode_data_record(CHUNK_TAG, &body).unwrap();
                arena.push(h, Some(&rec), None);
            } else {
                arena.push(h, None, Some(&body));
            }
            if i % 7 == 0 {
                // intra-arena duplicate: first occurrence lands, this skips
                arena.push(h, None, Some(&body));
            }
        }
        // A hash already in the store: a capture→land-window sibling's
        // append, replayed here as a dedup HIT.
        let prior = chunk_body(251, usize::MAX);
        store.write_record(CHUNK_TAG, &prior).unwrap();
        store.commit().unwrap();
        arena.push(object_hash(CHUNK_TAG, &prior), None, Some(&prior));
        // Two spilled slots (the arena overflow arm).
        for j in 0..2usize {
            let body = chunk_body(252, usize::MAX - 1 - j);
            let h = object_hash(CHUNK_TAG, &body);
            let off = arena.spill.len() as u64;
            arena.spill.push(body.clone());
            arena.index.push(DeferredSlot {
                hash: h,
                off,
                len: body.len() as u32,
                pre_encoded: false,
                spilled: true,
            });
        }
        arena
    }

    /// Land one arena into one store via the given replay, then the
    /// capture-skipped zero prime + commit (DeferredSplit::land's tail).
    fn land_with(
        store: &mut MemStore,
        arena: &DeferredArena,
        replay: fn(&mut MemStore, &DeferredArena) -> Result<()>,
    ) {
        let _epoch = store.begin_append_epoch().unwrap();
        replay(store, arena).unwrap();
        store.write_record(CHUNK_TAG, &zero_chunk_body()).unwrap();
        store.commit().unwrap();
    }

    fn assert_stores_identical(a: &std::path::Path, b: &std::path::Path) {
        for f in ["mem.pack", "meta.log"] {
            let ba = std::fs::read(a.join(f)).unwrap();
            let bb = std::fs::read(b.join(f)).unwrap();
            assert_eq!(ba.len(), bb.len(), "{f} length");
            assert_eq!(ba, bb, "{f} bytes differ between serial and parallel land");
        }
    }

    #[test]
    fn p108_parallel_land_matches_serial_byte_for_byte() {
        let unique = 2400; // past LAND_PAR_MIN_RECS, the 256-record batch
        // flush boundary, and the 64-slot chunk boundary
        let ta = tempfile::tempdir().unwrap();
        let mut serial_store = p108_seed(ta.path());
        let arena = build_arena(unique, &mut serial_store);
        assert!(arena.index.len() >= LAND_PAR_MIN_RECS);
        // Clone the pre-land state for the other stores.
        let pre_len = serial_store.mem_len();

        let tb = tempfile::tempdir().unwrap();
        let mut par4 = p108_seed(tb.path());
        let _arena2 = build_arena(unique, &mut par4); // same deterministic bodies
        assert_eq!(par4.mem_len(), pre_len, "identical pre-land stores");

        land_with(&mut serial_store, &arena, replay_deferred_serial);
        land_with(&mut par4, &arena, |m, a| replay_deferred_par(m, a, 4));
        assert_stores_identical(ta.path(), tb.path());

        // A wider pool (reorder coverage) and the env-dispatched default.
        let tc = tempfile::tempdir().unwrap();
        let mut par8 = p108_seed(tc.path());
        let _ = build_arena(unique, &mut par8);
        land_with(&mut par8, &arena, |m, a| replay_deferred_par(m, a, 8));
        assert_stores_identical(ta.path(), tc.path());

        let td = tempfile::tempdir().unwrap();
        let mut dispatched = p108_seed(td.path());
        let _ = build_arena(unique, &mut dispatched);
        land_with(&mut dispatched, &arena, replay_deferred);
        assert_stores_identical(ta.path(), td.path());
    }

    #[test]
    fn p108_parallel_land_across_windows() {
        // Past LAND_PAR_WINDOW_CHUNKS (128 chunks = 8192 records): the
        // windowed join/append rounds must still produce identical bytes.
        let unique = 8300;
        let ta = tempfile::tempdir().unwrap();
        let mut serial_store = p108_seed(ta.path());
        let arena = build_arena(unique, &mut serial_store);
        let total_chunks = arena.index.len().div_ceil(LAND_CHUNK_RECS);
        assert!(total_chunks > LAND_PAR_WINDOW_CHUNKS);

        let tb = tempfile::tempdir().unwrap();
        let mut par = p108_seed(tb.path());
        let _ = build_arena(unique, &mut par);

        land_with(&mut serial_store, &arena, replay_deferred_serial);
        land_with(&mut par, &arena, |m, a| replay_deferred_par(m, a, 4));
        assert_stores_identical(ta.path(), tb.path());
    }
}

#[cfg(test)]
mod sparse_tests {
    //! Manifest v4 (the sparse firecracker Diff form): the strict codec,
    //! the parent-chain resolver's fail-closed matrix, and the head probe.
    //! The chain tests drive the resolver through a fake mman reader so
    //! cycles and depth runs are constructible without hash fixed points.
    use super::*;

    fn run(start: u64, len: u64) -> SparseRun {
        SparseRun { start, len }
    }

    /// A well-formed 8-slot v4 body: non-zero at [2,5), zero override at
    /// [5,7), parent = hash "p", depth 3.
    fn good_sparse() -> SparseManifest {
        SparseManifest {
            depth: 3,
            parent: object_hash(b"mman", b"p"),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: 8 * PAGE_SIZE,
                nonzero_runs: vec![run(2, 3)],
                hashes: vec![
                    object_hash(b"chunk", b"h2"),
                    object_hash(b"chunk", b"h3"),
                    object_hash(b"chunk", b"h4"),
                ],
                zero_runs: vec![run(5, 2)],
            },
            tail_hash: object_hash(b"mtail", b"t"),
            branch: String::new(),
            fs_root: object_hash(b"blob", b"r"),
        }
    }

    fn flip(mut body: Vec<u8>, off: usize, v: u8) -> Vec<u8> {
        body[off] = v;
        body
    }

    #[test]
    fn sparse_round_trip_and_head() {
        let sp = good_sparse();
        let body = encode_sparse_manifest(&sp).expect("encode");
        let back = decode_sparse_manifest(&body).expect("decode");
        assert_eq!(back, sp, "round trip is byte-exact");
        // the head projects the same facts; block_count pins the
        // single-block FC shape
        let head = manifest_head_body(&body).expect("head");
        assert_eq!(head.version, MANIFEST_VERSION_FC_SPARSE);
        assert_eq!(head.depth, 3);
        assert_eq!(head.parent, Some(sp.parent));
        assert_eq!(head.tail_hash, sp.tail_hash);
        assert_eq!(head.fs_root, sp.fs_root);
        assert_eq!(head.page_count, 8);
        assert_eq!(head.block_count, 1);
        assert!(head.is_fc());
    }

    #[test]
    fn dense_decoder_loudly_refuses_v4() {
        let body = encode_sparse_manifest(&good_sparse()).expect("encode");
        let e = decode_manifest(&body).expect_err("v4 must not decode dense");
        let msg = format!("{e}");
        assert!(
            msg.contains("version 4") && msg.contains("sparse"),
            "the refusal must say what and why: {msg}"
        );
    }

    /// Encode a mutated SparseManifest; a mutation the encoder refuses
    /// surfaces as an empty body, which the decoder must also refuse —
    /// either way the caller's `assert!(round(...))` holds exactly when
    /// the mutated shape is malformed.
    fn encode_manual(mutate: impl FnOnce(&mut SparseManifest)) -> Vec<u8> {
        let mut sp = good_sparse();
        mutate(&mut sp);
        encode_sparse_manifest(&sp).unwrap_or_default()
    }

    #[test]
    fn sparse_rejects_every_malformed_body() {
        let sp = good_sparse();
        let body = encode_sparse_manifest(&sp).expect("encode");
        let round = |b: &[u8]| decode_sparse_manifest(b).is_err();

        // Structural framing.
        assert!(round(&body[..body.len() - 1]), "truncated");
        let mut trailing = body.clone();
        trailing.push(0);
        assert!(round(&trailing), "trailing bytes");
        assert!(round(&flip(body.clone(), 0, 5)), "wrong version");
        assert!(round(&flip(body.clone(), 4, 11)), "wrong page_bits");
        assert!(round(&flip(body.clone(), 8, 1)), "non-empty prefix");
        assert!(round(&flip(body.clone(), 24, 0)), "depth 0");
        assert!(
            round(&flip(body.clone(), 24, u32::MAX as u8)),
            "over-deep depth byte"
        );
        let mut no_parent = body.clone();
        no_parent[28..60].copy_from_slice(&[0u8; 32]);
        assert!(round(&no_parent), "ZERO parent");

        // Byte-level run mutations (single-run list): out of bounds and
        // the empty run. Layout: depth@24, parent@28..60, name_len@60,
        // name@61..67, used@67, pages@75, nz_count@83, runs@87.
        let runs_off = 87;
        let mut oob = body.clone();
        oob[runs_off..runs_off + 8].copy_from_slice(&8u64.to_le_bytes()); // start == page_count
        assert!(round(&oob), "run past the page space");
        let mut empty = body.clone();
        empty[runs_off + 8..runs_off + 16].copy_from_slice(&0u64.to_le_bytes());
        assert!(round(&empty), "empty run");
        // Claim a longer run than the hash region holds (the byte flip
        // misaligns every later field, so decode must fail somewhere).
        let mut b = body.clone();
        b[runs_off + 8..runs_off + 16].copy_from_slice(&4u64.to_le_bytes());
        assert!(round(&b), "hash count must match the runs");

        // Multi-run discipline through the encoder (which the decoder
        // mirrors): overlap, order, cross-list collision, counts, identity.
        assert!(
            round(&encode_manual(|s| {
                s.block.nonzero_runs = vec![run(0, 4), run(3, 2)];
            })),
            "overlapping non-zero runs"
        );
        assert!(
            round(&encode_manual(|s| {
                s.block.nonzero_runs = vec![run(4, 1), run(0, 1)];
            })),
            "non-ascending non-zero runs"
        );
        assert!(
            round(&encode_manual(|s| {
                s.block.zero_runs = vec![run(0, 1), run(0, 1)];
            })),
            "overlapping zero runs"
        );
        assert!(
            round(&encode_manual(|s| {
                s.block.zero_runs = vec![run(4, 2)];
            })),
            "zero run colliding with a non-zero run"
        );
        assert!(
            round(&encode_manual(|s| {
                s.block.hashes.push(object_hash(b"chunk", b"extra"));
            })),
            "hash count mismatch"
        );
        assert!(
            round(&encode_manual(|s| {
                s.block.hashes.pop();
            })),
            "hash count short"
        );
        assert!(
            round(&encode_manual(|s| {
                s.depth = 0;
            })),
            "depth 0"
        );
        assert!(
            round(&encode_manual(|s| {
                s.depth = MANIFEST_MAX_DEPTH + 1;
            })),
            "depth past the cap"
        );
        assert!(
            round(&encode_manual(|s| {
                s.parent = ZERO_HASH;
            })),
            "ZERO parent"
        );
        // Geometry: a used_length the runs exceed (encoder refuses — the
        // empty fallback body then refuses at decode), and a byte-patched
        // page_count that disagrees with used_length (the decoder's own
        // geometry check).
        assert!(
            round(&encode_manual(|s| {
                s.block.used_length = 3 * PAGE_SIZE;
            })),
            "runs past a shrunken page space"
        );
        {
            let mut b = body.clone();
            // used@67, page_count@75: claim 7 pages over an 8-page geometry.
            b[75..83].copy_from_slice(&7u64.to_le_bytes());
            assert!(round(&b), "page_count disagreeing with used_length");
        }
        assert!(
            round(&encode_manual(|s| {
                s.block.used_length = 0;
            })),
            "zero-length page space"
        );
        assert!(
            round(&encode_manual(|s| {
                s.block.name.clear();
            })),
            "empty name"
        );
        assert!(
            round(&encode_manual(|s| {
                s.block.zero_runs = vec![run(2, 1), run(0, 1)];
                s.block.nonzero_runs = vec![];
                s.block.hashes.clear();
            })),
            "unsorted zero runs"
        );
    }

    /// A fake mman store: hash → body, for resolver tests. `read` returns
    /// Err(Missing) for unknown hashes.
    struct FakeStore {
        bodies: std::collections::BTreeMap<Hash, Vec<u8>>,
    }

    impl FakeStore {
        fn read(&self, h: &Hash) -> Result<Vec<u8>> {
            self.bodies.get(h).cloned().ok_or_else(|| {
                CasError::Missing(format!("missing mman {}", crate::hash::hash_to_hex(h)))
            })
        }
    }

    /// A dense v3 FC full manifest body over `page_hashes`.
    fn dense_body(page_hashes: Vec<Hash>) -> Vec<u8> {
        encode_manifest(&Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![BlockManifest {
                name: b"fc-mem".to_vec(),
                used_length: page_hashes.len() as u64 * PAGE_SIZE,
                page_hashes,
            }],
            tail_hash: object_hash(b"mtail", b"root-tail"),
            branch: String::new(),
            fs_root: object_hash(b"blob", b"root-fs"),
        })
        .expect("encode dense")
    }

    fn sparse_body(sp: &SparseManifest) -> Vec<u8> {
        encode_sparse_manifest(sp).expect("encode sparse")
    }

    /// An empty-runs sparse layer (pure inheritance) over `parent`.
    fn link(depth: u32, parent: Hash) -> SparseManifest {
        SparseManifest {
            depth,
            parent,
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: 4 * PAGE_SIZE,
                nonzero_runs: vec![],
                hashes: vec![],
                zero_runs: vec![],
            },
            tail_hash: ZERO_HASH,
            branch: String::new(),
            fs_root: ZERO_HASH,
        }
    }

    #[test]
    fn chain_resolves_to_the_dense_oracle() {
        let zero = zero_chunk_hash();
        let pages: Vec<Hash> = (0..8u8)
            .map(|i| object_hash(b"chunk", format!("page-{i}").as_bytes()))
            .collect();

        // Root: dense v3 full = [p0..p7]. Child: zero-override [0,1),
        // novel [6,8) with a dedup-hit of p0 at slot 7; the rest absent.
        // Grandchild: re-dirty slot 0 to a real chunk, plus a dedup-hit of
        // p3 — recorded, never absent.
        let root = object_hash(b"mman", b"root");
        let child = object_hash(b"mman", b"child");
        let gc = object_hash(b"mman", b"gc");
        let child_body = sparse_body(&SparseManifest {
            depth: 1,
            parent: root,
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: 8 * PAGE_SIZE,
                nonzero_runs: vec![run(6, 2)],
                hashes: vec![object_hash(b"chunk", b"new6"), pages[0]],
                zero_runs: vec![run(0, 1)],
            },
            tail_hash: object_hash(b"mtail", b"child-tail"),
            branch: String::new(),
            fs_root: object_hash(b"blob", b"child-fs"),
        });
        let gc_body = sparse_body(&SparseManifest {
            depth: 2,
            parent: child,
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: 8 * PAGE_SIZE,
                nonzero_runs: vec![run(0, 1), run(3, 1)],
                hashes: vec![object_hash(b"chunk", b"redirty0"), pages[3]],
                zero_runs: vec![],
            },
            tail_hash: object_hash(b"mtail", b"gc-tail"),
            branch: String::new(),
            fs_root: object_hash(b"blob", b"gc-fs"),
        });
        let store = FakeStore {
            bodies: [
                (root, dense_body(pages.clone())),
                (child, child_body),
                (gc, gc_body),
            ]
            .into_iter()
            .collect(),
        };

        // The root decodes dense; the chain composes slot by slot.
        let expect_root = Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![BlockManifest {
                name: b"fc-mem".to_vec(),
                used_length: 8 * PAGE_SIZE,
                page_hashes: pages.clone(),
            }],
            tail_hash: object_hash(b"mtail", b"root-tail"),
            branch: String::new(),
            fs_root: object_hash(b"blob", b"root-fs"),
        };
        assert_eq!(
            resolve_manifest(&mut |h| store.read(h), &root).expect("root"),
            expect_root,
            "a dense root resolves to itself"
        );

        let mut expect_child = expect_root.clone();
        expect_child.blocks[0].page_hashes[0] = zero; // the zero override
        expect_child.blocks[0].page_hashes[6] = object_hash(b"chunk", b"new6");
        expect_child.blocks[0].page_hashes[7] = pages[0]; // the dedup-hit slot
        expect_child.tail_hash = object_hash(b"mtail", b"child-tail");
        expect_child.fs_root = object_hash(b"blob", b"child-fs");
        assert_eq!(
            resolve_manifest(&mut |h| store.read(h), &child).expect("child"),
            expect_child,
            "one link: overrides + novels, parent slots elsewhere"
        );

        expect_child.blocks[0].page_hashes[0] = object_hash(b"chunk", b"redirty0");
        expect_child.blocks[0].page_hashes[3] = pages[3]; // the dedup-hit slot
        expect_child.tail_hash = object_hash(b"mtail", b"gc-tail");
        expect_child.fs_root = object_hash(b"blob", b"gc-fs");
        assert_eq!(
            resolve_manifest(&mut |h| store.read(h), &gc).expect("grandchild"),
            expect_child,
            "two links compose in root-to-leaf order"
        );
    }

    #[test]
    fn resolver_fails_closed_on_missing_parent_and_cycle() {
        let pages: Vec<Hash> = (0..4u8)
            .map(|i| object_hash(b"chunk", format!("q{i}").as_bytes()))
            .collect();
        let root = object_hash(b"mman", b"root");
        let a = object_hash(b"mman", b"a");
        let b = object_hash(b"mman", b"b");

        // a → b → a: the cycle.
        let mk = |depth: u32, parent: Hash, slot: u64| SparseManifest {
            depth,
            parent,
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            block: SparseBlock {
                name: b"fc-mem".to_vec(),
                used_length: 4 * PAGE_SIZE,
                nonzero_runs: vec![run(slot, 1)],
                hashes: vec![pages[slot as usize]],
                zero_runs: vec![],
            },
            tail_hash: ZERO_HASH,
            branch: String::new(),
            fs_root: ZERO_HASH,
        };
        let store = FakeStore {
            bodies: [
                (root, dense_body(pages.clone())),
                (a, sparse_body(&mk(2, b, 0))),
                (b, sparse_body(&mk(1, a, 1))),
            ]
            .into_iter()
            .collect(),
        };
        let e = resolve_manifest(&mut |h| store.read(h), &a).expect_err("cycle");
        assert!(format!("{e}").contains("cycle"), "got: {e}");

        // Missing parent: a lone sparse body naming an absent hash.
        let orphan = sparse_body(&mk(1, object_hash(b"mman", b"never-landed"), 0));
        let store2 = FakeStore {
            bodies: [(root, dense_body(pages.clone())), (a, orphan)]
                .into_iter()
                .collect(),
        };
        let e = resolve_manifest(&mut |h| store2.read(h), &a).expect_err("orphan");
        assert!(format!("{e}").contains("missing"), "got: {e}");

        // Broken depth: the child claims 5 over a depth-1 parent (must be 2).
        let store3 = FakeStore {
            bodies: [
                (root, dense_body(pages.clone())),
                (a, sparse_body(&mk(1, a, 1))),
                (b, sparse_body(&mk(5, a, 2))),
            ]
            .into_iter()
            .collect(),
        };
        let e = resolve_manifest(&mut |h| store3.read(h), &b).expect_err("depth break");
        assert!(format!("{e}").contains("depth"), "got: {e}");

        // Over-deep: MAX legal links resolve; a hand-patched MAX+1 depth
        // body is refused (the codec first, the walk's cap always).
        let mut bodies = std::collections::BTreeMap::new();
        bodies.insert(root, dense_body(pages.clone()));
        let mut parent = root;
        for d in 1..=MANIFEST_MAX_DEPTH {
            let h = object_hash(b"mman", format!("link-{d}").as_bytes());
            bodies.insert(h, sparse_body(&link(d, parent)));
            parent = h;
        }
        let full_chain = FakeStore { bodies };
        let resolved =
            resolve_manifest(&mut |h| full_chain.read(h), &parent).expect("MAX depth is legal");
        assert_eq!(resolved.blocks[0].page_hashes, pages);
        let mut over = sparse_body(&link(MANIFEST_MAX_DEPTH, parent));
        over[24..28].copy_from_slice(&(MANIFEST_MAX_DEPTH + 1).to_le_bytes());
        let mut bodies = full_chain.bodies.clone();
        bodies.insert(object_hash(b"mman", b"over"), over);
        let store4 = FakeStore { bodies };
        let e = resolve_manifest(&mut |h| store4.read(h), &object_hash(b"mman", b"over"))
            .expect_err("over-deep");
        assert!(format!("{e}").contains("depth"), "got: {e}");

        // A QEMU (dense v2) root under a sparse child: fail closed — a
        // sparse chain roots at a firecracker full, nothing else.
        let qemu = encode_manifest(&Manifest {
            version: MANIFEST_VERSION_BITMAP,
            prefix: b"QEVM\x00\x00\x00\x03-fake-prefix-padding".to_vec(),
            section_id: 1,
            instance_id: 2,
            version_id: 3,
            blocks: vec![BlockManifest {
                name: b"pc.ram".to_vec(),
                used_length: 4 * PAGE_SIZE,
                page_hashes: pages.clone(),
            }],
            tail_hash: ZERO_HASH,
            branch: "main".into(),
            fs_root: ZERO_HASH,
        })
        .expect("encode qemu");
        let store5 = FakeStore {
            bodies: [(root, qemu), (a, sparse_body(&mk(1, root, 1)))]
                .into_iter()
                .collect(),
        };
        let e = resolve_manifest(&mut |h| store5.read(h), &a).expect_err("qemu root");
        assert!(format!("{e}").contains("not a firecracker"), "got: {e}");

        // Geometry mismatch: the child's page space differs from its
        // parent's.
        let mut wide = mk(1, root, 0);
        wide.block.used_length = 8 * PAGE_SIZE;
        let store6 = FakeStore {
            bodies: [(root, dense_body(pages.clone())), (a, sparse_body(&wide))]
                .into_iter()
                .collect(),
        };
        let e = resolve_manifest(&mut |h| store6.read(h), &a).expect_err("geometry");
        assert!(format!("{e}").contains("page space"), "got: {e}");
    }

    #[test]
    fn head_reads_the_dense_versions() {
        let pages: Vec<Hash> = (0..4u8)
            .map(|i| object_hash(b"chunk", format!("h{i}").as_bytes()))
            .collect();
        let head = manifest_head_body(&dense_body(pages.clone())).expect("head");
        assert_eq!(head.version, MANIFEST_VERSION_FC);
        assert_eq!(head.depth, 0);
        assert_eq!(head.parent, None);
        assert_eq!(head.page_count, 4);
        assert_eq!(head.block_count, 1);
        assert_eq!(head.tail_hash, object_hash(b"mtail", b"root-tail"));
        assert_eq!(head.fs_root, object_hash(b"blob", b"root-fs"));
        assert!(head.is_fc());

        // A truncated dense body fails somewhere in the walked region —
        // the head probe reads every byte it claims.
        let full = dense_body(pages);
        let e = manifest_head_body(&full[..full.len() - 1]).expect_err("truncated");
        assert!(format!("{e}").contains("short") || format!("{e}").contains("trailing"));
    }

    /// A QEMU dense anchor (v1 flat or v2 bitmap) resolves to ITSELF —
    /// `load_manifest` is the dense consumers' path, not FC-only — while a
    /// sparse chain over the same QEMU body still refuses loudly (only a
    /// walked chain demands the firecracker root).
    #[test]
    fn dense_qemu_anchors_resolve_and_sparse_over_them_refuses() {
        let pages: Vec<Hash> = (0..4u8)
            .map(|i| object_hash(b"chunk", format!("q{i}").as_bytes()))
            .collect();
        let a = object_hash(b"mman", b"a");
        // v2 comes from the encoder; v1 (flat) is read-only on decode, so
        // its body is framed by hand — same layout, every slot's 32B hash.
        let qemu = |version: u32| {
            let mut b = Vec::new();
            b.extend_from_slice(&version.to_le_bytes());
            b.extend_from_slice(&12u32.to_le_bytes());
            let prefix = b"QEVM\x00\x00\x00\x03-fake-prefix-padding";
            b.extend_from_slice(&(prefix.len() as u32).to_le_bytes());
            b.extend_from_slice(prefix);
            b.extend_from_slice(&1u32.to_be_bytes());
            b.extend_from_slice(&2u32.to_be_bytes());
            b.extend_from_slice(&3u32.to_be_bytes());
            b.extend_from_slice(&1u32.to_le_bytes()); // block_count
            b.push(b"pc.ram".len() as u8);
            b.extend_from_slice(b"pc.ram");
            b.extend_from_slice(&(4 * PAGE_SIZE).to_le_bytes()); // used
            b.extend_from_slice(&(pages.len() as u64).to_le_bytes());
            if version == MANIFEST_VERSION {
                for pg in &pages {
                    b.extend_from_slice(&pg.0);
                }
            } else {
                let mut bitmap = vec![0u8; pages.len().div_ceil(8)];
                let mut nonzero: Vec<&Hash> = Vec::new();
                for (i, pg) in pages.iter().enumerate() {
                    if *pg != zero_chunk_hash() {
                        bitmap[i / 8] |= 1 << (i % 8);
                        nonzero.push(pg);
                    }
                }
                b.extend_from_slice(&bitmap);
                for pg in nonzero {
                    b.extend_from_slice(&pg.0);
                }
            }
            b.extend_from_slice(&object_hash(b"mtail", b"qemu-tail").0);
            b.push(4u8);
            b.extend_from_slice(b"main");
            b.extend_from_slice(&object_hash(b"blob", b"qemu-fs").0);
            b
        };
        for version in [MANIFEST_VERSION, MANIFEST_VERSION_BITMAP] {
            let body = qemu(version);
            let h = object_hash(b"mman", format!("qemu-v{version}").as_bytes());
            let store = FakeStore {
                bodies: [(h, body.clone())].into_iter().collect(),
            };
            let m = resolve_manifest(&mut |hh| store.read(hh), &h)
                .unwrap_or_else(|e| panic!("v{version} dense anchor must load: {e}"));
            assert_eq!(m.version, version);
            if version == MANIFEST_VERSION_BITMAP {
                // v1 is write-only-2/3 on encode, so the identity check is
                // v2's; v1 is checked by decode equality on the slot map.
                assert_eq!(
                    encode_manifest(&m).expect("re-encode"),
                    body,
                    "identity round trip"
                );
            }
            assert_eq!(
                m.blocks[0].page_hashes, pages,
                "v{version} slots decode as written"
            );
            // The GC walk keeps the whole record set for a dense anchor.
            let live = manifest_gc_live(&mut |hh| store.read(hh), &h).expect("gc walk");
            assert!(live.contains(&h));
            assert!(live.contains(&object_hash(b"mtail", b"qemu-tail")));
            for pg in &pages {
                assert!(live.contains(pg), "chunk {pg} kept");
            }
        }

        // A sparse layer over a QEMU dense root: refused by BOTH walkers.
        let qemu_root = object_hash(b"mman", b"qemu-root");
        let orphan = sparse_body(&{
            let mut sp = link(1, qemu_root);
            sp.tail_hash = object_hash(b"mtail", b"sparse-tail");
            sp
        });
        let store = FakeStore {
            bodies: [(qemu_root, qemu(MANIFEST_VERSION_BITMAP)), (a, orphan)]
                .into_iter()
                .collect(),
        };
        let e = resolve_manifest(&mut |hh| store.read(hh), &a).expect_err("resolver");
        assert!(format!("{e}").contains("not a firecracker"), "got: {e}");
        let e = manifest_gc_live(&mut |hh| store.read(hh), &a).expect_err("gc");
        assert!(format!("{e}").contains("not a firecracker"), "got: {e}");
        // ... and the plain QEMU anchor through the same store stays fine.
        manifest_gc_live(&mut |hh| store.read(hh), &qemu_root).expect("dense gc");
        resolve_manifest(&mut |hh| store.read(hh), &qemu_root).expect("dense resolve");
    }
}

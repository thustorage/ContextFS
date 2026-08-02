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

use crate::error::{CasError, Result};
use crate::hash::{hex_to_hash_strict, object_hash, Hash, ZERO_HASH};
use crate::pack_store::MemStore;

pub const PAGE_SIZE: u64 = 4096;
pub const CHUNK_TAG: &[u8] = b"chunk";
pub const MTAIL_TAG: &[u8] = b"mtail";
pub const MMAN_TAG: &[u8] = b"mman";

const VM_FILE_MAGIC: u32 = 0x5145_564d; // "QEVM"
const VM_FILE_VERSION: u32 = 3;
const SECTION_START: u8 = 0x01;
const SECTION_PART: u8 = 0x02;
const SECTION_END: u8 = 0x03;
const SECTION_FULL: u8 = 0x04;
const SUBSECTION: u8 = 0x05;
const CONFIGURATION: u8 = 0x07;
const SECTION_FOOTER: u8 = 0x7e;

const RAM_SAVE_FLAG_ZERO: u64 = 0x02;
const RAM_SAVE_FLAG_MEM_SIZE: u64 = 0x04;
const RAM_SAVE_FLAG_PAGE: u64 = 0x08;
const RAM_SAVE_FLAG_EOS: u64 = 0x10;
const RAM_SAVE_FLAG_CONTINUE: u64 = 0x20;
/// Flags live in the low page-offset bits of the be64 record header.
const FLAG_MASK: u64 = PAGE_SIZE - 1;

const MANIFEST_VERSION: u32 = 1;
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
#[derive(Clone)]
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
/// raw-mem-file form (memsnap_fc.rs).
#[derive(Clone)]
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

fn rd_exact<R: Read>(r: &mut R, n: usize, what: &str) -> Result<Vec<u8>> {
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

fn rd_u8<R: Read>(r: &mut R, what: &str) -> Result<u8> {
    Ok(rd_exact(r, 1, what)?[0])
}

fn rd_be32<R: Read>(r: &mut R, what: &str) -> Result<u32> {
    let b = rd_exact(r, 4, what)?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn rd_be64<R: Read>(r: &mut R, what: &str) -> Result<u64> {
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
    if version != MANIFEST_VERSION && version != MANIFEST_VERSION_BITMAP && version != MANIFEST_VERSION_FC {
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
    } else if prefix.len() < 8 || be32_at(&prefix, 0)? != VM_FILE_MAGIC || be32_at(&prefix, 4)? != VM_FILE_VERSION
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
            let bitmap = take(
                &mut pos,
                (page_count as usize).div_ceil(8),
                "slot bitmap",
            )?;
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

fn be32_at(b: &[u8], off: usize) -> Result<u32> {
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

// -- split -------------------------------------------------------------------

/// Parse a stopped-VM `migrate file:` stream, append its pages/tail/manifest
/// to the store (deduplicated), commit, and return the manifest hash.
/// Strict: anything outside the documented 8.2.2 shape (unknown flags,
/// config subsections, compression/multifd capabilities, truncation) is a
/// loud error, never a guess.
pub fn split_stream<R: Read>(r: &mut R, store: &mut MemStore) -> Result<Hash> {
    let zero = zero_chunk_hash();
    store.write_record(CHUNK_TAG, &zero_chunk_body())?;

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
        return Err(corrupt(format!("expected config section 0x07, got 0x{t:02x}")));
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
                    parse_ram_body(r, sid, true, &mut mem_size_seen, &mut blocks, &mut cur_block, store, zero)?;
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
                        parse_ram_body(r, sid, false, &mut mem_size_seen, &mut blocks, &mut cur_block, store, zero)?;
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
                    "unexpected section type 0x{other:02x} (capabilities like \
                     switchover-start/mapped-ram are unsupported)"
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

    // The tail object and the paired FS root (Phase 6's structural claim,
    // lifted out of the tail's AVFSST01 blob into first-class fields).
    let (branch, fs_root) = extract_fs_pair(&tail);
    let mut tbody = (tail.len() as u64).to_le_bytes().to_vec();
    tbody.extend_from_slice(&tail);
    let tail_hash = store.write_record(MTAIL_TAG, &tbody)?;

    let manifest = Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix,
        section_id: section_id.unwrap_or(0),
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
/// EOS, then the section footer. Page content goes straight to the store;
/// the manifest slots are filled in place.
#[allow(clippy::too_many_arguments)]
fn parse_ram_body<R: Read>(
    r: &mut R,
    sid: u32,
    first: bool,
    mem_size_seen: &mut bool,
    blocks: &mut Vec<BlockManifest>,
    cur: &mut Option<usize>,
    store: &mut MemStore,
    zero: Hash,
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
                        page_hashes: vec![zero; (used / PAGE_SIZE) as usize],
                    });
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
                let blk = &mut blocks[bi];
                if off >= blk.used_length {
                    return Err(corrupt(format!(
                        "page offset {off} past ramblock '{}'",
                        String::from_utf8_lossy(&blk.name)
                    )));
                }
                let slot = (off / PAGE_SIZE) as usize;
                if is_page {
                    let page = rd_exact(r, PAGE_SIZE as usize, "page payload")?;
                    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
                    body.extend_from_slice(&page);
                    let h = store.write_record(CHUNK_TAG, &body)?;
                    blk.page_hashes[slot] = h; // duplicates: last writer wins
                } else {
                    let zb = rd_u8(r, "zero record")?;
                    if zb != 0 {
                        return Err(corrupt("ZERO record with nonzero byte"));
                    }
                    blk.page_hashes[slot] = zero;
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

fn join_impl<W: Write>(store: &MemStore, manifest: &Hash, w: &mut W, skip_block: Option<&[u8]>) -> Result<()> {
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
                let chunk = store.read_record(CHUNK_TAG, h)?;
                if chunk.len() != 8 + PAGE_SIZE as usize
                    || u64::from_le_bytes(chunk[..8].try_into().unwrap_or([0u8; 8])) != PAGE_SIZE
                {
                    return Err(corrupt(format!(
                        "chunk {h}: stored length is not one page"
                    )));
                }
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

    let tail = store.read_record(MTAIL_TAG, &m.tail_hash)?;
    let tlen = u64::from_le_bytes(
        tail[..8]
            .try_into()
            .map_err(|_| corrupt("tail record: short length"))?,
    ) as usize;
    if tail.len() != 8 + tlen {
        return Err(corrupt("tail record: length mismatch"));
    }
    w.write_all(&tail[8..]).map_err(CasError::Io)?;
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

/// Export a snapshot's record set as the immutable fetch artifact (spec:
/// `snap-<manifest-hex> = mman ‖ mtail ‖ non-zero chunk records,
/// distinct in first-appearance order, every record in its self-framing
/// wire form`). Exported at fork time, served statically, cached
/// piece-wise by the fabric. Returns bytes written.
pub fn export_artifact<W: Write>(store: &MemStore, manifest: &Hash, w: &mut W) -> Result<u64> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let m = decode_manifest(&mbody)?;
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
    Ok(total)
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

/// The record's total wire length from its first 8 bytes ("AVD1" ‖
/// payload_len u32 LE): 16 (framing) + payload_len.
fn record_len_from_header(hdr: &[u8]) -> Result<u64> {
    if hdr.len() < 8 || hdr[..4] != *b"AVD1" {
        return Err(corrupt("artifact: bad record header"));
    }
    Ok(16 + u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64)
}

/// Fetch the artifact's prefix records (mman + mtail) into the store,
/// each verified against its expected hash before adoption. Returns the
/// decoded manifest, the artifact header length (mman + mtail record
/// bytes — the chunk area's base offset), and the prefix stats. Shared by
/// `fetch_snapshot` (eager whole-snapshot fetch, 9.5) and Phase 9.7's
/// pre-warm (manifest + tail eagerly, chunks lazily). Fast path: both
/// records already local → zero network.
pub fn fetch_prefix<S: RangeSource>(
    manifest: &Hash,
    artifact_path: &str,
    source: &S,
    store: &mut MemStore,
) -> Result<(Manifest, u64, FetchStats)> {
    if store.contains(manifest) {
        let mbody = store.read_record(MMAN_TAG, manifest)?;
        let m = decode_manifest(&mbody)?;
        if store.contains(&m.tail_hash) {
            let tbody = store.read_record(MTAIL_TAG, &m.tail_hash)?;
            let header_len = crate::pack_store::encode_mem_record(MMAN_TAG, &mbody)?.len() as u64
                + crate::pack_store::encode_mem_record(MTAIL_TAG, &tbody)?.len() as u64;
            return Ok((
                m,
                header_len,
                FetchStats {
                    already_present: 2,
                    ..FetchStats::default()
                },
            ));
        }
    }

    let mut stats = FetchStats::default();

    // --- prefix: mman then mtail (two tiny header probes + two reads).
    let hdr = source.get_range(artifact_path, 0, 8)?;
    let mman_len = record_len_from_header(&hdr)?;
    let mrec = source.get_range(artifact_path, 0, mman_len)?;
    stats.bytes_fetched += 8 + mman_len;
    let (tag, mbody) = crate::pack_store::parse_mem_record(&mrec)?;
    adopt_check(&tag, &mbody, manifest, MMAN_TAG)?;
    let m = decode_manifest(&mbody)?;

    let thdr = source.get_range(artifact_path, mman_len, 8)?;
    let mtail_len = record_len_from_header(&thdr)?;
    let trec = source.get_range(artifact_path, mman_len, mtail_len)?;
    stats.bytes_fetched += 8 + mtail_len;
    let (ttag, tbody) = crate::pack_store::parse_mem_record(&trec)?;
    adopt_check(&ttag, &tbody, &m.tail_hash, MTAIL_TAG)?;
    let header_len = mman_len + mtail_len;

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
    Ok((m, header_len, stats))
}

/// Fetch a snapshot's missing records from an immutable export artifact
/// (spec: docs/superpowers/specs/
/// 2026-07-31-agentvfs-phase9-5-cross-host-memory-fetch-design.md).
/// mman/mtail come from the artifact's prefix (`fetch_prefix`); missing
/// chunks are coalesced into contiguous runs (offsets are arithmetic in
/// the artifact layout) and adopted after frame + checksum + re-hash
/// verification. Records the target already holds are skipped.
pub fn fetch_snapshot<S: RangeSource>(
    manifest: &Hash,
    artifact_path: &str,
    source: &S,
    store: &mut MemStore,
) -> Result<FetchStats> {
    let (m, header_len, mut stats) = fetch_prefix(manifest, artifact_path, source, store)?;

    // --- missing chunks: artifact offsets are arithmetic in the layout.
    let order = distinct_chunk_order(&m);
    let mut missing: Vec<(Hash, u64)> = Vec::new(); // (hash, artifact offset)
    for (i, h) in order.iter().enumerate() {
        if store.contains(h) {
            stats.already_present += 1;
            continue;
        }
        missing.push((*h, header_len + (i as u64) * CHUNK_RECORD_LEN));
    }
    missing.sort_by_key(|(_, off)| *off);
    let mut runs: Vec<(u64, u64, Vec<Hash>)> = Vec::new(); // start, total, hashes
    for (h, off) in missing {
        match runs.last_mut() {
            Some((start, total, hs)) if *start + *total == off => {
                *total += CHUNK_RECORD_LEN;
                hs.push(h);
            }
            _ => runs.push((off, CHUNK_RECORD_LEN, vec![h])),
        }
    }
    for (start, total, hashes) in runs {
        let bytes = source.get_range(artifact_path, start, total)?;
        stats.bytes_fetched += total;
        let mut pos = 0usize;
        for h in &hashes {
            let end = pos + CHUNK_RECORD_LEN as usize;
            let slice = bytes.get(pos..end).ok_or_else(|| {
                corrupt("coalesced fetch: short body for declared records")
            })?;
            adopt(slice, h, CHUNK_TAG, store)?;
            stats.records_fetched += 1;
            pos = end;
        }
        if pos != bytes.len() {
            return Err(corrupt("coalesced fetch: trailing bytes past declared records"));
        }
    }
    store.commit()?;
    Ok(stats)
}

/// Verify one fetched record slice and append it to the store.
/// pub(crate): Phase 9.7's FetchingChunks adopts its fetch batches with it.
pub(crate) fn adopt(slice: &[u8], hash: &Hash, want_tag: &[u8], store: &mut MemStore) -> Result<()> {
    let (tag, body) = crate::pack_store::parse_mem_record(slice)?;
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
            cmd.arg("-r").arg(format!("{}-{}", off, off + len - 1));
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

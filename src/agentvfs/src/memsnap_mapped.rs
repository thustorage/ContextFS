//! Phase 11 (Design item 3): QEMU `mapped-ram` migration streams — split and
//! join for the fixed-offset RAM file format. The capability is documented
//! "since 9.0" (thirdparty/qemu qapi/migration.json:524-526,544) and requires
//! a seekable channel (`file:` URIs only, migration/migration.c:192-230), so
//! unlike the legacy stream codec (memsnap.rs) this module works on a `File`:
//! pages and the dirty bitmap are pread/pwritten at absolute offsets. Format
//! facts below are pinned to the vendored QEMU 11.0.91 tree; the conformance
//! oracle is its reader (ram_load_precopy → parse_ramblocks →
//! parse_ramblock_mapped_ram, migration/ram.c:4305,4266,4148).
//!
//! Wire facts relied on (cross-checked against the vendored sources):
//! - savevm framing is unchanged: be32 QEVM magic ‖ be32 version 3 ‖ the
//!   configuration record (0x07 ‖ be32 name_len ‖ machine name ‖
//!   subsections) ‖ sections (migration/savevm.c:1325-1356). mapped-ram
//!   streams always carry the configuration/capabilities subsection listing
//!   "mapped-ram" as a u8-len ASCII name (savevm.c:440-452,488-500) — that
//!   subsection is the format detector; the legacy path rejects subsections
//!   outright, so the two codecs never both accept one stream.
//! - The RAM section body holds no page records at all: PAGE/ZERO/XBZRLE are
//!   invalid flags on the mapped-ram load path (ram.c:4313-4317). The first
//!   section is MEM_SIZE (be64 total|0x004), then per ramblock: u8 idstr_len
//!   ‖ idstr ‖ be64 used_length ‖ MappedRamHeader — 28 bytes, all
//!   big-endian: be32 version (=1) ‖ be64 page_size (=4096) ‖ be64
//!   bitmap_offset ‖ be64 pages_offset (ram.c:2998-3017, written at
//!   ram.c:3136-3141). The block list is counted down from ram_bytes_total
//!   (parse_ramblocks, ram.c:4266-4291); every section body ends with EOS
//!   (be64 0x10) + the 0x7e ‖ be32 section_id footer, exactly as legacy.
//! - Layout per block (mapped_ram_setup_ramblock, ram.c:3019-3059): the
//!   bitmap sits just past the block's header; bitmap_size =
//!   ceil(num_pages/64)*8 (BITS_TO_LONGS × unsigned long); pages_offset =
//!   ROUND_UP(bitmap end, 1 MiB) (MAPPED_RAM_FILE_OFFSET_ALIGNMENT,
//!   ram.c:86); the sequential cursor then reserves the whole region —
//!   the next block's entry sits at pages_offset + used_length.
//! - Page placement: bit i set in the bitmap → page content verbatim at
//!   pages_offset + i*4096 (save_normal_page's pwrite, ram.c:1271-1274);
//!   zero pages are absent — their bit is cleared (save_zero_page,
//!   ram.c:1230-1234). The bitmap is dumped as a raw host-order unsigned
//!   long[] at save-complete (ram_save_file_bmap, ram.c:3212-3236): on the
//!   x86_64 hosts this project pins (same binary both ends) that is
//!   little-endian, i.e. bit i = byte[i/8] >> (i%8) & 1, confirmed by the
//!   reference parser scripts/analyze-migration.py:172-198.
//! - The conditional x-ignore-shared / postcopy page-size fields (be64 GPA
//!   and/or be64 page_size between used_length and the header,
//!   ram.c:3136-3141) shift the header off its slot; our flows never enable
//!   those capabilities, so any header whose bitmap_offset is not exactly
//!   "just past the header" is rejected loudly rather than parsed shifted.
//! - Loader validation mirrored here (mapped_ram_read_header,
//!   ram.c:3061-3094; parse_ramblock_mapped_ram, ram.c:4148-4195): header
//!   version ≤ 1, page_size == 4096, pages_offset page-aligned. The 1 MiB
//!   alignment is deliberately NOT enforced on load (ram.c:4166-4175) —
//!   split trusts the header offsets after these checks; join recomputes
//!   the writer's arithmetic.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memsnap::{
    be32_at, corrupt, finish_split, hash_pool, rd_be16, rd_be32, rd_be64, rd_exact, rd_u8,
    read_page_chunk, read_tail, zero_chunk_body, zero_chunk_hash, BlockManifest, InlineSink,
    PageSink, ParsedStream, CHUNK_TAG, CONFIGURATION, FLAG_MASK, LAZY_LOW_BYTES,
    MANIFEST_VERSION_FC, MMAN_TAG, MIG_CMD_SWITCHOVER_START, PAGE_SIZE, QEMU_VM_COMMAND,
    RAM_SAVE_FLAG_EOS, RAM_SAVE_FLAG_MEM_SIZE, SECTION_END, SECTION_FOOTER, SECTION_FULL,
    SECTION_PART, SECTION_START, SUBSECTION, VM_FILE_MAGIC, VM_FILE_VERSION,
};
use crate::pack_store::MemStore;

/// MappedRamHeader.version written by QEMU ≥ 9.0 (ram.c:2998).
const MAPPED_RAM_HDR_VERSION: u32 = 1;
/// sizeof(struct MappedRamHeader): QEMU_PACKED be32 ‖ be64 ‖ be64 ‖ be64
/// (ram.c:2999-3016).
const MAPPED_RAM_HDR_LEN: usize = 28;
/// The pages region starts at a 1 MiB-aligned file offset so the file can
/// move between hosts with different block sizes
/// (MAPPED_RAM_FILE_OFFSET_ALIGNMENT, ram.c:86).
const MAPPED_RAM_ALIGN: u64 = 1 << 20;
/// Section header for a START/FULL section: u8 type ‖ be32 section_id ‖
/// u8 idstr_len ‖ "ram" ‖ be32 instance_id ‖ be32 version_id
/// (save_section_header, savevm.c:1034-1056).
const RAM_SECTION_HEADER_LEN: usize = 1 + 4 + 1 + 3 + 4 + 4;

fn be64_at(b: &[u8], off: usize) -> Result<u64> {
    if b.len() < off + 8 {
        return Err(corrupt("be64: short buffer"));
    }
    Ok(u64::from_be_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ]))
}

// -- configuration-section probe (format detection) --------------------------

/// What the configuration-section walk learns. `raw` holds every byte
/// consumed — the stream header + configuration record, captured verbatim —
/// so a sniffing caller (the CLI's stdin arm) can re-chain them in front of
/// the unread remainder and lose nothing, and the mapped split can store
/// them as the manifest prefix. `next` is the byte that ended the subsection
/// walk — the first section's type — deliberately NOT part of `raw` (the
/// legacy parser's prefix convention, memsnap.rs parse_stream).
pub struct ConfigProbe {
    pub raw: Vec<u8>,
    pub next: Option<u8>,
    /// The configuration/capabilities subsection listed "mapped-ram".
    pub mapped_ram: bool,
}

/// The configuration record is the one place capabilities are listed
/// (savevm.c:440-452), so detection parses it structurally — never a
/// substring scan, which would false-positive on a machine name containing
/// "mapped-ram". Strict mode (the mapped split's own parse) makes every
/// deviation from the 11.0.91 shape a loud corrupt(); the lenient sniff
/// (CLI dispatch, manifest-prefix detection) stops at the first anomaly or
/// EOF and reports what it learned — a malformed stream then falls to the
/// legacy parser, which owns the canonical error.
fn probe_config<R: Read>(r: &mut R, strict: bool) -> Result<ConfigProbe> {
    /// The walking state: bytes consumed so far plus the detection result.
    struct Walk<'a, R: Read> {
        r: &'a mut R,
        strict: bool,
        raw: Vec<u8>,
        mapped_ram: bool,
    }

    impl<R: Read> Walk<'_, R> {
        /// Read exactly n bytes, appended to `raw`; Ok(None) = EOF in the
        /// lenient walk (the partial read stays in `raw` so a re-chained
        /// stream stays byte-exact). Strict mode: EOF is corruption.
        fn take(&mut self, n: usize, what: &str) -> Result<Option<Vec<u8>>> {
            let start = self.raw.len();
            self.raw.resize(start + n, 0);
            let mut got = 0;
            while got < n {
                match self.r.read(&mut self.raw[start + got..start + n]) {
                    Ok(0) => break,
                    Ok(k) => got += k,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        self.raw.truncate(start);
                        return Err(CasError::Io(e));
                    }
                }
            }
            if got == n {
                return Ok(Some(self.raw[start..].to_vec()));
            }
            self.raw.truncate(start + got);
            if self.strict {
                return Err(corrupt(format!("config: {what}: truncated stream")));
            }
            Ok(None)
        }
    }

    /// Anomaly exit: strict → corrupt, lenient → stop with what we have.
    macro_rules! bad {
        ($w:expr, $($arg:tt)*) => {
            if $w.strict {
                return Err(corrupt(format!("config: {}", format!($($arg)*))));
            } else {
                return Ok(ConfigProbe {
                    raw: $w.raw,
                    next: None,
                    mapped_ram: $w.mapped_ram,
                });
            }
        };
    }

    let mut w = Walk {
        r,
        strict,
        raw: Vec::new(),
        mapped_ram: false,
    };

    // QEVM framing is unchanged by the capability (qemu_savevm_send_header,
    // savevm.c:1325-1330).
    let Some(hdr) = w.take(8, "stream header")? else {
        bad!(w, "truncated stream header");
    };
    if be32_at(&hdr, 0)? != VM_FILE_MAGIC {
        bad!(w, "bad stream magic (not a QEMU vmstate)");
    }
    if be32_at(&hdr, 4)? != VM_FILE_VERSION {
        bad!(w, "stream version != 3");
    }
    let Some(t) = w.take(1, "config section")? else {
        bad!(w, "truncated stream");
    };
    if t[0] != CONFIGURATION {
        bad!(w, "expected config section 0x07, got 0x{:02x}", t[0]);
    }
    // The configuration record is special-cased in QEMU: no section
    // header/footer, just the vmstate fields — be32 name_len ‖ machine name
    // — then the subsections (qemu_savevm_send_configuration,
    // savevm.c:1331-1356; vmstate_configuration, savevm.c:544-561).
    let Some(nb) = w.take(4, "machine name len")? else {
        bad!(w, "truncated stream");
    };
    let nlen = be32_at(&nb, 0)? as usize;
    if nlen == 0 || nlen > 4096 {
        bad!(w, "machine name length {nlen}");
    }
    let Some(_name) = w.take(nlen, "machine name")? else {
        bad!(w, "truncated stream");
    };
    // Subsections: 0x05 ‖ u8 name_len ‖ name ‖ be32 version_id ‖ body
    // (vmstate_subsection_save, vmstate.c:853-885). The body is unprefixed,
    // so only the three subsections the 11.0.91 configuration vmstate
    // defines (savevm.c:557-560) can be skipped: target-page-bits (be32),
    // capabilities (be32 count ‖ u8-len names), uuid (16 bytes). Anything
    // else comes from a newer QEMU — unskippable, hence loud.
    loop {
        let Some(b) = w.take(1, "subsection or next section")? else {
            bad!(w, "truncated stream");
        };
        if b[0] != SUBSECTION {
            // The first section's type byte: not part of the config record.
            w.raw.pop();
            return Ok(ConfigProbe {
                raw: w.raw,
                next: Some(b[0]),
                mapped_ram: w.mapped_ram,
            });
        }
        let Some(lb) = w.take(1, "subsection name len")? else {
            bad!(w, "truncated stream");
        };
        let Some(name) = w.take(lb[0] as usize, "subsection name")? else {
            bad!(w, "truncated stream");
        };
        if w.take(4, "subsection version")?.is_none() {
            bad!(w, "truncated stream");
        }
        match name.as_slice() {
            b"configuration/target-page-bits" => {
                if w.take(4, "target-page-bits")?.is_none() {
                    bad!(w, "truncated stream");
                }
            }
            b"configuration/uuid" => {
                if w.take(16, "uuid")?.is_none() {
                    bad!(w, "truncated stream");
                }
            }
            b"configuration/capabilities" => {
                let Some(cb) = w.take(4, "capabilities count")? else {
                    bad!(w, "truncated stream");
                };
                let count = be32_at(&cb, 0)? as usize;
                // MIGRATION_CAPABILITY__MAX is 40 in 11.0.91; a wild count
                // is corruption, not a newer QEMU.
                if count > 256 {
                    bad!(w, "capabilities count {count}");
                }
                for _ in 0..count {
                    let Some(cl) = w.take(1, "capability name len")? else {
                        bad!(w, "truncated stream");
                    };
                    let Some(cap) = w.take(cl[0] as usize, "capability name")? else {
                        bad!(w, "truncated stream");
                    };
                    if cap == b"mapped-ram" {
                        w.mapped_ram = true;
                    }
                }
            }
            _ => bad!(
                w,
                "unsupported config subsection '{}' (a newer QEMU's migration \
                 option is off the supported path)",
                String::from_utf8_lossy(&name)
            ),
        }
    }
}

/// Sniff a stream's configuration record for the mapped-ram capability
/// without consuming more than the record (plus the one byte that ends the
/// subsection walk, returned in `next`). Lenient: any anomaly stops the
/// walk with `mapped_ram` as parsed so far — the caller re-chains `raw` and
/// lets the strict parser own the error.
pub fn sniff_config<R: Read>(r: &mut R) -> Result<ConfigProbe> {
    probe_config(r, false)
}

/// Format detection on a captured manifest prefix (join's output-format
/// default): true iff the prefix's configuration record lists the
/// mapped-ram capability. Structural, so a machine *name* containing the
/// substring "mapped-ram" stays negative; any parse anomaly → false (the
/// legacy join then owns the malformed-prefix error, as today).
pub fn prefix_has_mapped_ram(prefix: &[u8]) -> bool {
    probe_config(&mut &prefix[..], false)
        .map(|p| p.mapped_ram)
        .unwrap_or(false)
}

// -- split -------------------------------------------------------------------

/// One ramblock's fixed-offset placement, taken from its MappedRamHeader on
/// split and recomputed with the writer's arithmetic on join.
struct MappedBlock {
    bitmap_offset: u64,
    pages_offset: u64,
    bitmap_size: u64,
}

/// Split a stopped-VM mapped-ram migration FILE: same store record set and
/// manifest as the legacy `split_stream_with` (memsnap.rs) — the format
/// differs only in how pages are located. `hash_threads` selects the
/// hashing path exactly as there: 1 = inline, ≥ 2 = the Phase 11 pool
/// (`--hash-threads`). Requires the seekable file the capability itself
/// requires (mapped-ram only exists on file: URIs); the stream must list
/// the capability, mirroring the loader's enforcement (ram.c:4219-4223).
pub fn split_mapped(file: &File, store: &mut MemStore, hash_threads: usize) -> Result<Hash> {
    let zero = zero_chunk_hash();
    store.write_record(CHUNK_TAG, &zero_chunk_body())?;
    if hash_threads <= 1 {
        let mut sink = InlineSink { store, zero };
        let parsed = parse_mapped(file, &mut sink)?;
        return finish_split(store, parsed);
    }
    let (mut parsed, page_hashes) = hash_pool(hash_threads, store, |sink| parse_mapped(file, sink))?;
    // The writer thread filled the slot vectors (sized by Declare messages
    // at each block's header); the parse thread owns the rest.
    if page_hashes.len() != parsed.blocks.len() {
        return Err(corrupt("hash pool: block count changed mid-parse"));
    }
    for (blk, hashes) in parsed.blocks.iter_mut().zip(page_hashes) {
        blk.page_hashes = hashes;
    }
    finish_split(store, parsed)
}

/// The mapped-ram parse: same section skeleton as memsnap.rs's parse_stream
/// (prefix verbatim, ram sections, verbatim device tail), with the ram
/// section bodies parsed per the fixed-offset format.
fn parse_mapped(file: &File, sink: &mut dyn PageSink) -> Result<ParsedStream> {
    let mut r = file;
    let cfg = probe_config(&mut r, true)?;
    if !cfg.mapped_ram {
        return Err(corrupt(
            "split_mapped: the configuration record does not list mapped-ram \
             (a legacy-format stream; the mapped loader requires the capability)",
        ));
    }
    let next_type = cfg
        .next
        .ok_or_else(|| corrupt("stream ends after the configuration record"))?;
    let prefix = cfg.raw;
    let file_len = file.metadata().map_err(CasError::Io)?.len();

    let mut section_id = None;
    let mut instance_id = 0u32;
    let mut version_id = 0u32;
    let mut blocks: Vec<BlockManifest> = Vec::new();
    let mut mem_size_seen = false;
    let mut ram_done = false;
    let tail: Vec<u8>;
    // The byte after the config record is the first section's type (already
    // read by the probe; it belongs to the sections, not to the prefix).
    let mut next = Some(next_type);
    loop {
        let t = match next.take() {
            Some(t) => t,
            None => rd_u8(&mut r, "section header")?,
        };
        match t {
            SECTION_START | SECTION_FULL => {
                let sid = rd_be32(&mut r, "section id")?;
                let ilen = rd_u8(&mut r, "section idstr len")?;
                let idstr = rd_exact(&mut r, ilen as usize, "section idstr")?;
                let inst = rd_be32(&mut r, "section instance")?;
                let ver = rd_be32(&mut r, "section version")?;
                if idstr == b"ram" && section_id.is_none() && !ram_done {
                    section_id = Some(sid);
                    instance_id = inst;
                    version_id = ver;
                    parse_ram_mapped(r, file_len, sid, true, &mut mem_size_seen, &mut blocks, sink)?;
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
                let sid = rd_be32(&mut r, "section id")?;
                match section_id {
                    Some(ram_sid) if sid == ram_sid && !ram_done => {
                        parse_ram_mapped(r, file_len, sid, false, &mut mem_size_seen, &mut blocks, sink)?;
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
                // default precopy (send-switchover-start defaults on): a
                // destination directive, not state — skip it; the join's
                // regenerated stream is loadable without it. Any other
                // command is off the supported path, loud.
                let cmd = rd_be16(&mut r, "migration command id")?;
                let len = rd_be16(&mut r, "migration command len")?;
                let _data = rd_exact(&mut r, len as usize, "migration command data")?;
                if cmd != MIG_CMD_SWITCHOVER_START {
                    return Err(corrupt(format!(
                        "unsupported migration command {cmd} (len {len})"
                    )));
                }
            }
            0x00 => {
                // EOF where a section header was expected: legal only with
                // no device sections at all.
                let mut tailb = vec![0x00u8];
                r.read_to_end(&mut tailb).map_err(CasError::Io)?;
                tail = tailb;
                break;
            }
            other => {
                return Err(corrupt(format!(
                    "unexpected section type 0x{other:02x}"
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

/// One mapped-ram ram section body. The first (START/FULL) section holds
/// MEM_SIZE with a MappedRamHeader per ramblock; every section ends with
/// EOS + the 0x7e footer. Page records are invalid flags under the
/// capability (ram.c:4313-4317), so MEM_SIZE and EOS are the only legal
/// records — anything else dies loud.
fn parse_ram_mapped(
    file: &File,
    file_len: u64,
    sid: u32,
    first: bool,
    mem_size_seen: &mut bool,
    blocks: &mut Vec<BlockManifest>,
    sink: &mut dyn PageSink,
) -> Result<()> {
    let mut r = file;
    loop {
        let v = rd_be64(&mut r, "ram record")?;
        let flags = v & FLAG_MASK;
        let off = v & !FLAG_MASK;
        match flags {
            f if f == RAM_SAVE_FLAG_MEM_SIZE => {
                if !first || *mem_size_seen {
                    return Err(corrupt("misplaced MEM_SIZE record"));
                }
                *mem_size_seen = true;
                // The block list is counted down from ram_bytes_total —
                // there is no terminator entry (parse_ramblocks,
                // ram.c:4266-4291).
                let mut remaining = off; // the record's address field = total bytes
                while remaining > 0 {
                    let nlen = rd_u8(&mut r, "ramblock name len")?;
                    if nlen == 0 {
                        return Err(corrupt("zero-length ramblock name in MEM_SIZE"));
                    }
                    let name = rd_exact(&mut r, nlen as usize, "ramblock name")?;
                    let used = rd_be64(&mut r, "ramblock length")?;
                    if used == 0 || used % PAGE_SIZE != 0 || used > remaining {
                        return Err(corrupt(format!("ramblock geometry {used}")));
                    }
                    let hdr_at = r.stream_position().map_err(CasError::Io)?;
                    let hdr = rd_exact(&mut r, MAPPED_RAM_HDR_LEN, "MappedRamHeader")?;
                    let layout = check_mapped_header(&hdr, hdr_at, used, file_len, &name)?;
                    blocks.push(BlockManifest {
                        name,
                        used_length: used,
                        page_hashes: Vec::new(), // the sink sizes and fills it
                    });
                    let bi = blocks.len() - 1;
                    sink.declare(blocks.last_mut().expect("just pushed"))?;
                    feed_mapped_block(file, &layout, blocks, bi, sink)?;
                    remaining -= used;
                    // The writer reserved this block's whole region: the
                    // next entry sits past it (ram.c:3055-3058).
                    r.seek(SeekFrom::Start(layout.pages_offset + used))
                        .map_err(CasError::Io)?;
                }
            }
            f if f == RAM_SAVE_FLAG_EOS => {
                let ft = rd_u8(&mut r, "section footer")?;
                if ft != SECTION_FOOTER {
                    return Err(corrupt(format!("bad section footer 0x{ft:02x}")));
                }
                let fsid = rd_be32(&mut r, "section footer id")?;
                if fsid != sid {
                    return Err(corrupt("section footer id mismatch"));
                }
                return Ok(());
            }
            other => {
                return Err(corrupt(format!(
                    "ram record flags 0x{other:x} in a mapped-ram section (page \
                     records are invalid under mapped-ram, ram.c:4313-4317; \
                     multifd/xbzrle are off the supported path)"
                )))
            }
        }
    }
}

/// Validate one MappedRamHeader against the loader's checks
/// (mapped_ram_read_header, ram.c:3061-3094; the pages_offset page
/// alignment of ram.c:4166-4179) plus the writer's layout invariants
/// (ram.c:3019-3059). `hdr_at` is the header's absolute file offset: the
/// writer places the bitmap immediately after the header, so any other
/// bitmap_offset means the x-ignore-shared/postcopy conditional fields
/// preceded it (ram.c:3136-3141) — a shape our flows never produce; reject
/// loudly rather than parse a shifted header. The 1 MiB pages_offset
/// alignment is deliberately not required (the loader doesn't, so future
/// alignment changes stay loadable).
fn check_mapped_header(
    hdr: &[u8],
    hdr_at: u64,
    used: u64,
    file_len: u64,
    name: &[u8],
) -> Result<MappedBlock> {
    let block = || String::from_utf8_lossy(name);
    let version = be32_at(hdr, 0)?;
    if version > MAPPED_RAM_HDR_VERSION {
        return Err(corrupt(format!(
            "ramblock '{}': MappedRamHeader version {version} > {MAPPED_RAM_HDR_VERSION}",
            block()
        )));
    }
    let page_size = be64_at(hdr, 4)?;
    if page_size != PAGE_SIZE {
        return Err(corrupt(format!(
            "ramblock '{}': MappedRamHeader page_size {page_size} (want {PAGE_SIZE})",
            block()
        )));
    }
    let bitmap_offset = be64_at(hdr, 12)?;
    let pages_offset = be64_at(hdr, 20)?;
    if bitmap_offset != hdr_at + MAPPED_RAM_HDR_LEN as u64 {
        return Err(corrupt(format!(
            "ramblock '{}': bitmap_offset {bitmap_offset:#x} is not just past the \
             header ({:#x}) — x-ignore-shared/postcopy conditional fields are unsupported",
            block(),
            hdr_at + MAPPED_RAM_HDR_LEN as u64
        )));
    }
    if pages_offset % PAGE_SIZE != 0 {
        return Err(corrupt(format!(
            "ramblock '{}': pages_offset {pages_offset:#x} is not page-aligned",
            block()
        )));
    }
    let num_pages = used / PAGE_SIZE;
    let bitmap_size = num_pages.div_ceil(64) * 8;
    if bitmap_offset + bitmap_size > pages_offset {
        return Err(corrupt(format!(
            "ramblock '{}': bitmap region overlaps the pages region",
            block()
        )));
    }
    let end = pages_offset.checked_add(used).ok_or_else(|| {
        corrupt(format!("ramblock '{}': reserved region overflows", block()))
    })?;
    if end > file_len {
        return Err(corrupt(format!(
            "ramblock '{}': reserved region ends past EOF ({end} > {file_len}): \
             truncated stream",
            block()
        )));
    }
    Ok(MappedBlock {
        bitmap_offset,
        pages_offset,
        bitmap_size,
    })
}

/// pread with the stream parser's error discipline (truncation is
/// corruption, not an IO error). The up-front file_len check makes this
/// unreachable for a stable file; it guards the truncate-during-split race.
fn pread_exact(file: &File, buf: &mut [u8], off: u64, what: &str) -> Result<()> {
    file.read_exact_at(buf, off).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            corrupt(format!("{what}: truncated stream"))
        } else {
            CasError::Io(e)
        }
    })
}

/// Feed one ramblock's slots to the sink, slot ascending — the fixed-offset
/// format's parse order. Bit i of the host-order, LSB-first bitmap selects a
/// verbatim page pread at pages_offset + i*4096 (ram.c:1271-1274); a clear
/// bit is a zero page, never transferred (ram.c:1230-1234). Every slot
/// produces exactly one sink call: declare sized the slot vector, and the
/// hash pool's seq invariant wants elided pages routed through sink.zero,
/// never skipped.
fn feed_mapped_block(
    file: &File,
    layout: &MappedBlock,
    blocks: &mut [BlockManifest],
    bi: usize,
    sink: &mut dyn PageSink,
) -> Result<()> {
    let mut bitmap = vec![0u8; layout.bitmap_size as usize];
    pread_exact(file, &mut bitmap, layout.bitmap_offset, "dirty bitmap")?;
    let num_pages = (blocks[bi].used_length / PAGE_SIZE) as usize;
    let mut page = vec![0u8; PAGE_SIZE as usize];
    for slot in 0..num_pages {
        if bitmap[slot / 8] >> (slot % 8) & 1 == 1 {
            pread_exact(
                file,
                &mut page,
                layout.pages_offset + slot as u64 * PAGE_SIZE,
                "mapped page",
            )?;
            let mut body = PAGE_SIZE.to_le_bytes().to_vec();
            body.extend_from_slice(&page);
            sink.page(blocks, bi, slot, body)?;
        } else {
            sink.zero(blocks, bi, slot)?;
        }
    }
    Ok(())
}

// -- join --------------------------------------------------------------------

/// Regenerate a mapped-ram migration stream from a manifest — the fixed-
/// offset counterpart of memsnap.rs's join_stream: prefix verbatim, a ram
/// START section whose MEM_SIZE block entries carry freshly computed
/// MappedRamHeaders, an EOS-only ram END section (ram_save_complete's
/// stream shape — its bitmap pwrite, ram.c:3424-3436, touches fixed
/// offsets, not the cursor), then the verbatim tail. Bitmaps (LSB-first)
/// and non-zero chunk payloads are pwritten at their fixed offsets; the
/// unwritten regions stay sparse holes.
pub fn join_mapped(store: &MemStore, manifest: &Hash, out: &File) -> Result<()> {
    join_mapped_impl(store, manifest, out, None)
}

/// Phase 9b's page-light form of `join_mapped`: the lazy ramblock's slots
/// at or above LAZY_LOW_BYTES get clear bitmap bits and no payload writes
/// (they arrive on demand through the uffd serve); every other slot rides
/// the file exactly as in the full join. Geometry and layout are unchanged
/// — same used_length, same offsets — so the destination's view differs
/// only in which pages the stream carries.
pub fn join_mapped_light(
    store: &MemStore,
    manifest: &Hash,
    lazy_block: &[u8],
    out: &File,
) -> Result<()> {
    join_mapped_impl(store, manifest, out, Some(lazy_block))
}

fn join_mapped_impl(
    store: &MemStore,
    manifest: &Hash,
    out: &File,
    skip_block: Option<&[u8]>,
) -> Result<()> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let m = crate::memsnap::decode_manifest(&mbody)?;
    if m.version == MANIFEST_VERSION_FC {
        return Err(corrupt(
            "firecracker manifest; use memsnap join --firecracker",
        ));
    }
    if let Some(lazy) = skip_block {
        if !m.blocks.iter().any(|b| b.name == lazy) {
            return Err(corrupt(format!(
                "lazy ramblock '{}' not in the manifest",
                String::from_utf8_lossy(lazy)
            )));
        }
    }
    let zero = zero_chunk_hash();

    // Layout pass — the writer's arithmetic (mapped_ram_setup_ramblock,
    // ram.c:3019-3059): the bitmap goes just past the block's 28-byte
    // header, the pages region starts at the next 1 MiB boundary, and the
    // sequential cursor reserves the whole region, so the NEXT block's
    // entry sits at pages_offset + used_length — block entries are NOT
    // contiguous and each is pwritten at its absolute offset.
    let mut cursor = (m.prefix.len() + RAM_SECTION_HEADER_LEN + 8) as u64;
    let mut layouts: Vec<MappedBlock> = Vec::with_capacity(m.blocks.len());
    let mut entries: Vec<Vec<u8>> = Vec::with_capacity(m.blocks.len());
    let mut entry_offsets: Vec<u64> = Vec::with_capacity(m.blocks.len());
    for blk in &m.blocks {
        let num_pages = blk.used_length / PAGE_SIZE;
        let bitmap_size = num_pages.div_ceil(64) * 8;
        let entry_len = 1 + blk.name.len() as u64 + 8 + MAPPED_RAM_HDR_LEN as u64;
        let bitmap_offset = cursor + entry_len;
        let pages_offset = (bitmap_offset + bitmap_size).next_multiple_of(MAPPED_RAM_ALIGN);
        let mut entry = Vec::with_capacity(entry_len as usize);
        entry.push(blk.name.len() as u8);
        entry.extend_from_slice(&blk.name);
        entry.extend_from_slice(&blk.used_length.to_be_bytes());
        entry.extend_from_slice(&MAPPED_RAM_HDR_VERSION.to_be_bytes());
        entry.extend_from_slice(&PAGE_SIZE.to_be_bytes());
        entry.extend_from_slice(&bitmap_offset.to_be_bytes());
        entry.extend_from_slice(&pages_offset.to_be_bytes());
        entry_offsets.push(cursor);
        entries.push(entry);
        layouts.push(MappedBlock {
            bitmap_offset,
            pages_offset,
            bitmap_size,
        });
        cursor = pages_offset + blk.used_length;
    }

    // Head: prefix verbatim, then the ram START section header — the same
    // section header shape legacy join emits — and the MEM_SIZE record.
    // The block entries follow at their computed offsets.
    let total: u64 = m.blocks.iter().map(|b| b.used_length).sum();
    let mut head = m.prefix.clone();
    head.push(SECTION_START);
    head.extend_from_slice(&m.section_id.to_be_bytes());
    head.push(3u8);
    head.extend_from_slice(b"ram");
    head.extend_from_slice(&m.instance_id.to_be_bytes());
    head.extend_from_slice(&m.version_id.to_be_bytes());
    head.extend_from_slice(&(total | RAM_SAVE_FLAG_MEM_SIZE).to_be_bytes());
    out.write_all_at(&head, 0).map_err(CasError::Io)?;
    for (entry, off) in entries.iter().zip(&entry_offsets) {
        out.write_all_at(entry, *off).map_err(CasError::Io)?;
    }

    // Bitmaps and payloads at their fixed offsets. The bitmap is written
    // even when fully clear: the loader reads it unconditionally
    // (ram.c:4181-4191). Excluded (light-mode) slots keep clear bits and
    // get no payload write — and, exactly as in legacy light join, their
    // chunks are never read, so a page-less store can emit the light file.
    for (blk, lay) in m.blocks.iter().zip(&layouts) {
        let mut bitmap = vec![0u8; lay.bitmap_size as usize];
        for (i, h) in blk.page_hashes.iter().enumerate() {
            let off = (i as u64) * PAGE_SIZE;
            if *h == zero || (skip_block == Some(blk.name.as_slice()) && off >= LAZY_LOW_BYTES) {
                continue;
            }
            let chunk = read_page_chunk(store, h)?;
            bitmap[i / 8] |= 1 << (i % 8);
            out.write_all_at(&chunk[8..], lay.pages_offset + off)
                .map_err(CasError::Io)?;
        }
        out.write_all_at(&bitmap, lay.bitmap_offset)
            .map_err(CasError::Io)?;
    }

    // The trailer at the reserved cursor: EOS + footer close the START
    // section; the END section's body is a bare EOS; then the verbatim tail
    // (device sections + EOF). Writing it extends the file past every
    // reserved region, so the size is exact — set_len only pins it (the
    // unwritten bitmap/page gaps stay sparse holes).
    let tail = read_tail(store, &m.tail_hash)?;
    let mut trailer = Vec::new();
    trailer.extend_from_slice(&RAM_SAVE_FLAG_EOS.to_be_bytes());
    trailer.push(SECTION_FOOTER);
    trailer.extend_from_slice(&m.section_id.to_be_bytes());
    trailer.push(SECTION_END);
    trailer.extend_from_slice(&m.section_id.to_be_bytes());
    trailer.extend_from_slice(&RAM_SAVE_FLAG_EOS.to_be_bytes());
    trailer.push(SECTION_FOOTER);
    trailer.extend_from_slice(&m.section_id.to_be_bytes());
    trailer.extend_from_slice(&tail);
    out.write_all_at(&trailer, cursor).map_err(CasError::Io)?;
    out.set_len(cursor + trailer.len() as u64)
        .map_err(CasError::Io)?;
    Ok(())
}

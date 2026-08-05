//! Phase 11 (Design item 3): synthetic conformance for the mapped-ram codec
//! (src/agentvfs/src/memsnap_mapped.rs). The host QEMU is 8.2.2 and lacks
//! the capability ("since 9.0", thirdparty/qemu qapi/migration.json:524-526),
//! so there are NO live-QEMU tests here: golden streams are built per the
//! vendored 11.0.91 writer (migration/ram.c:3019-3059,3112-3151,3212-3236)
//! and round-tripped through split/join, with an independent test-side
//! parser (no library calls) as the content oracle.

use std::collections::BTreeMap;
use std::io::Write;

use agentvfs::hash::{hash_to_hex, object_hash, Hash};
use agentvfs::memsnap::{
    decode_manifest, join_stream, split_stream, split_stream_with, zero_chunk_hash, CHUNK_TAG,
    MANIFEST_VERSION_BITMAP, MMAN_TAG, MTAIL_TAG, PAGE_SIZE,
};
use agentvfs::memsnap_mapped::{
    join_mapped, join_mapped_light, prefix_has_mapped_ram, split_mapped,
};
use agentvfs::pack_store::MemStore;

// -- golden mapped-ram stream builder (writer arithmetic, ram.c:3019-3059) ---

const SID_RAM: u32 = 3; // registration-order id, mirroring the 8.2.2 gate streams
const SID_DEV: u32 = 7;
const MAPPED_ALIGN: u64 = 1 << 20; // MAPPED_RAM_FILE_OFFSET_ALIGNMENT (ram.c:86)

/// One ramblock in a golden stream: `pages` holds the set-bit slots as
/// (slot, fill byte); every other slot is a clear bit (a zero page —
/// mapped-ram never transfers those, ram.c:1230-1234).
struct BlockSpec {
    name: &'static [u8],
    used: u64,
    pages: Vec<(u64, u8)>,
}

struct Golden {
    bytes: Vec<u8>,
    /// Per block: (header offset, bitmap offset, pages offset, bitmap size).
    layout: Vec<(u64, u64, u64, u64)>,
    prefix_len: usize,
}

/// The configuration record: 0x07 ‖ be32 name_len ‖ machine name ‖
/// subsections (savevm.c:1331-1356). `caps` becomes the
/// configuration/capabilities subsection (be32 count ‖ u8-len names,
/// savevm.c:440-452,488-500); `extras` are further (name, body) subsections
/// (uuid, target-page-bits) emitted after it.
fn config_record(machine: &str, caps: &[&str], extras: &[(&'static [u8], Vec<u8>)]) -> Vec<u8> {
    let mut v = vec![0x07u8];
    v.extend_from_slice(&(machine.len() as u32).to_be_bytes());
    v.extend_from_slice(machine.as_bytes());
    let mut subsection = |name: &[u8], body: &[u8]| {
        v.push(0x05);
        v.push(name.len() as u8);
        v.extend_from_slice(name);
        v.extend_from_slice(&1u32.to_be_bytes()); // subsection version_id
        v.extend_from_slice(body);
    };
    if !caps.is_empty() {
        let mut body = (caps.len() as u32).to_be_bytes().to_vec();
        for c in caps {
            body.push(c.len() as u8);
            body.extend_from_slice(c.as_bytes());
        }
        subsection(b"configuration/capabilities", &body);
    }
    for (name, body) in extras {
        subsection(name, body);
    }
    v
}

fn stream_header(machine: &str, caps: &[&str], extras: &[(&'static [u8], Vec<u8>)]) -> Vec<u8> {
    let mut v = 0x5145_564du32.to_be_bytes().to_vec();
    v.extend_from_slice(&3u32.to_be_bytes());
    v.extend_from_slice(&config_record(machine, caps, extras));
    v
}

/// A spec-conformant mapped-ram file: ram START (MEM_SIZE + per-block
/// MappedRamHeaders, regions reserved at the writer's offsets, bitmap and
/// set-bit pages pwritten into them), one EOS-only PART section (an
/// iterate round's shape), the EOS-only END section, then the tail.
fn build_mapped_stream(
    machine: &str,
    caps: &[&str],
    extras: &[(&'static [u8], Vec<u8>)],
    blocks: &[BlockSpec],
    tail: &[u8],
) -> Golden {
    let mut v = stream_header(machine, caps, extras);
    let prefix_len = v.len();
    v.push(0x01); // SECTION_START
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v.push(3);
    v.extend_from_slice(b"ram");
    v.extend_from_slice(&0u32.to_be_bytes()); // instance_id
    v.extend_from_slice(&4u32.to_be_bytes()); // version_id
    let total: u64 = blocks.iter().map(|b| b.used).sum();
    v.extend_from_slice(&(total | 0x04).to_be_bytes()); // MEM_SIZE
    let mut layout = Vec::new();
    for b in blocks {
        v.push(b.name.len() as u8);
        v.extend_from_slice(b.name);
        v.extend_from_slice(&b.used.to_be_bytes());
        let hdr_at = v.len() as u64;
        let bitmap_offset = hdr_at + 28; // just past the header (ram.c:3041)
        let num_pages = b.used / PAGE_SIZE;
        let bitmap_size = num_pages.div_ceil(64) * 8;
        let pages_offset = (bitmap_offset + bitmap_size).next_multiple_of(MAPPED_ALIGN);
        v.extend_from_slice(&1u32.to_be_bytes()); // MappedRamHeader version
        v.extend_from_slice(&PAGE_SIZE.to_be_bytes());
        v.extend_from_slice(&bitmap_offset.to_be_bytes());
        v.extend_from_slice(&pages_offset.to_be_bytes());
        // Reserve the whole region; the cursor continues past it
        // (ram.c:3055-3058).
        v.resize((pages_offset + b.used) as usize, 0);
        let mut bitmap = vec![0u8; bitmap_size as usize];
        for &(slot, fill) in &b.pages {
            assert!(slot < num_pages && fill != 0, "bad block spec");
            bitmap[slot as usize / 8] |= 1 << (slot as usize % 8);
            let at = pages_offset as usize + slot as usize * PAGE_SIZE as usize;
            v[at..at + PAGE_SIZE as usize].copy_from_slice(&[fill; PAGE_SIZE as usize]);
        }
        v[bitmap_offset as usize..(bitmap_offset + bitmap_size) as usize]
            .copy_from_slice(&bitmap);
        layout.push((hdr_at, bitmap_offset, pages_offset, bitmap_size));
    }
    // EOS at the cursor + footer close the START section.
    v.extend_from_slice(&0x10u64.to_be_bytes());
    v.push(0x7e);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    // An EOS-only PART section (mapped-ram iterate rounds carry no records).
    v.push(0x02);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v.extend_from_slice(&0x10u64.to_be_bytes());
    v.push(0x7e);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    // END: a bare EOS body (ram_save_complete's bitmap pwrite moved no
    // cursor, ram.c:3424-3443).
    v.push(0x03);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v.extend_from_slice(&0x10u64.to_be_bytes());
    v.push(0x7e);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v.extend_from_slice(tail);
    Golden {
        bytes: v,
        layout,
        prefix_len,
    }
}

/// The same device tail the legacy tests use: a vhost-user-fs FULL section
/// carrying the AVFSST01 blob (branch/root pairing) + 0x00 EOF.
fn device_tail(branch: &str, root: &Hash) -> Vec<u8> {
    let json = format!(
        r#"{{"version":1,"branch":"{branch}","root":"{}","mount_time":1,"table":{{}},"handles":{{}}}}"#,
        hash_to_hex(root)
    );
    let mut body = Vec::new();
    body.extend_from_slice(b"opaque device state with a 0x7e byte \x7e inside");
    body.extend_from_slice(b"AVFSST01");
    body.extend_from_slice(json.as_bytes());
    let mut v = vec![0x04u8];
    v.extend_from_slice(&SID_DEV.to_be_bytes());
    v.push(14);
    v.extend_from_slice(b"vhost-user-fs0");
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&body);
    v.push(0x7e);
    v.extend_from_slice(&SID_DEV.to_be_bytes());
    v.push(0x00); // EOF
    v
}

fn fs_root() -> Hash {
    object_hash(b"blob", b"phase11-mapped-test-root")
}

/// The conformance sample: three blocks — a small one with interleaved
/// clear bits, a >1 MiB one whose pages region crosses a 1 MiB alignment
/// boundary (slots 255/256 straddle it), and a two-page tail block.
fn sample_blocks() -> Vec<BlockSpec> {
    let mut big_pages: Vec<(u64, u8)> = (0..384u64)
        .step_by(37)
        .map(|s| (s, (s % 250 + 1) as u8))
        .collect();
    for s in [255u64, 256, 383] {
        big_pages.push((s, (s % 250 + 1) as u8));
    }
    big_pages.sort_unstable();
    big_pages.dedup();
    vec![
        BlockSpec {
            name: b"pc.ram",
            used: 8 * PAGE_SIZE,
            pages: vec![(0, 0xA1), (2, 0xB2), (5, 0xC5)],
        },
        BlockSpec {
            name: b"pc.big",
            used: 384 * PAGE_SIZE, // 1.5 MiB
            pages: big_pages,
        },
        BlockSpec {
            name: b"pc.rom",
            used: 2 * PAGE_SIZE,
            pages: vec![(1, 0xD1)],
        },
    ]
}

fn sample_stream() -> (Golden, Hash) {
    let root = fs_root();
    let g = build_mapped_stream(
        "pc-i440fx-mapped",
        &["mapped-ram"],
        &[],
        &sample_blocks(),
        &device_tail("main", &root),
    );
    (g, root)
}

fn target_store() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("version"), b"2\n").expect("version");
    dir
}

/// Split `bytes` (written to a temp file) with the mapped codec.
fn split_mapped_file(dir: &std::path::Path, bytes: &[u8], threads: usize) -> Hash {
    let work = tempfile::tempdir().expect("stream tempdir");
    let path = work.path().join("vmstate");
    std::fs::write(&path, bytes).expect("write stream");
    let f = std::fs::File::open(&path).expect("open stream");
    let mut mem = MemStore::open(dir).expect("MemStore::open");
    split_mapped(&f, &mut mem, threads).expect("split_mapped")
}

// -- independent test-side parsers (the content oracle; no library calls) ---

/// Skip the QEVM header + configuration record via a structural subsection
/// walk; returns the first section's offset.
fn skip_prefix(bytes: &[u8]) -> usize {
    assert_eq!(bytes[..4], 0x5145_564du32.to_be_bytes());
    assert_eq!(bytes[4..8], 3u32.to_be_bytes());
    let mut pos = 8;
    assert_eq!(bytes[pos], 0x07, "config record");
    pos += 1;
    let nlen = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4 + nlen;
    while bytes[pos] == 0x05 {
        let slen = bytes[pos + 1] as usize;
        let name = &bytes[pos + 2..pos + 2 + slen];
        pos += 2 + slen + 4; // name + be32 version_id
        match name {
            b"configuration/target-page-bits" => pos += 4,
            b"configuration/uuid" => pos += 16,
            b"configuration/capabilities" => {
                let count =
                    u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                for _ in 0..count {
                    pos += 1 + bytes[pos] as usize;
                }
            }
            other => panic!("unknown subsection {}", String::from_utf8_lossy(other)),
        }
    }
    pos
}

struct ParsedBlock {
    name: Vec<u8>,
    used: u64,
    bitmap: Vec<u8>,
    pages_offset: u64,
    /// Set-bit slot -> page content.
    pages: BTreeMap<u64, Vec<u8>>,
}

struct ParsedMapped {
    prefix: Vec<u8>,
    blocks: Vec<ParsedBlock>,
    tail: Vec<u8>,
}

/// Re-read a mapped-ram file straight from the format facts: MEM_SIZE block
/// entries with 28-byte headers, LSB-first bitmap at bitmap_offset, page
/// content at pages_offset + slot*4096, EOS at each reserved region's end.
fn parse_mapped_file(bytes: &[u8]) -> ParsedMapped {
    let mut pos = skip_prefix(bytes);
    let prefix = bytes[..pos].to_vec();
    assert!(bytes[pos] == 0x01 || bytes[pos] == 0x04, "ram section type");
    pos += 1;
    let sid = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
    pos += 4;
    let ilen = bytes[pos] as usize;
    pos += 1;
    assert_eq!(&bytes[pos..pos + ilen], b"ram");
    pos += ilen + 8; // instance_id + version_id
    let mut blocks = Vec::new();
    let tail_from: usize;
    'sections: loop {
        // One section body: records to EOS, then the footer.
        loop {
            let v = u64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
            pos += 8;
            let flags = v & (PAGE_SIZE - 1);
            match flags {
                0x04 => {
                    // MEM_SIZE: counted-down block list with mapped headers.
                    let mut remaining = v & !(PAGE_SIZE - 1);
                    while remaining > 0 {
                        let nlen = bytes[pos] as usize;
                        pos += 1;
                        let name = bytes[pos..pos + nlen].to_vec();
                        pos += nlen;
                        let used =
                            u64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
                        pos += 8;
                        let hdr_version =
                            u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
                        let hdr_page_size =
                            u64::from_be_bytes(bytes[pos + 4..pos + 12].try_into().unwrap());
                        let bitmap_offset =
                            u64::from_be_bytes(bytes[pos + 12..pos + 20].try_into().unwrap());
                        let pages_offset =
                            u64::from_be_bytes(bytes[pos + 20..pos + 28].try_into().unwrap());
                        // (the header is 28 bytes; the cursor jumps straight
                        // to the region end below)
                        assert_eq!(hdr_version, 1);
                        assert_eq!(hdr_page_size, PAGE_SIZE);
                        let num_pages = used / PAGE_SIZE;
                        let bitmap_size = (num_pages.div_ceil(64) * 8) as usize;
                        let bitmap = bytes
                            [bitmap_offset as usize..bitmap_offset as usize + bitmap_size]
                            .to_vec();
                        let mut pages = BTreeMap::new();
                        for slot in 0..num_pages {
                            if bitmap[slot as usize / 8] >> (slot as usize % 8) & 1 == 1 {
                                let at = pages_offset as usize + slot as usize * PAGE_SIZE as usize;
                                pages.insert(
                                    slot,
                                    bytes[at..at + PAGE_SIZE as usize].to_vec(),
                                );
                            }
                        }
                        blocks.push(ParsedBlock {
                            name,
                            used,
                            bitmap,
                            pages_offset,
                            pages,
                        });
                        remaining -= used;
                        pos = (pages_offset + used) as usize;
                    }
                }
                0x10 => {
                    // EOS, then the 0x7e footer.
                    assert_eq!(bytes[pos], 0x7e, "section footer");
                    pos += 1;
                    let fsid = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
                    pos += 4;
                    assert_eq!(fsid, sid);
                    break;
                }
                other => panic!("unexpected ram record flags 0x{other:x}"),
            }
        }
        match bytes[pos] {
            // More ram sections (PART/END): EOS-only bodies.
            t @ (0x02 | 0x03) => {
                pos += 1;
                let psid = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
                pos += 4;
                assert_eq!(psid, sid);
                if t == 0x03 {
                    // END was the last ram section: a bare EOS body + the
                    // footer, then the tail follows.
                    let eos = u64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
                    assert_eq!(eos, 0x10);
                    assert_eq!(bytes[pos + 8], 0x7e);
                    tail_from = pos + 8 + 5;
                    break 'sections;
                }
            }
            _ => {
                tail_from = pos;
                break 'sections;
            }
        }
    }
    ParsedMapped {
        prefix,
        blocks,
        tail: bytes[tail_from..].to_vec(),
    }
}

/// Re-read a legacy-framed stream's page records: (block, slot) -> content.
/// Handles the joined shape (START with MEM_SIZE, END with PAGE records).
fn parse_legacy_pages(bytes: &[u8]) -> BTreeMap<(Vec<u8>, u64), Vec<u8>> {
    let mut pos = skip_prefix(bytes);
    let mut out = BTreeMap::new();
    let mut ram_sid = None;
    loop {
        let t = bytes[pos];
        pos += 1;
        let sid = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let is_ram = match t {
            0x01 | 0x04 => {
                let ilen = bytes[pos] as usize;
                pos += 1;
                let idstr = &bytes[pos..pos + ilen];
                pos += ilen + 8;
                idstr == b"ram" && ram_sid.replace(sid).is_none()
            }
            0x02 | 0x03 => ram_sid == Some(sid),
            _ => false,
        };
        if !is_ram {
            break; // the device tail; pages are all read
        }
        let mut cur: Option<Vec<u8>> = None;
        loop {
            let v = u64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
            pos += 8;
            let flags = v & (PAGE_SIZE - 1);
            let off = v & !(PAGE_SIZE - 1);
            match flags {
                0x04 => {
                    let mut remaining = off;
                    while remaining > 0 {
                        let nlen = bytes[pos] as usize;
                        pos += 1 + nlen;
                        let used =
                            u64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
                        pos += 8;
                        remaining -= used;
                    }
                }
                0x10 => {
                    assert_eq!(bytes[pos], 0x7e);
                    pos += 5;
                    break;
                }
                f if f & !0x20 == 0x08 || f & !0x20 == 0x02 => {
                    if f & 0x20 == 0 {
                        let nlen = bytes[pos] as usize;
                        pos += 1;
                        cur = Some(bytes[pos..pos + nlen].to_vec());
                        pos += nlen;
                    }
                    let name = cur.clone().expect("CONT after a named record");
                    if f & !0x20 == 0x08 {
                        out.insert(
                            (name, off / PAGE_SIZE),
                            bytes[pos..pos + PAGE_SIZE as usize].to_vec(),
                        );
                        pos += PAGE_SIZE as usize;
                    } else {
                        pos += 1; // the ZERO record's 0x00 byte
                    }
                }
                other => panic!("unexpected legacy ram record flags 0x{other:x}"),
            }
        }
    }
    out
}

/// The content map of a golden spec: (block, slot) -> filled page.
fn spec_pages(blocks: &[BlockSpec]) -> BTreeMap<(Vec<u8>, u64), Vec<u8>> {
    let mut out = BTreeMap::new();
    for b in blocks {
        for &(slot, fill) in &b.pages {
            out.insert(
                (b.name.to_vec(), slot),
                vec![fill; PAGE_SIZE as usize],
            );
        }
    }
    out
}

fn mapped_pages(p: &ParsedMapped) -> BTreeMap<(Vec<u8>, u64), Vec<u8>> {
    let mut out = BTreeMap::new();
    for b in &p.blocks {
        for (slot, content) in &b.pages {
            out.insert((b.name.clone(), *slot), content.clone());
        }
    }
    out
}

fn chunk_hash_of(fill: u8) -> Hash {
    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
    body.extend_from_slice(&[fill; PAGE_SIZE as usize]);
    object_hash(CHUNK_TAG, &body)
}

// -- tests -------------------------------------------------------------------

#[test]
fn split_mapped_manifest_matches_source_pages() {
    let (g, root) = sample_stream();

    // Pool width must not change the artifact: 1 (inline) vs 4 (pool).
    let dir1 = target_store();
    let m1 = split_mapped_file(dir1.path(), &g.bytes, 1);
    let dir4 = target_store();
    let m4 = split_mapped_file(dir4.path(), &g.bytes, 4);
    assert_eq!(m1, m4, "manifest must not depend on --hash-threads");

    let mem = MemStore::open(dir1.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");
    assert_eq!(m.version, MANIFEST_VERSION_BITMAP, "mapped manifests stay v2");
    assert_eq!(m.prefix, &g.bytes[..g.prefix_len], "prefix captured verbatim");
    assert_eq!(m.section_id, SID_RAM);
    assert_eq!(m.instance_id, 0);
    assert_eq!(m.version_id, 4);
    assert_eq!(m.branch, "main");
    assert_eq!(m.fs_root, root);

    let zero = zero_chunk_hash();
    let specs = sample_blocks();
    assert_eq!(m.blocks.len(), specs.len());
    for (blk, spec) in m.blocks.iter().zip(&specs) {
        assert_eq!(blk.name, spec.name);
        assert_eq!(blk.used_length, spec.used);
        assert_eq!(blk.page_hashes.len() as u64, spec.used / PAGE_SIZE);
        let set: BTreeMap<u64, u8> = spec.pages.iter().copied().collect();
        for slot in 0..spec.used / PAGE_SIZE {
            match set.get(&slot) {
                Some(fill) => assert_eq!(
                    blk.page_hashes[slot as usize],
                    chunk_hash_of(*fill),
                    "{} slot {slot}: page content hash",
                    String::from_utf8_lossy(spec.name)
                ),
                None => assert_eq!(
                    blk.page_hashes[slot as usize], zero,
                    "{} slot {slot}: clear bit names the zero chunk",
                    String::from_utf8_lossy(spec.name)
                ),
            }
        }
    }
}

#[test]
fn split_mapped_with_full_config_subsections() {
    // A real ≥9.0 stream can carry all three configuration subsections;
    // the strict walker must skip target-page-bits and uuid bodies and
    // still find the capability.
    let root = fs_root();
    let g = build_mapped_stream(
        "pc-i440fx-mapped",
        &["mapped-ram"],
        &[
            (b"configuration/target-page-bits", 12u32.to_be_bytes().to_vec()),
            (b"configuration/uuid", [0x42u8; 16].to_vec()),
        ],
        &sample_blocks(),
        &device_tail("main", &root),
    );
    let dir = target_store();
    let m1 = split_mapped_file(dir.path(), &g.bytes, 2);
    let mem = MemStore::open(dir.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");
    assert_eq!(m.prefix, &g.bytes[..g.prefix_len], "subsections ride the prefix verbatim");
    assert!(prefix_has_mapped_ram(&m.prefix));
}

#[test]
fn mapped_round_trip_byte_equal_pages() {
    let (g, _root) = sample_stream();
    let dir = target_store();
    let m1 = split_mapped_file(dir.path(), &g.bytes, 2);
    let mem = MemStore::open(dir.path()).expect("reopen");

    let work = tempfile::tempdir().expect("out tempdir");
    let out_path = work.path().join("joined");
    {
        let out = std::fs::File::create(&out_path).expect("create");
        join_mapped(&mem, &m1, &out).expect("join_mapped");
    }
    let joined = std::fs::read(&out_path).expect("read joined");
    let parsed = parse_mapped_file(&joined);

    // Independent parse: prefix and tail verbatim, geometry preserved, and
    // every set-bit page byte-equal to the source spec.
    assert_eq!(parsed.prefix, &g.bytes[..g.prefix_len]);
    assert_eq!(parsed.tail, device_tail("main", &fs_root()));
    let specs = sample_blocks();
    assert_eq!(parsed.blocks.len(), specs.len());
    for (blk, spec) in parsed.blocks.iter().zip(&specs) {
        assert_eq!(blk.name, spec.name);
        assert_eq!(blk.used, spec.used);
        let want: BTreeMap<u64, Vec<u8>> = spec
            .pages
            .iter()
            .map(|&(s, f)| (s, vec![f; PAGE_SIZE as usize]))
            .collect();
        assert_eq!(blk.pages, want, "{} pages", String::from_utf8_lossy(spec.name));
    }
    assert_eq!(mapped_pages(&parsed), spec_pages(&specs));

    // split(join(x)) == split(x): the manifest is a function of content.
    let dir2 = target_store();
    let m2 = split_mapped_file(dir2.path(), &joined, 3);
    assert_eq!(m1, m2, "split(join(m)) == m");
}

#[test]
fn mapped_and_legacy_joins_carry_identical_content() {
    let (g, _root) = sample_stream();
    let dir = target_store();
    let m1 = split_mapped_file(dir.path(), &g.bytes, 1);
    let mem = MemStore::open(dir.path()).expect("reopen");

    let work = tempfile::tempdir().expect("out tempdir");
    let mapped_path = work.path().join("joined.mapped");
    {
        let out = std::fs::File::create(&mapped_path).expect("create");
        join_mapped(&mem, &m1, &out).expect("join_mapped");
    }
    let mapped = parse_mapped_file(&std::fs::read(&mapped_path).expect("read"));

    let mut legacy = Vec::new();
    join_stream(&mem, &m1, &mut legacy).expect("legacy join");
    let legacy_pages = parse_legacy_pages(&legacy);

    // Same manifest, both framings: the page content sets are identical.
    assert_eq!(mapped_pages(&mapped), legacy_pages);
    assert_eq!(legacy_pages, spec_pages(&sample_blocks()));
}

#[test]
fn light_join_restricts_bitmap_and_skips_excluded_chunks() {
    let (g, _root) = sample_stream();
    let dir = target_store();
    let m1 = split_mapped_file(dir.path(), &g.bytes, 2);
    let mem = MemStore::open(dir.path()).expect("reopen");
    let m = decode_manifest(&mem.read_record(MMAN_TAG, &m1).expect("mman")).expect("decode");

    // pc.big straddles the 1 MiB line: slots < 256 ride the light stream.
    let low_slots: u64 = (1 << 20) / PAGE_SIZE;
    let work = tempfile::tempdir().expect("out tempdir");
    let light_path = work.path().join("joined.light");
    {
        let out = std::fs::File::create(&light_path).expect("create");
        join_mapped_light(&mem, &m1, b"pc.big", &out).expect("join_mapped_light");
    }
    let light_bytes = std::fs::read(&light_path).expect("read light");
    let light = parse_mapped_file(&light_bytes);

    let specs = sample_blocks();
    let zero = zero_chunk_hash();
    for (blk, spec) in light.blocks.iter().zip(&specs) {
        // Geometry and layout are unchanged; only the bitmap/payloads differ.
        assert_eq!(blk.used, spec.used);
        let lazy_here = spec.name == b"pc.big";
        let set: BTreeMap<u64, u8> = spec.pages.iter().copied().collect();
        for slot in 0..spec.used / PAGE_SIZE {
            let included = set.contains_key(&slot) && !(lazy_here && slot >= low_slots);
            let bit = blk.bitmap[slot as usize / 8] >> (slot as usize % 8) & 1;
            assert_eq!(
                bit == 1,
                included,
                "{} slot {slot} bitmap coverage",
                String::from_utf8_lossy(spec.name)
            );
            if included {
                let fill = set[&slot];
                assert_eq!(blk.pages[&slot], vec![fill; PAGE_SIZE as usize]);
            } else {
                assert!(!blk.pages.contains_key(&slot));
                // Excluded slots are holes: the file reads back zeros there.
                let at = blk.pages_offset as usize + slot as usize * PAGE_SIZE as usize;
                assert!(
                    light_bytes[at..at + PAGE_SIZE as usize].iter().all(|b| *b == 0),
                    "{} slot {slot} stays a sparse hole",
                    String::from_utf8_lossy(spec.name)
                );
            }
        }
        // Non-lazy blocks are carried in full (byte-equivalent restore
        // outside the lazy block's demand region).
        if !lazy_here {
            assert_eq!(blk.pages.len(), spec.pages.len());
        }
    }

    // The light join never reads excluded chunks: a store holding only the
    // manifest, the tail, and the included chunks produces the same file.
    let thin = target_store();
    {
        let mut thin_mem = MemStore::open(thin.path()).expect("thin store");
        let mbody = mem.read_record(MMAN_TAG, &m1).expect("mman");
        thin_mem.write_record(MMAN_TAG, &mbody).expect("write mman");
        let tbody = mem.read_record(MTAIL_TAG, &m.tail_hash).expect("mtail");
        thin_mem.write_record(MTAIL_TAG, &tbody).expect("write mtail");
        for blk in &m.blocks {
            let lazy_here = blk.name == b"pc.big";
            for (i, h) in blk.page_hashes.iter().enumerate() {
                if *h == zero || (lazy_here && (i as u64) >= low_slots) {
                    continue;
                }
                let chunk = mem.read_record(CHUNK_TAG, h).expect("chunk");
                thin_mem.write_record(CHUNK_TAG, &chunk).expect("write chunk");
            }
        }
        thin_mem.commit().expect("commit");
        let out = std::fs::File::create(work.path().join("joined.light.thin")).expect("create");
        join_mapped_light(&thin_mem, &m1, b"pc.big", &out)
            .expect("light join from a page-less store");
    }
    assert_eq!(
        std::fs::read(work.path().join("joined.light.thin")).expect("read thin"),
        light_bytes,
        "light join output must not depend on the excluded chunks"
    );
}

#[test]
fn corrupt_mapped_streams_die_loud() {
    let (g, _root) = sample_stream();
    let (hdr_at, bitmap_offset, _, bitmap_size) = g.layout[0];

    let patch_be32 = |bytes: &mut [u8], off: u64, v: u32| {
        bytes[off as usize..off as usize + 4].copy_from_slice(&v.to_be_bytes());
    };
    let patch_be64 = |bytes: &mut [u8], off: u64, v: u64| {
        bytes[off as usize..off as usize + 8].copy_from_slice(&v.to_be_bytes());
    };

    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("MappedRamHeader version 2", {
            let mut s = g.bytes.clone();
            patch_be32(&mut s, hdr_at, 2);
            s
        }, "version 2"),
        ("page_size 8192", {
            let mut s = g.bytes.clone();
            patch_be64(&mut s, hdr_at + 4, 8192);
            s
        }, "page_size 8192"),
        ("pages_offset not page-aligned", {
            let mut s = g.bytes.clone();
            patch_be64(&mut s, hdr_at + 20, 4097);
            s
        }, "not page-aligned"),
        ("conditional-fields layout (x-ignore-shared/postcopy)", {
            // The bitmap must sit just past the header; a shifted header
            // means the conditional be64 fields our flows never produce.
            let mut s = g.bytes.clone();
            patch_be64(&mut s, hdr_at + 12, bitmap_offset + 8);
            s
        }, "conditional fields"),
        ("truncated inside the bitmap", {
            g.bytes[..(bitmap_offset + bitmap_size / 2) as usize].to_vec()
        }, "truncated"),
        ("legacy MEM_SIZE body under a mapped-ram config", {
            // The capability is listed but the block entries carry no
            // MappedRamHeader: the "header" lands on EOS/footer bytes.
            let mut s = stream_header("pc-i440fx-mapped", &["mapped-ram"], &[]);
            s.push(0x01);
            s.extend_from_slice(&SID_RAM.to_be_bytes());
            s.push(3);
            s.extend_from_slice(b"ram");
            s.extend_from_slice(&0u32.to_be_bytes());
            s.extend_from_slice(&4u32.to_be_bytes());
            s.extend_from_slice(&(PAGE_SIZE | 0x04).to_be_bytes());
            s.push(6);
            s.extend_from_slice(b"pc.ram");
            s.extend_from_slice(&PAGE_SIZE.to_be_bytes());
            s.extend_from_slice(&0x10u64.to_be_bytes()); // EOS (read as header bytes)
            s.push(0x7e);
            s.extend_from_slice(&SID_RAM.to_be_bytes());
            s.extend_from_slice(&device_tail("main", &fs_root()));
            s
        }, "MappedRamHeader"),
    ];
    for (name, bytes, want) in cases {
        let dir = target_store();
        let work = tempfile::tempdir().expect("stream tempdir");
        let path = work.path().join("vmstate");
        std::fs::write(&path, &bytes).expect("write");
        let f = std::fs::File::open(&path).expect("open");
        let mut mem = MemStore::open(dir.path()).expect("MemStore::open");
        let err = split_mapped(&f, &mut mem, 1).expect_err(&format!("{name} must fail"));
        assert!(
            format!("{err}").contains(want),
            "{name}: error '{err}' should mention '{want}'"
        );
    }

    // The reverse mismatch: a mapped body whose config lists no capability
    // is not this codec's stream at all.
    let g2 = build_mapped_stream(
        "pc-i440fx-mapped",
        &[], // no capability
        &[],
        &sample_blocks(),
        &device_tail("main", &fs_root()),
    );
    let dir = target_store();
    let work = tempfile::tempdir().expect("stream tempdir");
    let path = work.path().join("vmstate");
    std::fs::write(&path, &g2.bytes).expect("write");
    let f = std::fs::File::open(&path).expect("open");
    let mut mem = MemStore::open(dir.path()).expect("MemStore::open");
    let err = split_mapped(&f, &mut mem, 1).expect_err("unadvertised mapped-ram must fail");
    assert!(
        format!("{err}").contains("does not list mapped-ram"),
        "unexpected error: {err}"
    );
}

/// QEMU 11 emits a QEMU_VM_COMMAND (0x08) migration-command section between
/// the ram sections at the end of every default precopy
/// (MIG_CMD_SWITCHOVER_START — the Gate 12 T1 finding on the vendored
/// 11.0.91: `migrate file:` with mapped-ram on produced one between the
/// EOS-only PART sections and the ram END). A directive, not state: the
/// parse skips it; any other command dies loud.
fn command_section(cmd: u16, data: &[u8]) -> Vec<u8> {
    let mut v = vec![0x08u8];
    v.extend_from_slice(&cmd.to_be_bytes());
    v.extend_from_slice(&(data.len() as u16).to_be_bytes());
    v.extend_from_slice(data);
    v
}

/// The END frame of a golden mapped stream (0x03 ‖ SID_RAM ‖ EOS ‖ 0x7e ‖
/// SID_RAM) — the splice point for command-section tests.
fn end_frame() -> Vec<u8> {
    let mut v = vec![0x03u8];
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v.extend_from_slice(&0x10u64.to_be_bytes());
    v.push(0x7e);
    v.extend_from_slice(&SID_RAM.to_be_bytes());
    v
}

#[test]
fn mapped_command_sections_are_skipped_switchover_start() {
    let (g, _root) = sample_stream();
    let frame = end_frame();
    let at = g
        .bytes
        .windows(frame.len())
        .position(|w| w == frame.as_slice())
        .expect("the golden stream has an END frame");

    let mut spliced = g.bytes[..at].to_vec();
    spliced.extend_from_slice(&command_section(11, &[])); // MIG_CMD_SWITCHOVER_START
    spliced.extend_from_slice(&g.bytes[at..]);

    let refdir = target_store();
    let cmddir = target_store();
    assert_eq!(
        split_mapped_file(refdir.path(), &g.bytes, 2),
        split_mapped_file(cmddir.path(), &spliced, 2),
        "a switchover-start command section changes nothing stateful"
    );

    // any other command is off the supported path, loud
    let mut bad = g.bytes[..at].to_vec();
    bad.extend_from_slice(&command_section(7, &[0, 0, 0, 1])); // MIG_CMD_PACKAGED
    bad.extend_from_slice(&g.bytes[at..]);
    let dir = target_store();
    let work = tempfile::tempdir().expect("stream tempdir");
    let path = work.path().join("vmstate");
    std::fs::write(&path, &bad).expect("write");
    let f = std::fs::File::open(&path).expect("open");
    let mut mem = MemStore::open(dir.path()).expect("MemStore::open");
    let err = split_mapped(&f, &mut mem, 1).expect_err("non-switchover command must fail");
    assert!(
        format!("{err}").contains("unsupported migration command 7"),
        "unexpected error: {err}"
    );
}

#[test]
fn config_detection_is_structural() {
    let prefix = |machine: &str, caps: &[&str], extras: &[(&'static [u8], Vec<u8>)]| {
        stream_header(machine, caps, extras)
    };
    assert!(prefix_has_mapped_ram(&prefix("pc", &["mapped-ram"], &[])));
    assert!(prefix_has_mapped_ram(&prefix(
        "pc",
        &["postcopy-ram", "mapped-ram"],
        &[]
    )));
    assert!(prefix_has_mapped_ram(&prefix(
        "pc",
        &["mapped-ram"],
        &[(b"configuration/uuid", [7u8; 16].to_vec())]
    )));
    assert!(!prefix_has_mapped_ram(&prefix("pc", &["xbzrle"], &[])));
    assert!(!prefix_has_mapped_ram(&prefix("pc", &[], &[])));
    // The trap: the substring appears in the machine NAME, not the
    // capability list — a substring scan would false-positive here.
    assert!(!prefix_has_mapped_ram(&prefix("pc-mapped-ram-9.0", &[], &[])));
    assert!(prefix_has_mapped_ram(&prefix("pc-mapped-ram-9.0", &["mapped-ram"], &[])));
    // Malformed prefixes are not mapped (and must not panic): truncation
    // mid-subsection, garbage, empty.
    let good = prefix("pc", &["mapped-ram"], &[]);
    let cut = good.len() - 3; // inside the capabilities subsection
    assert!(!prefix_has_mapped_ram(&good[..cut]));
    assert!(!prefix_has_mapped_ram(b"QEVM\x00\x00\x00\x03\x07garbage"));
    assert!(!prefix_has_mapped_ram(&[]));
}

// -- CLI coverage (CARGO_BIN_EXE pattern from tests/memsnap.rs) --------------

/// A minimal legacy-format stream: one block, one PAGE record, for the
/// dispatch arms that must stay on the legacy codec.
fn legacy_stream(root: &Hash) -> Vec<u8> {
    let mut s = stream_header("pc-i440fx-legacy", &[], &[]);
    s.push(0x01); // START
    s.extend_from_slice(&SID_RAM.to_be_bytes());
    s.push(3);
    s.extend_from_slice(b"ram");
    s.extend_from_slice(&0u32.to_be_bytes());
    s.extend_from_slice(&4u32.to_be_bytes());
    s.extend_from_slice(&((2 * PAGE_SIZE) | 0x04).to_be_bytes()); // MEM_SIZE
    s.push(6);
    s.extend_from_slice(b"pc.ram");
    s.extend_from_slice(&(2 * PAGE_SIZE).to_be_bytes());
    s.extend_from_slice(&0x10u64.to_be_bytes()); // EOS
    s.push(0x7e);
    s.extend_from_slice(&SID_RAM.to_be_bytes());
    s.push(0x03); // END with one PAGE record at slot 1
    s.extend_from_slice(&SID_RAM.to_be_bytes());
    s.extend_from_slice(&(PAGE_SIZE | 0x08).to_be_bytes());
    s.push(6);
    s.extend_from_slice(b"pc.ram");
    s.extend_from_slice(&[0x7F; PAGE_SIZE as usize]);
    s.extend_from_slice(&0x10u64.to_be_bytes()); // EOS
    s.push(0x7e);
    s.extend_from_slice(&SID_RAM.to_be_bytes());
    s.extend_from_slice(&device_tail("main", root));
    s
}

#[test]
fn cli_split_dispatches_on_the_config_capability() {
    let bin = env!("CARGO_BIN_EXE_memsnap");
    let (g, root) = sample_stream();
    let work = tempfile::tempdir().expect("tempdir");
    let mapped_path = work.path().join("mapped.vmstate");
    std::fs::write(&mapped_path, &g.bytes).expect("write mapped");
    let legacy_path = work.path().join("legacy.vmstate");
    std::fs::write(&legacy_path, legacy_stream(&root)).expect("write legacy");

    // File input: mapped stream → mapped codec; same hash as the library.
    let refdir = target_store();
    let mref = split_mapped_file(refdir.path(), &g.bytes, 2);
    let store_a = target_store();
    let out = std::process::Command::new(bin)
        .args(["split", "--hash-threads", "2"])
        .arg(&mapped_path)
        .arg(store_a.path())
        .output()
        .expect("run split (mapped file)");
    assert!(
        out.status.success(),
        "mapped file split: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).expect("utf8").trim(),
        hash_to_hex(&mref),
        "CLI mapped split == library mapped split"
    );

    // File input: legacy stream → legacy codec (the dispatch must not
    // regress today's path).
    let legref = target_store();
    let mleg = {
        let mut mem = MemStore::open(legref.path()).expect("open");
        let mut cur = std::io::Cursor::new(legacy_stream(&root));
        split_stream_with(&mut cur, &mut mem, 2).expect("legacy split")
    };
    let store_b = target_store();
    let out = std::process::Command::new(bin)
        .args(["split", "--hash-threads", "2"])
        .arg(&legacy_path)
        .arg(store_b.path())
        .output()
        .expect("run split (legacy file)");
    assert!(
        out.status.success(),
        "legacy file split: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).expect("utf8").trim(),
        hash_to_hex(&mleg)
    );

    // Stdin: a mapped-ram stream must die loud, not misparse. The child
    // exits at the capability check, long before the whole stream is fed —
    // a broken pipe on the write is expected, not a test failure.
    let store_c = target_store();
    let mut child = std::process::Command::new(bin)
        .args(["split", "-"])
        .arg(store_c.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn split (mapped stdin)");
    {
        let mut w = child.stdin.take().expect("stdin pipe");
        let _ = w.write_all(&g.bytes);
    }
    let out = child.wait_with_output().expect("wait");
    assert!(!out.status.success(), "mapped-ram over stdin must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("mapped-ram"),
        "the error names the capability: {stderr}"
    );

    // Stdin: a legacy stream still works (the sniff re-chains its bytes).
    let store_d = target_store();
    let mut child = std::process::Command::new(bin)
        .args(["split", "-"])
        .arg(store_d.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn split (legacy stdin)");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(&legacy_stream(&root))
        .expect("feed legacy stdin");
    let out = child.wait_with_output().expect("wait");
    assert!(
        out.status.success(),
        "legacy stdin split: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).expect("utf8").trim(),
        hash_to_hex(&mleg),
        "stdin split == file split for a legacy stream"
    );
}

#[test]
fn cli_join_format_default_and_override() {
    let bin = env!("CARGO_BIN_EXE_memsnap");
    let (g, root) = sample_stream();
    let dir = target_store();
    let m1 = split_mapped_file(dir.path(), &g.bytes, 2);
    let mhex = hash_to_hex(&m1);
    let work = tempfile::tempdir().expect("tempdir");

    // Default: the prefix advertises mapped-ram → mapped framing.
    let auto = work.path().join("auto.vmstate");
    let out = std::process::Command::new(bin)
        .arg("join")
        .arg(&mhex)
        .arg(dir.path())
        .arg(&auto)
        .output()
        .expect("run join (auto)");
    assert!(
        out.status.success(),
        "auto join: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed = parse_mapped_file(&std::fs::read(&auto).expect("read auto"));
    assert_eq!(mapped_pages(&parsed), spec_pages(&sample_blocks()));

    // --format=legacy: legacy framing, same content; the prefix still
    // advertises mapped-ram (verbatim) — the documented override caveat.
    let forced_legacy = work.path().join("forced-legacy.vmstate");
    let out = std::process::Command::new(bin)
        .args(["join", "--format", "legacy"])
        .arg(&mhex)
        .arg(dir.path())
        .arg(&forced_legacy)
        .output()
        .expect("run join --format=legacy");
    assert!(
        out.status.success(),
        "forced legacy join: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let legacy_bytes = std::fs::read(&forced_legacy).expect("read forced legacy");
    assert_eq!(parse_legacy_pages(&legacy_bytes), spec_pages(&sample_blocks()));
    assert!(prefix_has_mapped_ram(
        &legacy_bytes[..skip_prefix(&legacy_bytes)]
    ));

    // --format=mapped-ram on a LEGACY manifest: mapped framing, same
    // content, prefix without the capability.
    let legdir = target_store();
    let mleg = {
        let mut mem = MemStore::open(legdir.path()).expect("open");
        let mut cur = std::io::Cursor::new(legacy_stream(&root));
        split_stream(&mut cur, &mut mem).expect("legacy split")
    };
    let forced_mapped = work.path().join("forced-mapped.vmstate");
    let out = std::process::Command::new(bin)
        .args(["join", "--format=mapped-ram"])
        .arg(hash_to_hex(&mleg))
        .arg(legdir.path())
        .arg(&forced_mapped)
        .output()
        .expect("run join --format=mapped-ram");
    assert!(
        out.status.success(),
        "forced mapped join: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mapped_bytes = std::fs::read(&forced_mapped).expect("read forced mapped");
    let parsed = parse_mapped_file(&mapped_bytes);
    assert_eq!(parsed.blocks.len(), 1);
    assert_eq!(parsed.blocks[0].name, b"pc.ram");
    assert_eq!(
        parsed.blocks[0].pages.get(&1),
        Some(&vec![0x7F; PAGE_SIZE as usize])
    );
    assert!(!prefix_has_mapped_ram(
        &mapped_bytes[..skip_prefix(&mapped_bytes)]
    ));

    // Default join of a legacy manifest stays legacy framing (re-splits to
    // the same manifest through the legacy codec).
    let auto_legacy = work.path().join("auto-legacy.vmstate");
    let out = std::process::Command::new(bin)
        .arg("join")
        .arg(hash_to_hex(&mleg))
        .arg(legdir.path())
        .arg(&auto_legacy)
        .output()
        .expect("run join (auto legacy)");
    assert!(
        out.status.success(),
        "auto legacy join: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rejoin = std::fs::read(&auto_legacy).expect("read auto legacy");
    let redir = target_store();
    let mleg2 = {
        let mut mem = MemStore::open(redir.path()).expect("open");
        let mut cur = std::io::Cursor::new(rejoin);
        split_stream(&mut cur, &mut mem).expect("legacy re-split")
    };
    assert_eq!(mleg, mleg2);

    // CLI --light on a mapped manifest (default format): succeeds and the
    // lazy block's bitmap is restricted to the sub-1 MiB slots.
    let light = work.path().join("light.vmstate");
    let out = std::process::Command::new(bin)
        .args(["join", "--light", "pc.big"])
        .arg(&mhex)
        .arg(dir.path())
        .arg(&light)
        .output()
        .expect("run join --light");
    assert!(
        out.status.success(),
        "light join: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed = parse_mapped_file(&std::fs::read(&light).expect("read light"));
    let big = &parsed.blocks[1];
    assert_eq!(big.name, b"pc.big");
    let low_slots: u64 = (1 << 20) / PAGE_SIZE;
    for slot in big.pages.keys() {
        assert!(*slot < low_slots, "light stream carries only sub-1 MiB slots");
    }
    assert!(big
        .pages
        .keys()
        .any(|s| *s == low_slots - 1));

    // A bogus --format value is a usage-class error.
    let out = std::process::Command::new(bin)
        .args(["join", "--format", "xz", &mhex])
        .arg(dir.path())
        .arg(work.path().join("never.vmstate"))
        .output()
        .expect("run join --format=xz");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--format"));
}

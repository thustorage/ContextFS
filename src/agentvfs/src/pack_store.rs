//! Pack storage engine: the append-only single-file CAS backend.
//! Implements docs/superpowers/specs/2026-07-29-agentvfs-single-file-cas-design.md.
//! Phase 8.5 adds two ordinary record tags (the format is tag-agnostic):
//! `b"chunk"` (body = le64(len) ‖ bytes, deduplicated through the index)
//! and `b"bman"` (blob manifest: le64(total_len) ‖ count u32 ‖ count × 32B
//! chunk hashes, indexed under the whole-file blob hash — or, on v4 stores
//! (Phase 23), under the manifest body's own hash).
//!
//! Layout (`<root>/`):
//!   version    "2\n".."5\n" (pack layout and mode — compression and the
//!              Phase 23 v4 chunk-list identity; "1\n" is the directory
//!              layout, which has no v4 mode)
//!   data.pack  8-byte magic "avpdata1", then self-framing object records
//!   mem.pack   8-byte magic "avpmem1\0", then memory-snapshot records (9a)
//!   meta.log   8-byte magic "avpmeta1", then Index, Head, IndexMem envelopes
//!   index.snap / index-mem.snap  open-time index caches (below) — caches,
//!   never authoritative
//!
//! data.pack record:
//!   "AVD1"(4) ‖ payload_len u32 LE ‖ tag_len u8 ‖ tag ‖ body ‖ checksum u64 LE
//!   payload_len counts (tag_len ‖ tag ‖ body); the checksum is
//!   blake3(all preceding record bytes)[..8]. record_len = 16 + payload_len.
//!
//! meta.log envelope:
//!   kind u8 (1 = Index, 2 = Head) ‖ payload_len u32 LE ‖ payload ‖
//!   checksum u64 LE (blake3(kind ‖ len ‖ payload)[..8]).
//!   Index payload (48 bytes): hash(32) ‖ offset u64 LE ‖ record_len u64 LE.
//!   Head payload: name_len u16 LE ‖ name ‖ root_hash(32) ‖ seqno u64 LE ‖
//!   data_sync_offset u64 LE.
//!
//! Durability contract: writes are volatile until checkpoint. The checkpoint
//! fsyncs data.pack BEFORE meta.log, never the reverse, so an Index record
//! visible after recovery implies its data record was fsynced first. Branch
//! heads are ordinary Head records: fork and rollback are single appends.
//!
//! Recovery scans both files and truncates each to its last consistent
//! prefix. A torn tail is the expected crash signature and never an error;
//! corruption inside the fsynced region anchored by the last Head's
//! data_sync_offset means the storage stack violated the ordering rule and
//! is `Corrupt` — continuing would invent state.
//!
//! Index snapshot caches make opens O(tail), not O(history): the RW owner
//! persists the recovered index/heads and the trusted extents after its
//! open scan and at every fsynced-prefix advance (write_ref, compact), via
//! tmp-file + rename with a payload checksum. The mem half's snapshot is
//! the one exception: MemStore::commit rewrites it only periodically
//! (MEM_SNAP_PERSIST_LAG, below) because its size tracks the whole store,
//! not the commit — a per-commit rewrite taxed every checkpoint with a
//! full store-sized serialization. An opener adopts a snapshot only when it names the same
//! (dev, ino) pack files — a compact rename swap invalidates it — and both
//! files still reach the snapshotted extents — a recover-truncate below
//! them invalidates it; anything else falls back to the full scan, and the
//! tail past the extents gets exactly the full scan's validation. An
//! adopted prefix is trusted, not re-read: corruption inside it (never a
//! crash signature — the storage stack lying about fsynced bytes) is then
//! detected only lazily at read, not at open. Read-only opens never write
//! or delete the snapshots.
//!
//! Phase 6 adds a read-only open mode (`open_read_only`) for the lower layer
//! of a forked child's layered store: same scan, but no create, no append
//! handles, and no truncate — the store may stay another live store's
//! single-writer append target while this snapshot serves reads.
//!
//! Phase 9a adds mem.pack (memory snapshots; spec: 2026-07-31 phase-9a
//! design): page chunks / device tails / manifests live in a second data
//! file whose index envelopes ride the shared meta.log as kind 3 (IndexMem,
//! same 48-byte payload; the kind byte is the pack discriminator). The FS
//! recovery keeps IndexMem records in the meta prefix without indexing them;
//! MemStore (below) is the only writer/reader of the mem half and never
//! truncates anything (the FS daemon may be live).
//!
//! Locking: the owning ObjectStore's pending mutex serializes all appends;
//! mutating PackStore methods take the caller's pending guard as proof.
//! Internal lock order: pending → append → read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, object_hash, Hash};
use crate::object_store::{manifest_chunk_count, BlobHandle};
use crate::tree_serialize::deserialize_tree_entries;
use crate::working_tree::EntryKind;

pub const DATA_PACK_FILE: &str = "data.pack";
pub const META_LOG_FILE: &str = "meta.log";
pub const MEM_PACK_FILE: &str = "mem.pack";
/// Open-time index caches (see the module doc): index.snap caches the FS
/// half (data.pack/meta.log index + heads), index-mem.snap the mem half
/// (mem.pack index + meta.log harvest position).
pub const INDEX_SNAP_FILE: &str = "index.snap";
pub const MEM_SNAP_FILE: &str = "index-mem.snap";
pub const PACK_VERSION: &[u8; 2] = b"2\n";
/// Phase 20: "3\n" = pack layout whose records may use the seekable-
/// compressed encoding (compress.rs c-tags). Old binaries refuse a "3\n"
/// store at open via the version check; a "2\n" store never gains c-records.
pub const PACK_VERSION_COMPRESSED: &[u8; 2] = b"3\n";
/// Phase 23: "4\n" = pack layout whose chunked blobs (> 1 MiB) are named by
/// the manifest-body hash instead of the legacy whole-file stream hash (the
/// v4 chunk-list identity — what makes the ranged DAX-ingest splice
/// derivable without a content pass). Old binaries refuse it at open via the
/// same version check (fail closed on version skew, the Phase 20 precedent).
pub const PACK_VERSION_V4: &[u8; 2] = b"4\n";
/// Phase 23: "5\n" = v4 identity AND the seekable-compressed encoding.
pub const PACK_VERSION_V4_COMPRESSED: &[u8; 2] = b"5\n";
pub const DATA_FILE_MAGIC: &[u8; 8] = b"avpdata1";
pub const META_FILE_MAGIC: &[u8; 8] = b"avpmeta1";
pub const MEM_FILE_MAGIC: &[u8; 8] = b"avpmem1\0";
/// Every offset in either file is anchored after the immutable 8-byte magic.
const MAGIC_LEN: u64 = 8;
const RECORD_MAGIC: &[u8; 4] = b"AVD1";
const META_KIND_INDEX: u8 = 1;
const META_KIND_HEAD: u8 = 2;
/// Phase 9a: hash → (offset, len) in mem.pack. Same 48-byte payload shape as
/// Index; the kind byte is the pack discriminator (no pack-id field).
const META_KIND_INDEX_MEM: u8 = 3;
/// magic(4) + payload_len(4) + checksum(8).
const DATA_RECORD_OVERHEAD: u64 = 16;
/// kind(1) + payload_len(4) + checksum(8).
const META_ENVELOPE_OVERHEAD: u64 = 13;
const INDEX_PAYLOAD_LEN: usize = 48;
/// Largest accepted meta payload. Legitimate records are 48 (Index) or at
/// most 2 + 128 + 48 (Head); anything larger is garbage and ends the prefix.
const MAX_META_PAYLOAD: u64 = 4096;
/// Read chunk for streaming record checksums at recovery.
const SCAN_CHUNK: usize = 65536;

#[derive(Clone, Copy)]
pub(crate) struct IndexEntry {
    offset: u64,
    record_len: u64,
}

#[derive(Clone, Copy)]
struct HeadState {
    root: Hash,
    seqno: u64,
}

/// Append-side file handles and lengths. Only touched while the caller holds
/// the ObjectStore pending mutex (lock order: pending → append).
struct AppendState {
    data: std::fs::File,
    meta: std::fs::File,
    data_len: u64,
    meta_len: u64,
}

/// Read-side state: index, branch heads, and the pread fd for data.pack.
/// Compaction replaces all three under one write lock so readers never see
/// new offsets against the old file.
struct ReadState {
    index: HashMap<Hash, IndexEntry>,
    heads: BTreeMap<String, HeadState>,
    data: Option<std::fs::File>,
}

/// Phase 20-F4: decoded c-record bodies, content-hash keyed (records are
/// immutable — no invalidation, compaction-safe), FIFO-bounded. Absorbs the
/// sequential 128 KiB FUSE reads through one 1 MiB chunk: without it each
/// FUSE read re-reads the whole compressed record and re-decodes (the 20-F3
/// readback finding, +14.8% on a cold bulk read).
struct DecodeCache {
    map: HashMap<Hash, std::sync::Arc<Vec<u8>>>,
    order: std::collections::VecDeque<Hash>,
    cap: usize,
}

impl DecodeCache {
    fn get(&mut self, h: &Hash) -> Option<std::sync::Arc<Vec<u8>>> {
        self.map.get(h).cloned()
    }

    fn insert(&mut self, h: Hash, body: Vec<u8>) {
        if self.map.contains_key(&h) {
            return;
        }
        while self.map.len() >= self.cap {
            let Some(victim) = self.order.pop_front() else { break };
            self.map.remove(&victim);
        }
        self.order.push_back(h);
        self.map.insert(h, std::sync::Arc::new(body));
    }
}

/// The 20-F4 cache bound: 32 decoded chunks ≈ 32 MiB per store — generous
/// for the sequential-read pattern it exists for (1–2 hot entries).
const DECODE_CACHE_CAP: usize = 32;

pub struct PackStore {
    root: PathBuf,
    /// None until init_layout completes.
    append: Mutex<Option<AppendState>>,
    read: RwLock<ReadState>,
    /// Phase 20: this store's records may use the compressed encoding
    /// (version "3\n"); set from the version file at open, from the
    /// AGENTVFS_STORE_ZSTD env at creation.
    compress: std::sync::atomic::AtomicBool,
    /// Phase 23: this store names chunked blobs by the manifest-body hash
    /// (version "4\n"/"5\n"); set from the version file at open, from the
    /// AGENTVFS_STORE_V4 env at creation.
    identity_v4: std::sync::atomic::AtomicBool,
    /// Phase 20-F4: decoded c-chunk bodies (bounded; see DecodeCache).
    decode_cache: Mutex<DecodeCache>,
}

fn lock_poisoned(name: &str) -> CasError {
    CasError::InvalidInput(format!("{name} lock poisoned"))
}

fn not_initialized() -> CasError {
    CasError::InvalidInput("pack store not initialized (init_layout) or opened read-only".into())
}

/// blake3(bytes)[..8] as u64 LE — the record checksum (spec: the store's
/// hash doubles as the record checksum; no new crate dependency).
fn checksum8(bytes: &[u8]) -> u64 {
    let digest = blake3::hash(bytes);
    let mut b = [0u8; 8];
    b.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(b)
}

/// The two mode axes recorded in the pack `version` file: the record
/// encoding (Phase 20 compression) and the chunked-blob content identity
/// (Phase 23 v4). One store, one mode — chosen at creation, read at open,
/// never a per-open flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackMode {
    /// Records may use the seekable-compressed encoding (c-tags).
    pub compress: bool,
    /// Chunked blobs are named by the manifest-body hash (v4 identity).
    pub identity_v4: bool,
}

/// Phase 20/23: parse the store `version` file — Some(mode) for a supported
/// pack layout, None for anything else (callers format the not-a-pack-store
/// error with the root path they have; an unknown version is how old
/// binaries refuse newer stores — fail closed).
fn version_mode(content: &[u8]) -> Option<PackMode> {
    match content {
        b"2\n" => Some(PackMode { compress: false, identity_v4: false }),
        b"3\n" => Some(PackMode { compress: true, identity_v4: false }),
        b"4\n" => Some(PackMode { compress: false, identity_v4: true }),
        b"5\n" => Some(PackMode { compress: true, identity_v4: true }),
        _ => None,
    }
}

pub(crate) fn encode_data_record(tag: &[u8], body: &[u8]) -> Result<Vec<u8>> {
    if tag.len() > u8::MAX as usize {
        return Err(CasError::InvalidInput("object tag exceeds u8 length".into()));
    }
    let payload_len = 1 + tag.len() + body.len();
    if payload_len > u32::MAX as usize {
        return Err(CasError::InvalidInput(
            "object too large for a pack record".into(),
        ));
    }
    let mut rec = Vec::with_capacity(DATA_RECORD_OVERHEAD as usize + payload_len);
    rec.extend_from_slice(RECORD_MAGIC);
    rec.extend_from_slice(&(payload_len as u32).to_le_bytes());
    rec.push(tag.len() as u8);
    rec.extend_from_slice(tag);
    rec.extend_from_slice(body);
    let c = checksum8(&rec);
    rec.extend_from_slice(&c.to_le_bytes());
    Ok(rec)
}

fn encode_meta_envelope(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut rec = Vec::with_capacity(META_ENVELOPE_OVERHEAD as usize + payload.len());
    rec.push(kind);
    rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    rec.extend_from_slice(payload);
    let c = checksum8(&rec);
    rec.extend_from_slice(&c.to_le_bytes());
    rec
}

fn encode_index_record(hash: &Hash, offset: u64, record_len: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(INDEX_PAYLOAD_LEN);
    p.extend_from_slice(&hash.0);
    p.extend_from_slice(&offset.to_le_bytes());
    p.extend_from_slice(&record_len.to_le_bytes());
    encode_meta_envelope(META_KIND_INDEX, &p)
}

fn encode_head_record(name: &str, root: &Hash, seqno: u64, data_sync_offset: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(2 + name.len() + 32 + 8 + 8);
    p.extend_from_slice(&(name.len() as u16).to_le_bytes());
    p.extend_from_slice(name.as_bytes());
    p.extend_from_slice(&root.0);
    p.extend_from_slice(&seqno.to_le_bytes());
    p.extend_from_slice(&data_sync_offset.to_le_bytes());
    encode_meta_envelope(META_KIND_HEAD, &p)
}

enum MetaRecord {
    Index {
        hash: Hash,
        offset: u64,
        record_len: u64,
    },
    Head {
        name: String,
        root: Hash,
        seqno: u64,
        data_sync_offset: u64,
    },
    /// Phase 9a: hash → (offset, len) in mem.pack. The FS recovery keeps
    /// these in the meta prefix (position-advancing) but never indexes them;
    /// MemStore re-harvests them against mem.pack's own scanned extent.
    IndexMem {
        hash: Hash,
        offset: u64,
        record_len: u64,
    },
}

/// Parse the envelope at `pos`. Ok(Some) = valid record and its total length;
/// Ok(None) = torn or garbage tail (stop the prefix scan here); Err = io
/// failure (not a crash signature — propagated).
fn parse_meta_envelope(
    file: &std::fs::File,
    pos: u64,
    file_len: u64,
) -> Result<Option<(MetaRecord, u64)>> {
    if pos + 5 > file_len {
        return Ok(None);
    }
    let mut hdr = [0u8; 5];
    file.read_exact_at(&mut hdr, pos)?;
    let kind = hdr[0];
    if kind != META_KIND_INDEX && kind != META_KIND_HEAD && kind != META_KIND_INDEX_MEM {
        return Ok(None);
    }
    let payload_len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as u64;
    if payload_len > MAX_META_PAYLOAD {
        return Ok(None);
    }
    let total = META_ENVELOPE_OVERHEAD + payload_len;
    if pos + total > file_len {
        return Ok(None);
    }
    let mut rest = vec![0u8; (payload_len + 8) as usize];
    file.read_exact_at(&mut rest, pos + 5)?;
    let (payload, cksum) = rest.split_at(payload_len as usize);
    let mut h = blake3::Hasher::new();
    h.update(&hdr);
    h.update(payload);
    if h.finalize().as_bytes()[..8] != cksum[..] {
        return Ok(None);
    }
    let rec = match kind {
        k if k == META_KIND_INDEX || k == META_KIND_INDEX_MEM => {
            if payload.len() != INDEX_PAYLOAD_LEN {
                return Ok(None);
            }
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&payload[..32]);
            let offset = u64::from_le_bytes(payload[32..40].try_into().map_err(|_| {
                CasError::Corrupt("meta index record: offset field".into())
            })?);
            let record_len = u64::from_le_bytes(payload[40..48].try_into().map_err(|_| {
                CasError::Corrupt("meta index record: record_len field".into())
            })?);
            if k == META_KIND_INDEX_MEM {
                MetaRecord::IndexMem {
                    hash: Hash(hash),
                    offset,
                    record_len,
                }
            } else {
                MetaRecord::Index {
                    hash: Hash(hash),
                    offset,
                    record_len,
                }
            }
        }
        _ => {
            // Head: name_len u16 ‖ name ‖ root(32) ‖ seqno(8) ‖ dso(8).
            if payload.len() < 2 + 32 + 8 + 8 {
                return Ok(None);
            }
            let name_len = u16::from_le_bytes([payload[0], payload[1]]) as usize;
            if payload.len() != 2 + name_len + 32 + 8 + 8 {
                return Ok(None);
            }
            let name = match std::str::from_utf8(&payload[2..2 + name_len]) {
                Ok(n) => n.to_string(),
                Err(_) => return Ok(None),
            };
            let base = 2 + name_len;
            let mut root = [0u8; 32];
            root.copy_from_slice(&payload[base..base + 32]);
            let seqno = u64::from_le_bytes(
                payload[base + 32..base + 40]
                    .try_into()
                    .map_err(|_| CasError::Corrupt("meta head record: seqno field".into()))?,
            );
            let data_sync_offset = u64::from_le_bytes(
                payload[base + 40..base + 48]
                    .try_into()
                    .map_err(|_| CasError::Corrupt("meta head record: data_sync_offset".into()))?,
            );
            MetaRecord::Head {
                name,
                root: Hash(root),
                seqno,
                data_sync_offset,
            }
        }
    };
    Ok(Some((rec, total)))
}

/// Validate framing + checksum of the data record at `pos`; returns its total
/// length. Ok(None) = incomplete/invalid record (torn tail or garbage);
/// Err = io failure.
fn scan_data_record(file: &std::fs::File, pos: u64, file_len: u64) -> Result<Option<u64>> {
    if pos + 8 > file_len {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    file.read_exact_at(&mut hdr, pos)?;
    if hdr[..4] != RECORD_MAGIC[..] {
        return Ok(None);
    }
    let payload_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    let total = DATA_RECORD_OVERHEAD + payload_len;
    if pos + total > file_len {
        return Ok(None);
    }
    // Stream-hash the record bytes [pos, pos + 8 + payload_len).
    let mut h = blake3::Hasher::new();
    let mut remaining = 8 + payload_len;
    let mut off = pos;
    let mut chunk = [0u8; SCAN_CHUNK];
    while remaining > 0 {
        let n = remaining.min(SCAN_CHUNK as u64) as usize;
        file.read_exact_at(&mut chunk[..n], off)?;
        h.update(&chunk[..n]);
        off += n as u64;
        remaining -= n as u64;
    }
    let mut expected = [0u8; 8];
    file.read_exact_at(&mut expected, pos + 8 + payload_len)?;
    if h.finalize().as_bytes()[..8] != expected[..] {
        return Ok(None);
    }
    Ok(Some(total))
}

struct RecoveredState {
    index: HashMap<Hash, IndexEntry>,
    heads: BTreeMap<String, HeadState>,
    /// The head anchor (last Head's data_sync_offset) at `meta_len`.
    d0: u64,
    data_len: u64,
    meta_len: u64,
}

/// A trusted prefix adopted from a valid snapshot: meta.log envelopes
/// before `meta_len` and data.pack records before `data_len` are not
/// re-parsed; the scan state starts from the snapshotted index/heads.
struct TrustedBase {
    d0: u64,
    data_len: u64,
    meta_len: u64,
    index: HashMap<Hash, IndexEntry>,
    heads: BTreeMap<String, HeadState>,
}

/// Open-path recovery (spec: Recovery). Both files' magics are already
/// validated by the caller. Truncates both files to the consistent prefix.
fn recover(data: &std::fs::File, meta: &std::fs::File, base: Option<TrustedBase>) -> Result<RecoveredState> {
    let recovered = scan_consistent_prefix_from(data, meta, base)?;
    // Truncate crash garbage. The removed bytes were never fsynced, so no
    // fsync is owed here; the next checkpoint covers the kept prefix.
    data.set_len(recovered.data_len)?;
    meta.set_len(recovered.meta_len)?;
    Ok(recovered)
}

/// The scan half of recovery, shared with the read-only open: both files are
/// scanned to their last consistent prefix exactly as `recover` does, but
/// nothing is truncated (a read-only opener cannot, and must not: the file
/// may be another live store's append target). Returns the recovered
/// index/heads and the trusted extents. `base` is an adopted snapshot
/// prefix: the tail past its extents gets exactly the full scan's
/// envelope/record validation — same parsers, same prefix rules — only
/// starting mid-stream.
fn scan_consistent_prefix_from(
    data: &std::fs::File,
    meta: &std::fs::File,
    base: Option<TrustedBase>,
) -> Result<RecoveredState> {
    let data_file_len = data.metadata()?.len();
    let meta_file_len = meta.metadata()?.len();
    let TrustedBase {
        mut index,
        mut heads,
        d0: base_d0,
        data_len: base_data_len,
        meta_len: base_meta_len,
    } = base.unwrap_or(TrustedBase {
        d0: MAGIC_LEN,
        data_len: MAGIC_LEN,
        meta_len: MAGIC_LEN,
        index: HashMap::new(),
        heads: BTreeMap::new(),
    });

    // 1. Scan meta.log envelope-by-envelope from the trusted extent to the
    //    last record with a valid length+checksum; the first bad record
    //    stops the scan.
    let mut records: Vec<(u64, MetaRecord)> = Vec::new();
    let mut pos = base_meta_len;
    while let Some((rec, len)) = parse_meta_envelope(meta, pos, meta_file_len)? {
        pos += len;
        records.push((pos, rec));
    }

    // 2. The last Head in the scanned prefix anchors the trusted data
    //    extent D0: the tail's last Head wins, the snapshot's anchor
    //    otherwise (default: just the magic).
    let d0 = records
        .iter()
        .rev()
        .find_map(|(_, r)| match r {
            MetaRecord::Head {
                data_sync_offset, ..
            } => Some(*data_sync_offset),
            _ => None,
        })
        .unwrap_or(base_d0);

    // 3. Scan data.pack forward from the trusted extent. Records before D0
    //    are inside the fsynced region: corruption there means the ordering
    //    rule was violated by the storage stack -> Corrupt (refuse to open).
    //    From D0 on, the first incomplete or invalid record ends the prefix
    //    (extent D1). With an adopted snapshot the already-trusted prefix
    //    [MAGIC_LEN, base_data_len) is not re-read (see the module doc).
    let mut d1 = base_data_len;
    let mut p = base_data_len;
    while p < data_file_len {
        match scan_data_record(data, p, data_file_len)? {
            Some(len) => {
                p += len;
                d1 = p;
            }
            None => {
                if p < d0 {
                    return Err(CasError::Corrupt(format!(
                        "data.pack: invalid record at offset {p} inside the fsynced region (anchor {d0})"
                    )));
                }
                break;
            }
        }
    }
    if d1 < d0 {
        return Err(CasError::Corrupt(format!(
            "data.pack: extent {d1} is short of the fsynced anchor {d0}"
        )));
    }

    // 4. Keep the longest meta tail in which every Index record resolves
    //    within D1; Heads are position-independent (latest per name wins).
    let mut kept_end = base_meta_len;
    for (end, rec) in records {
        match rec {
            MetaRecord::Index {
                hash,
                offset,
                record_len,
            } => {
                let beyond = match offset.checked_add(record_len) {
                    Some(record_end) => record_end > d1,
                    None => true,
                };
                if beyond {
                    break;
                }
                index.insert(hash, IndexEntry { offset, record_len });
            }
            MetaRecord::Head {
                name, root, seqno, ..
            } => {
                heads.insert(name, HeadState { root, seqno });
            }
            // Phase 9a: IndexMem names a mem.pack extent, not a data.pack
            // one — it must not break the FS prefix (resolution is checked
            // by MemStore's own open against mem.pack's scanned extent), and
            // it must survive FS recovery-truncate so a live split's
            // durable index records are not lost.
            MetaRecord::IndexMem { .. } => {}
        }
        kept_end = end;
    }

    Ok(RecoveredState {
        index,
        heads,
        d0,
        data_len: d1,
        meta_len: kept_end,
    })
}

// -- the index snapshot cache (index.snap / index-mem.snap) -------------------

const INDEX_SNAP_MAGIC: &[u8; 8] = b"avpisnap";
const MEM_SNAP_MAGIC: &[u8; 8] = b"avpmsnap";
const SNAP_VERSION: u32 = 1;

fn snap_dev_ino(f: &std::fs::File) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    Ok((m.dev(), m.ino()))
}

fn snap_dev_ino_path(root: &Path, name: &str) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(root.join(name))?;
    Ok((m.dev(), m.ino()))
}

/// Serialize the FS snapshot: magic ‖ version ‖ the two pack files'
/// (dev, ino) identities ‖ d0 ‖ trusted data extent ‖ trusted meta extent ‖
/// heads ‖ the index (offset-sorted: deterministic bytes) ‖ checksum.
/// The checksum covers every preceding byte.
#[allow(clippy::too_many_arguments)]
fn encode_index_snap(
    data_dev: u64,
    data_ino: u64,
    meta_dev: u64,
    meta_ino: u64,
    d0: u64,
    data_len: u64,
    meta_len: u64,
    index: &HashMap<Hash, IndexEntry>,
    heads: &BTreeMap<String, HeadState>,
) -> Result<Vec<u8>> {
    let mut entries: Vec<(&Hash, &IndexEntry)> = index.iter().collect();
    entries.sort_by_key(|(_, e)| e.offset);
    let heads_len: usize = heads.keys().map(|n| 2 + n.len() + 40).sum();
    let mut b = Vec::with_capacity(8 + 4 + 7 * 8 + 4 + heads_len + 4 + 48 * entries.len() + 8);
    b.extend_from_slice(INDEX_SNAP_MAGIC);
    b.extend_from_slice(&SNAP_VERSION.to_le_bytes());
    for v in [data_dev, data_ino, meta_dev, meta_ino, d0, data_len, meta_len] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&(heads.len() as u32).to_le_bytes());
    for (name, h) in heads {
        if name.len() > u16::MAX as usize {
            return Err(CasError::InvalidInput("index.snap: head name too long".into()));
        }
        b.extend_from_slice(&(name.len() as u16).to_le_bytes());
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(&h.root.0);
        b.extend_from_slice(&h.seqno.to_le_bytes());
    }
    if entries.len() > u32::MAX as usize {
        return Err(CasError::InvalidInput("index.snap: index too large".into()));
    }
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (h, e) in entries {
        b.extend_from_slice(&h.0);
        b.extend_from_slice(&e.offset.to_le_bytes());
        b.extend_from_slice(&e.record_len.to_le_bytes());
    }
    let c = checksum8(&b);
    b.extend_from_slice(&c.to_le_bytes());
    Ok(b)
}

/// A strict little cursor for snapshot payloads: every length is checked
/// before it is trusted, and trailing bytes reject the file.
struct SnapCursor<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> SnapCursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.b.len() - self.pos < n {
            return None;
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// Bounded-index parse: a claimed count can never exceed what the
    /// remaining bytes could hold (a corrupt count must not trigger a
    /// huge pre-allocation).
    fn index_entries(&mut self, count: u32) -> Option<HashMap<Hash, IndexEntry>> {
        if count as usize > (self.b.len() - self.pos) / 48 {
            return None;
        }
        let mut index = HashMap::with_capacity(count as usize);
        for _ in 0..count {
            let mut h = [0u8; 32];
            h.copy_from_slice(self.take(32)?);
            let offset = self.u64()?;
            let record_len = self.u64()?;
            index.insert(Hash(h), IndexEntry { offset, record_len });
        }
        Some(index)
    }

    fn done(&self) -> bool {
        self.pos == self.b.len()
    }
}

/// Read a snapshot file and validate its framing: magic, version, and the
/// trailing checksum over every preceding byte. None on any deviation —
/// a missing or corrupt cache means a full scan, never an error.
fn read_snap_file(root: &Path, name: &str, magic: &[u8; 8]) -> Option<Vec<u8>> {
    let b = std::fs::read(root.join(name)).ok()?;
    if b.len() < 8 + 4 + 8 || b[..8] != magic[..] {
        return None;
    }
    let (payload, cksum) = b.split_at(b.len() - 8);
    if checksum8(payload).to_le_bytes() != cksum[..] {
        return None;
    }
    if u32::from_le_bytes(payload[8..12].try_into().ok()?) != SNAP_VERSION {
        return None;
    }
    Some(b)
}

/// Adopt the FS snapshot iff it parses, names these exact pack files
/// (dev+ino — a compact rename swap invalidates it), and both files still
/// reach its trusted extents (a recover-truncate below them invalidates
/// it). None of this mutates anything — the read-only open uses it too.
fn load_index_snap(root: &Path, data: &std::fs::File, meta: &std::fs::File) -> Option<TrustedBase> {
    let b = read_snap_file(root, INDEX_SNAP_FILE, INDEX_SNAP_MAGIC)?;
    let mut c = SnapCursor {
        b: &b[12..b.len() - 8],
        pos: 0,
    };
    let (data_dev, data_ino) = (c.u64()?, c.u64()?);
    let (meta_dev, meta_ino) = (c.u64()?, c.u64()?);
    let (d0, data_len, meta_len) = (c.u64()?, c.u64()?, c.u64()?);
    if d0 < MAGIC_LEN || data_len < MAGIC_LEN || meta_len < MAGIC_LEN || d0 > data_len {
        return None;
    }
    let head_count = c.u32()?;
    let mut heads = BTreeMap::new();
    for _ in 0..head_count {
        let name_len = c.u16()? as usize;
        let name = std::str::from_utf8(c.take(name_len)?).ok()?.to_string();
        let mut root = [0u8; 32];
        root.copy_from_slice(c.take(32)?);
        let seqno = c.u64()?;
        heads.insert(name, HeadState {
            root: Hash(root),
            seqno,
        });
    }
    let index_count = c.u32()?;
    let index = c.index_entries(index_count)?;
    if !c.done() {
        return None;
    }
    if snap_dev_ino(data).ok()? != (data_dev, data_ino) || snap_dev_ino(meta).ok()? != (meta_dev, meta_ino) {
        return None;
    }
    if data.metadata().ok()?.len() < data_len || meta.metadata().ok()?.len() < meta_len {
        return None;
    }
    Some(TrustedBase {
        d0,
        data_len,
        meta_len,
        index,
        heads,
    })
}

/// Persist a snapshot via tmp-file + rename, so a concurrent reader sees
/// the old or the new self-consistent file, never a torn one. Best-effort
/// at every call site: a lost or unwritable cache costs one full scan at
/// the next open, never correctness.
fn persist_snap_file(root: &Path, name: &str, body: &[u8]) -> Result<()> {
    let tmp = root.join(format!("{name}.tmp"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, root.join(name))?;
    Ok(())
}

/// The FS snapshot's persist choke points: the RW open's post-scan state,
/// write_ref's fsynced-prefix advance, and compact's rename swap.
fn persist_index_snap(
    root: &Path,
    d0: u64,
    data_len: u64,
    meta_len: u64,
    index: &HashMap<Hash, IndexEntry>,
    heads: &BTreeMap<String, HeadState>,
) -> Result<()> {
    let (data_dev, data_ino) = snap_dev_ino_path(root, DATA_PACK_FILE)?;
    let (meta_dev, meta_ino) = snap_dev_ino_path(root, META_LOG_FILE)?;
    let b = encode_index_snap(
        data_dev, data_ino, meta_dev, meta_ino, d0, data_len, meta_len, index, heads,
    )?;
    persist_snap_file(root, INDEX_SNAP_FILE, &b)
}

/// Parse the framing of the data record at `entry.offset`: returns
/// `(payload_len, tag)`. Validates the magic, the index-recorded length,
/// and the tag extent — the same rigor `open_blob` always applied.
fn read_record_header(file: &std::fs::File, entry: &IndexEntry) -> Result<(u64, Vec<u8>)> {
    if entry.record_len < DATA_RECORD_OVERHEAD + 1 {
        return Err(CasError::Corrupt("record header: short record".into()));
    }
    let payload_len = entry.record_len - DATA_RECORD_OVERHEAD;
    let mut hdr = [0u8; 9];
    file.read_exact_at(&mut hdr, entry.offset)
        .map_err(|e| CasError::Corrupt(format!("record header: short record: {e}")))?;
    if hdr[..4] != RECORD_MAGIC[..] {
        return Err(CasError::Corrupt(
            "record header: invalid record magic".into(),
        ));
    }
    if u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64 != payload_len {
        return Err(CasError::Corrupt(
            "record header: record length mismatch".into(),
        ));
    }
    let tag_len = hdr[8] as u64;
    if payload_len < 1 + tag_len {
        return Err(CasError::Corrupt("record header: truncated tag".into()));
    }
    let mut tag = vec![0u8; tag_len as usize];
    file.read_exact_at(&mut tag, entry.offset + 9)
        .map_err(|e| CasError::Corrupt(format!("record header: short record: {e}")))?;
    Ok((payload_len, tag))
}

/// Read and validate the (tag_len ‖ tag ‖ body) payload of the record
/// described by `entry`; returns the body. Tag and lengths are checked with
/// the same rigor as the directory backend (which checks the tag, not the
/// hash); record checksums are verified at open, not per read.
fn read_object_from(
    file: &std::fs::File,
    entry: &IndexEntry,
    tag: &[u8],
    hash: &Hash,
) -> Result<Vec<u8>> {
    let hex = hash_to_hex(hash);
    if entry.record_len < DATA_RECORD_OVERHEAD + 1 {
        return Err(CasError::Corrupt(format!("read object {hex}: short record")));
    }
    let payload_len = entry.record_len - DATA_RECORD_OVERHEAD;
    let mut payload = vec![0u8; payload_len as usize];
    file.read_exact_at(&mut payload, entry.offset + 8)
        .map_err(|e| CasError::Corrupt(format!("read object {hex}: short record: {e}")))?;
    let tag_len = payload[0] as usize;
    if payload.len() < 1 + tag_len {
        return Err(CasError::Corrupt(format!(
            "read object {hex}: truncated tag"
        )));
    }
    let stored_tag = &payload[1..1 + tag_len];
    if stored_tag == tag {
        return Ok(payload[1 + tag_len..].to_vec());
    }
    // Phase 20: a c-record transparently decodes to its plaintext object.
    if crate::compress::plain_tag(stored_tag) == Some(tag) {
        return crate::compress::decode(&payload[1 + tag_len..]);
    }
    Err(CasError::Corrupt(format!(
        "read object {hex}: invalid type tag"
    )))
}

impl PackStore {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            append: Mutex::new(None),
            read: RwLock::new(ReadState {
                index: HashMap::new(),
                heads: BTreeMap::new(),
                data: None,
            }),
            compress: std::sync::atomic::AtomicBool::new(false),
            identity_v4: std::sync::atomic::AtomicBool::new(false),
            decode_cache: Mutex::new(DecodeCache {
                map: HashMap::new(),
                order: std::collections::VecDeque::new(),
                cap: DECODE_CACHE_CAP,
            }),
        }
    }

    /// Phase 23: whether this store names chunked blobs by the
    /// manifest-body hash (the version-file property, "4\n"/"5\n").
    pub(crate) fn identity_v4(&self) -> bool {
        self.identity_v4.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Create (or validate) the pack layout and run open-path recovery.
    /// Idempotent: a second call on an initialized store is a no-op, matching
    /// the directory backend's re-init behavior.
    pub(crate) fn init_layout(&self) -> Result<()> {
        {
            let ap = self.append.lock().map_err(|_| lock_poisoned("pack append"))?;
            if ap.is_some() {
                return Ok(());
            }
        }
        std::fs::create_dir_all(&self.root)?;
        // version file: "2\n" = pack layout. A store root is exactly one
        // layout; a version file naming the directory layout is an error.
        let ver = self.root.join("version");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&ver)
        {
            Ok(mut f) => {
                // Phase 20/23: a NEW store opts into the compressed encoding
                // and/or the v4 chunk-list identity via env at creation; the
                // choice is a store property (recorded in the version file),
                // never a per-open flag.
                let compress = std::env::var_os("AGENTVFS_STORE_ZSTD").is_some();
                let v4 = std::env::var_os("AGENTVFS_STORE_V4").is_some();
                f.write_all(match (compress, v4) {
                    (false, false) => PACK_VERSION,
                    (true, false) => PACK_VERSION_COMPRESSED,
                    (false, true) => PACK_VERSION_V4,
                    (true, true) => PACK_VERSION_V4_COMPRESSED,
                })?;
                self.compress
                    .store(compress, std::sync::atomic::Ordering::Relaxed);
                self.identity_v4
                    .store(v4, std::sync::atomic::Ordering::Relaxed);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let content = std::fs::read(&ver)?;
                match version_mode(&content) {
                    Some(mode) => {
                        self.compress
                            .store(mode.compress, std::sync::atomic::Ordering::Relaxed);
                        self.identity_v4
                            .store(mode.identity_v4, std::sync::atomic::Ordering::Relaxed);
                    }
                    None => {
                        return Err(CasError::InvalidInput(format!(
                            "store root '{}' is not a pack-layout store (version: {})",
                            self.root.display(),
                            String::from_utf8_lossy(&content[..content.len().min(16)])
                        )))
                    }
                }
            }
            Err(e) => return Err(e.into()),
        }
        let data = self.open_or_create(DATA_PACK_FILE, DATA_FILE_MAGIC)?;
        let meta = self.open_or_create(META_LOG_FILE, META_FILE_MAGIC)?;
        let base = load_index_snap(&self.root, &data, &meta);
        let base_extents = base.as_ref().map(|b| (b.data_len, b.meta_len));
        let recovered = recover(&data, &meta, base)?;
        // Re-persist the cache only when the open moved state past the
        // adopted snapshot — a clean reopen rewrites nothing.
        if base_extents != Some((recovered.data_len, recovered.meta_len)) {
            let _ = persist_index_snap(
                &self.root,
                recovered.d0,
                recovered.data_len,
                recovered.meta_len,
                &recovered.index,
                &recovered.heads,
            );
        }
        let data_read = std::fs::OpenOptions::new()
            .read(true)
            .open(self.root.join(DATA_PACK_FILE))?;
        {
            let mut wr = self.read.write().map_err(|_| lock_poisoned("pack read-state"))?;
            wr.index = recovered.index;
            wr.heads = recovered.heads;
            wr.data = Some(data_read);
        }
        let mut ap = self.append.lock().map_err(|_| lock_poisoned("pack append"))?;
        *ap = Some(AppendState {
            data,
            meta,
            data_len: recovered.data_len,
            meta_len: recovered.meta_len,
        });
        Ok(())
    }

    /// Phase 6: open an EXISTING pack store read-only — the lower layer of a
    /// forked child's layered store (spec: Layered store). No `create_dir_all`,
    /// no append-mode handles, no recovery-truncate: the index and heads are
    /// built by scanning to the meta.log prefix exactly like `init_layout`'s
    /// recovery, but the files are never modified (the store may be another
    /// live single-writer store's append target; append-only means the
    /// offsets frozen into this snapshot never move). Every mutating call on
    /// the returned store fails `not_initialized`. A missing store, a bad
    /// version/magic, or corruption inside the fsynced region fails the open.
    pub(crate) fn open_read_only(root: &Path) -> Result<PackStore> {
        let store = PackStore::new(root);
        store.init_layout_read_only()?;
        Ok(store)
    }

    /// The read-only half of `init_layout` (see `open_read_only`): validate
    /// the layout, scan to the consistent prefix, install the read state.
    /// The append state stays `None` forever.
    fn init_layout_read_only(&self) -> Result<()> {
        // No create_dir_all, no create: every file must already exist.
        let content = std::fs::read(self.root.join("version"))?;
        match version_mode(&content) {
            Some(mode) => {
                self.compress
                    .store(mode.compress, std::sync::atomic::Ordering::Relaxed);
                self.identity_v4
                    .store(mode.identity_v4, std::sync::atomic::Ordering::Relaxed);
            }
            None => {
                return Err(CasError::InvalidInput(format!(
                    "store root '{}' is not a pack-layout store (version: {})",
                    self.root.display(),
                    String::from_utf8_lossy(&content[..content.len().min(16)])
                )))
            }
        }
        let data = self.open_existing_read_only(DATA_PACK_FILE, DATA_FILE_MAGIC)?;
        let meta = self.open_existing_read_only(META_LOG_FILE, META_FILE_MAGIC)?;
        // The scan half of recovery only: a torn tail simply ends the prefix
        // here (nothing is truncated away). A valid snapshot is adopted
        // (read-only opens never write or delete it) and the scan covers
        // just the tail past its extents.
        let base = load_index_snap(&self.root, &data, &meta);
        let recovered = scan_consistent_prefix_from(&data, &meta, base)?;
        let mut wr = self.read.write().map_err(|_| lock_poisoned("pack read-state"))?;
        wr.index = recovered.index;
        wr.heads = recovered.heads;
        wr.data = Some(data);
        Ok(())
    }

    /// Open an existing pack file read-only, validating its magic. Missing
    /// files and bad magic fail the open.
    fn open_existing_read_only(&self, name: &str, magic: &[u8; 8]) -> Result<std::fs::File> {
        let path = self.root.join(name);
        let f = std::fs::OpenOptions::new().read(true).open(&path)?;
        let mut buf = [0u8; MAGIC_LEN as usize];
        match f.read_exact_at(&mut buf, 0) {
            Ok(()) if &buf == magic => Ok(f),
            _ => Err(CasError::Corrupt(format!(
                "{}: bad magic (not a pack file)",
                path.display()
            ))),
        }
    }

    /// Open an existing pack file (validating its magic) or create it with
    /// the magic written. Opened read+append: appends go to the end, pread
    /// serves the recovery scan, set_len truncates crash garbage.
    fn open_or_create(&self, name: &str, magic: &[u8; 8]) -> Result<std::fs::File> {
        let path = self.root.join(name);
        match std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(magic)?;
                Ok(f)
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let f = std::fs::OpenOptions::new().read(true).append(true).open(&path)?;
                let mut buf = [0u8; MAGIC_LEN as usize];
                match f.read_exact_at(&mut buf, 0) {
                    Ok(()) if &buf == magic => Ok(f),
                    _ => Err(CasError::Corrupt(format!(
                        "{}: bad magic (not a pack file)",
                        path.display()
                    ))),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Append an object (spec: Write path). Caller holds the pending mutex,
    /// which serializes appends; `hash` is object_hash(tag, body).
    pub(crate) fn write_object(
        &self,
        tag: &[u8],
        body: &[u8],
        hash: &Hash,
        pending: &mut BTreeSet<Hash>,
    ) -> Result<()> {
        // Dedup hit: the adoption-equivalent — no append, no pending entry.
        {
            let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
            if rd.index.contains_key(hash) {
                return Ok(());
            }
        }
        // Phase 20: the dedup check runs BEFORE the encoding choice — the
        // index key is the plaintext hash, so a re-write of content the
        // store already holds (in either encoding) is a hit, never a
        // double-store.
        let record = if self.compress.load(std::sync::atomic::Ordering::Relaxed) {
            match crate::compress::maybe_encode(tag, body) {
                Some((ctag, cbody)) => encode_data_record(&ctag, &cbody)?,
                None => encode_data_record(tag, body)?,
            }
        } else {
            encode_data_record(tag, body)?
        };
        let record_len = record.len() as u64;
        let mut ap_lk = self.append.lock().map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;
        let offset = ap.data_len;
        let index_record = encode_index_record(hash, offset, record_len);
        // No fsync on either append — durability is deferred to checkpoint.
        if let Err(e) = ap.data.write_all(&record) {
            let _ = ap.data.set_len(offset); // roll back a partial append
            return Err(CasError::Io(e));
        }
        ap.data_len += record_len;
        let meta_before = ap.meta_len;
        if let Err(e) = ap.meta.write_all(&index_record) {
            let _ = ap.meta.set_len(meta_before);
            let _ = ap.data.set_len(offset);
            ap.data_len = offset;
            return Err(CasError::Io(e));
        }
        ap.meta_len += index_record.len() as u64;
        drop(ap_lk);
        let mut wr = self.read.write().map_err(|_| lock_poisoned("pack read-state"))?;
        wr.index.insert(*hash, IndexEntry { offset, record_len });
        pending.insert(*hash);
        Ok(())
    }

    pub(crate) fn read_object(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => *e,
            None => {
                // Verbatim prefix the C++ control plane matches on.
                return Err(CasError::Missing(format!(
                    "tree object missing: {}",
                    hash_to_hex(hash)
                )));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        read_object_from(file, &entry, tag, hash)
    }

    /// Header-validated blob view (spec: Reads). The returned handle carries
    /// a fresh read fd for data.pack and the record's payload start; callers
    /// seek to payload_offset and read payload_size bytes, the same
    /// discipline as the directory backend with payload_offset = 12.
    /// Phase 8.5: self-describing — a `b"bman"` record opens as a chunked
    /// handle (`chunks = Some`, payload_size = manifest total length) whose
    /// ranged reads map across chunk records (`pread_chunk`).
    pub(crate) fn open_blob(&self, hash: &Hash) -> Result<BlobHandle> {
        let hex = hash_to_hex(hash);
        let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => *e,
            None => {
                return Err(CasError::Missing(format!("tree object missing: {hex}")));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        let (payload_len, tag) = read_record_header(file, &entry)?;
        let body_offset = entry.offset + 9 + tag.len() as u64;
        match tag.as_slice() {
            b"cblob" => {
                // Phase 20: decode whole at open; the handle serves preads
                // from memory (no raw payload offset exists for a c-record).
                let body_len = payload_len - 1 - tag.len() as u64;
                let mut cbody = vec![0u8; body_len as usize];
                file.read_exact_at(&mut cbody, body_offset).map_err(|e| {
                    CasError::Corrupt(format!("open cblob view: short record: {e}"))
                })?;
                let mut plain = crate::compress::decode(&cbody)?;
                if plain.len() < 8 {
                    return Err(CasError::Corrupt("open cblob view: short body".into()));
                }
                let payload_size =
                    u64::from_le_bytes(plain[..8].try_into().map_err(|_| {
                        CasError::Corrupt("open cblob view: length field".into())
                    })?);
                if payload_size != plain.len() as u64 - 8 {
                    return Err(CasError::Corrupt(
                        "open cblob view: encoded size does not match object".into(),
                    ));
                }
                drop(rd);
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(self.root.join(DATA_PACK_FILE))?;
                Ok(BlobHandle {
                    file,
                    payload_size,
                    payload_offset: 0,
                    chunks: None,
                    decoded: Some(plain.split_off(8)),
                })
            }
            b"blob" => {
                // blob body = le64(len) ‖ payload: length field must fit.
                if payload_len < 1 + tag.len() as u64 + 8 {
                    return Err(CasError::Corrupt("open blob view: short body".into()));
                }
                let mut lb = [0u8; 8];
                file.read_exact_at(&mut lb, body_offset)
                    .map_err(|e| CasError::Corrupt(format!("open blob view: short record: {e}")))?;
                let payload_size = u64::from_le_bytes(lb);
                if payload_size != payload_len - 1 - tag.len() as u64 - 8 {
                    return Err(CasError::Corrupt(
                        "open blob view: encoded size does not match object".into(),
                    ));
                }
                let payload_offset = body_offset + 8;
                if payload_size > (i64::MAX as u64) - payload_offset {
                    return Err(CasError::Corrupt(
                        "open blob view: payload size overflows offset".into(),
                    ));
                }
                drop(rd);
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(self.root.join(DATA_PACK_FILE))?;
                Ok(BlobHandle {
                    file,
                    payload_size,
                    payload_offset,
                    chunks: None,
                    decoded: None,
                })
            }
            b"bman" => {
                // manifest body = le64(total_len) ‖ count u32 ‖ count × 32B.
                let body_len = payload_len - 1 - tag.len() as u64;
                if body_len < 12 {
                    return Err(CasError::Corrupt(
                        "open blob view: short manifest".into(),
                    ));
                }
                let mut mb = vec![0u8; body_len as usize];
                file.read_exact_at(&mut mb, body_offset)
                    .map_err(|e| CasError::Corrupt(format!("open blob view: short manifest: {e}")))?;
                let total_len = u64::from_le_bytes(
                    mb[..8]
                        .try_into()
                        .map_err(|_| CasError::Corrupt("open blob view: manifest length".into()))?,
                );
                let count = u32::from_le_bytes(
                    mb[8..12]
                        .try_into()
                        .map_err(|_| CasError::Corrupt("open blob view: manifest count".into()))?,
                ) as u64;
                let expected = manifest_chunk_count(total_len).map_err(|_| {
                    CasError::Corrupt("open blob view: manifest length".into())
                })?;
                if count != expected || body_len != 12 + count * 32 {
                    return Err(CasError::Corrupt(
                        "open blob view: encoded size does not match manifest".into(),
                    ));
                }
                let chunks = mb[12..]
                    .chunks_exact(32)
                    .map(|c| {
                        let mut h = [0u8; 32];
                        h.copy_from_slice(c);
                        Hash(h)
                    })
                    .collect();
                drop(rd);
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(self.root.join(DATA_PACK_FILE))?;
                Ok(BlobHandle {
                    file,
                    payload_size: total_len,
                    payload_offset: 0,
                    chunks: Some(chunks),
                    decoded: None,
                })
            }
            _ => Err(CasError::Corrupt(
                "open blob view: invalid type tag".into(),
            )),
        }
    }

    /// Ranged read within one chunk record (body = le64(len) ‖ bytes);
    /// returns the chunk's stored length. A range extending past the stored
    /// length is `Corrupt` (exact-read semantics).
    pub(crate) fn pread_chunk(&self, hash: &Hash, offset: u64, buf: &mut [u8]) -> Result<u64> {
        let hex = hash_to_hex(hash);
        let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => *e,
            None => {
                return Err(CasError::Missing(format!("tree object missing: {hex}")));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        let (payload_len, tag) = read_record_header(file, &entry)?;
        if tag == b"cchunk" {
            // Phase 20-F4: the decoded body is cached by content hash —
            // a hit is a memcpy, a miss decodes once. Content offsets shift
            // by 8 (the c-record encodes the chunk BODY: le64(len) ‖ bytes)
            // and the returned length excludes the prefix — the plain
            // path's contract.
            let body = {
                let mut cache = self.decode_cache.lock().map_err(|_| lock_poisoned("decode cache"))?;
                match cache.get(hash) {
                    Some(b) => b,
                    None => {
                        let body_len = payload_len - 1 - tag.len() as u64;
                        let body_offset = entry.offset + 9 + tag.len() as u64;
                        let mut cbody = vec![0u8; body_len as usize];
                        file.read_exact_at(&mut cbody, body_offset).map_err(|e| {
                            CasError::Corrupt(format!("pread cchunk {hex}: short record: {e}"))
                        })?;
                        let decoded = crate::compress::decode(&cbody)?;
                        cache.insert(*hash, decoded);
                        cache.get(hash).expect("just inserted")
                    }
                }
            };
            let content_len = body.len() as u64 - 8; // decode() guarantees ≥ header
            if offset + buf.len() as u64 > content_len {
                return Err(CasError::Corrupt(format!(
                    "pread chunk {hex}: range [{offset}, +{}) past stored length {content_len}",
                    buf.len()
                )));
            }
            let from = (offset + 8) as usize;
            buf.copy_from_slice(&body[from..from + buf.len()]);
            return Ok(content_len);
        }
        if tag != b"chunk" {
            return Err(CasError::Corrupt(format!(
                "pread chunk {hex}: invalid type tag"
            )));
        }
        if payload_len < 1 + tag.len() as u64 + 8 {
            return Err(CasError::Corrupt(format!("pread chunk {hex}: short body")));
        }
        let mut lb = [0u8; 8];
        let len_offset = entry.offset + 9 + tag.len() as u64;
        file.read_exact_at(&mut lb, len_offset)
            .map_err(|e| CasError::Corrupt(format!("pread chunk {hex}: short record: {e}")))?;
        let len = u64::from_le_bytes(lb);
        if len != payload_len - 1 - tag.len() as u64 - 8 {
            return Err(CasError::Corrupt(format!(
                "pread chunk {hex}: encoded size does not match record"
            )));
        }
        if offset + buf.len() as u64 > len {
            return Err(CasError::Corrupt(format!(
                "pread chunk {hex}: range [{offset}, +{}) past stored length {len}",
                buf.len()
            )));
        }
        file.read_exact_at(buf, len_offset + 8 + offset)
            .map_err(|e| CasError::Corrupt(format!("pread chunk {hex}: short record: {e}")))?;
        Ok(len)
    }

    /// The stored length of a chunk record.
    pub(crate) fn chunk_len(&self, hash: &Hash) -> Result<u64> {
        self.pread_chunk(hash, 0, &mut [])
    }

    /// The record's type tag (diagnostics: store_dump's orphan-chunk count).
    pub(crate) fn object_tag(&self, hash: &Hash) -> Result<Vec<u8>> {
        let hex = hash_to_hex(hash);
        let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => *e,
            None => {
                return Err(CasError::Missing(format!("tree object missing: {hex}")));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        let (_payload_len, tag) = read_record_header(file, &entry)?;
        // Phase 20: report the plaintext tag (diagnostics see blob/chunk,
        // not the storage encoding).
        Ok(match crate::compress::plain_tag(&tag) {
            Some(plain) => plain.to_vec(),
            None => tag,
        })
    }

    pub(crate) fn object_exists(&self, hash: &Hash) -> bool {
        match self.read.read() {
            Ok(rd) => rd.index.contains_key(hash),
            Err(_) => false,
        }
    }

    /// Diagnostics: the file that contains the object (spec: Dispatch).
    pub(crate) fn object_path(&self) -> PathBuf {
        self.root.join(DATA_PACK_FILE)
    }

    /// Iterate every object in the store in append order.
    pub(crate) fn for_each_object(&self, f: &mut dyn FnMut(&Hash)) -> Result<()> {
        let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
        let mut entries: Vec<(&Hash, &IndexEntry)> = rd.index.iter().collect();
        entries.sort_by_key(|(_, e)| e.offset);
        for (h, _) in entries {
            f(h);
        }
        Ok(())
    }

    /// Checkpoint (spec: the fsync ordering rule). Subset semantics
    /// preserved, whole-file cost: data.pack before meta.log, never the
    /// reverse; then erase exactly `hashes` from the pending set.
    pub(crate) fn fsync_pending(&self, hashes: &[Hash], pending: &mut BTreeSet<Hash>) -> Result<()> {
        let ap_lk = self.append.lock().map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_ref().ok_or_else(not_initialized)?;
        ap.data.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pack data file",
            ))
        })?;
        ap.meta.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pack metadata file",
            ))
        })?;
        drop(ap_lk);
        for h in hashes {
            pending.remove(h);
        }
        Ok(())
    }

    pub(crate) fn read_ref(&self, name: &str) -> Result<Option<Hash>> {
        let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
        Ok(rd.heads.get(name).map(|h| h.root))
    }

    pub(crate) fn list_refs(&self) -> Result<Vec<(String, Hash)>> {
        let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
        Ok(rd.heads.iter().map(|(n, h)| (n.clone(), h.root)).collect())
    }

    /// Append a Head record and fsync meta.log — a branch head is durable
    /// when this returns Ok, which is what makes rollback and fork O(1) and
    /// safe. Caller holds the pending mutex; the name is already validated.
    pub(crate) fn write_ref(&self, name: &str, root: &Hash, pending: &BTreeSet<Hash>) -> Result<()> {
        let mut ap_lk = self.append.lock().map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;
        // The ordering rule applies to refs too: if any object is pending,
        // fsync data.pack first so data_sync_offset names a fsynced extent.
        if !pending.is_empty() {
            ap.data.sync_data().map_err(|e| {
                CasError::Io(std::io::Error::new(
                    e.kind(),
                    "failed to fsync pack data file before ref update",
                ))
            })?;
        }
        let data_sync_offset = ap.data_len;
        let seqno = {
            let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
            rd.heads.get(name).map(|h| h.seqno).unwrap_or(0) + 1
        };
        let record = encode_head_record(name, root, seqno, data_sync_offset);
        let meta_before = ap.meta_len;
        if let Err(e) = ap.meta.write_all(&record) {
            let _ = ap.meta.set_len(meta_before);
            return Err(CasError::Io(e));
        }
        ap.meta_len += record.len() as u64;
        ap.meta.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pack metadata file for ref update",
            ))
        })?;
        // meta.log is shared with the memory-snapshot writer, whose
        // IndexMem flush appends between this store's own envelopes, so the
        // local append bookkeeping lags the real file. The index cache must
        // never carry a non-boundary extent — a later adopted open would
        // truncate meta.log to it, destroying fsynced envelopes — and every
        // writer appends whole envelopes per write(), so the file end is
        // always an envelope boundary: re-sync the bookkeeping to it.
        let meta_len = ap.meta.metadata().map_err(CasError::Io)?.len();
        ap.meta_len = meta_len;
        drop(ap_lk);
        let (index, heads) = {
            let mut wr = self.read.write().map_err(|_| lock_poisoned("pack read-state"))?;
            wr.heads.insert(name.to_string(), HeadState { root: *root, seqno });
            (wr.index.clone(), wr.heads.clone())
        };
        // The cache's persist choke point: the fsynced prefix just advanced
        // to (data_sync_offset, meta_len) with this Head as the anchor.
        // Best-effort — a lost snapshot costs one full scan at the next open.
        let _ = persist_index_snap(
            &self.root,
            data_sync_offset,
            data_sync_offset,
            meta_len,
            &index,
            &heads,
        );
        Ok(())
    }

    /// Mark-and-copy compaction (spec: GC = compaction). Offline and
    /// quiesced: caller holds the pending mutex and the pending set must be
    /// empty (run right after a checkpoint).
    ///
    /// Phase 9a: the memory half is carried across the swap — mem.pack's
    /// consistent prefix is copied verbatim (append-only, immutable
    /// offsets) and its IndexMem envelopes are replayed into the new
    /// meta.log, so memory snapshots survive compaction. A torn mem.pack
    /// tail is reclaimed by the prefix rule; complete records a crashed
    /// split never committed IndexMem envelopes for are carried as orphans
    /// (reachability-based reclaim — which snapshots the world still
    /// wants, a liveness policy — is the recorded future memory-aware GC).
    pub(crate) fn compact(&self, pending: &BTreeSet<Hash>) -> Result<()> {
        if !pending.is_empty() {
            return Err(CasError::InvalidInput(
                "compact requires an empty pending set (checkpoint first)".into(),
            ));
        }
        let mut ap_lk = self.append.lock().map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;

        // Snapshot the read state (index + heads + a dup of the read fd).
        let (index_snap, heads_snap, read_fd) = {
            let rd = self.read.read().map_err(|_| lock_poisoned("pack read-state"))?;
            let fd = rd
                .data
                .as_ref()
                .ok_or_else(not_initialized)?
                .try_clone()?;
            (rd.index.clone(), rd.heads.clone(), fd)
        };

        // Mark (same walk semantics as the C++ gc): roots are all Head root
        // hashes; walk trees following blob/tree/attrs hashes. A missing or
        // corrupt tree fails closed — nothing is collected.
        let mut marked: BTreeSet<Hash> = BTreeSet::new();
        let mut stack: Vec<Hash> = heads_snap.values().map(|h| h.root).collect();
        let mut seen_trees: BTreeSet<Hash> = BTreeSet::new();
        while let Some(t) = stack.pop() {
            if !seen_trees.insert(t) {
                continue;
            }
            marked.insert(t);
            let entry = match index_snap.get(&t) {
                Some(e) => *e,
                None => {
                    return Err(CasError::Missing(format!(
                        "tree object missing: {}",
                        hash_to_hex(&t)
                    )));
                }
            };
            let body = read_object_from(&read_fd, &entry, b"tree", &t)?;
            let entries = deserialize_tree_entries(&body).map_err(|_| {
                CasError::Corrupt(format!("mark: corrupt tree object: {}", hash_to_hex(&t)))
            })?;
            for (_name, e) in entries {
                if let Some(ah) = e.attrs {
                    if !ah.is_zero() {
                        marked.insert(ah);
                    }
                }
                match e.kind {
                    EntryKind::Tree => stack.push(e.hash),
                    EntryKind::Deleted => {}
                    _ => {
                        if !e.hash.is_zero() {
                            marked.insert(e.hash);
                        }
                    }
                }
            }
        }

        // Phase 8.5: extend the mark one level — a marked blob may be stored
        // as a manifest record whose chunk records are live exactly as long
        // as the manifest. Unreferenced chunks are reclaimed like
        // unreferenced blobs. A corrupt manifest fails closed, like a
        // corrupt tree.
        {
            let marked_snapshot: Vec<Hash> = marked.iter().copied().collect();
            for h in marked_snapshot {
                let entry = match index_snap.get(&h) {
                    Some(e) => *e,
                    None => continue, // named by a tree but absent (copy skips it too)
                };
                let (_payload_len, tag) = read_record_header(&read_fd, &entry)?;
                if tag != b"bman" {
                    continue;
                }
                let body = read_object_from(&read_fd, &entry, b"bman", &h)?;
                if body.len() < 12 {
                    return Err(CasError::Corrupt(format!(
                        "mark: short manifest: {}",
                        hash_to_hex(&h)
                    )));
                }
                let count = u32::from_le_bytes(body[8..12].try_into().map_err(|_| {
                    CasError::Corrupt("mark: manifest count field".into())
                })?) as usize;
                if body.len() != 12 + count * 32 {
                    return Err(CasError::Corrupt(format!(
                        "mark: corrupt manifest: {}",
                        hash_to_hex(&h)
                    )));
                }
                for c in body[12..].chunks_exact(32) {
                    let mut ch = [0u8; 32];
                    ch.copy_from_slice(c);
                    marked.insert(Hash(ch));
                }
            }
        }

        // Copy reachable objects, in original append order, to fresh files
        // with fresh offsets and fresh index records.
        let mut reachable: Vec<(Hash, IndexEntry)> = index_snap
            .iter()
            .filter(|(h, _)| marked.contains(*h))
            .map(|(h, e)| (*h, *e))
            .collect();
        reachable.sort_by_key(|(_, e)| e.offset);

        let data_new_path = self.root.join("data.pack.new");
        let meta_new_path = self.root.join("meta.log.new");
        let mut data_new = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&data_new_path)?;
        let mut meta_new = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&meta_new_path)?;
        data_new.write_all(DATA_FILE_MAGIC)?;
        meta_new.write_all(META_FILE_MAGIC)?;
        let mut new_index: HashMap<Hash, IndexEntry> = HashMap::new();
        let mut data_len = MAGIC_LEN;
        let mut meta_len = MAGIC_LEN;
        for (h, entry) in reachable {
            let mut buf = vec![0u8; entry.record_len as usize];
            read_fd.read_exact_at(&mut buf, entry.offset)?;
            data_new.write_all(&buf)?;
            let index_record = encode_index_record(&h, data_len, entry.record_len);
            meta_new.write_all(&index_record)?;
            new_index.insert(
                h,
                IndexEntry {
                    offset: data_len,
                    record_len: entry.record_len,
                },
            );
            data_len += entry.record_len;
            meta_len += index_record.len() as u64;
        }
        // Phase 9a: carry the memory half across the swap. mem.pack is
        // append-only with immutable offsets, so copying its consistent
        // prefix verbatim keeps every harvested IndexMem envelope valid;
        // the envelopes are replayed into meta_new (before the heads, like
        // the object index records).
        let mem_new_path = self.root.join("mem.pack.new");
        let mut mem_copied = false;
        if let Ok(mem_old) = std::fs::OpenOptions::new()
            .read(true)
            .open(self.root.join(MEM_PACK_FILE))
        {
            let mem_file_len = mem_old.metadata()?.len();
            let mut mem_len = MAGIC_LEN;
            while mem_len < mem_file_len {
                match scan_data_record(&mem_old, mem_len, mem_file_len)? {
                    Some(len) => mem_len += len,
                    None => break,
                }
            }
            if mem_len > MAGIC_LEN {
                // Harvest IndexMem envelopes resolving within the copied
                // prefix from the CURRENT meta.log (the append handle's
                // pread view; compact is quiesced, so it is complete).
                let meta_file_len = ap.meta.metadata()?.len();
                let mut pos = MAGIC_LEN;
                while let Some((rec, len)) = parse_meta_envelope(&ap.meta, pos, meta_file_len)? {
                    pos += len;
                    if let MetaRecord::IndexMem {
                        hash,
                        offset,
                        record_len,
                    } = rec
                    {
                        let beyond = match offset.checked_add(record_len) {
                            Some(record_end) => record_end > mem_len,
                            None => true,
                        };
                        if beyond {
                            continue;
                        }
                        let env = encode_index_mem_record(&hash, offset, record_len);
                        meta_new.write_all(&env)?;
                        meta_len += env.len() as u64;
                    }
                }
                // Copy the consistent prefix verbatim, in bounded reads.
                let mut mem_new = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&mem_new_path)?;
                let mut off = 0u64;
                let mut buf = vec![0u8; SCAN_CHUNK];
                while off < mem_len {
                    let n = (mem_len - off).min(SCAN_CHUNK as u64) as usize;
                    mem_old.read_exact_at(&mut buf[..n], off)?;
                    mem_new.write_all(&buf[..n])?;
                    off += n as u64;
                }
                mem_new.sync_data()?;
                drop(mem_new);
                mem_copied = true;
            }
        }

        // Heads replayed last; their data_sync_offset is the full new data
        // extent, which the fsync below (data before metadata) makes true.
        for (name, head) in &heads_snap {
            let record = encode_head_record(name, &head.root, head.seqno, data_len);
            meta_new.write_all(&record)?;
            meta_len += record.len() as u64;
        }
        data_new.sync_data()?;
        meta_new.sync_data()?;
        drop(data_new);
        drop(meta_new);

        // Rename swap, then fsync the root dir so the renames are durable.
        std::fs::rename(&data_new_path, self.root.join(DATA_PACK_FILE))?;
        std::fs::rename(&meta_new_path, self.root.join(META_LOG_FILE))?;
        if mem_copied {
            std::fs::rename(&mem_new_path, self.root.join(MEM_PACK_FILE))?;
        }
        let dir = std::fs::File::open(&self.root)?;
        dir.sync_all()?;

        // Rebuild: swap the append handles (the old fds point at unlinked
        // inodes) and the read state atomically under the write lock. The
        // rename swap changed the pack files' inodes, invalidating any
        // prior index.snap by identity — persist the compacted state as the
        // new cache (replayed Heads all carry dso = the new data extent).
        let data_append = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.root.join(DATA_PACK_FILE))?;
        let meta_append = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.root.join(META_LOG_FILE))?;
        let data_read = std::fs::OpenOptions::new()
            .read(true)
            .open(self.root.join(DATA_PACK_FILE))?;
        let snap_d0 = if heads_snap.is_empty() { MAGIC_LEN } else { data_len };
        let _ = persist_index_snap(&self.root, snap_d0, data_len, meta_len, &new_index, &heads_snap);
        {
            let mut wr = self.read.write().map_err(|_| lock_poisoned("pack read-state"))?;
            wr.index = new_index;
            wr.heads = heads_snap;
            wr.data = Some(data_read);
        }
        *ap = AppendState {
            data: data_append,
            meta: meta_append,
            data_len,
            meta_len,
        };
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Phase 9a: memory snapshots (mem.pack)
// ---------------------------------------------------------------------------

fn encode_index_mem_record(hash: &Hash, offset: u64, record_len: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(INDEX_PAYLOAD_LEN);
    p.extend_from_slice(&hash.0);
    p.extend_from_slice(&offset.to_le_bytes());
    p.extend_from_slice(&record_len.to_le_bytes());
    encode_meta_envelope(META_KIND_INDEX_MEM, &p)
}

/// Open `root/name` read+append, creating it with the magic written (or
/// validating the existing magic). Never truncates — the live-store rule.
fn open_pack_append(root: &Path, name: &str, magic: &[u8; 8]) -> Result<std::fs::File> {
    let path = root.join(name);
    match std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            f.write_all(magic)?;
            Ok(f)
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let f = std::fs::OpenOptions::new().read(true).append(true).open(&path)?;
            let mut buf = [0u8; MAGIC_LEN as usize];
            match f.read_exact_at(&mut buf, 0) {
                Ok(()) if &buf == magic => Ok(f),
                _ => Err(CasError::Corrupt(format!(
                    "{}: bad magic (not a pack file)",
                    path.display()
                ))),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// The mem half's snapshot payload: magic ‖ version ‖ mem.pack and
/// meta.log (dev, ino) identities ‖ trusted mem extent ‖ meta.log harvest
/// position ‖ the mem index (offset-sorted) ‖ checksum over every
/// preceding byte. No heads/d0 — mem.pack has no fsynced-anchor records.
fn encode_mem_snap(
    mem_dev: u64,
    mem_ino: u64,
    meta_dev: u64,
    meta_ino: u64,
    mem_len: u64,
    meta_end: u64,
    index: &HashMap<Hash, IndexEntry>,
) -> Result<Vec<u8>> {
    let mut entries: Vec<(&Hash, &IndexEntry)> = index.iter().collect();
    entries.sort_by_key(|(_, e)| e.offset);
    if entries.len() > u32::MAX as usize {
        return Err(CasError::InvalidInput("index-mem.snap: index too large".into()));
    }
    let mut b = Vec::with_capacity(8 + 4 + 6 * 8 + 4 + 48 * entries.len() + 8);
    b.extend_from_slice(MEM_SNAP_MAGIC);
    b.extend_from_slice(&SNAP_VERSION.to_le_bytes());
    for v in [mem_dev, mem_ino, meta_dev, meta_ino, mem_len, meta_end] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (h, e) in entries {
        b.extend_from_slice(&h.0);
        b.extend_from_slice(&e.offset.to_le_bytes());
        b.extend_from_slice(&e.record_len.to_le_bytes());
    }
    let c = checksum8(&b);
    b.extend_from_slice(&c.to_le_bytes());
    Ok(b)
}

/// The mem snapshot's adoption rule, mirroring load_index_snap: parse +
/// checksum + version, the same mem.pack/meta.log identities (a compact
/// rename swap invalidates), and both files still reaching the snapshotted
/// positions (a recover-truncate below them invalidates).
fn load_mem_snap(
    root: &Path,
    mem: &std::fs::File,
    meta: &std::fs::File,
) -> Option<(u64, u64, HashMap<Hash, IndexEntry>)> {
    let b = read_snap_file(root, MEM_SNAP_FILE, MEM_SNAP_MAGIC)?;
    let mut c = SnapCursor {
        b: &b[12..b.len() - 8],
        pos: 0,
    };
    let (mem_dev, mem_ino) = (c.u64()?, c.u64()?);
    let (meta_dev, meta_ino) = (c.u64()?, c.u64()?);
    let (mem_len, meta_end) = (c.u64()?, c.u64()?);
    if mem_len < MAGIC_LEN || meta_end < MAGIC_LEN {
        return None;
    }
    let index_count = c.u32()?;
    let index = c.index_entries(index_count)?;
    if !c.done() {
        return None;
    }
    if snap_dev_ino(mem).ok()? != (mem_dev, mem_ino) || snap_dev_ino(meta).ok()? != (meta_dev, meta_ino) {
        return None;
    }
    if mem.metadata().ok()?.len() < mem_len || meta.metadata().ok()?.len() < meta_end {
        return None;
    }
    Some((mem_len, meta_end, index))
}

/// p65: the mem snapshot's persist cadence. A full rewrite at every commit
/// taxed each checkpoint ∝ STORE size (the 29 GB gate store's snap is 272
/// MB, re-serialized + rewritten for as little as one appended record), so
/// the rewrite is amortized two ways. At or below MEM_SNAP_SMALL_INDEX
/// entries the snap is ~2.6 MB at most — cheaper to rewrite per commit
/// than the open-time tail rescan a skipped persist buys back, so small
/// stores keep the every-commit cadence. Past it, commit rewrites only
/// once the meta.log delta past the on-disk snap's recorded coverage
/// reaches MEM_SNAP_PERSIST_LAG.
///
/// Envelopes are 61 B each, so 16 MiB of lag ≈ 275k appended records —
/// ≈1.1 GiB of mem.pack tail the next open re-scans, balanced against a
/// store-sized rewrite. The lag is measured from the snap's own recorded
/// meta_end, so it accumulates ACROSS processes (one commit per memsnap
/// invocation). Durability is unchanged: every commit still fsyncs its
/// IndexMem envelopes, and the open's tail harvest replays whatever the
/// snap does not cover — a crash between commits recovers through that
/// rescan, never through the cache.
const MEM_SNAP_SMALL_INDEX: usize = 65_536;
const MEM_SNAP_PERSIST_LAG: u64 = 16 * 1024 * 1024;

/// The commit-side persist decision (the cadence above). `snap_meta_end`
/// is the ON-DISK snap's coverage — MAGIC_LEN when no snap was adopted at
/// open, so a snap-less store past the lag re-establishes the cache at its
/// first commit.
fn mem_snap_persist_due(index_len: usize, snap_meta_end: u64, meta_end: u64) -> bool {
    index_len <= MEM_SNAP_SMALL_INDEX
        || meta_end.saturating_sub(snap_meta_end) >= MEM_SNAP_PERSIST_LAG
}

/// Persist the mem snapshot from commit, gated on mem_snap_persist_due
/// (the fsynced-prefix advance of the mem half, amortized). Best-effort
/// like the FS half's.
fn persist_mem_snap(
    root: &Path,
    mem_len: u64,
    meta_end: u64,
    index: &HashMap<Hash, IndexEntry>,
) -> Result<()> {
    let (mem_dev, mem_ino) = snap_dev_ino_path(root, MEM_PACK_FILE)?;
    let (meta_dev, meta_ino) = snap_dev_ino_path(root, META_LOG_FILE)?;
    let b = encode_mem_snap(mem_dev, mem_ino, meta_dev, meta_ino, mem_len, meta_end, index)?;
    persist_snap_file(root, MEM_SNAP_FILE, &b)
}

/// Phase 9a: the mem.pack half of a store — writer/reader for CAS-shaped
/// memory snapshots. Opens the store WITHOUT truncating anything: the FS
/// daemon may be live and appending to data.pack/meta.log, so a torn tail
/// simply ends the scan prefix here (the same discipline `open_read_only`
/// applies to the FS half). mem.pack has a single writer (this tool);
/// meta.log is shared with the daemon, so buffered IndexMem envelopes are
/// flushed one envelope per write() on O_APPEND — the interleave discipline
/// the FS writer already relies on.
pub struct MemStore {
    root: PathBuf,
    mem: std::fs::File,
    mem_len: u64,
    meta: std::fs::File,
    data: Option<std::fs::File>,
    /// p65: the live index behind a shared lock — the split's hasher
    /// threads read-lock it per dedup lookup (shared_index) while the
    /// writer thread's append path is the only writer (a write lock around
    /// the insert alone). Replaces the p64 full key-set clone, which cost a
    /// store-sized copy per split (~224 MB at the 29 GB gate store).
    index: Arc<RwLock<HashMap<Hash, IndexEntry>>>,
    pending: Vec<Vec<u8>>,
    /// The ON-DISK mem snapshot's recorded meta.log coverage, as adopted at
    /// open (MAGIC_LEN when no snap was adopted). The persist cadence's lag
    /// baseline; advanced only by a successful persist.
    snap_meta_end: u64,
    /// Phase 20: mirror of the store's version-file compression flag —
    /// page-chunk records encode compressed when set.
    compress: bool,
}

impl MemStore {
    /// Open the mem half of an existing pack store. The version file must
    /// name the pack layout; mem.pack is created lazily; meta.log is opened
    /// (created with magic if the store was never initialized); data.pack is
    /// opened when present, only for the closing fsync. The index is
    /// harvested from IndexMem envelopes resolving within mem.pack's own
    /// scanned consistent prefix — a valid index-mem.snap supplies the
    /// prefix state, and the scan/harvest covers only the tail past it.
    pub fn open(root: &Path) -> Result<MemStore> {
        let content = std::fs::read(root.join("version"))?;
        // The mem half only consumes the compression axis — the v4 identity
        // is a tree-entry naming rule and mem records carry no tree entries.
        let compress = match version_mode(&content) {
            Some(mode) => mode.compress,
            None => {
                return Err(CasError::InvalidInput(format!(
                    "store root '{}' is not a pack-layout store (version: {})",
                    root.display(),
                    String::from_utf8_lossy(&content[..content.len().min(16)])
                )))
            }
        };
        let mem = open_pack_append(root, MEM_PACK_FILE, MEM_FILE_MAGIC)?;
        let meta = open_pack_append(root, META_LOG_FILE, META_FILE_MAGIC)?;
        let data = std::fs::OpenOptions::new()
            .read(true)
            .open(root.join(DATA_PACK_FILE))
            .ok();

        let (mut mem_len, mut pos, mut index, snap_meta_end) = match load_mem_snap(root, &mem, &meta) {
            Some((mem_len, meta_end, index)) => (mem_len, meta_end, index, meta_end),
            None => (MAGIC_LEN, MAGIC_LEN, HashMap::new(), MAGIC_LEN),
        };

        // mem.pack's consistent prefix, from the trusted extent: first
        // invalid record ends it. There is no fsynced-anchor record for
        // mem.pack (Heads anchor data.pack only); IndexMem resolution below
        // is the cross-check.
        let mem_file_len = mem.metadata()?.len();
        while mem_len < mem_file_len {
            match scan_data_record(&mem, mem_len, mem_file_len)? {
                Some(len) => mem_len += len,
                None => break,
            }
        }

        // Harvest IndexMem envelopes from meta.log's consistent prefix past
        // the trusted position, keeping only those resolving within mem_len.
        // A torn meta tail ends the scan (the daemon may be appending
        // concurrently).
        let meta_file_len = meta.metadata()?.len();
        while let Some((rec, len)) = parse_meta_envelope(&meta, pos, meta_file_len)? {
            pos += len;
            if let MetaRecord::IndexMem {
                hash,
                offset,
                record_len,
            } = rec
            {
                let beyond = match offset.checked_add(record_len) {
                    Some(record_end) => record_end > mem_len,
                    None => true,
                };
                if !beyond {
                    index.insert(hash, IndexEntry { offset, record_len });
                }
            }
        }

        Ok(MemStore {
            root: root.to_path_buf(),
            mem,
            mem_len,
            meta,
            data,
            index: Arc::new(RwLock::new(index)),
            pending: Vec::new(),
            snap_meta_end,
            compress,
        })
    }

    pub fn contains(&self, hash: &Hash) -> bool {
        self.index.read().map(|i| i.contains_key(hash)).unwrap_or(false)
    }

    /// The live split's dedup read-side: a shared handle on the live index.
    /// The pool's hasher threads read-lock it per lookup to classify
    /// hit/miss before copying a page; a slightly stale answer is harmless
    /// (the writer thread re-checks on every append and stays the
    /// authority). pub(crate): the hash pool's live feed is the only
    /// caller.
    pub(crate) fn shared_index(&self) -> Arc<RwLock<HashMap<Hash, IndexEntry>>> {
        Arc::clone(&self.index)
    }

    /// The current consistent-prefix length of mem.pack (gate accounting).
    pub fn mem_len(&self) -> u64 {
        self.mem_len
    }

    /// Append one record (tag, body) to mem.pack, deduplicated through the
    /// index; its IndexMem envelope is buffered for `commit`. Returns
    /// `object_hash(tag, body)` — the record's identity.
    pub fn write_record(&mut self, tag: &[u8], body: &[u8]) -> Result<Hash> {
        let hash = object_hash(tag, body);
        self.write_record_hashed(tag, body, hash)
    }

    /// `write_record` with the identity hash already computed by the caller
    /// (`hash == object_hash(tag, body)`; debug-asserted). Phase 11's
    /// parallel split moves blake3 to the hasher threads — re-hashing here
    /// would put the whole CPU cost back on the single writer thread.
    /// Identical on-disk effect to `write_record`.
    pub fn write_record_hashed(&mut self, tag: &[u8], body: &[u8], hash: Hash) -> Result<Hash> {
        debug_assert_eq!(
            object_hash(tag, body),
            hash,
            "write_record_hashed: caller-supplied hash does not match the body"
        );
        if self
            .index
            .read()
            .map_err(|_| lock_poisoned("mem index"))?
            .contains_key(&hash)
        {
            return Ok(hash);
        }
        // Phase 20: same encode point as the FS half — dedup first, then
        // the encoding choice; identity is the plaintext hash either way.
        // P20-F1: the mem policy codec is lz4 (baseline-dump latency pick).
        let record = if self.compress {
            match crate::compress::maybe_encode_with(tag, body, crate::compress::ALGO_LZ4) {
                Some((ctag, cbody)) => encode_data_record(&ctag, &cbody)?,
                None => encode_data_record(tag, body)?,
            }
        } else {
            encode_data_record(tag, body)?
        };
        self.append_record_bytes(hash, &record)
    }

    /// Phase 20 (P20-F1): append a record whose wire bytes were encoded by
    /// the caller — the hash pool's hasher threads compress off the writer
    /// thread. Same dedup + index-envelope discipline as
    /// `write_record_hashed`.
    pub fn write_record_pre_encoded(&mut self, hash: Hash, record: &[u8]) -> Result<Hash> {
        if self
            .index
            .read()
            .map_err(|_| lock_poisoned("mem index"))?
            .contains_key(&hash)
        {
            return Ok(hash);
        }
        self.append_record_bytes(hash, record)
    }

    /// Whether this store encodes compressed records (the version-file
    /// property). The hash pool reads it once before spawning hashers.
    pub(crate) fn compressed(&self) -> bool {
        self.compress
    }

    fn append_record_bytes(&mut self, hash: Hash, record: &[u8]) -> Result<Hash> {
        let record_len = record.len() as u64;
        let offset = self.mem_len;
        if let Err(e) = self.mem.write_all(record) {
            let _ = self.mem.set_len(offset); // roll back a partial append
            return Err(CasError::Io(e));
        }
        self.mem_len += record_len;
        self.pending.push(encode_index_mem_record(&hash, offset, record_len));
        // The shared live index: the write lock wraps ONLY the insert —
        // hasher lookups (read side) block for nanoseconds, never for the
        // append above.
        self.index
            .write()
            .map_err(|_| lock_poisoned("mem index"))?
            .insert(hash, IndexEntry { offset, record_len });
        Ok(hash)
    }

    /// Read and validate a record by hash; the tag must match. Same rigor as
    /// the FS read path (framing + tag checked; record checksums were
    /// verified at scan time).
    pub fn read_record(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        let entry = {
            let index = self.index.read().map_err(|_| lock_poisoned("mem index"))?;
            match index.get(hash) {
                Some(e) => *e,
                None => {
                    return Err(CasError::Missing(format!(
                        "mem record missing: {}",
                        hash_to_hex(hash)
                    )))
                }
            }
        };
        read_object_from(&self.mem, &entry, tag, hash)
    }

    /// The record's VERBATIM stored bytes (mem.pack `[offset,
    /// offset+record_len)` — framing, tag, and encoding exactly as
    /// appended, a c-record included). Phase 20's artifact-v2 export ships
    /// stored records as-is; the fetch side re-verifies identity. Missing
    /// error matches `read_record`'s; checksums were verified at scan time.
    pub fn read_record_raw(&self, hash: &Hash) -> Result<Vec<u8>> {
        let entry = {
            let index = self.index.read().map_err(|_| lock_poisoned("mem index"))?;
            match index.get(hash) {
                Some(e) => *e,
                None => {
                    return Err(CasError::Missing(format!(
                        "mem record missing: {}",
                        hash_to_hex(hash)
                    )))
                }
            }
        };
        let mut buf = vec![0u8; entry.record_len as usize];
        self.mem
            .read_exact_at(&mut buf, entry.offset)
            .map_err(|e| CasError::Corrupt(format!(
                "read record {}: short record: {e}",
                hash_to_hex(hash)
            )))?;
        Ok(buf)
    }

    /// Durability: fsync mem.pack, flush buffered IndexMem envelopes
    /// (envelope-at-a-time), fsync data.pack, fsync meta.log. The data.pack
    /// fsync covers the daemon's in-flight FS Index records, so a later
    /// daemon crash cannot truncate the meta prefix short of these IndexMem
    /// envelopes behind an unresolvable FS record. An IndexMem envelope
    /// visible after recovery therefore always names fsynced mem bytes (the
    /// data-before-metadata rule, extended to the second data file).
    /// Also the mem snapshot's persist point — on the p65 cadence
    /// (mem_snap_persist_due): commits that skip the rewrite leave a stale-
    /// by-design cache whose recorded watermarks bound the next open's
    /// re-harvest to exactly the envelopes they fsynced.
    pub fn commit(&mut self) -> Result<()> {
        self.mem.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(e.kind(), "failed to fsync mem pack file"))
        })?;
        for env in std::mem::take(&mut self.pending) {
            self.meta.write_all(&env).map_err(CasError::Io)?;
        }
        if let Some(d) = &self.data {
            d.sync_data().map_err(|e| {
                CasError::Io(std::io::Error::new(
                    e.kind(),
                    "failed to fsync pack data file",
                ))
            })?;
        }
        self.meta.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pack metadata file",
            ))
        })?;
        // Best-effort, after the fsyncs, on the cadence: a lost or skipped
        // cache costs one tail rescan at the next open, never correctness.
        if let Ok(meta_end) = self.meta.metadata().map(|m| m.len()) {
            if let Ok(index) = self.index.read() {
                if mem_snap_persist_due(index.len(), self.snap_meta_end, meta_end)
                    && persist_mem_snap(&self.root, self.mem_len, meta_end, &index).is_ok()
                {
                    self.snap_meta_end = meta_end;
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Phase 9.5: byte-image parsers for the cross-host fetch
// ---------------------------------------------------------------------------

/// Phase 9.5: validate one fetched mem.pack record — exact length, record
/// magic, and the blake3 checksum — returning (tag, body). Any mismatch is
/// `Corrupt`: a fetched record is adopted only after this and the
/// caller's content re-hash both pass.
pub fn parse_mem_record(bytes: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {    if bytes.len() < DATA_RECORD_OVERHEAD as usize + 1 {
        return Err(CasError::Corrupt("mem record: short record".into()));
    }
    if bytes[..4] != RECORD_MAGIC[..] {
        return Err(CasError::Corrupt("mem record: invalid record magic".into()));
    }
    let payload_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if bytes.len() != DATA_RECORD_OVERHEAD as usize + payload_len {
        return Err(CasError::Corrupt(format!(
            "mem record: length mismatch (image {}, framing {payload_len})",
            bytes.len()
        )));
    }
    let (body_region, cksum) = bytes.split_at(bytes.len() - 8);
    if checksum8(body_region).to_le_bytes() != cksum[..] {
        return Err(CasError::Corrupt("mem record: checksum mismatch".into()));
    }
    let tag_len = bytes[8] as usize;
    if payload_len < 1 + tag_len {
        return Err(CasError::Corrupt("mem record: truncated tag".into()));
    }
    let tag = bytes[9..9 + tag_len].to_vec();
    let body = bytes[9 + tag_len..bytes.len() - 8].to_vec();
    Ok((tag, body))
}

/// Phase 9.5: re-encode a record in its self-framing wire form (the
/// export artifact carries verbatim records; the framing is
/// deterministic, so this reproduces the stored bytes exactly).
pub fn encode_mem_record(tag: &[u8], body: &[u8]) -> Result<Vec<u8>> {
    encode_data_record(tag, body)
}

#[cfg(test)]
mod tests {
    //! p65: the mem snapshot's persist cadence (the integration side —
    //! stale-cache reopen, tail replay, torn-tail recovery — lives in
    //! tests/pack_store.rs with the crash1-10 drills).
    use super::*;

    #[test]
    fn mem_snap_persist_due_truth_table() {
        let lag = MEM_SNAP_PERSIST_LAG;
        // Small index: every commit persists, lag or no lag.
        assert!(mem_snap_persist_due(0, MAGIC_LEN, MAGIC_LEN));
        assert!(mem_snap_persist_due(MEM_SNAP_SMALL_INDEX, MAGIC_LEN, MAGIC_LEN + lag));
        // Big index: only a full lag past the on-disk snap's coverage does.
        let big = MEM_SNAP_SMALL_INDEX + 1;
        assert!(!mem_snap_persist_due(big, MAGIC_LEN, MAGIC_LEN));
        assert!(!mem_snap_persist_due(big, 1_000_000, 1_000_000 + lag - 1));
        assert!(mem_snap_persist_due(big, 1_000_000, 1_000_000 + lag));
        // No snap adopted (MAGIC_LEN baseline): a store whose whole log
        // crossed the lag re-establishes the cache at its first commit.
        assert!(!mem_snap_persist_due(big, MAGIC_LEN, MAGIC_LEN + lag - 1));
        assert!(mem_snap_persist_due(big, MAGIC_LEN, MAGIC_LEN + lag));
        // A shrunk log (recover-truncate under a stale baseline) never
        // underflows into a persist.
        assert!(!mem_snap_persist_due(big, 1_000_000, MAGIC_LEN));
    }
}


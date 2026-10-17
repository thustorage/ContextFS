//! p118 — the virtio-fs notify channel's batch model + wire encoder
//! (spec: docs/superpowers/specs/2026-10-17-agentvfs-p118-notify-channel-design.md).
//!
//! The daemon (nydusd) parks the guest's long-lived LISTEN requests and
//! completes one when it has invalidations to deliver; the swap paths
//! (`AgentVfs::rollback_with_delta` / `branch_select`) build the batch
//! from the tree delta and push it through a sink. This module is the
//! shared, transport-free half: the batch type, the byte-exact reply
//! encoder (OutHeader ‖ batch header ‖ records, truncated against the
//! parked request's `max_payload` with the INVALIDATE_ALL escape), and
//! the `NotifySink` endpoint the daemon installs. The queues themselves
//! (parked listens, pending batches) live daemon-side — they hold
//! vhost-user chain/vring types this crate does not name.
//!
//! Honesty contract (spec §3): the channel is an acceleration, never a
//! dependency — a record that does not fit is never silently dropped;
//! truncation flips the batch to INVALIDATE_ALL and the guest's TTL
//! revalidation remains the backstop for everything the push covered.

pub use fuse_backend_rs::abi::fuse_abi::{
    NotifyBatchHeader, NotifyRecordHeader, NOTIFY_FLAG_INVALIDATE_ALL as FLAG_INVALIDATE_ALL,
    NOTIFY_KIND_INVAL_ENTRY as KIND_INVAL_ENTRY, NOTIFY_KIND_INVAL_INODE as KIND_INVAL_INODE,
    NOTIFY_PROTO as PROTO,
};

/// One invalidation record: a dropped dentry under a parent directory
/// (the guest maps it onto the FUSE_NOTIFY_INVAL_ENTRY path) or a
/// dropped attr+page range on one inode (the INVAL_INODE path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotifyRecord {
    /// Drop the cached dentry `name` under the parent dir `parent`
    /// (the parent's CURRENT nodeid — unchanged by the p38 targeted
    /// bump, so the guest's cached dentry for the parent stays valid).
    InvalEntry { parent: u64, name: Vec<u8> },
    /// Drop the cached attrs + page-cache range of `nodeid`. `off`/`len`
    /// are the page-cache range; 0/0 = the whole file (to EOF).
    InvalInode { nodeid: u64, off: u64, len: u64 },
}

impl NotifyRecord {
    /// The record's wire size: the fixed header plus the inline name
    /// bytes (kind 1 only, no NUL).
    pub fn wire_len(&self) -> usize {
        std::mem::size_of::<NotifyRecordHeader>()
            + match self {
                NotifyRecord::InvalEntry { name, .. } => name.len(),
                NotifyRecord::InvalInode { .. } => 0,
            }
    }
}

/// One invalidation batch: the records the guest should drop, or (after
/// coalescing/truncation) the INVALIDATE_ALL coarse escape. Constructed
/// by the swap paths, encoded against one parked listen's capacity,
/// consumed by the daemon-side channel.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyBatch {
    records: Vec<NotifyRecord>,
    invalidate_all: bool,
}

impl NotifyBatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// The coarse escape: the guest drops the batch and treats the whole
    /// mount as stale (TTL revalidation is the safe fallback).
    pub fn invalidate_all() -> Self {
        NotifyBatch {
            records: Vec::new(),
            invalidate_all: true,
        }
    }

    /// Whether the coarse escape is flagged.
    pub fn is_invalidate_all(&self) -> bool {
        self.invalidate_all
    }

    pub fn push_entry(&mut self, parent: u64, name: &[u8]) {
        self.records.push(NotifyRecord::InvalEntry {
            parent,
            name: name.to_vec(),
        });
    }

    /// Whole-file inode invalidation (off 0, len 0 = to EOF) — the swap
    /// paths' shape for rewound content files.
    pub fn push_inode(&mut self, nodeid: u64) {
        self.records.push(NotifyRecord::InvalInode {
            nodeid,
            off: 0,
            len: 0,
        });
    }

    pub fn records(&self) -> &[NotifyRecord] {
        &self.records
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty() && !self.invalidate_all
    }

    /// Force the coarse escape on an existing batch (the daemon-side
    /// pending-queue overflow coalesces this way).
    pub fn set_invalidate_all(&mut self) {
        self.invalidate_all = true;
    }
}

const OUT_HEADER_LEN: usize = std::mem::size_of::<fuse_backend_rs::abi::fuse_abi::OutHeader>();
const BATCH_HEADER_LEN: usize = std::mem::size_of::<NotifyBatchHeader>();
const RECORD_HEADER_LEN: usize = std::mem::size_of::<NotifyRecordHeader>();

fn write_header(out: &mut Vec<u8>, len: u32, error: i32, unique: u64) {
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&error.to_le_bytes());
    out.extend_from_slice(&unique.to_le_bytes());
}

/// The framed LISTEN reply: `OutHeader{len, error, unique}` ‖
/// `NotifyBatchHeader` ‖ records — byte-identical framing to any ordinary
/// FUSE reply because it goes through the same Writer on the daemon side.
///
/// `max_payload` is the parked request's writable-buffer capacity (the
/// whole reply must fit). Records are included in order while they fit;
/// when any record had to be left out, the batch is flagged
/// INVALIDATE_ALL instead of silently truncated (spec §3) — the included
/// prefix rides along only as diagnostics, the guest drops the whole
/// batch. A reply buffer too small for even the 32-byte minimum cannot
/// carry the escape either — it gets `error = -ENOBUFS` and no body,
/// which the guest resolves as a failed request (and reposts).
pub fn encode_reply(unique: u64, max_payload: u64, batch: &NotifyBatch) -> Vec<u8> {
    let out_hdr_len = OUT_HEADER_LEN as u64;
    let batch_hdr_len = BATCH_HEADER_LEN as u64;
    if max_payload < out_hdr_len + batch_hdr_len {
        let mut out = Vec::with_capacity(OUT_HEADER_LEN);
        write_header(&mut out, out_hdr_len as u32, -libc::ENOBUFS, unique);
        return out;
    }
    let mut budget = max_payload - out_hdr_len - batch_hdr_len;
    let mut included: Vec<&NotifyRecord> = Vec::with_capacity(batch.records.len());
    let mut dropped = batch.invalidate_all;
    for rec in &batch.records {
        let wire = rec.wire_len() as u64;
        if wire <= budget {
            budget -= wire;
            included.push(rec);
        } else {
            dropped = true;
        }
    }
    let body_len: u64 = batch_hdr_len
        + included
            .iter()
            .map(|r| r.wire_len() as u64)
            .sum::<u64>();
    let mut out = Vec::with_capacity((out_hdr_len + body_len) as usize);
    write_header(&mut out, (out_hdr_len + body_len) as u32, 0, unique);
    out.extend_from_slice(&PROTO.to_le_bytes());
    out.extend_from_slice(&if dropped {
        FLAG_INVALIDATE_ALL
    } else {
        0
    }
    .to_le_bytes());
    out.extend_from_slice(&(included.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // pad
    for rec in &included {
        let (kind, namelen, nodeid, off, len, name) = match rec {
            NotifyRecord::InvalEntry { parent, name } => (
                KIND_INVAL_ENTRY,
                name.len() as u32,
                *parent,
                0u64,
                0u64,
                Some(name),
            ),
            NotifyRecord::InvalInode { nodeid, off, len } => {
                (KIND_INVAL_INODE, 0u32, *nodeid, *off, *len, None)
            }
        };
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&namelen.to_le_bytes());
        out.extend_from_slice(&nodeid.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        if let Some(name) = name {
            out.extend_from_slice(name);
        }
    }
    out
}

/// The teardown-flavored reply: `error = -ECONNABORTED`, no body — the
/// guest's pending LISTEN resolves as "channel closed" (frees, never
/// reposts; spec §2 teardown).
pub fn encode_teardown(unique: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(OUT_HEADER_LEN);
    write_header(&mut out, OUT_HEADER_LEN as u32, -libc::ECONNABORTED, unique);
    out
}

/// One decoded reply (the round-trip half of [`encode_reply`]): the
/// header fields plus the parsed batch. Names are copied out verbatim
/// (no NUL on the wire).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedReply {
    pub unique: u64,
    pub error: i32,
    pub total_len: u32,
    pub batch: NotifyBatch,
}

fn read_u32(buf: &[u8], pos: usize) -> Option<u32> {
    buf.get(pos..pos + 4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4-byte slice")))
}

fn read_u64(buf: &[u8], pos: usize) -> Option<u64> {
    buf.get(pos..pos + 8)
        .map(|b| u64::from_le_bytes(b.try_into().expect("8-byte slice")))
}

/// Parse a framed reply produced by [`encode_reply`] / [`encode_teardown`].
/// None on any framing violation (short buffer, proto mismatch, record
/// overrun, unknown kind) — a malformed batch is a lost one (the TTL
/// revalidation backstop covers it), never a guest crash.
pub fn decode_reply(buf: &[u8]) -> Option<DecodedReply> {
    if buf.len() < OUT_HEADER_LEN {
        return None;
    }
    let len = read_u32(buf, 0)?;
    let error = i32::from_le_bytes(buf.get(4..8)?.try_into().expect("4-byte slice"));
    let unique = read_u64(buf, 8)?;
    let mut decoded = DecodedReply {
        unique,
        error,
        total_len: len,
        batch: NotifyBatch::new(),
    };
    if error != 0 {
        return Some(decoded);
    }
    if (len as usize) != buf.len() || buf.len() < OUT_HEADER_LEN + BATCH_HEADER_LEN {
        return None;
    }
    if read_u32(buf, OUT_HEADER_LEN)? != PROTO {
        return None;
    }
    let flags = read_u32(buf, OUT_HEADER_LEN + 4)?;
    let count = read_u32(buf, OUT_HEADER_LEN + 8)?;
    decoded.batch.invalidate_all = flags & FLAG_INVALIDATE_ALL != 0;
    let mut pos = OUT_HEADER_LEN + BATCH_HEADER_LEN;
    for _ in 0..count {
        if pos + RECORD_HEADER_LEN > buf.len() {
            return None;
        }
        let kind = read_u32(buf, pos)?;
        let namelen = read_u32(buf, pos + 4)?;
        let nodeid = read_u64(buf, pos + 8)?;
        let off = read_u64(buf, pos + 16)?;
        let rec_len = read_u64(buf, pos + 24)?;
        pos += RECORD_HEADER_LEN;
        match kind {
            KIND_INVAL_ENTRY => {
                let end = pos + namelen as usize;
                let name = buf.get(pos..end)?.to_vec();
                pos = end;
                decoded
                    .batch
                    .records
                    .push(NotifyRecord::InvalEntry { parent: nodeid, name });
            }
            KIND_INVAL_INODE => {
                if namelen != 0 {
                    return None;
                }
                decoded.batch.records.push(NotifyRecord::InvalInode {
                    nodeid,
                    off,
                    len: rec_len,
                });
            }
            _ => return None,
        }
    }
    if pos != buf.len() {
        return None;
    }
    Some(decoded)
}

/// The daemon-side endpoint the AgentVfs holds to push batches into the
/// parked-listen channel. Implemented by the nydusd backend's channel
/// adapter (its queues own the vhost-user types); `push` must never
/// block the swap path for long — on contention the batch queues
/// daemon-side and a later completion drains it.
pub trait NotifySink: Send + Sync {
    fn push(&self, batch: NotifyBatch);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(entries: &[(&str, u64)], inodes: &[u64]) -> NotifyBatch {
        let mut b = NotifyBatch::new();
        for (name, parent) in entries {
            b.push_entry(*parent, name.as_bytes());
        }
        for ino in inodes {
            b.push_inode(*ino);
        }
        b
    }

    #[test]
    fn encode_decode_round_trip() {
        let b = batch(&[("hello.txt", 1), ("sub/motd", 7)], &[42]);
        let wire = encode_reply(0xdead_beef, 4096, &b);
        let dec = decode_reply(&wire).expect("framed reply parses");
        assert_eq!(dec.unique, 0xdead_beef);
        assert_eq!(dec.error, 0);
        assert_eq!(dec.total_len as usize, wire.len());
        assert!(!dec.batch.is_invalidate_all());
        assert_eq!(dec.batch.records().len(), 3);
        assert_eq!(
            dec.batch.records()[0],
            NotifyRecord::InvalEntry {
                parent: 1,
                name: b"hello.txt".to_vec()
            }
        );
        assert_eq!(
            dec.batch.records()[2],
            NotifyRecord::InvalInode {
                nodeid: 42,
                off: 0,
                len: 0
            }
        );
    }

    #[test]
    fn wire_layout_matches_the_spec_shapes() {
        // The exact §1 shapes: 16-byte OutHeader, 16-byte batch header,
        // 32-byte record header + name bytes, all little-endian.
        let mut b = NotifyBatch::new();
        b.push_entry(1, b"ab");
        let wire = encode_reply(9, 4096, &b);
        assert_eq!(wire.len(), 16 + 16 + 32 + 2);
        // OutHeader: len, error, unique
        assert_eq!(read_u32(&wire, 0), Some(66));
        assert_eq!(i32::from_le_bytes(wire[4..8].try_into().unwrap()), 0);
        assert_eq!(read_u64(&wire, 8), Some(9));
        // batch header: proto, flags, count, pad
        assert_eq!(read_u32(&wire, 16), Some(1));
        assert_eq!(read_u32(&wire, 20), Some(0));
        assert_eq!(read_u32(&wire, 24), Some(1));
        assert_eq!(read_u32(&wire, 28), Some(0));
        // record header: kind, namelen, nodeid, off, len
        assert_eq!(read_u32(&wire, 32), Some(KIND_INVAL_ENTRY));
        assert_eq!(read_u32(&wire, 36), Some(2));
        assert_eq!(read_u64(&wire, 40), Some(1));
        assert_eq!(read_u64(&wire, 48), Some(0));
        assert_eq!(read_u64(&wire, 56), Some(0));
        assert_eq!(&wire[64..66], b"ab");
    }

    #[test]
    fn truncation_flips_to_invalidate_all() {
        // Two records, room for exactly one: nothing silently dropped.
        let b = batch(&[("aaaa", 1), ("bbbb", 1)], &[]);
        let full = encode_reply(1, 4096, &b);
        let one = (OUT_HEADER_LEN + BATCH_HEADER_LEN + 32 + 4) as u64;
        let wire = encode_reply(1, one, &b);
        assert!(wire.len() < full.len());
        let dec = decode_reply(&wire).expect("truncated reply still frames");
        assert!(dec.batch.is_invalidate_all(), "dropped record → INVALIDATE_ALL");
        // The included prefix rides along for diagnostics; the guest drops it.
        assert_eq!(dec.batch.records().len(), 1);
    }

    #[test]
    fn tiny_reply_buffer_gets_enobufs() {
        let b = batch(&[("x", 1)], &[]);
        let wire = encode_reply(3, 31, &b);
        assert_eq!(wire.len(), OUT_HEADER_LEN);
        let dec = decode_reply(&wire).unwrap();
        assert_eq!(dec.error, -libc::ENOBUFS);
        assert!(dec.batch.is_empty());
    }

    #[test]
    fn teardown_frame_is_header_only_with_error() {
        let wire = encode_teardown(77);
        assert_eq!(wire.len(), OUT_HEADER_LEN);
        let dec = decode_reply(&wire).unwrap();
        assert_eq!(dec.unique, 77);
        assert_eq!(dec.error, -libc::ECONNABORTED);
    }

    #[test]
    fn invalidate_all_batch_encodes_flagged_and_empty() {
        let wire = encode_reply(5, 4096, &NotifyBatch::invalidate_all());
        assert_eq!(wire.len(), OUT_HEADER_LEN + BATCH_HEADER_LEN);
        let dec = decode_reply(&wire).unwrap();
        assert!(dec.batch.is_invalidate_all());
        assert!(dec.batch.records().is_empty());
    }

    #[test]
    fn decode_rejects_framing_violations() {
        let wire = encode_reply(1, 4096, &batch(&[("nm", 1)], &[]));
        // Truncated body, wrong proto, unknown kind, short buffer.
        assert!(decode_reply(&wire[..wire.len() - 1]).is_none());
        let mut bad = wire.clone();
        bad[16] = 9; // proto
        assert!(decode_reply(&bad).is_none());
        let mut bad = wire.clone();
        bad[32] = 7; // kind
        assert!(decode_reply(&bad).is_none());
        assert!(decode_reply(&[]).is_none());
        // A len field that disagrees with the buffer size.
        let mut bad = wire.clone();
        bad[0] = 99;
        assert!(decode_reply(&bad).is_none());
    }

    #[test]
    fn oversized_single_record_degrades_to_invalidate_all() {
        // One name longer than the whole budget: it can never fit, so the
        // reply must be the coarse escape, not a silent drop.
        let mut b = NotifyBatch::new();
        b.push_entry(1, &[b'x'; 300]);
        let wire = encode_reply(1, 64, &b);
        let dec = decode_reply(&wire).unwrap();
        assert!(dec.batch.is_invalidate_all());
    }
}

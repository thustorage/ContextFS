//! p118 — the virtio-fs notify channel's batch model + wire encoder
//! (spec: docs/superpowers/specs/2026-10-17-agentvfs-p118-notify-channel-design.md;
//! the p120 ATTR_UPDATE delta:
//! docs/superpowers/specs/2026-10-17-agentvfs-p120-notify-phase2-design.md §1).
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
//! p120 adds the kind-3 ATTR_UPDATE record: a cached-attr REFRESH (the
//! wire attr the guest cache stores, updated in place), pushed after the
//! parent-dir mutations whose side effect would otherwise trigger the
//! guest's invalidation-and-revalidate storm. Freshness, not
//! invalidation: no dentry or page-cache effect. The record header's
//! `len` field — dead for every other kind — carries the daemon's TTL
//! choice (seconds) for the refreshed cache entry, so all TTL policy
//! stays daemon-side and the guest patch is pure mechanism.
//!
//! Honesty contract (spec §3): the channel is an acceleration, never a
//! dependency — a record that does not fit is never silently dropped;
//! truncation flips the batch to INVALIDATE_ALL and the guest's TTL
//! revalidation remains the backstop for everything the push covered.

pub use fuse_backend_rs::abi::fuse_abi::{
    Attr, NotifyBatchHeader, NotifyRecordHeader,
    NOTIFY_FLAG_INVALIDATE_ALL as FLAG_INVALIDATE_ALL,
    NOTIFY_KIND_ATTR_UPDATE as KIND_ATTR_UPDATE,
    NOTIFY_KIND_INVAL_ENTRY as KIND_INVAL_ENTRY, NOTIFY_KIND_INVAL_INODE as KIND_INVAL_INODE,
    NOTIFY_PROTO as PROTO,
};

/// One invalidation record: a dropped dentry under a parent directory
/// (the guest maps it onto the FUSE_NOTIFY_INVAL_ENTRY path), a dropped
/// attr+page range on one inode (the INVAL_INODE path), or a refreshed
/// cached attr on one inode (the p120 ATTR_UPDATE path).
#[derive(Clone, Debug)]
pub enum NotifyRecord {
    /// Drop the cached dentry `name` under the parent dir `parent`
    /// (the parent's CURRENT nodeid — unchanged by the p38 targeted
    /// bump, so the guest's cached dentry for the parent stays valid).
    InvalEntry { parent: u64, name: Vec<u8> },
    /// Drop the cached attrs + page-cache range of `nodeid`. `off`/`len`
    /// are the page-cache range; 0/0 = the whole file (to EOF).
    InvalInode { nodeid: u64, off: u64, len: u64 },
    /// Refresh the cached attrs of `nodeid` in place (p120): the record
    /// carries the node's CURRENT wire attr (freshness, not
    /// invalidation — no dentry, no page-cache effect) and, in the
    /// header's `len` field, the daemon's TTL choice (seconds) for the
    /// refreshed cache entry — the lifted backstop value whenever the
    /// channel is live, which is the only state offers happen in; 0
    /// degrades to "expire at once" (safe: the TTL revalidation backstop
    /// owns it). The guest discards an update older than its cached
    /// ctime (the setattr race rule, p120 spec §3).
    AttrUpdate { nodeid: u64, attr: Attr, ttl_secs: u64 },
}

/// Field-by-field equality for the wire attr. Hand-written (not a
/// derive) because `Attr` is upstream vendored code whose derives must
/// stay untouched — every local edit in a vendored tree must sit inside
/// a marked LOCAL CHANGE block, and the type's own PartialEq is not
/// worth a block.
fn wire_attr_eq(a: &Attr, b: &Attr) -> bool {
    a.ino == b.ino
        && a.size == b.size
        && a.blocks == b.blocks
        && a.atime == b.atime
        && a.mtime == b.mtime
        && a.ctime == b.ctime
        && a.atimensec == b.atimensec
        && a.mtimensec == b.mtimensec
        && a.ctimensec == b.ctimensec
        && a.mode == b.mode
        && a.nlink == b.nlink
        && a.uid == b.uid
        && a.gid == b.gid
        && a.rdev == b.rdev
        && a.blksize == b.blksize
        && a.flags == b.flags
}

impl PartialEq for NotifyRecord {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::InvalEntry { parent, name }, Self::InvalEntry { parent: p, name: n }) => {
                parent == p && name == n
            }
            (
                Self::InvalInode { nodeid, off, len },
                Self::InvalInode {
                    nodeid: n,
                    off: o,
                    len: l,
                },
            ) => nodeid == n && off == o && len == l,
            (
                Self::AttrUpdate {
                    nodeid,
                    attr,
                    ttl_secs,
                },
                Self::AttrUpdate {
                    nodeid: n,
                    attr: a,
                    ttl_secs: t,
                },
            ) => nodeid == n && ttl_secs == t && wire_attr_eq(attr, a),
            _ => false,
        }
    }
}

impl Eq for NotifyRecord {}

impl NotifyRecord {
    /// The record's wire size: the fixed header plus the inline payload
    /// (kind 1: the name bytes, no NUL; kind 3: the 88-byte wire attr).
    pub fn wire_len(&self) -> usize {
        std::mem::size_of::<NotifyRecordHeader>()
            + match self {
                NotifyRecord::InvalEntry { name, .. } => name.len(),
                NotifyRecord::InvalInode { .. } => 0,
                NotifyRecord::AttrUpdate { .. } => WIRE_ATTR_LEN,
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

    /// p124: whether the batch consists solely of kind-3 ATTR_UPDATE
    /// records — the coalescer's flush shape, and the swap point's
    /// drop-pending classifier. The INVALIDATE_ALL coarse escape is never
    /// attr-only (dropping it would lose a real invalidation), and a
    /// mixed batch (not produced today: swap batches are INVAL-only,
    /// coalescer flushes are ATTR-only) is never attr-only either.
    pub fn attr_only(&self) -> bool {
        !self.invalidate_all
            && self
                .records
                .iter()
                .all(|r| matches!(r, NotifyRecord::AttrUpdate { .. }))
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

    /// p120: one cached-attr refresh for `nodeid` — the wire attr the
    /// guest cache stores (the coalescer's per-parent latest shape) and
    /// the daemon's TTL choice (seconds, the header's `len` field) for
    /// the refreshed entry.
    pub fn push_attr_update(&mut self, nodeid: u64, attr: Attr, ttl_secs: u64) {
        self.records.push(NotifyRecord::AttrUpdate {
            nodeid,
            attr,
            ttl_secs,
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
/// The kind-3 record's inline payload: one full wire `fuse_attr`.
const WIRE_ATTR_LEN: usize = std::mem::size_of::<Attr>();

/// Serialize the 88-byte little-endian wire image of one `Attr` (field
/// order pinned to `fuse_abi::Attr`'s declaration order — the guest
/// patch's `struct fuse_attr` overlay reads the same layout).
fn write_wire_attr(out: &mut Vec<u8>, a: &Attr) {
    out.reserve(WIRE_ATTR_LEN);
    for v in [a.ino, a.size, a.blocks, a.atime, a.mtime, a.ctime] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for v in [
        a.atimensec,
        a.mtimensec,
        a.ctimensec,
        a.mode,
        a.nlink,
        a.uid,
        a.gid,
        a.rdev,
        a.blksize,
        a.flags,
    ] {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// Parse one 88-byte wire attr at `pos`. None on any overrun — a short
/// attr payload is a framing violation (the batch is lost; the TTL
/// revalidation backstop covers it).
fn read_wire_attr(buf: &[u8], pos: usize) -> Option<Attr> {
    Some(Attr {
        ino: read_u64(buf, pos)?,
        size: read_u64(buf, pos + 8)?,
        blocks: read_u64(buf, pos + 16)?,
        atime: read_u64(buf, pos + 24)?,
        mtime: read_u64(buf, pos + 32)?,
        ctime: read_u64(buf, pos + 40)?,
        atimensec: read_u32(buf, pos + 48)?,
        mtimensec: read_u32(buf, pos + 52)?,
        ctimensec: read_u32(buf, pos + 56)?,
        mode: read_u32(buf, pos + 60)?,
        nlink: read_u32(buf, pos + 64)?,
        uid: read_u32(buf, pos + 68)?,
        gid: read_u32(buf, pos + 72)?,
        rdev: read_u32(buf, pos + 76)?,
        blksize: read_u32(buf, pos + 80)?,
        flags: read_u32(buf, pos + 84)?,
    })
}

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
    if crate::vfs::p124_debug()
        && (dropped || included.len() != batch.records.len())
    {
        eprintln!(
            "[P124DEBUG] encode_reply unique={unique} max_payload={max_payload} batch_records={} included={} dropped_flag={dropped} DROPPED_NAMES={:?}",
            batch.records.len(),
            included.len(),
            batch
                .records
                .iter()
                .filter(|r| !included.contains(r))
                .map(|r| match r {
                    NotifyRecord::InvalEntry { parent, name } => format!(
                        "entry(parent={parent},name={})",
                        String::from_utf8_lossy(name)
                    ),
                    NotifyRecord::InvalInode { nodeid, .. } => {
                        format!("inode(nodeid={nodeid})")
                    }
                    NotifyRecord::AttrUpdate { nodeid, .. } => {
                        format!("attr(nodeid={nodeid})")
                    }
                })
                .collect::<Vec<_>>()
        );
    }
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
    let mut attr_wire = Vec::new();
    for rec in &included {
        let (kind, namelen, nodeid, off, len, payload): (
            u32,
            u32,
            u64,
            u64,
            u64,
            Option<&[u8]>,
        ) = match rec {
            NotifyRecord::InvalEntry { parent, name } => (
                KIND_INVAL_ENTRY,
                name.len() as u32,
                *parent,
                0u64,
                0u64,
                Some(name.as_slice()),
            ),
            NotifyRecord::InvalInode { nodeid, off, len } => {
                (KIND_INVAL_INODE, 0u32, *nodeid, *off, *len, None)
            }
            NotifyRecord::AttrUpdate {
                nodeid,
                attr,
                ttl_secs,
            } => {
                // The scratch is per-RECORD: without the reset the
                // second ATTR_UPDATE's payload would carry every prior
                // record's attr bytes too (the coalescer's flush shape —
                // one batch, one record per parent — desyncs the wire).
                attr_wire.clear();
                write_wire_attr(&mut attr_wire, attr);
                (
                    KIND_ATTR_UPDATE,
                    0u32,
                    *nodeid,
                    0u64,
                    *ttl_secs, // the kind-3 `len`: refreshed entry's TTL seconds
                    Some(attr_wire.as_slice()),
                )
            }
        };
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&namelen.to_le_bytes());
        out.extend_from_slice(&nodeid.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        if let Some(payload) = payload {
            out.extend_from_slice(payload);
        }
    }
    out
}

/// The generic header-only error reply: `OutHeader{len=16, error,
/// unique}`, no body. The "resolve this LISTEN as failed" shape — the
/// teardown flavor ([`encode_teardown`]) and the daemon's parked-pool
/// overflow reject (-EMFILE) both ride it. `error` is the wire value (a
/// negative errno); the guest's done path resolves any non-zero error
/// completion as free-and-never-repost.
pub fn encode_error(unique: u64, error: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(OUT_HEADER_LEN);
    write_header(&mut out, OUT_HEADER_LEN as u32, error, unique);
    out
}

/// The teardown-flavored reply: `error = -ECONNABORTED`, no body — the
/// guest's pending LISTEN resolves as "channel closed" (frees, never
/// reposts; spec §2 teardown).
pub fn encode_teardown(unique: u64) -> Vec<u8> {
    encode_error(unique, -libc::ECONNABORTED)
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
            KIND_ATTR_UPDATE => {
                // The refresh record carries no name bytes, one full
                // wire attr, and the refreshed entry's TTL seconds in
                // `len`; a short payload is a lost batch (None), not a
                // partial update.
                if namelen != 0 {
                    return None;
                }
                let attr = read_wire_attr(buf, pos)?;
                pos += WIRE_ATTR_LEN;
                decoded.batch.records.push(NotifyRecord::AttrUpdate {
                    nodeid,
                    attr,
                    ttl_secs: rec_len,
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

    /// p124: drop every QUEUED-UNDELIVERED batch that is attr-only (the
    /// coalescer's kind-3 flush shape) — called at the daemon's swap
    /// point. The p122 drained rollback SIGSTOPs the guest's notify
    /// worker, so batches queued during the drain are applied only at GO,
    /// in order: queued pre-swap attr refreshes delay the swap's INVAL
    /// batch past the guest's probe margin. Kind-3 payloads are
    /// freshness-only — their loss degrades to the TTL backstop — while
    /// INVAL/INVAL_ALL batches are never dropped. Returns the dropped
    /// batch count. The default no-op keeps test sinks (and any future
    /// sink) source-compatible.
    fn drop_pending_attr_updates(&self) -> usize {
        0
    }

    /// p124-ack: block until the guest has APPLIED every batch this sink
    /// delivered and not yet seen re-posted (the patched guest reposts a
    /// LISTEN only after `fuse_agentvfs_notify_apply` walked the batch),
    /// or until `timeout` elapses. Returns true when everything is
    /// applied (or the channel was never live — nothing owed). The
    /// default true keeps sinks without a delivery queue source-compatible.
    fn wait_applied(&self, timeout: std::time::Duration) -> bool {
        let _ = timeout;
        true
    }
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

    /// p120: a wire attr with distinctive values in every field (the
    /// layout pin's payload; the sender side builds it the way the
    /// getattr reply path does — `Attr::from(stat64)`).
    fn pin_attr() -> Attr {
        Attr {
            ino: 0x1122_3344_5566_7788,
            size: 4242,
            blocks: 9,
            atime: 1_000_000_001,
            mtime: 1_000_000_002,
            ctime: 1_000_000_003,
            atimensec: 11,
            mtimensec: 22,
            ctimensec: 33,
            mode: libc::S_IFDIR | 0o755,
            nlink: 2,
            uid: 1000,
            gid: 1000,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    #[test]
    fn attr_update_round_trips() {
        let mut b = NotifyBatch::new();
        b.push_attr_update(7, pin_attr(), 30);
        let wire = encode_reply(0xfeed, 4096, &b);
        let dec = decode_reply(&wire).expect("framed reply parses");
        assert_eq!(dec.unique, 0xfeed);
        assert!(!dec.batch.is_invalidate_all());
        assert_eq!(
            dec.batch.records(),
            &[NotifyRecord::AttrUpdate {
                nodeid: 7,
                attr: pin_attr(),
                ttl_secs: 30,
            }]
        );
    }

    #[test]
    fn attr_update_wire_layout_is_header_plus_88_byte_attr() {
        // The exact p120 §1 shape: the 32-byte record header (kind=3,
        // namelen=0, nodeid, off=0, len=TTL seconds) immediately
        // followed by the 88-byte wire attr, all little-endian.
        let mut b = NotifyBatch::new();
        b.push_attr_update(9, pin_attr(), 30);
        let wire = encode_reply(3, 4096, &b);
        assert_eq!(wire.len(), 16 + 16 + 32 + 88);
        // record header: kind, namelen, nodeid, off, len
        assert_eq!(read_u32(&wire, 32), Some(KIND_ATTR_UPDATE));
        assert_eq!(read_u32(&wire, 36), Some(0));
        assert_eq!(read_u64(&wire, 40), Some(9));
        assert_eq!(read_u64(&wire, 48), Some(0));
        assert_eq!(read_u64(&wire, 56), Some(30), "len carries the TTL seconds");
        // attr payload at 64: spot the field offsets the guest overlay
        // reads (ino, size, mode, flags), then the whole image.
        let a = pin_attr();
        assert_eq!(read_u64(&wire, 64), Some(a.ino));
        assert_eq!(read_u64(&wire, 72), Some(a.size));
        assert_eq!(read_u32(&wire, 64 + 60), Some(a.mode));
        assert_eq!(read_u32(&wire, 64 + 84), Some(a.flags));
        let mut want = Vec::new();
        write_wire_attr(&mut want, &a);
        assert_eq!(&wire[64..152], &want[..]);
    }

    #[test]
    fn mixed_batch_preserves_record_order() {
        let mut b = NotifyBatch::new();
        b.push_entry(1, b"child");
        b.push_inode(8);
        b.push_attr_update(1, pin_attr(), 30);
        let wire = encode_reply(2, 4096, &b);
        let dec = decode_reply(&wire).unwrap();
        assert_eq!(dec.batch.records().len(), 3);
        assert_eq!(
            dec.batch.records()[0],
            NotifyRecord::InvalEntry {
                parent: 1,
                name: b"child".to_vec()
            }
        );
        assert_eq!(
            dec.batch.records()[1],
            NotifyRecord::InvalInode {
                nodeid: 8,
                off: 0,
                len: 0
            }
        );
        assert_eq!(
            dec.batch.records()[2],
            NotifyRecord::AttrUpdate {
                nodeid: 1,
                attr: pin_attr(),
                ttl_secs: 30,
            }
        );
    }

    #[test]
    fn attr_update_truncation_accounting() {
        // A budget that fits header+attr EXACTLY carries the record
        // unflagged; one byte short must flip the batch to the
        // INVALIDATE_ALL escape instead of dropping the attr silently.
        let mut b = NotifyBatch::new();
        b.push_attr_update(5, pin_attr(), 30);
        let exact = (OUT_HEADER_LEN + BATCH_HEADER_LEN + 32 + 88) as u64;
        let dec = decode_reply(&encode_reply(1, exact, &b)).unwrap();
        assert!(!dec.batch.is_invalidate_all());
        assert_eq!(dec.batch.records().len(), 1);
        let dec = decode_reply(&encode_reply(1, exact - 1, &b)).unwrap();
        assert!(dec.batch.is_invalidate_all(), "one byte short → escape");
    }

    #[test]
    fn decode_rejects_bad_attr_updates() {
        let mut b = NotifyBatch::new();
        b.push_attr_update(5, pin_attr(), 30);
        let wire = encode_reply(1, 4096, &b);
        // A truncated attr payload (any framing violation) is rejected.
        assert!(decode_reply(&wire[..wire.len() - 1]).is_none());
        assert!(decode_reply(&wire[..64 + 87]).is_none());
        // namelen must be 0 on kind 3.
        let mut bad = wire.clone();
        bad[36] = 1; // record header namelen
        assert!(decode_reply(&bad).is_none());
    }

    #[test]
    fn two_attr_updates_one_batch_round_trip() {
        // The coalescer's flush shape: ONE batch with one ATTR_UPDATE per
        // parent. Each record's payload must be exactly its own attr — a
        // scratch buffer shared across records without a reset appends,
        // and the second record then carries BOTH attrs (the wire
        // desyncs: the decoder lands mid-payload for everything after).
        let mut a1 = pin_attr();
        a1.ino = 11;
        a1.size = 100;
        let mut a2 = pin_attr();
        a2.ino = 22;
        a2.size = 200;
        let mut b = NotifyBatch::new();
        b.push_attr_update(7, a1, 30);
        b.push_attr_update(9, a2, 45);
        let wire = encode_reply(1, 4096, &b);
        assert_eq!(
            wire.len(),
            OUT_HEADER_LEN + BATCH_HEADER_LEN + 2 * (RECORD_HEADER_LEN + WIRE_ATTR_LEN),
            "each record is header + exactly one attr"
        );
        let dec = decode_reply(&wire).expect("two-attrupdate batch parses");
        assert_eq!(
            dec.batch.records(),
            &[
                NotifyRecord::AttrUpdate {
                    nodeid: 7,
                    attr: a1,
                    ttl_secs: 30,
                },
                NotifyRecord::AttrUpdate {
                    nodeid: 9,
                    attr: a2,
                    ttl_secs: 45,
                },
            ]
        );
    }
}

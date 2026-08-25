//! Phase 22: exact DAX-window dirty-page tracking via the Firecracker fork's
//! `GET /vm/dax-window-dirty` verb (KVM dirty logging on the window memslot).
//!
//! Why this exists: guest writes through the DAX window produce no FUSE ops,
//! so the Phase 21 dirty bit is potential-based (set at WRITE-mapping grant,
//! never page-exact). The fork registers the window memslot with
//! `KVM_MEM_LOG_DIRTY_PAGES`; fetching the bitmap is fetch-and-clear
//! (`KVM_GET_DIRTY_LOG`), so a successful fetch discharges the potential dirt
//! of every still-mapped node — a page the guest wrote shows up here, and a
//! page absent here was not written since the last fetch. When the socket is
//! unconfigured or the fetch fails, callers fall back to the Phase 21
//! conservative whole-file contract.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// KVM dirty logging granularity on the window slot (4 KiB pages).
const PAGE_SHIFT: u32 = 12;

/// Per-node coalesced dirty spans `(file_off, len)` in FILE-OFFSET space
/// (Phase 23 — the ranged splice's re-read input; see `attribute`). The
/// scratch is flat (file offset == scratch offset), so these index the
/// scratch file directly.
pub type NodeSpans = HashMap<u64, Vec<(u64, u64)>>;

/// One fetch-and-clear of the window dirty bitmap.
#[derive(Clone, Debug)]
pub struct WindowDirty {
    /// Window size in bytes (bounds-checks the bitmap's page range).
    pub window_size: u64,
    /// One bit per 4 KiB window page, little-endian u64 words.
    pub bitmap: Vec<u64>,
}

/// The verb's JSON body. `gpa` is informational (the daemon attributes in
/// window-offset space, not guest-physical space).
#[derive(serde::Deserialize)]
struct FcDirtyResponse {
    #[allow(dead_code)]
    gpa: u64,
    size: u64,
    page_size: u64,
    bitmap_hex: String,
}

/// Blocking `GET /vm/dax-window-dirty` over the Firecracker API unix socket.
/// Any transport/parse failure is an `io::Error` — the caller treats it as
/// "untracked" and keeps the conservative contract.
pub fn fetch_window_dirty(sock: &Path) -> io::Result<WindowDirty> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"GET /vm/dax-window-dirty HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\r\n")?;
    // Content-Length-driven read: do not depend on the server closing the
    // connection (a keep-alive reply would otherwise cost the read timeout).
    let mut raw = Vec::new();
    let mut buf = [0u8; 65536];
    let (head, body) = loop {
        if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
            let head = String::from_utf8(raw[..pos].to_vec()).map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("non-utf8 head: {e}"))
            })?;
            let want: usize = head
                .split("\r\n")
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(str::trim).map(str::to_owned))
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "no Content-Length in reply")
                })?;
            let have = raw.len() - (pos + 4);
            if have >= want {
                break (head, raw[pos + 4..pos + 4 + want].to_vec());
            }
        }
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short reply from the dirty-window verb",
            ));
        }
        raw.extend_from_slice(&buf[..n]);
    };
    let body = String::from_utf8(body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("non-utf8 body: {e}")))?;
    let status: u32 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP status line")
        })?;
    if status != 200 {
        return Err(io::Error::other(format!(
            "GET /vm/dax-window-dirty -> {status}: {}",
            &body[..body.len().min(200)]
        )));
    }
    let resp: FcDirtyResponse = serde_json::from_str(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad JSON: {e}")))?;
    if resp.page_size != (1 << PAGE_SHIFT) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected window page size {}", resp.page_size),
        ));
    }
    let bitmap = decode_hex_words(&resp.bitmap_hex)?;
    let want_words = (resp.size >> PAGE_SHIFT).div_ceil(64) as usize;
    if bitmap.len() < want_words {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("short bitmap: {} words for a {}-byte window", bitmap.len(), resp.size),
        ));
    }
    Ok(WindowDirty {
        window_size: resp.size,
        bitmap,
    })
}

/// `haystack` index of the first `needle` occurrence (HTTP header split).
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

/// Lowercase hex → u64 words (bit i = page i). The fork encodes each word
/// as its LITTLE-ENDIAN byte sequence (`word.to_le_bytes()`, two hex chars
/// per byte), so 16 hex chars decode to 8 bytes, not to a hex integer.
/// Also the decoder behind the guest-dirty-log split (memsnap_fc).
pub(crate) fn decode_hex_words(hex: &str) -> io::Result<Vec<u64>> {
    let hex = hex.trim();
    if !hex.len().is_multiple_of(16) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bitmap_hex length {} not a multiple of 16", hex.len()),
        ));
    }
    let mut out = Vec::with_capacity(hex.len() / 16);
    for word in hex.as_bytes().chunks(16) {
        let mut bytes = [0u8; 8];
        for (i, pair) in word.chunks_exact(2).enumerate() {
            let s = std::str::from_utf8(pair).expect("hex slice is ascii");
            bytes[i] = u8::from_str_radix(s, 16).map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad hex: {e}"))
            })?;
        }
        out.push(u64::from_le_bytes(bytes));
    }
    Ok(out)
}

/// Attribute window dirty pages to nodes: `maps` is the WRITABLE mappings
/// as `(moffset, len, foffset, node)` (caller filters). Returns `(node →
/// dirty page count, node → coalesced dirty spans, unattributed pages)`.
/// The spans are `(file_off, len)` in FILE-OFFSET space: a dirty page's
/// window offset resolves to EXACTLY ONE mapping (window offsets are
/// disjoint by construction), and that mapping's `foffset` shifts it to a
/// file offset (`page_moffset - moffset + foffset`). A node commonly holds
/// SEVERAL live writable mappings (a guest faults a large MAP_SHARED
/// mapping in window-sized granules), so a node's pages arrive in window
/// order but not file order — spans are sorted per node and merged when
/// they OVERLAP (two mappings of one node can cover the same file region
/// at different window offsets) or touch. Phase 23's ranged ingest splice
/// re-reads exactly the chunks these spans intersect. A page under no live
/// writable mapping is unattributable: its mapping was removed after the
/// write, and the bitmap no longer names the node. The caller must treat
/// any `dirty`-flagged node conservatively while unattributed > 0 — that
/// is the airtightness condition for skipping grant-only-dirty scratches.
pub fn attribute(
    bitmap: &[u64],
    window_size: u64,
    maps: &[(u64, u64, u64, u64)],
) -> (HashMap<u64, u64>, NodeSpans, u64) {
    let mut out = HashMap::new();
    let mut dirty_offs: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut unattributed = 0u64;
    let total_pages = window_size >> PAGE_SHIFT;
    for (word_i, word) in bitmap.iter().enumerate() {
        let mut w = *word;
        while w != 0 {
            let bit = w.trailing_zeros() as u64;
            w &= w - 1;
            let page = word_i as u64 * 64 + bit;
            if page >= total_pages {
                break;
            }
            let moff = page << PAGE_SHIFT;
            // Mappings per mount are few; a linear scan beats building an
            // interval index per commit. Window offsets are disjoint, so at
            // most one mapping covers the page.
            match maps
                .iter()
                .find(|(m, l, _, _)| moff >= *m && moff < m.saturating_add(*l))
            {
                Some((m, _, f, node)) => {
                    *out.entry(*node).or_insert(0) += 1;
                    dirty_offs.entry(*node).or_default().push(moff - *m + *f);
                }
                None => unattributed += 1,
            }
        }
    }
    // Coalesce per node into (file_off, len) spans: the page walk is in
    // window order, not file order, so sort first; then merge overlapping
    // (double-mapped file regions) and adjacent page runs.
    let mut spans = NodeSpans::new();
    for (node, mut offs) in dirty_offs {
        offs.sort_unstable();
        let mut list: Vec<(u64, u64)> = Vec::new();
        for start in offs {
            let end = start + (1 << PAGE_SHIFT);
            match list.last_mut() {
                Some(last) if start <= last.0 + last.1 => {
                    if end > last.0 + last.1 {
                        last.1 = end - last.0;
                    }
                }
                _ => list.push((start, end - start)),
            }
        }
        spans.insert(node, list);
    }
    (out, spans, unattributed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_words_roundtrip() {
        // The fork encodes each word as little-endian BYTES: page 0 set =>
        // first byte 01 => "0100000000000000".
        let w = decode_hex_words("0500000000000000ffffffffffffffff").unwrap();
        assert_eq!(w, vec![0x5, u64::MAX]);
        let w = decode_hex_words("0000000000000001").unwrap();
        assert_eq!(w, vec![1u64 << 56]);
        assert!(decode_hex_words("abc").is_err());
        assert!(decode_hex_words("zzzzzzzzzzzzzzzz").is_err());
    }

    #[test]
    fn attribute_pages_to_covering_mapping() {
        // Window 16 MiB = 4096 pages. Mappings `(moffset, len, foffset,
        // node)`: node 7 at moffset 2 MiB len 2 MiB (foffset 0); node 9 at
        // 8 MiB len 2 MiB with foffset 1 MiB.
        let window = 16 << 20;
        let maps = [
            (2u64 << 20, 2u64 << 20, 0u64, 7u64),
            (8u64 << 20, 2u64 << 20, 1u64 << 20, 9u64),
        ];
        let mut bitmap = vec![0u64; (window >> PAGE_SHIFT) as usize / 64];
        let mut set = |page: u64| bitmap[(page / 64) as usize] |= 1 << (page % 64);
        set(512); // first page of node 7's mapping
        set(513);
        set(1023); // last page of node 7
        set(2048); // first page of node 9
        set(100); // no mapping covers it
        set(4095); // past every mapping
        let (got, spans, unattributed) = attribute(&bitmap, window, &maps);
        assert_eq!(got.get(&7), Some(&3));
        assert_eq!(got.get(&9), Some(&1));
        assert_eq!(got.len(), 2);
        assert_eq!(unattributed, 2);
        // Spans are FILE offsets, coalesced: node 7's pages 512+513 merge
        // into one 8 KiB span at file 0; page 1023 (the gap at 514..=1022)
        // is a second span at (1023-512) pages in. Node 9's page shifts by
        // its foffset: window 8 MiB → file 1 MiB.
        assert_eq!(
            spans.get(&7).map(Vec::as_slice),
            Some(&[(0u64, 8192u64), (511 * 4096, 4096)][..])
        );
        assert_eq!(
            spans.get(&9).map(Vec::as_slice),
            Some(&[(1u64 << 20, 4096u64)][..]
        ));
    }

    #[test]
    fn attribute_two_mappings_one_node_shift_each_span() {
        // The gate23 shape: one node holds several live writable mappings
        // (the guest faults a large file in window-sized granules). Window
        // offsets are disjoint, so each dirty page resolves to exactly one
        // mapping, and that mapping's foffset lands the span in file space.
        let window = 16 << 20;
        let maps = [
            (4u64 << 20, 1u64 << 20, 0u64, 7u64),        // file [0, 1 MiB)
            (6u64 << 20, 1u64 << 20, 3u64 << 20, 7u64),  // file [3 MiB, 4 MiB)
        ];
        let mut bitmap = vec![0u64; (window >> PAGE_SHIFT) as usize / 64];
        let mut set = |page: u64| bitmap[(page / 64) as usize] |= 1 << (page % 64);
        set((4 << 20) / 4096 + 2); // node 7's first mapping, 3rd page → file 8192
        set((6 << 20) / 4096 + 1); // node 7's second mapping, 2nd page → file 3 MiB + 4096
        let (got, spans, unattributed) = attribute(&bitmap, window, &maps);
        assert_eq!(got.get(&7), Some(&2));
        assert_eq!(unattributed, 0);
        assert_eq!(
            spans.get(&7).map(Vec::as_slice),
            Some(&[(8192u64, 4096u64), ((3u64 << 20) + 4096, 4096u64)][..]),
            "both spans present, each shifted by its own mapping's foffset"
        );
    }

    #[test]
    fn attribute_overlapping_mappings_of_one_node_merge() {
        // Two mappings of one node covering the SAME file region at
        // different window offsets: their dirty pages merge into one span
        // (the splice must re-read the chunk once, not twice).
        let window = 16 << 20;
        let maps = [
            (3u64 << 20, 1u64 << 20, 0u64, 9u64), // file [0, 1 MiB)
            (5u64 << 20, 1u64 << 20, 0u64, 9u64), // file [0, 1 MiB) again
        ];
        let mut bitmap = vec![0u64; (window >> PAGE_SHIFT) as usize / 64];
        let mut set = |page: u64| bitmap[(page / 64) as usize] |= 1 << (page % 64);
        set((3 << 20) / 4096); // file offset 0 via the first mapping
        set((5 << 20) / 4096 + 1); // file offset 4096 via the second
        set((5 << 20) / 4096); // file offset 0 again via the second (duplicate)
        let (got, spans, unattributed) = attribute(&bitmap, window, &maps);
        assert_eq!(got.get(&9), Some(&3), "counts stay per-page");
        assert_eq!(unattributed, 0);
        assert_eq!(
            spans.get(&9).map(Vec::as_slice),
            Some(&[(0u64, 8192u64)][..]),
            "overlapping/adjacent file pages merge into one span"
        );
    }

    #[test]
    fn attribute_empty_bitmap() {
        let (got, spans, unattributed) = attribute(&[0u64; 4], 1 << 20, &[(0, 1 << 20, 0, 1)]);
        assert!(got.is_empty());
        assert!(spans.is_empty());
        assert_eq!(unattributed, 0);
    }
}

//! Phase 20: seekable compression for pack blob/chunk records (spec:
//! docs/superpowers/specs/2026-08-15-agentvfs-phase20-cas-compression-design.md).
//!
//! A c-record is a STORAGE ENCODING of a plaintext object, never a new
//! object: the index key stays `object_hash(plain_tag, plain_body)`, computed
//! before compression at the encode point. Only `blob`/`chunk` records are
//! compressible; trees/commits/attrs/manifests stay plain.
//!
//! c-record body layout:
//!   le64(plain_len) ‖ u8 algo ‖ u8 unit_shift ‖ le16 unit_count ‖
//!   (unit_count+1) × le32 c_offsets ‖ compressed units concatenated
//!
//! Units compress independently (the ZFile property): a ranged read
//! decompresses only the covering units. Codec policy (P20-F1): the fs half
//! encodes zstd level 3 (algo 2, the 20-S0 ratio pick); the mem half encodes
//! lz4 (algo 1 — 3.7× faster on 4 KiB pages for −7 pts of ratio, the
//! baseline-dump latency pick). Decode supports both.

use crate::error::{CasError, Result};

pub const UNIT_SHIFT: u8 = 17; // 128 KiB units (20-S0: 64 KiB buys nothing)
pub const ALGO_LZ4: u8 = 1; // the mem-half codec (P20-F1)
pub const ALGO_ZSTD: u8 = 2; // the fs-half codec (20-S0 ratio pick)
pub const ZSTD_LEVEL: i32 = 3;
/// Below this body size framing overhead cannot pay: store plain.
const MIN_COMPRESS: usize = 64;
const HEADER_LEN: usize = 8 + 1 + 1 + 2;

/// The compressed-encoding tag for a compressible plaintext tag
/// (`blob` → `cblob`, `chunk` → `cchunk`); `None` = never compressible.
pub fn c_tag(tag: &[u8]) -> Option<Vec<u8>> {
    match tag {
        b"blob" => Some(b"cblob".to_vec()),
        b"chunk" => Some(b"cchunk".to_vec()),
        _ => None,
    }
}

/// The plaintext tag a c-tag encodes; `None` if `tag` is not a c-tag.
pub fn plain_tag(tag: &[u8]) -> Option<&'static [u8]> {
    match tag {
        b"cblob" => Some(b"blob"),
        b"cchunk" => Some(b"chunk"),
        _ => None,
    }
}

struct Header {
    plain_len: u64,
    algo: u8,
    unit_shift: u8,
    offsets: Vec<u32>, // unit_count+1 entries into the units blob
    units_off: usize,  // where the compressed units start in the body
}

fn parse_header(body: &[u8]) -> Result<Header> {
    if body.len() < HEADER_LEN {
        return Err(CasError::Corrupt("c-record: short header".into()));
    }
    let plain_len = u64::from_le_bytes(body[..8].try_into().unwrap());
    let algo = body[8];
    if algo != ALGO_ZSTD && algo != ALGO_LZ4 {
        return Err(CasError::InvalidInput(format!(
            "c-record: unsupported compression algo {algo}"
        )));
    }
    let unit_shift = body[9];
    if unit_shift > 31 {
        return Err(CasError::Corrupt(format!("c-record: unit shift {unit_shift}")));
    }
    let count = u16::from_le_bytes(body[10..12].try_into().unwrap()) as usize;
    let table_len = (count + 1) * 4;
    if body.len() < HEADER_LEN + table_len {
        return Err(CasError::Corrupt("c-record: short offset table".into()));
    }
    let expect_units = if plain_len == 0 {
        0
    } else {
        (plain_len - 1) / (1u64 << unit_shift) + 1
    };
    if count as u64 != expect_units {
        return Err(CasError::Corrupt(format!(
            "c-record: unit count {count} inconsistent with plain_len {plain_len} at shift {unit_shift}"
        )));
    }
    let mut offsets = Vec::with_capacity(count + 1);
    for i in 0..=count {
        let o = HEADER_LEN + i * 4;
        offsets.push(u32::from_le_bytes(body[o..o + 4].try_into().unwrap()));
    }
    let units_off = HEADER_LEN + table_len;
    let units_len = body.len() - units_off;
    if offsets.first() != Some(&0)
        || offsets.last().copied() != Some(units_len as u32)
        || offsets.windows(2).any(|w| w[0] > w[1])
    {
        return Err(CasError::Corrupt("c-record: malformed offset table".into()));
    }
    Ok(Header {
        plain_len,
        algo,
        unit_shift,
        offsets,
        units_off,
    })
}

/// Try to encode `body` as a c-record with the given codec. Returns the
/// c-record body only on a strict size win; `None` means the caller stores
/// plain (the incompressible fallback).
pub fn encode_with(body: &[u8], algo: u8) -> Option<Vec<u8>> {
    if body.len() < MIN_COMPRESS || (algo != ALGO_ZSTD && algo != ALGO_LZ4) {
        return None;
    }
    let unit = 1usize << UNIT_SHIFT;
    let count = body.len().div_ceil(unit);
    if count > u16::MAX as usize {
        return None;
    }
    let mut units = Vec::with_capacity(count);
    let mut cbytes = 0usize;
    for i in 0..count {
        let plain = &body[i * unit..(i * unit + unit).min(body.len())];
        let c = match algo {
            ALGO_ZSTD => zstd::bulk::compress(plain, ZSTD_LEVEL).ok()?,
            _ => lz4::block::compress(plain, None, false).ok()?,
        };
        cbytes += c.len();
        units.push(c);
    }
    let total = HEADER_LEN + (count + 1) * 4 + cbytes;
    if total >= body.len() {
        return None; // incompressible: plain-tag fallback
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.push(algo);
    out.push(UNIT_SHIFT);
    out.extend_from_slice(&(count as u16).to_le_bytes());
    let mut off = 0u32;
    out.extend_from_slice(&off.to_le_bytes());
    for c in &units {
        off += c.len() as u32;
        out.extend_from_slice(&off.to_le_bytes());
    }
    for c in &units {
        out.extend_from_slice(c);
    }
    Some(out)
}

/// `encode_with` at the fs-half codec (zstd-3; 20-S0's ratio pick).
pub fn encode(body: &[u8]) -> Option<Vec<u8>> {
    encode_with(body, ALGO_ZSTD)
}

/// If `tag` is compressible and compression wins, the c-tag + c-record body
/// to store instead of (`tag`, `body`). Codec policy: fs half zstd-3
/// (`encode`), mem half lz4 (the P20-F1 latency pick).
pub fn maybe_encode_with(tag: &[u8], body: &[u8], algo: u8) -> Option<(Vec<u8>, Vec<u8>)> {
    let ctag = c_tag(tag)?;
    let cbody = encode_with(body, algo)?;
    Some((ctag, cbody))
}

/// `maybe_encode_with` at the fs-half codec.
pub fn maybe_encode(tag: &[u8], body: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    maybe_encode_with(tag, body, ALGO_ZSTD)
}

fn decompress_unit(h: &Header, body: &[u8], i: usize) -> Result<Vec<u8>> {
    let start = h.units_off + h.offsets[i] as usize;
    let end = h.units_off + h.offsets[i + 1] as usize;
    let done_before = (i as u64) << h.unit_shift;
    let unit_plain = ((1u64 << h.unit_shift).min(h.plain_len - done_before)) as usize;
    match h.algo {
        ALGO_ZSTD => zstd::bulk::decompress(&body[start..end], unit_plain),
        _ => lz4::block::decompress(&body[start..end], Some(unit_plain as i32)),
    }
    .map_err(|e| CasError::Corrupt(format!("c-record: unit {i} decompress: {e}")))
}

/// Decode a whole c-record body with `prefix` before its plaintext body.
pub fn decode_with_prefix(body: &[u8], prefix: &[u8]) -> Result<Vec<u8>> {
    let h = parse_header(body)?;
    let capacity = prefix.len().checked_add(h.plain_len as usize).ok_or_else(|| {
        CasError::Corrupt("c-record: decoded length exceeds address space".into())
    })?;
    let mut out = Vec::with_capacity(capacity);
    out.extend_from_slice(prefix);
    for i in 0..h.offsets.len() - 1 {
        out.extend_from_slice(&decompress_unit(&h, body, i)?);
    }
    if (out.len() - prefix.len()) as u64 != h.plain_len {
        return Err(CasError::Corrupt(format!(
            "c-record: decoded {} bytes, header says {}",
            out.len() - prefix.len(),
            h.plain_len
        )));
    }
    Ok(out)
}

/// Decode a whole c-record body to its plaintext body.
pub fn decode(body: &[u8]) -> Result<Vec<u8>> {
    decode_with_prefix(body, &[])
}

/// Ranged decode: fill `buf` with plaintext `[offset, offset+buf.len())`;
/// returns the record's plaintext length. Exact-read semantics: a range
/// extending past the plaintext length is `Corrupt` (the pread_chunk rule).
/// An empty read at offset 0 decompresses nothing and just returns the
/// length (the `chunk_len` path).
pub fn decode_range(body: &[u8], offset: u64, buf: &mut [u8]) -> Result<u64> {
    let h = parse_header(body)?;
    if offset + buf.len() as u64 > h.plain_len {
        return Err(CasError::Corrupt(format!(
            "c-record: range [{offset}, +{}) past plaintext length {}",
            buf.len(),
            h.plain_len
        )));
    }
    if buf.is_empty() {
        return Ok(h.plain_len);
    }
    let unit = 1u64 << h.unit_shift;
    let first = (offset / unit) as usize;
    let last = ((offset + buf.len() as u64 - 1) / unit) as usize;
    let mut done = 0usize;
    for i in first..=last {
        let plain = decompress_unit(&h, body, i)?;
        let lo = if i == first { (offset % unit) as usize } else { 0 };
        let take = (plain.len() - lo).min(buf.len() - done);
        buf[done..done + take].copy_from_slice(&plain[lo..lo + take]);
        done += take;
    }
    Ok(h.plain_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(data: &[u8]) {
        let c = encode(data).expect("compressible");
        assert_eq!(decode(&c).unwrap(), data);
        for (off, len) in [(0u64, 1usize), (13, 999), (100_000, 200_000), (131_070, 5)] {
            if off as usize >= data.len() {
                continue;
            }
            let want_end = (off as usize + len).min(data.len());
            let mut buf = vec![0u8; want_end - off as usize];
            let plain_len = decode_range(&c, off, &mut buf).unwrap();
            assert_eq!(plain_len, data.len() as u64);
            assert_eq!(&buf[..], &data[off as usize..want_end]);
        }
    }

    #[test]
    fn lz4_roundtrip_and_cross_algo() {
        let data = compressible_like(900_000);
        let c = encode_with(&data, ALGO_LZ4).expect("compressible");
        assert_eq!(c[8], ALGO_LZ4);
        assert_eq!(decode(&c).unwrap(), data);
        let prefixed = decode_with_prefix(&c, b"chunk").unwrap();
        assert_eq!(&prefixed[..5], b"chunk");
        assert_eq!(&prefixed[5..], data);
        assert_eq!(
            blake3::hash(&prefixed),
            blake3::hash(&[b"chunk".as_slice(), &data].concat())
        );
        let mut buf = vec![0u8; 100_000];
        assert_eq!(decode_range(&c, 131_072, &mut buf).unwrap(), 900_000);
        assert_eq!(&buf[..], &data[131_072..231_072]);
        // zstd stays the fs default
        let z = encode(&data).expect("compressible");
        assert_eq!(z[8], ALGO_ZSTD);
        assert_eq!(decode(&z).unwrap(), data);
    }

    fn compressible_like(len: usize) -> Vec<u8> {
        (0..len).map(|i| b'a' + ((i / 61) % 26) as u8).collect()
    }

    #[test]
    fn roundtrip_various_sizes() {
        let small = b"hello agentvfs hello agentvfs hello agentvfs".repeat(8);
        roundtrip(&small);
        let big: Vec<u8> = (0..3 * (1 << 20) + 7).map(|i| (i / 97) as u8).collect();
        roundtrip(&big);
        let page = vec![0xABu8; 4096];
        roundtrip(&page);
    }

    #[test]
    fn incompressible_falls_back() {
        let mut x = 0x243F6A8885A308D3u64;
        let data: Vec<u8> = (0..300_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        assert!(encode(&data).is_none());
    }

    #[test]
    fn empty_read_returns_length() {
        let data = vec![42u8; 10_000];
        let c = encode(&data).unwrap();
        assert_eq!(decode_range(&c, 0, &mut []).unwrap(), 10_000);
    }

    #[test]
    fn range_past_end_is_corrupt() {
        let data = vec![42u8; 10_000];
        let c = encode(&data).unwrap();
        assert!(decode_range(&c, 9_999, &mut [0u8; 2]).is_err());
    }
}

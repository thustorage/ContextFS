//! v2 attrs side-table. Independent object type (tag `"attrs"`) carrying the
//! per-path metadata that the v1 tree body has no room for: xattrs, device
//! numbers (major/minor), and link-group id (a 32-byte Hash).
//!
//! Format (normative; magic is LITERAL BYTES, never an integer):
//! ```text
//! magic[4] = b"AVAT"
//! count_u32_le
//! repeated record:
//!   tag_u8                    # 1=xattr 2=device 3=link_group
//!   len_u32_le
//!   payload[len]
//! xattr payload:      name_len_u16_le || name || value_len_u32_le || value
//!                     (records sorted by xattr name for hash stability)
//! device payload:     major_u32_le || minor_u32_le
//! link_group payload: group_id_32
//! ```
#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::object_store::ObjectStore;
use crate::working_tree::Entry;

/// Record tag discriminants (spec).
const TAG_XATTR: u8 = 1;
const TAG_DEVICE: u8 = 2;
const TAG_LINK_GROUP: u8 = 3;

/// Side-table for v2 tree entries: extended attributes, a device number, and a
/// link-group identifier. All fields optional; a path may carry any subset.
pub struct AttrsBlock {
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    pub device: Option<(u32, u32)>,
    pub link_group: Option<Hash>,
}

/// Encodes `b` to its on-disk body: `b"AVAT"` magic, record count, then one
/// tagged record per xattr (sorted by name) plus the optional device and
/// link_group records. Deterministic regardless of input xattr order.
pub fn encode_attrs_block(b: &AttrsBlock) -> Result<Vec<u8>> {
    // Sort xattrs by name (bytewise) for hash stability. The input Vec is not
    // mutated; collect references into a sorted scratch Vec.
    let mut xattrs: Vec<&(Vec<u8>, Vec<u8>)> = b.xattrs.iter().collect();
    xattrs.sort_by(|a, c| a.0.cmp(&c.0));
    // Duplicate xattr names are rejected at encode (InvalidInput): two xattrs
    // with the same name cannot coexist on a single path. `zip(skip(1))` yields
    // adjacent (prev, cur) pairs without indexing (deny-indexing holds).
    for (prev, cur) in xattrs.iter().zip(xattrs.iter().skip(1)) {
        if prev.0 == cur.0 {
            return Err(CasError::InvalidInput(format!(
                "duplicate xattr name: {}",
                String::from_utf8_lossy(&prev.0)
            )));
        }
    }

    // Record count = xattrs + device + link_group.
    let count = b.xattrs.len() + b.device.is_some() as usize + b.link_group.is_some() as usize;

    let mut buf = Vec::with_capacity(8);
    // Magic is LITERAL BYTES, never an integer.
    buf.extend_from_slice(b"AVAT");
    buf.extend_from_slice(&(count as u32).to_le_bytes());

    for (name, value) in &xattrs {
        // name_len is u16: validate explicitly (a >64KiB xattr name is not a
        // real-world attribute and would overflow the on-disk field).
        if name.len() > u16::MAX as usize {
            return Err(CasError::InvalidInput(format!(
                "xattr name length {} exceeds u16 maximum",
                name.len()
            )));
        }
        // Build the payload, then prefix tag + length (the record framing).
        let mut payload = Vec::with_capacity(2 + name.len() + 4 + value.len());
        payload.extend_from_slice(&(name.len() as u16).to_le_bytes());
        payload.extend_from_slice(name);
        payload.extend_from_slice(&(value.len() as u32).to_le_bytes());
        payload.extend_from_slice(value);
        buf.push(TAG_XATTR);
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&payload);
    }

    if let Some((major, minor)) = b.device {
        let payload = [major.to_le_bytes(), minor.to_le_bytes()].concat();
        buf.push(TAG_DEVICE);
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&payload);
    }

    if let Some(h) = b.link_group {
        // link_group payload is the 32-byte group id verbatim.
        buf.push(TAG_LINK_GROUP);
        buf.extend_from_slice(&(32u32).to_le_bytes());
        buf.extend_from_slice(&h.0);
    }

    Ok(buf)
}

/// Strict decoder. Validates the `b"AVAT"` literal magic, walks `count`
/// records with bounds checking, and rejects unknown tags, truncation, and
/// payload-size/structure mismatches. Xattrs are returned sorted by name
/// regardless of their order in the body (encoder guarantees sorted, but this
/// re-sorts defensively so a hand-crafted body still yields a canonical form).
pub fn decode_attrs_block(body: &[u8]) -> Result<AttrsBlock> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> Result<&[u8]> {
        if *pos + n > body.len() {
            return Err(CasError::Corrupt("attrs block: truncated".into()));
        }
        let s = body.get(*pos..*pos + n).ok_or_else(|| {
            CasError::Corrupt("attrs block: truncated".into())
        })?;
        *pos += n;
        Ok(s)
    };

    // Magic is LITERAL BYTES, never an integer.
    let magic = take(&mut pos, 4)?;
    if magic != b"AVAT" {
        return Err(CasError::Corrupt("attrs block: bad magic".into()));
    }
    let count = u32::from_le_bytes(take(&mut pos, 4)?.try_into().map_err(|_| {
        CasError::Corrupt("attrs block: count field".into())
    })?) as usize;

    let mut xattrs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut device: Option<(u32, u32)> = None;
    let mut link_group: Option<Hash> = None;

    for _ in 0..count {
        let tag = match take(&mut pos, 1)?.first() {
            Some(t) => *t,
            None => return Err(CasError::Corrupt("attrs block: truncated".into())),
        };
        let len = u32::from_le_bytes(take(&mut pos, 4)?.try_into().map_err(|_| {
            CasError::Corrupt("attrs block: record length field".into())
        })?) as usize;
        let payload = take(&mut pos, len)?;

        match tag {
            TAG_XATTR => {
                // name_len_u16 || name || value_len_u32 || value
                let mut pp = 0usize;
                let ptake = |pp: &mut usize, n: usize| -> Result<&[u8]> {
                    if *pp + n > payload.len() {
                        return Err(CasError::Corrupt(
                            "attrs block: xattr payload truncated".into(),
                        ));
                    }
                    let s = payload.get(*pp..*pp + n).ok_or_else(|| {
                        CasError::Corrupt("attrs block: xattr payload truncated".into())
                    })?;
                    *pp += n;
                    Ok(s)
                };
                let name_len = u16::from_le_bytes(
                    ptake(&mut pp, 2)?.try_into().map_err(|_| {
                        CasError::Corrupt("attrs block: xattr name length".into())
                    })?,
                ) as usize;
                let name = ptake(&mut pp, name_len)?.to_vec();
                let value_len = u32::from_le_bytes(
                    ptake(&mut pp, 4)?.try_into().map_err(|_| {
                        CasError::Corrupt("attrs block: xattr value length".into())
                    })?,
                ) as usize;
                let value = ptake(&mut pp, value_len)?.to_vec();
                if pp != payload.len() {
                    return Err(CasError::Corrupt(
                        "attrs block: trailing bytes in xattr payload".into(),
                    ));
                }
                xattrs.push((name, value));
            }
            TAG_DEVICE => {
                if len != 8 {
                    return Err(CasError::Corrupt(
                        "attrs block: device payload must be 8 bytes".into(),
                    ));
                }
                let mut pp = 0usize;
                let major = u32::from_le_bytes(
                    payload
                        .get(pp..pp + 4)
                        .ok_or_else(|| CasError::Corrupt("attrs block: device major".into()))?
                        .try_into()
                        .map_err(|_| CasError::Corrupt("attrs block: device major".into()))?,
                );
                pp += 4;
                let minor = u32::from_le_bytes(
                    payload
                        .get(pp..pp + 4)
                        .ok_or_else(|| CasError::Corrupt("attrs block: device minor".into()))?
                        .try_into()
                        .map_err(|_| CasError::Corrupt("attrs block: device minor".into()))?,
                );
                device = Some((major, minor));
            }
            TAG_LINK_GROUP => {
                if len != 32 {
                    return Err(CasError::Corrupt(
                        "attrs block: link_group payload must be 32 bytes".into(),
                    ));
                }
                let mut h = [0u8; 32];
                h.copy_from_slice(payload);
                link_group = Some(Hash(h));
            }
            other => {
                return Err(CasError::Corrupt(format!(
                    "attrs block: unknown record tag {other}"
                )))
            }
        }
    }

    if pos != body.len() {
        return Err(CasError::Corrupt(
            "attrs block: trailing bytes after records".into(),
        ));
    }

    // Return xattrs sorted by name (canonical form). The encoder already emits
    // them sorted, so this is a no-op for well-formed bodies; it normalizes
    // hand-crafted input and guarantees the round-trip test's sort assertion.
    xattrs.sort_by(|a, c| a.0.cmp(&c.0));

    Ok(AttrsBlock {
        xattrs,
        device,
        link_group,
    })
}

/// Encodes `b` and writes it to `store` under the `"attrs"` object tag.
pub fn write_attrs_block(store: &ObjectStore, b: &AttrsBlock) -> Result<Hash> {
    let body = encode_attrs_block(b)?;
    store.write_attrs(&body)
}

/// Reads the `"attrs"` object at `h` and decodes it.
pub fn read_attrs_block(store: &ObjectStore, h: &Hash) -> Result<AttrsBlock> {
    let body = store.read_attrs(h)?;
    decode_attrs_block(&body)
}

/// Deterministic link-group id (deviation 4, resolves the spec open question):
/// `group_id = blake3("linkgroup" || content_hash || for each member path in
/// BYTE-SORTED order: len_u32_le || path)`.
///
/// Properties pinned by the tests: deterministic across identical ingestions;
/// stable under unrelated tree changes; changes exactly when membership
/// changes; two groups with identical content but DISJOINT path sets get
/// DISTINCT ids (avoids a false merge that would corrupt st_nlink and write
/// propagation); order-independent in input (we sort before hashing).
///
/// Caller's slice is never mutated — we clone the paths into a scratch Vec
/// and sort the clones bytewise.
pub fn derive_link_group_id(content_hash: &Hash, member_paths: &[Vec<u8>]) -> Hash {
    // Copy + sort bytewise so we never mutate the caller's slice (which may be
    // borrowed / shared). Order-independent input → canonical byte order.
    let mut sorted: Vec<&Vec<u8>> = member_paths.iter().collect();
    sorted.sort_by(|a, b| a.as_slice().cmp(b.as_slice()));

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"linkgroup");
    hasher.update(&content_hash.0);
    for path in &sorted {
        hasher.update(&(path.len() as u32).to_le_bytes());
        hasher.update(path);
    }
    Hash(*hasher.finalize().as_bytes())
}

/// Resolves `entry.attrs` → attrs block → `link_group`. Returns `Ok(None)`
/// when `entry.attrs` is `None` OR the block carries no link_group record.
pub fn read_link_group(store: &ObjectStore, entry: &Entry) -> Result<Option<Hash>> {
    let Some(attrs_h) = entry.attrs else {
        return Ok(None);
    };
    let block = read_attrs_block(store, &attrs_h)?;
    Ok(block.link_group)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attrs_block_roundtrip_sorted_xattrs() {
        let b = AttrsBlock {
            xattrs: vec![
                (b"user.zeta".to_vec(), b"1".to_vec()),
                (b"user.alpha".to_vec(), b"2".to_vec()),
                (b"security.capability".to_vec(), vec![0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            ],
            device: Some((1, 3)), // /dev/null
            link_group: None,
        };
        let body = encode_attrs_block(&b).unwrap();
        assert_eq!(&body[0..4], b"AVAT");
        let back = decode_attrs_block(&body).unwrap();
        // xattrs come back sorted by name regardless of input order
        let names: Vec<&[u8]> = back.xattrs.iter().map(|(n, _)| n.as_slice()).collect();
        assert_eq!(names, vec![b"security.capability".as_slice(), b"user.alpha".as_slice(), b"user.zeta".as_slice()]);
        assert_eq!(back.device, Some((1, 3)));
        assert_eq!(back.link_group, None);
    }

    #[test]
    fn attrs_block_encoding_is_deterministic() {
        let mk = || AttrsBlock {
            xattrs: vec![(b"b".to_vec(), vec![1]), (b"a".to_vec(), vec![2])],
            device: None,
            link_group: Some(crate::hash::object_hash(b"linkgroup", b"id")),
        };
        assert_eq!(encode_attrs_block(&mk()).unwrap(), encode_attrs_block(&mk()).unwrap());
    }

    #[test]
    fn attrs_block_rejects_garbage() {
        assert!(decode_attrs_block(b"").is_err());
        assert!(decode_attrs_block(b"AVAT\xff\xff\xff\xff").is_err());
        let mut b = encode_attrs_block(&AttrsBlock { xattrs: vec![], device: None, link_group: None }).unwrap();
        b[0] = b'X'; // wrong magic
        assert!(decode_attrs_block(&b).is_err());
        let mut t = encode_attrs_block(&AttrsBlock { xattrs: vec![(b"k".to_vec(), b"v".to_vec())], device: None, link_group: None }).unwrap();
        t.truncate(t.len() - 1);
        assert!(decode_attrs_block(&t).is_err());
    }

    #[test]
    fn xattr_value_at_64kib_boundary() {
        let big = vec![0xABu8; 65536];
        let b = AttrsBlock { xattrs: vec![(b"user.big".to_vec(), big.clone())], device: None, link_group: None };
        let back = decode_attrs_block(&encode_attrs_block(&b).unwrap()).unwrap();
        assert_eq!(back.xattrs[0].1, big);
    }
}

//! v2 attrs side-table. Independent object type (tag `"attrs"`) carrying the
//! per-path metadata that the v1 tree body has no room for: xattrs, device
//! numbers (major/minor), and the inode id (a 32-byte Hash).
//!
//! Format (normative; magic is LITERAL BYTES, never an integer):
//! ```text
//! magic[4] = b"AVAT"
//! count_u32_le
//! repeated record:
//!   tag_u8                    # 1=xattr 2=device 3=link_group(legacy) 4=inode_id
//!   len_u32_le
//!   payload[len]
//! xattr payload:      name_len_u16_le || name || value_len_u32_le || value
//!                     (records sorted by xattr name for hash stability)
//! device payload:     major_u32_le || minor_u32_le
//! link_group payload: group_id_32   (LEGACY, decode-only: aliases to inode_id)
//! inode_id payload:   inode_id_32
//! ```
//!
//! Phase 14 (rename-stable identity): every overlay entry carries a minted
//! inode id; it is the NodeKey identity (invariant under rename). Tag 3
//! (`link_group`, the v2 content+membership-derived group id) is accepted by
//! the decoder as an alias for a missing tag 4 so pre-Phase-14 blocks stay
//! readable during migration; the encoder never writes tag 3.
#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use crate::error::{CasError, Result};
use crate::hash::{Hash, ZERO_HASH};
use crate::object_store::ObjectStore;
use crate::working_tree::Entry;

/// Record tag discriminants (spec).
const TAG_XATTR: u8 = 1;
const TAG_DEVICE: u8 = 2;
const TAG_LINK_GROUP: u8 = 3; // legacy, decode-only
const TAG_INODE_ID: u8 = 4;

/// Reserved xattr name marking a hardlink-group member (Phase 14): present
/// in the block IFF the entry's inode id is carried by ≥2 live entries.
/// Mirrors live only at quiesce points — `link()` sets it on every member's
/// block and the last-but-one unlink clears it from the survivor, all inside
/// the identity-lock section. Lets `link_count`/`update_link_group` skip the
/// O(tree) group scan for plain files (the v2 `link_group`-presence
/// discrimination, carried forward). Hidden from guest xattr verbs like the
/// other `agentvfs.*` names.
pub const XATTR_SHARED: &[u8] = b"agentvfs.shared";

/// Whether the block carries the hardlink-group shared marker.
pub fn attrs_shared(b: &AttrsBlock) -> bool {
    b.xattrs.iter().any(|(n, _)| n.as_slice() == XATTR_SHARED)
}

/// Side-table for v2 tree entries: extended attributes, a device number, and
/// the Phase 14 inode id. All fields optional; a path may carry any subset.
/// Clone (17-A): the attrs memo hands out copies of its immutable Arc blocks.
#[derive(Clone, Debug)]
pub struct AttrsBlock {
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    pub device: Option<(u32, u32)>,
    /// The entry's identity: minted at creation (see [`derive_inode_id`]),
    /// propagated to hardlink members at `link()`, invariant under rename.
    /// Decoded from tag 4, or from the legacy tag 3 (v2 link_group id) when
    /// no tag 4 record is present.
    pub inode_id: Option<Hash>,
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

    // Record count = xattrs + device + inode_id.
    let count = b.xattrs.len() + b.device.is_some() as usize + b.inode_id.is_some() as usize;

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

    if let Some(h) = b.inode_id {
        // inode_id payload is the 32-byte id verbatim. The encoder never
        // emits the legacy tag 3: the id IS the identity now (Phase 14).
        buf.push(TAG_INODE_ID);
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
    let mut inode_id: Option<Hash> = None;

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
                // Legacy v2 group id (content+membership-derived). Decodes
                // as an alias for a missing tag 4 so pre-Phase-14 blocks
                // stay readable through migration; a real tag 4 wins.
                if len != 32 {
                    return Err(CasError::Corrupt(
                        "attrs block: link_group payload must be 32 bytes".into(),
                    ));
                }
                let mut h = [0u8; 32];
                h.copy_from_slice(payload);
                if inode_id.is_none() {
                    inode_id = Some(Hash(h));
                }
            }
            TAG_INODE_ID => {
                if len != 32 {
                    return Err(CasError::Corrupt(
                        "attrs block: inode_id payload must be 32 bytes".into(),
                    ));
                }
                let mut h = [0u8; 32];
                h.copy_from_slice(payload);
                inode_id = Some(Hash(h));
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
        inode_id,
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

/// Mint an inode id (Phase 14): deterministic over
/// `blake3("agentvfs-inode" || content_hash_at_creation || len_u32_le ||
/// creation_path)`.
///
/// Properties pinned by the tests: deterministic across identical creation
/// streams (identical ingest + identical op stream ⇒ identical ids ⇒
/// identical tree hashes); unique per live tree — the creation path is in
/// the derivation, so two same-content files at different paths differ;
/// stable for the entry's whole life — renames never re-derive (the id
/// rides the entry's attrs block, and the path input is frozen at mint
/// time). A delete-then-recreate at one path with identical content
/// re-derives the same id, which is safe: `mark_deleted` retires the old
/// key from the reverse map, so the new incarnation mints a fresh nodeid
/// and the old zombie stays reachable by nodeid only.
///
/// Implemented as the salt-0, untagged instance of the kind/salt core
/// below (the empty tag update is a BLAKE3 no-op, so the output is
/// byte-identical to the original untagged formula).
pub fn derive_inode_id(content_hash: &Hash, creation_path: &[u8]) -> Hash {
    derive_inode_id_kind(b"", content_hash, creation_path, 0)
}

/// Kind-tagged variant for entries whose content hash is ZERO_HASH
/// (directories, fifos/devices/sockets): the tag enters the derivation so
/// two ZERO-content entries of DIFFERENT kinds minted at one path can no
/// longer collide into one identity key (the Phase 14 hole the proptest
/// seed exposed: `mknod fifo /d; rename /d /c; mkdir /d` aliased the fifo
/// node as the dir — same `derive(ZERO_HASH, "/d")` on both mints). The
/// dir tag is used at every dir-minting site (mkdir, ensure_ancestors
/// synthesis, rename_dir anchors, ingest), so rollback re-synthesis still
/// re-derives the same id and reuses the surviving node.
///
/// Same-kind same-path-after-rename (the recorded remainder, closed by the
/// Phase 14-followup): two SAME-inputs creations at one path with the
/// first renamed away in between derive the same base id. The mint sites
/// now probe the live table before publishing (vfs.rs `collision_free_id`)
/// and re-derive with `salt` 1,2,… until the id is free; salt 0 is the
/// untagged-formula-identical base, so every recorded derivation is
/// byte-identical when no live collision exists. A same-path live hit is
/// re-synthesis reuse and keeps the base id; a retired (deleted) key is
/// free, so the documented delete-recreate re-derivation is unchanged.
fn derive_inode_id_kind(
    kind_tag: &[u8],
    content_hash: &Hash,
    creation_path: &[u8],
    salt: u64,
) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"agentvfs-inode");
    hasher.update(kind_tag);
    hasher.update(&content_hash.0);
    hasher.update(&(creation_path.len() as u32).to_le_bytes());
    hasher.update(creation_path);
    if salt != 0 {
        // Live-collision re-derivation only: never part of a salt-0 mint.
        hasher.update(b"salt");
        hasher.update(&salt.to_le_bytes());
    }
    Hash(*hasher.finalize().as_bytes())
}

/// Salted variant: called by vfs mint sites ONLY via the live-collision
/// probe (`salt` ≥ 1 there; 0 reproduces the base exactly).
pub fn derive_inode_id_salted(content_hash: &Hash, creation_path: &[u8], salt: u64) -> Hash {
    derive_inode_id_kind(b"", content_hash, creation_path, salt)
}

/// Directory mint: every site that creates a Tree entry's inode id
/// (mkdir, ensure_ancestors, rename_dir anchor, ingest, migration) must
/// use this one formula — re-synthesis reproducibility depends on it.
pub fn derive_dir_inode_id(creation_path: &[u8]) -> Hash {
    derive_inode_id_kind(b"dir", &ZERO_HASH, creation_path, 0)
}

/// Salted dir mint (live-collision probe only).
pub fn derive_dir_inode_id_salted(creation_path: &[u8], salt: u64) -> Hash {
    derive_inode_id_kind(b"dir", &ZERO_HASH, creation_path, salt)
}

/// Special-file mint (fifo/chr/blk/socket): tagged by the S_IFMT bits so
/// same-path specials of different types also differ.
pub fn derive_special_inode_id(sifmt: u32, creation_path: &[u8]) -> Hash {
    let tag_hash = Hash(*blake3::hash(&sifmt.to_le_bytes()).as_bytes());
    derive_inode_id_kind(b"special", &tag_hash, creation_path, 0)
}

/// Salted special mint (live-collision probe only).
pub fn derive_special_inode_id_salted(sifmt: u32, creation_path: &[u8], salt: u64) -> Hash {
    let tag_hash = Hash(*blake3::hash(&sifmt.to_le_bytes()).as_bytes());
    derive_inode_id_kind(b"special", &tag_hash, creation_path, salt)
}

/// Resolves `entry.attrs` → attrs block → `inode_id`. Returns `Ok(None)`
/// when `entry.attrs` is `None` OR the block carries no inode id (a
/// pre-Phase-14 entry not yet migrated — a corruption class post-migration,
/// which the resolution path fails loudly).
pub fn read_inode_id(store: &ObjectStore, entry: &Entry) -> Result<Option<Hash>> {
    let Some(attrs_h) = entry.attrs else {
        return Ok(None);
    };
    let block = read_attrs_block(store, &attrs_h)?;
    Ok(block.inode_id)
}

/// Group-discriminating resolver: `Some(id)` only when the entry is a
/// marked hardlink-group member (the `agentvfs.shared` xattr), `None` for
/// plain files — so `link_count`/`update_link_group` keep their plain-file
/// early return and only marked groups pay the O(tree) member scan.
pub fn read_shared_id(store: &ObjectStore, entry: &Entry) -> Result<Option<Hash>> {
    let Some(attrs_h) = entry.attrs else {
        return Ok(None);
    };
    let block = read_attrs_block(store, &attrs_h)?;
    if attrs_shared(&block) {
        Ok(block.inode_id)
    } else {
        Ok(None)
    }
}

/// Per-operation attrs-block memo. Attrs blocks are immutable
/// content-addressed objects, so one decode serves every read of the same
/// hash inside one operation. A merge plan needs the same block many times:
/// rename detection flattens base, ours and theirs — asking each entry for
/// its inode id and then for its hardlink marker — and the identity pass
/// walks the merged tree again. Without a memo that is eight attrs reads
/// per path per fan-in step, six of them the very same block.
#[derive(Default)]
pub struct AttrsMemo {
    blocks: std::collections::HashMap<Hash, AttrsBlock>,
}

impl AttrsMemo {
    pub fn new() -> Self {
        Self::default()
    }

    /// The block for `hash`, decoded once per memo.
    pub fn block(&mut self, store: &ObjectStore, hash: &Hash) -> Result<AttrsBlock> {
        if let Some(block) = self.blocks.get(hash) {
            return Ok(block.clone());
        }
        let block = read_attrs_block(store, hash)?;
        self.blocks.insert(*hash, block.clone());
        Ok(block)
    }

    /// [`read_inode_id`] through the memo.
    pub fn inode_id(&mut self, store: &ObjectStore, entry: &Entry) -> Result<Option<Hash>> {
        match entry.attrs {
            Some(hash) => Ok(self.block(store, &hash)?.inode_id),
            None => Ok(None),
        }
    }

    /// [`read_shared_id`] through the memo.
    pub fn shared_id(&mut self, store: &ObjectStore, entry: &Entry) -> Result<Option<Hash>> {
        let Some(hash) = entry.attrs else {
            return Ok(None);
        };
        let block = self.block(store, &hash)?;
        Ok(if attrs_shared(&block) {
            block.inode_id
        } else {
            None
        })
    }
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
            inode_id: None,
        };
        let body = encode_attrs_block(&b).expect("encode_attrs_block");
        assert_eq!(body.get(0..4).expect("attrs magic"), b"AVAT");
        let back = decode_attrs_block(&body).expect("decode_attrs_block");
        // xattrs come back sorted by name regardless of input order
        let names: Vec<&[u8]> = back.xattrs.iter().map(|(n, _)| n.as_slice()).collect();
        assert_eq!(names, vec![b"security.capability".as_slice(), b"user.alpha".as_slice(), b"user.zeta".as_slice()]);
        assert_eq!(back.device, Some((1, 3)));
        assert_eq!(back.inode_id, None);
    }

    #[test]
    fn inode_id_roundtrip_and_legacy_link_group_alias() {
        let id = crate::hash::object_hash(b"inode", b"id");
        let b = AttrsBlock {
            xattrs: vec![],
            device: None,
            inode_id: Some(id),
        };
        let body = encode_attrs_block(&b).expect("encode_attrs_block");
        // the encoder emits tag 4, never the legacy tag 3
        assert_eq!(*body.get(8).expect("tag byte"), 4);
        assert_eq!(
            decode_attrs_block(&body)
                .expect("decode_attrs_block")
                .inode_id,
            Some(id)
        );
        // a hand-crafted legacy tag-3 record decodes into inode_id
        let mut legacy = b"AVAT".to_vec();
        legacy.extend_from_slice(&1u32.to_le_bytes());
        legacy.push(3);
        legacy.extend_from_slice(&32u32.to_le_bytes());
        legacy.extend_from_slice(&id.0);
        assert_eq!(
            decode_attrs_block(&legacy)
                .expect("decode_attrs_block")
                .inode_id,
            Some(id)
        );
        // tag 4 wins when both are present
        let mut both = b"AVAT".to_vec();
        both.extend_from_slice(&2u32.to_le_bytes());
        both.push(3);
        both.extend_from_slice(&32u32.to_le_bytes());
        both.extend_from_slice(&[0xAA; 32]);
        both.push(4);
        both.extend_from_slice(&32u32.to_le_bytes());
        both.extend_from_slice(&id.0);
        assert_eq!(
            decode_attrs_block(&both)
                .expect("decode_attrs_block")
                .inode_id,
            Some(id)
        );
    }

    #[test]
    fn derive_inode_id_deterministic_and_path_unique() {
        let c = crate::hash::object_hash(b"blob", b"data");
        assert_eq!(derive_inode_id(&c, b"/a"), derive_inode_id(&c, b"/a"));
        // two same-content files at different paths get distinct ids
        assert_ne!(derive_inode_id(&c, b"/a"), derive_inode_id(&c, b"/b"));
        // the path input is frozen at mint time: renames never re-derive,
        // so identity is invariant under moves by construction
        let other = crate::hash::object_hash(b"blob", b"other");
        assert_ne!(derive_inode_id(&c, b"/a"), derive_inode_id(&other, b"/a"));
    }

    #[test]
    /// Phase 14-followup: salt 0 is byte-identical to the base formula for
    /// every kind wrapper (the empty tag update is a BLAKE3 no-op), and
    /// salted derivations are deterministic and distinct per salt.
    fn salted_derivation_zero_matches_base() {
        let c = crate::hash::object_hash(b"blob", b"data");
        assert_eq!(derive_inode_id_salted(&c, b"/a", 0), derive_inode_id(&c, b"/a"));
        assert_eq!(derive_dir_inode_id_salted(b"/a", 0), derive_dir_inode_id(b"/a"));
        assert_eq!(
            derive_special_inode_id_salted(libc::S_IFIFO, b"/a", 0),
            derive_special_inode_id(libc::S_IFIFO, b"/a")
        );
        assert_ne!(derive_inode_id_salted(&c, b"/a", 1), derive_inode_id(&c, b"/a"));
        assert_eq!(
            derive_inode_id_salted(&c, b"/a", 1),
            derive_inode_id_salted(&c, b"/a", 1)
        );
        assert_ne!(
            derive_inode_id_salted(&c, b"/a", 1),
            derive_inode_id_salted(&c, b"/a", 2)
        );
        // salts never collide across kind tags either
        assert_ne!(
            derive_dir_inode_id_salted(b"/a", 1),
            derive_special_inode_id_salted(libc::S_IFIFO, b"/a", 1)
        );
    }

    #[test]
    fn attrs_block_encoding_is_deterministic() {
        let mk = || AttrsBlock {
            xattrs: vec![(b"b".to_vec(), vec![1]), (b"a".to_vec(), vec![2])],
            device: None,
            inode_id: Some(crate::hash::object_hash(b"inode", b"id")),
        };
        assert_eq!(
            encode_attrs_block(&mk()).expect("encode_attrs_block"),
            encode_attrs_block(&mk()).expect("encode_attrs_block")
        );
    }

    #[test]
    fn attrs_block_rejects_garbage() {
        assert!(decode_attrs_block(b"").is_err());
        assert!(decode_attrs_block(b"AVAT\xff\xff\xff\xff").is_err());
        let mut b = encode_attrs_block(&AttrsBlock {
            xattrs: vec![],
            device: None,
            inode_id: None,
        })
        .expect("encode_attrs_block");
        *b.first_mut().expect("non-empty block") = b'X'; // wrong magic
        assert!(decode_attrs_block(&b).is_err());
        let mut t = encode_attrs_block(&AttrsBlock {
            xattrs: vec![(b"k".to_vec(), b"v".to_vec())],
            device: None,
            inode_id: None,
        })
        .expect("encode_attrs_block");
        t.truncate(t.len() - 1);
        assert!(decode_attrs_block(&t).is_err());
        // unknown tags still reject loudly (the pre-v3 daemon failure mode)
        let mut u = b"AVAT".to_vec();
        u.extend_from_slice(&1u32.to_le_bytes());
        u.push(99);
        u.extend_from_slice(&0u32.to_le_bytes());
        assert!(decode_attrs_block(&u).is_err());
    }

    #[test]
    fn xattr_value_at_64kib_boundary() {
        let big = vec![0xABu8; 65536];
        let b = AttrsBlock {
            xattrs: vec![(b"user.big".to_vec(), big.clone())],
            device: None,
            inode_id: None,
        };
        let back = decode_attrs_block(&encode_attrs_block(&b).expect("encode_attrs_block"))
            .expect("decode_attrs_block");
        assert_eq!(back.xattrs.first().expect("one xattr").1, big);
    }
}

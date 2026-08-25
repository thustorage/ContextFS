//! 32-byte blake3 object hashes. Mirrors src/cas/hash.h.
//! Domain separation is the raw ASCII type tag with NO separator byte:
//! hash = blake3(tag || body)   (object_store.cpp:147-156)

use std::fmt;

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Hash(pub [u8; 32]);

pub const ZERO_HASH: Hash = Hash([0u8; 32]);

impl Hash {
    pub fn is_zero(&self) -> bool {
        *self == ZERO_HASH
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hash_to_hex(self))
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({})", hash_to_hex(self))
    }
}

/// Lowercase, no separators (hash.h:14-20).
pub fn hash_to_hex(h: &Hash) -> String {
    let mut s = String::with_capacity(64);
    for b in h.0.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Strict form used by refs: exactly 64 hex chars, either case
/// (hash.h:32-47).
pub fn hex_to_hash_strict(s: &str) -> Option<Hash> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(Hash(out))
}

/// blake3(tag || body). The Rust blake3 crate matches the vendored C
/// implementation for single-shot 32-byte output.
pub fn object_hash(tag: &[u8], body: &[u8]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(tag);
    hasher.update(body);
    Hash(*hasher.finalize().as_bytes())
}

/// blake3(tag || part1 || part2) — the incremental form of `object_hash`
/// for callers that stream a record body without materializing it (the live
/// split's zero-copy page hashing reads the 4 KiB straight out of the guest
/// mapping). Byte-identical digest to `object_hash(tag, &(part1 ++ part2))`.
pub fn object_hash_parts(tag: &[u8], part1: &[u8], part2: &[u8]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(tag);
    hasher.update(part1);
    hasher.update(part2);
    Hash(*hasher.finalize().as_bytes())
}

/// Serde form: the lowercase hex string (Phase 6 state blobs; spec: hashes
/// serialize as hex). Deserialization is the strict ref form (exactly 64 hex
/// chars, either case).
impl serde::Serialize for Hash {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hash_to_hex(self))
    }
}

impl<'de> serde::Deserialize<'de> for Hash {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <String as serde::Deserialize>::deserialize(d)?;
        hex_to_hash_strict(&s).ok_or_else(|| serde::de::Error::custom("invalid hash hex"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors computed with the vendored C blake3 (include/blake3/) — the same
    // values the C++ ObjectStore produces.
    #[test]
    fn blake3_vectors_match_cpp() {
        assert_eq!(
            hash_to_hex(&object_hash(b"", b"")),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        // empty blob object: blake3("blob" || le64(0))
        assert_eq!(
            hash_to_hex(&object_hash(b"blob", &0u64.to_le_bytes())),
            "12d1e4d4ed52c028ac90064c1b4bbf9dce1180e81c8041a68408c4aee348febd"
        );
        // blob "hello": blake3("blob" || le64(5) || "hello")
        let mut body = 5u64.to_le_bytes().to_vec();
        body.extend_from_slice(b"hello");
        assert_eq!(
            hash_to_hex(&object_hash(b"blob", &body)),
            "31d98ddb6f86db5ea120f9689d5f45275f4a5eebb159422ece0848f24f38fd18"
        );
        // empty tree object: blake3("tree" || le32(0))
        assert_eq!(
            hash_to_hex(&object_hash(b"tree", &0u32.to_le_bytes())),
            "a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42"
        );
    }

    #[test]
    fn object_hash_parts_matches_the_concatenated_form() {
        let mut body = 5u64.to_le_bytes().to_vec();
        body.extend_from_slice(b"hello");
        let joined = object_hash(b"blob", &body);
        assert_eq!(
            object_hash_parts(b"blob", &body[..4], &body[4..]),
            joined,
            "incremental parts hashing must equal the single-shot form"
        );
        assert_eq!(
            object_hash_parts(b"blob", &[], &body),
            joined,
            "empty prefix part is the same stream"
        );
    }

    #[test]
    fn hex_roundtrip_and_strictness() {
        let h = object_hash(b"tree", &0u32.to_le_bytes());
        let hex = hash_to_hex(&h);
        assert_eq!(hex.len(), 64);
        assert_eq!(hex_to_hash_strict(&hex), Some(h));
        assert_eq!(hex_to_hash_strict(&hex.to_uppercase()), Some(h));
        assert_eq!(hex_to_hash_strict(&hex[..63]), None); // short
        assert_eq!(hex_to_hash_strict("zzzz"), None); // not hex
        assert_eq!(ZERO_HASH, Hash([0u8; 32]));
    }

    #[test]
    fn serde_is_hex_string() {
        let h = object_hash(b"blob", &0u64.to_le_bytes());
        let json = serde_json::to_string(&h).unwrap();
        assert_eq!(json, format!("\"{}\"", hash_to_hex(&h)));
        let back: Hash = serde_json::from_str(&json).unwrap();
        assert_eq!(back, h);
        assert!(serde_json::from_str::<Hash>("\"zzzz\"").is_err());
    }
}

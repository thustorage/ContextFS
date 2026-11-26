//! Binary format detection and validation (P-rename/policy task, part D).
//!
//! Binary blobs are never byte-merged by the core. A binary merge plugin may
//! run only for a format that is (a) registered in a [`FormatRegistry`] by
//! explicit operator configuration, (b) detected in the base blob by magic
//! bytes, and (c) covered by a built-in structural validator. Plugin output
//! is accepted ("Take") only after the same validator accepts the output
//! bytes; anything else is a conflict with the reason recorded in the merge
//! decision report.
//!
//! The validator is STRUCTURAL, by design and by budget: signatures,
//! bounds, offset sanity, entry uniqueness, and CRC-32 verification for
//! STORED (uncompressed) entries. DEFLATE payloads are verified
//! structurally only — the core deliberately does not ship an inflate
//! implementation, and a plugin cannot smuggle an undetected structural
//! break past the EOCD/central-directory/local-header walk.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{CasError, Result};

/// Built-in validator names. A binary plugin may only be registered for a
/// format that appears here; unknown formats fail closed at registration.
pub const VALIDATED_FORMATS: &[&str] = &["zip"];

/// One detected binary format: magic bytes at a fixed offset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatDescriptor {
    /// Registry key, e.g. `"zip"`. Must name a validator in
    /// [`VALIDATED_FORMATS`].
    pub name: String,
    pub magic_offset: u64,
    pub magic: Vec<u8>,
}

/// Explicitly registered format detectors. Registration order is irrelevant:
/// detection iterates formats in sorted-name order and returns the first
/// match, so the outcome is deterministic even if two magics overlap.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatRegistry {
    formats: BTreeMap<String, FormatDescriptor>,
}

impl FormatRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a detector. Fails closed on unknown validator names, empty
    /// or oversized magics, and out-of-range offsets.
    pub fn register(&mut self, descriptor: FormatDescriptor) -> Result<()> {
        if !VALIDATED_FORMATS.contains(&descriptor.name.as_str()) {
            return Err(CasError::InvalidInput(format!(
                "binary format {:?} has no core validator (supported: {VALIDATED_FORMATS:?})",
                descriptor.name
            )));
        }
        if descriptor.magic.is_empty() || descriptor.magic.len() > 16 {
            return Err(CasError::InvalidInput(format!(
                "binary format {:?} magic must be 1..=16 bytes",
                descriptor.name
            )));
        }
        if descriptor.magic_offset > 4096 {
            return Err(CasError::InvalidInput(format!(
                "binary format {:?} magic_offset must be within 4096",
                descriptor.name
            )));
        }
        self.formats.insert(descriptor.name.clone(), descriptor);
        Ok(())
    }

    /// Detect the format of a blob by magic bytes, in sorted-name order.
    pub fn detect(&self, bytes: &[u8]) -> Option<&FormatDescriptor> {
        self.formats.values().find(|descriptor| {
            let start = descriptor.magic_offset as usize;
            let end = start + descriptor.magic.len();
            end <= bytes.len() && &bytes[start..end] == descriptor.magic.as_slice()
        })
    }

    pub fn get(&self, name: &str) -> Option<&FormatDescriptor> {
        self.formats.get(name)
    }

    pub fn names(&self) -> Vec<String> {
        self.formats.keys().cloned().collect()
    }
}

/// Bounds for structural ZIP validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipValidationLimits {
    pub max_entries: usize,
    pub max_entry_bytes: u64,
}

impl Default for ZipValidationLimits {
    fn default() -> Self {
        ZipValidationLimits {
            max_entries: 65535,
            max_entry_bytes: 256 * 1024 * 1024,
        }
    }
}

/// Structural summary of one ZIP entry (names sorted, duplicates rejected).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipEntrySummary {
    pub name: String,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub method: u16,
    /// True when the entry is STORED and its CRC-32 was verified.
    pub crc32_verified: bool,
}

/// Result of a successful structural validation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipSummary {
    pub entries: Vec<ZipEntrySummary>,
}

const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const LOCAL_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const EOCD_LEN: usize = 22;
const CD_LEN: usize = 46;
const LOCAL_LEN: usize = 30;

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?))
}

/// CRC-32 (IEEE 802.3 reflected, as used by ZIP). Small bitwise
/// implementation: verification is bounded by the per-entry byte budget.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Validate a ZIP archive's structure: EOCD, central directory walk,
/// local header cross-check, per-entry bounds, unique non-empty names, and
/// CRC-32 for STORED entries, including entries using data descriptors.
/// Zip64 (0xFFFF/0xFFFFFFFF sentinels) is rejected — fail-closed.
pub fn validate_zip(bytes: &[u8], limits: &ZipValidationLimits) -> Result<ZipSummary> {
    let len = bytes.len();
    if len < EOCD_LEN {
        return Err(CasError::InvalidInput("zip: shorter than an EOCD".into()));
    }
    // Backwards EOCD scan over the maximum possible comment tail.
    let scan_from = len.saturating_sub(EOCD_LEN + 65_535);
    let eocd = (scan_from..=len - EOCD_LEN)
        .rev()
        .find(|offset| &bytes[*offset..offset + 4] == EOCD_SIG.as_slice())
        .ok_or_else(|| CasError::InvalidInput("zip: EOCD signature not found".into()))?;
    let entries_total = u16_at(bytes, eocd + 10).ok_or_else(|| bad("zip: truncated EOCD"))? as usize;
    let cd_size = u32_at(bytes, eocd + 12).ok_or_else(|| bad("zip: truncated EOCD"))? as u64;
    let cd_offset = u32_at(bytes, eocd + 16).ok_or_else(|| bad("zip: truncated EOCD"))? as u64;
    let comment_len =
        u16_at(bytes, eocd + 20).ok_or_else(|| bad("zip: truncated EOCD"))? as usize;
    if eocd + 22 + comment_len != len {
        return Err(bad("zip: EOCD comment length does not reach end of file"));
    }
    // Zip64 sentinels fail closed.
    if entries_total == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err(bad("zip: zip64 records are not supported"));
    }
    if entries_total > limits.max_entries {
        return Err(bad(&format!(
            "zip: {} entries exceed the {} entry budget",
            entries_total, limits.max_entries
        )));
    }
    let cd_start = cd_offset as usize;
    let cd_end = cd_start
        .checked_add(cd_size as usize)
        .ok_or_else(|| bad("zip: central directory size overflow"))?;
    if cd_end != eocd {
        return Err(bad("zip: central directory does not end exactly at the EOCD"));
    }

    let mut cursor = cd_start;
    let mut names: BTreeMap<String, ()> = BTreeMap::new();
    let mut entries = Vec::with_capacity(entries_total);
    for _ in 0..entries_total {
        if cursor + CD_LEN > cd_end || &bytes[cursor..cursor + 4] != CD_SIG.as_slice() {
            return Err(bad("zip: central directory entry signature mismatch"));
        }
        let flags = u16_at(bytes, cursor + 8).ok_or_else(|| bad("zip: truncated CD entry"))?;
        let method = u16_at(bytes, cursor + 10).ok_or_else(|| bad("zip: truncated CD entry"))?;
        let crc = u32_at(bytes, cursor + 16).ok_or_else(|| bad("zip: truncated CD entry"))?;
        let compressed = u32_at(bytes, cursor + 20).ok_or_else(|| bad("zip: truncated CD entry"))? as u64;
        let uncompressed =
            u32_at(bytes, cursor + 24).ok_or_else(|| bad("zip: truncated CD entry"))? as u64;
        let name_len =
            u16_at(bytes, cursor + 28).ok_or_else(|| bad("zip: truncated CD entry"))? as usize;
        let extra_len =
            u16_at(bytes, cursor + 30).ok_or_else(|| bad("zip: truncated CD entry"))? as usize;
        let comment_len_entry =
            u16_at(bytes, cursor + 32).ok_or_else(|| bad("zip: truncated CD entry"))? as usize;
        let local_offset =
            u32_at(bytes, cursor + 42).ok_or_else(|| bad("zip: truncated CD entry"))? as u64;
        let name_start = cursor + CD_LEN;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| bad("zip: CD entry name length overflow"))?;
        if name_end > cd_end {
            return Err(bad("zip: CD entry name exceeds the central directory"));
        }
        let name = String::from_utf8(bytes[name_start..name_end].to_vec())
            .map_err(|_| bad("zip: entry name is not UTF-8"))?;
        if name.is_empty() || name.contains('\0') {
            return Err(bad("zip: empty or NUL entry name"));
        }
        if names.insert(name.clone(), ()).is_some() {
            return Err(bad(&format!("zip: duplicate entry name {name:?}")));
        }
        if compressed > limits.max_entry_bytes || uncompressed > limits.max_entry_bytes {
            return Err(bad(&format!(
                "zip: entry {name:?} exceeds the per-entry byte budget"
            )));
        }

        // Local header cross-check.
        let local = local_offset as usize;
        if local + LOCAL_LEN > cd_start || &bytes[local..local + 4] != LOCAL_SIG.as_slice() {
            return Err(bad(&format!(
                "zip: entry {name:?} local header missing or out of range"
            )));
        }
        let local_flags = u16_at(bytes, local + 6).ok_or_else(|| bad("zip: truncated local header"))?;
        let local_method = u16_at(bytes, local + 8).ok_or_else(|| bad("zip: truncated local header"))?;
        let local_crc = u32_at(bytes, local + 14).ok_or_else(|| bad("zip: truncated local header"))?;
        let local_compressed = u32_at(bytes, local + 18).ok_or_else(|| bad("zip: truncated local header"))? as u64;
        let local_uncompressed = u32_at(bytes, local + 22).ok_or_else(|| bad("zip: truncated local header"))? as u64;
        if flags & 0x1 != 0 {
            return Err(bad(&format!("zip: entry {name:?} is encrypted")));
        }
        if local_flags != flags || local_method != method {
            return Err(bad(&format!(
                "zip: entry {name:?} local flags/method differ from the central directory"
            )));
        }
        if flags & 0x8 == 0 {
            if local_crc != crc || local_compressed != compressed || local_uncompressed != uncompressed {
                return Err(bad(&format!(
                    "zip: entry {name:?} local CRC/sizes differ from the central directory"
                )));
            }
        } else if (local_crc != 0 && local_crc != crc)
            || (local_compressed != 0 && local_compressed != compressed)
            || (local_uncompressed != 0 && local_uncompressed != uncompressed)
        {
            return Err(bad(&format!(
                "zip: entry {name:?} local data-descriptor fields differ from the central directory"
            )));
        }
        let local_name_len = u16_at(bytes, local + 26).ok_or_else(|| bad("zip: truncated local header"))? as usize;
        let local_extra_len = u16_at(bytes, local + 28).ok_or_else(|| bad("zip: truncated local header"))? as usize;
        let local_name_end = local
            .checked_add(LOCAL_LEN)
            .and_then(|offset| offset.checked_add(local_name_len))
            .ok_or_else(|| bad("zip: local header length overflow"))?;
        if local_name_end > cd_start || bytes[local + LOCAL_LEN..local_name_end] != bytes[name_start..name_end] {
            return Err(bad(&format!(
                "zip: entry {name:?} local name differs from the central directory"
            )));
        }
        let data_start = local_name_end
            .checked_add(local_extra_len)
            .ok_or_else(|| bad("zip: local header length overflow"))?;
        let data_end = data_start
            .checked_add(compressed as usize)
            .ok_or_else(|| bad("zip: entry data length overflow"))?;
        if data_end > cd_start {
            return Err(bad(&format!(
                "zip: entry {name:?} data runs into the central directory"
            )));
        }
        let mut crc32_verified = false;
        if method == 0 {
            if compressed != uncompressed {
                return Err(bad(&format!(
                    "zip: entry {name:?} has different stored compressed/uncompressed sizes"
                )));
            }
            let actual = crc32(&bytes[data_start..data_end]);
            if actual != crc {
                return Err(bad(&format!(
                    "zip: entry {name:?} stored CRC-32 mismatch"
                )));
            }
            crc32_verified = true;
        }
        entries.push(ZipEntrySummary {
            name,
            compressed_size: compressed,
            uncompressed_size: uncompressed,
            method,
            crc32_verified,
        });
        cursor = name_end + extra_len + comment_len_entry;
    }
    if cursor != cd_end {
        return Err(bad("zip: central directory length does not match the entry walk"));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(ZipSummary { entries })
}

/// Dispatch to the built-in validator by registered format name. Unknown
/// formats fail closed (registration already prevents this; the check
/// keeps the dispatch honest).
pub fn validate_format(
    format: &str,
    bytes: &[u8],
    limits: &ZipValidationLimits,
) -> Result<FormatSummary> {
    match format {
        "zip" => validate_zip(bytes, limits).map(FormatSummary::Zip),
        other => Err(CasError::InvalidInput(format!(
            "binary format {other:?} has no core validator"
        ))),
    }
}

/// Validator output, one variant per validated format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FormatSummary {
    Zip(ZipSummary),
}

fn bad(reason: &str) -> CasError {
    CasError::InvalidInput(reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        // Minimal stored (uncompressed) ZIP writer for tests: local headers
        // + data + central directory + EOCD. Deterministic bytes.
        let mut out = Vec::new();
        let mut central = Vec::new();
        let mut records = Vec::new();
        for (name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32(data);
            let name_bytes = name.as_bytes();
            out.extend_from_slice(&LOCAL_SIG);
            out.extend_from_slice(&0u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);
            records.push((offset, crc, data.len() as u32, name_bytes));
        }
        let cd_offset = out.len() as u32;
        for (offset, crc, size, name_bytes) in &records {
            central.extend_from_slice(&CD_SIG);
            central.extend_from_slice(&0u16.to_le_bytes()); // version made
            central.extend_from_slice(&0u16.to_le_bytes()); // version need
            central.extend_from_slice(&0u16.to_le_bytes()); // flags
            central.extend_from_slice(&0u16.to_le_bytes()); // method
            central.extend_from_slice(&0u16.to_le_bytes()); // time
            central.extend_from_slice(&0u16.to_le_bytes()); // date
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra
            central.extend_from_slice(&0u16.to_le_bytes()); // comment
            central.extend_from_slice(&0u16.to_le_bytes()); // disk
            central.extend_from_slice(&0u16.to_le_bytes()); // int attrs
            central.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&EOCD_SIG);
        out.extend_from_slice(&0u16.to_le_bytes()); // disk
        out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
        out.extend_from_slice(&(records.len() as u16).to_le_bytes());
        out.extend_from_slice(&(records.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out
    }

    #[test]
    fn crc32_matches_known_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"The quick brown fox jumps over the lazy dog"), 0x414F_A339);
    }

    #[test]
    fn validates_stored_zip_and_rejects_tampering() {
        let zip = stored_zip(&[("a.txt", b"hello"), ("dir/b.txt", b"world!")]);
        let summary = validate_zip(&zip, &ZipValidationLimits::default()).unwrap();
        assert_eq!(summary.entries.len(), 2);
        assert_eq!(summary.entries[0].name, "a.txt");
        assert!(summary.entries.iter().all(|entry| entry.crc32_verified));

        // Flip one stored byte: CRC must catch it.
        let mut tampered = zip.clone();
        let pos = tampered.windows(5).position(|w| w == b"hello").unwrap();
        tampered[pos] = b'H';
        assert!(validate_zip(&tampered, &ZipValidationLimits::default()).is_err());

        // Truncated EOCD.
        assert!(validate_zip(&zip[..zip.len() - 4], &ZipValidationLimits::default()).is_err());

        // Not a zip at all.
        assert!(validate_zip(b"definitely not a zip", &ZipValidationLimits::default()).is_err());

        // Entry budget enforced.
        let limits = ZipValidationLimits { max_entries: 1, ..ZipValidationLimits::default() };
        assert!(validate_zip(&zip, &limits).is_err());
    }

    #[test]
    fn stored_data_descriptor_still_checks_crc() {
        let mut zip = stored_zip(&[("a", b"hello")]);
        let eocd = zip.len() - EOCD_LEN;
        let cd_offset = u32_at(&zip, eocd + 16).unwrap() as usize;
        let crc = crc32(b"hello");
        zip[6..8].copy_from_slice(&8u16.to_le_bytes());
        zip[cd_offset + 8..cd_offset + 10].copy_from_slice(&8u16.to_le_bytes());
        zip[14..26].fill(0);

        let mut descriptor = vec![0x50, 0x4b, 0x07, 0x08];
        descriptor.extend_from_slice(&crc.to_le_bytes());
        descriptor.extend_from_slice(&5u32.to_le_bytes());
        descriptor.extend_from_slice(&5u32.to_le_bytes());
        zip.splice(cd_offset..cd_offset, descriptor);
        let eocd = zip.len() - EOCD_LEN;
        zip[eocd + 16..eocd + 20].copy_from_slice(&((cd_offset + 16) as u32).to_le_bytes());

        let summary = validate_zip(&zip, &ZipValidationLimits::default()).unwrap();
        assert!(summary.entries[0].crc32_verified);
        zip[31] = b'j';
        assert!(validate_zip(&zip, &ZipValidationLimits::default()).is_err());
    }

    #[test]
    fn local_header_must_match_the_central_directory() {
        let zip = stored_zip(&[("a", b"hello")]);
        let mut wrong_name = zip.clone();
        wrong_name[30] = b'b';
        assert!(validate_zip(&wrong_name, &ZipValidationLimits::default()).is_err());

        let mut wrong_method = zip.clone();
        wrong_method[8..10].copy_from_slice(&8u16.to_le_bytes());
        assert!(validate_zip(&wrong_method, &ZipValidationLimits::default()).is_err());

        let mut wrong_size = zip;
        wrong_size[18..22].copy_from_slice(&4u32.to_le_bytes());
        assert!(validate_zip(&wrong_size, &ZipValidationLimits::default()).is_err());
    }

    #[test]
    fn rejects_duplicate_and_zip64_sentinels() {
        let zip = stored_zip(&[("same", b"1"), ("same", b"2")]);
        // The stored_zip helper writes both entries; validator must reject
        // the duplicate name.
        assert!(validate_zip(&zip, &ZipValidationLimits::default()).is_err());

        let mut zip64 = stored_zip(&[("a", b"data")]);
        // Set the entries-total sentinel.
        let eocd = zip64.len() - EOCD_LEN;
        zip64[eocd + 10] = 0xFF;
        zip64[eocd + 11] = 0xFF;
        assert!(validate_zip(&zip64, &ZipValidationLimits::default()).is_err());
    }

    #[test]
    fn format_registry_detection_is_deterministic() {
        let mut registry = FormatRegistry::new();
        assert!(registry
            .register(FormatDescriptor {
                name: "zip".into(),
                magic_offset: 0,
                magic: b"PK\x03\x04".to_vec(),
            })
            .is_ok());
        // Unknown validator name fails closed.
        assert!(registry
            .register(FormatDescriptor {
                name: "sqlite".into(),
                magic_offset: 0,
                magic: b"SQLite".to_vec(),
            })
            .is_err());
        let zip = stored_zip(&[("a", b"x")]);
        assert_eq!(registry.detect(&zip).unwrap().name, "zip");
        assert!(registry.detect(b"no magic here").is_none());
        assert_eq!(registry.names(), vec!["zip".to_string()]);
    }
}

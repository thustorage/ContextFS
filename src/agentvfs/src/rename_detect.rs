//! Deterministic rename detection for three-way merge (P-rename task, part A).
//!
//! Detection is STRICTLY opt-in: [`RenameOptions::enabled`] is false by
//! default and the legacy merge engine never calls into this module, so a
//! merge without the option cannot claim rename awareness (and reports say
//! so). When enabled, one side's rename is a base path `P` that is deleted
//! on that side while some other path `Q` is live with P's identity
//! `(kind, object-or-tree hash, inode id)` — the inode id is the
//! rename-invariant mint of `attrs.rs`, so a moved file keeps it while a
//! fresh copy mints a new one; entries without attrs blocks fall back to
//! pure content identity. `Q` may be fresh (the plain rename) or a base
//! path whose identity the side replaced (the swap shape); a same-identity
//! path the side kept UNCHANGED is a copy, never a target.
//!
//! Fail-closed rules (each yields a recorded [`RenameEvent`] and NO edge):
//!
//! * the flattened tree exceeds [`RenameOptions::max_entries`] — detection
//!   is disabled entirely (the caller runs the legacy engine);
//! * an identity matches more than one deleted/added path (multi-candidate,
//!   including 1 delete + 2 adds where one could be a copy) — that identity
//!   yields no edge, so a copy is never misdetected;
//! * the base entry is a marked hardlink-group member — skipped: with a
//!   shared inode the deleted+added pair may be an unlink of one member
//!   rather than a move;
//! * bounded similarity candidates exceed the per-source budget or tie on
//!   score, or two sources propose the same target.
//!
//! Similarity detection is separately opt-in ([`RenameOptions::similarity`])
//! and bounded: both sizes must fit [`RenameOptions::max_similarity_bytes`],
//! the score is `(common prefix + suffix) / larger size` in permille, and
//! only a strictly-best candidate at or above
//! [`RenameOptions::min_similarity_permille`] becomes an edge. Similarity
//! edges may pair contents that differ (a same-side rename+edit), which the
//! merge engine then treats as a renamed side snapshot.
//!
//! All outputs are deterministic: candidate lists are sorted, ties break by
//! path bytes, and every map is a `BTreeMap`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::attrs::AttrsMemo;
use crate::error::Result;
use crate::hash::Hash;
use crate::object_store::ObjectStore;
use crate::working_tree::{Entry, EntryKind};

/// Options controlling rename detection. The default is fully disabled:
/// the merge behaves exactly like the pre-rename engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameOptions {
    /// Master switch. `false` (default) = no rename detection at all.
    pub enabled: bool,
    /// Allow bounded similarity detection in addition to exact identity.
    pub similarity: bool,
    /// Per-source cap on similarity candidates; more candidates fail the
    /// source closed.
    pub max_similarity_candidates: usize,
    /// Minimum similarity score in permille for a similarity edge.
    pub min_similarity_permille: u32,
    /// Both files must be at most this many bytes for similarity scanning.
    pub max_similarity_bytes: u64,
    /// Flattened-entry budget across one tree; exceeding it disables
    /// detection for the merge.
    pub max_entries: usize,
}

impl Default for RenameOptions {
    fn default() -> Self {
        RenameOptions {
            enabled: false,
            similarity: false,
            max_similarity_candidates: 4,
            min_similarity_permille: 700,
            max_similarity_bytes: 256 * 1024,
            max_entries: 100_000,
        }
    }
}

impl RenameOptions {
    /// Fail-closed validation of operator-supplied bounds.
    pub fn validate(&self) -> Result<()> {
        if self.max_similarity_candidates == 0 || self.max_similarity_candidates > 256 {
            return Err(crate::error::CasError::InvalidInput(
                "rename options max_similarity_candidates must be in 1..=256".into(),
            ));
        }
        if self.min_similarity_permille > 1000 {
            return Err(crate::error::CasError::InvalidInput(
                "rename options min_similarity_permille must be in 0..=1000".into(),
            ));
        }
        if self.max_entries == 0 {
            return Err(crate::error::CasError::InvalidInput(
                "rename options max_entries must be non-zero".into(),
            ));
        }
        Ok(())
    }
}

/// How an edge was established. Reports and persisted plans expose this so
/// a resolution can tell exact identity moves from heuristic matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum RenameMethod {
    /// `(kind, hash, inode id)` equal on the deleted and added path.
    ExactIdentity,
    /// Bounded prefix/suffix similarity within the configured budgets.
    BoundedSimilarity,
}

/// Which side performed a rename.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum RenameSide {
    Ours,
    Theirs,
}

/// One detected rename edge: base path `old_path` moved to `new_path` on
/// `side`. `content_hash` and `inode_id` are the identity components of the
/// BASE entry (and, for exact edges, of the added entry too).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameEdge {
    pub old_path: Vec<u8>,
    pub new_path: Vec<u8>,
    pub kind: EntryKind,
    pub content_hash: Hash,
    pub inode_id: Option<Hash>,
    pub method: RenameMethod,
}

/// Report record for one edge, extended with the similarity candidates that
/// were considered (persisted so resolutions and replans can audit the
/// decision without re-running detection).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameRecord {
    pub old_path: Vec<u8>,
    pub new_path: Vec<u8>,
    pub kind: EntryKind,
    pub content_hash: Hash,
    pub inode_id: Option<Hash>,
    pub method: RenameMethod,
    pub side: RenameSide,
    pub candidates: Vec<SimilarityCandidate>,
}

impl RenameRecord {
    /// The edge components without the report extras.
    pub fn edge(&self) -> RenameEdge {
        RenameEdge {
            old_path: self.old_path.clone(),
            new_path: self.new_path.clone(),
            kind: self.kind,
            content_hash: self.content_hash,
            inode_id: self.inode_id,
            method: self.method,
        }
    }
}

/// A similarity candidate that lost or contended for a source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimilarityCandidate {
    pub path: Vec<u8>,
    pub score_permille: u32,
}

/// A fail-closed detection outcome. Every variant means "no edge was
/// created for the affected path(s)".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenameEvent {
    /// The flattened tree exceeded the entry budget; detection is disabled
    /// for this merge entirely.
    BudgetExceeded { entries: usize, max_entries: usize },
    /// One identity matched several deleted and/or added paths; none of
    /// them becomes a rename (a copy is never misdetected).
    IdentityAmbiguous {
        content_hash: Hash,
        inode_id: Option<Hash>,
        deleted: Vec<Vec<u8>>,
        added: Vec<Vec<u8>>,
    },
    /// The deleted path belongs to a marked hardlink group; skipped.
    SharedHardlinkSkipped { path: Vec<u8> },
    /// The two best similarity candidates for a source tie on score.
    SimilarityTie { old_path: Vec<u8> },
    /// A source had more similarity candidates than the configured budget.
    SimilarityBudget {
        old_path: Vec<u8>,
        candidates: usize,
    },
    /// Two sources proposed the same similarity target; neither wins.
    SimilarityTargetContested { new_path: Vec<u8> },
}

/// Per-side detection output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideDetection {
    /// Base old path → edge.
    pub edges: BTreeMap<Vec<u8>, RenameEdge>,
    pub records: Vec<RenameRecord>,
    pub events: Vec<RenameEvent>,
}

/// Overall detection outcome. `Disabled` means the caller must run the
/// legacy (rename-unaware) engine; the reason is recorded in the report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameDetection {
    Disabled { reason: String },
    Enabled { ours: SideDetection, theirs: SideDetection },
}

/// A flattened live entry plus its resolved identity parts.
#[derive(Clone, Debug)]
struct FlatEntry {
    entry: Entry,
    inode_id: Option<Hash>,
    shared: bool,
}

/// Detect renames on both sides against `base_map`. All three maps are the
/// flattened LIVE views (Deleted tombstones already normalized to absent).
/// Returns [`RenameDetection::Disabled`] when the entry budget is exceeded
/// (fail-closed) and never errors on ambiguity: ambiguous shapes produce
/// events, not failures.
pub fn detect_renames(
    store: &ObjectStore,
    base_map: &BTreeMap<Vec<u8>, Entry>,
    ours_map: &BTreeMap<Vec<u8>, Entry>,
    theirs_map: &BTreeMap<Vec<u8>, Entry>,
    options: &RenameOptions,
) -> Result<RenameDetection> {
    detect_renames_with_memo(
        store,
        base_map,
        ours_map,
        theirs_map,
        options,
        &mut AttrsMemo::new(),
    )
}

/// [`detect_renames`] with a caller-owned attrs memo: base, ours and theirs
/// share nearly every attrs block, and one block answers both the inode id
/// and the hardlink marker, so the memo turns six reads per path into one.
pub fn detect_renames_with_memo(
    store: &ObjectStore,
    base_map: &BTreeMap<Vec<u8>, Entry>,
    ours_map: &BTreeMap<Vec<u8>, Entry>,
    theirs_map: &BTreeMap<Vec<u8>, Entry>,
    options: &RenameOptions,
    memo: &mut AttrsMemo,
) -> Result<RenameDetection> {
    let entries = base_map.len().max(ours_map.len()).max(theirs_map.len());
    if entries > options.max_entries {
        return Ok(RenameDetection::Disabled {
            reason: format!(
                "rename detection disabled: flattened tree has {entries} entries, \
                 budget {max}",
                max = options.max_entries
            ),
        });
    }
    let base_flat = flatten_identity(store, base_map, memo)?;
    let ours_flat = flatten_identity(store, ours_map, memo)?;
    let theirs_flat = flatten_identity(store, theirs_map, memo)?;
    let ours = detect_side(
        store,
        &base_flat,
        &ours_flat,
        options,
        RenameSide::Ours,
    )?;
    let theirs = detect_side(
        store,
        &base_flat,
        &theirs_flat,
        options,
        RenameSide::Theirs,
    )?;
    Ok(RenameDetection::Enabled { ours, theirs })
}

fn flatten_identity(
    store: &ObjectStore,
    map: &BTreeMap<Vec<u8>, Entry>,
    memo: &mut AttrsMemo,
) -> Result<BTreeMap<Vec<u8>, FlatEntry>> {
    let mut out = BTreeMap::new();
    for (path, entry) in map {
        let inode_id = memo.inode_id(store, entry)?;
        let shared = memo.shared_id(store, entry)?.is_some();
        out.insert(path.clone(), FlatEntry { entry: *entry, inode_id, shared });
    }
    Ok(out)
}

/// Missing blobs read as absent (the merge module's lenient convention);
/// genuine I/O errors propagate.
fn read_blob_lossy(store: &ObjectStore, hash: &Hash) -> Result<Option<Vec<u8>>> {
    match store.open_blob(hash) {
        Ok(_) => Ok(Some(store.read_blob(hash)?)),
        Err(crate::error::CasError::Missing(_)) => Ok(None),
        Err(crate::error::CasError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn detect_side(
    store: &ObjectStore,
    base_flat: &BTreeMap<Vec<u8>, FlatEntry>,
    side_flat: &BTreeMap<Vec<u8>, FlatEntry>,
    options: &RenameOptions,
    side: RenameSide,
) -> Result<SideDetection> {
    let mut out = SideDetection::default();

    let identity_of = |flat: &FlatEntry| (flat.entry.kind, flat.entry.hash, flat.inode_id);

    // Deleted: live in base, absent on the side.
    let mut deleted_by_identity: BTreeMap<(EntryKind, Hash, Option<Hash>), Vec<Vec<u8>>> =
        BTreeMap::new();
    for (path, flat) in base_flat {
        if !side_flat.contains_key(path) {
            deleted_by_identity
                .entry(identity_of(flat))
                .or_default()
                .push(path.clone());
        }
    }
    // Side-live paths grouped by identity — candidate rename targets. A
    // target may be fresh (absent from base) OR a base path whose identity
    // the side replaced (the swap shape: ours moved a onto b while b's old
    // content moved to a on the other side).
    let mut side_by_identity: BTreeMap<(EntryKind, Hash, Option<Hash>), Vec<Vec<u8>>> =
        BTreeMap::new();
    for (path, flat) in side_flat {
        side_by_identity
            .entry(identity_of(flat))
            .or_default()
            .push(path.clone());
    }
    let unchanged_identity = |path: &[u8]| -> bool {
        base_flat
            .get(path)
            .map(|base_entry| identity_of(base_entry) == identity_of(&side_flat[path]))
            .unwrap_or(false)
    };

    // Exact identity pairing: at most one candidate per deleted path,
    // everything else fails the whole identity closed (multi-candidate and
    // copy protection: a same-identity path the side KEPT unchanged is
    // never a rename target).
    for (identity, deleted) in &deleted_by_identity {
        let Some(matches) = side_by_identity.get(identity) else {
            continue;
        };
        let candidates: Vec<&Vec<u8>> = matches
            .iter()
            .filter(|candidate| {
                !deleted.contains(candidate) && !unchanged_identity(candidate)
            })
            .collect();
        if deleted.len() == 1 && candidates.len() == 1 {
            let old_path = &deleted[0];
            let base_flat_entry = &base_flat[old_path];
            if base_flat_entry.shared {
                out.events.push(RenameEvent::SharedHardlinkSkipped {
                    path: old_path.clone(),
                });
                continue;
            }
            let new_path = candidates[0].clone();
            out.edges.insert(
                old_path.clone(),
                RenameEdge {
                    old_path: old_path.clone(),
                    new_path,
                    kind: identity.0,
                    content_hash: identity.1,
                    inode_id: identity.2,
                    method: RenameMethod::ExactIdentity,
                },
            );
            continue;
        }
        if candidates.is_empty() {
            // Plain delete (or a copy of an unchanged sibling) — no event.
            continue;
        }
        out.events.push(RenameEvent::IdentityAmbiguous {
            content_hash: identity.1,
            inode_id: identity.2,
            deleted: deleted.clone(),
            added: candidates.into_iter().cloned().collect(),
        });
    }

    // Optional bounded similarity for Blob sources without exact edges.
    if options.similarity {
        detect_similarity(
            store,
            base_flat,
            side_flat,
            options,
            side,
            &mut out,
        )?;
    }

    // Records in deterministic (old_path, new_path) order: exact records
    // first (edges in BTreeMap order), similarity records appended during
    // detection, then a final sort keeps the whole list canonical.
    let mut records: Vec<RenameRecord> = Vec::new();
    for edge in out
        .edges
        .values()
        .filter(|edge| edge.method == RenameMethod::ExactIdentity)
    {
        records.push(RenameRecord {
            old_path: edge.old_path.clone(),
            new_path: edge.new_path.clone(),
            kind: edge.kind,
            content_hash: edge.content_hash,
            inode_id: edge.inode_id,
            method: edge.method,
            side,
            candidates: Vec::new(),
        });
    }
    for record in out.records.drain(..) {
        records.push(record);
    }
    records.sort_by(|a, b| a.old_path.cmp(&b.old_path).then(a.new_path.cmp(&b.new_path)));
    out.records = records;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn detect_similarity(
    store: &ObjectStore,
    base_flat: &BTreeMap<Vec<u8>, FlatEntry>,
    side_flat: &BTreeMap<Vec<u8>, FlatEntry>,
    options: &RenameOptions,
    side: RenameSide,
    out: &mut SideDetection,
) -> Result<()> {
    let unchanged = |path: &[u8]| -> bool {
        base_flat
            .get(path)
            .map(|base_entry| {
                (base_entry.entry.kind, base_entry.entry.hash, base_entry.inode_id)
                    == (side_flat[path].entry.kind, side_flat[path].entry.hash, side_flat[path].inode_id)
            })
            .unwrap_or(false)
    };
    let mut sizes: BTreeMap<Hash, u64> = BTreeMap::new();
    let mut size_of = |flat: &FlatEntry| -> Result<Option<u64>> {
        if flat.entry.kind != EntryKind::Blob {
            return Ok(None);
        }
        if let Some(size) = sizes.get(&flat.entry.hash) {
            return Ok(Some(*size));
        }
        let size = match store.open_blob(&flat.entry.hash) {
            Ok(view) => view.payload_size,
            Err(crate::error::CasError::Missing(_)) => return Ok(None),
            Err(crate::error::CasError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        sizes.insert(flat.entry.hash, size);
        Ok(Some(size))
    };

    // Candidate sources: deleted Blobs, not shared, no exact edge, within
    // the byte budget.
    let sources: Vec<(&Vec<u8>, &FlatEntry, u64)> = deleted_paths(base_flat, side_flat, out)
        .into_iter()
        .filter_map(|(path, flat)| {
            if flat.shared || out.edges.contains_key(path) {
                return None;
            }
            let size = match size_of(flat) {
                Ok(Some(size)) => size,
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            };
            if size == 0 || size > options.max_similarity_bytes {
                return None;
            }
            Some(Ok((path, flat, size)))
        })
        .collect::<Result<_>>()?;
    // Candidate targets: side Blob paths that are NOT unchanged survivors
    // (a kept identical file is a copy, never a moved-in target) and not
    // already claimed by an exact edge.
    let targets: Vec<(&Vec<u8>, &FlatEntry, u64)> = side_flat
        .iter()
        .filter_map(|(path, flat)| {
            if flat.shared || unchanged(path) || out.claims_edge_target(path) {
                return None;
            }
            let size = match size_of(flat) {
                Ok(Some(size)) => size,
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            };
            if size == 0 || size > options.max_similarity_bytes {
                return None;
            }
            Some(Ok((path, flat, size)))
        })
        .collect::<Result<_>>()?;
    if sources.is_empty() || targets.is_empty() {
        return Ok(());
    }

    // Fetch source/target bytes once (bounded by the byte budget each).
    let mut contents: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
    let mut content_of = |flat: &FlatEntry| -> Result<Option<Vec<u8>>> {
        if let Some(bytes) = contents.get(&flat.entry.hash) {
            return Ok(Some(bytes.clone()));
        }
        let Some(bytes) = read_blob_lossy(store, &flat.entry.hash)? else {
            return Ok(None);
        };
        contents.insert(flat.entry.hash, bytes.clone());
        Ok(Some(bytes))
    };

    // Score every (source, target) pair within the size-ratio window.
    let mut proposals: Vec<Proposal> = Vec::new();
    for (old_path, base_entry, base_size) in &sources {
        let mut candidates: Vec<SimilarityCandidate> = Vec::new();
        let Some(base_bytes) = content_of(base_entry)? else {
            continue;
        };
        for (new_path, side_entry, side_size) in &targets {
            let larger = (*base_size).max(*side_size);
            let smaller = (*base_size).min(*side_size);
            // Size ratio gate, permille-exact: smaller/larger*1000.
            if smaller * 1000 / larger < options.min_similarity_permille as u64 {
                continue;
            }
            let Some(side_bytes) = content_of(side_entry)? else {
                continue;
            };
            let score = similarity_permille(&base_bytes, &side_bytes, larger);
            if score >= options.min_similarity_permille {
                candidates.push(SimilarityCandidate {
                    path: (*new_path).clone(),
                    score_permille: score,
                });
            }
        }
        if candidates.is_empty() {
            continue;
        }
        // Deterministic order: score descending, then path ascending.
        candidates.sort_by(|a, b| b.score_permille.cmp(&a.score_permille).then(a.path.cmp(&b.path)));
        if candidates.len() > options.max_similarity_candidates {
            out.events.push(RenameEvent::SimilarityBudget {
                old_path: (*old_path).clone(),
                candidates: candidates.len(),
            });
            continue;
        }
        if candidates.len() >= 2 && candidates[0].score_permille == candidates[1].score_permille {
            out.events.push(RenameEvent::SimilarityTie {
                old_path: (*old_path).clone(),
            });
            continue;
        }
        let mut ranked = candidates.clone();
        let best = ranked.remove(0);
        proposals.push(Proposal {
            old_path: (*old_path).clone(),
            candidate: best,
            // Full considered list (winner included) for the report.
            all: candidates,
        });
    }

    // Resolve target contention: two sources proposing one target fails
    // both closed.
    let mut by_target: BTreeMap<Vec<u8>, Vec<Proposal>> = BTreeMap::new();
    for proposal in proposals {
        by_target
            .entry(proposal.candidate.path.clone())
            .or_default()
            .push(proposal);
    }
    for (new_path, mut group) in by_target {
        if group.len() > 1 {
            out.events.push(RenameEvent::SimilarityTargetContested { new_path });
            continue;
        }
        let proposal = group.remove(0);
        let base_flat_entry = &base_flat[&proposal.old_path];
        out.edges.insert(
            proposal.old_path.clone(),
            RenameEdge {
                old_path: proposal.old_path.clone(),
                new_path: new_path.clone(),
                kind: EntryKind::Blob,
                content_hash: base_flat_entry.entry.hash,
                inode_id: base_flat_entry.inode_id,
                method: RenameMethod::BoundedSimilarity,
            },
        );
        let candidates = proposal.all;
        out.records.push(RenameRecord {
            old_path: proposal.old_path.clone(),
            new_path: new_path.clone(),
            kind: EntryKind::Blob,
            content_hash: base_flat_entry.entry.hash,
            inode_id: base_flat_entry.inode_id,
            method: RenameMethod::BoundedSimilarity,
            side,
            candidates,
        });
    }
    Ok(())
}

struct Proposal {
    old_path: Vec<u8>,
    candidate: SimilarityCandidate,
    all: Vec<SimilarityCandidate>,
}

/// Base paths DELETED on the side (absent from the side tree) that are
/// still edge-less, in sorted order.
fn deleted_paths<'a>(
    base_flat: &'a BTreeMap<Vec<u8>, FlatEntry>,
    side_flat: &BTreeMap<Vec<u8>, FlatEntry>,
    out: &SideDetection,
) -> Vec<(&'a Vec<u8>, &'a FlatEntry)> {
    base_flat
        .iter()
        .filter(|(path, _)| !side_flat.contains_key(*path) && !out.edges.contains_key(*path))
        .collect()
}

impl SideDetection {
    /// Whether any exact edge already claims `path` as its target.
    fn claims_edge_target(&self, path: &[u8]) -> bool {
        self.edges.values().any(|edge| edge.new_path == path)
    }
}

/// `(common prefix + common suffix) * 1000 / larger_size`, both scans
/// bounded by the caller's byte budget (sizes were already checked).
fn similarity_permille(base: &[u8], side: &[u8], larger: u64) -> u32 {
    let mut prefix = 0usize;
    while prefix < base.len()
        && prefix < side.len()
        && base[prefix] == side[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < base.len() - prefix
        && suffix < side.len() - prefix
        && base[base.len() - 1 - suffix] == side[side.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let common = (prefix + suffix) as u64;
    ((common * 1000) / larger.max(1)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::{read_inode_id, write_attrs_block, AttrsBlock};

    fn tmp_store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new(dir.path());
        store.init_layout().expect("init_layout");
        (dir, store)
    }

    fn blob(store: &ObjectStore, content: &[u8]) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: store.write_blob(content).expect("write blob"),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn with_inode(store: &ObjectStore, entry: Entry, path: &[u8]) -> Entry {
        let mut entry = entry;
        let inode = crate::attrs::derive_inode_id(&entry.hash, path);
        entry.attrs = Some(
            write_attrs_block(
                store,
                &AttrsBlock {
                    xattrs: Vec::new(),
                    device: None,
                    inode_id: Some(inode),
                },
            )
            .expect("write attrs"),
        );
        entry
    }

    fn map(items: &[(&str, Entry)]) -> BTreeMap<Vec<u8>, Entry> {
        items
            .iter()
            .map(|(path, entry)| (path.as_bytes().to_vec(), *entry))
            .collect()
    }

    #[test]
    fn exact_identity_pairs_one_deleted_with_one_added() {
        let (_dir, s) = tmp_store();
        let content = b"payload";
        let entry = blob(&s, content);
        let inode_entry = with_inode(&s, entry, b"/old");
        let base = map(&[("/old", inode_entry), ("/keep", blob(&s, b"k"))]);
        let side_map = map(&[("/new", inode_entry), ("/keep", blob(&s, b"k"))]);

        let detection =
            detect_renames(&s, &base, &side_map, &base, &RenameOptions {
                enabled: true,
                ..RenameOptions::default()
            })
            .unwrap();
        let RenameDetection::Enabled { ours, theirs } = detection else {
            panic!("expected enabled");
        };
        let edge = ours.edges.get(b"/old".as_slice()).expect("edge");
        assert_eq!(edge.new_path, b"/new".to_vec());
        assert_eq!(edge.method, RenameMethod::ExactIdentity);
        assert_eq!(edge.content_hash, inode_entry.hash);
        assert_eq!(edge.inode_id, read_inode_id(&s, &inode_entry).unwrap());
        assert!(theirs.edges.is_empty());
    }

    #[test]
    fn copy_is_not_misdetected_and_multi_candidates_fail_closed() {
        let (_dir, s) = tmp_store();
        let entry = blob(&s, b"same");
        // Copy: base /old kept live on the side AND /dup added.
        let base = map(&[("/old", entry)]);
        let side = map(&[("/old", entry), ("/dup", entry)]);
        let detection = detect_renames(&s, &base, &side, &side, &RenameOptions {
            enabled: true,
            ..RenameOptions::default()
        })
        .unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        // Nothing deleted → no edges; /dup is a plain add.
        assert!(ours.edges.is_empty());

        // Ambiguity: one delete, two adds with the same identity.
        let side2 = map(&[("/a", entry), ("/b", entry)]);
        let detection = detect_renames(&s, &base, &side2, &side2, &RenameOptions {
            enabled: true,
            ..RenameOptions::default()
        })
        .unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        assert!(ours.edges.is_empty());
        assert!(matches!(
            ours.events.first(),
            Some(RenameEvent::IdentityAmbiguous { .. })
        ));

        // Two deletes, one add: also ambiguous.
        let base2 = map(&[("/x", entry), ("/y", entry)]);
        let side3 = map(&[("/z", entry)]);
        let detection = detect_renames(&s, &base2, &side3, &side3, &RenameOptions {
            enabled: true,
            ..RenameOptions::default()
        })
        .unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        assert!(ours.edges.is_empty());
        assert!(ours
            .events
            .iter()
            .any(|event| matches!(event, RenameEvent::IdentityAmbiguous { .. })));
    }

    #[test]
    fn shared_hardlink_groups_are_skipped() {
        let (_dir, s) = tmp_store();
        let entry = blob(&s, b"linked");
        let inode = crate::attrs::derive_inode_id(&entry.hash, b"/h1");
        let attrs = write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![(crate::attrs::XATTR_SHARED.to_vec(), b"1".to_vec())],
                device: None,
                inode_id: Some(inode),
            },
        )
        .unwrap();
        let shared_entry = Entry { attrs: Some(attrs), ..entry };
        let base = map(&[("/h1", shared_entry)]);
        let side = map(&[("/h2", shared_entry)]);
        let detection = detect_renames(&s, &base, &side, &side, &RenameOptions {
            enabled: true,
            ..RenameOptions::default()
        })
        .unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        assert!(ours.edges.is_empty());
        assert!(matches!(
            ours.events.first(),
            Some(RenameEvent::SharedHardlinkSkipped { path }) if path.as_slice() == b"/h1"
        ));
    }

    #[test]
    fn similarity_edges_are_bounded_and_fail_closed_on_ties() {
        let (_dir, s) = tmp_store();
        let base_bytes = b"line one\nline two\nline three\n".to_vec();
        let moved = b"line one\nline two\nline three\nline moved\n".to_vec();
        let other = b"totally unrelated bytes".to_vec();
        let base = map(&[("/old", blob(&s, &base_bytes)), ("/stay", blob(&s, &other))]);
        let side = map(&[
            ("/new", blob(&s, &moved)),
            ("/stay", blob(&s, &other)),
        ]);
        let options = RenameOptions {
            enabled: true,
            similarity: true,
            min_similarity_permille: 500,
            ..RenameOptions::default()
        };
        let detection = detect_renames(&s, &base, &side, &side, &options).unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        let edge = ours.edges.get(b"/old".as_slice()).expect("similarity edge");
        assert_eq!(edge.new_path, b"/new".to_vec());
        assert_eq!(edge.method, RenameMethod::BoundedSimilarity);
        assert!(!ours
            .records
            .iter()
            .find(|record| record.old_path == b"/old".to_vec())
            .unwrap()
            .candidates
            .is_empty());

        // Tie: two targets with the SAME score fail closed.
        let tied = b"line one\nline two\nline three\nX\n".to_vec();
        let side_tied = map(&[
            ("/t1", blob(&s, &tied)),
            ("/t2", blob(&s, &tied)),
            ("/stay", blob(&s, &other)),
        ]);
        let detection = detect_renames(&s, &base, &side_tied, &side_tied, &options).unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        assert!(ours.edges.is_empty());
        assert!(matches!(
            ours.events.first(),
            Some(RenameEvent::SimilarityTie { .. })
        ));

        // Byte budget: files larger than max_similarity_bytes get no
        // similarity edges.
        let big = vec![b'x'; 4096];
        let big_moved = [big.as_slice(), b"tail\n".as_slice()].concat();
        let base_big = map(&[("/big", blob(&s, &big))]);
        let side_big = map(&[("/big2", blob(&s, &big_moved))]);
        let options_small = RenameOptions {
            enabled: true,
            similarity: true,
            max_similarity_bytes: 1024,
            ..RenameOptions::default()
        };
        let detection =
            detect_renames(&s, &base_big, &side_big, &side_big, &options_small).unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        assert!(ours.edges.is_empty());
    }

    #[test]
    fn entry_budget_disables_detection() {
        let (_dir, s) = tmp_store();
        let entry = blob(&s, b"x");
        let base = map(&[("/old", entry), ("/two", entry)]);
        let side = map(&[("/new", entry)]);
        let options = RenameOptions {
            enabled: true,
            max_entries: 1,
            ..RenameOptions::default()
        };
        let detection = detect_renames(&s, &base, &side, &side, &options).unwrap();
        assert!(matches!(detection, RenameDetection::Disabled { .. }));
    }

    #[test]
    fn tree_kind_requires_hash_identity_not_similarity() {
        let (_dir, s) = tmp_store();
        use crate::tree_serialize::serialize_working_tree_v2;
        use crate::working_tree::WorkingTree;
        let build = |items: &[(&str, Entry)]| -> Hash {
            let wt = WorkingTree::new();
            for (path, entry) in items {
                wt.upsert(path.as_bytes(), *entry);
            }
            serialize_working_tree_v2(&wt, &s, &mut Vec::new(), None).unwrap()
        };
        let inner = blob(&s, b"inner");
        let tree_hash = build(&[("/d/x", inner)]);
        let dir = Entry {
            kind: EntryKind::Tree,
            hash: tree_hash,
            mode: 0o40755,
            uid: 0,
            gid: 0,
            attrs: None,
        };
        let base = map(&[("/d", dir), ("/d/x", inner)]);
        let side = map(&[("/e", dir), ("/e/x", inner)]);
        let detection = detect_renames(&s, &base, &side, &side, &RenameOptions {
            enabled: true,
            similarity: true,
            ..RenameOptions::default()
        })
        .unwrap();
        let RenameDetection::Enabled { ours, .. } = detection else {
            panic!("expected enabled");
        };
        // The dir node pairs by tree hash; the child pairs by content hash.
        assert_eq!(ours.edges.get(b"/d".as_slice()).unwrap().new_path, b"/e".to_vec());
        assert_eq!(
            ours.edges.get(b"/d/x".as_slice()).unwrap().new_path,
            b"/e/x".to_vec()
        );
    }
}

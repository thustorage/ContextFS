//! P132: merge-base discovery and three-way tree merge over the CAS. No refs
//! or merge-plan pointers are mutated (that is `merge_state` and the ctl
//! layer). Unchanged subtrees are compared without expansion; cleanly merged
//! content may append idempotent blob/manifest objects before the fresh
//! in-memory [`WorkingTree`] is returned for `serialize_working_tree_v2`.
//!
//! # Equality / change semantics
//!
//! * Paths are raw vpaths exactly as stored in the trees: leading `/`,
//!   `/`-separated raw bytes (Linux filenames are not necessarily UTF-8).
//! * `EntryKind::Deleted` tombstones and absent paths are the same side
//!   state everywhere in this module.
//! * Two entries are equal iff kind, mode, uid, gid and attrs are equal
//!   and — for non-Tree kinds — the object hash matches too. **Tree hashes
//!   are ignored**: two directories compare equal when their own metadata
//!   matches even if their children differ, so disjoint edits inside one
//!   directory never conflict at the directory node (children are merged
//!   per path; the merged tree's directory hashes are recomputed by the
//!   serializer). Every other field, including attrs hashes, is compared
//!   strictly, so a metadata-only change (uid/gid/attrs) is a real change
//!   on a side.
//!
//! # Three-way decision (per path)
//!
//! `ours == theirs` → take ours; `ours == base` → take theirs;
//! `theirs == base` → take ours. Otherwise verified edit operations, disjoint
//! v4 chunks, strict JSON object merging, or bounded non-overlapping text edits
//! may merge cleanly; every other case conflicts, classified per
//! [`MergeConflictKind`]. The text stage's budgets (enable switch, per-side
//! blob bytes, output bytes, diff distance) are operator-configurable through
//! [`TextMergeOptions`] on [`MergeOptions::text`] — defaults are the
//! historical constants, disabling the stage fails inputs closed to explicit
//! conflicts, and the options digest covers the configuration.
//!
//! Direct single-parent operation chains are accepted only when every changed
//! link replays exactly to its recorded tree. Multi-commit chains are normalized
//! into base-coordinate byte ranges; missing/tampered operations, merge links,
//! excessive depth, and failed replay fall back without changing the DAG.
//!
//! Beyond the per-path decision, an ancestry pass reports
//! [`MergeConflictKind::Structural`] at a path that resolved to a non-tree
//! entry or a deletion while some path below it (`p/...`) still resolves to
//! live content on either side: one side replaced or deleted the directory
//! the other side populates. Materializing the surviving child would need
//! the contested ancestor, so the caller must see it.
//!
//! # Merge-base determinism (P132 strategy)
//!
//! git recursively merges every maximal common ancestor into a virtual base.
//! P132 instead deterministically picks the **byte-lexicographically
//! smallest** maximal common ancestor ([`Hash`] byte order), so merging the
//! same inputs always yields the same base on every run and every node.
//!
//! # Rename handling
//!
//! Rename detection is OPT-IN through [`MergeOptions::rename`] on a
//! [`MergeContext`]; the bare [`three_way_merge`] signature keeps the
//! historical no-detection behavior byte-for-byte (rename/rename to
//! different targets merges clean with BOTH destinations present, a rename
//! against an in-place edit reports DeleteEdit at the old path). When
//! detection is enabled, the engine flattens all three trees (budget
//! bounded — over budget it fails closed to the legacy engine and records
//! why), detects per-side rename edges (`rename_detect.rs`), reconciles
//! them (convergent, divergent → conflicts at both destinations, target
//! collisions, cross-side chains → fail-closed, exact two-cycles → swap),
//! and then decides every path at its relocated coordinate:
//!
//! * one-sided rename + other-side edit → the edit FOLLOWS to the new path
//!   (bounded content merges still run there);
//! * one-sided rename + other-side delete → rename/delete conflict at the
//!   new path;
//! * rename onto an independent add at the target → AddAdd at the target;
//! * divergent rename/rename → conflicts at BOTH destinations (resolutions
//!   are self-contained: `Ours` keeps A and deletes B, `Theirs` the
//!   reverse, `Delete` removes both — no ghost of the old path survives
//!   any resolution);
//! * exact swap (ours renames a→b while theirs renames b→a) → both moves
//!   taken cleanly; longer cycles and cross-side chains fail closed;
//! * directory renames relocate every descendant; the other side's edits
//!   and additions inside a renamed directory follow to the new prefix,
//!   while an addition into a directory another side renamed away still
//!   surfaces as a Structural conflict through the ancestry pass.
//!
//! Rename identity (kind + hash + inode id), method, and similarity
//! candidates are recorded in the decision report and persisted with the
//! plan extras (`merge_state`) so resolutions and replans need no
//! re-detection. Reports never claim rename awareness when detection is
//! disabled: they record an explicit disabled event instead.
//!
//! # Decision report (part E)
//!
//! [`three_way_merge_ctx`] also returns a [`MergeReport`]: per-path stage
//! traces (operations/chunks/JSON policy/semantic plugin/text/binary
//! plugin, each Applied/NotApplicable/Rejected/Conflict with reasons,
//! input/output hashes, plugin identity hashes and RFC 6901 JSON pointer
//! conflict details), rename records, and fail-closed events. Construction
//! is canonical and deterministic (sorted paths, fixed stage order), so
//! two merges of the same inputs serialize byte-identically — the shape
//! `authority` consumes downstream.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::attrs::{attrs_shared, read_attrs_block};
use crate::error::Result;
use crate::hash::{object_hash, Hash, ZERO_HASH};
use crate::merge_policy::JsonMergePolicy;
use crate::merge_state::MergeResolution;
use crate::object_store::ObjectStore;
use crate::rename_detect::{
    detect_renames_with_memo, RenameDetection, RenameEdge, RenameEvent, RenameMethod,
    RenameOptions, RenameRecord, RenameSide,
};
use crate::structured_merge::{JsonConflictDetail, JsonMergeTrace};
use crate::tree_serialize::load_tree_entries;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

/// How a merge advances the target head ([`crate::merge_state::MergePlan`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MergeKind {
    /// `theirs` is already an ancestor of `ours`: publication is a no-op.
    UpToDate,
    /// `ours` is an ancestor of `theirs` ([`is_ancestor`]): advance the head
    /// to `theirs` without touching tree content or creating a merge commit.
    FastForward,
    /// Three-way tree merge with a merge base ([`merge_base`]); may carry
    /// conflicts and produces a two-parent merge commit on publication.
    Merge,
}

/// Why a path conflicted. Every conflict carries the raw path, this kind,
/// the three side snapshots and the optional operator resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MergeConflictKind {
    /// Same path on both sides changed (content or metadata), differently.
    BothModified,
    /// One side deleted the path, the other edited it.
    DeleteEdit,
    /// Absent in the base, added by both sides with differing content or
    /// metadata (same kind — differing kinds are [`MergeConflictKind::Structural`]).
    AddAdd,
    /// File/dir shape conflict: the sides disagree on the entry kind at the
    /// path, or the path resolved to a file / deletion while live content
    /// survives below it on the other side (ancestry pass).
    Structural,
}

/// One conflicted path. `path` is the raw vpath (leading `/`, raw bytes).
/// The side snapshots are `None` where a side has the path absent or
/// deleted — Deleted and absent are equivalent in merge semantics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub path: Vec<u8>,
    pub kind: MergeConflictKind,
    pub base: Option<Entry>,
    pub ours: Option<Entry>,
    pub theirs: Option<Entry>,
    /// Set by the durable merge plan once the operator resolves the
    /// conflict; `None` = unresolved.
    pub resolution: Option<MergeResolution>,
}

/// [`three_way_merge`] outcome: a fully merged tree or the conflict list.
pub enum MergeTreeOutcome {
    /// Every path merged cleanly. The tree is a fresh delta-only
    /// `WorkingTree` (no base) ready for `serialize_working_tree_v2`, which
    /// recomputes every directory hash.
    Merged(WorkingTree),
    /// At least one conflict. Sorted by raw path bytes.
    Conflicts(Vec<MergeConflict>),
}

/// Which engine produced a merge run's decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MergeEngineKind {
    /// Recursive directory walk, no rename relocation.
    Legacy,
    /// Flatten + rename-edge reconciliation + relocated decisions.
    RenameAware,
}

/// Budgets for the bounded text-merge stage ([`MergeStage::Text`]).
///
/// [`TextMergeOptions::default`] is exactly the historical behavior: the
/// stage enabled with the `MAX_TEXT_*` constants as budgets, so every
/// configuration written before this struct existed (no `text` key in
/// `merge-options.json`) deserializes — via the `#[serde(default)]` on
/// [`MergeOptions::text`] — to the same budgets. The options digest covers
/// the whole struct, so two runs with different text budgets can never
/// share a plan identity.
///
/// Validation is fail-closed: an enabled stage with a zero or over-ceiling
/// budget is a configuration error, never a silent clamp. While
/// `enabled == false` every budget is inert and validation is a no-op; the
/// stage is skipped entirely (recorded as `NotApplicable` with the disabled
/// reason in the decision report) and anything the remaining stages cannot
/// merge becomes an explicit conflict — ambiguous inputs are never guessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextMergeOptions {
    /// Master switch for the Text stage.
    pub enabled: bool,
    /// Largest per-side blob the stage will read: base, ours and theirs are
    /// each bounded by this, and oversized sides fall back to conflict.
    pub max_blob_bytes: u64,
    /// Largest merged output the stage will materialize. A merge whose
    /// result would exceed it is rejected — never truncated.
    pub max_output_bytes: usize,
    /// Largest Myers edit distance the stage will search per side. A side
    /// needing more than this fails closed to a conflict.
    pub max_diff_distance: usize,
}

impl TextMergeOptions {
    /// Hard ceiling on `max_blob_bytes`: the stage buffers all three sides,
    /// so this bounds ~3× the budget per path.
    pub const MAX_BLOB_BYTES_LIMIT: u64 = 64 * 1024 * 1024;
    /// Hard ceiling on `max_output_bytes` (the merged artifact plus the
    /// written blob stay bounded).
    pub const MAX_OUTPUT_BYTES_LIMIT: usize = 64 * 1024 * 1024;
    /// Hard ceiling on `max_diff_distance`. The bounded Myers search keeps
    /// a full backtrack trace, so transient memory grows ≈16·D² bytes and
    /// CPU ≈O(D²): 4096 caps the worst case at ≈256 MiB and ≈34M steps,
    /// while the 65536 one might naively allow would allocate ≈64 GiB of
    /// trace and OOM. Matches the JSON ordered-array policy bound
    /// (`merge_policy` validates 1..=4096 there too).
    pub const MAX_DIFF_DISTANCE_LIMIT: usize = 4096;

    /// Fail-closed budget validation. Skipped entirely while the stage is
    /// disabled — the budgets are inert then.
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.max_blob_bytes == 0 {
            return Err(crate::error::CasError::InvalidInput(
                "merge options text.max_blob_bytes must be non-zero while text merging is enabled"
                    .into(),
            ));
        }
        if self.max_blob_bytes > Self::MAX_BLOB_BYTES_LIMIT {
            return Err(crate::error::CasError::InvalidInput(format!(
                "merge options text.max_blob_bytes {} exceeds the {} limit",
                self.max_blob_bytes,
                Self::MAX_BLOB_BYTES_LIMIT
            )));
        }
        if self.max_output_bytes == 0 {
            return Err(crate::error::CasError::InvalidInput(
                "merge options text.max_output_bytes must be non-zero while text merging is enabled"
                    .into(),
            ));
        }
        if self.max_output_bytes > Self::MAX_OUTPUT_BYTES_LIMIT {
            return Err(crate::error::CasError::InvalidInput(format!(
                "merge options text.max_output_bytes {} exceeds the {} limit",
                self.max_output_bytes,
                Self::MAX_OUTPUT_BYTES_LIMIT
            )));
        }
        if self.max_diff_distance == 0 || self.max_diff_distance > Self::MAX_DIFF_DISTANCE_LIMIT {
            return Err(crate::error::CasError::InvalidInput(format!(
                "merge options text.max_diff_distance must be in 1..={} while text merging is \
                 enabled",
                Self::MAX_DIFF_DISTANCE_LIMIT
            )));
        }
        Ok(())
    }
}

impl Default for TextMergeOptions {
    fn default() -> Self {
        TextMergeOptions {
            enabled: true,
            max_blob_bytes: MAX_TEXT_BLOB_BYTES,
            max_output_bytes: MAX_TEXT_OUTPUT_BYTES,
            max_diff_distance: MAX_TEXT_DIFF_DISTANCE,
        }
    }
}

/// Opt-in merge upgrades (part A–D). Every field defaults to the strict
/// historical behavior: rename detection off, strict JSON, no plugins,
/// text merging on with the historical budgets. Options validate
/// fail-closed before a merge runs; a plugin name listed here but absent
/// from the registry is an error, never a silent skip.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOptions {
    pub rename: RenameOptions,
    /// `None` = strict JSON merging (the historical default). A validated
    /// [`JsonMergePolicy`] upgrades per-pointer behavior.
    pub json_policy: Option<JsonMergePolicy>,
    /// Semantic plugin names in priority order (registry keys).
    #[serde(default)]
    pub semantic_plugins: Vec<String>,
    /// Binary plugin names in priority order (registry keys).
    #[serde(default)]
    pub binary_plugins: Vec<String>,
    /// Bounded text-merge stage budgets. `#[serde(default)]` keeps every
    /// pre-`text` configuration (and `MergeOptions::default()`) byte-for-
    /// byte on the historical behavior; `MergeOptions::digest` covers it.
    #[serde(default)]
    pub text: TextMergeOptions,
}

impl MergeOptions {
    /// Fail-closed validation: rename bounds, policy invariants, and
    /// plugin names resolved against `registry` (required when any plugin
    /// is enabled).
    pub fn validate(&self, registry: Option<&crate::merge_plugins::PluginRegistry>) -> Result<()> {
        if let Some(registry) = registry {
            registry.validate()?;
        }
        self.rename.validate()?;
        if let Some(policy) = &self.json_policy {
            policy.validate()?;
        }
        self.text.validate()?;
        for name in &self.semantic_plugins {
            let Some(registry) = registry else {
                return Err(crate::error::CasError::InvalidInput(format!(
                    "merge options reference plugin {name:?} but no plugin registry is configured"
                )));
            };
            if registry.semantic(name).is_none() {
                return Err(crate::error::CasError::InvalidInput(format!(
                    "merge options reference unregistered semantic plugin {name:?}"
                )));
            }
        }
        for name in &self.binary_plugins {
            let Some(registry) = registry else {
                return Err(crate::error::CasError::InvalidInput(format!(
                    "merge options reference plugin {name:?} but no plugin registry is configured"
                )));
            };
            if registry.binary(name).is_none() {
                return Err(crate::error::CasError::InvalidInput(format!(
                    "merge options reference unregistered binary plugin {name:?}"
                )));
            }
        }
        Ok(())
    }

    /// blake3 over the canonical JSON of the options — the report's
    /// options digest.
    pub fn digest(&self) -> Hash {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        crate::hash::object_hash(b"mopts", &bytes)
    }
}

/// One merge invocation: options plus the plugin registry they resolve
/// against. [`MergeContext::legacy`] reproduces the bare
/// [`three_way_merge`] behavior exactly.
pub struct MergeContext<'a> {
    pub options: MergeOptions,
    pub registry: Option<&'a crate::merge_plugins::PluginRegistry>,
}

impl<'a> MergeContext<'a> {
    pub fn new(options: MergeOptions, registry: &'a crate::merge_plugins::PluginRegistry) -> Result<Self> {
        options.validate(Some(registry))?;
        Ok(MergeContext {
            options,
            registry: Some(registry),
        })
    }

    /// The historical engine: no rename detection, strict JSON, no
    /// plugins, no report.
    pub fn legacy() -> MergeContext<'static> {
        MergeContext {
            options: MergeOptions::default(),
            registry: None,
        }
    }
}

/// Deterministic per-path stage outcomes. Stages appear in the fixed
/// attempt order of `decide`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageTrace {
    pub stage: MergeStage,
    pub outcome: StageOutcome,
    /// blake3 content hashes of the stage's input snapshots (labeled).
    #[serde(default)]
    pub input_hashes: Vec<(String, Hash)>,
    /// blake3 of the stage's output artifact when one was produced.
    #[serde(default)]
    pub output_hash: Option<Hash>,
    /// Registration identity hash of the plugin that ran, if any.
    #[serde(default)]
    pub plugin_identity: Option<Hash>,
    /// RFC 6901 pointer conflict details (JSON stage only).
    #[serde(default)]
    pub json_conflicts: Vec<JsonConflictDetail>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeStage {
    Operations,
    Chunks,
    Json,
    SemanticPlugin { plugin: String },
    Text,
    BinaryPlugin { plugin: String, format: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StageOutcome {
    Applied,
    NotApplicable { reason: String },
    Rejected { reason: String },
    Conflict { reason: String },
}

/// Rename provenance attached to a relocated path's trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRename {
    pub old_path: Vec<u8>,
    pub side: RenameSide,
    pub method: RenameMethod,
}

/// How a path's decision ended. Tree entries record their (stale) tree
/// hash; blobs record the final content hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathOutcome {
    Taken { kind: EntryKind, hash: Hash },
    Dropped,
    Conflict { kind: MergeConflictKind },
}

/// Per-path decision report entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathTrace {
    pub path: Vec<u8>,
    pub rename: Option<PathRename>,
    pub stages: Vec<StageTrace>,
    pub outcome: PathOutcome,
}

/// Merge-level fail-closed / reconciliation events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeReportEvent {
    /// Rename detection is off for this run (reports must not imply
    /// otherwise).
    RenameDetectionDisabled { reason: String },
    /// Detection itself refused (budget).
    DetectionDisabled { reason: String },
    /// Pass-through of a per-side detection failure.
    Detection(RenameEvent),
    /// Same base path renamed to different targets; conflicts were
    /// injected at both destinations.
    DivergentRename {
        old_path: Vec<u8>,
        ours_new: Vec<u8>,
        theirs_new: Vec<u8>,
    },
    /// Multiple rename edges targeted one new path; all failed closed.
    RenameTargetCollision {
        new_path: Vec<u8>,
        sources: Vec<Vec<u8>>,
    },
    /// A rename edge's target is another edge's source (cross-side or
    /// same-side chain); all involved edges failed closed.
    RenameChainRejected { paths: Vec<Vec<u8>> },
    /// Exact two-cycle swap honored (ours: ours_old→ours_new, theirs the
    /// inverse).
    SwapHonored {
        ours_old: Vec<u8>,
        ours_new: Vec<u8>,
    },
}

/// The decision report for one merge run (part E). Construction is
/// canonical: paths sorted by raw bytes, stages in fixed order, events in
/// detection order, renames sorted by (old, new, side) — so identical
/// inputs always serialize to identical bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReport {
    pub version: u32,
    pub engine: MergeEngineKind,
    pub base: Hash,
    pub ours: Hash,
    pub theirs: Hash,
    pub options_digest: Hash,
    /// Detected rename edges with identity and similarity candidates.
    pub renames: Vec<RenameRecord>,
    pub events: Vec<MergeReportEvent>,
    pub paths: Vec<PathTrace>,
}

pub const MERGE_REPORT_VERSION: u32 = 1;


/// True when `ancestor == descendant` or `ancestor` is reachable from
/// `descendant` through commit parents. The fast-forward / up-to-date
/// primitive: a head at `ours` can fast-forward to `theirs` iff
/// `is_ancestor(ours, theirs)`; a merge of `theirs` into `ours` is already
/// up to date iff `theirs == ours` or `is_ancestor(theirs, ours)`.
///
/// Both arguments must name commit objects (trees carry no ancestry).
pub fn is_ancestor(store: &ObjectStore, ancestor: &Hash, descendant: &Hash) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let mut seen: HashSet<Hash> = HashSet::new();
    let mut queue: Vec<Hash> = vec![*descendant];
    while let Some(hash) = queue.pop() {
        let commit = store.read_commit(&hash)?;
        for parent in commit.parents {
            if parent == *ancestor {
                return Ok(true);
            }
            if seen.insert(parent) {
                queue.push(parent);
            }
        }
    }
    Ok(false)
}

/// The merge base of two commits: their maximal common ancestor under the
/// commit-parent partial order. Multi-parent (merge) commits contribute
/// every parent chain. Candidates that are strict ancestors of another
/// common ancestor are dropped (contained in another candidate's history);
/// when more than one maximal candidate survives, the
/// **byte-lexicographically smallest hash** wins — the documented P132
/// determinism strategy (git would recursively merge all of them into a
/// virtual base). `Ok(None)` = unrelated histories. `ours == theirs` yields
/// the commit itself.
///
/// Both arguments must name commit objects; trees carry no ancestry.
pub fn merge_base(store: &ObjectStore, ours: &Hash, theirs: &Hash) -> Result<Option<Hash>> {
    if ours == theirs {
        return Ok(Some(*ours));
    }
    // One memoized walk covers both sides: a commit reached from one side is
    // not read again for the other.
    let mut parents: HashMap<Hash, Vec<Hash>> = HashMap::new();
    let ours_ancestors = ancestors_with_parents(store, ours, &mut parents)?;
    let theirs_ancestors = ancestors_with_parents(store, theirs, &mut parents)?;
    let common: BTreeSet<Hash> = ours_ancestors
        .intersection(&theirs_ancestors)
        .copied()
        .collect();
    if common.is_empty() {
        return Ok(None);
    }
    // A common ancestor is maximal iff no OTHER common ancestor names it as
    // a parent: every commit on a path between two common ancestors is
    // itself common (an ancestor of a common ancestor is common to both
    // sides), so a strict-ancestor candidate always has a common child. One
    // pass over the common set answers it. Walking the full ancestry of
    // every candidate — the previous shape — is O(history^2) reads per call
    // once the shared history is deep: one fan-in step over a 3,000-commit
    // branch read about 4.5 million commits.
    let mut dominated: HashSet<Hash> = HashSet::new();
    for candidate in &common {
        if let Some(candidate_parents) = parents.get(candidate) {
            for parent in candidate_parents {
                if common.contains(parent) {
                    dominated.insert(*parent);
                }
            }
        }
    }
    // P132 determinism strategy: lexicographically lowest hash among the
    // maximal common ancestors (see module docs).
    Ok(common
        .into_iter()
        .filter(|candidate| !dominated.contains(candidate))
        .min())
}

/// Three-way tree merge of `base`, `ours` and `theirs`. Each argument may
/// name a commit (P131 refs) or a legacy tree ref; the tree roots are
/// resolved via [`ObjectStore::tree_root_for_ref`]. Refs and plans are not
/// mutated. Returns either the merged in-memory [`WorkingTree`] or conflicts
/// sorted by raw path bytes; automatic content merges append CAS objects.
///
/// This is the historical signature: strict behavior, no rename detection,
/// no plugins, no report. See [`three_way_merge_ctx`] for the opt-in
/// rename-aware / policy / plugin engine with its decision report.
pub fn three_way_merge(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
) -> Result<MergeTreeOutcome> {
    Ok(three_way_merge_ctx(store, base, ours, theirs, &MergeContext::legacy())?.outcome)
}

/// One context-driven merge run: the outcome plus the canonical decision
/// report.
pub struct MergeRun {
    pub outcome: MergeTreeOutcome,
    pub report: MergeReport,
}

/// The full engine: rename-aware tree merge (when enabled), versioned JSON
/// policies, verified semantic/binary plugins, and the deterministic
/// decision report. With [`MergeContext::legacy`] this is byte-equivalent
/// to [`three_way_merge`] on the outcome.
#[allow(clippy::type_complexity)]
pub fn three_way_merge_ctx(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
    ctx: &MergeContext,
) -> Result<MergeRun> {
    three_way_merge_ctx_with_memo(
        store,
        base,
        ours,
        theirs,
        ctx,
        &mut crate::attrs::AttrsMemo::new(),
    )
}

/// [`three_way_merge_ctx`] with a caller-owned attrs memo, so one merge
/// plan's rename detection and identity pass decode each attrs block once.
#[allow(clippy::type_complexity)]
pub fn three_way_merge_ctx_with_memo(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
    ctx: &MergeContext,
    memo: &mut crate::attrs::AttrsMemo,
) -> Result<MergeRun> {
    ctx.options.validate(ctx.registry)?;
    let base_root = store.tree_root_for_ref(base)?;
    let ours_root = store.tree_root_for_ref(ours)?;
    let theirs_root = store.tree_root_for_ref(theirs)?;
    let commits = MergeCommits {
        base: *base,
        ours: *ours,
        theirs: *theirs,
    };
    let mut report = MergeReport {
        version: MERGE_REPORT_VERSION,
        engine: MergeEngineKind::Legacy,
        base: *base,
        ours: *ours,
        theirs: *theirs,
        options_digest: ctx.options.digest(),
        renames: Vec::new(),
        events: Vec::new(),
        paths: Vec::new(),
    };
    let mut decided: BTreeMap<Vec<u8>, Decision> = BTreeMap::new();
    let mut surviving_edges: Option<(
        BTreeMap<Vec<u8>, RenameEdge>,
        BTreeMap<Vec<u8>, RenameEdge>,
    )> = None;
    if ctx.options.rename.enabled {
        let base_map = flatten_live(store, &base_root)?;
        let ours_map = flatten_live(store, &ours_root)?;
        let theirs_map = flatten_live(store, &theirs_root)?;
        match detect_renames_with_memo(
            store,
            &base_map,
            &ours_map,
            &theirs_map,
            &ctx.options.rename,
            memo,
        )? {
            RenameDetection::Disabled { reason } => {
                report
                    .events
                    .push(MergeReportEvent::DetectionDisabled { reason });
                report
                    .events
                    .push(MergeReportEvent::RenameDetectionDisabled {
                        reason: "detection refused for this run; legacy decisions used".into(),
                    });
            }
            RenameDetection::Enabled { ours: ours_side, theirs: theirs_side } => {
                report.engine = MergeEngineKind::RenameAware;
                for event in ours_side.events.iter().chain(theirs_side.events.iter()) {
                    report.events.push(MergeReportEvent::Detection(event.clone()));
                }
                let mut renames = ours_side.records;
                renames.extend(theirs_side.records);
                renames.sort_by(|a, b| {
                    a.old_path
                        .cmp(&b.old_path)
                        .then(a.new_path.cmp(&b.new_path))
                        .then(side_rank(a.side).cmp(&side_rank(b.side)))
                });
                report.renames = renames;
                surviving_edges = Some((ours_side.edges, theirs_side.edges));
            }
        }
    } else {
        report.events.push(MergeReportEvent::RenameDetectionDisabled {
            reason: "options.rename.enabled is false: no rename detection ran".into(),
        });
    }

    let mut builder = ReportBuilder::new(true, &mut report);
    match surviving_edges.take() {
        Some((ours_edges, theirs_edges)) => {
            let base_map = flatten_live(store, &base_root)?;
            let ours_map = flatten_live(store, &ours_root)?;
            let theirs_map = flatten_live(store, &theirs_root)?;
            let (surviving_ours, surviving_theirs) = flat_rename_aware_decisions(
                store,
                base_map,
                ours_map,
                theirs_map,
                &ours_edges,
                &theirs_edges,
                commits,
                ctx,
                &mut builder,
                &mut decided,
            )?;
            // The report lists only edges that SURVIVED reconciliation;
            // rejected ones are visible as events.
            builder
                .report
                .renames
                .retain(|record| {
                    let edges = match record.side {
                        RenameSide::Ours => &surviving_ours,
                        RenameSide::Theirs => &surviving_theirs,
                    };
                    edges
                        .get(&record.old_path)
                        .is_some_and(|edge| edge.new_path == record.new_path)
                });
        }
        None => {
            merge_decisions(
                store,
                &base_root,
                &ours_root,
                &theirs_root,
                commits,
                ctx,
                &mut builder,
                &mut decided,
            )?;
        }
    }

    // Shared tail: conflicts, structural ancestry pass, tree build, and
    // per-path outcome recording.
    let outcome = finalize_merge(store, &base_root, &ours_root, &theirs_root, decided, &mut builder)?;
    let report = builder.finish();
    Ok(MergeRun { outcome, report })
}

fn side_rank(side: RenameSide) -> u8 {
    match side {
        RenameSide::Ours => 0,
        RenameSide::Theirs => 1,
    }
}

/// The rename-aware engine (part A). Input: the three LIVE flattened
/// trees and the per-side detected edges (already free of detection-level
/// ambiguity). Reconciliation passes, in deterministic order:
///
/// 1. target collisions (distinct sources → one target) fail every
///    involved edge closed;
/// 2. exact two-cycles (swap) are honored with forced decisions at both
///    coordinates (and their whole subtrees for directory swaps);
/// 3. remaining chains (an edge target that is another edge's source)
///    fail closed to fixpoint;
/// 4. divergent renames (same source, different targets) inject conflicts
///    at BOTH destinations — every resolution there is self-contained, so
///    no ghost of the old path survives a resolution pass;
/// 5. convergent renames (same source, same target) decide at the target
///    with the borrowed base entry from the source;
/// 6. one-sided renames decide at the relocated coordinate (follow /
///    rename-delete conflict / AddAdd against independent target content),
///    drop the old coordinate, and relocate the whole subtree for
///    directory edges;
/// 7. every path not already decided falls through the standard
///    three-way decision at base coordinates.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
fn flat_rename_aware_decisions(
    store: &ObjectStore,
    base_map: BTreeMap<Vec<u8>, Entry>,
    ours_map: BTreeMap<Vec<u8>, Entry>,
    theirs_map: BTreeMap<Vec<u8>, Entry>,
    ours_edges: &BTreeMap<Vec<u8>, RenameEdge>,
    theirs_edges: &BTreeMap<Vec<u8>, RenameEdge>,
    commits: MergeCommits,
    ctx: &MergeContext,
    builder: &mut ReportBuilder,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) -> Result<(
    BTreeMap<Vec<u8>, RenameEdge>,
    BTreeMap<Vec<u8>, RenameEdge>,
)> {
    let mut ours_edges = ours_edges.clone();
    let mut theirs_edges = theirs_edges.clone();
    // Edges that SURVIVED reconciliation and were applied to the decision
    // map; the report's rename records keep only these.
    let mut applied_ours: BTreeMap<Vec<u8>, RenameEdge> = BTreeMap::new();
    let mut applied_theirs: BTreeMap<Vec<u8>, RenameEdge> = BTreeMap::new();

    // Pass 1: target collisions.
    {
        let mut by_new: BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>> = BTreeMap::new();
        for edge in ours_edges.values().chain(theirs_edges.values()) {
            by_new
                .entry(edge.new_path.clone())
                .or_default()
                .insert(edge.old_path.clone());
        }
        let collisions: Vec<Vec<u8>> = by_new
            .into_iter()
            .filter(|(_, sources)| sources.len() >= 2)
            .map(|(new_path, _)| new_path)
            .collect();
        for new_path in collisions {
            let mut sources: Vec<Vec<u8>> = ours_edges
                .values()
                .chain(theirs_edges.values())
                .filter(|edge| edge.new_path == new_path)
                .map(|edge| edge.old_path.clone())
                .collect();
            sources.sort();
            sources.dedup();
            builder.report.events.push(MergeReportEvent::RenameTargetCollision {
                new_path: new_path.clone(),
                sources,
            });
            retain_edges(&mut ours_edges, |edge| edge.new_path != new_path);
            retain_edges(&mut theirs_edges, |edge| edge.new_path != new_path);
        }
    }

    // Pass 2: exact two-cycle swaps.
    {
        let swaps: Vec<(Vec<u8>, Vec<u8>)> = ours_edges
            .iter()
            .filter(|(_, edge)| edge.method == RenameMethod::ExactIdentity)
            .filter_map(|(old_path, edge)| {
                let inverse = theirs_edges.get(&edge.new_path)?;
                (inverse.method == RenameMethod::ExactIdentity && inverse.new_path == *old_path)
                    .then(|| (old_path.clone(), edge.new_path.clone()))
            })
            .collect();
        for (ours_old, shared_new) in swaps {
            builder.report.events.push(MergeReportEvent::SwapHonored {
                ours_old: ours_old.clone(),
                ours_new: shared_new.clone(),
            });
            if let Some(edge) = ours_edges.get(&ours_old).cloned() {
                applied_ours.insert(ours_old.clone(), edge);
            }
            if let Some(edge) = theirs_edges.get(&shared_new).cloned() {
                applied_theirs.insert(shared_new.clone(), edge);
            }
            force_swap(
                &base_map,
                &ours_map,
                &theirs_map,
                &ours_old,
                &shared_new,
                builder,
                decided,
            );
            ours_edges.remove(&ours_old);
            theirs_edges.remove(&shared_new);
        }
    }

    // Pass 3: chain fixpoint — any node that is both an edge target and an
    // edge source fails every edge touching it closed.
    loop {
        let mut targets: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut sources: BTreeSet<Vec<u8>> = BTreeSet::new();
        for edge in ours_edges.values().chain(theirs_edges.values()) {
            targets.insert(edge.new_path.clone());
            sources.insert(edge.old_path.clone());
        }
        let chain_nodes: Vec<Vec<u8>> = targets.intersection(&sources).cloned().collect();
        if chain_nodes.is_empty() {
            break;
        }
        let chain_set: BTreeSet<Vec<u8>> = chain_nodes.iter().cloned().collect();
        let mut affected: BTreeSet<Vec<u8>> = chain_set.clone();
        for edge in ours_edges.values().chain(theirs_edges.values()) {
            if chain_set.contains(&edge.old_path) || chain_set.contains(&edge.new_path) {
                affected.insert(edge.old_path.clone());
                affected.insert(edge.new_path.clone());
            }
        }
        builder
            .report
            .events
            .push(MergeReportEvent::RenameChainRejected {
                paths: affected.into_iter().collect(),
            });
        retain_edges(&mut ours_edges, |edge| {
            !chain_set.contains(&edge.old_path) && !chain_set.contains(&edge.new_path)
        });
        retain_edges(&mut theirs_edges, |edge| {
            !chain_set.contains(&edge.old_path) && !chain_set.contains(&edge.new_path)
        });
    }

    // Passes 4 + 5: divergent and convergent renames over shared sources.
    {
        let common: Vec<Vec<u8>> = ours_edges
            .keys()
            .filter(|old| theirs_edges.contains_key(*old))
            .cloned()
            .collect();
        for old in common {
            let ours_edge = ours_edges[&old].clone();
            let theirs_edge = theirs_edges[&old].clone();
            if ours_edge.new_path != theirs_edge.new_path {
                applied_ours.insert(old.clone(), ours_edge.clone());
                applied_theirs.insert(old.clone(), theirs_edge.clone());
                builder.report.events.push(MergeReportEvent::DivergentRename {
                    old_path: old.clone(),
                    ours_new: ours_edge.new_path.clone(),
                    theirs_new: theirs_edge.new_path.clone(),
                });
                // Conflicts at both destinations. Sides carry the mover's
                // content, so every resolution is self-contained:
                // Ours@A + Delete@B keeps only the ours move, and so on.
                decided.insert(
                    ours_edge.new_path.clone(),
                    Decision::Conflict(Box::new(MergeConflict {
                        path: ours_edge.new_path.clone(),
                        kind: MergeConflictKind::AddAdd,
                        base: None,
                        ours: ours_map.get(&ours_edge.new_path).copied(),
                        theirs: theirs_map.get(&ours_edge.new_path).copied(),
                        resolution: None,
                    })),
                );
                decided.insert(
                    theirs_edge.new_path.clone(),
                    Decision::Conflict(Box::new(MergeConflict {
                        path: theirs_edge.new_path.clone(),
                        kind: MergeConflictKind::AddAdd,
                        base: None,
                        ours: ours_map.get(&theirs_edge.new_path).copied(),
                        theirs: theirs_map.get(&theirs_edge.new_path).copied(),
                        resolution: None,
                    })),
                );
                decided.insert(old.clone(), Decision::Drop);
                builder.set_rename(
                    &ours_edge.new_path,
                    PathRename {
                        old_path: old.clone(),
                        side: RenameSide::Ours,
                        method: ours_edge.method,
                    },
                );
                builder.set_rename(
                    &theirs_edge.new_path,
                    PathRename {
                        old_path: old.clone(),
                        side: RenameSide::Theirs,
                        method: theirs_edge.method,
                    },
                );
            } else {
                // Convergent: decide at the shared target with the
                // borrowed base entry; the source drops naturally.
                applied_ours.insert(old.clone(), ours_edge.clone());
                applied_theirs.insert(old.clone(), theirs_edge.clone());
                let base_entry = base_map.get(&old).copied();
                let decision = decide_ctx(
                    store,
                    &ours_edge.new_path,
                    base_entry,
                    ours_map.get(&ours_edge.new_path).copied(),
                    theirs_map.get(&ours_edge.new_path).copied(),
                    commits,
                    ctx,
                    builder,
                )?;
                decided.insert(ours_edge.new_path.clone(), decision);
                let drop = decide_ctx(
                    store,
                    &old,
                    base_entry,
                    None,
                    None,
                    commits,
                    ctx,
                    builder,
                )?;
                decided.insert(old.clone(), drop);
                builder.set_rename(
                    &ours_edge.new_path,
                    PathRename {
                        old_path: old.clone(),
                        side: RenameSide::Ours,
                        method: ours_edge.method,
                    },
                );
            }
            ours_edges.remove(&old);
            theirs_edges.remove(&old);
        }
    }

    // Pass 6: one-sided edges (both sides' remainders), in deterministic
    // (old, side) order. Directory edges relocate their whole subtree.
    {
        let mut one_sided: Vec<(RenameSide, RenameEdge)> = ours_edges
            .values()
            .map(|edge| (RenameSide::Ours, edge.clone()))
            .chain(theirs_edges.values().map(|edge| (RenameSide::Theirs, edge.clone())))
            .collect();
        one_sided.sort_by(|a, b| {
            a.1.old_path
                .cmp(&b.1.old_path)
                .then(a.1.new_path.cmp(&b.1.new_path))
                .then(side_rank(a.0).cmp(&side_rank(b.0)))
        });
        let remaining_edge_sources: BTreeSet<Vec<u8>> = ours_edges
            .keys()
            .chain(theirs_edges.keys())
            .cloned()
            .collect();
        for (side, edge) in one_sided {
            relocate_edge(
                store,
                &base_map,
                &ours_map,
                &theirs_map,
                side,
                &edge,
                &remaining_edge_sources,
                commits,
                ctx,
                builder,
                decided,
            )?;
            match side {
                RenameSide::Ours => {
                    applied_ours.insert(edge.old_path.clone(), edge.clone());
                }
                RenameSide::Theirs => {
                    applied_theirs.insert(edge.old_path.clone(), edge.clone());
                }
            }
        }
    }

    // Pass 7: standard three-way decisions for every path not touched by
    // a rename edge.
    let paths: BTreeSet<Vec<u8>> = base_map
        .keys()
        .chain(ours_map.keys())
        .chain(theirs_map.keys())
        .cloned()
        .collect();
    for path in paths {
        if decided.contains_key(&path) {
            continue;
        }
        let decision = decide_ctx(
            store,
            &path,
            base_map.get(&path).copied(),
            ours_map.get(&path).copied(),
            theirs_map.get(&path).copied(),
            commits,
            ctx,
            builder,
        )?;
        decided.insert(path, decision);
    }
    Ok((applied_ours, applied_theirs))
}

fn retain_edges<F: FnMut(&RenameEdge) -> bool>(
    edges: &mut BTreeMap<Vec<u8>, RenameEdge>,
    mut keep: F,
) {
    let doomed: Vec<Vec<u8>> = edges
        .iter()
        .filter(|(_, edge)| !keep(edge))
        .map(|(old, _)| old.clone())
        .collect();
    for old in doomed {
        edges.remove(&old);
    }
}

/// Swap pair: `ours` moved ours_old→shared_new while `theirs` moved
/// shared_new→ours_old (exact identity both ways). Both moves are taken at
/// their new coordinates; for directory swaps every descendant follows the
/// same forced take.
fn force_swap(
    base_map: &BTreeMap<Vec<u8>, Entry>,
    ours_map: &BTreeMap<Vec<u8>, Entry>,
    theirs_map: &BTreeMap<Vec<u8>, Entry>,
    ours_old: &[u8],
    shared_new: &[u8],
    builder: &mut ReportBuilder,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) {
    let take = |path: &[u8], map: &BTreeMap<Vec<u8>, Entry>, decided: &mut BTreeMap<Vec<u8>, Decision>| {
        if let Some(entry) = map.get(path) {
            decided.insert(path.to_vec(), Decision::Take(*entry));
        }
    };
    take(shared_new, ours_map, decided);
    take(ours_old, theirs_map, decided);
    let mut prefix = ours_old.to_vec();
    prefix.push(b'/');
    let ours_relocated: Vec<Vec<u8>> = base_map
        .range(prefix.clone()..)
        .take_while(|(path, _)| path.starts_with(&prefix))
        .map(|(path, _)| path.clone())
        .collect();
    for descendant in ours_relocated {
        let rel = &descendant[prefix.len()..];
        let mut target = shared_new.to_vec();
        target.push(b'/');
        target.extend_from_slice(rel);
        take(&target, ours_map, decided);
        take(&descendant, theirs_map, decided);
        builder.set_rename(
            &target,
            PathRename {
                old_path: descendant.clone(),
                side: RenameSide::Ours,
                method: RenameMethod::ExactIdentity,
            },
        );
        builder.set_rename(
            &descendant,
            PathRename {
                old_path: shared_new.to_vec(),
                side: RenameSide::Theirs,
                method: RenameMethod::ExactIdentity,
            },
        );
    }
    builder.set_rename(
        shared_new,
        PathRename {
            old_path: ours_old.to_vec(),
            side: RenameSide::Ours,
            method: RenameMethod::ExactIdentity,
        },
    );
    builder.set_rename(
        ours_old,
        PathRename {
            old_path: shared_new.to_vec(),
            side: RenameSide::Theirs,
            method: RenameMethod::ExactIdentity,
        },
    );
}

/// One one-sided rename edge: decide the relocated coordinate pair
/// (old→new), and for a directory edge relocate every base descendant that
/// is not itself an edge source.
#[allow(clippy::too_many_arguments)]
fn relocate_edge(
    store: &ObjectStore,
    base_map: &BTreeMap<Vec<u8>, Entry>,
    ours_map: &BTreeMap<Vec<u8>, Entry>,
    theirs_map: &BTreeMap<Vec<u8>, Entry>,
    side: RenameSide,
    edge: &RenameEdge,
    remaining_edge_sources: &BTreeSet<Vec<u8>>,
    commits: MergeCommits,
    ctx: &MergeContext,
    builder: &mut ReportBuilder,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) -> Result<()> {
    let tree_edge = edge.kind == EntryKind::Tree;
    relocate_one(
        store,
        base_map,
        ours_map,
        theirs_map,
        side,
        &edge.old_path,
        &edge.new_path,
        tree_edge,
        edge.method,
        commits,
        ctx,
        builder,
        decided,
    )?;
    if !tree_edge {
        return Ok(());
    }
    let mut prefix = edge.old_path.clone();
    prefix.push(b'/');
    let descendants: Vec<Vec<u8>> = base_map
        .range(prefix.clone()..)
        .take_while(|(path, _)| path.starts_with(&prefix))
        .filter(|(path, _)| !remaining_edge_sources.contains(*path))
        .map(|(path, _)| path.clone())
        .collect();
    for descendant in descendants {
        let rel = &descendant[prefix.len()..];
        let mut new_path = edge.new_path.clone();
        new_path.push(b'/');
        new_path.extend_from_slice(rel);
        relocate_one(
            store,
            base_map,
            ours_map,
            theirs_map,
            side,
            &descendant,
            &new_path,
            true,
            edge.method,
            commits,
            ctx,
            builder,
            decided,
        )?;
    }
    Ok(())
}

/// The relocated decision for one old→new coordinate pair:
///
/// * target not in base + other side deleted the source → rename/delete
///   conflict at the target (sides carry the mover's content);
/// * target not in base + other side live at source or target → standard
///   decide with the borrowed base (edit follow, AddAdd against
///   independent target content);
/// * target in base + other side unchanged there → the mover's content
///   wins at the target; the old coordinate resolves by the standard rule
///   (drop, or DeleteEdit when the other side edited the source);
/// * target in base + other side changed it there → real three-way at the
///   target over ITS base.
#[allow(clippy::too_many_arguments)]
fn relocate_one(
    store: &ObjectStore,
    base_map: &BTreeMap<Vec<u8>, Entry>,
    ours_map: &BTreeMap<Vec<u8>, Entry>,
    theirs_map: &BTreeMap<Vec<u8>, Entry>,
    side: RenameSide,
    old: &[u8],
    new: &[u8],
    allow_base_fallback: bool,
    method: RenameMethod,
    commits: MergeCommits,
    ctx: &MergeContext,
    builder: &mut ReportBuilder,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) -> Result<()> {
    let Some(base_entry) = base_map.get(old).copied() else {
        // Edges always start from live base paths; a missing entry means
        // state moved between detection and decision — fail closed.
        decided.insert(old.to_vec(), Decision::Drop);
        return Ok(());
    };
    let (s_map, o_map) = match side {
        RenameSide::Ours => (ours_map, theirs_map),
        RenameSide::Theirs => (theirs_map, ours_map),
    };
    let s_entry = s_map
        .get(new)
        .copied()
        .or_else(|| (allow_base_fallback && s_map.get(old).is_none()).then_some(base_entry));
    builder.set_rename(
        new,
        PathRename {
            old_path: old.to_vec(),
            side,
            method,
        },
    );
    let target_in_base = base_map.contains_key(new);
    if !target_in_base {
        let other_at_new = o_map.get(new).copied();
        let other_at_old = o_map.get(old).copied();
        if other_at_new.is_none() && other_at_old.is_none() {
            // Other side deleted the source: rename/delete conflict at the
            // new path. Sides: the mover's relocated content vs nothing.
            let (ours_entry, theirs_entry) = match side {
                RenameSide::Ours => (s_entry, None),
                RenameSide::Theirs => (None, s_entry),
            };
            decided.insert(
                new.to_vec(),
                Decision::Conflict(Box::new(MergeConflict {
                    path: new.to_vec(),
                    kind: MergeConflictKind::DeleteEdit,
                    base: Some(base_entry),
                    ours: ours_entry,
                    theirs: theirs_entry,
                    resolution: None,
                })),
            );
            decided.insert(old.to_vec(), Decision::Drop);
            return Ok(());
        }
        let decision = match (other_at_new, other_at_old) {
            // Independent content at the target (rename vs target add):
            // base=None so the moved file and the add genuinely contend as
            // AddAdd instead of the borrowed base silently picking a side.
            (Some(other_entry), _) => {
                decide_ctx(store, new, None, s_entry, Some(other_entry), commits, ctx, builder)?
            }
            // Other side only touched the source: its state follows to the
            // new coordinate over the borrowed base (edit follow).
            (None, Some(other_entry)) => {
                decide_ctx(
                    store,
                    new,
                    Some(base_entry),
                    s_entry,
                    Some(other_entry),
                    commits,
                    ctx,
                    builder,
                )?
            }
            (None, None) => unreachable!("handled by the rename/delete arm above"),
        };
        decided.insert(new.to_vec(), decision);
        if other_at_new.is_some() {
            // The other side's state at the old coordinate stays
            // independent: unchanged → drop, edited → DeleteEdit there.
            let decision = decide_ctx(
                store,
                old,
                Some(base_entry),
                None,
                other_at_old,
                commits,
                ctx,
                builder,
            )?;
            decided.insert(old.to_vec(), decision);
        } else {
            decided.insert(old.to_vec(), Decision::Drop);
        }
        return Ok(());
    }
    let base_at_new = base_map.get(new).copied();
    let other_at_new = o_map.get(new).copied();
    if other_at_new == base_at_new {
        // The other side never touched the target: the mover's content wins.
        if let Some(entry) = s_entry {
            decided.insert(new.to_vec(), Decision::Take(entry));
        }
    } else {
        let decision = decide_ctx(
            store,
            new,
            base_at_new,
            s_entry,
            other_at_new,
            commits,
            ctx,
            builder,
        )?;
        decided.insert(new.to_vec(), decision);
    }
    // The old coordinate: the mover deleted it, the other side's state
    // decides between drop and DeleteEdit.
    let decision = decide_ctx(
        store,
        old,
        Some(base_entry),
        None,
        o_map.get(old).copied(),
        commits,
        ctx,
        builder,
    )?;
    decided.insert(old.to_vec(), decision);
    Ok(())
}

/// Flattens a tree DAG into a LIVE path → entry map (Deleted tombstones
/// normalized to absent — merge treats them as absence everywhere).
fn flatten_live(store: &ObjectStore, root: &Hash) -> Result<BTreeMap<Vec<u8>, Entry>> {
    let mut out: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    let mut stack: Vec<(Hash, Vec<u8>)> = vec![(*root, b"/".to_vec())];
    while let Some((hash, prefix)) = stack.pop() {
        let (_body, entries) = load_tree_entries(store, &hash)?;
        for (name, entry) in entries {
            if entry.kind == EntryKind::Deleted {
                continue;
            }
            let path = child_path(&prefix, &name);
            if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH {
                stack.push((entry.hash, path.clone()));
            }
            out.insert(path, entry);
        }
    }
    Ok(out)
}

/// Deterministic per-path report accumulator.
struct ReportBuilder<'a> {
    enabled: bool,
    index: HashMap<Vec<u8>, usize>,
    report: &'a mut MergeReport,
}

impl<'a> ReportBuilder<'a> {
    fn new(enabled: bool, report: &'a mut MergeReport) -> Self {
        ReportBuilder {
            enabled,
            index: HashMap::new(),
            report,
        }
    }

    fn path_mut(&mut self, path: &[u8]) -> &mut PathTrace {
        if let Some(position) = self.index.get(path) {
            return &mut self.report.paths[*position];
        }
        self.report.paths.push(PathTrace {
            path: path.to_vec(),
            rename: None,
            stages: Vec::new(),
            outcome: PathOutcome::Dropped,
        });
        let position = self.report.paths.len() - 1;
        self.index.insert(path.to_vec(), position);
        &mut self.report.paths[position]
    }

    fn record_stage(&mut self, path: &[u8], trace: StageTrace) {
        if !self.enabled {
            return;
        }
        self.path_mut(path).stages.push(trace);
    }

    fn set_rename(&mut self, path: &[u8], rename: PathRename) {
        if !self.enabled {
            return;
        }
        self.path_mut(path).rename = Some(rename);
    }

    fn record_outcome(&mut self, path: &[u8], outcome: PathOutcome) {
        if !self.enabled {
            return;
        }
        self.path_mut(path).outcome = outcome;
    }

    fn finish(self) -> MergeReport {
        self.report.paths.sort_by(|a, b| a.path.cmp(&b.path));
        std::mem::replace(
            self.report,
            MergeReport {
                version: MERGE_REPORT_VERSION,
                engine: MergeEngineKind::Legacy,
                base: ZERO_HASH,
                ours: ZERO_HASH,
                theirs: ZERO_HASH,
                options_digest: ZERO_HASH,
                renames: Vec::new(),
                events: Vec::new(),
                paths: Vec::new(),
            },
        )
    }
}

/// Every commit reachable from `start` (inclusive), over all parent chains,
/// recording each visited commit's parents in `parents` so the caller can
/// walk the DAG afterwards without reading a commit twice.
fn ancestors_with_parents(
    store: &ObjectStore,
    start: &Hash,
    parents: &mut HashMap<Hash, Vec<Hash>>,
) -> Result<HashSet<Hash>> {
    let mut seen: HashSet<Hash> = HashSet::new();
    let mut queue: Vec<Hash> = vec![*start];
    while let Some(hash) = queue.pop() {
        if !seen.insert(hash) {
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = parents.entry(hash) {
            let commit = store.read_commit(&hash)?;
            slot.insert(commit.parents);
        }
        if let Some(commit_parents) = parents.get(&hash) {
            for parent in commit_parents {
                if !seen.contains(parent) {
                    queue.push(*parent);
                }
            }
        }
    }
    Ok(seen)
}

/// Flattens a tree DAG into path → entry (raw vpaths). Tombstones are kept
/// as keys (they normalize to absent in [`view`]); Tree entries are
/// descended except the ZERO_HASH empty-dir sentinel, which stays a leaf.
#[cfg(test)]
fn flatten_tree(store: &ObjectStore, root: &Hash) -> Result<BTreeMap<Vec<u8>, Entry>> {
    let mut out: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    let mut stack: Vec<(Hash, Vec<u8>)> = vec![(*root, b"/".to_vec())];
    while let Some((hash, prefix)) = stack.pop() {
        let (_body, entries) = load_tree_entries(store, &hash)?;
        for (name, entry) in entries {
            let mut path = if prefix.as_slice() == b"/" {
                let mut p = b"/".to_vec();
                p.extend_from_slice(&name);
                p
            } else {
                let mut p = prefix.clone();
                p.push(b'/');
                p.extend_from_slice(&name);
                p
            };
            if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH {
                stack.push((entry.hash, path.clone()));
            }
            out.insert(std::mem::take(&mut path), entry);
        }
    }
    Ok(out)
}

fn entry_map(store: &ObjectStore, root: &Hash) -> Result<BTreeMap<Vec<u8>, Entry>> {
    let (_, entries) = load_tree_entries(store, root)?;
    Ok(entries.into_iter().collect())
}

fn lookup_path(store: &ObjectStore, root: &Hash, path: &[u8]) -> Result<Option<Entry>> {
    let names: Vec<&[u8]> = path
        .split(|byte| *byte == b'/')
        .filter(|name| !name.is_empty())
        .collect();
    let mut entries = entry_map(store, root)?;
    for (index, name) in names.iter().enumerate() {
        let Some(entry) = live_entry(entries.get(*name)) else {
            return Ok(None);
        };
        if index + 1 == names.len() {
            return Ok(Some(entry));
        }
        if entry.kind != EntryKind::Tree || entry.hash == ZERO_HASH {
            return Ok(None);
        }
        entries = entry_map(store, &entry.hash)?;
    }
    Ok(None)
}

fn child_path(parent: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = parent.to_vec();
    if parent != b"/" {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

fn live_entry(entry: Option<&Entry>) -> Option<Entry> {
    match entry {
        Some(entry) if entry.kind != EntryKind::Deleted => Some(*entry),
        _ => None,
    }
}

fn same_subtree(store: &ObjectStore, a: Option<Entry>, b: Option<Entry>) -> Result<bool> {
    if !sides_equal(store, a.as_ref(), b.as_ref())? {
        return Ok(false);
    }
    Ok(match (a, b) {
        (Some(a), Some(b)) if a.kind == EntryKind::Tree => a.hash == b.hash,
        _ => true,
    })
}

fn take_path(entry: Option<Entry>) -> Decision {
    match entry {
        Some(entry) => Decision::Take(entry),
        None => Decision::Drop,
    }
}

fn flatten_entry(
    store: &ObjectStore,
    path: &[u8],
    entry: Option<Entry>,
    out: &mut BTreeMap<Vec<u8>, Entry>,
) -> Result<()> {
    let Some(entry) = entry else {
        return Ok(());
    };
    out.insert(path.to_vec(), entry);
    if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH {
        for (name, child) in entry_map(store, &entry.hash)? {
            flatten_entry(store, &child_path(path, &name), Some(child), out)?;
        }
    }
    Ok(())
}

/// Shared merge tail: collect conflicts, run the structural ancestry pass,
/// build the merged tree, and record per-path outcomes into the report.
fn finalize_merge(
    store: &ObjectStore,
    base_root: &Hash,
    ours_root: &Hash,
    theirs_root: &Hash,
    decided: BTreeMap<Vec<u8>, Decision>,
    builder: &mut ReportBuilder,
) -> Result<MergeTreeOutcome> {
    // Preserve every per-path conflict before checking whether an ancestor's
    // resolution also leaves live descendants under a non-tree entry.
    let mut conflicts: Vec<MergeConflict> = decided
        .values()
        .filter_map(|decision| match decision {
            Decision::Conflict(conflict) => Some(conflict.as_ref().clone()),
            _ => None,
        })
        .collect();

    // Ancestry pass: a path that resolved to a non-tree entry or a deletion
    // while live content survives below it is a file/dir structural
    // conflict at the ancestor, even though the ancestor decided cleanly.
    for (path, decision) in &decided {
        let contested = match decision {
            Decision::Take(entry) => entry.kind != EntryKind::Tree,
            Decision::Drop => true,
            Decision::Conflict(_) => false, // already reported per path
        };
        if !contested {
            continue;
        }
        let mut prefix = path.clone();
        prefix.push(b'/');
        let descendant_live = decided
            .range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
            .any(|(_, d)| match d {
                Decision::Take(_) => true,
                Decision::Conflict(c) => c.ours.is_some() || c.theirs.is_some(),
                Decision::Drop => false,
            });
        if descendant_live {
            conflicts.push(MergeConflict {
                path: path.clone(),
                kind: MergeConflictKind::Structural,
                base: lookup_path(store, base_root, path)?,
                ours: lookup_path(store, ours_root, path)?,
                theirs: lookup_path(store, theirs_root, path)?,
                resolution: None,
            });
        }
    }

    for (path, decision) in &decided {
        builder.record_outcome(
            path,
            match decision {
                Decision::Take(entry) => PathOutcome::Taken {
                    kind: entry.kind,
                    hash: entry.hash,
                },
                Decision::Drop => PathOutcome::Dropped,
                Decision::Conflict(conflict) => PathOutcome::Conflict { kind: conflict.kind },
            },
        );
    }

    if !conflicts.is_empty() {
        conflicts.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(MergeTreeOutcome::Conflicts(conflicts));
    }

    let expand_subtrees: BTreeSet<Vec<u8>> = decided
        .iter()
        .filter_map(|(path, decision)| {
            let Decision::Take(entry) = decision else {
                return None;
            };
            if entry.kind != EntryKind::Tree || entry.hash == ZERO_HASH {
                return None;
            }
            let mut prefix = path.clone();
            prefix.push(b'/');
            decided
                .range(prefix.clone()..)
                .take_while(|(candidate, _)| candidate.starts_with(&prefix))
                .next()
                .is_none()
                .then(|| path.clone())
        })
        .collect();
    let merged = WorkingTree::new();
    for (path, decision) in decided {
        if let Decision::Take(entry) = decision {
            if expand_subtrees.contains(&path) {
                let mut entries = BTreeMap::new();
                flatten_entry(store, &path, Some(entry), &mut entries)?;
                for (path, entry) in entries {
                    merged.upsert(&path, entry);
                }
            } else {
                merged.upsert(&path, entry);
            }
        }
    }
    Ok(MergeTreeOutcome::Merged(merged))
}

#[allow(clippy::too_many_arguments)]
fn merge_decisions(
    store: &ObjectStore,
    base_root: &Hash,
    ours_root: &Hash,
    theirs_root: &Hash,
    commits: MergeCommits,
    ctx: &MergeContext,
    builder: &mut ReportBuilder,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) -> Result<()> {
    merge_directories(
        store,
        b"/",
        &entry_map(store, base_root)?,
        &entry_map(store, ours_root)?,
        &entry_map(store, theirs_root)?,
        commits,
        ctx,
        builder,
        decided,
    )
}

#[allow(clippy::too_many_arguments)]
fn merge_directories(
    store: &ObjectStore,
    directory: &[u8],
    base: &BTreeMap<Vec<u8>, Entry>,
    ours: &BTreeMap<Vec<u8>, Entry>,
    theirs: &BTreeMap<Vec<u8>, Entry>,
    commits: MergeCommits,
    ctx: &MergeContext,
    builder: &mut ReportBuilder,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) -> Result<()> {
    let names: BTreeSet<Vec<u8>> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .cloned()
        .collect();
    for name in names {
        let path = child_path(directory, &name);
        let base_entry = live_entry(base.get(&name));
        let ours_entry = live_entry(ours.get(&name));
        let theirs_entry = live_entry(theirs.get(&name));
        if same_subtree(store, ours_entry, theirs_entry)? {
            decided.insert(path, take_path(ours_entry));
            continue;
        }
        if same_subtree(store, ours_entry, base_entry)? {
            decided.insert(path, take_path(theirs_entry));
            continue;
        }
        if same_subtree(store, theirs_entry, base_entry)? {
            decided.insert(path, take_path(ours_entry));
            continue;
        }

        let merge_children = ours_entry.is_some_and(|entry| entry.kind == EntryKind::Tree)
            && theirs_entry.is_some_and(|entry| entry.kind == EntryKind::Tree)
            && base_entry.is_none_or(|entry| entry.kind == EntryKind::Tree);
        if merge_children {
            decided.insert(
                path.clone(),
                decide_ctx(store, &path, base_entry, ours_entry, theirs_entry, commits, ctx, builder)?,
            );
            let children = |entry: Option<Entry>| -> Result<BTreeMap<Vec<u8>, Entry>> {
                match entry {
                    Some(entry) if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH => {
                        entry_map(store, &entry.hash)
                    }
                    _ => Ok(BTreeMap::new()),
                }
            };
            merge_directories(
                store,
                &path,
                &children(base_entry)?,
                &children(ours_entry)?,
                &children(theirs_entry)?,
                commits,
                ctx,
                builder,
                decided,
            )?;
            continue;
        }

        let mut base_map = BTreeMap::new();
        let mut ours_map = BTreeMap::new();
        let mut theirs_map = BTreeMap::new();
        flatten_entry(store, &path, base_entry, &mut base_map)?;
        flatten_entry(store, &path, ours_entry, &mut ours_map)?;
        flatten_entry(store, &path, theirs_entry, &mut theirs_map)?;
        let paths: BTreeSet<Vec<u8>> = base_map
            .keys()
            .chain(ours_map.keys())
            .chain(theirs_map.keys())
            .cloned()
            .collect();
        for path in paths {
            decided.insert(
                path.clone(),
                decide_ctx(
                    store,
                    &path,
                    view(&base_map, &path),
                    view(&ours_map, &path),
                    view(&theirs_map, &path),
                    commits,
                    ctx,
                    builder,
                )?,
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct MergeCommits {
    base: Hash,
    ours: Hash,
    theirs: Hash,
}

/// One path's merged resolution.
enum Decision {
    /// This entry goes into the merged tree.
    Take(Entry),
    /// The path is absent from the merged tree (deleted / never existed).
    Drop,
    Conflict(Box<MergeConflict>),
}

/// A side's effective entry: Deleted tombstones read as absent.
fn view(map: &BTreeMap<Vec<u8>, Entry>, path: &[u8]) -> Option<Entry> {
    match map.get(path) {
        Some(entry) if entry.kind != EntryKind::Deleted => Some(*entry),
        _ => None,
    }
}

type SemanticAttrs = (Vec<(Vec<u8>, Vec<u8>)>, Option<Hash>, Option<(u32, u32)>);

/// Merge equality: Deleted ≡ absent; kind/mode/uid/gid always compared;
/// object hash compared for non-Tree kinds only. Internal `agentvfs.*`
/// attributes (including directory mtimes used for guest cache coherence)
/// are excluded, while hardlink group identity remains significant.
fn metadata_equal(store: &ObjectStore, a: &Entry, b: &Entry) -> Result<bool> {
    if a.kind != b.kind || a.mode != b.mode || a.uid != b.uid || a.gid != b.gid {
        return Ok(false);
    }
    if a.attrs == b.attrs {
        return Ok(true);
    }
    let semantic = |attrs| -> Result<SemanticAttrs> {
        let Some(hash) = attrs else {
            return Ok((Vec::new(), None, None));
        };
        let block = read_attrs_block(store, &hash)?;
        let shared = if attrs_shared(&block) {
            block.inode_id
        } else {
            None
        };
        let device = block.device;
        let xattrs = block
            .xattrs
            .into_iter()
            .filter(|(name, _)| !name.starts_with(b"agentvfs."))
            .collect::<Vec<_>>();
        Ok((xattrs, shared, device))
    };
    let (a_xattrs, a_shared, a_device) = semantic(a.attrs)?;
    let (b_xattrs, b_shared, b_device) = semantic(b.attrs)?;
    Ok(a_xattrs == b_xattrs && a_shared == b_shared && a_device == b_device)
}

fn entries_equal(store: &ObjectStore, a: &Entry, b: &Entry) -> Result<bool> {
    if a.kind != b.kind || (a.kind != EntryKind::Tree && a.hash != b.hash) {
        return Ok(false);
    }
    metadata_equal(store, a, b)
}

fn sides_equal(store: &ObjectStore, a: Option<&Entry>, b: Option<&Entry>) -> Result<bool> {
    match (a, b) {
        (None, None) => Ok(true),
        (Some(a), Some(b)) => entries_equal(store, a, b),
        _ => Ok(false),
    }
}

// Text-stage budgets of record. `TextMergeOptions::default()` pins these
// exact values, so the configured budgets and the historical behavior share
// one source of truth. The constants themselves remain in force on the
// NON-text consumers: the Operations stage (`diff_text`, `apply_byte_changes`,
// `try_merge_operations`) and the plugin read budget (`read_bounded_blob`).
const MAX_TEXT_BLOB_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TEXT_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_TEXT_DIFF_DISTANCE: usize = 256;
const MAX_OPERATION_CHAIN_COMMITS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextChange<'a> {
    side: u8,
    start: usize,
    end: usize,
    replacement: Vec<&'a [u8]>,
}

fn split_text_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in data.iter().enumerate() {
        if *byte == b'\n' {
            lines.push(&data[start..=index]);
            start = index + 1;
        }
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

fn changes_from_matches<'a>(
    base: &[&'a [u8]],
    side: &[&'a [u8]],
    matches: Vec<(usize, usize)>,
    side_id: u8,
) -> Vec<TextChange<'a>> {
    let mut changes = Vec::new();
    let mut base_cursor = 0;
    let mut side_cursor = 0;
    for (base_match, side_match) in matches {
        if base_match > base_cursor || side_match > side_cursor {
            changes.push(TextChange {
                side: side_id,
                start: base_cursor,
                end: base_match,
                replacement: side[side_cursor..side_match].to_vec(),
            });
        }
        base_cursor = base_match + 1;
        side_cursor = side_match + 1;
    }
    if base_cursor < base.len() || side_cursor < side.len() {
        changes.push(TextChange {
            side: side_id,
            start: base_cursor,
            end: base.len(),
            replacement: side[side_cursor..].to_vec(),
        });
    }
    changes
}

fn backtrack_matches(
    base: &[&[u8]],
    side: &[&[u8]],
    trace: &[Vec<isize>],
    offset: usize,
) -> Option<Vec<(usize, usize)>> {
    let distance = trace.len() - 1;
    let mut x = base.len() as isize;
    let mut y = side.len() as isize;
    let mut matches = Vec::new();
    for d in (1..=distance).rev() {
        let previous = &trace[d - 1];
        let k = x - y;
        let d = d as isize;
        let previous_k = if k == -d
            || (k != d
                && previous[(offset as isize + k - 1) as usize]
                    < previous[(offset as isize + k + 1) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let previous_x = previous[(offset as isize + previous_k) as usize];
        let previous_y = previous_x - previous_k;
        let (snake_x, snake_y) = if k == previous_k + 1 {
            (previous_x, previous_y + 1)
        } else {
            (previous_x + 1, previous_y)
        };
        while x > snake_x && y > snake_y {
            matches.push(((x - 1) as usize, (y - 1) as usize));
            x -= 1;
            y -= 1;
        }
        x = previous_x;
        y = previous_y;
    }
    while x > 0 && y > 0 {
        matches.push(((x - 1) as usize, (y - 1) as usize));
        x -= 1;
        y -= 1;
    }
    if x != 0 || y != 0 {
        return None;
    }
    Some(matches)
}

fn myers_matches(
    base: &[&[u8]],
    side: &[&[u8]],
    max_distance: usize,
) -> Option<Vec<(usize, usize)>> {
    if base.is_empty() && side.is_empty() {
        return Some(Vec::new());
    }
    let max_distance = max_distance.min(base.len() + side.len());
    let offset = max_distance + 1;
    let mut v = vec![0isize; 2 * max_distance + 3];
    let mut trace = Vec::with_capacity(max_distance + 1);
    for distance in 0..=max_distance {
        let distance = distance as isize;
        let mut k = -distance;
        while k <= distance {
            let index = (offset as isize + k) as usize;
            let mut x = if k == -distance || (k != distance && v[index - 1] < v[index + 1]) {
                v[index + 1]
            } else {
                v[index - 1] + 1
            };
            let mut y = x - k;
            while x < base.len() as isize
                && y < side.len() as isize
                && base[x as usize] == side[y as usize]
            {
                x += 1;
                y += 1;
            }
            v[index] = x;
            if x == base.len() as isize && y == side.len() as isize {
                trace.push(v.clone());
                return backtrack_matches(base, side, &trace, offset);
            }
            k += 2;
        }
        trace.push(v.clone());
    }
    None
}

/// Operations-stage diff at the historical fixed distance budget. The
/// verified byte-range replay keeps its own constant; only the Text stage
/// honors [`TextMergeOptions::max_diff_distance`].
fn diff_text<'a>(base: &[&'a [u8]], side: &[&'a [u8]], side_id: u8) -> Option<Vec<TextChange<'a>>> {
    diff_text_bounded(base, side, side_id, MAX_TEXT_DIFF_DISTANCE)
}

/// The bounded Myers text diff with a caller-chosen distance budget (the
/// ordered-array JSON policy passes its configured bound, the text stage
/// its [`TextMergeOptions::max_diff_distance`]).
pub(crate) fn diff_text_bounded<'a>(
    base: &[&'a [u8]],
    side: &[&'a [u8]],
    side_id: u8,
    max_distance: usize,
) -> Option<Vec<TextChange<'a>>> {
    let mut prefix = 0;
    while prefix < base.len() && prefix < side.len() && base[prefix] == side[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < base.len() - prefix
        && suffix < side.len() - prefix
        && base[base.len() - 1 - suffix] == side[side.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let base_middle = &base[prefix..base.len() - suffix];
    let side_middle = &side[prefix..side.len() - suffix];
    let mut matches: Vec<(usize, usize)> = (0..prefix).map(|index| (index, index)).collect();
    matches.extend(
        myers_matches(base_middle, side_middle, max_distance)?
            .into_iter()
            .rev()
            .map(|(base, side)| (base + prefix, side + prefix)),
    );
    matches.extend(
        (0..suffix).map(|index| (base.len() - suffix + index, side.len() - suffix + index)),
    );
    Some(changes_from_matches(base, side, matches, side_id))
}

fn diff_bytes<'a>(base: &'a [u8], side: &'a [u8], side_id: u8) -> Option<Vec<TextChange<'a>>> {
    let base_parts: Vec<&[u8]> = base.iter().map(std::slice::from_ref).collect();
    let side_parts: Vec<&[u8]> = side.iter().map(std::slice::from_ref).collect();
    diff_text(&base_parts, &side_parts, side_id)
}

fn changes_conflict(a: &TextChange<'_>, b: &TextChange<'_>) -> bool {
    if a.side == b.side {
        return false;
    }
    if a.start == a.end && b.start == b.end {
        return a.start == b.start;
    }
    if a.start == a.end {
        return b.start <= a.start && a.start < b.end;
    }
    if b.start == b.end {
        return a.start <= b.start && b.start < a.end;
    }
    a.start < b.end && b.start < a.end
}

fn apply_text_changes(
    base: &[&[u8]],
    changes: &[TextChange<'_>],
    max_output_bytes: usize,
) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    for change in changes {
        if change.start < cursor || change.end > base.len() {
            return None;
        }
        for line in &base[cursor..change.start] {
            output.extend_from_slice(line);
        }
        for line in &change.replacement {
            output.extend_from_slice(line);
        }
        if output.len() > max_output_bytes {
            return None;
        }
        cursor = change.end;
    }
    for line in &base[cursor..] {
        output.extend_from_slice(line);
    }
    if output.len() > max_output_bytes {
        return None;
    }
    Some(output)
}

pub(crate) fn coalesce_range_changes<'a>(mut changes: Vec<TextChange<'a>>) -> Option<Vec<TextChange<'a>>> {
    changes.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then(a.end.cmp(&b.end))
            .then(a.side.cmp(&b.side))
    });
    let mut merged: Vec<TextChange<'_>> = Vec::with_capacity(changes.len());
    for change in changes {
        if let Some(previous) = merged.last() {
            if previous.side != change.side
                && previous.start == change.start
                && previous.end == change.end
                && previous.replacement == change.replacement
            {
                continue;
            }
            if changes_conflict(previous, &change) {
                return None;
            }
        }
        merged.push(change);
    }
    Some(merged)
}

fn merge_range_changes<'a>(
    base: &[&'a [u8]],
    changes: Vec<TextChange<'a>>,
    max_output_bytes: usize,
) -> Option<Vec<u8>> {
    apply_text_changes(base, &coalesce_range_changes(changes)?, max_output_bytes)
}

/// Sequence-preserving variant of `apply_text_changes`: returns the
/// surviving base/replacement ELEMENTS (not concatenated bytes), used by
/// the ordered-array JSON policy.
pub(crate) fn apply_text_change_sequence<'a>(
    base: &[&'a [u8]],
    changes: &[TextChange<'a>],
) -> Option<Vec<&'a [u8]>> {
    let mut output = Vec::new();
    let mut cursor = 0usize;
    for change in changes {
        if change.start < cursor || change.end > base.len() {
            return None;
        }
        output.extend_from_slice(&base[cursor..change.start]);
        output.extend_from_slice(&change.replacement);
        cursor = change.end;
    }
    output.extend_from_slice(&base[cursor..]);
    Some(output)
}

fn apply_byte_changes(base: &[u8], changes: &[TextChange<'_>]) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    for change in changes {
        if change.start < cursor || change.end > base.len() {
            return None;
        }
        output.extend_from_slice(&base[cursor..change.start]);
        for replacement in &change.replacement {
            output.extend_from_slice(replacement);
        }
        if output.len() > MAX_TEXT_OUTPUT_BYTES {
            return None;
        }
        cursor = change.end;
    }
    output.extend_from_slice(&base[cursor..]);
    if output.len() > MAX_TEXT_OUTPUT_BYTES {
        return None;
    }
    Some(output)
}

fn merge_byte_changes(base: &[u8], changes: Vec<TextChange<'_>>) -> Option<Vec<u8>> {
    apply_byte_changes(base, &coalesce_range_changes(changes)?)
}

fn merge_text_content(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    text: &TextMergeOptions,
) -> Option<Vec<u8>> {
    let base_lines = split_text_lines(base);
    let ours_lines = split_text_lines(ours);
    let theirs_lines = split_text_lines(theirs);
    let mut changes = diff_text_bounded(&base_lines, &ours_lines, 0, text.max_diff_distance)?;
    changes.extend(diff_text_bounded(&base_lines, &theirs_lines, 1, text.max_diff_distance)?);
    merge_range_changes(&base_lines, changes, text.max_output_bytes)
}

fn merged_blob_metadata(
    store: &ObjectStore,
    base: &Entry,
    ours: &Entry,
    theirs: &Entry,
) -> Result<Option<Entry>> {
    if metadata_equal(store, ours, theirs)? {
        return Ok(Some(*ours));
    }
    if metadata_equal(store, ours, base)? {
        return Ok(Some(*theirs));
    }
    if metadata_equal(store, theirs, base)? {
        return Ok(Some(*ours));
    }
    Ok(None)
}

fn open_merge_blob(
    store: &ObjectStore,
    hash: &Hash,
) -> Result<Option<crate::object_store::BlobHandle>> {
    match store.open_blob(hash) {
        Ok(handle) => Ok(Some(handle)),
        Err(crate::error::CasError::Missing(_)) => Ok(None),
        Err(crate::error::CasError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn read_bounded_blob(store: &ObjectStore, entry: &Entry) -> Result<Option<Vec<u8>>> {
    if entry.kind != EntryKind::Blob {
        return Ok(None);
    }
    let Some(view) = open_merge_blob(store, &entry.hash)? else {
        return Ok(None);
    };
    if view.payload_size > MAX_TEXT_BLOB_BYTES {
        return Ok(None);
    }
    Ok(Some(store.read_blob(&entry.hash)?))
}

fn operation_changes<'a>(
    commit: &'a crate::commit::Commit,
    path: &[u8],
    side: u8,
) -> Option<Vec<TextChange<'a>>> {
    let mut changes = commit
        .edit_ops
        .iter()
        .filter(|op| op.path == path)
        .map(|op| {
            Some(TextChange {
                side,
                start: usize::try_from(op.start).ok()?,
                end: usize::try_from(op.end).ok()?,
                replacement: vec![op.replacement.as_slice()],
            })
        })
        .collect::<Option<Vec<_>>>()?;
    if changes.is_empty() {
        return None;
    }
    changes.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    Some(changes)
}

fn operation_chain_changes<'a>(
    store: &ObjectStore,
    commits: MergeCommits,
    path: &[u8],
    base_bytes: &'a [u8],
    head_bytes: &'a [u8],
    head_commit: &'a crate::commit::Commit,
    side: u8,
) -> Result<Option<Vec<TextChange<'a>>>> {
    let head = if side == 0 { commits.ours } else { commits.theirs };
    let mut current = head;
    let mut chain_len = 0usize;
    while current != commits.base {
        chain_len += 1;
        if chain_len > MAX_OPERATION_CHAIN_COMMITS {
            return Ok(None);
        }
        let commit = store.read_commit(&current)?;
        if commit.parents.len() != 1 {
            return Ok(None);
        }
        let parent = commit.parents[0];
        let current_root = store.tree_root_for_ref(&current)?;
        let Some(current_entry) = lookup_path(store, &current_root, path)? else {
            return Ok(None);
        };
        let parent_root = store.tree_root_for_ref(&parent)?;
        let Some(parent_entry) = lookup_path(store, &parent_root, path)? else {
            return Ok(None);
        };
        if current_entry.kind != parent_entry.kind {
            return Ok(None);
        }
        if current_entry.hash != parent_entry.hash {
            let Some(current_bytes) = read_bounded_blob(store, &current_entry)? else {
                return Ok(None);
            };
            let Some(parent_bytes) = read_bounded_blob(store, &parent_entry)? else {
                return Ok(None);
            };
            let Some(changes) = operation_changes(&commit, path, side) else {
                return Ok(None);
            };
            if apply_byte_changes(&parent_bytes, &changes).as_ref() != Some(&current_bytes) {
                return Ok(None);
            }
        }
        current = parent;
    }
    if chain_len == 1 {
        return Ok(operation_changes(head_commit, path, side));
    }
    let Some(changes) = diff_bytes(base_bytes, head_bytes, side) else {
        return Ok(None);
    };
    if apply_byte_changes(base_bytes, &changes).as_deref() != Some(head_bytes) {
        return Ok(None);
    }
    Ok(Some(changes))
}

fn try_merge_operations(
    store: &ObjectStore,
    commits: MergeCommits,
    path: &[u8],
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
) -> Result<Option<Entry>> {
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(None);
    };
    if base.kind != EntryKind::Blob
        || ours.kind != EntryKind::Blob
        || theirs.kind != EntryKind::Blob
    {
        return Ok(None);
    }
    let Some(mut merged) = merged_blob_metadata(store, &base, &ours, &theirs)? else {
        return Ok(None);
    };
    let ours_commit = store.read_commit(&commits.ours)?;
    let theirs_commit = store.read_commit(&commits.theirs)?;
    let Some(base_view) = open_merge_blob(store, &base.hash)? else {
        return Ok(None);
    };
    let Some(ours_view) = open_merge_blob(store, &ours.hash)? else {
        return Ok(None);
    };
    let Some(theirs_view) = open_merge_blob(store, &theirs.hash)? else {
        return Ok(None);
    };
    if [&base_view, &ours_view, &theirs_view]
        .iter()
        .any(|view| view.payload_size > MAX_TEXT_BLOB_BYTES)
    {
        return Ok(None);
    }
    let base_bytes = store.read_blob(&base.hash)?;
    let ours_bytes = store.read_blob(&ours.hash)?;
    let theirs_bytes = store.read_blob(&theirs.hash)?;
    let Some(mut ours_changes) = operation_chain_changes(
        store,
        commits,
        path,
        &base_bytes,
        &ours_bytes,
        &ours_commit,
        0,
    )? else {
        return Ok(None);
    };
    let Some(theirs_changes) = operation_chain_changes(
        store,
        commits,
        path,
        &base_bytes,
        &theirs_bytes,
        &theirs_commit,
        1,
    )? else {
        return Ok(None);
    };
    ours_changes.extend(theirs_changes);
    let Some(content) = merge_byte_changes(&base_bytes, ours_changes) else {
        return Ok(None);
    };
    merged.hash = store.write_blob(&content)?;
    Ok(Some(merged))
}

fn try_merge_chunks(
    store: &ObjectStore,
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
) -> Result<Option<Entry>> {
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(None);
    };
    if base.kind != EntryKind::Blob
        || ours.kind != EntryKind::Blob
        || theirs.kind != EntryKind::Blob
        || !store.identity_v4()
    {
        return Ok(None);
    }
    let Some(mut merged) = merged_blob_metadata(store, &base, &ours, &theirs)? else {
        return Ok(None);
    };
    let Some(base_view) = open_merge_blob(store, &base.hash)? else {
        return Ok(None);
    };
    let Some(ours_view) = open_merge_blob(store, &ours.hash)? else {
        return Ok(None);
    };
    let Some(theirs_view) = open_merge_blob(store, &theirs.hash)? else {
        return Ok(None);
    };
    if base_view.payload_size != ours_view.payload_size
        || base_view.payload_size != theirs_view.payload_size
    {
        return Ok(None);
    }
    let (Some(base_chunks), Some(ours_chunks), Some(theirs_chunks)) =
        (&base_view.chunks, &ours_view.chunks, &theirs_view.chunks)
    else {
        return Ok(None);
    };
    if base_chunks.len() != ours_chunks.len() || base_chunks.len() != theirs_chunks.len() {
        return Ok(None);
    }
    let mut merged_chunks = Vec::with_capacity(base_chunks.len());
    for (index, ((base, ours), theirs)) in base_chunks
        .iter()
        .zip(ours_chunks)
        .zip(theirs_chunks)
        .enumerate()
    {
        let selected = if ours == theirs {
            ours
        } else if ours == base {
            theirs
        } else if theirs == base {
            ours
        } else {
            return Ok(None);
        };
        let expected = crate::object_store::chunk_len_at(base_view.payload_size, index as u64);
        if store.chunk_len(selected)? != expected {
            return Ok(None);
        }
        merged_chunks.push(*selected);
    }
    if merged_chunks.as_slice() == base_chunks.as_slice() {
        merged.hash = base.hash;
    } else if merged_chunks.as_slice() == ours_chunks.as_slice() {
        merged.hash = ours.hash;
    } else if merged_chunks.as_slice() == theirs_chunks.as_slice() {
        merged.hash = theirs.hash;
    } else {
        merged.hash = store.manifest_identity(base_view.payload_size, &merged_chunks, ZERO_HASH);
        store.write_manifest(base_view.payload_size, &merged_chunks, &merged.hash)?;
    }
    Ok(Some(merged))
}

fn try_merge_text(
    store: &ObjectStore,
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
    text: &TextMergeOptions,
) -> Result<Option<Entry>> {
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(None);
    };
    if base.kind != EntryKind::Blob
        || ours.kind != EntryKind::Blob
        || theirs.kind != EntryKind::Blob
    {
        return Ok(None);
    }
    let Some(mut merged) = merged_blob_metadata(store, &base, &ours, &theirs)? else {
        return Ok(None);
    };
    let Some(base_view) = open_merge_blob(store, &base.hash)? else {
        return Ok(None);
    };
    let Some(ours_view) = open_merge_blob(store, &ours.hash)? else {
        return Ok(None);
    };
    let Some(theirs_view) = open_merge_blob(store, &theirs.hash)? else {
        return Ok(None);
    };
    // Every side is bounded by the configured per-side input budget.
    if [&base_view, &ours_view, &theirs_view]
        .iter()
        .any(|view| view.payload_size > text.max_blob_bytes)
    {
        return Ok(None);
    }
    let base_bytes = store.read_blob(&base.hash)?;
    let ours_bytes = store.read_blob(&ours.hash)?;
    let theirs_bytes = store.read_blob(&theirs.hash)?;
    if [&base_bytes, &ours_bytes, &theirs_bytes]
        .iter()
        .any(|bytes| bytes.contains(&0) || std::str::from_utf8(bytes).is_err())
    {
        return Ok(None);
    }
    let Some(content) = merge_text_content(&base_bytes, &ours_bytes, &theirs_bytes, text) else {
        return Ok(None);
    };
    merged.hash = store.write_blob(&content)?;
    Ok(Some(merged))
}

/// Standard three-way decision per path, then bounded content merges,
/// policy-driven JSON merging, verified plugins, and conflict
/// classification. Every automatic merge falls back to this path's
/// original snapshots when its inputs or budget are not provably
/// compatible. Stage attempts are recorded into the report builder in
/// fixed order: Operations, Chunks, Json, SemanticPlugin(s), Text,
/// BinaryPlugin(s).
#[allow(clippy::too_many_arguments)]
fn decide_ctx(
    store: &ObjectStore,
    path: &[u8],
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
    commits: MergeCommits,
    ctx: &MergeContext,
    builder: &mut ReportBuilder,
) -> Result<Decision> {
    if sides_equal(store, ours.as_ref(), theirs.as_ref())? {
        return Ok(match ours {
            Some(entry) => Decision::Take(entry),
            None => Decision::Drop,
        });
    }
    if sides_equal(store, ours.as_ref(), base.as_ref())? {
        return Ok(match theirs {
            Some(entry) => Decision::Take(entry),
            None => Decision::Drop,
        });
    }
    if sides_equal(store, theirs.as_ref(), base.as_ref())? {
        return Ok(match ours {
            Some(entry) => Decision::Take(entry),
            None => Decision::Drop,
        });
    }
    let blob_trio = base.is_some_and(|entry| entry.kind == EntryKind::Blob)
        && ours.is_some_and(|entry| entry.kind == EntryKind::Blob)
        && theirs.is_some_and(|entry| entry.kind == EntryKind::Blob);

    // Stage 1: verified edit-operation chains.
    if !blob_trio {
        builder.record_stage(
            path,
            StageTrace {
                stage: MergeStage::Operations,
                outcome: StageOutcome::NotApplicable {
                    reason: "stage requires blob entries on all three sides".into(),
                },
                input_hashes: Vec::new(),
                output_hash: None,
                plugin_identity: None,
                json_conflicts: Vec::new(),
            },
        );
    } else {
        match try_merge_operations(store, commits, path, base, ours, theirs)? {
            Some(merged) => {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Operations,
                        outcome: StageOutcome::Applied,
                        input_hashes: Vec::new(),
                        output_hash: Some(merged.hash),
                        plugin_identity: None,
                        json_conflicts: Vec::new(),
                    },
                );
                return Ok(Decision::Take(merged));
            }
            None => {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Operations,
                        outcome: StageOutcome::Rejected {
                            reason: "operation replay failed, edits overlap, or chain \
                                     budget exceeded"
                                .into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity: None,
                        json_conflicts: Vec::new(),
                    },
                );
            }
        }
    }

    // Stage 2: v4 chunk merging.
    let chunk_applicable = blob_trio && store.identity_v4();
    if !chunk_applicable {
        builder.record_stage(
            path,
            StageTrace {
                stage: MergeStage::Chunks,
                outcome: StageOutcome::NotApplicable {
                    reason: "stage requires a v4 store and blob entries on all three sides"
                        .into(),
                },
                input_hashes: Vec::new(),
                output_hash: None,
                plugin_identity: None,
                json_conflicts: Vec::new(),
            },
        );
    } else {
        match try_merge_chunks(store, base, ours, theirs)? {
            Some(merged) => {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Chunks,
                        outcome: StageOutcome::Applied,
                        input_hashes: Vec::new(),
                        output_hash: Some(merged.hash),
                        plugin_identity: None,
                        json_conflicts: Vec::new(),
                    },
                );
                return Ok(Decision::Take(merged));
            }
            None => {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Chunks,
                        outcome: StageOutcome::Rejected {
                            reason: "chunk-level disagreement within one chunk".into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity: None,
                        json_conflicts: Vec::new(),
                    },
                );
            }
        }
    }

    let structured_metadata = match (&base, &ours, &theirs) {
        (Some(base), Some(ours), Some(theirs)) => merged_blob_metadata(store, base, ours, theirs)?,
        _ => None,
    };

    // Stage 3: JSON (strict legacy or versioned policy).
    let json_applicable = path.ends_with(b".json") && blob_trio && structured_metadata.is_some();
    if !json_applicable {
        builder.record_stage(
            path,
            StageTrace {
                stage: MergeStage::Json,
                outcome: StageOutcome::NotApplicable {
                    reason: "requires a .json blob path with mergeable metadata".into(),
                },
                input_hashes: Vec::new(),
                output_hash: None,
                plugin_identity: None,
                json_conflicts: Vec::new(),
            },
        );
    } else {
        let mut trace = JsonMergeTrace::default();
        let merged = match &ctx.options.json_policy {
            Some(policy) => {
                crate::structured_merge::try_merge_json_with_policy(
                    store,
                    path,
                    base,
                    ours,
                    theirs,
                    structured_metadata,
                    policy,
                    &mut trace,
                )?
            }
            None => {
                crate::structured_merge::try_merge_json(
                    store,
                    path,
                    base,
                    ours,
                    theirs,
                    structured_metadata,
                )?
            }
        };
        match merged {
            Some(merged) => {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Json,
                        outcome: StageOutcome::Applied,
                        input_hashes: Vec::new(),
                        output_hash: Some(merged.hash),
                        plugin_identity: None,
                        json_conflicts: trace.conflicts,
                    },
                );
                return Ok(Decision::Take(merged));
            }
            None => {
                let reason = trace
                    .conflicts
                    .first()
                    .map(|detail| format!("{}: {}", detail.pointer, detail.reason))
                    .unwrap_or_else(|| {
                        "invalid JSON, duplicate keys, or unsupported shape".to_string()
                    });
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Json,
                        outcome: StageOutcome::Conflict { reason },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity: None,
                        json_conflicts: trace.conflicts,
                    },
                );
            }
        }
    }

    // Stage 4: operator-registered semantic plugins (in options order).
    if let Some(registry) = ctx.registry {
        for name in &ctx.options.semantic_plugins {
            let Some(config) = registry.semantic(name) else {
                continue; // validated at entry; unreachable
            };
            let plugin_identity = registry.plugin_identity_hash("semantic", name);
            if !config.matches_path(path) {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::SemanticPlugin { plugin: name.clone() },
                        outcome: StageOutcome::NotApplicable {
                            reason: "path suffix does not match the plugin".into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity,
                        json_conflicts: Vec::new(),
                    },
                );
                continue;
            }
            let (Some(base_entry), Some(ours_entry), Some(theirs_entry)) =
                (base, ours, theirs)
            else {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::SemanticPlugin { plugin: name.clone() },
                        outcome: StageOutcome::NotApplicable {
                            reason: "stage requires blob entries on all three sides".into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity,
                        json_conflicts: Vec::new(),
                    },
                );
                continue;
            };
            let (Ok(Some(base_bytes)), Ok(Some(ours_bytes)), Ok(Some(theirs_bytes))) = (
                read_bounded_blob(store, &base_entry),
                read_bounded_blob(store, &ours_entry),
                read_bounded_blob(store, &theirs_entry),
            ) else {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::SemanticPlugin { plugin: name.clone() },
                        outcome: StageOutcome::NotApplicable {
                            reason: "blob missing or beyond the read budget".into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity,
                        json_conflicts: Vec::new(),
                    },
                );
                continue;
            };
            let input_hashes = vec![
                ("base".to_string(), object_hash(b"blob", &base_bytes)),
                ("ours".to_string(), object_hash(b"blob", &ours_bytes)),
                ("theirs".to_string(), object_hash(b"blob", &theirs_bytes)),
            ];
            let outcome = crate::merge_plugins::attempt_semantic_merge(
                config, path, &base_bytes, &ours_bytes, &theirs_bytes,
            );
            match outcome {
                crate::merge_plugins::PluginOutcome::Merged(verified) => {
                    let Some(mut merged) = structured_metadata else {
                        builder.record_stage(
                            path,
                            StageTrace {
                                stage: MergeStage::SemanticPlugin { plugin: name.clone() },
                                outcome: StageOutcome::Conflict {
                                    reason: "metadata three-way conflict".into(),
                                },
                                input_hashes,
                                output_hash: None,
                                plugin_identity,
                                json_conflicts: Vec::new(),
                            },
                        );
                        continue;
                    };
                    merged.hash = store.write_blob(&verified.output)?;
                    builder.record_stage(
                        path,
                        StageTrace {
                            stage: MergeStage::SemanticPlugin { plugin: name.clone() },
                            outcome: StageOutcome::Applied,
                            input_hashes,
                            output_hash: Some(merged.hash),
                            plugin_identity,
                            json_conflicts: Vec::new(),
                        },
                    );
                    return Ok(Decision::Take(merged));
                }
                crate::merge_plugins::PluginOutcome::NotApplicable(reason) => {
                    builder.record_stage(
                        path,
                        StageTrace {
                            stage: MergeStage::SemanticPlugin { plugin: name.clone() },
                            outcome: StageOutcome::NotApplicable { reason },
                            input_hashes: Vec::new(),
                            output_hash: None,
                            plugin_identity,
                            json_conflicts: Vec::new(),
                        },
                    );
                }
                crate::merge_plugins::PluginOutcome::Rejected(reason) => {
                    builder.record_stage(
                        path,
                        StageTrace {
                            stage: MergeStage::SemanticPlugin { plugin: name.clone() },
                            outcome: StageOutcome::Rejected { reason },
                            input_hashes,
                            output_hash: None,
                            plugin_identity,
                            json_conflicts: Vec::new(),
                        },
                    );
                }
            }
        }
    }

    // Stage 5: bounded text merge. Disabled options skip the stage
    // entirely — the report must say so explicitly rather than leave the
    // stage silently missing — and anything left unsupported or ambiguous
    // after the earlier stages becomes an explicit conflict.
    if !ctx.options.text.enabled {
        builder.record_stage(
            path,
            StageTrace {
                stage: MergeStage::Text,
                outcome: StageOutcome::NotApplicable {
                    reason: "text merge disabled by merge options (text.enabled = false)".into(),
                },
                input_hashes: Vec::new(),
                output_hash: None,
                plugin_identity: None,
                json_conflicts: Vec::new(),
            },
        );
    } else if !blob_trio {
        builder.record_stage(
            path,
            StageTrace {
                stage: MergeStage::Text,
                outcome: StageOutcome::NotApplicable {
                    reason: "stage requires blob entries on all three sides".into(),
                },
                input_hashes: Vec::new(),
                output_hash: None,
                plugin_identity: None,
                json_conflicts: Vec::new(),
            },
        );
    } else {
        match try_merge_text(store, base, ours, theirs, &ctx.options.text)? {
            Some(merged) => {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Text,
                        outcome: StageOutcome::Applied,
                        input_hashes: Vec::new(),
                        output_hash: Some(merged.hash),
                        plugin_identity: None,
                        json_conflicts: Vec::new(),
                    },
                );
                return Ok(Decision::Take(merged));
            }
            None => {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::Text,
                        outcome: StageOutcome::Rejected {
                            reason: "overlapping edits, non-UTF-8 or oversized input".into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity: None,
                        json_conflicts: Vec::new(),
                    },
                );
            }
        }
    }

    // Stage 6: operator-registered binary plugins (in options order).
    if let Some(registry) = ctx.registry {
        for name in &ctx.options.binary_plugins {
            let Some(config) = registry.binary(name) else {
                continue; // validated at entry; unreachable
            };
            let plugin_identity = registry.plugin_identity_hash("binary", name);
            let format = config.format.clone();
            let (Some(base_entry), Some(ours_entry), Some(theirs_entry)) =
                (base, ours, theirs)
            else {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::BinaryPlugin {
                            plugin: name.clone(),
                            format,
                        },
                        outcome: StageOutcome::NotApplicable {
                            reason: "stage requires blob entries on all three sides".into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity,
                        json_conflicts: Vec::new(),
                    },
                );
                continue;
            };
            let (Ok(Some(base_bytes)), Ok(Some(ours_bytes)), Ok(Some(theirs_bytes))) = (
                read_bounded_blob(store, &base_entry),
                read_bounded_blob(store, &ours_entry),
                read_bounded_blob(store, &theirs_entry),
            ) else {
                builder.record_stage(
                    path,
                    StageTrace {
                        stage: MergeStage::BinaryPlugin {
                            plugin: name.clone(),
                            format,
                        },
                        outcome: StageOutcome::NotApplicable {
                            reason: "blob missing or beyond the read budget".into(),
                        },
                        input_hashes: Vec::new(),
                        output_hash: None,
                        plugin_identity,
                        json_conflicts: Vec::new(),
                    },
                );
                continue;
            };
            let input_hashes = vec![
                ("base".to_string(), object_hash(b"blob", &base_bytes)),
                ("ours".to_string(), object_hash(b"blob", &ours_bytes)),
                ("theirs".to_string(), object_hash(b"blob", &theirs_bytes)),
            ];
            let outcome = crate::merge_plugins::attempt_binary_merge(
                config,
                registry.formats(),
                &base_bytes,
                &ours_bytes,
                &theirs_bytes,
            );
            match outcome {
                crate::merge_plugins::PluginOutcome::Merged(verified) => {
                    let Some(mut merged) = structured_metadata else {
                        builder.record_stage(
                            path,
                            StageTrace {
                                stage: MergeStage::BinaryPlugin {
                                    plugin: name.clone(),
                                    format,
                                },
                                outcome: StageOutcome::Conflict {
                                    reason: "metadata three-way conflict".into(),
                                },
                                input_hashes,
                                output_hash: None,
                                plugin_identity,
                                json_conflicts: Vec::new(),
                            },
                        );
                        continue;
                    };
                    merged.hash = store.write_blob(&verified.output)?;
                    builder.record_stage(
                        path,
                        StageTrace {
                            stage: MergeStage::BinaryPlugin {
                                plugin: name.clone(),
                                format,
                            },
                            outcome: StageOutcome::Applied,
                            input_hashes,
                            output_hash: Some(merged.hash),
                            plugin_identity,
                            json_conflicts: Vec::new(),
                        },
                    );
                    return Ok(Decision::Take(merged));
                }
                crate::merge_plugins::PluginOutcome::NotApplicable(reason) => {
                    builder.record_stage(
                        path,
                        StageTrace {
                            stage: MergeStage::BinaryPlugin {
                                plugin: name.clone(),
                                format,
                            },
                            outcome: StageOutcome::NotApplicable { reason },
                            input_hashes,
                            output_hash: None,
                            plugin_identity,
                            json_conflicts: Vec::new(),
                        },
                    );
                }
                crate::merge_plugins::PluginOutcome::Rejected(reason) => {
                    builder.record_stage(
                        path,
                        StageTrace {
                            stage: MergeStage::BinaryPlugin {
                                plugin: name.clone(),
                                format,
                            },
                            outcome: StageOutcome::Rejected { reason },
                            input_hashes,
                            output_hash: None,
                            plugin_identity,
                            json_conflicts: Vec::new(),
                        },
                    );
                }
            }
        }
    }

    Ok(Decision::Conflict(Box::new(MergeConflict {
        path: path.to_vec(),
        kind: classify_conflict(&base, &ours, &theirs),
        base,
        ours,
        theirs,
        resolution: None,
    })))
}

/// Classifies a conflict whose three sides are pairwise unequal. Reached
/// shapes: both sides added (base absent), both edited, or exactly one side
/// deleted. The final arm is unreachable through `decide` (any all-equal
/// triple returned earlier) and picks the least surprising kind rather than
/// panicking.
fn classify_conflict(
    base: &Option<Entry>,
    ours: &Option<Entry>,
    theirs: &Option<Entry>,
) -> MergeConflictKind {
    let kind = |e: &Option<Entry>| e.as_ref().map(|e| e.kind);
    match (kind(base), kind(ours), kind(theirs)) {
        (None, Some(ko), Some(kt)) => {
            if ko == kt {
                MergeConflictKind::AddAdd
            } else {
                MergeConflictKind::Structural
            }
        }
        (Some(_), None, Some(_)) | (Some(_), Some(_), None) => MergeConflictKind::DeleteEdit,
        (Some(_), Some(ko), Some(kt)) => {
            if ko == kt {
                MergeConflictKind::BothModified
            } else {
                MergeConflictKind::Structural
            }
        }
        _ => MergeConflictKind::BothModified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::{write_attrs_block, AttrsBlock};
    use crate::commit::Commit;
    use crate::hash::object_hash;
    use crate::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};

    fn tmp_store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new(dir.path());
        store.init_layout().expect("init_layout");
        (dir, store)
    }

    fn f(content: &[u8]) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", content),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn blob(store: &ObjectStore, content: &[u8]) -> Entry {
        let mut entry = f(content);
        entry.hash = store.write_blob(content).expect("write blob");
        entry
    }

    fn d() -> Entry {
        Entry {
            kind: EntryKind::Tree,
            hash: ZERO_HASH,
            mode: 0o40755,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn with_uid(mut e: Entry, uid: u32) -> Entry {
        e.uid = uid;
        e
    }

    fn with_gid(mut e: Entry, gid: u32) -> Entry {
        e.gid = gid;
        e
    }

    fn with_attrs(mut e: Entry, attrs: Option<Hash>) -> Entry {
        e.attrs = attrs;
        e
    }

    /// Build a v2 tree from `entries` and commit it over `parents`.
    fn commit_entries(store: &ObjectStore, entries: &[(&str, Entry)], parents: Vec<Hash>) -> Hash {
        let wt = WorkingTree::new();
        for (path, entry) in entries {
            wt.upsert(path.as_bytes(), *entry);
        }
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize v2");
        store
            .write_commit(&Commit::new(root, parents, 0))
            .expect("write commit")
    }

    fn commit_entries_with_ops(
        store: &ObjectStore,
        entries: &[(&str, Entry)],
        parents: Vec<Hash>,
        edit_ops: Vec<crate::commit::EditOp>,
    ) -> Hash {
        let wt = WorkingTree::new();
        for (path, entry) in entries {
            wt.upsert(path.as_bytes(), *entry);
        }
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize v2");
        let mut commit = Commit::new(root, parents, 0);
        commit.edit_ops = edit_ops;
        store.write_commit(&commit).expect("write commit")
    }

    fn expect_merged(outcome: MergeTreeOutcome) -> WorkingTree {
        match outcome {
            MergeTreeOutcome::Merged(wt) => wt,
            MergeTreeOutcome::Conflicts(c) => panic!("unexpected conflicts: {c:?}"),
        }
    }

    fn expect_conflicts(outcome: MergeTreeOutcome) -> Vec<MergeConflict> {
        match outcome {
            MergeTreeOutcome::Conflicts(c) => c,
            MergeTreeOutcome::Merged(_) => panic!("expected conflicts, got a clean merge"),
        }
    }

    /// `merge_text_content` at the historical default budgets.
    fn merge_text(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
        merge_text_content(base, ours, theirs, &TextMergeOptions::default())
    }

    #[test]
    fn merge_base_common_ancestor_and_ff_up_to_date_semantics() {
        let (_dir, s) = tmp_store();
        let r = commit_entries(&s, &[("/a", f(b"r"))], vec![]);
        let a = commit_entries(&s, &[("/a", f(b"a"))], vec![r]);
        let b = commit_entries(&s, &[("/a", f(b"r")), ("/b", f(b"b"))], vec![r]);
        let c = commit_entries(&s, &[("/a", f(b"a")), ("/b", f(b"b"))], vec![a.clone()]);

        // single common ancestor
        assert_eq!(merge_base(&s, &a, &b).unwrap(), Some(r));
        // self and strict-ancestor bases (fast-forward / up-to-date inputs)
        assert_eq!(merge_base(&s, &a, &a).unwrap(), Some(a));
        assert_eq!(merge_base(&s, &a, &c).unwrap(), Some(a));
        assert_eq!(merge_base(&s, &b, &c).unwrap(), Some(r));
        assert!(is_ancestor(&s, &r, &c).unwrap());
        assert!(is_ancestor(&s, &a, &c).unwrap());
        assert!(!is_ancestor(&s, &b, &c).unwrap());
        assert!(is_ancestor(&s, &c, &c).unwrap());
        assert!(!is_ancestor(&s, &c, &b).unwrap());

        // unrelated histories
        let other_root = commit_entries(&s, &[("/x", f(b"x"))], vec![]);
        assert_eq!(merge_base(&s, &a, &other_root).unwrap(), None);
        assert!(!is_ancestor(&s, &a, &other_root).unwrap());
    }

    #[test]
    fn merge_base_multi_parent_traversal_and_lexicographic_tie() {
        let (_dir, s) = tmp_store();
        let r = commit_entries(&s, &[("/a", f(b"r"))], vec![]);
        let x = commit_entries(&s, &[("/a", f(b"x"))], vec![r]);
        let y = commit_entries(&s, &[("/a", f(b"r")), ("/y", f(b"y"))], vec![r]);
        // Two merge commits over the same parents: common ancestors are
        // {r, x, y}; r is dominated by both, x and y tie.
        let m1 = commit_entries(
            &s,
            &[("/a", f(b"x")), ("/y", f(b"y"))],
            vec![x.clone(), y.clone()],
        );
        let m2 = commit_entries(
            &s,
            &[("/a", f(b"x")), ("/y", f(b"y"))],
            vec![y.clone(), x.clone()],
        );
        let expect = x.min(y);
        assert_eq!(merge_base(&s, &m1, &m2).unwrap(), Some(expect));

        // Multi-parent traversal: c descends from x only; m1 reaches it
        // through its first parent.
        let c = commit_entries(&s, &[("/a", f(b"x")), ("/c", f(b"c"))], vec![x.clone()]);
        assert_eq!(merge_base(&s, &m1, &c).unwrap(), Some(x));
    }

    /// The maximal-common-ancestor pass must stay linear in the history. The
    /// previous shape walked the full ancestry of EVERY common ancestor,
    /// which is O(history^2) commit reads per call once the shared history
    /// is deep — one fan-in step over a 3,000-commit branch read about 4.5
    /// million commits.
    #[test]
    fn merge_base_reads_each_commit_once_over_a_deep_history() {
        let (_dir, s) = tmp_store();
        let mut head = commit_entries(&s, &[("/a", f(b"root"))], vec![]);
        for i in 0..200u32 {
            head = commit_entries(&s, &[("/a", f(format!("t{i}").as_bytes()))], vec![head]);
        }
        let ours = commit_entries(&s, &[("/a", f(b"ours")), ("/o", f(b"o"))], vec![head]);
        let theirs = commit_entries(&s, &[("/a", f(b"theirs")), ("/t", f(b"t"))], vec![head]);

        crate::object_store::read_seam::take_commit_reads();
        let base = merge_base(&s, &ours, &theirs).unwrap();
        let reads = crate::object_store::read_seam::take_commit_reads();
        assert_eq!(base, Some(head));
        assert!(
            reads <= 203,
            "merge_base read {reads} commits for a 203-commit history"
        );
    }

    #[test]
    fn disjoint_changes_merge_clean_and_tree_hash_is_ignored() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(
            &s,
            &[("/d", d()), ("/d/a", f(b"base-a")), ("/d/b", f(b"base-b"))],
            vec![],
        );
        let ours = commit_entries(
            &s,
            &[("/d", d()), ("/d/a", f(b"ours-a")), ("/d/b", f(b"base-b"))],
            vec![base],
        );
        let theirs = commit_entries(
            &s,
            &[
                ("/d", d()),
                ("/d/a", f(b"base-a")),
                ("/d/b", f(b"theirs-b")),
            ],
            vec![base],
        );

        // Premise: the two sides' directory entries really do differ in tree
        // hash — the merge must not compare it.
        let ours_map = flatten_tree(&s, &s.tree_root_for_ref(&ours).unwrap()).unwrap();
        let theirs_map = flatten_tree(&s, &s.tree_root_for_ref(&theirs).unwrap()).unwrap();
        assert_ne!(
            ours_map.get(b"/d".as_slice()).unwrap().hash,
            theirs_map.get(b"/d".as_slice()).unwrap().hash
        );

        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(wt.lookup(b"/d/a").unwrap().hash, f(b"ours-a").hash);
        assert_eq!(wt.lookup(b"/d/b").unwrap().hash, f(b"theirs-b").hash);
        assert_eq!(wt.lookup(b"/d").unwrap().kind, EntryKind::Tree);

        // The merged tree serializes back into a real v2 tree and rebuilds.
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, &s, &mut written, None).expect("serialize");
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).expect("rebuild");
        assert_eq!(rebuilt.lookup(b"/d/a").unwrap().hash, f(b"ours-a").hash);
        assert_eq!(rebuilt.lookup(b"/d/b").unwrap().hash, f(b"theirs-b").hash);
    }

    #[test]
    fn unchanged_subtrees_are_not_expanded() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(
            &s,
            &[
                ("/u", d()),
                ("/u/a", f(b"a")),
                ("/u/b", f(b"b")),
                ("/d", d()),
                ("/d/x", f(b"base")),
            ],
            vec![],
        );
        let ours = commit_entries(
            &s,
            &[
                ("/u", d()),
                ("/u/a", f(b"a")),
                ("/u/b", f(b"b")),
                ("/d", d()),
                ("/d/x", f(b"ours")),
            ],
            vec![base],
        );
        let theirs = commit_entries(
            &s,
            &[
                ("/u", d()),
                ("/u/a", f(b"a")),
                ("/u/b", f(b"b")),
                ("/d", d()),
                ("/d/x", f(b"base")),
                ("/d/y", f(b"theirs")),
            ],
            vec![base],
        );
        let mut decided = BTreeMap::new();
        let mut report = MergeReport {
            version: MERGE_REPORT_VERSION,
            engine: MergeEngineKind::Legacy,
            base,
            ours,
            theirs,
            options_digest: MergeOptions::default().digest(),
            renames: Vec::new(),
            events: Vec::new(),
            paths: Vec::new(),
        };
        let mut builder = ReportBuilder::new(false, &mut report);
        merge_decisions(
            &s,
            &s.tree_root_for_ref(&base).unwrap(),
            &s.tree_root_for_ref(&ours).unwrap(),
            &s.tree_root_for_ref(&theirs).unwrap(),
            MergeCommits { base, ours, theirs },
            &MergeContext::legacy(),
            &mut builder,
            &mut decided,
        )
        .unwrap();
        assert!(matches!(
            decided.get(b"/u".as_slice()),
            Some(Decision::Take(_))
        ));
        assert!(!decided.contains_key(b"/u/a".as_slice()));
        assert!(!decided.contains_key(b"/u/b".as_slice()));
        assert!(decided.contains_key(b"/d/x".as_slice()));
        assert!(decided.contains_key(b"/d/y".as_slice()));
    }

    #[test]
    fn myers_scripts_rebuild_every_small_input() {
        let alphabet = [b"a".as_slice(), b"b".as_slice()];
        let mut sequences = vec![Vec::new()];
        for len in 1..=4 {
            for bits in 0..(1usize << len) {
                sequences.push(
                    (0..len)
                        .map(|index| alphabet[(bits >> index) & 1])
                        .collect(),
                );
            }
        }
        for base in &sequences {
            for side in &sequences {
                let changes = diff_text(base, side, 0).expect("small diff within budget");
                let rebuilt = apply_text_changes(base, &changes, MAX_TEXT_OUTPUT_BYTES)
                    .expect("apply edit script");
                assert_eq!(rebuilt, side.concat(), "base={base:?} side={side:?}");
                if base == side {
                    assert!(changes.is_empty(), "identical input produced {changes:?}");
                }
            }
        }
        let base = [b"a".as_slice(), b"a", b"a"];
        let side = [b"a".as_slice(), b"b", b"a"];
        let changes = diff_text(&base, &side, 0).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!((changes[0].start, changes[0].end), (1, 2));
        assert_eq!(changes[0].replacement, vec![b"b".as_slice()]);
    }

    #[test]
    fn text_merge_handles_disjoint_adjacent_and_deleted_lines() {
        let (_dir, s) = tmp_store();
        let base_bytes = b"a\nb\nc\nd\n";
        let ours_bytes = b"a\nours\nc\nd\n";
        let theirs_bytes = b"a\nb\ntheirs\nd\n";
        let base = commit_entries(&s, &[("/f", blob(&s, base_bytes))], vec![]);
        let ours = commit_entries(&s, &[("/f", blob(&s, ours_bytes))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", blob(&s, theirs_bytes))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let expected = s.write_blob(b"a\nours\ntheirs\nd\n").unwrap();
        assert_eq!(wt.lookup(b"/f").unwrap().hash, expected);

        let theirs_delete = commit_entries(&s, &[("/f", blob(&s, b"a\nb\nd\n"))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs_delete).unwrap());
        let expected = s.write_blob(b"a\nours\nd\n").unwrap();
        assert_eq!(wt.lookup(b"/f").unwrap().hash, expected);

        let crlf = merge_text(b"a\r\nb\r\n", b"x\r\nb\r\n", b"a\r\ny\r\n").unwrap();
        assert_eq!(crlf, b"x\r\ny\r\n");
    }

    #[test]
    fn insertions_at_distinct_positions_merge_cleanly() {
        assert_eq!(
            merge_text(b"a\nb\n", b"ours\na\nb\n", b"a\nb\ntheirs\n"),
            Some(b"ours\na\nb\ntheirs\n".to_vec())
        );
        assert_eq!(
            merge_text(b"a\n", b"ours\na\n", b"theirs\na\n"),
            None
        );
    }

    #[test]
    fn json_object_merge_handles_same_line_field_changes() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(&s, &[("/config.json", blob(&s, br#"{"a":1,"b":2}"#))], vec![]);
        let ours = commit_entries(&s, &[("/config.json", blob(&s, br#"{"a":3,"b":2}"#))], vec![base]);
        let theirs = commit_entries(&s, &[("/config.json", blob(&s, br#"{"a":1,"b":4}"#))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let bytes = s.read_blob(&wt.lookup(b"/config.json").unwrap().hash).unwrap();
        let merged = crate::structured_merge::parse_json(&bytes).unwrap();
        assert_eq!(merged["a"], 3);
        assert_eq!(merged["b"], 4);
    }

    #[test]
    fn text_merge_combines_independent_metadata_and_content() {
        let (_dir, s) = tmp_store();
        let base_entry = blob(&s, b"a\nb\n");
        let ours_entry = with_uid(base_entry, 1001);
        let theirs_entry = blob(&s, b"a\ntheirs\n");
        let base = commit_entries(&s, &[("/f", base_entry)], vec![]);
        let ours = commit_entries(&s, &[("/f", ours_entry)], vec![base]);
        let theirs = commit_entries(&s, &[("/f", theirs_entry)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let merged = wt.lookup(b"/f").unwrap();
        assert_eq!(merged.uid, 1001);
        assert_eq!(merged.hash, theirs_entry.hash);
    }

    #[test]
    fn text_merge_falls_back_for_overlap_binary_and_budget() {
        let (_dir, s) = tmp_store();
        assert_eq!(
            merge_text(b"a\nb\n", b"a\nours\n", b"a\ntheirs\n"),
            None
        );
        assert_eq!(
            merge_text(b"a\n", b"ours\na\n", b"theirs\na\n"),
            None
        );

        let base = commit_entries(&s, &[("/f", blob(&s, b"a\0b\n"))], vec![]);
        let ours = commit_entries(&s, &[("/f", blob(&s, b"ours\0b\n"))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", blob(&s, b"a\0theirs\n"))], vec![base]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let base: Vec<u8> = (0..300)
            .map(|_| b"base\n".as_slice())
            .flatten()
            .copied()
            .collect();
        let ours: Vec<u8> = (0..300)
            .map(|_| b"ours\n".as_slice())
            .flatten()
            .copied()
            .collect();
        let theirs = [base.as_slice(), b"theirs\n".as_slice()].concat();
        assert!(merge_text(&base, &ours, &theirs).is_none());
    }

    #[test]
    fn text_merge_options_default_matches_historical_constants() {
        assert_eq!(
            TextMergeOptions::default(),
            TextMergeOptions {
                enabled: true,
                max_blob_bytes: MAX_TEXT_BLOB_BYTES,
                max_output_bytes: MAX_TEXT_OUTPUT_BYTES,
                max_diff_distance: MAX_TEXT_DIFF_DISTANCE,
            }
        );
        // A pre-text configuration (no "text" key in merge-options.json)
        // deserializes to exactly the default options.
        let legacy_json = serde_json::json!({
            "rename": {
                "enabled": false,
                "similarity": false,
                "max_similarity_candidates": 4,
                "min_similarity_permille": 700,
                "max_similarity_bytes": 262144,
                "max_entries": 100000
            }
        });
        let legacy: MergeOptions = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy, MergeOptions::default());
        assert_eq!(legacy.text, TextMergeOptions::default());
        // A partial "text" object fills the remaining budgets from the
        // defaults rather than zeroing them.
        let partial: MergeOptions = serde_json::from_value(serde_json::json!({
            "rename": RenameOptions::default(),
            "text": { "enabled": false }
        }))
        .unwrap();
        assert!(!partial.text.enabled);
        assert_eq!(partial.text.max_blob_bytes, MAX_TEXT_BLOB_BYTES);
        assert_eq!(partial.text.max_output_bytes, MAX_TEXT_OUTPUT_BYTES);
        assert_eq!(partial.text.max_diff_distance, MAX_TEXT_DIFF_DISTANCE);
        // The canonical options serialization covers the text block, so
        // the digest distinguishes configurations.
        let canonical = serde_json::from_value::<MergeOptions>(
            serde_json::to_value(MergeOptions::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(canonical, MergeOptions::default());
        let mut disabled = MergeOptions::default();
        disabled.text.enabled = false;
        assert_ne!(disabled.digest(), MergeOptions::default().digest());
    }

    #[test]
    fn text_merge_options_validate_fail_closed() {
        assert!(TextMergeOptions::default().validate().is_ok());
        // Disabled budgets are inert: even all-zero validates.
        let disabled = TextMergeOptions {
            enabled: false,
            max_blob_bytes: 0,
            max_output_bytes: 0,
            max_diff_distance: 0,
        };
        assert!(disabled.validate().is_ok());

        let over_blob = TextMergeOptions {
            max_blob_bytes: TextMergeOptions::MAX_BLOB_BYTES_LIMIT + 1,
            ..TextMergeOptions::default()
        };
        assert!(over_blob.validate().is_err());
        let over_output = TextMergeOptions {
            max_output_bytes: TextMergeOptions::MAX_OUTPUT_BYTES_LIMIT + 1,
            ..TextMergeOptions::default()
        };
        assert!(over_output.validate().is_err());
        let over_distance = TextMergeOptions {
            max_diff_distance: TextMergeOptions::MAX_DIFF_DISTANCE_LIMIT + 1,
            ..TextMergeOptions::default()
        };
        assert!(over_distance.validate().is_err());
        assert!(TextMergeOptions {
            max_diff_distance: 0,
            ..TextMergeOptions::default()
        }
        .validate()
        .is_err());
        assert!(TextMergeOptions {
            max_blob_bytes: 0,
            ..TextMergeOptions::default()
        }
        .validate()
        .is_err());
        assert!(TextMergeOptions {
            max_output_bytes: 0,
            ..TextMergeOptions::default()
        }
        .validate()
        .is_err());

        // MergeOptions::validate surfaces the same failures, and the
        // disabled switch clears them.
        let mut options = MergeOptions::default();
        options.text.max_diff_distance = 0;
        assert!(options.validate(None).is_err());
        options.text.enabled = false;
        assert!(options.validate(None).is_ok());
    }

    #[test]
    fn text_merge_budgets_constrain_distance_and_output() {
        // Twenty lines; ours rewrites lines 1 and 20 (edit distance 4),
        // theirs rewrites line 10 (distance 2). A distance budget of 3
        // fails ours' diff closed; the ceiling budget merges the same
        // inputs byte-identically to the independent oracle.
        let file = |first: &str, tenth: &str, last: &str| -> Vec<u8> {
            (1..=20)
                .map(|n| {
                    let content = match n {
                        1 => first,
                        10 => tenth,
                        20 => last,
                        _ => "filler",
                    };
                    format!("{content}-{n:02}\n")
                })
                .collect::<String>()
                .into_bytes()
        };
        let base = file("base", "base", "base");
        let ours = file("ours", "base", "ours");
        let theirs = file("base", "theirs", "base");
        let expected = file("ours", "theirs", "ours");

        let tight = TextMergeOptions {
            max_diff_distance: 3,
            ..TextMergeOptions::default()
        };
        assert_eq!(merge_text_content(&base, &ours, &theirs, &tight), None);
        let loose = TextMergeOptions {
            max_diff_distance: TextMergeOptions::MAX_DIFF_DISTANCE_LIMIT,
            ..TextMergeOptions::default()
        };
        assert_eq!(
            merge_text_content(&base, &ours, &theirs, &loose),
            Some(expected.clone())
        );
        assert_eq!(merge_text(&base, &ours, &theirs), Some(expected));

        // The output budget bounds the generated artifact: ours prepends
        // one huge line (distance 1), theirs rewrites the tail (distance
        // 2). A 256 KiB output budget rejects the ~1 MiB result; the
        // default 8 MiB budget merges it exactly.
        let mut base_out = vec![b'y'; 512 * 1024];
        base_out.push(b'\n');
        base_out.extend_from_slice(b"tail-base\n");
        let mut ours_out = vec![b'z'; 512 * 1024];
        ours_out.push(b'\n');
        ours_out.extend_from_slice(&base_out);
        let mut theirs_out = base_out.clone();
        let tail = theirs_out.len() - b"tail-base\n".len();
        theirs_out.truncate(tail);
        theirs_out.extend_from_slice(b"tail-theirs\n");
        let mut expected_out = ours_out.clone();
        let tail = expected_out.len() - b"tail-base\n".len();
        expected_out.truncate(tail);
        expected_out.extend_from_slice(b"tail-theirs\n");

        let small_output = TextMergeOptions {
            max_output_bytes: 256 * 1024,
            ..TextMergeOptions::default()
        };
        assert_eq!(
            merge_text_content(&base_out, &ours_out, &theirs_out, &small_output),
            None
        );
        assert_eq!(
            merge_text_content(&base_out, &ours_out, &theirs_out, &TextMergeOptions::default()),
            Some(expected_out)
        );
    }

    #[test]
    fn verified_edit_operations_merge_without_line_diff() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let ours = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(
            s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(),
            b"aOOdeTgh"
        );

        let tampered = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aXXdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &tampered, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1, "a tampered log must not be trusted");

        let overlapping = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdXXXh"))],
            vec![base],
            vec![op(4, 7, b"XXX")],
        );
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &overlapping, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let ours_insert = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abOOcdefgh"))],
            vec![base],
            vec![op(2, 2, b"OO")],
        );
        let theirs_insert = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTfgh"))],
            vec![base],
            vec![op(5, 5, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours_insert, &theirs_insert).unwrap());
        assert_eq!(
            s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(),
            b"abOOcdeTfgh"
        );
    }

    #[test]
    fn multi_commit_operation_chains_fold_and_merge() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let ours_1 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let ours_neutral = commit_entries(
            &s,
            &[("/f", blob(&s, b"aOOdefgh")), ("/other", f(b"neutral"))],
            vec![ours_1],
        );
        let ours_2 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefZh"))],
            vec![ours_neutral],
            vec![op(6, 7, b"Z")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours_2, &theirs).unwrap());
        assert_eq!(s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(), b"aOOdeTZh");
        assert_eq!(s.read_commit(&ours_2).unwrap().parents, vec![ours_neutral]);
    }

    #[test]
    fn multi_commit_folding_normalizes_insertions_and_deletions() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdef"))], vec![]);
        let ours_1 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abXXcdef"))],
            vec![base],
            vec![op(2, 2, b"XX")],
        );
        let ours_2 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abXXef"))],
            vec![ours_1],
            vec![op(4, 6, b"")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"Tbcdef"))],
            vec![base],
            vec![op(0, 1, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours_2, &theirs).unwrap());
        assert_eq!(s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(), b"TbXXef");
    }

    #[test]
    fn operation_chain_depth_is_bounded() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let mut head = base;
        for index in 0..=MAX_OPERATION_CHAIN_COMMITS {
            let content = if index % 2 == 0 { b"Xbcdefgh" } else { b"abcdefgh" };
            let replacement = if index % 2 == 0 { b"X" } else { b"a" };
            head = commit_entries_with_ops(
                &s,
                &[("/f", blob(&s, content))],
                vec![head],
                vec![op(0, 1, replacement)],
            );
        }
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &head, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
    }

    #[test]
    fn multi_commit_operation_chains_fail_closed_on_bad_links() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let ours_1 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let missing_ops = commit_entries(&s, &[("/f", blob(&s, b"aOOdefZh"))], vec![ours_1]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &missing_ops, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let tampered = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aXXdefgh"))],
            vec![ours_1],
            vec![op(6, 7, b"Z")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &tampered, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let merge_link = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefZh"))],
            vec![ours_1, base],
            vec![op(6, 7, b"Z")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &merge_link, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
    }

    #[test]
    fn disjoint_chunk_changes_reuse_existing_manifest_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("version"), b"4\n").unwrap();
        let s = ObjectStore::new_pack(&root);
        s.init_layout().unwrap();
        assert!(s.identity_v4());
        let mut base_bytes = vec![b'a'; crate::object_store::CHUNK_SIZE];
        base_bytes.extend(vec![b'b'; crate::object_store::CHUNK_SIZE]);
        let mut ours_bytes = base_bytes.clone();
        ours_bytes[17] = b'x';
        let mut theirs_bytes = base_bytes.clone();
        theirs_bytes[crate::object_store::CHUNK_SIZE + 23] = b'y';
        let base_entry = blob(&s, &base_bytes);
        let ours_entry = blob(&s, &ours_bytes);
        let theirs_entry = blob(&s, &theirs_bytes);
        let base = commit_entries(&s, &[("/f", base_entry)], vec![]);
        let ours = commit_entries(&s, &[("/f", ours_entry)], vec![base]);
        let theirs = commit_entries(&s, &[("/f", theirs_entry)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let merged = wt.lookup(b"/f").unwrap();
        let expected = [
            &ours_bytes[..crate::object_store::CHUNK_SIZE],
            &theirs_bytes[crate::object_store::CHUNK_SIZE..],
        ]
        .concat();
        assert_eq!(s.read_blob(&merged.hash).unwrap(), expected);
        let merged_chunks = s.open_blob(&merged.hash).unwrap().chunks.unwrap();
        let ours_chunks = s.open_blob(&ours_entry.hash).unwrap().chunks.unwrap();
        let theirs_chunks = s.open_blob(&theirs_entry.hash).unwrap().chunks.unwrap();
        assert_eq!(merged_chunks[0], ours_chunks[0]);
        assert_eq!(merged_chunks[1], theirs_chunks[1]);

        let mut ours_same = base_bytes.clone();
        ours_same[11] = b'o';
        let mut theirs_same = base_bytes.clone();
        theirs_same[13] = b't';
        let ours = commit_entries(&s, &[("/f", blob(&s, &ours_same))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", blob(&s, &theirs_same))], vec![base]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
    }

    #[test]
    fn same_file_conflict_is_both_modified() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(&s, &[("/f", f(b"base")), ("/keep", f(b"k"))], vec![]);
        let ours = commit_entries(&s, &[("/f", f(b"ours")), ("/keep", f(b"k"))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", f(b"theirs")), ("/keep", f(b"k"))], vec![base]);

        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
        let c = &conflicts[0];
        assert_eq!(c.path, b"/f".to_vec());
        assert_eq!(c.kind, MergeConflictKind::BothModified);
        assert_eq!(c.base, Some(f(b"base")));
        assert_eq!(c.ours, Some(f(b"ours")));
        assert_eq!(c.theirs, Some(f(b"theirs")));
        assert_eq!(c.resolution, None);
    }

    #[test]
    fn delete_edit_conflicts_in_both_directions_and_both_delete_is_clean() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(&s, &[("/f", f(b"base")), ("/keep", f(b"k"))], vec![]);
        // ours deletes /f, theirs edits it
        let ours_del = commit_entries(&s, &[("/keep", f(b"k"))], vec![base]);
        let theirs_edit =
            commit_entries(&s, &[("/f", f(b"theirs")), ("/keep", f(b"k"))], vec![base]);
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &ours_del, &theirs_edit).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, b"/f".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::DeleteEdit);
        assert_eq!(conflicts[0].base, Some(f(b"base")));
        assert_eq!(conflicts[0].ours, None);
        assert_eq!(conflicts[0].theirs, Some(f(b"theirs")));

        // reverse: ours edits, theirs deletes
        let ours_edit = commit_entries(&s, &[("/f", f(b"ours")), ("/keep", f(b"k"))], vec![base]);
        let theirs_del = commit_entries(&s, &[("/keep", f(b"k"))], vec![base]);
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &ours_edit, &theirs_del).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, MergeConflictKind::DeleteEdit);
        assert_eq!(conflicts[0].ours, Some(f(b"ours")));
        assert_eq!(conflicts[0].theirs, None);

        // both delete → clean, path absent from the merged tree
        let wt = expect_merged(three_way_merge(&s, &base, &ours_del, &theirs_del).unwrap());
        assert!(wt.lookup(b"/f").is_none());
        assert_eq!(wt.lookup(b"/keep").unwrap().hash, f(b"k").hash);
    }

    #[test]
    fn file_dir_conflicts_are_structural() {
        let (_dir, s) = tmp_store();

        // (a) same-path kind swap: base file, ours turns it into a dir,
        // theirs edits the file.
        let base_a = commit_entries(&s, &[("/q", f(b"base-q"))], vec![]);
        let ours_a = commit_entries(&s, &[("/q", d()), ("/q/x", f(b"new"))], vec![base_a]);
        let theirs_a = commit_entries(&s, &[("/q", f(b"theirs-q"))], vec![base_a]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base_a, &ours_a, &theirs_a).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, b"/q".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::Structural);
        assert_eq!(conflicts[0].base, Some(f(b"base-q")));
        assert!(entries_equal(&s, &conflicts[0].ours.unwrap(), &d()).unwrap());
        assert_eq!(conflicts[0].theirs, Some(f(b"theirs-q")));

        // (b) ancestry: ours replaces the dir /p with a file while theirs
        // keeps the dir and edits /p/x → Structural at /p plus DeleteEdit
        // at /p/x.
        let base_b = commit_entries(&s, &[("/p", d()), ("/p/x", f(b"base-x"))], vec![]);
        let ours_b = commit_entries(&s, &[("/p", f(b"file"))], vec![base_b]);
        let theirs_b = commit_entries(&s, &[("/p", d()), ("/p/x", f(b"theirs-x"))], vec![base_b]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base_b, &ours_b, &theirs_b).unwrap());
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].path, b"/p".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::Structural);
        assert!(entries_equal(&s, &conflicts[0].base.unwrap(), &d()).unwrap());
        assert_eq!(conflicts[0].ours, Some(f(b"file")));
        assert!(entries_equal(&s, &conflicts[0].theirs.unwrap(), &d()).unwrap());
        assert_eq!(conflicts[1].path, b"/p/x".to_vec());
        assert_eq!(conflicts[1].kind, MergeConflictKind::DeleteEdit);
        assert_eq!(conflicts[1].base, Some(f(b"base-x")));
        assert_eq!(conflicts[1].ours, None);
        assert_eq!(conflicts[1].theirs, Some(f(b"theirs-x")));
    }

    #[test]
    fn metadata_only_changes_are_compared() {
        let (_dir, s) = tmp_store();
        let same = f(b"same");
        let attrs_a = write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![(b"user.p".to_vec(), b"a".to_vec())],
                device: None,
                inode_id: None,
            },
        )
        .unwrap();

        // (a) one-sided metadata change merges clean.
        let base = commit_entries(&s, &[("/m", same)], vec![]);
        let ours = commit_entries(&s, &[("/m", with_uid(same, 1001))], vec![base]);
        let theirs = commit_entries(&s, &[("/m", same)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(wt.lookup(b"/m").unwrap().uid, 1001);
        assert_eq!(wt.lookup(b"/m").unwrap().hash, same.hash);

        // (b) both sides change metadata differently (same content hash on
        // all three sides) → BothModified: metadata is not ignored.
        let ours_b = commit_entries(&s, &[("/m", with_uid(same, 1001))], vec![base]);
        let theirs_b = commit_entries(&s, &[("/m", with_attrs(same, Some(attrs_a)))], vec![base]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours_b, &theirs_b).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, b"/m".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::BothModified);
        assert_eq!(conflicts[0].base, Some(same));
        assert_eq!(conflicts[0].ours, Some(with_uid(same, 1001)));
        assert_eq!(conflicts[0].theirs, Some(with_attrs(same, Some(attrs_a))));

        // (c) identical metadata change on both sides → clean.
        let both = with_uid(with_gid(same, 1002), 1001);
        let ours_c = commit_entries(&s, &[("/m", both)], vec![base]);
        let theirs_c = commit_entries(&s, &[("/m", both)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours_c, &theirs_c).unwrap());
        assert_eq!(wt.lookup(b"/m").unwrap(), both);
    }

    #[test]
    fn device_numbers_are_compared_and_merged() {
        let (_dir, s) = tmp_store();
        let attrs = |major, minor| {
            write_attrs_block(
                &s,
                &AttrsBlock {
                    xattrs: Vec::new(),
                    device: Some((major, minor)),
                    inode_id: None,
                },
            )
            .unwrap()
        };
        let entry = |attrs| Entry {
            kind: EntryKind::Device,
            hash: ZERO_HASH,
            mode: 0o60644,
            uid: 0,
            gid: 0,
            attrs: Some(attrs),
        };

        let base = commit_entries(&s, &[("/dev", entry(attrs(1, 0)))], vec![]);
        let ours = commit_entries(&s, &[("/dev", entry(attrs(2, 0)))], vec![base]);
        let theirs = commit_entries(&s, &[("/dev", entry(attrs(1, 0)))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(wt.lookup(b"/dev").unwrap().attrs, Some(attrs(2, 0)));

        let theirs_conflict = commit_entries(&s, &[("/dev", entry(attrs(3, 0)))], vec![base]);
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &ours, &theirs_conflict).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, MergeConflictKind::BothModified);
    }

    #[test]
    fn rename_rename_without_detection_keeps_both_destinations() {
        let (_dir, s) = tmp_store();
        let moved = f(b"moved");

        // Divergent rename/rename (no rename detection: each rename is
        // delete+add, so both destinations survive).
        let base = commit_entries(&s, &[("/old", moved)], vec![]);
        let ours = commit_entries(&s, &[("/na", moved)], vec![base]);
        let theirs = commit_entries(&s, &[("/nb", moved)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert!(wt.lookup(b"/old").is_none());
        assert_eq!(wt.lookup(b"/na").unwrap(), moved);
        assert_eq!(wt.lookup(b"/nb").unwrap(), moved);

        // Convergent rename/rename to the same target and content → clean.
        let ours_c = commit_entries(&s, &[("/n", moved)], vec![base]);
        let theirs_c = commit_entries(&s, &[("/n", moved)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours_c, &theirs_c).unwrap());
        assert!(wt.lookup(b"/old").is_none());
        assert_eq!(wt.lookup(b"/n").unwrap(), moved);
    }
}

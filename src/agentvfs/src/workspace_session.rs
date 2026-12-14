//! Deployment-independent workspace sessions: the unified control plane on
//! top of the content-addressed store.
//!
//! A [`WorkspaceSession`] exposes identity, deployment, capabilities,
//! status, diffs, and the publication state machine every adapter shares:
//!
//! ```text
//! prepare(provenance) -> durable PublishIntent   (mint commit, record intent, pin GC roots)
//! publish(intent)     -> expected-old CAS result (the ref is the only authority)
//! adopt(outcome)      -> idempotent surface/view adoption
//! recover()           -> settle interrupted publications/adoptions
//! ```
//!
//! The CAS is the publication authority and this module does not pretend
//! otherwise: the intent records what happened, the ref records what is
//! true. Adoption is a convergent follow-up — it never manufactures a
//! distributed transaction. Every step is idempotent: repeated prepare of
//! unchanged state returns the durable intent without minting a second
//! commit; repeated publish reports [`PublishState::AlreadyPublished`];
//! repeated adopt reports [`AdoptOutcome::AlreadyAdopted`].
//!
//! Dirty scopes are explicit. [`SessionStatus`] carries two independent
//! flags: `overlay_dirty` (uncommitted delta in the working-tree view) and
//! `surface_dirty` (`Some` only when the adapter can actually observe its
//! editing surface without a harvest/capture; sandbox mounts report `None`
//! because guest writes are invisible until a checkpoint).
//! [`WorkspaceSessionCapabilities::dirty_scope`] declares what a status can
//! see, so an overlay-only status never claims visibility over unharvested
//! host edits.
//!
//! The API adapter here wraps a [`crate::workspace::Workspace`] (the
//! repository-facing overlay surface). Host-directory and sandbox adapters
//! live beside their physical state (`host_workspace`, `vfs`) and implement
//! the same trait.

use std::io;

use crate::commit::EditOp;
use crate::error::CasError;
use crate::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use crate::object_store::ObjectStore;
use crate::repository::{map_cas, CommitProvenance};
use crate::session_state::{PUBLISH_INTENT_FORMAT, PublishIntent};
use crate::tree_delta::DeltaOp;
use crate::workspace::Workspace;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Whether a store-level intent lookup failed because no record exists
/// (`read`/`delete` on an already-consumed intent). `Missing` is the
/// CAS-level "object absent" shape; a missing record file arrives as
/// `Io(NotFound)`.
pub(crate) fn intent_record_missing(error: &CasError) -> bool {
    matches!(error, CasError::Missing(_))
        || matches!(
            error,
            CasError::Io(e) if e.kind() == io::ErrorKind::NotFound
        )
}

// ---------------------------------------------------------------------------
// Unified DTOs
// ---------------------------------------------------------------------------

/// Which physical editing surface a session drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionDeployment {
    /// A plain directory harvested/materialized by the host adapter.
    HostDirectory,
    /// A repository-facing `WorkingTree` overlay with no other surface.
    ApiOverlay,
    /// A mounted in-guest view (AgentVfs), checkpoint/capture discipline.
    SandboxMount,
}

/// Identity of one session. `session_id` names the durable intent records;
/// it survives reattach (a fresh process reattaching the same workspace
/// keeps the session id so `recover` finds its intents).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionIdentity {
    pub session_id: String,
    pub branch: String,
    pub deployment: SessionDeployment,
}

/// Which dirty scopes a session's status can genuinely observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyScope {
    /// Only the overlay delta is observable; surface state is invisible
    /// without an explicit capture (sandbox mounts).
    OverlayOnly,
    /// The adapter observes both the overlay delta and its editing surface
    /// (host directories; API overlays whose surface IS the overlay).
    OverlayAndSurface,
}

/// What this session can do — checked by callers instead of hardcoded
/// per-deployment switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceSessionCapabilities {
    /// Harvests a host directory into the overlay (`sync_surface` writes).
    pub directory_harvest: bool,
    /// Serves a mounted view (FUSE/virtio-fs) over the working tree.
    pub mounted_view: bool,
    /// Block-mode capture/land of a paused VM's upper image.
    pub block_capture: bool,
    /// Runtime snapshot refs ride this deployment's commits.
    pub runtime_snapshot: bool,
    pub dirty_scope: DirtyScope,
}

/// Read-only session state. The two dirty flags are independent and must
/// not be conflated: `surface_dirty` reports edits the adapter has located
/// on its surface but not yet merged (`None` = not observable), while
/// `overlay_dirty` reports an uncommitted delta already in the view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStatus {
    pub identity: SessionIdentity,
    /// Current branch ref target (`None` = unborn branch).
    pub head: Option<Hash>,
    pub overlay_dirty: bool,
    /// `None`: the adapter cannot see its surface without a
    /// harvest/capture; `Some(clean)`: observed after `sync_surface`.
    pub surface_dirty: Option<bool>,
    /// The view is behind the branch head (host/API semantics; a sandbox
    /// mount publishes its view through the CAS and is never "behind").
    pub stale: bool,
    /// This session's durable intents on this branch, sorted by id.
    pub active_intents: Vec<PublishIntent>,
    pub capabilities: WorkspaceSessionCapabilities,
}

// ---------------------------------------------------------------------------
// Publication outcomes
// ---------------------------------------------------------------------------

/// What one `publish` established. The durable intent plus the branch ref
/// decide; this enum only reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishState {
    /// This call performed (or completed) the expected-old CAS.
    Published { root: Hash, commit: Hash },
    /// The publication was already durable: the intent said published, the
    /// ref already names the prepared commit, or the head already carries
    /// exactly the prepared tree. No CAS was needed.
    AlreadyPublished { root: Hash, commit: Hash },
    /// The CAS lost: the branch names different content. The intent stays
    /// durable and unpublished; recover/abort/re-prepare settle it.
    Conflicted { current: Option<Hash> },
}

/// `publish`'s payload: the (possibly refreshed) durable intent and the
/// outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishOutcome {
    pub intent: PublishIntent,
    pub state: PublishState,
}

/// Adoption result for one published intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptOutcome {
    /// The surface/view now reflects the published head (and any durable
    /// record was consumed).
    Adopted { head: Hash },
    /// Nothing to do: an earlier adopt already settled this publication.
    AlreadyAdopted { head: Hash },
    /// The surface moved past the prepared tree between prepare and adopt.
    /// Nothing was discarded or rebuilt: host edits stay on the directory
    /// (and are harvested into the overlay), sandbox/API edits stay in the
    /// overlay. The owner settles explicitly — re-prepare to publish the
    /// newer content as the next round, or refresh/discard.
    NeedsRecovery { reason: String },
}

/// What `recover` did with one of this session's durable intents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettledIntent {
    pub intent_id: Hash,
    pub action: RecoveryAction,
    /// Adoption result when publication was (or became) durable.
    pub adopt: Option<AdoptOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Publication is durable (this recover completed the CAS or found it
    /// done) and adoption ran.
    Completed { head: Hash },
    /// The surface drifted past the prepared tree BEFORE publication, so
    /// the CAS was not forced; the intent stays durable and unpublished.
    SurfaceDrifted { reason: String },
    /// Publication is durable, but the surface contains newer edits and has
    /// not adopted the published view. The intent remains for the next round.
    NeedsRecovery { head: Hash, reason: String },
    /// The branch advanced past the base with different content (or the
    /// branch vanished): the intent is dead and left for explicit abort.
    Conflicted { current: Option<Hash> },
}

/// `recover`'s report over every durable intent of this session/branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryReport {
    pub settled: Vec<SettledIntent>,
}

// ---------------------------------------------------------------------------
// Trait
// ---------------------------------------------------------------------------

/// The unified workspace control plane. Object-safe: every adapter
/// (host directory, API overlay, sandbox mount) implements this and the
/// conformance suite drives all of them identically.
pub trait WorkspaceSession: Send {
    fn identity(&self) -> SessionIdentity;

    fn capabilities(&self) -> WorkspaceSessionCapabilities;

    /// Read-only session state (see the dirty-scope contract on
    /// [`SessionStatus`]). Host adapters harvest first and say so —
    /// `status` may write, exactly like the legacy `harvest_status`.
    fn status(&self) -> io::Result<SessionStatus>;

    /// Overlay-vs-head delta. Surface-only edits are invisible until
    /// `sync_surface`/`prepare` merge them; the capabilities state this.
    fn live_diff(&self) -> io::Result<Vec<DeltaOp>>;

    fn committed_diff(&self, from: &Hash, to: &Hash) -> io::Result<Vec<DeltaOp>>;

    /// Bring surface edits into the overlay (host: harvest; sandbox: flush
    /// staged guest writes; API: nothing to sync). Default: no-op.
    fn sync_surface(&self) -> io::Result<()> {
        Ok(())
    }

    /// Serialize the current content, mint the prepared commit, and durably
    /// record the intent BEFORE any publication. Idempotent: unchanged
    /// state returns the existing record without minting a commit. A new
    /// prepare supersedes this session's earlier UNPUBLISHED intents on the
    /// same branch (their objects become collectable; published ones are
    /// never touched here — recover/adopt settle those).
    /// Exactly [`Self::prepare_with_edit_ops`] with no edit operations.
    fn prepare(&self, provenance: &CommitProvenance) -> io::Result<PublishIntent> {
        self.prepare_with_edit_ops(provenance, &[])
    }

    /// [`Self::prepare`] carrying AVC3 edit operations. The ops are part of
    /// the intent's canonical id and of the prepared commit (`commit
    /// .edit_ops`, switching its encoding to AVC3): the same tree prepared
    /// with different ops is a DIFFERENT intent and a different commit —
    /// never a reuse that would publish the wrong operation metadata.
    fn prepare_with_edit_ops(
        &self,
        provenance: &CommitProvenance,
        edit_ops: &[EditOp],
    ) -> io::Result<PublishIntent>;

    /// Publish through the expected-old CAS. Idempotent; a lost CAS leaves
    /// the intent durable and reports [`PublishState::Conflicted`].
    fn publish(&self, intent: &PublishIntent) -> io::Result<PublishOutcome>;

    /// Make the surface/view reflect the published head. Idempotent and
    /// convergent: adoption never discards surface content. A view that
    /// still serializes to the prepared tree adopts without a rebuild; a
    /// view at the interrupted-restart shape (nothing beyond {base,
    /// prepared tree} per path) is rebuilt from the published head — the
    /// rebuild provably restores exactly the prepared content; a drifted
    /// view (edits newer than the prepared tree) refuses with
    /// NeedsRecovery and keeps every edit.
    fn adopt(&self, outcome: &PublishOutcome) -> io::Result<AdoptOutcome>;

    /// Settle every durable intent of this session on this branch:
    /// complete a publishable CAS only while the surface still matches the
    /// prepared content, adopt whatever is already published, and report
    /// what needs an explicit owner decision.
    fn recover(&self) -> io::Result<RecoveryReport>;

    /// The explicit stale resolver (destructive by contract): rebuild the
    /// view from the current branch head. API: discards the uncommitted
    /// overlay delta. Host: rebuilds the tree and re-materializes the
    /// directory (unharvested surface edits are gone — this is the same
    /// contract as the legacy `refresh`). Sandbox: no-op — the mount is its
    /// own publication authority and never sits "behind" the ref.
    fn refresh_view(&self) -> io::Result<()>;

    /// Delete one durable intent. Published intents are refused (recover
    /// settles them); unpublished ones are dropped with their GC pins and
    /// their prepared objects become collectable. Idempotent: `Ok(false)`
    /// when no record exists. Any session on the store may settle a
    /// dangling foreign intent this way.
    fn abort(&self, intent_id: &Hash) -> io::Result<bool>;

    /// Whether publishing (and adopting) the prepared tree would preserve
    /// every live edit. Host: harvest then serialize-compare (the directory
    /// is the durable surface). API/sandbox: the view serializes to the
    /// prepared tree, or holds nothing beyond {base, prepared tree} per
    /// path — the interrupted-restart shape whose adoption is a lossless
    /// rebuild. A drifted view refuses.
    fn prepared_content_current(&self, intent: &PublishIntent) -> io::Result<bool>;
}

// ---------------------------------------------------------------------------
// Shared publication engine
// ---------------------------------------------------------------------------

/// Identity inputs of one prepare. `operation_id` must be deterministic
/// over the prepared state (adapters derive it from session/branch/tree)
/// so repeated prepares converge on one record.
pub struct PrepareInputs<'a> {
    pub session_id: &'a str,
    pub branch: &'a str,
    pub operation_id: String,
    pub base: Option<Hash>,
    pub tree: Hash,
    pub provenance: &'a CommitProvenance,
    /// AVC3 edit operations this publication describes. Identity inputs:
    /// the same tree with different ops is a different intent and a
    /// different prepared commit.
    pub edit_ops: &'a [EditOp],
}

/// The canonical surface fingerprint of one prepared state: the pair
/// (expected old head, serialized tree). It captures the prepared overlay
/// identity; adapters with a physical surface compare their live surface
/// against the prepared tree at adopt/recover time through
/// [`WorkspaceSession::prepared_content_current`].
pub fn surface_fingerprint(base: Option<Hash>, tree: Hash) -> Hash {
    let mut body = Vec::with_capacity(64);
    match base {
        Some(base) => body.extend_from_slice(&base.0),
        None => body.extend_from_slice(&ZERO_HASH.0),
    }
    body.extend_from_slice(&tree.0);
    object_hash(b"wsurface", &body)
}

fn session_operation_id(session_id: &str, branch: &str, tree: &Hash) -> String {
    format!("{session_id}:{branch}:{}", hash_to_hex(tree))
}

/// Mint the parent for the prepared commit: the base commit itself, the
/// canonical legacy-tree commit, or none for an unborn branch.
fn canonical_parent(store: &ObjectStore, base: Option<Hash>) -> io::Result<Vec<Hash>> {
    let Some(base) = base else {
        return Ok(Vec::new());
    };
    match store.object_tag(&base).map_err(map_cas)?.as_slice() {
        tag if tag == crate::commit::COMMIT_TAG => Ok(vec![base]),
        b"tree" => Ok(vec![crate::repository::canonical_legacy_commit(
            store, &base,
        )?]),
        tag => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "agentvfs: session base {} has unsupported ref object tag {:?}",
                hash_to_hex(&base),
                String::from_utf8_lossy(tag),
            ),
        )),
    }
}

fn commit_timestamp_ns() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    now.as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(now.subsec_nanos() as u64)
}

/// Mint the prepared commit for one prepared tree: the base commit is
/// REUSED when the tree did not change (the publication then converges to
/// `AlreadyPublished` without any CAS), otherwise a new commit object is
/// written with the provenance encoded exactly like the legacy commit
/// paths.
fn mint_prepared_commit(
    store: &ObjectStore,
    base: Option<Hash>,
    tree: Hash,
    provenance: &CommitProvenance,
    edit_ops: &[EditOp],
) -> io::Result<Hash> {
    let parents = canonical_parent(store, base)?;
    if let (Some(base), [parent]) = (base, parents.as_slice()) {
        if base == *parent && edit_ops.is_empty() {
            let base_tree = store.tree_root_for_ref(&base).map_err(map_cas)?;
            if base_tree == tree {
                return Ok(base);
            }
        }
    }
    let mut commit = crate::commit::Commit::new(tree, parents, commit_timestamp_ns());
    // AVC3: empty ops keep the AVC1/2 commit encoding byte-identical (the
    // encoder only writes an edit section when ops are present).
    commit.edit_ops = edit_ops.to_vec();
    commit.session_id = provenance.session_id;
    commit.policy_version = provenance.policy_version;
    commit.label = provenance.label.clone();
    commit.agent_id = provenance.agent_id.clone();
    commit.task_id = provenance.task_id.clone();
    let (turn_id, tool_call_id) =
        crate::commit::derive_turn_tool(provenance.session_id, &provenance.label);
    commit.turn_id = turn_id;
    commit.tool_call_id = tool_call_id;
    store.write_commit(&commit).map_err(map_cas)
}

/// The shared prepare: idempotent record lookup, prepared-commit mint,
/// durable intent write (GC pin first), then supersede this session's
/// earlier unpublished intents on the same branch. Returns the stored
/// intent.
pub fn prepare_intent(store: &ObjectStore, inputs: PrepareInputs) -> io::Result<PublishIntent> {
    let desired = PublishIntent {
        format: PUBLISH_INTENT_FORMAT,
        id: ZERO_HASH,
        operation_id: inputs.operation_id,
        session_id: inputs.session_id.to_string(),
        branch: inputs.branch.to_string(),
        base: inputs.base,
        tree: inputs.tree,
        prepared_commit: None,
        provenance: inputs.provenance.clone(),
        surface_fingerprint: surface_fingerprint(inputs.base, inputs.tree),
        published: false,
        created_at_ns: 0,
        edit_ops: inputs.edit_ops.to_vec(),
    };
    let id = crate::session_state::publish_intent_id(&desired);
    if let Ok(existing) = store.read_publish_intent(&id) {
        // Unchanged state: the durable record (with its already-minted
        // commit) wins. No new commit is minted.
        return Ok(existing);
    }
    let prepared_commit = mint_prepared_commit(
        store,
        inputs.base,
        inputs.tree,
        inputs.provenance,
        inputs.edit_ops,
    )?;
    let mut stored = desired;
    stored.prepared_commit = Some(prepared_commit);
    let stored = store.write_publish_intent(&stored).map_err(map_cas)?;
    // Supersede earlier unpublished rounds of this session on this branch.
    // Published records are left for adopt/recover: their commits may be
    // the live head.
    for other in store.list_publish_intents().map_err(map_cas)? {
        if other.id != stored.id
            && !other.published
            && other.session_id == stored.session_id
            && other.branch == stored.branch
        {
            store.delete_publish_intent(&other.id).map_err(map_cas)?;
        }
    }
    Ok(stored)
}

/// The shared publish: reload the intent when it is still durable (fall
/// back to the caller's copy once adoption consumed it — both carry the
/// same identity), then decide against the branch ref. Never invents a
/// transaction: the CAS is the only publication step, and a lost CAS
/// leaves the intent exactly as durable-and-unpublished as it was.
pub fn publish_intent_core(
    store: &ObjectStore,
    intent: &PublishIntent,
) -> io::Result<PublishOutcome> {
    let stored = match store.read_publish_intent(&intent.id) {
        Ok(stored) => stored,
        // The record was already consumed by a successful adopt: the
        // caller's durable DTO carries the same identity.
        Err(error) if intent_record_missing(&error) => intent.clone(),
        Err(error) => return Err(map_cas(error)),
    };
    let prepared = stored.prepared_commit.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "agentvfs: publish intent {} carries no prepared commit",
                hash_to_hex(&stored.id)
            ),
        )
    })?;
    let current = store.read_ref(&stored.branch).map_err(map_cas)?;

    let mark_published = |id: &Hash| -> io::Result<PublishIntent> {
        match store.mark_publish_intent_published(id) {
            Ok(stored) => Ok(stored),
            Err(error) if intent_record_missing(&error) => Ok(stored.clone()),
            Err(error) => Err(map_cas(error)),
        }
    };

    if current == Some(prepared) {
        let stored = mark_published(&stored.id)?;
        return Ok(PublishOutcome {
            intent: stored.clone(),
            state: PublishState::AlreadyPublished {
                root: stored.tree,
                commit: prepared,
            },
        });
    }
    if current != stored.base {
        // The branch moved past the base. Convergence: a head already
        // carrying exactly the prepared tree counts as published (the same
        // reuse rule the legacy commit path applies to same-tree heads).
        if let Some(head) = current {
            let head_is_commit = store.object_tag(&head).map_err(map_cas)?.as_slice()
                == crate::commit::COMMIT_TAG;
            let prepared_record = store.read_commit(&prepared).map_err(map_cas)?;
            if head_is_commit {
                let head_record = store.read_commit(&head).map_err(map_cas)?;
                if head_record.tree == stored.tree
                    && head_record.edit_ops == prepared_record.edit_ops
                    && head_record.runtime_snapshot_ref == prepared_record.runtime_snapshot_ref
                    && head_record.runtime_compat == prepared_record.runtime_compat
                {
                    let stored = mark_published(&stored.id)?;
                    return Ok(PublishOutcome {
                        intent: stored.clone(),
                        state: PublishState::AlreadyPublished {
                            root: stored.tree,
                            commit: head,
                        },
                    });
            }
        }
        }
        return Ok(PublishOutcome {
            intent: stored.clone(),
            state: PublishState::Conflicted { current },
        });
    }
    // Expected-old CAS: the single publication step.
    if !store
        .compare_and_swap_ref(&stored.branch, stored.base, &prepared)
        .map_err(map_cas)?
    {
        let current = store.read_ref(&stored.branch).map_err(map_cas)?;
        return Ok(PublishOutcome {
            intent: stored.clone(),
            state: PublishState::Conflicted { current },
        });
    }
    let stored = mark_published(&stored.id)?;
    Ok(PublishOutcome {
        intent: stored.clone(),
        state: PublishState::Published {
            root: stored.tree,
            commit: prepared,
        },
    })
}

/// (intent, published commit) for adopt; conflicted outcomes are refused.
pub fn require_published(outcome: &PublishOutcome) -> io::Result<(&PublishIntent, Hash)> {
    let commit = match &outcome.state {
        PublishState::Published { commit, .. } => *commit,
        PublishState::AlreadyPublished { commit, .. } => *commit,
        PublishState::Conflicted { .. } => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: cannot adopt a conflicted publication; recover or re-prepare first",
            ));
        }
    };
    Ok((&outcome.intent, commit))
}

/// After a successful adopt, consume stale published records of the same
/// session/branch (a drifted round that never adopted, superseded by the
/// round that just did). Their content is either the live head's ancestor
/// or dead; deleting the records only drops GC pins.
pub fn settle_superseded_published_intents(
    store: &ObjectStore,
    session_id: &str,
    branch: &str,
    keep: &Hash,
) -> io::Result<()> {
    for other in store.list_publish_intents().map_err(map_cas)? {
        if other.id != *keep
            && other.published
            && other.session_id == session_id
            && other.branch == branch
        {
            store.delete_publish_intent(&other.id).map_err(map_cas)?;
        }
    }
    Ok(())
}

/// This session's durable intents on its branch, sorted by id.
pub fn session_intents(
    store: &ObjectStore,
    session_id: &str,
    branch: &str,
) -> io::Result<Vec<PublishIntent>> {
    Ok(store
        .list_publish_intents()
        .map_err(map_cas)?
        .into_iter()
        .filter(|intent| intent.session_id == session_id && intent.branch == branch)
        .collect())
}

/// Whether rebuilding a view to `tree` would discard live content. The
/// view's flat overlay (tombstones included —
/// [`crate::tree_delta::try_overlay_map`]) must hold nothing beyond the
/// prepared tree and the base, per path:
///
/// - a live entry matches only when it equals the prepared tree's entry or
///   the base's entry (prepared edit, or unchanged);
/// - a tombstone matches only when the prepared tree lacks the path (a
///   prepared deletion, or a deletion of content the tree never had).
///
/// Anything else is post-prepare drift a rebuild would lose — the caller
/// must NOT rebuild and must NOT publish over it. A view that passes is
/// the interrupted-restart shape (view == base, or view == the prepared
/// content itself): rebuilding from the published head restores exactly
/// the prepared content and loses nothing.
pub fn view_rebuild_is_lossless(
    store: &ObjectStore,
    base: Option<Hash>,
    tree: Hash,
    view: &std::collections::BTreeMap<Vec<u8>, crate::working_tree::Entry>,
) -> io::Result<bool> {
    let tree_map = crate::tree_delta::effective(store, &tree)?;
    let base_map = match base {
        Some(base) => {
            let root = store.tree_root_for_ref(&base).map_err(map_cas)?;
            crate::tree_delta::effective(store, &root)?
        }
        None => std::collections::BTreeMap::new(),
    };
    for (path, entry) in view {
        if entry.kind == crate::working_tree::EntryKind::Deleted {
            if tree_map.contains_key(path) {
                // The prepared tree still shows the path live: rebuilding
                // would resurrect content the view deliberately deleted.
                return Ok(false);
            }
            continue;
        }
        let matches = tree_map.get(path) == Some(entry) || base_map.get(path) == Some(entry);
        if !matches {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The provided recover algorithm: settle every durable intent of this
/// session on its branch through the adapter's own primitives. Policy per
/// intent:
/// 1. already published (recorded, or the ref names the prepared commit) →
///    adopt;
/// 2. base intact and the surface still matches the prepared content →
///    complete the CAS, then adopt;
/// 3. base intact but the surface drifted → do NOT force stale content;
///    leave the intent for the owner's explicit round;
/// 4. base gone with different content → dead intent, report Conflicted.
pub fn session_recover(
    session: &dyn WorkspaceSession,
    store: &ObjectStore,
) -> io::Result<RecoveryReport> {
    let identity = session.identity();
    let intents = session_intents(store, &identity.session_id, &identity.branch)?;
    let mut settled = Vec::with_capacity(intents.len());
    for intent in intents {
        settled.push(settle_intent(session, store, &intent)?);
    }
    Ok(RecoveryReport { settled })
}

fn settle_intent(
    session: &dyn WorkspaceSession,
    store: &ObjectStore,
    intent: &PublishIntent,
) -> io::Result<SettledIntent> {
    let current = store.read_ref(&intent.branch).map_err(map_cas)?;
    let published = intent.published || current == intent.prepared_commit;
    let (action, adopt) = if published {
        let outcome = session.publish(intent)?;
        match &outcome.state {
            PublishState::Conflicted { current } => {
                (RecoveryAction::Conflicted { current: *current }, None)
            }
            PublishState::Published { .. } | PublishState::AlreadyPublished { .. } => {
                let adopt = session.adopt(&outcome)?;
                let action = match &adopt {
                    AdoptOutcome::Adopted { head } | AdoptOutcome::AlreadyAdopted { head } => {
                        RecoveryAction::Completed { head: *head }
                    }
                    AdoptOutcome::NeedsRecovery { reason } => RecoveryAction::NeedsRecovery {
                        head: intent.prepared_commit.unwrap_or(intent.tree),
                        reason: reason.clone(),
                    },
                };
                (action, Some(adopt))
            }
        }
    } else if current == intent.base {
        if session.prepared_content_current(intent)? {
            let outcome = session.publish(intent)?;
            match &outcome.state {
                PublishState::Published { commit, .. }
                | PublishState::AlreadyPublished { commit, .. } => {
                    let adopt = session.adopt(&outcome)?;
                    let action = match &adopt {
                        AdoptOutcome::Adopted { head } | AdoptOutcome::AlreadyAdopted { head } => {
                            RecoveryAction::Completed { head: *head }
                        }
                        AdoptOutcome::NeedsRecovery { reason } => RecoveryAction::NeedsRecovery {
                            head: *commit,
                            reason: reason.clone(),
                        },
                    };
                    (action, Some(adopt))
                }
                PublishState::Conflicted { current } => {
                    (RecoveryAction::Conflicted { current: *current }, None)
                }
            }
        } else {
            (
                RecoveryAction::SurfaceDrifted {
                    reason: format!(
                        "agentvfs: session '{}' intent {} has drifted past its prepared tree; \
                         re-prepare to publish the newer content or abort the intent",
                        intent.session_id,
                        hash_to_hex(&intent.id)
                    ),
                },
                None,
            )
        }
    } else {
        (RecoveryAction::Conflicted { current }, None)
    };
    Ok(SettledIntent {
        intent_id: intent.id,
        action,
        adopt,
    })
}

// ---------------------------------------------------------------------------
// API adapter: a repository-facing WorkingTree overlay
// ---------------------------------------------------------------------------

/// [`WorkspaceSession`] over a plain [`Workspace`]. The overlay IS the
/// editing surface: nothing to harvest, adoption is a view rebuild.
pub struct ApiSession {
    ws: Workspace,
    session_id: String,
}

impl ApiSession {
    pub fn new(ws: Workspace, session_id: impl Into<String>) -> Self {
        Self {
            ws,
            session_id: session_id.into(),
        }
    }

    /// The underlying workspace (tree/store/commit verbs).
    pub fn workspace(&self) -> &Workspace {
        &self.ws
    }

    fn stale_view_error(&self, expected_root: Option<Hash>) -> io::Result<()> {
        if self.ws.tree().base_root() != expected_root {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "agentvfs: workspace session '{}' view is behind branch '{}'; \
                     refresh or rebuild it before prepare",
                    self.session_id,
                    self.ws.branch()
                ),
            ));
        }
        Ok(())
    }

    fn serialized_view(&self, store: &ObjectStore) -> io::Result<Hash> {
        crate::tree_serialize::serialize_working_tree_v2(
            self.ws.tree(),
            store,
            &mut Vec::new(),
            None,
        )
        .map_err(map_cas)
    }

    fn rebase_after_own_publication(&self, store: &ObjectStore, head: Hash) -> io::Result<bool> {
        if store.object_tag(&head).map_err(map_cas)?.as_slice() != crate::commit::COMMIT_TAG {
            return Ok(false);
        }
        let published = store.read_commit(&head).map_err(map_cas)?;
        let Some(intent) = session_intents(store, &self.session_id, self.ws.branch())?
            .into_iter()
            .find(|intent| {
                intent.prepared_commit == Some(head) && intent.tree == published.tree
            })
        else {
            return Ok(false);
        };
        let intent_base = match intent.base {
            Some(base) => Some(store.tree_root_for_ref(&base).map_err(map_cas)?),
            None => None,
        };
        if self.ws.tree().base_root() != intent_base {
            return Ok(false);
        }
        crate::tree_serialize::rebase_working_tree_locked(&intent.tree, store, self.ws.tree())
            .map_err(map_cas)?;
        Ok(true)
    }

    /// Lossless-or-identical analysis of the live view against the intent.
    fn adoption_is_lossless(&self, store: &ObjectStore, intent: &PublishIntent) -> io::Result<bool> {
        let view_root = self.serialized_view(store)?;
        if view_root == intent.tree {
            return Ok(true);
        }
        let view = crate::tree_delta::try_overlay_map(self.ws.tree())?;
        view_rebuild_is_lossless(store, intent.base, intent.tree, &view)
    }
}

impl WorkspaceSession for ApiSession {
    fn identity(&self) -> SessionIdentity {
        SessionIdentity {
            session_id: self.session_id.clone(),
            branch: self.ws.branch().to_string(),
            deployment: SessionDeployment::ApiOverlay,
        }
    }

    fn capabilities(&self) -> WorkspaceSessionCapabilities {
        WorkspaceSessionCapabilities {
            directory_harvest: false,
            mounted_view: false,
            block_capture: false,
            runtime_snapshot: false,
            dirty_scope: DirtyScope::OverlayAndSurface,
        }
    }

    fn status(&self) -> io::Result<SessionStatus> {
        let store = self.ws.store();
        let status = self.ws.status()?;
        let head = status.status.head;
        let head_root = match head {
            Some(head) => Some(store.tree_root_for_ref(&head).map_err(map_cas)?),
            None => None,
        };
        Ok(SessionStatus {
            identity: self.identity(),
            head,
            overlay_dirty: !status.status.dirty.is_empty(),
            // The overlay is the whole surface: when it is clean, no
            // surface edits exist anywhere.
            surface_dirty: Some(false),
            stale: self.ws.tree().base_root() != head_root,
            active_intents: session_intents(store, &self.session_id, self.ws.branch())?,
            capabilities: self.capabilities(),
        })
    }

    fn live_diff(&self) -> io::Result<Vec<DeltaOp>> {
        self.ws.live_diff()
    }

    fn committed_diff(&self, from: &Hash, to: &Hash) -> io::Result<Vec<DeltaOp>> {
        self.ws.committed_diff(from, to)
    }

    fn prepare_with_edit_ops(
        &self,
        provenance: &CommitProvenance,
        edit_ops: &[EditOp],
    ) -> io::Result<PublishIntent> {
        let store = self.ws.store();
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        let expected = self.ws.head()?;
        let expected_root = match expected {
            Some(head) => Some(store.tree_root_for_ref(&head).map_err(map_cas)?),
            None => None,
        };
        if self.ws.tree().base_root() != expected_root {
            if let Some(head) = expected {
                self.rebase_after_own_publication(store, head)?;
            }
        }
        self.stale_view_error(expected_root)?;
        let tree = self.serialized_view(store)?;
        prepare_intent(
            store,
            PrepareInputs {
                session_id: &self.session_id,
                branch: self.ws.branch(),
                operation_id: session_operation_id(&self.session_id, self.ws.branch(), &tree),
                base: expected,
                tree,
                provenance,
                edit_ops,
            },
        )
    }

    fn publish(&self, intent: &PublishIntent) -> io::Result<PublishOutcome> {
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        publish_intent_core(self.ws.store(), intent)
    }

    fn adopt(&self, outcome: &PublishOutcome) -> io::Result<AdoptOutcome> {
        let (intent, commit) = require_published(outcome)?;
        let store = self.ws.store();
        let had_record = store.read_publish_intent(&intent.id).is_ok();
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        let head = self.ws.head()?;
        let head_root = match head {
            Some(head) => Some(store.tree_root_for_ref(&head).map_err(map_cas)?),
            None => None,
        };
        // Drift check: identical view, or the lossless interrupted-restart
        // shape. A drifted overlay is never rebuilt (that would discard the
        // newer edits — they exist ONLY here, no physical surface holds
        // them).
        if !self.adoption_is_lossless(store, intent)? {
            return Ok(AdoptOutcome::NeedsRecovery {
                reason: format!(
                    "agentvfs: workspace view moved past the prepared tree of intent {}; \
                     the newer edits are preserved in the overlay — prepare again to \
                     publish them, or discard them explicitly",
                    hash_to_hex(&intent.id)
                ),
            });
        }
        if head_root == Some(intent.tree) {
            crate::tree_serialize::rebuild_working_tree(&intent.tree, store, self.ws.tree())
                .map_err(map_cas)?;
            if had_record {
                store.delete_publish_intent(&intent.id).map_err(map_cas)?;
                settle_superseded_published_intents(
                    store,
                    &intent.session_id,
                    &intent.branch,
                    &intent.id,
                )?;
                return Ok(AdoptOutcome::Adopted { head: commit });
            }
            return Ok(AdoptOutcome::AlreadyAdopted { head: commit });
        }
        // The head moved beyond our tree after the publish: this adoption
        // was already superseded; the view is left as it stands.
        Ok(AdoptOutcome::AlreadyAdopted { head: commit })
    }

    fn recover(&self) -> io::Result<RecoveryReport> {
        session_recover(self, self.ws.store())
    }

    fn refresh_view(&self) -> io::Result<()> {
        self.ws
            .repository()
            .workspace_refresh(&self.ws)
            .map(|_| ())
    }

    fn abort(&self, intent_id: &Hash) -> io::Result<bool> {
        let store = self.ws.store();
        let intent = match store.read_publish_intent(intent_id) {
            Ok(intent) => intent,
            Err(error) if intent_record_missing(&error) => return Ok(false),
            Err(error) => return Err(map_cas(error)),
        };
        if intent.published {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "agentvfs: intent {} is already published; recover() settles it",
                    hash_to_hex(intent_id)
                ),
            ));
        }
        store.delete_publish_intent(intent_id).map_err(map_cas)
    }

    fn prepared_content_current(&self, intent: &PublishIntent) -> io::Result<bool> {
        let store = self.ws.store();
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        self.adoption_is_lossless(store, intent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface_pair(base: Option<Hash>, tree: [u8; 32]) -> Hash {
        surface_fingerprint(base, Hash(tree))
    }

    fn bare_intent() -> PublishIntent {
        PublishIntent {
            format: PUBLISH_INTENT_FORMAT,
            id: ZERO_HASH,
            operation_id: "op".into(),
            session_id: "s".into(),
            branch: "b".into(),
            base: None,
            tree: ZERO_HASH,
            prepared_commit: None,
            provenance: CommitProvenance::default(),
            surface_fingerprint: ZERO_HASH,
            published: false,
            created_at_ns: 0,
            edit_ops: Vec::new(),
        }
    }

    #[test]
    fn prepare_publish_adopt_share_the_commit_gate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new_pack(&dir.path().join("store"));
        store.init_layout().expect("init");
        let repo = std::sync::Arc::new(crate::repository::Repository::new(store));
        let ws = repo
            .workspace_create("main", None, crate::workspace::Deployment::Host)
            .expect("workspace");
        let session = ApiSession::new(ws, "shared-gate");
        let gate = repo.lock_shared();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = session
                .prepare(&CommitProvenance::default())
                .and_then(|intent| {
                    let outcome = session.publish(&intent)?;
                    session.adopt(&outcome)
                });
            done_tx.send(result).expect("send result");
        });
        let result = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(gate);
        let outcome = result.expect("session verbs blocked behind the shared commit gate");
        worker.join().expect("join");
        assert!(outcome.is_ok(), "prepare/publish/adopt failed: {outcome:?}");
    }

    #[test]
    fn surface_fingerprint_is_pure_and_discriminating() {
        let a = surface_pair(None, [1u8; 32]);
        assert_eq!(a, surface_pair(None, [1u8; 32]));
        assert_ne!(a, surface_pair(Some(Hash([1u8; 32])), [1u8; 32]));
        assert_ne!(a, surface_pair(None, [2u8; 32]));
    }

    #[test]
    fn require_published_refuses_conflicted_outcomes() {
        let intent = bare_intent();
        let conflicted = PublishOutcome {
            intent: intent.clone(),
            state: PublishState::Conflicted { current: None },
        };
        assert!(require_published(&conflicted).is_err());
        let published = PublishOutcome {
            intent,
            state: PublishState::Published {
                root: ZERO_HASH,
                commit: ZERO_HASH,
            },
        };
        assert!(require_published(&published).is_ok());
    }
}

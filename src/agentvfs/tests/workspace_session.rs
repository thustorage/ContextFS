//! WorkspaceSession conformance (Pando design §2): the same
//! prepare → publish(expected-old CAS) → adopt → recover matrix run against
//! the three adapters — API overlay, host directory, sandbox mount — plus
//! mixed cross-session scenarios on one store.
//!
//! Cases per adapter: success, repeated prepare (no new commit minted),
//! repeated publish/adopt, CAS competition, crash before the CAS, crash
//! before adopt, surface drift → NeedsRecovery, dangling-intent GC policy,
//! explicit dirty scopes, and stale views. The sandbox adapter runs without
//! a VMM: a real `AgentVfs` mount driven through the `FileSystem` trait
//! (the `tests/control.rs` fixture pattern).
//!
//! GC contract exercised here: a dangling intent pins its
//! {tree, prepared commit, base} closure through a store pin, `gc` still
//! succeeds, and after the intent is aborted the next sweep reclaims the
//! closure while the ref-rooted history survives.

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use agentvfs::commit::EditOp;
use agentvfs::host_workspace::{HostSession, HostWorkspace};
use agentvfs::repository::{CommitProvenance, Repository};
use agentvfs::session_state::PublishIntent;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc, SandboxSession};
use agentvfs::workspace_session::{
    AdoptOutcome, ApiSession, DirtyScope, PublishState, RecoveryAction, SessionDeployment,
    WorkspaceSession,
};
use agentvfs::workspace::Deployment;
use agentvfs::working_tree::{Entry, EntryKind};
use agentvfs::{serialize_working_tree_v2, Hash, ObjectStore, WorkingTree};
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::api::filesystem::{Context, FileSystem, ZeroCopyReader, ZeroCopyWriter};
use nydus_api::ConfigV2;

fn prov() -> CommitProvenance {
    CommitProvenance::turn_tool("conformance-agent", "task-1", 1, "call-1")
}

// ---------------------------------------------------------------------------
// Shared harness
// ---------------------------------------------------------------------------

struct Common {
    store: Arc<ObjectStore>,
    repo: Arc<Repository>,
    branch: String,
}

fn common_at(root: &Path, branch: &str) -> Common {
    let store = ObjectStore::new_pack(&root.join("store"));
    store.init_layout().unwrap();
    let store = Arc::new(store);
    let repo = Arc::new(Repository::from_arc(store.clone()));
    Common {
        store,
        repo,
        branch: branch.to_string(),
    }
}

impl Common {
    fn branch(&self) -> &str {
        &self.branch
    }

    /// A competing writer: serialize an independent tree naming only
    /// `path` and move the branch ref through the plain commit CAS. This
    /// is exactly the racing shape the session CAS must lose to.
    fn advance_ref_externally(&self, path: &str, data: &[u8]) -> Hash {
        let store = self.store.clone();
        let hash = store.write_blob(data).unwrap();
        let tree = WorkingTree::new();
        // The current process's ids: materializing this tree into a host
        // directory must be able to preserve ownership unprivileged.
        let (uid, gid) = (unsafe { libc::getuid() }, unsafe { libc::getgid() });
        tree.upsert(
            path.as_bytes(),
            Entry {
                kind: EntryKind::Blob,
                hash,
                mode: 0o100644,
                uid,
                gid,
                attrs: None,
            },
        );
        let root =
            serialize_working_tree_v2(&tree, &store, &mut Vec::new(), None).unwrap();
        self.repo.commit_tree(self.branch(), root).unwrap().commit
    }

    fn flush_pending(&self) {
        let pending: Vec<_> = self.store.drain_pending().into_iter().collect();
        self.store.fsync_pending(&pending).unwrap();
    }

    fn intents(&self) -> Vec<PublishIntent> {
        self.store.list_publish_intents().unwrap()
    }
}

/// One adapter's harness. `S` is the concrete session type so
/// `edit_surface`/`surface_holds` can drive the adapter's own physical
/// surface without downcasts.
trait Fixture: Send {
    type S: WorkspaceSession + 'static;

    fn common(&self) -> &Common;
    fn deployment(&self) -> SessionDeployment;
    /// A fresh session (the reattach semantics of a restarted owner) with
    /// the given durable session id.
    fn new_session(&self, id: &str) -> Self::S;
    /// Write through the editing surface itself: API → overlay blob, host →
    /// directory file, sandbox → mounted view write.
    fn edit_surface(&self, session: &Self::S, path: &str, data: &[u8]) -> io::Result<()>;
    /// Read through the editing surface; `Ok(None)` = absent.
    fn surface_holds(&self, session: &Self::S, path: &str) -> io::Result<Option<Vec<u8>>>;
}

fn read_ref(common: &Common) -> Option<Hash> {
    common.store.read_ref(common.branch()).unwrap()
}

fn expect_published(state: &PublishState) -> Hash {
    match state {
        PublishState::Published { commit, .. } => *commit,
        other => panic!("expected Published, got {other:?}"),
    }
}

fn expect_already_published(state: &PublishState) -> Hash {
    match state {
        PublishState::AlreadyPublished { commit, .. } => *commit,
        other => panic!("expected AlreadyPublished, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Conformance cases (generic over the fixture)
// ---------------------------------------------------------------------------

/// Success: prepare records a durable intent without moving the ref,
/// publish performs the CAS, adopt settles the view, the record is
/// consumed, and the content is visible through the surface.
fn case_success<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let branch = common.branch().to_string();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/file.txt", b"v1").unwrap();

    let intent = s.prepare(&prov()).unwrap();
    assert!(!intent.published);
    assert!(intent.prepared_commit.is_some());
    assert_eq!(intent.base, read_ref(common));
    assert_eq!(
        read_ref(common),
        intent.base,
        "prepare must not move the ref"
    );
    assert_eq!(common.intents().len(), 1, "the intent must be durable");
    let stored = common.store.read_publish_intent(&intent.id).unwrap();
    assert_eq!(stored, intent);
    assert_eq!(stored.provenance.agent_id, "conformance-agent");
    assert!(!stored.surface_fingerprint.is_zero());

    let outcome = s.publish(&intent).unwrap();
    let commit = expect_published(&outcome.state);
    assert_eq!(commit, intent.prepared_commit.unwrap());
    assert!(outcome.intent.published);
    assert_eq!(read_ref(common), Some(commit));

    let adopted = s.adopt(&outcome).unwrap();
    assert_eq!(
        adopted,
        AdoptOutcome::Adopted {
            head: commit,
        }
    );
    assert!(common.intents().is_empty(), "adopt consumes the record");
    assert_eq!(
        fxt.surface_holds(&s, "/file.txt").unwrap().as_deref(),
        Some(&b"v1"[..])
    );
    // Unified read surface: committed history names the publication.
    assert_eq!(s.committed_diff(&commit, &commit).unwrap().len(), 0);
    assert_eq!(s.identity().branch, branch);
}

/// Repeated prepare of unchanged state returns the SAME durable intent
/// (same id, same prepared commit — no new commit minted, ref untouched);
/// changed state mints a NEW intent and supersedes the stale unpublished
/// one.
fn case_repeated_prepare<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/f", b"x").unwrap();

    let i1 = s.prepare(&prov()).unwrap();
    let i2 = s.prepare(&prov()).unwrap();
    assert_eq!(i1.id, i2.id, "unchanged state must converge on one intent");
    assert_eq!(i1.prepared_commit, i2.prepared_commit);
    assert_eq!(common.intents().len(), 1);
    assert_eq!(read_ref(common), i1.base, "no CAS during prepares");

    // A newer round supersedes the earlier UNPUBLISHED intent.
    fxt.edit_surface(&s, "/f", b"y").unwrap();
    let i3 = s.prepare(&prov()).unwrap();
    assert_ne!(i3.id, i1.id);
    assert_ne!(i3.tree, i1.tree);
    let intents = common.intents();
    assert_eq!(
        intents.len(),
        1,
        "the superseded unpublished intent must be deleted"
    );
    assert_eq!(intents[0].id, i3.id);

    // The newest round publishes; the abandoned prepared commit never does.
    let outcome = s.publish(&i3).unwrap();
    let commit = expect_published(&outcome.state);
    assert_ne!(Some(commit), i1.prepared_commit);
    s.adopt(&outcome).unwrap();
    assert_eq!(
        fxt.surface_holds(&s, "/f").unwrap().as_deref(),
        Some(&b"y"[..])
    );
}

/// Publish and adopt are idempotent: repeated publish reports
/// AlreadyPublished with the same commit, repeated adopt reports
/// AlreadyAdopted, and a publish replayed AFTER the record was consumed
/// still converges from the durable intent DTO.
fn case_repeated_publish_and_adopt<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/f", b"once").unwrap();
    let intent = s.prepare(&prov()).unwrap();

    let first = s.publish(&intent).unwrap();
    let commit = expect_published(&first.state);
    let second = s.publish(&intent).unwrap();
    assert_eq!(expect_already_published(&second.state), commit);
    assert_eq!(read_ref(common), Some(commit));

    assert_eq!(
        s.adopt(&first).unwrap(),
        AdoptOutcome::Adopted { head: commit }
    );
    assert_eq!(
        s.adopt(&first).unwrap(),
        AdoptOutcome::AlreadyAdopted { head: commit }
    );
    // Record consumed; the DTO alone still proves idempotence against the
    // ref.
    assert!(common.intents().is_empty());
    let third = s.publish(&intent).unwrap();
    assert_eq!(expect_already_published(&third.state), commit);
    assert_eq!(read_ref(common), Some(commit));
}

/// A later branch advance invalidates an already-recorded publication. The
/// durable flag is only a hint: replay and recovery must re-check the live
/// ref rather than adopting stale content or claiming idempotent success.
fn case_branch_advanced_after_publish<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/original", b"prepared").unwrap();
    let intent = s.prepare(&prov()).unwrap();
    let first = s.publish(&intent).unwrap();
    expect_published(&first.state);

    let competitor = common.advance_ref_externally("/competitor", b"later");
    let replay = s.publish(&intent).unwrap();
    assert_eq!(
        replay.state,
        PublishState::Conflicted {
            current: Some(competitor),
        }
    );
    let report = s.recover().unwrap();
    assert_eq!(report.settled.len(), 1);
    assert_eq!(
        report.settled[0].action,
        RecoveryAction::Conflicted {
            current: Some(competitor),
        }
    );
    assert!(report.settled[0].adopt.is_none());
    assert_eq!(read_ref(common), Some(competitor));

    let stale = s.adopt(&first).unwrap();
    assert!(!matches!(stale, AdoptOutcome::Adopted { .. }));
    assert_eq!(read_ref(common), Some(competitor));
    assert!(common.store.read_publish_intent(&intent.id).is_ok());
}

/// CAS competition: a competing writer moves the ref between prepare and
/// publish; the publish loses with Conflicted, the intent stays durable
/// and unpublished, adopt refuses, and the explicit abort + refresh +
/// re-prepare round wins the next CAS.
fn case_cas_race<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/edit.txt", b"mine").unwrap();
    let intent = s.prepare(&prov()).unwrap();

    let competitor = common.advance_ref_externally("/competitor.txt", b"theirs");
    assert_ne!(Some(competitor), intent.prepared_commit);

    let outcome = s.publish(&intent).unwrap();
    match &outcome.state {
        PublishState::Conflicted { current } => {
            assert_eq!(*current, Some(competitor));
        }
        other => panic!("expected Conflicted, got {other:?}"),
    }
    // The CAS is the authority: the ref names the competitor, the intent
    // stays durable and unpublished.
    assert_eq!(read_ref(common), Some(competitor));
    let stored = common.store.read_publish_intent(&intent.id).unwrap();
    assert!(!stored.published);
    assert!(s.adopt(&outcome).is_err(), "adopting a conflicted outcome is refused");

    // Explicit owner decision: abort, resolve the stale view, re-prepare.
    assert!(s.abort(&intent.id).unwrap());
    assert!(common.intents().is_empty());
    s.refresh_view().unwrap();
    fxt.edit_surface(&s, "/round2.txt", b"r2").unwrap();
    let i2 = s.prepare(&prov()).unwrap();
    assert_eq!(i2.base, Some(competitor));
    let o2 = s.publish(&i2).unwrap();
    expect_published(&o2.state);
    s.adopt(&o2).unwrap();
    assert_eq!(
        fxt.surface_holds(&s, "/round2.txt").unwrap().as_deref(),
        Some(&b"r2"[..])
    );
}

/// Same-tree convergence never discards operation metadata: a different
/// later commit with different edit_ops is not AlreadyPublished.
fn case_same_tree_different_ops_conflicts<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/f", b"content").unwrap();
    let initial = s.prepare(&prov()).unwrap();
    let initial_outcome = s.publish(&initial).unwrap();
    expect_published(&initial_outcome.state);
    s.adopt(&initial_outcome).unwrap();

    let ops = vec![EditOp {
        path: b"/f".to_vec(),
        start: 0,
        end: 7,
        replacement: b"CONTENT".to_vec(),
    }];
    let intent = s.prepare_with_edit_ops(&prov(), &ops).unwrap();
    let competitor = common.advance_ref_externally("/f", b"content");
    s.refresh_view().unwrap();
    let outcome = s.publish(&intent).unwrap();
    assert_eq!(
        outcome.state,
        PublishState::Conflicted {
            current: Some(competitor),
        }
    );
}

/// Crash before the CAS: the durable intent is found by the reattached
/// session, whose recover completes the publication (the prepared content
/// is durable and the surface did not drift past it) and adopts it.
fn case_crash_before_publish<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/crash.txt", b"crash").unwrap();
    let intent = s.prepare(&prov()).unwrap();
    let commit = intent.prepared_commit.unwrap();
    drop(s);

    // "Restart": a fresh session with the same durable identity.
    let s2 = fxt.new_session("sess");
    let report = s2.recover().unwrap();
    assert_eq!(report.settled.len(), 1);
    assert_eq!(
        report.settled[0].action,
        RecoveryAction::Completed { head: commit }
    );
    assert_eq!(read_ref(common), Some(commit));
    assert!(common.intents().is_empty());
    // The prepared content is live after the recovery.
    assert_eq!(
        fxt.surface_holds(&s2, "/crash.txt").unwrap().as_deref(),
        Some(&b"crash"[..])
    );
}

/// Crash after the CAS, before adopt: the reattached session finds the
/// published intent, the ref already names the prepared commit, and
/// recover converges the surface/view to it.
fn case_crash_before_adopt<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/f", b"published").unwrap();
    let intent = s.prepare(&prov()).unwrap();
    let commit = intent.prepared_commit.unwrap();
    let outcome = s.publish(&intent).unwrap();
    expect_published(&outcome.state);
    drop(s);

    let s2 = fxt.new_session("sess");
    let report = s2.recover().unwrap();
    assert_eq!(report.settled.len(), 1);
    assert_eq!(
        report.settled[0].action,
        RecoveryAction::Completed { head: commit }
    );
    match &report.settled[0].adopt {
        Some(AdoptOutcome::Adopted { head } | AdoptOutcome::AlreadyAdopted { head }) => {
            assert_eq!(*head, commit)
        }
        other => panic!("expected adoption, got {other:?}"),
    }
    assert_eq!(read_ref(common), Some(commit));
    assert!(common.intents().is_empty());
    assert_eq!(
        fxt.surface_holds(&s2, "/f").unwrap().as_deref(),
        Some(&b"published"[..])
    );
    assert!(!s2.status().unwrap().stale);
}

/// Surface drift: edits newer than the prepared tree appear between
/// prepare and publish. The CAS still succeeds (the ref is the authority),
/// but adopt refuses with NeedsRecovery and keeps the newer edits; the next
/// round rebases them onto their own publication and publishes them.
fn case_surface_drift<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/e1", b"first").unwrap();
    let intent = s.prepare(&prov()).unwrap();
    fxt.edit_surface(&s, "/e2", b"second").unwrap();

    let outcome = s.publish(&intent).unwrap();
    expect_published(&outcome.state);

    let report = s.recover().unwrap();
    assert_eq!(report.settled.len(), 1);
    assert!(matches!(
        report.settled[0].action,
        RecoveryAction::NeedsRecovery { .. }
    ));
    assert!(matches!(
        report.settled[0].adopt,
        Some(AdoptOutcome::NeedsRecovery { .. })
    ));
    // Nothing lost: both edits remain reachable through the surface.
    assert_eq!(
        fxt.surface_holds(&s, "/e1").unwrap().as_deref(),
        Some(&b"first"[..])
    );
    assert_eq!(
        fxt.surface_holds(&s, "/e2").unwrap().as_deref(),
        Some(&b"second"[..])
    );
    // The published intent record stays (adoption is still owed).
    assert_eq!(common.intents().len(), 1);

    let i2 = s.prepare(&prov()).unwrap();
    assert_eq!(i2.base, Some(intent.prepared_commit.unwrap()));
    assert_ne!(i2.tree, intent.tree);
    let o2 = s.publish(&i2).unwrap();
    expect_published(&o2.state);
    assert_eq!(
        s.adopt(&o2).unwrap(),
        AdoptOutcome::Adopted {
            head: i2.prepared_commit.unwrap(),
        }
    );
    // The superseded published record was swept by the successful adopt.
    assert!(common.intents().is_empty());
    assert_eq!(
        fxt.surface_holds(&s, "/e1").unwrap().as_deref(),
        Some(&b"first"[..])
    );
    assert_eq!(
        fxt.surface_holds(&s, "/e2").unwrap().as_deref(),
        Some(&b"second"[..])
    );
}

/// Dangling-intent GC policy: while the intent exists its
/// {tree, prepared commit, base} closure is pinned — `gc` SUCCEEDS and the
/// closure survives; after the explicit abort the next sweep reclaims the
/// prepared closure while the ref-rooted base history survives.
///
/// NOTE (sandbox): after the abort the mount's uncheckpointed delta
/// references the reclaimed blob — the standing GC contract ("commit or
/// checkpoint every dirty view before gc") applies; this test ends there.
fn case_dangling_intent_gc<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let base = common.advance_ref_externally("/seed.txt", b"seed");
    let base_root = common.store.tree_root_for_ref(&base).unwrap();

    let s = fxt.new_session("gc-s");
    fxt.edit_surface(&s, "/gc.txt", b"dangling").unwrap();
    let intent = s.prepare(&prov()).unwrap();
    assert_eq!(intent.base, Some(base));
    let commit = intent.prepared_commit.unwrap();

    let shown = common.repo.show(&commit).unwrap();
    let blob = shown
        .entries
        .get(b"/gc.txt".as_slice())
        .expect("prepared commit carries the edit")
        .hash;
    drop(s);

    // Durable objects first (the drain the pack engine requires), then the
    // sweep WITH the dangling intent: the pin protects, gc succeeds.
    common.flush_pending();
    common.store.gc(false).unwrap();
    assert!(
        common.store.object_exists(&blob),
        "the pinned closure survives the sweep"
    );
    assert!(common.store.object_exists(&commit));
    assert!(common.store.object_exists(&intent.tree));

    // Abort drops the pin; the next sweep reclaims the closure.
    let s2 = fxt.new_session("gc-s");
    assert!(s2.abort(&intent.id).unwrap());
    assert!(!s2.abort(&intent.id).unwrap(), "abort is idempotent");
    drop(s2);
    common.flush_pending();
    common.store.gc(false).unwrap();
    assert!(
        !common.store.object_exists(&blob),
        "the unrooted prepared content must be reclaimed"
    );
    assert!(
        common.store.object_exists(&base) && common.store.object_exists(&base_root),
        "ref-rooted base history survives"
    );
}

/// Edit-op publications: empty ops are EXACTLY `prepare` (one intent, one
/// commit); non-empty ops are durable in the DTO and on the prepared commit
/// (AVC3); the same tree with different ops is a DIFFERENT intent that
/// mints a different commit (never a reuse publishing the wrong operation
/// metadata); and a crash/replay converges on the same durable intent and
/// publishes the ops intact.
fn case_edit_ops<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let s = fxt.new_session("sess");
    fxt.edit_surface(&s, "/f", b"content").unwrap();

    // Empty ops == prepare: same canonical id, same prepared commit, one
    // durable record.
    let plain = s.prepare(&prov()).unwrap();
    let with_empty = s.prepare_with_edit_ops(&prov(), &[]).unwrap();
    assert_eq!(with_empty.id, plain.id);
    assert_eq!(with_empty.prepared_commit, plain.prepared_commit);
    assert_eq!(with_empty.edit_ops, Vec::new());
    assert_eq!(common.intents().len(), 1, "one record, no second commit");

    // Non-empty ops: a different intent, a different prepared commit (which
    // carries the ops as AVC3 metadata), durable in the DTO.
    let ops_b = vec![EditOp {
        path: b"/f".to_vec(),
        start: 0,
        end: 7,
        replacement: b"CONTENT".to_vec(),
    }];
    let with_ops = s.prepare_with_edit_ops(&prov(), &ops_b).unwrap();
    assert_ne!(with_ops.id, plain.id);
    assert_ne!(with_ops.prepared_commit, plain.prepared_commit);
    assert_eq!(with_ops.tree, plain.tree, "the content identity is the same");
    assert_eq!(with_ops.edit_ops, ops_b);
    assert!(with_ops.prepared_commit.is_some());
    let prepared = common
        .store
        .read_commit(with_ops.prepared_commit.as_ref().unwrap())
        .unwrap();
    assert_eq!(prepared.edit_ops, ops_b);
    assert_eq!(prepared.tree, with_ops.tree);
    // The plain round (unpublished) was superseded; the ops record stands.
    let intents = common.intents();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].id, with_ops.id);
    assert_eq!(intents[0].edit_ops, ops_b);

    // Same tree, DIFFERENT ops: a third intent, a third commit — never a
    // reuse that would publish the wrong operation description.
    let ops_c = vec![EditOp {
        path: b"/f".to_vec(),
        start: 0,
        end: 7,
        replacement: b"OTHER".to_vec(),
    }];
    let with_ops_c = s.prepare_with_edit_ops(&prov(), &ops_c).unwrap();
    assert_ne!(with_ops_c.id, with_ops.id);
    assert_ne!(with_ops_c.prepared_commit, with_ops.prepared_commit);
    assert_eq!(with_ops_c.tree, with_ops.tree);
    let intents = common.intents();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].id, with_ops_c.id);

    // Crash: drop the session, then replay the SAME prepare (same ops).
    // It converges on the SAME durable intent — the ops were never lost —
    // and the recovery publishes them onto the head commit.
    drop(s);
    let s2 = fxt.new_session("sess");
    if fxt.deployment() == SessionDeployment::ApiOverlay {
        // The overlay IS the API surface and it dropped with the session;
        // the owner re-establishes the same content before replaying the
        // same prepare. (Host directories and sandbox views persist.)
        fxt.edit_surface(&s2, "/f", b"content").unwrap();
    }
    let replay = s2.prepare_with_edit_ops(&prov(), &ops_c).unwrap();
    assert_eq!(replay.id, with_ops_c.id);
    assert_eq!(replay.edit_ops, ops_c);
    assert_eq!(replay.prepared_commit, with_ops_c.prepared_commit);
    let report = s2.recover().unwrap();
    assert_eq!(report.settled.len(), 1);
    assert_eq!(
        report.settled[0].action,
        RecoveryAction::Completed {
            head: with_ops_c.prepared_commit.unwrap(),
        }
    );
    let head = read_ref(common).unwrap();
    let head_commit = common.store.read_commit(&head).unwrap();
    assert_eq!(head_commit.edit_ops, ops_c, "the published commit keeps the ops");
    assert!(common.intents().is_empty());
    assert_eq!(
        fxt.surface_holds(&s2, "/f").unwrap().as_deref(),
        Some(&b"content"[..])
    );
}

/// Unified status/dirty scopes: overlay dirty and surface dirty are
/// independent and explicit; capabilities declare what a status can see.
fn case_status_dirty_scopes<F: Fixture>(fxt: &mut F) {
    let deployment = fxt.deployment();
    let s = fxt.new_session("sess");
    let caps = s.capabilities();
    match deployment {
        SessionDeployment::HostDirectory => {
            assert!(caps.directory_harvest);
            assert!(!caps.mounted_view);
            assert_eq!(caps.dirty_scope, DirtyScope::OverlayAndSurface);
        }
        SessionDeployment::ApiOverlay => {
            assert!(!caps.directory_harvest && !caps.mounted_view);
            assert_eq!(caps.dirty_scope, DirtyScope::OverlayAndSurface);
        }
        SessionDeployment::SandboxMount => {
            assert!(caps.mounted_view);
            assert!(!caps.directory_harvest && !caps.block_capture);
            assert_eq!(caps.dirty_scope, DirtyScope::OverlayOnly);
        }
    }
    fxt.edit_surface(&s, "/f", b"dirty").unwrap();

    // The overlay-vs-surface distinction: a host live_diff is overlay-only,
    // so an unharvested directory edit is INVISIBLE to it until a harvest
    // (status/prepare). API and sandbox surfaces already sit in the overlay.
    if deployment == SessionDeployment::HostDirectory {
        assert!(
            s.live_diff().unwrap().is_empty(),
            "unharvested host edits must not appear in an overlay-only diff"
        );
    }
    let st = s.status().unwrap();
    assert!(st.overlay_dirty, "the edit must be overlay-dirty now");
    match deployment {
        SessionDeployment::HostDirectory => {
            assert_eq!(
                st.surface_dirty,
                Some(true),
                "this status harvested the surface edit and says so"
            );
            assert!(!s.live_diff().unwrap().is_empty());
        }
        SessionDeployment::ApiOverlay => {
            assert_eq!(st.surface_dirty, Some(false));
            assert!(!s.live_diff().unwrap().is_empty());
        }
        SessionDeployment::SandboxMount => {
            assert_eq!(
                st.surface_dirty, None,
                "guest surface writes are invisible to the mount without a checkpoint"
            );
            assert!(!s.live_diff().unwrap().is_empty());
        }
    }
    // status carried the intent list (empty pre-prepare) and identity.
    assert!(st.active_intents.is_empty());
    assert_eq!(st.identity.session_id, "sess");

    let intent = s.prepare(&prov()).unwrap();
    let st = s.status().unwrap();
    assert_eq!(st.active_intents.len(), 1);
    assert_eq!(st.active_intents[0].id, intent.id);

    let outcome = s.publish(&intent).unwrap();
    s.adopt(&outcome).unwrap();
    let st = s.status().unwrap();
    match deployment {
        SessionDeployment::SandboxMount => assert!(
            st.overlay_dirty,
            "the mount keeps its checkpoint delta (existing checkpoint semantics)"
        ),
        _ => assert!(!st.overlay_dirty, "adoption clears the overlay delta"),
    }
}

/// Stale views: an external ref advance makes host/API sessions explicitly
/// stale (status reports it; prepare refuses until refresh); the sandbox
/// mount has no stale state — it publishes its view through the CAS.
fn case_stale_view<F: Fixture>(fxt: &mut F) {
    let common = fxt.common();
    let deployment = fxt.deployment();
    let x = common.advance_ref_externally("/x.txt", b"x");
    let s = fxt.new_session("sess");
    match deployment {
        SessionDeployment::HostDirectory => {
            // Seeded host: created fresh from X; now advance again behind
            // the open handle.
            let z = common.advance_ref_externally("/z.txt", b"z");
            let st = s.status().unwrap();
            assert!(st.stale, "host must report stale when the ref moves");
            assert_eq!(st.head, Some(z));
            // Prepare refuses a stale view rather than clobbering it.
            fxt.edit_surface(&s, "/y.txt", b"y").unwrap();
            let err = s.prepare(&prov()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            // The explicit resolver unblocks a clean round.
            s.refresh_view().unwrap();
            assert!(!s.status().unwrap().stale);
            let i = s.prepare(&prov()).unwrap();
            assert_eq!(i.base, Some(z));
            let o = s.publish(&i).unwrap();
            s.adopt(&o).unwrap();
            assert_eq!(
                fxt.surface_holds(&s, "/z.txt").unwrap().as_deref(),
                Some(&b"z"[..]),
                "refresh re-materialized the competitor content (an external                  commit replaces the whole tree, so only /z.txt remains)"
            );
            assert_eq!(fxt.surface_holds(&s, "/x.txt").unwrap(), None);
        }
        SessionDeployment::ApiOverlay => {
            let z = common.advance_ref_externally("/z.txt", b"z");
            assert!(s.status().unwrap().stale);
            fxt.edit_surface(&s, "/y.txt", b"y").unwrap();
            let err = s.prepare(&prov()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            s.refresh_view().unwrap();
            assert!(!s.status().unwrap().stale);
            let i = s.prepare(&prov()).unwrap();
            assert_eq!(i.base, Some(z));
            let o = s.publish(&i).unwrap();
            s.adopt(&o).unwrap();
        }
        SessionDeployment::SandboxMount => {
            assert!(
                !s.status().unwrap().stale,
                "the mount is its own publication authority"
            );
            fxt.edit_surface(&s, "/y.txt", b"y").unwrap();
            // Prepare AFTER the competitor: the checkpoint wins the next CAS
            // (last-writer-wins, the standing checkpoint semantics).
            let z = common.advance_ref_externally("/z.txt", b"z");
            let i = s.prepare(&prov()).unwrap();
            assert_eq!(i.base, Some(z));
            let o = s.publish(&i).unwrap();
            expect_published(&o.state);
            s.adopt(&o).unwrap();
            assert_eq!(
                fxt.surface_holds(&s, "/y.txt").unwrap().as_deref(),
                Some(&b"y"[..])
            );
        }
    }
    let _ = x;
}

// ---------------------------------------------------------------------------
// API fixture
// ---------------------------------------------------------------------------

struct ApiFixture {
    common: Common,
}

impl ApiFixture {
    fn new(root: &Path, branch: &str) -> Self {
        Self {
            common: common_at(root, branch),
        }
    }
}

impl Fixture for ApiFixture {
    type S = ApiSession;

    fn common(&self) -> &Common {
        &self.common
    }

    fn deployment(&self) -> SessionDeployment {
        SessionDeployment::ApiOverlay
    }

    fn new_session(&self, id: &str) -> ApiSession {
        let ws = if read_ref(&self.common).is_some() {
            self.common
                .repo
                .workspace_attach(&self.common.branch, Deployment::Host)
                .unwrap()
        } else {
            self.common
                .repo
                .workspace_create(&self.common.branch, None, Deployment::Host)
                .unwrap()
        };
        ApiSession::new(ws, id)
    }

    fn edit_surface(&self, session: &ApiSession, path: &str, data: &[u8]) -> io::Result<()> {
        session.workspace().write_blob(path.as_bytes(), data)
    }

    fn surface_holds(&self, session: &ApiSession, path: &str) -> io::Result<Option<Vec<u8>>> {
        match session.workspace().read(path.as_bytes()) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Host fixture
// ---------------------------------------------------------------------------

struct HostFixture {
    common: Common,
    root: PathBuf,
}

impl HostFixture {
    fn new(root: &Path, branch: &str) -> Self {
        Self {
            common: common_at(root, branch),
            root: root.join("host"),
        }
    }
}

impl Fixture for HostFixture {
    type S = HostSession;

    fn common(&self) -> &Common {
        &self.common
    }

    fn deployment(&self) -> SessionDeployment {
        SessionDeployment::HostDirectory
    }

    fn new_session(&self, id: &str) -> HostSession {
        let hw = match HostWorkspace::create(
            self.common.repo.clone(),
            &self.common.branch,
            &self.root,
            None,
        ) {
            Ok(hw) => hw,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // A stale directory never attaches strictly; the fresh
                // session reattaches with the explicit stale resolver
                // available (recover/refresh_view settle it).
                HostWorkspace::attach_stale(self.common.repo.clone(), &self.root).unwrap()
            }
            Err(e) => panic!("host session attach failed: {e}"),
        };
        HostSession::new(hw, id)
    }

    fn edit_surface(&self, _session: &HostSession, path: &str, data: &[u8]) -> io::Result<()> {
        let host_path = self.root.join(path.trim_start_matches('/'));
        if let Some(parent) = host_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(host_path, data)
    }

    fn surface_holds(&self, _session: &HostSession, path: &str) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.root.join(path.trim_start_matches('/'))) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Sandbox fixture: a real AgentVfs mount, no VMM (tests/control.rs pattern)
// ---------------------------------------------------------------------------

struct RafsFixture {
    _tmp: tempfile::TempDir,
    bootstrap: PathBuf,
    blobs: PathBuf,
}

fn rafs_fixture() -> &'static RafsFixture {
    static RAFS: OnceLock<RafsFixture> = OnceLock::new();
    RAFS.get_or_init(|| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir src");
        std::fs::write(src.join("hello.txt"), b"hello, agentvfs\n").expect("write hello");
        let blobs = tmp.path().join("blobs");
        std::fs::create_dir_all(&blobs).expect("mkdir blobs");
        let bootstrap = tmp.path().join("boot.rafs");
        let nydus_image = std::env::var("NYDUS_IMAGE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
                manifest
                    .ancestors()
                    .nth(2)
                    .unwrap_or_else(|| manifest.parent().unwrap())
                    .join("thirdparty/nydus/target/debug/nydus-image")
            });
        let out = Command::new(nydus_image)
            .arg("create")
            .arg("-t")
            .arg("dir-rafs")
            .arg("-B")
            .arg(&bootstrap)
            .arg("-D")
            .arg(&blobs)
            .arg(&src)
            .output()
            .expect("run nydus-image (build it: scripts/vendor/build-nydus-tools.sh)");
        assert!(
            out.status.success(),
            "nydus-image failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        RafsFixture {
            _tmp: tmp,
            bootstrap,
            blobs,
        }
    })
}

fn ctx() -> Context {
    Context::default()
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// Lookup every component from the root; the caller owns one ref on the
/// returned entry.
fn lp(fs: &AgentVfs, path: &str) -> io::Result<fuse_backend_rs::api::filesystem::Entry> {
    let c = ctx();
    let comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() {
        return fs.lookup(&c, agentvfs::inode_table::ROOT_ID, &cstr("."));
    }
    let mut ino = agentvfs::inode_table::ROOT_ID;
    let mut entry = None;
    for comp in comps {
        let e = fs.lookup(&c, ino, &cstr(comp))?;
        if e.inode == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        if ino != agentvfs::inode_table::ROOT_ID {
            fs.forget(&c, ino, 1);
        }
        ino = e.inode;
        entry = Some(e);
    }
    Ok(entry.expect("non-empty component list"))
}

fn split_parent(path: &str) -> (String, &str) {
    match path.rfind('/') {
        Some(0) => ("/".to_string(), &path[1..]),
        Some(i) => (path[..i].to_string(), &path[i + 1..]),
        None => ("/".to_string(), path),
    }
}

#[derive(Default)]
struct VecWriter(Vec<u8>);

impl io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ZeroCopyWriter for VecWriter {
    fn available_bytes(&self) -> usize {
        usize::MAX
    }

    fn write_from(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let start = self.0.len();
        self.0.resize(start + count, 0);
        // SAFETY: the slice borrows the Vec tail for the read only.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.0[start..start + count],
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        Ok(count)
    }
}

struct SliceReader {
    data: Vec<u8>,
    pos: usize,
}

impl SliceReader {
    fn new(data: &[u8]) -> Self {
        Self {
            data: data.to_vec(),
            pos: 0,
        }
    }
}

impl io::Read for SliceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = std::cmp::min(buf.len(), self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl ZeroCopyReader for SliceReader {
    fn read_to(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let n = std::cmp::min(count, self.data.len() - self.pos);
        // SAFETY: the FileVolatileSlice borrows our bytes for the duration of
        // the write only.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.data[self.pos..self.pos + n],
            )
        };
        let mut written = 0;
        while written < n {
            let s = slice
                .offset(written)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let k = f.write_at_volatile(s, off + written as u64)?;
            if k == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "volatile write"));
            }
            written += k;
        }
        self.pos += n;
        Ok(n)
    }
}

fn write_file(fs: &AgentVfs, path: &str, data: &[u8]) -> io::Result<()> {
    let c = ctx();
    match lp(fs, path) {
        Ok(e) => {
            let (h, _, _) = fs.open(&c, e.inode, (libc::O_WRONLY | libc::O_TRUNC) as u32, 0)?;
            let h = h.expect("handle");
            if !data.is_empty() {
                let mut r = SliceReader::new(data);
                fs.write(&c, e.inode, h, &mut r, data.len() as u32, 0, None, false, 0, 0)?;
            }
            fs.flush(&c, e.inode, h, 0)?;
            fs.release(&c, e.inode, 0, h, false, false, None)?;
            fs.forget(&c, e.inode, 1);
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
            let (parent, name) = split_parent(path);
            let pino = lp(fs, &parent)?.inode;
            let args = CreateIn {
                flags: 0,
                mode: 0o644,
                umask: 0,
                fuse_flags: 0,
            };
            let (e, h, _, _) = fs.create(&c, pino, &cstr(name), args)?;
            let h = h.expect("handle");
            if !data.is_empty() {
                let mut r = SliceReader::new(data);
                fs.write(&c, e.inode, h, &mut r, data.len() as u32, 0, None, false, 0, 0)?;
            }
            fs.flush(&c, e.inode, h, 0)?;
            fs.release(&c, e.inode, 0, h, false, false, None)?;
            fs.forget(&c, pino, 1);
            fs.forget(&c, e.inode, 1);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn read_file(fs: &AgentVfs, path: &str) -> io::Result<Vec<u8>> {
    let c = ctx();
    let e = lp(fs, path)?;
    let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0)?;
    let h = h.expect("handle");
    let mut out = Vec::new();
    loop {
        let mut w = VecWriter::default();
        let n = fs.read(&c, e.inode, h, &mut w, 1 << 20, out.len() as u64, None, 0)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&w.0[..n]);
        if n < (1 << 20) {
            break;
        }
    }
    fs.release(&c, e.inode, 0, h, false, false, None)?;
    fs.forget(&c, e.inode, 1);
    Ok(out)
}

struct SandboxFixture {
    common: Common,
    fs: Arc<AgentVfs>,
}

impl SandboxFixture {
    fn new(root: &Path, branch: &str) -> Self {
        let store_dir = root.join("store");
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).expect("mkdir cache");
        let f = rafs_fixture();
        let json = format!(
            r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "{}" }}
}}"#,
            f.blobs.display(),
            cache.display(),
            store_dir.display(),
            branch
        );
        let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("doc parse");
        let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
        let fs = AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).expect("AgentVfs::new");
        let store = fs.store_arc();
        let repo = Arc::new(Repository::from_arc(store.clone()));
        SandboxFixture {
            common: Common {
                store,
                repo,
                branch: branch.to_string(),
            },
            fs: Arc::new(fs),
        }
    }
}

impl Fixture for SandboxFixture {
    type S = SandboxSession;

    fn common(&self) -> &Common {
        &self.common
    }

    fn deployment(&self) -> SessionDeployment {
        SessionDeployment::SandboxMount
    }

    fn new_session(&self, id: &str) -> SandboxSession {
        SandboxSession::new(self.fs.clone(), id)
    }

    fn edit_surface(&self, session: &SandboxSession, path: &str, data: &[u8]) -> io::Result<()> {
        write_file(session.mount(), path, data)
    }

    fn surface_holds(&self, session: &SandboxSession, path: &str) -> io::Result<Option<Vec<u8>>> {
        match read_file(session.mount(), path) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// The matrix: every conformance case against every adapter
// ---------------------------------------------------------------------------

fn scratch_root(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "agentvfs-wsconf-{}-{}-{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    base
}

macro_rules! api_case {
    ($name:ident, $case:ident) => {
        #[test]
        fn $name() {
            let root = scratch_root(stringify!($name));
            let mut f = ApiFixture::new(&root, "ws/api/main");
            $case(&mut f);
            std::fs::remove_dir_all(&root).ok();
        }
    };
}

macro_rules! host_case {
    ($name:ident, $case:ident) => {
        #[test]
        fn $name() {
            let root = scratch_root(stringify!($name));
            let mut f = HostFixture::new(&root, "ws/host/main");
            $case(&mut f);
            std::fs::remove_dir_all(&root).ok();
        }
    };
}

macro_rules! sandbox_case {
    ($name:ident, $case:ident) => {
        #[test]
        fn $name() {
            let root = scratch_root(stringify!($name));
            let mut f = SandboxFixture::new(&root, "ws/sbx/main");
            $case(&mut f);
            std::fs::remove_dir_all(&root).ok();
        }
    };
}

api_case!(api_success, case_success);
api_case!(api_repeated_prepare, case_repeated_prepare);
api_case!(api_repeated_publish_and_adopt, case_repeated_publish_and_adopt);
api_case!(api_branch_advanced_after_publish, case_branch_advanced_after_publish);
api_case!(api_same_tree_different_ops_conflicts, case_same_tree_different_ops_conflicts);
api_case!(api_cas_race, case_cas_race);
api_case!(api_crash_before_publish, case_crash_before_publish);
api_case!(api_crash_before_adopt, case_crash_before_adopt);
api_case!(api_surface_drift, case_surface_drift);
api_case!(api_dangling_intent_gc, case_dangling_intent_gc);
api_case!(api_status_dirty_scopes, case_status_dirty_scopes);
api_case!(api_stale_view, case_stale_view);

host_case!(host_success, case_success);
host_case!(host_repeated_prepare, case_repeated_prepare);
host_case!(host_repeated_publish_and_adopt, case_repeated_publish_and_adopt);
host_case!(host_branch_advanced_after_publish, case_branch_advanced_after_publish);
host_case!(host_same_tree_different_ops_conflicts, case_same_tree_different_ops_conflicts);
host_case!(host_cas_race, case_cas_race);
host_case!(host_crash_before_publish, case_crash_before_publish);
host_case!(host_crash_before_adopt, case_crash_before_adopt);
host_case!(host_surface_drift, case_surface_drift);
host_case!(host_dangling_intent_gc, case_dangling_intent_gc);
host_case!(host_status_dirty_scopes, case_status_dirty_scopes);
host_case!(host_stale_view, case_stale_view);

sandbox_case!(sandbox_success, case_success);
sandbox_case!(sandbox_repeated_prepare, case_repeated_prepare);
sandbox_case!(sandbox_repeated_publish_and_adopt, case_repeated_publish_and_adopt);
sandbox_case!(sandbox_branch_advanced_after_publish, case_branch_advanced_after_publish);
sandbox_case!(sandbox_same_tree_different_ops_conflicts, case_same_tree_different_ops_conflicts);
sandbox_case!(sandbox_cas_race, case_cas_race);
sandbox_case!(sandbox_crash_before_publish, case_crash_before_publish);
sandbox_case!(sandbox_crash_before_adopt, case_crash_before_adopt);
sandbox_case!(sandbox_surface_drift, case_surface_drift);

api_case!(api_edit_ops, case_edit_ops);
host_case!(host_edit_ops, case_edit_ops);
sandbox_case!(sandbox_edit_ops, case_edit_ops);
sandbox_case!(sandbox_dangling_intent_gc, case_dangling_intent_gc);
sandbox_case!(sandbox_status_dirty_scopes, case_status_dirty_scopes);
sandbox_case!(sandbox_stale_view, case_stale_view);

#[test]
fn api_deleted_drift_rebases_onto_own_publication() {
    let root = scratch_root("api_deleted_drift_rebases_onto_own_publication");
    let f = ApiFixture::new(&root, "ws/api/delete-drift");
    let s = f.new_session("delete-drift");
    f.edit_surface(&s, "/keep", b"first").unwrap();
    let initial = s.prepare(&prov()).unwrap();
    let outcome = s.publish(&initial).unwrap();
    s.adopt(&outcome).unwrap();

    f.edit_surface(&s, "/new", b"second").unwrap();
    let prepared = s.prepare(&prov()).unwrap();
    s.publish(&prepared).unwrap();
    s.workspace().tree().try_remove(b"/keep").unwrap();
    let recovery = s.recover().unwrap();
    assert!(matches!(
        recovery.settled[0].action,
        RecoveryAction::NeedsRecovery { .. }
    ));

    let next = s.prepare(&prov()).unwrap();
    assert_eq!(next.base, prepared.prepared_commit);
    assert_ne!(next.tree, prepared.tree);
    let outcome = s.publish(&next).unwrap();
    assert_eq!(
        s.adopt(&outcome).unwrap(),
        AdoptOutcome::Adopted {
            head: next.prepared_commit.unwrap(),
        }
    );
    assert_eq!(f.surface_holds(&s, "/keep").unwrap(), None);
    assert_eq!(
        f.surface_holds(&s, "/new").unwrap().as_deref(),
        Some(&b"second"[..])
    );
    std::fs::remove_dir_all(&root).ok();
}

// ---------------------------------------------------------------------------
// Mixed: sessions of different adapters settling each other on one store
// ---------------------------------------------------------------------------

/// A dangling intent of a dead session is discoverable by a DIFFERENT
/// session on the same store and settled by explicit abort; the surviving
/// session then runs its own full round. (API fixture: sessions differ only
/// by durable id, which is exactly the cross-session case.)
#[test]
fn mixed_cross_session_abort_and_round() {
    let root = scratch_root("mixed_cross_session_abort_and_round");
    let f = ApiFixture::new(&root, "ws/mixed/a");
    let common_store = f.common().store.clone();
    let branch = f.common().branch().to_string();

    let a = f.new_session("sess-a");
    f.edit_surface(&a, "/a.txt", b"a").unwrap();
    let intent_a = a.prepare(&prov()).unwrap();
    drop(a);

    let b = f.new_session("sess-b");
    // b's own status carries no intents; the store-level listing shows the
    // dangling foreign one.
    assert!(b.status().unwrap().active_intents.is_empty());
    assert_eq!(common_store.list_publish_intents().unwrap().len(), 1);
    // Foreign intents are settled explicitly, never silently.
    assert!(b.abort(&intent_a.id).unwrap());
    assert!(common_store.list_publish_intents().unwrap().is_empty());
    assert!(b.recover().unwrap().settled.is_empty());

    f.edit_surface(&b, "/b.txt", b"b").unwrap();
    let i = b.prepare(&prov()).unwrap();
    let o = b.publish(&i).unwrap();
    expect_published(&o.state);
    b.adopt(&o).unwrap();
    assert_eq!(common_store.read_ref(&branch).unwrap(), i.prepared_commit);
    std::fs::remove_dir_all(&root).ok();
}

/// One store, host publishes a round, an API session continues on the same
/// branch, and a reattached host session converges to the API content.
#[test]
fn mixed_host_round_then_api_round_then_host_reattach() {
    let root = scratch_root("mixed_host_round_then_api_round_then_host_reattach");
    let common = common_at(&root, "ws/mixed/b");
    let host_root = root.join("host");

    // Host round: the directory is the surface; prepare harvests it.
    let hw = HostWorkspace::create(common.repo.clone(), &common.branch, &host_root, None).unwrap();
    let host = HostSession::new(hw, "host-s");
    std::fs::write(host_root.join("from-host.txt"), b"host").unwrap();
    let intent = host.prepare(&prov()).unwrap();
    let outcome = host.publish(&intent).unwrap();
    let host_commit = expect_published(&outcome.state);
    host.adopt(&outcome).unwrap();

    // API round on the SAME store: the host's publication is the base.
    let ws = common
        .repo
        .workspace_attach(&common.branch, Deployment::Host)
        .unwrap();
    let api = ApiSession::new(ws, "api-s");
    assert_eq!(
        api.workspace().read(b"/from-host.txt").unwrap(),
        b"host",
        "the api view resolves the host's published content"
    );
    // The edit rides the process's own ids so the host side can
    // re-materialize the entry unprivileged (write_blob's 0:0 default
    // would need root to preserve ownership).
    let api_blob = common.store.write_blob(b"api").unwrap();
    api.workspace().tree().upsert(
        b"/from-api.txt",
        Entry {
            kind: EntryKind::Blob,
            hash: api_blob,
            mode: 0o100644,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            attrs: None,
        },
    );
    let i = api.prepare(&prov()).unwrap();
    assert_eq!(i.base, Some(host_commit));
    let o = api.publish(&i).unwrap();
    expect_published(&o.state);
    api.adopt(&o).unwrap();

    // A fresh host session reattaches stale (the api round moved the ref)
    // and converges to the api content through the explicit resolver.
    let hw2 = HostWorkspace::attach_stale(common.repo.clone(), &host_root).unwrap();
    let host2 = HostSession::new(hw2, "host-s2");
    assert!(host2.status().unwrap().stale);
    host2.refresh_view().unwrap();
    assert!(!host2.status().unwrap().stale);
    assert_eq!(
        std::fs::read(host_root.join("from-api.txt")).unwrap(),
        b"api",
        "the host directory converged to the api round's content"
    );
    assert_eq!(
        std::fs::read(host_root.join("from-host.txt")).unwrap(),
        b"host"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// A host session's dangling prepared intent is settled by an API session
/// (foreign abort), and the GC then reclaims the prepared closure — the
/// mixed-adapter shape of the GC policy.
#[test]
fn mixed_foreign_dangling_intent_gc() {
    let root = scratch_root("mixed_foreign_dangling_intent_gc");
    let common = common_at(&root, "ws/mixed/c");
    let host_root = root.join("host");
    let base = common.advance_ref_externally("/seed.txt", b"seed");

    let hw = HostWorkspace::create(common.repo.clone(), &common.branch, &host_root, None).unwrap();
    let host = HostSession::new(hw, "host-dead");
    std::fs::write(host_root.join("dangling.txt"), b"dangling").unwrap();
    let intent = host.prepare(&prov()).unwrap();
    let commit = intent.prepared_commit.unwrap();
    drop(host);
    common.flush_pending();
    common.store.gc(false).unwrap();
    let shown = common.repo.show(&commit).unwrap();
    let blob = shown.entries.get(b"/dangling.txt".as_slice()).unwrap().hash;
    assert!(common.store.object_exists(&blob));

    // An API session on the same store settles the foreign intent.
    let ws = common
        .repo
        .workspace_attach(&common.branch, Deployment::Host)
        .unwrap();
    let api = ApiSession::new(ws, "api-settler");
    assert!(api.abort(&intent.id).unwrap());
    drop(api);
    common.flush_pending();
    common.store.gc(false).unwrap();
    assert!(!common.store.object_exists(&blob));
    assert!(common.store.object_exists(&base));
    std::fs::remove_dir_all(&root).ok();
}

/// Intent DTO provenance round-trip through the durable record: a
/// prepare→restart→publish flow preserves operation/session identity and
/// provenance bytes exactly (the identity the authority audit reads).
#[test]
fn intent_record_preserves_identity_across_restart() {
    let root = scratch_root("intent_record_preserves_identity_across_restart");
    let f = ApiFixture::new(&root, "ws/mixed/d");
    let common_store = f.common().store.clone();
    let provenance = CommitProvenance {
        agent_id: "audit-agent".into(),
        task_id: "audit-task".into(),
        session_id: 42,
        policy_version: 7,
        label: "turn=42 tool_call=audit".into(),
    };
    let a = f.new_session("sess-identity");
    f.edit_surface(&a, "/f", b"payload").unwrap();
    let intent = a.prepare(&provenance).unwrap();
    drop(a);
    let stored = common_store.read_publish_intent(&intent.id).unwrap();
    assert_eq!(stored.session_id, "sess-identity");
    assert_eq!(stored.operation_id, intent.operation_id);
    assert_eq!(stored.provenance, provenance);
    assert_eq!(stored.surface_fingerprint, intent.surface_fingerprint);
    assert!(!stored.published);
    assert!(stored.created_at_ns > 0);
    std::fs::remove_dir_all(&root).ok();
}

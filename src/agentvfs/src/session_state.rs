//! Durable workspace publication intents.
//!
//! A [`PublishIntent`] is the on-store record of one in-flight publication:
//! operation/session id, branch, expected old head, serialized tree,
//! prepared commit, provenance, surface fingerprint, and whether CAS has
//! published. It is written and fsynced BEFORE the publication CAS, stays
//! discoverable after a restart, and — while it exists — pins its
//! commit/tree closure against pack GC through a store pin.
//!
//! Persistence mirrors `rebase_state`: the canonical intent id is a pure
//! function of the intent's identity inputs (session, branch, base, tree,
//! provenance, surface fingerprint — NOT the prepared commit, the published
//! flag, or the creation time), so a repeated `prepare` of unchanged state
//! recomputes the same id and finds the existing record instead of minting
//! a second commit. The body itself lives in `sessions/<id>.json` (a plain
//! store-root file, durable via tmp+rename+dir-fsync, invisible to pack
//! compaction), and the GC pin in `pins/wsint-<id>` carries the protected
//! roots. Creation order is pin first, file second; deletion is file
//! first, pin second — a crash can leave a harmless extra pin, never an
//! unprotected discoverable intent.
//!
//! GC policy (explicit): an intent on disk is a GC root for exactly
//! {tree, prepared commit, base}. `gc` still SUCCEEDS while intents dangle
//! (the pin is not flock-held; only its recorded roots are protected) and
//! the closure survives. Deleting the intent (explicit abort, or a
//! successful adopt) removes the pin; the next sweep reclaims anything no
//! ref reaches. Directory-backend stores create no pins (their GC is
//! age-fenced per object), matching `restore_paths`.

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use crate::object_store::ObjectStore;
use crate::commit::EditOp;
use crate::repository::CommitProvenance;

/// Object-hash tag for the canonical intent id (not an on-store object).
pub const PUBLISH_INTENT_TAG: &[u8; 5] = b"wsint";

/// On-disk format version ([`PublishIntent::format`]).
pub const PUBLISH_INTENT_FORMAT: u32 = 1;

const SESSIONS_DIR: &str = "sessions";
const INTENT_SUFFIX: &str = ".json";
const INTENT_PIN_PREFIX: &str = "wsint-";

/// One durable publication operation. Produced by `prepare`, consumed by
/// `publish`/`adopt`/`recover`, discovered after a crash through
/// [`ObjectStore::list_publish_intents`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishIntent {
    pub format: u32,
    /// Canonical content id ([`publish_intent_id`]); also the file stem.
    pub id: Hash,
    /// Stable per-publication operation id (derived from session, branch,
    /// and tree by the adapters; deterministic, so repeated prepares of
    /// unchanged state converge on one record).
    pub operation_id: String,
    pub session_id: String,
    pub branch: String,
    /// Expected old head for the publication CAS. `None` = unborn branch.
    pub base: Option<Hash>,
    /// Serialized tree root this publication publishes.
    pub tree: Hash,
    /// The commit object minted at prepare time (or the base commit reused
    /// when the tree did not change). Always `Some` for prepared intents.
    pub prepared_commit: Option<Hash>,
    pub provenance: CommitProvenance,
    /// Identity of the editing surface at prepare time; adapters compare it
    /// against the live surface to decide whether adoption is safe.
    pub surface_fingerprint: Hash,
    /// Set when the publication CAS succeeded (or converged). Record-only:
    /// the branch ref is the authority.
    pub published: bool,
    /// Wall-clock creation stamp of the durable record. Not part of the id.
    pub created_at_ns: u64,
    /// AVC3 edit operations this publication describes. Part of the
    /// canonical id: the same tree published with different operation
    /// metadata mints a different commit (the ops feed later merges), so
    /// one intent must never be reused for the other. `default` keeps
    /// records written before this field existed readable; an EMPTY ops
    /// list produces byte-identical canonical ids to those records.
    #[serde(default)]
    pub edit_ops: Vec<EditOp>,
}

/// The canonical body layout that predates `edit_ops`. Field order and
/// types are load-bearing: `publish_intent_id` serializes this shape (with
/// the lifecycle fields zeroed) so intent ids computed before `edit_ops`
/// existed stay byte-identical, and records written by the older build
/// still validate.
#[derive(serde::Serialize)]
struct LegacyIntentIdBody {
    format: u32,
    id: Hash,
    operation_id: String,
    session_id: String,
    branch: String,
    base: Option<Hash>,
    tree: Hash,
    prepared_commit: Option<Hash>,
    provenance: CommitProvenance,
    surface_fingerprint: Hash,
    published: bool,
    created_at_ns: u64,
}

/// The canonical intent id: a pure function of the identity inputs. The
/// prepared commit, the published flag, and the creation time are zeroed so
/// the id survives their lifecycle transitions. Empty `edit_ops` hash
/// exactly like the pre-edit_ops body; a non-empty list is appended after
/// the legacy tail so the same tree with different operation metadata is a
/// different intent (and mints a different commit).
pub fn publish_intent_id(intent: &PublishIntent) -> Hash {
    let legacy = LegacyIntentIdBody {
        format: intent.format,
        id: ZERO_HASH,
        operation_id: intent.operation_id.clone(),
        session_id: intent.session_id.clone(),
        branch: intent.branch.clone(),
        base: intent.base,
        tree: intent.tree,
        prepared_commit: None,
        provenance: intent.provenance.clone(),
        surface_fingerprint: intent.surface_fingerprint,
        published: false,
        created_at_ns: 0,
    };
    let mut body = bincode::serialize(&legacy).expect("intent id body serializes");
    if !intent.edit_ops.is_empty() {
        body.extend_from_slice(
            &bincode::serialize(&intent.edit_ops).expect("edit ops serialize"),
        );
    }
    object_hash(PUBLISH_INTENT_TAG, &body)
}

fn intent_path(root: &std::path::Path, id: &Hash) -> PathBuf {
    root.join(SESSIONS_DIR)
        .join(format!("{}{}", hash_to_hex(id), INTENT_SUFFIX))
}

fn intent_pin_name(id: &Hash) -> String {
    format!("{INTENT_PIN_PREFIX}{}", hash_to_hex(id))
}

/// The closure a live intent protects: the prepared tree, the prepared
/// commit, and the base it CASes from.
fn intent_pin_roots(intent: &PublishIntent) -> Vec<Hash> {
    let mut roots = Vec::new();
    if !intent.tree.is_zero() {
        roots.push(intent.tree);
    }
    if let Some(commit) = intent.prepared_commit {
        if !commit.is_zero() && !roots.contains(&commit) {
            roots.push(commit);
        }
    }
    if let Some(base) = intent.base {
        if !base.is_zero() && !roots.contains(&base) {
            roots.push(base);
        }
    }
    roots
}

/// Write one record: tmp file → fsync → rename → directory fsync, so a
/// crash leaves either the previous record or the complete new one, never
/// a truncated body.
fn write_intent_file(path: &std::path::Path, body: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or_else(|| {
        CasError::InvalidInput("intent path has no parent directory".into())
    })?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("intent"),
        std::process::id()
    ));
    std::fs::write(&tmp, body)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)?
        .sync_all()?;
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn decode_intent(bytes: &[u8], id: &Hash) -> Result<PublishIntent> {
    let intent: PublishIntent = serde_json::from_slice(bytes).map_err(|error| {
        CasError::Corrupt(format!("publish intent {}: {error}", hash_to_hex(id)))
    })?;
    if intent.format != PUBLISH_INTENT_FORMAT {
        return Err(CasError::Corrupt(format!(
            "publish intent {} has unsupported format {} (expected {PUBLISH_INTENT_FORMAT})",
            hash_to_hex(id),
            intent.format
        )));
    }
    if intent.id != *id || publish_intent_id(&intent) != *id {
        return Err(CasError::Corrupt(format!(
            "publish intent {} names an inconsistent id",
            hash_to_hex(id)
        )));
    }
    Ok(intent)
}

/// Pack-layout probe for the GC-pin decision. Directory-backend stores have
/// no `data.pack` and take no pins (their GC is age-fenced per object).
fn store_takes_pins(root: &std::path::Path) -> bool {
    root.join(crate::pack_store::DATA_PACK_FILE).exists()
}

impl ObjectStore {
    /// The directory holding the durable intent records.
    pub fn sessions_dir(&self) -> PathBuf {
        self.root().join(SESSIONS_DIR)
    }

    /// Durably record an intent: create the GC pin FIRST (a pin without a
    /// record is harmless; the reverse window would leave a discoverable
    /// intent unprotected), then write the record. The stored intent's id
    /// is recomputed from its identity inputs; `created_at_ns` is stamped
    /// here when the caller left it zero. Writing an already-stored id is a
    /// no-op returning the existing record (prepare idempotency).
    pub fn write_publish_intent(&self, intent: &PublishIntent) -> Result<PublishIntent> {
        let mut stored = intent.clone();
        stored.format = PUBLISH_INTENT_FORMAT;
        stored.id = publish_intent_id(&stored);
        if stored.created_at_ns == 0 {
            stored.created_at_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
        }
        let path = intent_path(self.root(), &stored.id);
        if path.exists() {
            let bytes = std::fs::read(&path)?;
            // An existing record wins: prepare must not mint a second commit
            // for unchanged state.
            return decode_intent(&bytes, &stored.id);
        }
        if store_takes_pins(self.root()) && !intent_pin_roots(&stored).is_empty() {
            // The returned File holds the pin's flock; drop it so GC is not
            // refused — a stale pin still contributes its recorded roots.
            drop(crate::pack_store::create_store_pin(
                self.root(),
                &intent_pin_name(&stored.id),
                &intent_pin_roots(&stored),
            )?);
        }
        let body = serde_json::to_vec_pretty(&stored)
            .map_err(|error| CasError::InvalidInput(error.to_string()))?;
        write_intent_file(&path, &body)?;
        Ok(stored)
    }

    /// Load one intent by id.
    pub fn read_publish_intent(&self, id: &Hash) -> Result<PublishIntent> {
        let bytes = std::fs::read(intent_path(self.root(), id))?;
        decode_intent(&bytes, id)
    }

    /// Every durable intent, sorted by id. Crash leftovers are exactly the
    /// entries found here and nowhere else.
    pub fn list_publish_intents(&self) -> Result<Vec<PublishIntent>> {
        let mut ids: Vec<Hash> = Vec::new();
        match std::fs::read_dir(self.sessions_dir()) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else {
                        continue;
                    };
                    let Some(stem) = name.strip_suffix(INTENT_SUFFIX) else {
                        continue;
                    };
                    if let Some(id) = crate::hash::hex_to_hash_strict(stem) {
                        ids.push(id);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        ids.sort();
        let mut intents = Vec::with_capacity(ids.len());
        for id in ids {
            intents.push(self.read_publish_intent(&id)?);
        }
        Ok(intents)
    }

    /// Mark the publication durable after a successful CAS: flip the
    /// recorded flag and drop the GC pin (the closure is reachable from the
    /// branch head from here on). The record itself stays until adoption
    /// settles it, so a crash before adopt still leaves a discoverable
    /// publication.
    pub fn mark_publish_intent_published(&self, id: &Hash) -> Result<PublishIntent> {
        let mut intent = self.read_publish_intent(id)?;
        if intent.published {
            return Ok(intent);
        }
        intent.published = true;
        self.remove_intent_pin(id);
        let body = serde_json::to_vec_pretty(&intent)
            .map_err(|error| CasError::InvalidInput(error.to_string()))?;
        write_intent_file(&intent_path(self.root(), id), &body)?;
        Ok(intent)
    }

    /// Remove an intent record and its GC pin. Record first, pin second:
    /// between the two the closure is still pinned while undiscoverable —
    /// the safe direction. `Ok(false)` when no record existed (the pin is
    /// still removed if present).
    pub fn delete_publish_intent(&self, id: &Hash) -> Result<bool> {
        let path = intent_path(self.root(), id);
        let existed = match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if existed {
            let dir = self.sessions_dir();
            std::fs::File::open(&dir)?.sync_all()?;
        }
        self.remove_intent_pin(id);
        Ok(existed)
    }

    fn remove_intent_pin(&self, id: &Hash) {
        let pin = self
            .root()
            .join(crate::pack_store::PINS_DIR)
            .join(intent_pin_name(id));
        match std::fs::remove_file(&pin) {
            Ok(()) => {
                if let Some(parent) = pin.parent() {
                    if let Ok(dir) = std::fs::File::open(parent) {
                        let _ = dir.sync_all();
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                // A pin that outlives its record only over-protects; never
                // fail the delete for it.
                eprintln!("agentvfs: publish intent pin {} not removed: {error}", pin.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack_store::PINS_DIR;

    fn intent(session: &str, tree: &[u8; 32]) -> PublishIntent {
        PublishIntent {
            format: PUBLISH_INTENT_FORMAT,
            id: ZERO_HASH,
            operation_id: format!("{session}:op"),
            session_id: session.to_string(),
            branch: "workspaces/main".into(),
            base: None,
            tree: Hash(*tree),
            prepared_commit: None,
            provenance: CommitProvenance::default(),
            surface_fingerprint: ZERO_HASH,
            published: false,
            created_at_ns: 0,
            edit_ops: Vec::new(),
        }
    }

    fn store(root: &std::path::Path) -> ObjectStore {
        let store = ObjectStore::new_pack(root);
        store.init_layout().unwrap();
        store
    }

    #[test]
    fn intent_id_is_pure_over_identity_inputs() {
        let mut a = intent("s1", &[1u8; 32]);
        let id = publish_intent_id(&a);
        a.id = Hash([9u8; 32]);
        a.published = true;
        a.created_at_ns = 12345;
        assert_eq!(publish_intent_id(&a), id, "lifecycle fields do not move the id");
        let mut b = a.clone();
        b.published = false;
        b.prepared_commit = Some(Hash([7u8; 32]));
        assert_eq!(publish_intent_id(&b), id, "prepared commit does not move the id");
        b.tree = Hash([2u8; 32]);
        assert_ne!(publish_intent_id(&b), id, "tree moves the id");
        b.tree = Hash([1u8; 32]);
        b.session_id = "s2".into();
        assert_ne!(publish_intent_id(&b), id, "session moves the id");
    }

    #[test]
    fn intent_roundtrip_list_and_delete_with_pin_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp.path().join("store"));
        let mut prepared = intent("s1", &[1u8; 32]);
        prepared.base = Some(Hash([3u8; 32]));
        prepared.prepared_commit = Some(Hash([4u8; 32]));
        let stored = store.write_publish_intent(&prepared).unwrap();
        assert_eq!(stored.id, publish_intent_id(&stored));
        assert!(stored.created_at_ns > 0);

        // The pin exists while the record does, and does not hold a flock
        // (GC must not be refused by a dangling intent).
        let pin = store
            .root()
            .join(PINS_DIR)
            .join(intent_pin_name(&stored.id));
        assert!(pin.exists());
        let (roots, live) = crate::pack_store::collect_store_pins(store.root()).unwrap();
        assert_eq!(live, 0);
        assert!(roots.contains(&stored.tree));
        assert!(roots.contains(&Hash([4u8; 32])));
        assert!(roots.contains(&Hash([3u8; 32])));

        assert_eq!(store.list_publish_intents().unwrap(), vec![stored.clone()]);
        assert_eq!(
            store.read_publish_intent(&stored.id).unwrap(),
            stored
        );

        // Repeat write of the same identity returns the stored record.
        let again = store.write_publish_intent(&prepared).unwrap();
        assert_eq!(again, stored);

        // Published mark flips the flag and drops the pin.
        let marked = store.mark_publish_intent_published(&stored.id).unwrap();
        assert!(marked.published);
        assert!(!pin.exists());
        assert_eq!(store.read_publish_intent(&stored.id).unwrap(), marked);

        assert!(store.delete_publish_intent(&stored.id).unwrap());
        assert!(!store.sessions_dir().join(hash_to_hex(&stored.id)).exists());
        assert!(store.list_publish_intents().unwrap().is_empty());
        assert!(!store.delete_publish_intent(&stored.id).unwrap());
    }

    /// The canonical id of an empty-ops intent must stay byte-identical to
    /// the pre-edit_ops computation: this golden value was produced by the
    /// previous build for exactly this identity, and an upgrade reading its
    /// durable record depends on recomputation matching it.
    #[test]
    fn empty_ops_ids_match_the_pre_edit_ops_golden_value() {
        let intent = PublishIntent {
            format: PUBLISH_INTENT_FORMAT,
            id: ZERO_HASH,
            operation_id: "sess-a:ws/x/main:abc".into(),
            session_id: "sess-a".into(),
            branch: "ws/x/main".into(),
            base: Some(Hash([7u8; 32])),
            tree: Hash([9u8; 32]),
            prepared_commit: Some(Hash([11u8; 32])),
            provenance: CommitProvenance {
                agent_id: "agent".into(),
                task_id: "task".into(),
                session_id: 42,
                policy_version: 7,
                label: "turn=42 tool_call=audit".into(),
            },
            surface_fingerprint: Hash([13u8; 32]),
            published: true,
            created_at_ns: 999,
            edit_ops: Vec::new(),
        };
        assert_eq!(
            hash_to_hex(&publish_intent_id(&intent)),
            "6f45130a9df7d23c5db79752eef2cb1797ad9f9b221f40b4155731f8e8f7549e"
        );
    }

    #[test]
    fn non_empty_ops_move_the_id_but_empty_ones_do_not() {
        let mut a = intent("s1", &[1u8; 32]);
        let plain = publish_intent_id(&a);
        a.edit_ops = vec![EditOp {
            path: b"/f".to_vec(),
            start: 0,
            end: 1,
            replacement: b"x".to_vec(),
        }];
        let with_ops = publish_intent_id(&a);
        assert_ne!(plain, with_ops, "ops are identity inputs");
        a.edit_ops = vec![EditOp {
            path: b"/f".to_vec(),
            start: 0,
            end: 1,
            replacement: b"y".to_vec(),
        }];
        assert_ne!(
            publish_intent_id(&a),
            with_ops,
            "different ops on the same tree are different intents"
        );
        a.edit_ops = Vec::new();
        assert_eq!(publish_intent_id(&a), plain, "empty ops keep the legacy id");
    }

    /// A record WITHOUT the edit_ops field (pre-edit_ops JSON) still
    /// decodes, keeps its stored id, and round-trips through write (which
    /// recomputes the same canonical id).
    #[test]
    fn legacy_records_without_edit_ops_still_decode_and_keep_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp.path().join("store"));
        let mut prepared = intent("s1", &[1u8; 32]);
        prepared.prepared_commit = Some(Hash([4u8; 32]));
        let stored = store.write_publish_intent(&prepared).unwrap();
        let path = store
            .sessions_dir()
            .join(format!("{}.json", hash_to_hex(&stored.id)));
        // Strip the field to mimic a pre-edit_ops record, then re-read.
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw.as_object_mut().unwrap().remove("edit_ops").unwrap();
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let decoded = store.read_publish_intent(&stored.id).unwrap();
        assert_eq!(decoded.edit_ops, Vec::new());
        assert_eq!(decoded.id, stored.id);
        assert_eq!(publish_intent_id(&decoded), stored.id);
        // write_publish_intent of the decoded record converges on the same
        // id (empty ops are id-neutral).
        let again = store.write_publish_intent(&decoded).unwrap();
        assert_eq!(again.id, stored.id);
    }

    #[test]
    fn corrupt_or_foreign_records_fail_loudly() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp.path().join("store"));
        let prepared = intent("s1", &[1u8; 32]);
        let stored = store.write_publish_intent(&prepared).unwrap();
        let path = store
            .sessions_dir()
            .join(format!("{}{}", hash_to_hex(&stored.id), INTENT_SUFFIX));
        std::fs::write(&path, b"not json").unwrap();
        assert!(store.read_publish_intent(&stored.id).is_err());
        assert!(store.list_publish_intents().is_err());

        let mut forged = stored.clone();
        forged.tree = Hash([9u8; 32]);
        let body = serde_json::to_vec(&forged).unwrap();
        std::fs::write(&path, &body).unwrap();
        assert!(store.read_publish_intent(&stored.id).is_err());
    }

    #[test]
    fn directory_backend_records_take_no_pins() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let stored = store.write_publish_intent(&intent("s1", &[1u8; 32])).unwrap();
        assert!(!store.root().join(PINS_DIR).exists());
        assert_eq!(store.list_publish_intents().unwrap(), vec![stored.clone()]);
        assert!(store.delete_publish_intent(&stored.id).unwrap());
    }
}

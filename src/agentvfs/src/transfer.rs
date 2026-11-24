//! Verified filesystem commit transfer between independent stores.
//!
//! The canonical stream carries plaintext objects and their original index
//! keys. Compression is re-selected by the destination. Tree bodies are never
//! re-serialized, and chunked manifests retain their source identity even
//! when the destination uses a different manifest identity mode.
//!
//! Runtime-memory snapshot links are rejected explicitly: their records live
//! in a separate MemStore and are outside this filesystem closure protocol.
//! Agent-state links are copied only when they name one of the supported
//! filesystem object tags; other state representations fail loudly.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::commit::{decode_commit, COMMIT_TAG};
use crate::error::{CasError, Result};
use crate::hash::{object_hash, Hash};
use crate::object_store::{ObjectStore, CHUNK_SIZE};
use crate::tree_serialize::deserialize_tree_entries;
use crate::working_tree::EntryKind;

const STREAM_MAGIC: &[u8; 8] = b"AVCL0001";
const MAX_TAG_LEN: usize = 32;
const MAX_COMMIT_BODY_LEN: u64 = 16 * 1024 * 1024;
const MAX_METADATA_BODY_LEN: u64 = 64 * 1024 * 1024;
const MAX_MANIFEST_BODY_LEN: u64 = 16 * 1024 * 1024;
static NEXT_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);

type ObjectVisitor<'a> = dyn FnMut(&Hash, &[u8], &[u8]) -> Result<()> + 'a;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferStats {
    pub objects: u64,
    pub bytes: u64,
    pub objects_present: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchOutcome {
    pub commit: Hash,
    pub remote_ref: String,
    pub stats: TransferStats,
}

struct TransferPin {
    path: PathBuf,
    _file: std::fs::File,
}

impl TransferPin {
    fn acquire(store: &ObjectStore, id: &str, root: Option<&Hash>) -> Result<Vec<Self>> {
        fn acquire_layer(
            store: &ObjectStore,
            id: &str,
            root: Option<&Hash>,
            pins: &mut Vec<TransferPin>,
        ) -> Result<()> {
            if let Some(parent) = store.transfer_parent() {
                acquire_layer(parent, id, root, pins)?;
            }
            if let Some(file) = store.create_transfer_pin(id, root)? {
                pins.push(TransferPin {
                    path: store.root().join(crate::pack_store::PINS_DIR).join(id),
                    _file: file,
                });
            }
            Ok(())
        }

        let mut pins = Vec::new();
        acquire_layer(store, id, root, &mut pins)?;
        Ok(pins)
    }
}

impl TransferPin {
    #[cfg(test)]
    fn simulate_crash(mut pins: Vec<Self>) {
        for pin in &mut pins {
            pin._file = std::fs::File::open("/dev/null").unwrap();
        }
        std::mem::forget(pins);
    }
}

impl Drop for TransferPin {
    fn drop(&mut self) {
        let result = (|| -> std::io::Result<()> {
            let dirlock = std::fs::OpenOptions::new().read(true).write(true).open(
                self.path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("/"))
                    .join(crate::pack_store::PINS_LOCK_FILE),
            )?;
            dirlock.lock_shared()?;
            match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        })();
        if let Err(e) = result {
            eprintln!(
                "agentvfs: failed to remove transfer pin '{}': {e}; stale roots remain protected",
                self.path.display()
            );
        }
    }
}

fn transfer_id(suffix: &str) -> String {
    format!(
        "transfer-{}-{}-{suffix}",
        std::process::id(),
        NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed)
    )
}

fn validate_object_header(tag: &[u8], body_len: u64) -> Result<()> {
    if tag.is_empty() || tag.len() > MAX_TAG_LEN {
        return Err(CasError::InvalidInput(format!(
            "transfer object tag length {} is outside 1..={MAX_TAG_LEN}",
            tag.len()
        )));
    }
    let max = match tag {
        tag if tag == COMMIT_TAG => MAX_COMMIT_BODY_LEN,
        b"tree" | b"attrs" => MAX_METADATA_BODY_LEN,
        b"blob" | b"chunk" => CHUNK_SIZE as u64 + 16,
        b"bman" => MAX_MANIFEST_BODY_LEN,
        _ => {
            return Err(CasError::InvalidInput(format!(
                "unsupported transfer object tag {:?}",
                String::from_utf8_lossy(tag)
            )));
        }
    };
    if body_len > max {
        return Err(CasError::InvalidInput(format!(
            "transfer object body length {body_len} exceeds {max} for tag {:?}",
            String::from_utf8_lossy(tag)
        )));
    }
    Ok(())
}

fn validate_object(tag: &[u8], key: &Hash, body: &[u8]) -> Result<()> {
    validate_object_header(tag, body.len() as u64)?;
    if tag != b"bman" && object_hash(tag, body) != *key {
        return Err(CasError::Corrupt(format!(
            "transfer object hash mismatch for {key}"
        )));
    }
    Ok(())
}

fn verify_manifests(store: &ObjectStore, manifests: &BTreeSet<Hash>) -> Result<()> {
    for key in manifests {
        let body = store.read_object(b"bman", key)?;
        let view = store.open_blob(key)?;
        let chunks = view.chunks.ok_or_else(|| {
            CasError::Corrupt(format!("transfer manifest {key} has no chunk list"))
        })?;
        if *key == object_hash(b"bman", &body) {
            for chunk in chunks {
                store.chunk_len(&chunk)?;
            }
            continue;
        }
        let legacy = store.blob_hash_from_chunks(view.payload_size, &chunks)?;
        if *key != legacy {
            return Err(CasError::Corrupt(format!(
                "transfer manifest identity mismatch for {key}"
            )));
        }
    }
    Ok(())
}

fn visit_commit_closure(
    store: &ObjectStore,
    root: &Hash,
    visitor: &mut ObjectVisitor<'_>,
) -> Result<(TransferStats, BTreeSet<Hash>)> {
    if store.object_tag(root)?.as_slice() != COMMIT_TAG {
        return Err(CasError::InvalidInput(format!(
            "transfer root {root} is not a commit; migrate legacy tree refs before fetching"
        )));
    }
    let root_commit = store.read_commit(root)?;
    if root_commit.runtime_snapshot_ref.is_some() {
        return Err(CasError::InvalidInput(
            "filesystem transfer cannot preserve runtime_snapshot_ref; use filesystem-only commits or transfer the MemStore first".into(),
        ));
    }

    let mut stats = TransferStats::default();
    let mut seen = BTreeSet::new();
    let mut manifests = BTreeSet::new();
    let mut stack = vec![*root];
    while let Some(key) = stack.pop() {
        if !seen.insert(key) {
            continue;
        }
        let tag = store.object_tag(&key)?;
        let body = store.read_object(&tag, &key)?;
        validate_object(&tag, &key, &body)?;
        match tag.as_slice() {
            tag if tag == COMMIT_TAG => {
                let commit = decode_commit(&body)?;
                if let Some(runtime) = commit.runtime_snapshot_ref {
                    return Err(CasError::InvalidInput(format!(
                        "commit {key} has runtime_snapshot_ref {runtime}; filesystem transfer cannot preserve it"
                    )));
                }
                stack.push(commit.tree);
                stack.extend(commit.parents);
                if let Some(state) = commit.agent_state_ref {
                    if !state.is_zero() {
                        stack.push(state);
                    }
                }
            }
            b"tree" => {
                let entries = deserialize_tree_entries(&body)?;
                for (_, entry) in entries {
                    if let Some(attrs) = entry.attrs {
                        if !attrs.is_zero() {
                            stack.push(attrs);
                        }
                    }
                    match entry.kind {
                        EntryKind::Tree => {
                            if !entry.hash.is_zero() {
                                stack.push(entry.hash);
                            }
                        }
                        EntryKind::Deleted => {}
                        _ => {
                            if !entry.hash.is_zero() {
                                stack.push(entry.hash);
                            }
                        }
                    }
                }
            }
            b"bman" => {
                manifests.insert(key);
                let view = store.open_blob(&key)?;
                let chunks = view.chunks.ok_or_else(|| {
                    CasError::Corrupt(format!("transfer manifest {key} has no chunk list"))
                })?;
                stack.extend(chunks);
            }
            _ => {}
        }
        visitor(&key, &tag, &body)?;
        stats.objects = stats
            .objects
            .checked_add(1)
            .ok_or_else(|| CasError::InvalidInput("transfer object count overflow".into()))?;
        stats.bytes = stats
            .bytes
            .checked_add(body.len() as u64)
            .ok_or_else(|| CasError::InvalidInput("transfer byte count overflow".into()))?;
    }
    Ok((stats, manifests))
}

fn verify_destination(store: &ObjectStore, root: &Hash) -> Result<()> {
    let (_, manifests) = visit_commit_closure(store, root, &mut |_, _, _| Ok(()))?;
    verify_manifests(store, &manifests)
}

fn assert_expected_ref(
    store: &ObjectStore,
    remote_ref: &str,
    expected_old: Option<Hash>,
) -> Result<()> {
    if store.read_ref(remote_ref)? != expected_old {
        return Err(CasError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("fetch ref '{remote_ref}' does not match expected-old"),
        )));
    }
    Ok(())
}

fn publish_ref(
    store: &ObjectStore,
    root: &Hash,
    remote_ref: &str,
    expected_old: Option<Hash>,
) -> Result<()> {
    assert_expected_ref(store, remote_ref, expected_old)?;
    let pending: Vec<Hash> = store.pending_snapshot().into_iter().collect();
    store.fsync_pending(&pending)?;
    crate::retention::retain_ref_history(store, remote_ref, expected_old)?;
    if !store.compare_and_swap_ref(remote_ref, expected_old, root)? {
        return Err(CasError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("fetch ref '{remote_ref}' changed during closure transfer"),
        )));
    }
    Ok(())
}

/// Export one complete filesystem commit closure. The stream is self-contained
/// and ends with a terminator only after every object and manifest identity
/// has been verified.
pub fn export_commit_closure(
    source: &ObjectStore,
    root: &Hash,
    writer: &mut dyn Write,
) -> Result<TransferStats> {
    let _pins = TransferPin::acquire(source, &transfer_id("export"), Some(root))?;
    writer.write_all(STREAM_MAGIC)?;
    writer.write_all(&root.0)?;
    let (stats, manifests) = visit_commit_closure(source, root, &mut |key, tag, body| {
        writer.write_all(&(tag.len() as u8).to_le_bytes())?;
        writer.write_all(&key.0)?;
        writer.write_all(&(body.len() as u64).to_le_bytes())?;
        writer.write_all(tag)?;
        writer.write_all(body)?;
        Ok(())
    })?;
    verify_manifests(source, &manifests)?;
    writer.write_all(&0u8.to_le_bytes())?;
    writer.flush()?;
    Ok(stats)
}

/// Import a canonical stream, verify the complete destination closure, fsync
/// it, and only then atomically publish `remote_ref`.
pub fn import_commit_closure(
    destination: &ObjectStore,
    reader: &mut dyn Read,
    remote_ref: &str,
    expected_old: Option<Hash>,
) -> Result<FetchOutcome> {
    let mut magic = [0u8; STREAM_MAGIC.len()];
    reader.read_exact(&mut magic)?;
    if magic != STREAM_MAGIC[..] {
        return Err(CasError::InvalidInput(
            "invalid commit-closure stream magic".into(),
        ));
    }
    let mut root = [0u8; 32];
    reader.read_exact(&mut root)?;
    let root = Hash(root);
    assert_expected_ref(destination, remote_ref, expected_old)?;
    let _pins = TransferPin::acquire(destination, &transfer_id("import"), Some(&root))?;
    let mut stats = TransferStats::default();
    let mut seen = BTreeSet::new();
    let mut streamed_manifests = BTreeSet::new();
    loop {
        let mut tag_len = [0u8; 1];
        reader.read_exact(&mut tag_len)?;
        if tag_len[0] == 0 {
            break;
        }
        let tag_len = tag_len[0] as usize;
        if tag_len > MAX_TAG_LEN {
            return Err(CasError::InvalidInput(format!(
                "transfer object tag length {tag_len} exceeds {MAX_TAG_LEN}"
            )));
        }
        let mut key = [0u8; 32];
        reader.read_exact(&mut key)?;
        let key = Hash(key);
        let mut body_len = [0u8; 8];
        reader.read_exact(&mut body_len)?;
        let body_len = u64::from_le_bytes(body_len);
        let mut tag = vec![0u8; tag_len];
        reader.read_exact(&mut tag)?;
        validate_object_header(&tag, body_len)?;
        let mut body = vec![0u8; body_len as usize];
        reader.read_exact(&mut body)?;
        validate_object(&tag, &key, &body)?;
        if tag == b"bman" {
            streamed_manifests.insert(key);
        }
        if !seen.insert(key) {
            return Err(CasError::InvalidInput(format!(
                "duplicate transfer object {key}"
            )));
        }
        if destination.object_exists(&key) {
            stats.objects_present += 1;
        }
        destination.write_transfer_object_keyed(&tag, &body, &key)?;
        stats.objects += 1;
        stats.bytes = stats
            .bytes
            .checked_add(body_len)
            .ok_or_else(|| CasError::InvalidInput("transfer byte count overflow".into()))?;
    }
    let mut trailing = [0u8; 1];
    if reader.read(&mut trailing)? != 0 {
        return Err(CasError::InvalidInput(
            "trailing bytes after commit-closure terminator".into(),
        ));
    }
    verify_manifests(destination, &streamed_manifests)?;
    verify_destination(destination, &root)?;
    publish_ref(destination, &root, remote_ref, expected_old)?;
    Ok(FetchOutcome {
        commit: root,
        remote_ref: remote_ref.to_string(),
        stats,
    })
}

fn fetch_commit_with_source_pins(
    source: &ObjectStore,
    root: &Hash,
    destination: &ObjectStore,
    remote_ref: &str,
    expected_old: Option<Hash>,
) -> Result<FetchOutcome> {
    assert_expected_ref(destination, remote_ref, expected_old)?;
    let _destination_pins =
        TransferPin::acquire(destination, &transfer_id("destination"), Some(root))?;
    let mut objects_present = 0;
    let (mut stats, _) = visit_commit_closure(source, root, &mut |key, tag, body| {
        if destination.object_exists(key) {
            objects_present += 1;
        }
        destination.write_transfer_object_keyed(tag, body, key)
    })?;
    stats.objects_present = objects_present;
    verify_destination(destination, root)?;
    publish_ref(destination, root, remote_ref, expected_old)?;
    Ok(FetchOutcome {
        commit: *root,
        remote_ref: remote_ref.to_string(),
        stats,
    })
}

/// Copy a commit closure directly between stores, flattening source and
/// destination layers. Source and destination GC are refused until the remote
/// ref is published (or the operation fails and its partially copied objects
/// become unreachable). No whole-closure in-memory buffer is constructed.
pub fn fetch_commit(
    source: &ObjectStore,
    root: &Hash,
    destination: &ObjectStore,
    remote_ref: &str,
    expected_old: Option<Hash>,
) -> Result<FetchOutcome> {
    let _source_pins = TransferPin::acquire(source, &transfer_id("source"), Some(root))?;
    fetch_commit_with_source_pins(source, root, destination, remote_ref, expected_old)
}

/// Read a ref inside the source GC-exclusion window and fetch that exact
/// commit. A later source-head move does not alter the transferred history.
pub fn fetch_ref(
    source: &ObjectStore,
    source_ref: &str,
    destination: &ObjectStore,
    remote_ref: &str,
    expected_old: Option<Hash>,
) -> Result<FetchOutcome> {
    let _source_pins = TransferPin::acquire(source, &transfer_id("source"), None)?;
    let root = source.read_ref(source_ref)?.ok_or_else(|| {
        CasError::InvalidInput(format!("source ref '{source_ref}' does not exist"))
    })?;
    fetch_commit_with_source_pins(source, &root, destination, remote_ref, expected_old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::{write_attrs_block, AttrsBlock};
    use crate::commit::Commit;
    use crate::tree_serialize::serialize_working_tree_v2;
    use crate::working_tree::{Entry, WorkingTree};

    struct History {
        base: Hash,
        head: Hash,
        blob: Hash,
        attrs: Hash,
        content: Vec<u8>,
    }

    #[derive(Default)]
    struct FlushWitness {
        bytes: Vec<u8>,
        flushed: bool,
    }

    impl std::io::Write for FlushWitness {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushed = true;
            Ok(())
        }
    }

    fn pack_store(version: u8) -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("version"), format!("{version}\n")).unwrap();
        let store = ObjectStore::new_pack(&root);
        store.init_layout().unwrap();
        (dir, store)
    }

    fn dir_store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::new(&dir.path().join("store"));
        store.init_layout().unwrap();
        (dir, store)
    }

    fn history(store: &ObjectStore) -> History {
        let content: Vec<u8> = (0..CHUNK_SIZE * 2 + 137).map(|i| (i % 251) as u8).collect();
        let blob = store.write_blob(&content).unwrap();
        let attrs = write_attrs_block(
            store,
            &AttrsBlock {
                xattrs: vec![(b"user.transfer".to_vec(), b"closure".to_vec())],
                device: None,
                inode_id: Some(Hash([7; 32])),
            },
        )
        .unwrap();
        let wt = WorkingTree::new();
        wt.upsert(
            b"/dir",
            Entry {
                kind: EntryKind::Tree,
                hash: crate::hash::ZERO_HASH,
                mode: 0o40755,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        wt.upsert(
            b"/dir/file",
            Entry {
                kind: EntryKind::Blob,
                hash: blob,
                mode: 0o100640,
                uid: 10,
                gid: 20,
                attrs: Some(attrs),
            },
        );
        let root = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap();
        let base = store
            .write_commit(&Commit::new(root, Vec::new(), 11))
            .unwrap();
        wt.upsert(
            b"/child",
            Entry {
                kind: EntryKind::Blob,
                hash: store.write_blob(b"child").unwrap(),
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        let root = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap();
        let head = store
            .write_commit(&Commit::new(root, vec![base], 12))
            .unwrap();
        store.write_ref("main", &head).unwrap();
        History {
            base,
            head,
            blob,
            attrs,
            content,
        }
    }

    fn checkpoint(store: &ObjectStore) {
        let pending: Vec<Hash> = store.drain_pending().into_iter().collect();
        store.fsync_pending(&pending).unwrap();
    }

    #[test]
    fn fetch_preserves_hash_across_identity_and_encoding_modes() {
        for (source_version, destination_version) in [(3, 4), (4, 3), (5, 5)] {
            let (_source_dir, source) = pack_store(source_version);
            let (_destination_dir, destination) = pack_store(destination_version);
            let history = history(&source);
            let outcome = fetch_commit(
                &source,
                &history.head,
                &destination,
                "remotes/child/main",
                None,
            )
            .unwrap();
            assert_eq!(outcome.commit, history.head);
            assert_eq!(
                destination.read_ref("remotes/child/main").unwrap(),
                Some(history.head)
            );
            assert_eq!(
                destination.read_commit(&history.head).unwrap().parents,
                vec![history.base]
            );
            assert_eq!(
                destination.read_blob(&history.blob).unwrap(),
                history.content
            );
            assert!(destination.read_attrs(&history.attrs).is_ok());
            checkpoint(&destination);
            destination.gc(false).unwrap();
            assert_eq!(
                destination.read_blob(&history.blob).unwrap(),
                history.content
            );
        }

        let (_source_dir, source) = pack_store(3);
        let (_destination_dir, destination) = dir_store();
        let history = history(&source);
        fetch_commit(
            &source,
            &history.head,
            &destination,
            "remotes/child/main",
            None,
        )
        .unwrap();
        assert_eq!(
            destination.read_blob(&history.blob).unwrap(),
            history.content
        );
    }

    #[test]
    fn layered_destination_owns_fetched_objects_after_parent_gc() {
        let (_source_dir, source) = pack_store(5);
        let (_parent_dir, parent) = pack_store(5);
        let history = history(&source);
        fetch_commit(&source, &history.head, &parent, "seed", None).unwrap();
        parent.delete_ref("seed").unwrap();
        checkpoint(&parent);

        let child_dir = tempfile::tempdir().unwrap();
        let child = ObjectStore::new_pack_layered(
            &child_dir.path().join("child"),
            ObjectStore::new_pack_read_only(parent.root()).unwrap(),
        );
        child.init_layout().unwrap();
        fetch_commit(&source, &history.head, &child, "remotes/child/main", None).unwrap();
        assert!(child
            .list_index_entries()
            .unwrap()
            .iter()
            .any(|(hash, _, _)| *hash == history.head));
        drop(child);
        parent.gc(false).unwrap();
        assert!(parent.read_commit(&history.head).is_err());
        let child = ObjectStore::new_pack_layered(
            &child_dir.path().join("child"),
            ObjectStore::new_pack_read_only(parent.root()).unwrap(),
        );
        child.init_layout().unwrap();
        assert_eq!(
            child.read_commit(&history.head).unwrap().parents,
            vec![history.base]
        );
        assert_eq!(child.read_blob(&history.blob).unwrap(), history.content);
    }

    #[test]
    fn stream_roundtrip_is_idempotent_and_cas_checked() {
        let (_source_dir, source) = pack_store(5);
        let (_destination_dir, destination) = pack_store(4);
        let history = history(&source);
        let mut writer = FlushWitness::default();
        let exported = export_commit_closure(&source, &history.head, &mut writer).unwrap();
        assert!(writer.flushed);
        let stream = writer.bytes;
        let imported = import_commit_closure(
            &destination,
            &mut std::io::Cursor::new(&stream),
            "remotes/child/main",
            None,
        )
        .unwrap();
        assert_eq!(imported.stats.objects, exported.objects);
        assert_eq!(imported.stats.bytes, exported.bytes);
        assert_eq!(
            destination.read_blob(&history.blob).unwrap(),
            history.content
        );
        assert!(import_commit_closure(
            &destination,
            &mut std::io::Cursor::new(&stream),
            "remotes/child/main",
            None,
        )
        .is_err());
        let before = destination.list_index_entries().unwrap().len();
        let repeated = import_commit_closure(
            &destination,
            &mut std::io::Cursor::new(&stream),
            "remotes/child/main",
            Some(history.head),
        )
        .unwrap();
        assert_eq!(repeated.stats.objects_present, repeated.stats.objects);
        assert_eq!(destination.list_index_entries().unwrap().len(), before);
    }

    #[test]
    fn import_rejects_an_oversized_small_object_before_reading_its_body() {
        let (_source_dir, source) = pack_store(5);
        let (_destination_dir, destination) = pack_store(5);
        let history = history(&source);
        let mut stream = Vec::new();
        stream.extend_from_slice(STREAM_MAGIC);
        stream.extend_from_slice(&history.head.0);
        stream.push(4);
        stream.extend_from_slice(&history.blob.0);
        stream.extend_from_slice(&((CHUNK_SIZE + 17) as u64).to_le_bytes());
        stream.extend_from_slice(b"blob");
        let err = import_commit_closure(
            &destination,
            &mut std::io::Cursor::new(&stream),
            "remotes/child/main",
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
        assert_eq!(destination.read_ref("remotes/child/main").unwrap(), None);
    }

    #[test]
    fn import_rejects_an_unreferenced_manifest_with_a_bad_identity() {
        let (_source_dir, source) = pack_store(5);
        let (_destination_dir, destination) = pack_store(4);
        let history = history(&source);
        let mut stream = Vec::new();
        export_commit_closure(&source, &history.head, &mut stream).unwrap();
        stream.pop();
        let key = Hash([0x77; 32]);
        stream.push(4);
        stream.extend_from_slice(&key.0);
        stream.extend_from_slice(&16u64.to_le_bytes());
        stream.extend_from_slice(b"bman");
        stream.extend_from_slice(&[0u8; 16]);
        stream.push(0);
        assert!(import_commit_closure(
            &destination,
            &mut std::io::Cursor::new(&stream),
            "remotes/child/main",
            None,
        )
        .is_err());
        assert_eq!(destination.read_ref("remotes/child/main").unwrap(), None);
    }

    #[test]
    fn incomplete_stream_publishes_no_ref_and_gc_reclaims_partial_import() {
        let (_source_dir, source) = pack_store(3);
        let (_destination_dir, destination) = pack_store(4);
        let history = history(&source);
        let mut stream = Vec::new();
        export_commit_closure(&source, &history.head, &mut stream).unwrap();
        stream.pop();
        assert!(import_commit_closure(
            &destination,
            &mut std::io::Cursor::new(&stream),
            "remotes/child/main",
            None,
        )
        .is_err());
        assert_eq!(destination.read_ref("remotes/child/main").unwrap(), None);
        checkpoint(&destination);
        destination.gc(false).unwrap();
        assert!(destination.read_commit(&history.head).is_err());

        let mut stream = Vec::new();
        export_commit_closure(&source, &history.head, &mut stream).unwrap();
        let tag_len = stream[40] as usize;
        let body_offset = 40 + 1 + 32 + 8 + tag_len;
        stream[body_offset] ^= 1;
        assert!(import_commit_closure(
            &destination,
            &mut std::io::Cursor::new(&stream),
            "remotes/child/main",
            None,
        )
        .is_err());
        assert_eq!(destination.read_ref("remotes/child/main").unwrap(), None);
    }

    #[test]
    fn missing_source_object_publishes_no_ref() {
        let (_source_dir, source) = dir_store();
        let (_destination_dir, destination) = pack_store(5);
        let history = history(&source);
        std::fs::remove_file(source.object_path(&history.blob)).unwrap();
        assert!(fetch_commit(&source, &history.head, &destination, "child", None).is_err());
        assert_eq!(destination.read_ref("child").unwrap(), None);
    }

    #[test]
    fn runtime_links_fail_loudly() {
        let (_source_dir, source) = pack_store(5);
        let (_destination_dir, destination) = pack_store(5);
        let history = history(&source);
        let legacy_tree = source.read_commit(&history.head).unwrap().tree;
        source.write_ref("legacy", &legacy_tree).unwrap();
        let err = fetch_ref(&source, "legacy", &destination, "child", None).unwrap_err();
        assert!(err.to_string().contains("legacy tree"), "{err}");
        let mut commit = source.read_commit(&history.head).unwrap();
        commit.runtime_snapshot_ref = Some(Hash([9; 32]));
        let linked = source.write_commit(&commit).unwrap();
        assert!(fetch_commit(&source, &linked, &destination, "child", None).is_err());
        assert_eq!(destination.read_ref("child").unwrap(), None);
    }

    #[test]
    fn stale_layer_pins_do_not_name_missing_commits() {
        let (_parent_dir, parent) = pack_store(5);
        let history = history(&parent);
        checkpoint(&parent);
        let child_dir = tempfile::tempdir().unwrap();
        let child = ObjectStore::new_pack_layered(
            &child_dir.path().join("child"),
            ObjectStore::new_pack_read_only(parent.root()).unwrap(),
        );
        child.init_layout().unwrap();
        let tree = parent.read_commit(&history.head).unwrap().tree;
        let child_head = child
            .write_commit(&Commit::new(tree, vec![history.head], 99))
            .unwrap();
        assert!(!parent.object_exists(&child_head));
        let pins = TransferPin::acquire(&child, "stale-nonresident", Some(&child_head)).unwrap();
        TransferPin::simulate_crash(pins);
        parent.gc(false).unwrap();
        assert_eq!(parent.read_ref("main").unwrap(), Some(history.head));
    }

    #[test]
    fn live_transfer_pins_refuse_gc_and_are_removed_on_drop() {
        let (_source_dir, source) = pack_store(5);
        let history = history(&source);
        checkpoint(&source);
        let pins = TransferPin::acquire(&source, "transfer-test-pin", Some(&history.head)).unwrap();
        assert!(source.gc(false).is_err());
        assert!(source.root().join("pins/transfer-test-pin").exists());
        drop(pins);
        assert!(!source.root().join("pins/transfer-test-pin").exists());
        source.gc(false).unwrap();
        assert_eq!(
            source.read_commit(&history.head).unwrap().parents,
            vec![history.base]
        );

        let child_path = source.root().join("child");
        let child = ObjectStore::new_pack_layered(
            &child_path,
            ObjectStore::new_pack_read_only(source.root()).unwrap(),
        );
        child.init_layout().unwrap();
        let pins = TransferPin::acquire(&child, "transfer-layer-pin", Some(&history.head)).unwrap();
        assert!(source.gc(false).is_err());
        drop(pins);
        assert!(!source.root().join("pins/transfer-layer-pin").exists());
        source.gc(false).unwrap();
    }
}

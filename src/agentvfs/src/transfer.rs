//! Verified filesystem commit transfer between independent stores.
//!
//! The canonical stream carries plaintext objects and their original index
//! keys. Compression is re-selected by the destination. Tree bodies are never
//! re-serialized, and chunked manifests retain their source identity even
//! when the destination uses a different manifest identity mode.
//!
//! Runtime-memory snapshot links are handled per `ClosureMode`: the default
//! `FsOnly` mode rejects them loudly (their records live in a separate
//! MemStore and a filesystem-only protocol cannot preserve them — a runtime
//! link is never silently stripped), while `IncludeRuntime` collects every
//! ancestor commit's runtime ref without ever treating the manifest hash as
//! a filesystem object. Agent-state links are copied only when they name one
//! of the supported filesystem object tags; other state representations
//! fail loudly.
//!
//! AVPA artifacts wrap the same canonical records in a deterministic indexed
//! envelope for direct-HTTP or Dragonfly-proxy Range fetch. The destination
//! computes the missing set locally, verifies every object and the complete
//! closure, and publishes refs only after fsync and expected-old checks.
//!
//! AVPB bundles (AVPB0001) compose two AVPA sections — the filesystem
//! closure artifact and an identity-preserving memory-closure artifact —
//! under one small, checksummed header, so a runtime-linked commit and the
//! complete memory it names move together over the same Range-transport
//! discipline: thin skip-existing, coalesced ranges, per-record hash
//! verification, a full destination FS+Mem closure verification, and the
//! memory commit (fsync) strictly before the ref CAS.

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

/// How a commit closure treats runtime-memory snapshot links. `FsOnly` is
/// the historical, default behavior: any runtime link anywhere in the
/// closure is a loud refusal, never a silent strip. `IncludeRuntime`
/// collects every ancestor commit's runtime ref (an mman hash in the
/// MemStore's own identity space) so a transfer can carry the memory
/// closure alongside the filesystem one — the manifest hash is never
/// pushed onto the filesystem object walk, and never mistaken for one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClosureMode {
    #[default]
    FsOnly,
    IncludeRuntime,
}

/// What one commit-closure walk produced: the object accounting, the
/// chunked-manifest identities, the distinct runtime refs (empty under
/// `FsOnly`), and the (commit tree, mman) anchor pairs the runtime links
/// pin.
#[derive(Debug, Default)]
struct ClosureWalk {
    stats: TransferStats,
    manifests: BTreeSet<Hash>,
    runtime_refs: BTreeSet<Hash>,
    runtime_anchors: BTreeSet<(Hash, Hash)>,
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
    mode: ClosureMode,
    visitor: &mut ObjectVisitor<'_>,
) -> Result<ClosureWalk> {
    if store.object_tag(root)?.as_slice() != COMMIT_TAG {
        return Err(CasError::InvalidInput(format!(
            "transfer root {root} is not a commit; migrate legacy tree refs before fetching"
        )));
    }
    let root_commit = store.read_commit(root)?;
    if mode == ClosureMode::FsOnly && root_commit.runtime_snapshot_ref.is_some() {
        return Err(CasError::InvalidInput(
            "filesystem transfer cannot preserve runtime_snapshot_ref; use filesystem-only commits or transfer the MemStore first".into(),
        ));
    }

    let mut walk = ClosureWalk::default();
    let mut seen = BTreeSet::new();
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
                match (commit.runtime_snapshot_ref, mode) {
                    (Some(runtime), ClosureMode::FsOnly) => {
                        return Err(CasError::InvalidInput(format!(
                            "commit {key} has runtime_snapshot_ref {runtime}; filesystem transfer cannot preserve it"
                        )));
                    }
                    (Some(runtime), ClosureMode::IncludeRuntime) => {
                        walk.runtime_refs.insert(runtime);
                        walk.runtime_anchors.insert((commit.tree, runtime));
                    }
                    (None, _) => {}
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
                walk.manifests.insert(key);
                let view = store.open_blob(&key)?;
                let chunks = view.chunks.ok_or_else(|| {
                    CasError::Corrupt(format!("transfer manifest {key} has no chunk list"))
                })?;
                stack.extend(chunks);
            }
            _ => {}
        }
        visitor(&key, &tag, &body)?;
        walk.stats.objects = walk
            .stats
            .objects
            .checked_add(1)
            .ok_or_else(|| CasError::InvalidInput("transfer object count overflow".into()))?;
        walk.stats.bytes = walk
            .stats
            .bytes
            .checked_add(body.len() as u64)
            .ok_or_else(|| CasError::InvalidInput("transfer byte count overflow".into()))?;
    }
    Ok(walk)
}

pub fn commit_closure_has_runtime(store: &ObjectStore, root: &Hash) -> Result<bool> {
    let walk = visit_commit_closure(store, root, ClosureMode::IncludeRuntime, &mut |_, _, _| Ok(()))?;
    Ok(!walk.runtime_refs.is_empty())
}

fn verify_destination(store: &ObjectStore, root: &Hash, mode: ClosureMode) -> Result<ClosureWalk> {
    let walk = visit_commit_closure(store, root, mode, &mut |_, _, _| Ok(()))?;
    verify_manifests(store, &walk.manifests)?;
    Ok(walk)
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
    let walk = visit_commit_closure(source, root, ClosureMode::FsOnly, &mut |key, tag, body| {
        writer.write_all(&(tag.len() as u8).to_le_bytes())?;
        writer.write_all(&key.0)?;
        writer.write_all(&(body.len() as u64).to_le_bytes())?;
        writer.write_all(tag)?;
        writer.write_all(body)?;
        Ok(())
    })?;
    verify_manifests(source, &walk.manifests)?;
    writer.write_all(&0u8.to_le_bytes())?;
    writer.flush()?;
    Ok(walk.stats)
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
    verify_destination(destination, &root, ClosureMode::FsOnly)?;
    publish_ref(destination, &root, remote_ref, expected_old)?;
    Ok(FetchOutcome {
        commit: root,
        remote_ref: remote_ref.to_string(),
        stats,
    })
}

pub struct FileArtifactSource {
    file: std::fs::File,
    len: u64,
}

impl FileArtifactSource {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

impl crate::memsnap::RangeSource for FileArtifactSource {
    fn get_all(&self, _path: &str) -> Result<Vec<u8>> {
        let len = usize::try_from(self.len).map_err(|_| {
            CasError::InvalidInput("artifact is too large for this platform".into())
        })?;
        let mut bytes = vec![0u8; len];
        std::os::unix::fs::FileExt::read_exact_at(&self.file, &mut bytes, 0)?;
        Ok(bytes)
    }

    fn get_range(&self, _path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| CasError::InvalidInput("artifact range overflow".into()))?;
        if end > self.len {
            return Err(CasError::Corrupt(format!(
                "artifact range {offset}..{end} exceeds file length {}",
                self.len
            )));
        }
        let len = usize::try_from(len)
            .map_err(|_| CasError::InvalidInput("artifact range is too large".into()))?;
        let mut bytes = vec![0u8; len];
        std::os::unix::fs::FileExt::read_exact_at(&self.file, &mut bytes, offset)?;
        Ok(bytes)
    }
}

#[derive(Clone, Debug, Default)]
pub struct HttpArtifactSource {
    pub base: String,
    pub proxy: Option<String>,
    pub token: Option<String>,
    pub task_id: Option<String>,
    pub scheduling_policy: Option<String>,
}

impl HttpArtifactSource {
    fn curl(&self, path: &str, range: Option<(u64, u64)>) -> Result<Vec<u8>> {
        let url = if path.is_empty() {
            self.base.trim_end_matches('/').to_string()
        } else {
            format!("{}/{}", self.base.trim_end_matches('/'), path)
        };
        let mut cmd = std::process::Command::new("curl");
        cmd.arg("-sfS")
            .arg("--max-time")
            .arg("300")
            .arg("--config")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(proxy) = &self.proxy {
            cmd.arg("--proxy").arg(proxy);
        } else {
            cmd.arg("--noproxy").arg("*");
        }
        if let Some((offset, len)) = range {
            if len == 0 {
                return Err(CasError::InvalidInput(format!(
                    "artifact range fetch {url}: zero-length range"
                )));
            }
            let end = offset.checked_add(len - 1).ok_or_else(|| {
                CasError::InvalidInput(format!("artifact range end overflows u64: {url}"))
            })?;
            cmd.arg("-r")
                .arg(format!("{offset}-{end}"))
                .arg("--max-filesize")
                .arg(len.to_string());
        }
        cmd.arg(&url);
        let mut child = cmd
            .spawn()
            .map_err(|error| CasError::InvalidInput(format!("curl: {error}")))?;
        let mut config = String::new();
        for (name, value) in [
            ("X-AgentVFS-Token", self.token.as_ref()),
            (
                "X-Dragonfly-Content-For-Calculating-Task-ID",
                self.task_id.as_ref(),
            ),
            (
                "X-Dragonfly-Scheduling-Policy",
                self.scheduling_policy.as_ref(),
            ),
        ] {
            if let Some(value) = value {
                if !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
                    return Err(CasError::InvalidInput(format!(
                        "HTTP header {name} contains a non-printable character"
                    )));
                }
                let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
                config.push_str(&format!("header = \"{name}: {escaped}\"\n"));
            }
        }
        child
            .stdin
            .take()
            .expect("curl stdin")
            .write_all(config.as_bytes())?;
        let output = child
            .wait_with_output()
            .map_err(|error| CasError::InvalidInput(format!("curl: {error}")))?;
        if !output.status.success() {
            return Err(CasError::Missing(format!(
                "curl {url}: exit {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        if let Some((_, len)) = range {
            if output.stdout.len() as u64 != len {
                return Err(CasError::Corrupt(format!(
                    "artifact range {url} returned {} bytes, expected {len}",
                    output.stdout.len()
                )));
            }
        }
        Ok(output.stdout)
    }
}

impl crate::memsnap::RangeSource for HttpArtifactSource {
    fn get_all(&self, path: &str) -> Result<Vec<u8>> {
        self.curl(path, None)
    }

    fn get_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.curl(path, Some((offset, len)))
    }
}

const ARTIFACT_MAGIC: &[u8; 8] = b"AVPA0001";
const ARTIFACT_HEADER_LEN: u64 = 96;
const ARTIFACT_INDEX_ENTRY_LEN: u64 = 81;
const MAX_ARTIFACT_OBJECTS: u64 = 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactExportOutcome {
    pub commit: Hash,
    pub stats: TransferStats,
    pub artifact_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactFetchOutcome {
    pub transfer: FetchOutcome,
    pub bytes_fetched: u64,
    pub ranges_fetched: u64,
}

/// Which half of an AVPB bundle an AVPA section carries: the filesystem
/// closure (FS object tags only) or the memory closure (`mman`/`mtail`/
/// `chunk` records with their own size bounds). The section layout is
/// identical; only the header tag validation and the root-tag pin differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArtifactSection {
    Fs,
    Mem,
}

/// The per-tag body-length bound an artifact index entry may claim, before
/// any record body is fetched. `ArtifactSection::Fs` is the historical FS
/// table; `ArtifactSection::Mem` accepts exactly the memory-closure tags,
/// each bounded by the same wire caps the memsnap fetch paths use
/// (`FETCH_RECORD_WIRE_MAX` covers a legal dense mman at any realistic
/// guest size and a legal vmstate mtail with 4× headroom over the
/// Firecracker deserialization bound).
fn validate_section_object_header(
    tag: &[u8],
    body_len: u64,
    section: ArtifactSection,
) -> Result<()> {
    if tag.is_empty() || tag.len() > MAX_TAG_LEN {
        return Err(CasError::InvalidInput(format!(
            "transfer object tag length {} is outside 1..={MAX_TAG_LEN}",
            tag.len()
        )));
    }
    let max = match (section, tag) {
        (_, tag) if tag == COMMIT_TAG => MAX_COMMIT_BODY_LEN,
        (ArtifactSection::Fs, b"tree" | b"attrs") => MAX_METADATA_BODY_LEN,
        (ArtifactSection::Fs, b"blob" | b"chunk") => CHUNK_SIZE as u64 + 16,
        (ArtifactSection::Fs, b"bman") => MAX_MANIFEST_BODY_LEN,
        // The mem chunk's body is the fixed 4 KiB page record; a longer
        // claim is refused before the range fetch shapes a request.
        (ArtifactSection::Mem, b"chunk") => crate::memsnap::PAGE_SIZE + 16,
        (ArtifactSection::Mem, b"mman" | b"mtail") => crate::memsnap::FETCH_RECORD_WIRE_MAX,
        _ => {
            return Err(CasError::InvalidInput(format!(
                "unsupported transfer object tag {:?} for this artifact section",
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

#[derive(Clone, Copy, Debug)]
struct ArtifactFetchOptions {
    min_run_bytes: u64,
    require_fast_forward: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArtifactEntry {
    key: Hash,
    tag: Vec<u8>,
    record_offset: u64,
    record_len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArtifactIndex {
    root: Hash,
    entries: Vec<ArtifactEntry>,
    total_len: u64,
}

/// The range half of `crate::memsnap::RangeSource`, narrowed for the
/// section reader (a bundle section never needs whole-file reads).
trait RangeReader {
    fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>>;
}

impl<T: crate::memsnap::RangeSource + ?Sized> RangeReader for T {
    fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        crate::memsnap::RangeSource::get_range(self, path, offset, len)
    }
}

/// A window on one section of a larger range-addressable file: every
/// offset is rebased, so the existing AVPA index/record logic reads a
/// bundle section exactly as it reads a standalone artifact.
struct SectionReader<'a> {
    inner: &'a dyn RangeReader,
    base: u64,
}

impl RangeReader for SectionReader<'_> {
    fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let offset = self
            .base
            .checked_add(offset)
            .ok_or_else(|| CasError::InvalidInput("artifact section offset overflow".into()))?;
        self.inner.read_range(path, offset, len)
    }
}

/// A `&dyn RangeSource` viewed as a `RangeReader` (trait-object upcasting
/// through the blanket impl is not a coercion the compiler applies here).
struct SourceReader<'a> {
    inner: &'a dyn crate::memsnap::RangeSource,
}

impl RangeReader for SourceReader<'_> {
    fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.inner.get_range(path, offset, len)
    }
}

/// Where fetched records land. `contains` drives the thin skip-existing
/// decision; `admit` is the per-store validation + adoption point.
trait RecordSink {
    fn contains(&self, key: &Hash) -> bool;
    fn admit(&mut self, tag: &[u8], key: &Hash, body: &[u8]) -> Result<()>;
    fn commit(&mut self) -> Result<()>;
}

struct FsObjectSink<'a> {
    store: &'a ObjectStore,
}

impl RecordSink for FsObjectSink<'_> {
    fn contains(&self, key: &Hash) -> bool {
        self.store.object_exists(key)
    }

    fn admit(&mut self, tag: &[u8], key: &Hash, body: &[u8]) -> Result<()> {
        validate_object(tag, key, body)?;
        self.store.write_transfer_object_keyed(tag, body, key)
    }

    fn commit(&mut self) -> Result<()> {
        let pending = self.store.pending_snapshot().into_iter().collect::<Vec<_>>();
        self.store.fsync_pending(&pending)
    }
}

/// Adopts memory-closure records into a MemStore: tag whitelist, per-record
/// shape checks (the mman/mtail/chunk bodies must be exactly what the
/// memsnap codecs produce), and identity re-hash before the dedup-safe
/// store append. Identity is preserved — the destination's record hashes
/// equal the source's, byte for byte.
struct MemRecordSink<'a> {
    store: &'a mut crate::pack_store::MemStore,
}

impl MemRecordSink<'_> {
    fn validate(tag: &[u8], key: &Hash, body: &[u8]) -> Result<()> {
        if !crate::memsnap::is_mem_closure_tag(tag) {
            return Err(CasError::InvalidInput(format!(
                "bundle memory record {} carries tag '{}' outside the closure whitelist",
                key,
                String::from_utf8_lossy(tag)
            )));
        }
        if tag == crate::memsnap::CHUNK_TAG {
            let valid = body.len() == 8 + crate::memsnap::PAGE_SIZE as usize
                && u64::from_le_bytes(body[..8].try_into().expect("fixed u64"))
                    == crate::memsnap::PAGE_SIZE;
            if !valid {
                return Err(CasError::Corrupt(format!(
                    "bundle memory chunk {} is not one page record",
                    key
                )));
            }
        }
        if tag == crate::memsnap::MTAIL_TAG {
            let valid = body.len() >= 8
                && u64::from_le_bytes(body[..8].try_into().expect("fixed u64")) as usize
                    == body.len() - 8;
            if !valid {
                return Err(CasError::Corrupt(format!(
                    "bundle memory tail {} has a mismatched length prefix",
                    key
                )));
            }
        }
        if object_hash(tag, body) != *key {
            return Err(CasError::Corrupt(format!(
                "bundle memory record {} hash mismatch",
                key
            )));
        }
        Ok(())
    }
}

impl RecordSink for MemRecordSink<'_> {
    fn contains(&self, key: &Hash) -> bool {
        self.store.contains(key)
    }

    fn admit(&mut self, tag: &[u8], key: &Hash, body: &[u8]) -> Result<()> {
        Self::validate(tag, key, body)?;
        self.store.write_record(tag, body)?;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.store.commit()
    }
}

fn artifact_record_len(tag_len: usize, body_len: u64) -> Result<u64> {
    (1u64 + 32 + 8)
        .checked_add(tag_len as u64)
        .and_then(|value| value.checked_add(body_len))
        .ok_or_else(|| CasError::InvalidInput("artifact record length overflow".into()))
}

fn put_u64(output: &mut Vec<u8>, value: u64) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn get_u64(input: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(
        input[offset..offset + 8]
            .try_into()
            .expect("fixed u64 field"),
    )
}

/// Export a deterministic, range-addressable filesystem commit artifact.
/// Object records use the canonical AVCL encoding; the prefix makes each
/// record independently fetchable without changing the object identities.
/// Runtime links are refused (`ClosureMode::FsOnly`): a standalone AVPA
/// carries no memory closure, so exporting one from a runtime-linked
/// history would silently strip the link.
pub fn export_commit_artifact(
    source: &ObjectStore,
    root: &Hash,
    writer: &mut dyn Write,
) -> Result<ArtifactExportOutcome> {
    export_commit_artifact_mode(source, root, ClosureMode::FsOnly, writer)
        .map(|(outcome, _)| outcome)
}

/// `export_commit_artifact` with an explicit closure mode. Under
/// `IncludeRuntime` the walk collects (but never dereferences in the
/// filesystem store) every ancestor commit's runtime ref; they are
/// returned for the bundle's memory section. The artifact bytes are
/// identical for both modes — the FS closure is the same set.
fn export_commit_artifact_mode(
    source: &ObjectStore,
    root: &Hash,
    mode: ClosureMode,
    writer: &mut dyn Write,
) -> Result<(ArtifactExportOutcome, BTreeSet<Hash>)> {
    let _pins = TransferPin::acquire(source, &transfer_id("artifact-export"), Some(root))?;
    let mut exported = Vec::new();
    let walk = visit_commit_closure(source, root, mode, &mut |key, tag, body| {
        if exported.len() as u64 >= MAX_ARTIFACT_OBJECTS {
            return Err(CasError::InvalidInput(format!(
                "artifact exceeds the {MAX_ARTIFACT_OBJECTS}-object limit"
            )));
        }
        exported.push((*key, tag.to_vec(), body.len() as u64));
        Ok(())
    })?;
    verify_manifests(source, &walk.manifests)?;

    let count = exported.len() as u64;
    let index_len = count
        .checked_mul(ARTIFACT_INDEX_ENTRY_LEN)
        .ok_or_else(|| CasError::InvalidInput("artifact index length overflow".into()))?;
    let data_start = ARTIFACT_HEADER_LEN
        .checked_add(index_len)
        .ok_or_else(|| CasError::InvalidInput("artifact data offset overflow".into()))?;
    let mut index = Vec::with_capacity(index_len as usize);
    let mut offset = data_start;
    let mut expected = Vec::with_capacity(exported.len());
    for (key, tag, body_len) in exported {
        let record_len = artifact_record_len(tag.len(), body_len)?;
        index.extend_from_slice(&key.0);
        index.push(tag.len() as u8);
        index.extend_from_slice(&tag);
        index.resize(index.len() + (MAX_TAG_LEN - tag.len()), 0);
        put_u64(&mut index, offset);
        put_u64(&mut index, record_len);
        expected.push((key, tag, body_len, offset));
        offset = offset
            .checked_add(record_len)
            .ok_or_else(|| CasError::InvalidInput("artifact length overflow".into()))?;
    }
    let index_hash = blake3::hash(&index);

    writer.write_all(ARTIFACT_MAGIC)?;
    writer.write_all(&root.0)?;
    writer.write_all(&count.to_le_bytes())?;
    writer.write_all(&index_len.to_le_bytes())?;
    writer.write_all(index_hash.as_bytes())?;
    writer.write_all(&offset.to_le_bytes())?;
    writer.write_all(&index)?;

    let mut position = 0usize;
    let mut write_offset = data_start;
    visit_commit_closure(source, root, mode, &mut |key, tag, body| {
        let (expected_key, expected_tag, expected_len, expected_offset) = &expected[position];
        if expected_key != key
            || expected_tag.as_slice() != tag
            || *expected_len != body.len() as u64
            || *expected_offset != write_offset
        {
            return Err(CasError::Corrupt(
                "source object changed while exporting an immutable artifact".into(),
            ));
        }
        position += 1;
        write_offset += artifact_record_len(tag.len(), body.len() as u64)?;
        writer.write_all(&(tag.len() as u8).to_le_bytes())?;
        writer.write_all(&key.0)?;
        writer.write_all(&(body.len() as u64).to_le_bytes())?;
        writer.write_all(tag)?;
        writer.write_all(body)?;
        Ok(())
    })?;
    writer.flush()?;
    Ok((
        ArtifactExportOutcome {
            commit: *root,
            stats: walk.stats,
            artifact_bytes: offset,
        },
        walk.runtime_refs,
    ))
}

/// Read one artifact section's index over `reader` (a standalone artifact
/// reader, or a bundle's `SectionReader` window). `expected_root` must
/// match the header's root and must appear in the index; for the FS
/// section it must additionally name a commit object. Section kind drives
/// the per-tag body bound and tag whitelist checked at index time, before
/// any record body is fetched. All geometry is checked before trust.
fn read_artifact_index_at(
    reader: &dyn RangeReader,
    path: &str,
    expected_root: &Hash,
    section: ArtifactSection,
) -> Result<(ArtifactIndex, u64)> {
    let header = reader.read_range(path, 0, ARTIFACT_HEADER_LEN)?;
    if header.len() != ARTIFACT_HEADER_LEN as usize || &header[..8] != ARTIFACT_MAGIC {
        return Err(CasError::InvalidInput(
            "invalid commit artifact header".into(),
        ));
    }
    let root = Hash(header[8..40].try_into().expect("artifact root"));
    if root != *expected_root {
        return Err(CasError::InvalidInput(format!(
            "artifact root {root} does not match requested commit {expected_root}"
        )));
    }
    let count = get_u64(&header, 40);
    let index_len = get_u64(&header, 48);
    if count == 0 || count > MAX_ARTIFACT_OBJECTS {
        return Err(CasError::InvalidInput(format!(
            "artifact object count {count} is outside 1..={MAX_ARTIFACT_OBJECTS}"
        )));
    }
    let expected_index_len = count
        .checked_mul(ARTIFACT_INDEX_ENTRY_LEN)
        .ok_or_else(|| CasError::InvalidInput("artifact index length overflow".into()))?;
    if index_len != expected_index_len {
        return Err(CasError::InvalidInput(
            "artifact index length does not match its object count".into(),
        ));
    }
    let total_len = get_u64(&header, 88);
    let data_start = ARTIFACT_HEADER_LEN + index_len;
    if total_len < data_start {
        return Err(CasError::InvalidInput(
            "artifact total length precedes its object data".into(),
        ));
    }
    let index_bytes = reader.read_range(path, ARTIFACT_HEADER_LEN, index_len)?;
    if index_bytes.len() != index_len as usize
        || blake3::hash(&index_bytes).as_bytes() != &header[56..88]
    {
        return Err(CasError::Corrupt(
            "artifact index hash or length mismatch".into(),
        ));
    }

    let mut entries = Vec::with_capacity(count as usize);
    let mut seen = BTreeSet::new();
    let mut expected_offset = data_start;
    let mut root_seen = false;
    for raw in index_bytes.chunks_exact(ARTIFACT_INDEX_ENTRY_LEN as usize) {
        let key = Hash(raw[..32].try_into().expect("artifact index key"));
        let tag_len = raw[32] as usize;
        if !(1..=MAX_TAG_LEN).contains(&tag_len)
            || raw[33 + tag_len..33 + MAX_TAG_LEN]
                .iter()
                .any(|byte| *byte != 0)
        {
            return Err(CasError::InvalidInput(
                "artifact index contains a non-canonical object tag".into(),
            ));
        }
        let tag = raw[33..33 + tag_len].to_vec();
        let record_offset = get_u64(raw, 65);
        let record_len = get_u64(raw, 73);
        if record_offset != expected_offset || record_len < 1 + 32 + 8 + tag_len as u64 {
            return Err(CasError::InvalidInput(
                "artifact index has a gap, overlap, or invalid record length".into(),
            ));
        }
        let body_len = record_len - (1 + 32 + 8 + tag_len as u64);
        validate_section_object_header(&tag, body_len, section)?;
        if !seen.insert(key) {
            return Err(CasError::InvalidInput(format!(
                "duplicate artifact object {key}"
            )));
        }
        if key == root {
            if section == ArtifactSection::Fs && tag != COMMIT_TAG {
                return Err(CasError::InvalidInput(
                    "artifact root does not name a commit object".into(),
                ));
            }
            root_seen = true;
        }
        expected_offset = expected_offset
            .checked_add(record_len)
            .ok_or_else(|| CasError::InvalidInput("artifact length overflow".into()))?;
        entries.push(ArtifactEntry {
            key,
            tag,
            record_offset,
            record_len,
        });
    }
    if !root_seen || expected_offset != total_len {
        return Err(CasError::InvalidInput(
            "artifact is missing its root or has an inconsistent total length".into(),
        ));
    }
    Ok((
        ArtifactIndex {
            root,
            entries,
            total_len,
        },
        ARTIFACT_HEADER_LEN + index_len,
    ))
}

/// Parse one artifact record's framing against its index entry. Returns
/// the (tag, body) slices; per-store validation is the sink's job.
fn parse_artifact_record<'a>(
    entry: &ArtifactEntry,
    bytes: &'a [u8],
) -> Result<(&'a [u8], &'a [u8])> {
    if bytes.len() as u64 != entry.record_len || bytes.is_empty() {
        return Err(CasError::Corrupt(format!(
            "artifact record {} has an invalid length",
            entry.key
        )));
    }
    let tag_len = bytes[0] as usize;
    if tag_len != entry.tag.len() || bytes.len() < 1 + 32 + 8 + tag_len {
        return Err(CasError::Corrupt(format!(
            "artifact record {} has an invalid tag",
            entry.key
        )));
    }
    let key = Hash(bytes[1..33].try_into().expect("artifact record key"));
    let body_len = get_u64(bytes, 33);
    let tag = &bytes[41..41 + tag_len];
    let body = &bytes[41 + tag_len..];
    if key != entry.key || tag != entry.tag || body.len() as u64 != body_len {
        return Err(CasError::Corrupt(format!(
            "artifact record {} does not match its index",
            entry.key
        )));
    }
    Ok((tag, body))
}

/// What one section's record fetch moved: the object accounting, the data
/// bytes pulled, and the number of coalesced range GETs.
#[derive(Debug, Default)]
struct SectionFetch {
    stats: TransferStats,
    bytes_fetched: u64,
    ranges_fetched: u64,
}

/// Fetch only the section's missing records over `reader`. Records the
/// sink already holds are skipped (thin); consecutive missing records are
/// coalesced into one range GET until `min_run_bytes` is reached. Every
/// admitted record is framing-checked against the index and validated by
/// the sink before adoption; completed ranges are durable when this
/// returns, so a transport failure resumes at object/run granularity.
fn fetch_section_records(
    reader: &dyn RangeReader,
    path: &str,
    index: &ArtifactIndex,
    sink: &mut dyn RecordSink,
    min_run_bytes: u64,
) -> Result<SectionFetch> {
    let mut out = SectionFetch::default();
    let mut position = 0usize;
    while position < index.entries.len() {
        if sink.contains(&index.entries[position].key) {
            out.stats.objects_present += 1;
            position += 1;
            continue;
        }
        let start = position;
        let start_offset = index.entries[start].record_offset;
        let mut end = start + 1;
        let mut span = index.entries[start].record_len;
        while span < min_run_bytes && end < index.entries.len() {
            span = span
                .checked_add(index.entries[end].record_len)
                .ok_or_else(|| CasError::InvalidInput("artifact range length overflow".into()))?;
            end += 1;
        }
        let bytes = reader.read_range(path, start_offset, span)?;
        if bytes.len() as u64 != span {
            return Err(CasError::Corrupt(format!(
                "artifact range returned {} bytes, expected {span}",
                bytes.len()
            )));
        }
        out.bytes_fetched = out
            .bytes_fetched
            .checked_add(span)
            .ok_or_else(|| CasError::InvalidInput("artifact fetch byte count overflow".into()))?;
        out.ranges_fetched += 1;
        let mut record_start = 0usize;
        for entry in &index.entries[start..end] {
            let record_end = record_start + entry.record_len as usize;
            let (tag, body) = parse_artifact_record(entry, &bytes[record_start..record_end])?;
            record_start = record_end;
            if sink.contains(&entry.key) {
                out.stats.objects_present += 1;
                continue;
            }
            sink.admit(tag, &entry.key, body)?;
            out.stats.objects += 1;
            out.stats.bytes = out
                .stats
                .bytes
                .checked_add(body.len() as u64)
                .ok_or_else(|| CasError::InvalidInput("transfer byte count overflow".into()))?;
        }
        sink.commit()?;
        position = end;
    }
    Ok(out)
}

/// Fetch only missing objects from an immutable artifact. Completed ranges
/// are durable before this returns, so retrying after a transport failure
/// resumes at object/run granularity rather than replaying the whole closure.
pub fn fetch_commit_artifact(
    destination: &ObjectStore,
    source: &dyn crate::memsnap::RangeSource,
    path: &str,
    root: &Hash,
    remote_ref: &str,
    expected_old: Option<Hash>,
    min_run_bytes: u64,
) -> Result<ArtifactFetchOutcome> {
    fetch_commit_artifact_impl(
        destination,
        source,
        path,
        root,
        remote_ref,
        expected_old,
        ArtifactFetchOptions {
            min_run_bytes,
            require_fast_forward: false,
        },
    )
}

pub fn push_commit_artifact(
    destination: &ObjectStore,
    source: &dyn crate::memsnap::RangeSource,
    path: &str,
    root: &Hash,
    target_ref: &str,
    expected_old: Option<Hash>,
) -> Result<ArtifactFetchOutcome> {
    fetch_commit_artifact_impl(
        destination,
        source,
        path,
        root,
        target_ref,
        expected_old,
        ArtifactFetchOptions {
            min_run_bytes: 1,
            require_fast_forward: true,
        },
    )
}

// ---------------------------------------------------------------------------
// AVPB0001: the FS+Mem commit bundle
// ---------------------------------------------------------------------------

pub const BUNDLE_MAGIC: &[u8; 8] = b"AVPB0001";
pub const BUNDLE_FORMAT_VERSION: u32 = 1;
/// Header layout: magic(8) ‖ le32 format ‖ 32B root commit ‖ u8 mode ‖
/// le64 fs_offset ‖ le64 fs_len ‖ le64 mem_offset ‖ le64 mem_len ‖
/// le32 runtime_ref_count ‖ le32 reserved(0) ‖ 32B mem_section_root ‖
/// 32B blake3(header prefix). The canonical layout pins the FS section
/// directly after the header and the mem section directly after the FS
/// one; decode refuses any other offsets.
pub const BUNDLE_HEADER_LEN: u64 = 149;

const BUNDLE_MODE_FSONLY: u8 = 0;
const BUNDLE_MODE_INCLUDE_RUNTIME: u8 = 1;

/// A bundle header's decoded fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitBundleHeader {
    pub format: u32,
    pub root: Hash,
    pub mode: ClosureMode,
    pub fs_section_offset: u64,
    pub fs_section_len: u64,
    pub mem_section_offset: u64,
    pub mem_section_len: u64,
    pub runtime_ref_count: u32,
    /// The root the memory section's own AVPA index pins (the lowest
    /// runtime ref, or the zero chunk when the closure carries none).
    pub mem_section_root: Hash,
}

fn encode_bundle_header(header: &CommitBundleHeader) -> Result<Vec<u8>> {
    let mode = match header.mode {
        ClosureMode::FsOnly => BUNDLE_MODE_FSONLY,
        ClosureMode::IncludeRuntime => BUNDLE_MODE_INCLUDE_RUNTIME,
    };
    let mut out = Vec::with_capacity(BUNDLE_HEADER_LEN as usize);
    out.extend_from_slice(BUNDLE_MAGIC);
    out.extend_from_slice(&BUNDLE_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&header.root.0);
    out.push(mode);
    out.extend_from_slice(&header.fs_section_offset.to_le_bytes());
    out.extend_from_slice(&header.fs_section_len.to_le_bytes());
    out.extend_from_slice(&header.mem_section_offset.to_le_bytes());
    out.extend_from_slice(&header.mem_section_len.to_le_bytes());
    out.extend_from_slice(&header.runtime_ref_count.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&header.mem_section_root.0);
    debug_assert_eq!(out.len() as u64, BUNDLE_HEADER_LEN - 32);
    let digest = blake3::hash(&out);
    out.extend_from_slice(digest.as_bytes());
    Ok(out)
}

fn decode_bundle_header(bytes: &[u8]) -> Result<CommitBundleHeader> {
    if bytes.len() != BUNDLE_HEADER_LEN as usize {
        return Err(CasError::InvalidInput(format!(
            "bundle header is {} bytes, want {BUNDLE_HEADER_LEN}",
            bytes.len()
        )));
    }
    let (body, digest) = bytes.split_at(bytes.len() - 32);
    if blake3::hash(body).as_bytes() != digest {
        return Err(CasError::Corrupt("bundle header hash mismatch".into()));
    }
    if &body[..8] != BUNDLE_MAGIC {
        return Err(CasError::InvalidInput("invalid commit bundle magic".into()));
    }
    let format = u32::from_le_bytes(body[8..12].try_into().expect("fixed u32"));
    if format != BUNDLE_FORMAT_VERSION {
        return Err(CasError::InvalidInput(format!(
            "unsupported commit bundle format {format}"
        )));
    }
    let root = Hash(body[12..44].try_into().expect("bundle root"));
    let mode = match body[44] {
        BUNDLE_MODE_FSONLY => ClosureMode::FsOnly,
        BUNDLE_MODE_INCLUDE_RUNTIME => ClosureMode::IncludeRuntime,
        other => {
            return Err(CasError::InvalidInput(format!(
                "unsupported bundle closure mode {other}"
            )));
        }
    };
    let get = |off: usize| u64::from_le_bytes(body[off..off + 8].try_into().expect("fixed u64"));
    let fs_offset = get(45);
    let fs_len = get(53);
    let mem_offset = get(61);
    let mem_len = get(69);
    let runtime_ref_count = u32::from_le_bytes(body[77..81].try_into().expect("fixed u32"));
    let reserved = u32::from_le_bytes(body[81..85].try_into().expect("fixed u32"));
    if reserved != 0 {
        return Err(CasError::InvalidInput(
            "bundle header carries a non-zero reserved field".into(),
        ));
    }
    let mem_root = Hash(body[85..117].try_into().expect("bundle mem root"));
    // Canonical layout: the FS section starts right after the header and
    // the mem section right after the FS one; sections are non-empty.
    if fs_offset != BUNDLE_HEADER_LEN || fs_len == 0 {
        return Err(CasError::InvalidInput(
            "bundle fs section must start directly after the header and be non-empty".into(),
        ));
    }
    let fs_end = fs_offset
        .checked_add(fs_len)
        .ok_or_else(|| CasError::InvalidInput("bundle section offset overflow".into()))?;
    if mem_offset != fs_end || mem_len == 0 {
        return Err(CasError::InvalidInput(
            "bundle mem section must follow the fs section and be non-empty".into(),
        ));
    }
    if mem_offset
        .checked_add(mem_len)
        .ok_or_else(|| CasError::InvalidInput("bundle section offset overflow".into()))?
        < mem_offset
    {
        return Err(CasError::InvalidInput("bundle section length overflow".into()));
    }
    Ok(CommitBundleHeader {
        format,
        root,
        mode,
        fs_section_offset: fs_offset,
        fs_section_len: fs_len,
        mem_section_offset: mem_offset,
        mem_section_len: mem_len,
        runtime_ref_count,
        mem_section_root: mem_root,
    })
}

/// Read and verify a bundle's header over any Range transport.
pub fn read_commit_bundle_header(
    source: &dyn crate::memsnap::RangeSource,
    path: &str,
) -> Result<CommitBundleHeader> {
    let reader = &SourceReader { inner: source };
    let bytes = reader.read_range(path, 0, BUNDLE_HEADER_LEN)?;
    decode_bundle_header(&bytes)
}

/// RAII cleanup for the bundle export's spill files (the streamed FS
/// section and the memory record data). Every success and failure path
/// drops the guard; it removes the files best-effort, mirroring the
/// transfer-pin drop discipline (a leaked spill file is a bounded orphan
/// under the store root, never a corruption — the next export uses a
/// fresh, unique operation name).
struct BundleSpillGuard {
    paths: Vec<PathBuf>,
}

impl Drop for BundleSpillGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            if let Err(e) = std::fs::remove_file(path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "agentvfs: failed to remove bundle export spill file '{}': {e}",
                        path.display()
                    );
                }
            }
        }
    }
}

/// A stored mem-closure record's plaintext (tag, body), whatever encoding
/// the source store keeps on the wire: a compressed-store c-record decodes
/// exactly like the fetch paths' `adopt` (identity is the plaintext hash
/// either way).
fn closure_plain_record(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let (tag, body) = crate::pack_store::parse_mem_record(raw)?;
    match crate::compress::plain_tag(&tag) {
        Some(plain) => Ok((plain.to_vec(), crate::compress::decode(&body)?)),
        None => Ok((tag, body)),
    }
}

/// What one bundle export produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleExportOutcome {
    pub commit: Hash,
    /// The distinct runtime refs the commit closure names, ascending.
    pub runtime_refs: Vec<Hash>,
    pub fs: ArtifactExportOutcome,
    pub mem_records: u64,
    pub mem_bytes: u64,
    pub bundle_bytes: u64,
}

/// Export a runtime-linked commit as one deterministic, range-addressable
/// bundle: the complete filesystem closure artifact (AVPA) followed by an
/// identity-preserving memory-closure artifact (every ancestor commit's
/// runtime ref resolved through its manifest — dense or v4 sparse, parent
/// chain included — with its mtail and page chunks), under one checksummed
/// AVPB0001 header. The memory records keep their source hashes, so a
/// destination that adopts them resolves the same manifests byte for byte.
/// A source whose memory closure cannot be read or verified fails loudly:
/// an incomplete bundle is never produced.
///
/// The export STREAMS: the FS section is produced directly into one spill
/// file under the source store root (a unique operation name), and the
/// memory records are read, verified, framed and appended to a second
/// spill file one at a time — only the deterministic sort key (hash) and
/// the AVPA index metadata (tag, offset, record length) stay in memory,
/// never a record body set. The AVPB header is written last-known-first
/// to the caller only once both sections are complete, then the sections
/// stream through `std::io::copy` in bounded windows. Both spill files are
/// removed on every success and failure path.
pub fn export_commit_bundle(
    source: &ObjectStore,
    source_mem: &dyn crate::memsnap::MemoryRecordReader,
    root: &Hash,
    writer: &mut dyn Write,
) -> Result<BundleExportOutcome> {
    let _pins = TransferPin::acquire(source, &transfer_id("bundle-export"), Some(root))?;

    // Spill files: unique per operation, under the source store root,
    // removed by the guard on every path out of this function.
    let op = transfer_id("bundle-stream");
    let fs_spill_path = source.root().join(format!("{op}.fs.spill"));
    let mem_spill_path = source.root().join(format!("{op}.mem.spill"));
    let _spill = BundleSpillGuard {
        paths: vec![fs_spill_path.clone(), mem_spill_path.clone()],
    };

    // The FS section streams straight into its spill file; the walk also
    // returns the runtime refs (collected, never dereferenced in the FS
    // store).
    let mut fs_spill = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&fs_spill_path)
        .map_err(CasError::Io)?;
    let mut fs_buffered = std::io::BufWriter::new(&mut fs_spill);
    let (fs, runtime_refs) =
        export_commit_artifact_mode(source, root, ClosureMode::IncludeRuntime, &mut fs_buffered)?;
    fs_buffered.flush().map_err(CasError::Io)?;
    drop(fs_buffered);
    let fs_section_len = fs_spill.metadata().map_err(CasError::Io)?.len();
    if fs_section_len != fs.artifact_bytes {
        return Err(CasError::Corrupt(
            "bundle fs section length does not match its artifact accounting".into(),
        ));
    }

    // The memory closure's record identities: the zero chunk (every
    // manifest's zero slots name it) plus every runtime ref's full chain
    // walk — hashes only, no bodies. `manifest_gc_live` fail-closes the
    // parent chain exactly as before (missing parent, cycle, broken
    // depth, over-deep chain).
    let zero = crate::memsnap::zero_chunk_hash();
    let mut live: BTreeSet<Hash> = BTreeSet::new();
    live.insert(zero);
    for reference in &runtime_refs {
        let hashes = crate::memsnap::manifest_gc_live(
            &mut |h: &Hash| source_mem.read_memory_record(crate::memsnap::MMAN_TAG, h),
            reference,
        )?;
        live.extend(hashes);
    }
    if live.len() as u64 > MAX_ARTIFACT_OBJECTS {
        return Err(CasError::InvalidInput(format!(
            "bundle memory closure exceeds the {MAX_ARTIFACT_OBJECTS}-record limit"
        )));
    }

    // Stream the records in ascending-hash order (the deterministic
    // section order): read one, normalize to plaintext, verify its tag
    // whitelist and identity, frame it into the spill data file, and keep
    // only its index metadata. Dedup is by hash alone — records are
    // content-addressed, so the identity re-hash below is the whole
    // consistency proof.
    let mut mem_spill = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&mem_spill_path)
        .map_err(CasError::Io)?;
    let mut mem_buffered = std::io::BufWriter::new(&mut mem_spill);
    let count = live.len() as u64;
    let index_len = count
        .checked_mul(ARTIFACT_INDEX_ENTRY_LEN)
        .ok_or_else(|| CasError::InvalidInput("artifact index length overflow".into()))?;
    let data_start = ARTIFACT_HEADER_LEN + index_len;
    let mut index: Vec<u8> = Vec::with_capacity(index_len as usize);
    let mut offset = data_start;
    for key in &live {
        // The zero chunk is content-defined, not store-read: a source that
        // never landed it (no zero slots yet) still bundles it.
        let (tag, body) = if *key == zero {
            (
                crate::memsnap::CHUNK_TAG.to_vec(),
                crate::memsnap::zero_chunk_body(),
            )
        } else {
            let raw = source_mem.read_memory_record_raw(key)?;
            let (tag, body) = closure_plain_record(&raw)?;
            if !crate::memsnap::is_mem_closure_tag(&tag) {
                return Err(CasError::Corrupt(format!(
                    "bundle memory record {} carries tag '{}' outside the closure whitelist",
                    key,
                    String::from_utf8_lossy(&tag)
                )));
            }
            let identity = object_hash(&tag, &body);
            if identity != *key {
                return Err(CasError::Corrupt(format!(
                    "bundle memory record {} re-hashes to {identity}",
                    key
                )));
            }
            (tag, body)
        };
        let record_len = artifact_record_len(tag.len(), body.len() as u64)?;
        validate_section_object_header(&tag, body.len() as u64, ArtifactSection::Mem)?;
        index.extend_from_slice(&key.0);
        index.push(tag.len() as u8);
        index.extend_from_slice(&tag);
        index.resize(index.len() + (MAX_TAG_LEN - tag.len()), 0);
        put_u64(&mut index, offset);
        put_u64(&mut index, record_len);
        mem_buffered
            .write_all(&(tag.len() as u8).to_le_bytes())
            .map_err(CasError::Io)?;
        mem_buffered.write_all(&key.0).map_err(CasError::Io)?;
        mem_buffered
            .write_all(&(body.len() as u64).to_le_bytes())
            .map_err(CasError::Io)?;
        mem_buffered.write_all(&tag).map_err(CasError::Io)?;
        mem_buffered.write_all(&body).map_err(CasError::Io)?;
        offset = offset
            .checked_add(record_len)
            .ok_or_else(|| CasError::InvalidInput("artifact length overflow".into()))?;
    }
    mem_buffered.flush().map_err(CasError::Io)?;
    drop(mem_buffered);
    let data_len = mem_spill.metadata().map_err(CasError::Io)?.len();
    if data_len != offset - data_start {
        return Err(CasError::Corrupt(
            "bundle mem section data length does not match its index accounting".into(),
        ));
    }
    let mem_section_len = data_start + data_len;

    // The section's root must be among its records: the lowest runtime
    // ref, or the zero chunk when the closure carries none.
    let mem_root = runtime_refs.iter().min().copied().unwrap_or(zero);
    if !live.contains(&mem_root) {
        return Err(CasError::InvalidInput(
            "artifact section root is not among its records".into(),
        ));
    }

    // Both sections are complete: now the caller sees bytes. The header
    // first, then the FS section through a bounded-window copy, then the
    // mem section's own AVPA header + index, then its data.
    let runtime_ref_count = u32::try_from(runtime_refs.len())
        .map_err(|_| CasError::InvalidInput("bundle runtime ref count exceeds u32".into()))?;
    let header = encode_bundle_header(&CommitBundleHeader {
        format: BUNDLE_FORMAT_VERSION,
        root: *root,
        mode: ClosureMode::IncludeRuntime,
        fs_section_offset: BUNDLE_HEADER_LEN,
        fs_section_len,
        mem_section_offset: BUNDLE_HEADER_LEN + fs_section_len,
        mem_section_len,
        runtime_ref_count,
        mem_section_root: mem_root,
    })?;
    writer.write_all(&header)?;
    let mut fs_reader = std::fs::File::open(&fs_spill_path).map_err(CasError::Io)?;
    std::io::copy(&mut fs_reader, writer)?;
    let mem_meta_header = {
        let index_hash = blake3::hash(&index);
        let mut meta = Vec::with_capacity((ARTIFACT_HEADER_LEN + index_len) as usize);
        meta.extend_from_slice(ARTIFACT_MAGIC);
        meta.extend_from_slice(&mem_root.0);
        meta.extend_from_slice(&count.to_le_bytes());
        meta.extend_from_slice(&index_len.to_le_bytes());
        meta.extend_from_slice(index_hash.as_bytes());
        meta.extend_from_slice(&mem_section_len.to_le_bytes());
        meta.extend_from_slice(&index);
        meta
    };
    writer.write_all(&mem_meta_header)?;
    let mut mem_reader = std::fs::File::open(&mem_spill_path).map_err(CasError::Io)?;
    std::io::copy(&mut mem_reader, writer)?;
    writer.flush()?;

    Ok(BundleExportOutcome {
        commit: *root,
        runtime_refs: runtime_refs.into_iter().collect(),
        mem_records: count,
        mem_bytes: mem_section_len,
        fs,
        bundle_bytes: BUNDLE_HEADER_LEN + fs_section_len + mem_section_len,
    })
}

/// What one bundle fetch moved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleFetchOutcome {
    pub transfer: FetchOutcome,
    /// The runtime refs the destination closure actually names (ascending).
    pub runtime_refs: Vec<Hash>,
    pub bytes_fetched: u64,
    pub ranges_fetched: u64,
}

/// Fetch a commit bundle into an independent store pair: thin skip-existing
/// and coalesced range GETs over both sections, per-record framing and hash
/// verification, a complete destination FS closure verification, a
/// fail-closed destination memory-closure verification for every runtime
/// ref the imported commits name, memory anchors + `mem.commit()` (fsync)
/// strictly before the ref CAS, and then the expected-old-checked atomic
/// publish. Corruption, a missing memory record, or a runtime ref the
/// destination cannot fully resolve NEVER publishes the ref. Completed
/// ranges are durable as they land, so a transport failure resumes at
/// object/run granularity on retry.
#[allow(clippy::too_many_arguments)]
pub fn fetch_commit_bundle(
    destination: &ObjectStore,
    destination_mem: &mut crate::pack_store::MemStore,
    source: &dyn crate::memsnap::RangeSource,
    path: &str,
    root: &Hash,
    remote_ref: &str,
    expected_old: Option<Hash>,
    min_run_bytes: u64,
) -> Result<BundleFetchOutcome> {
    let reader = &SourceReader { inner: source };
    let header_bytes = reader.read_range(path, 0, BUNDLE_HEADER_LEN)?;
    let header = decode_bundle_header(&header_bytes)?;
    if header.root != *root {
        return Err(CasError::InvalidInput(format!(
            "bundle root {} does not match requested commit {root}",
            header.root
        )));
    }
    if header.mode != ClosureMode::IncludeRuntime {
        return Err(CasError::InvalidInput(
            "commit bundles always carry the memory closure (IncludeRuntime); \
             use the filesystem artifact fetch for a filesystem-only commit"
                .into(),
        ));
    }
    assert_expected_ref(destination, remote_ref, expected_old)?;
    let _pins = TransferPin::acquire(destination, &transfer_id("bundle-import"), Some(root))?;

    let mut bytes_fetched = BUNDLE_HEADER_LEN;
    let mut ranges_fetched = 1u64; // the header GET

    // FS section: index, cross-checked against the header's section length.
    let fs_reader = SectionReader {
        inner: reader,
        base: header.fs_section_offset,
    };
    let (fs_index, read) =
        read_artifact_index_at(&fs_reader, path, &header.root, ArtifactSection::Fs)?;
    bytes_fetched += read;
    if fs_index.total_len != header.fs_section_len {
        return Err(CasError::InvalidInput(format!(
            "bundle fs section is {} bytes, its index names {total}",
            header.fs_section_len,
            total = fs_index.total_len
        )));
    }
    let mut fs_sink = FsObjectSink { store: destination };
    let fs_fetch = fetch_section_records(&fs_reader, path, &fs_index, &mut fs_sink, min_run_bytes)?;
    bytes_fetched += fs_fetch.bytes_fetched;
    ranges_fetched += fs_fetch.ranges_fetched;

    // Mem section: the bundle header pins its root.
    let mem_reader = SectionReader {
        inner: reader,
        base: header.mem_section_offset,
    };
    let (mem_index, read) = read_artifact_index_at(
        &mem_reader,
        path,
        &header.mem_section_root,
        ArtifactSection::Mem,
    )?;
    bytes_fetched += read;
    if mem_index.total_len != header.mem_section_len {
        return Err(CasError::InvalidInput(format!(
            "bundle mem section is {} bytes, its index names {total}",
            header.mem_section_len,
            total = mem_index.total_len
        )));
    }
    let mut mem_sink = MemRecordSink {
        store: destination_mem,
    };
    let mem_fetch = fetch_section_records(&mem_reader, path, &mem_index, &mut mem_sink, min_run_bytes)?;
    bytes_fetched += mem_fetch.bytes_fetched;
    ranges_fetched += mem_fetch.ranges_fetched;

    // Verify the complete destination FS closure and derive the runtime
    // refs and anchors from the IMPORTED commits (not the header's claim).
    let walk = verify_destination(destination, root, ClosureMode::IncludeRuntime)?;
    let runtime_refs: Vec<Hash> = walk.runtime_refs.into_iter().collect();
    let count = u32::try_from(runtime_refs.len())
        .map_err(|_| CasError::InvalidInput("closure runtime ref count exceeds u32".into()))?;
    if count != header.runtime_ref_count {
        return Err(CasError::Corrupt(format!(
            "bundle header claims {n} runtime refs, the imported closure names {count}",
            n = header.runtime_ref_count
        )));
    }

    // Fail-closed memory verification: every ref's chain resolves and every
    // closure record is present, checksum-clean and identity-verified.
    crate::memsnap::verify_memory_closure(destination_mem, &runtime_refs)?;

    // Anchor the (tree, mman) pairs, then fsync the memory half BEFORE the
    // ref CAS: a published ref never names memory that is not durable.
    for (tree, mman) in &walk.runtime_anchors {
        destination_mem.note_mem_anchor(tree, mman)?;
    }
    destination_mem.commit()?;
    publish_ref(destination, root, remote_ref, expected_old)?;

    Ok(BundleFetchOutcome {
        transfer: FetchOutcome {
            commit: *root,
            remote_ref: remote_ref.to_string(),
            stats: fs_fetch.stats,
        },
        runtime_refs,
        bytes_fetched,
        ranges_fetched,
    })
}

fn fetch_commit_artifact_impl(
    destination: &ObjectStore,
    source: &dyn crate::memsnap::RangeSource,
    path: &str,
    root: &Hash,
    remote_ref: &str,
    expected_old: Option<Hash>,
    options: ArtifactFetchOptions,
) -> Result<ArtifactFetchOutcome> {
    let reader = &SourceReader { inner: source };
    let (index, mut bytes_fetched) = read_artifact_index_at(reader, path, root, ArtifactSection::Fs)?;
    assert_expected_ref(destination, remote_ref, expected_old)?;
    let _pins = TransferPin::acquire(destination, &transfer_id("artifact-import"), Some(root))?;
    let mut sink = FsObjectSink { store: destination };
    let section = fetch_section_records(reader, path, &index, &mut sink, options.min_run_bytes)?;
    bytes_fetched = bytes_fetched
        .checked_add(section.bytes_fetched)
        .ok_or_else(|| CasError::InvalidInput("artifact fetch byte count overflow".into()))?;
    verify_destination(destination, &index.root, ClosureMode::FsOnly)?;
    if options.require_fast_forward {
        if let Some(old) = expected_old {
            if !crate::merge::is_ancestor(destination, &old, &index.root)? {
                return Err(CasError::Io(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("push to '{remote_ref}' is not a fast-forward"),
                )));
            }
        }
    }
    publish_ref(destination, &index.root, remote_ref, expected_old)?;
    debug_assert_eq!(
        index.total_len,
        index
            .entries
            .last()
            .map_or(0, |entry| { entry.record_offset + entry.record_len })
    );
    Ok(ArtifactFetchOutcome {
        transfer: FetchOutcome {
            commit: index.root,
            remote_ref: remote_ref.to_string(),
            stats: section.stats,
        },
        bytes_fetched,
        ranges_fetched: section.ranges_fetched,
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
    let walk = visit_commit_closure(source, root, ClosureMode::FsOnly, &mut |key, tag, body| {
        if destination.object_exists(key) {
            objects_present += 1;
        }
        destination.write_transfer_object_keyed(tag, body, key)
    })?;
    let mut stats = walk.stats;
    stats.objects_present = objects_present;
    verify_destination(destination, root, ClosureMode::FsOnly)?;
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
    fn avc3_edit_operations_survive_artifact_fetch_and_gc() {
        for (source_version, destination_version) in [(3, 4), (4, 3)] {
            let (_source_dir, source) = pack_store(source_version);
            let (_destination_dir, destination) = pack_store(destination_version);
            let history = history(&source);
            let mut commit = source.read_commit(&history.head).unwrap();
            commit.edit_ops = vec![crate::commit::EditOp {
                path: b"/child".to_vec(),
                start: 0,
                end: 5,
                replacement: b"edited".to_vec(),
            }];
            let head = source.write_commit(&commit).unwrap();
            source.write_ref("avc3", &head).unwrap();
            let outcome = fetch_ref(&source, "avc3", &destination, "remotes/avc3/main", None)
                .expect("fetch AVC3 history");
            assert_eq!(outcome.commit, head);
            assert_eq!(
                destination.read_commit(&head).unwrap().edit_ops,
                commit.edit_ops
            );
            checkpoint(&destination);
            destination.gc(false).unwrap();
            assert_eq!(
                destination.read_commit(&head).unwrap().edit_ops,
                commit.edit_ops
            );
        }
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

    struct MemoryArtifact {
        bytes: Vec<u8>,
        ranges: std::cell::RefCell<Vec<(u64, u64)>>,
        calls: std::cell::Cell<u64>,
        fail_call: std::cell::Cell<Option<u64>>,
    }

    impl MemoryArtifact {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                ranges: std::cell::RefCell::new(Vec::new()),
                calls: std::cell::Cell::new(0),
                fail_call: std::cell::Cell::new(None),
            }
        }
    }

    impl crate::memsnap::RangeSource for MemoryArtifact {
        fn get_all(&self, _path: &str) -> Result<Vec<u8>> {
            Ok(self.bytes.clone())
        }

        fn get_range(&self, _path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
            let call = self.calls.get() + 1;
            self.calls.set(call);
            self.ranges.borrow_mut().push((offset, len));
            if self.fail_call.get() == Some(call) {
                self.fail_call.set(None);
                return Err(CasError::InvalidInput(
                    "injected artifact transport interruption".into(),
                ));
            }
            let end = offset
                .checked_add(len)
                .ok_or_else(|| CasError::InvalidInput("range overflow".into()))?;
            if end > self.bytes.len() as u64 {
                return Err(CasError::Corrupt("range exceeds artifact".into()));
            }
            Ok(self.bytes[offset as usize..end as usize].to_vec())
        }
    }

    fn artifact(source: &ObjectStore, root: &Hash) -> (ArtifactExportOutcome, Vec<u8>) {
        let mut bytes = Vec::new();
        let outcome = export_commit_artifact(source, root, &mut bytes).unwrap();
        assert_eq!(outcome.artifact_bytes, bytes.len() as u64);
        (outcome, bytes)
    }

    #[test]
    fn artifact_roundtrip_is_deterministic_and_thin() {
        let (_source_dir, source) = pack_store(5);
        let history = history(&source);
        let (exported, bytes) = artifact(&source, &history.head);
        let mut second = Vec::new();
        export_commit_artifact(&source, &history.head, &mut second).unwrap();
        assert_eq!(bytes, second);

        let (_full_dir, full) = pack_store(4);
        let full_outcome = fetch_commit_artifact(
            &full,
            &MemoryArtifact::new(bytes.clone()),
            "",
            &history.head,
            "remotes/agent/main",
            None,
            1,
        )
        .unwrap();
        assert_eq!(full_outcome.transfer.stats.objects, exported.stats.objects);
        assert_eq!(full_outcome.transfer.stats.objects_present, 0);
        assert_eq!(full.read_blob(&history.blob).unwrap(), history.content);
        assert_eq!(
            full.read_commit(&history.head).unwrap().parents,
            vec![history.base]
        );

        let (_thin_dir, thin) = pack_store(5);
        fetch_commit(&source, &history.base, &thin, "seed", None).unwrap();
        let transport = MemoryArtifact::new(bytes.clone());
        let thin_outcome = fetch_commit_artifact(
            &thin,
            &transport,
            "",
            &history.head,
            "remotes/agent/main",
            None,
            1,
        )
        .unwrap();
        assert!(thin_outcome.transfer.stats.objects < exported.stats.objects);
        assert!(thin_outcome.transfer.stats.objects_present > 0);
        assert!(thin_outcome.bytes_fetched < full_outcome.bytes_fetched);
        assert_eq!(thin.read_blob(&history.blob).unwrap(), history.content);

        let before_ranges = transport.calls.get();
        let retry = fetch_commit_artifact(
            &thin,
            &transport,
            "",
            &history.head,
            "remotes/agent/main",
            Some(history.head),
            1,
        )
        .unwrap();
        assert_eq!(retry.transfer.stats.objects, 0);
        assert_eq!(retry.ranges_fetched, 0);
        assert_eq!(transport.calls.get(), before_ranges + 2);
        assert!(fetch_commit_artifact(
            &thin,
            &transport,
            "",
            &history.head,
            "remotes/agent/main",
            None,
            1,
        )
        .is_err());
        checkpoint(&thin);
        thin.gc(false).unwrap();
        assert_eq!(thin.read_blob(&history.blob).unwrap(), history.content);
    }

    #[test]
    fn artifact_range_coalescing_fetches_one_complete_data_span() {
        let (_source_dir, source) = pack_store(5);
        let (_destination_dir, destination) = pack_store(5);
        let history = history(&source);
        let (exported, bytes) = artifact(&source, &history.head);
        let transport = MemoryArtifact::new(bytes);
        let outcome = fetch_commit_artifact(
            &destination,
            &transport,
            "",
            &history.head,
            "remotes/agent/main",
            None,
            exported.artifact_bytes,
        )
        .unwrap();
        assert_eq!(outcome.ranges_fetched, 1);
        assert_eq!(outcome.bytes_fetched, exported.artifact_bytes);
        assert_eq!(transport.ranges.borrow().len(), 3);
        assert_eq!(
            destination.read_blob(&history.blob).unwrap(),
            history.content
        );
    }

    #[test]
    fn artifact_transport_failure_resumes_and_corruption_never_publishes() {
        let (_source_dir, source) = pack_store(5);
        let history = history(&source);
        let (exported, bytes) = artifact(&source, &history.head);

        let (_destination_dir, destination) = pack_store(5);
        let transport = MemoryArtifact::new(bytes.clone());
        transport.fail_call.set(Some(5));
        assert!(fetch_commit_artifact(
            &destination,
            &transport,
            "",
            &history.head,
            "remotes/agent/main",
            None,
            1,
        )
        .is_err());
        assert_eq!(destination.read_ref("remotes/agent/main").unwrap(), None);
        let resumed = fetch_commit_artifact(
            &destination,
            &transport,
            "",
            &history.head,
            "remotes/agent/main",
            None,
            1,
        )
        .unwrap();
        assert!(resumed.transfer.stats.objects < exported.stats.objects);
        assert!(resumed.transfer.stats.objects_present > 0);
        assert_eq!(
            destination.read_ref("remotes/agent/main").unwrap(),
            Some(history.head)
        );

        let (_corrupt_dir, corrupt_destination) = pack_store(5);
        let mut corrupt = bytes;
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(fetch_commit_artifact(
            &corrupt_destination,
            &MemoryArtifact::new(corrupt),
            "",
            &history.head,
            "remotes/agent/main",
            None,
            1,
        )
        .is_err());
        assert_eq!(
            corrupt_destination.read_ref("remotes/agent/main").unwrap(),
            None
        );
    }

    #[test]
    fn artifact_push_requires_fast_forward_and_expected_old() {
        let (_source_dir, source) = pack_store(5);
        let (_destination_dir, destination) = pack_store(5);
        let history = history(&source);
        fetch_commit(&source, &history.base, &destination, "main", None).unwrap();
        let (_, head_artifact) = artifact(&source, &history.head);
        let outcome = push_commit_artifact(
            &destination,
            &MemoryArtifact::new(head_artifact),
            "",
            &history.head,
            "main",
            Some(history.base),
        )
        .unwrap();
        assert_eq!(outcome.transfer.commit, history.head);
        assert_eq!(destination.read_ref("main").unwrap(), Some(history.head));

        let (_, base_artifact) = artifact(&source, &history.base);
        let error = push_commit_artifact(
            &destination,
            &MemoryArtifact::new(base_artifact),
            "",
            &history.base,
            "main",
            Some(history.head),
        )
        .unwrap_err();
        assert!(error.to_string().contains("not a fast-forward"), "{error}");
        assert_eq!(destination.read_ref("main").unwrap(), Some(history.head));
    }

    #[test]
    fn http_artifact_source_fetches_ranges_with_explicit_headers() {
        let (_source_dir, source) = pack_store(5);
        let (_destination_dir, destination) = pack_store(5);
        let history = history(&source);
        let (exported, bytes) = artifact(&source, &history.head);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_requests = std::sync::Arc::clone(&requests);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = std::io::Read::read(&mut stream, &mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8(request).unwrap();
                server_requests.lock().unwrap().push(request.clone());
                let range = request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("range")
                            .then(|| value.trim().strip_prefix("bytes="))
                            .flatten()
                    })
                    .unwrap();
                let (start, end) = range.split_once('-').unwrap();
                let start = start.parse::<usize>().unwrap();
                let end = end.parse::<usize>().unwrap();
                let body = &bytes[start..=end];
                write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    start,
                    end,
                    bytes.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            }
        });
        let transport = HttpArtifactSource {
            base: format!("http://{address}/artifact"),
            proxy: None,
            token: Some("secret-token".into()),
            task_id: Some(format!("agentvfs:avpa1:{}", history.head)),
            scheduling_policy: Some("always".into()),
        };
        let outcome = fetch_commit_artifact(
            &destination,
            &transport,
            "",
            &history.head,
            "remotes/agent/main",
            None,
            exported.artifact_bytes,
        )
        .unwrap();
        assert_eq!(outcome.ranges_fetched, 1);
        assert_eq!(
            destination.read_blob(&history.blob).unwrap(),
            history.content
        );
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests.iter() {
            assert!(request.contains("X-AgentVFS-Token: secret-token"));
            assert!(request.contains("X-Dragonfly-Scheduling-Policy: always"));
            assert!(request.contains(&format!(
                "X-Dragonfly-Content-For-Calculating-Task-ID: agentvfs:avpa1:{}",
                history.head
            )));
        }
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

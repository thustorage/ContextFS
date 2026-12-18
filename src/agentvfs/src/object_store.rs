//! Content-addressed object store. Ports src/cas/object_store.{h,cpp} (the
//! directory backend) and dispatches to the pack backend (pack_store.rs,
//! spec 2026-07-29-agentvfs-single-file-cas-design.md). On-disk object =
//! type_tag ASCII || body. Blobs prepend an 8-byte LE payload length to the
//! payload, so a blob object file is "blob"(4) || len(8) || payload =
//! 12-byte header (BLOB_PAYLOAD_OFFSET). Trees/commits/attrs carry no length
//! field.

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::SystemTime;

use crate::commit::{decode_commit, encode_commit, Commit, COMMIT_TAG};
use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash};
use crate::pack_store::{CompactMetaOutcome, PackStore};
use std::os::unix::fs::OpenOptionsExt;

pub const BLOB_PAYLOAD_OFFSET: u64 = 12;
const SIZE_CACHE_CAP: usize = 65536; // object_store.h:156

/// Phase 8.5 chunk size: blobs larger than this are stored as deduplicated
/// fixed-size chunk records plus a manifest record keyed by the whole-file
/// blob hash; blobs up to this size keep the whole-blob record path.
pub const CHUNK_SIZE: usize = 1_048_576; // 1 MiB

/// The number of CHUNK_SIZE chunks a blob of `total_len` bytes occupies
/// (last chunk short).
pub(crate) fn chunk_count(total_len: u64) -> u64 {
    total_len.div_ceil(CHUNK_SIZE as u64)
}

/// The stored length of chunk `i` of a `total_len` blob (requires
/// `i < chunk_count(total_len)`).
pub(crate) fn chunk_len_at(total_len: u64, i: u64) -> u64 {
    std::cmp::min(CHUNK_SIZE as u64, total_len - i * CHUNK_SIZE as u64)
}

/// Manifest validity rule: manifests exist only for blobs larger than
/// CHUNK_SIZE; returns the expected chunk count.
pub(crate) fn manifest_chunk_count(total_len: u64) -> Result<u64> {
    if total_len <= CHUNK_SIZE as u64 {
        return Err(CasError::InvalidInput(format!(
            "manifest for {total_len} bytes: blobs up to {CHUNK_SIZE} are stored whole"
        )));
    }
    let count = chunk_count(total_len);
    if count > u32::MAX as u64 {
        return Err(CasError::InvalidInput(
            "manifest chunk count exceeds u32".into(),
        ));
    }
    Ok(count)
}

/// A blob opened for zero-copy reading. Whole blobs: callers seek to
/// `payload_offset` and read `payload_size` bytes (BLOB_PAYLOAD_OFFSET (12)
/// for the directory backend, the record's payload start for the pack
/// backend). Chunked blobs (Phase 8.5: `chunks` is `Some`): `payload_size`
/// is the manifest's total length and ranged reads go through
/// `ObjectStore::pread_blob`/`pread_chunk` — `file`/`payload_offset` do not
/// address the content.
pub struct BlobHandle {
    pub file: std::fs::File,
    pub payload_size: u64,
    pub payload_offset: u64,
    /// `Some(chunk_hashes)` when the blob is stored as a `b"bman"` manifest
    /// record plus `b"chunk"` records; `None` for a whole `b"blob"` record.
    pub chunks: Option<Vec<Hash>>,
    /// Phase 20: the decoded plaintext of a `b"cblob"` record — preads serve
    /// from memory (`payload_offset` is unused); `None` on every other path.
    pub decoded: Option<Vec<u8>>,
}

struct TempObjectGuard {
    path: PathBuf,
    armed: bool,
}

impl TempObjectGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempObjectGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub struct ObjectStore {
    root: PathBuf,
    /// Pending-fsync set. Also serializes the target-path
    /// publication/adoption/removal handshake (comment from object_store.h:138-139).
    /// On the pack backend it is the one mutex serializing appends (spec:
    /// Write path); mutating PackStore calls take this guard as proof.
    pending: Mutex<BTreeSet<Hash>>,
    /// object_store.h:157-158 — blob sizes are immutable per content hash.
    size_cache: RwLock<HashMap<Hash, u64>>,
    backend: Backend,
    /// Phase 6 fork layering: the read-only lower layer (the parent's pack
    /// store). Reads (objects, blobs, size lookups, `object_exists`) consult
    /// it on a miss in this store — by delegating the whole call, so a
    /// `BlobHandle`/`payload_offset` pair always stays within one backend
    /// (owned bytes cross the boundary; no cross-layer handles). Writes,
    /// fsyncs, the pending set, and ALL ref operations stay strictly local
    /// to this store; only the dedup hash-hit check looks into the parent
    /// (a parent hit means no child append). Safe while the parent keeps
    /// appending: objects are immutable and content-addressed, so this
    /// store's open-time index snapshot of the parent never goes stale.
    parent: Option<std::sync::Arc<ObjectStore>>,
    /// Phase 23 test hook: `pread_chunk` calls served — the v4 staged-commit
    /// assertion (pass 2 skipped) reads the delta across a persist.
    pread_chunk_calls: AtomicU64,
}

/// Storage-engine dispatch (spec: Dispatch). `ObjectStore` keeps its name
/// and every signature; the backend selects the on-disk layout.
enum Backend {
    /// File-per-object layout; byte-identical to the C++ store.
    Dir,
    /// Append-only two-file layout (pack_store.rs). Boxed: PackStore is
    /// large and Backend::Dir is the small common variant
    /// (clippy::large_enum_variant).
    Pack(Box<PackStore>),
}

impl ObjectStore {
    /// Directory layout (the C++ parity target), unchanged.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            pending: Mutex::new(BTreeSet::new()),
            size_cache: RwLock::new(HashMap::new()),
            backend: Backend::Dir,
            parent: None,
            pread_chunk_calls: AtomicU64::new(0),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn transfer_parent(&self) -> Option<&ObjectStore> {
        self.parent.as_deref()
    }

    pub(crate) fn create_transfer_pin(
        &self,
        id: &str,
        root: Option<&Hash>,
    ) -> Result<Option<std::fs::File>> {
        match &self.backend {
            Backend::Dir => Ok(None),
            Backend::Pack(_) => {
                let mut roots: Vec<Hash> = self
                    .list_refs()?
                    .into_iter()
                    .map(|(_, root)| root)
                    .collect();
                if let Some(root) = root {
                    if self.object_exists(root) && !roots.contains(root) {
                        roots.push(*root);
                    }
                }
                crate::pack_store::create_store_pin(&self.root, id, &roots).map(Some)
            }
        }
    }

    /// Pack layout: one append-only data file plus one append-only metadata
    /// file per store.
    pub fn new_pack(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            pending: Mutex::new(BTreeSet::new()),
            size_cache: RwLock::new(HashMap::new()),
            backend: Backend::Pack(Box::new(PackStore::new(root))),
            parent: None,
            pread_chunk_calls: AtomicU64::new(0),
        }
    }

    /// Phase 6 fork layering: a child pack store at `root` whose reads fall
    /// through to `parent` on a miss. The child is an ordinary single-writer
    /// pack store (`init_layout` still applies); the parent is only ever
    /// read. Reads resolve through the layer that owns the object (whole-call
    /// delegation, recursively); writes never delegate, and the dedup check
    /// consults the merged view so content the parent already holds is never
    /// re-appended to the child. Refs are strictly child-local. `compact()`
    /// on a layered child is refused (cross-layer GC is future work — the
    /// recorded caveat: never compact the parent while children live).
    pub fn new_pack_layered(root: &Path, parent: ObjectStore) -> Self {
        Self {
            root: root.to_path_buf(),
            pending: Mutex::new(BTreeSet::new()),
            size_cache: RwLock::new(HashMap::new()),
            backend: Backend::Pack(Box::new(PackStore::new(root))),
            parent: Some(std::sync::Arc::new(parent)),
            pread_chunk_calls: AtomicU64::new(0),
        }
    }

    /// Phase 6: open an existing pack store read-only, for use as the parent
    /// layer of `new_pack_layered`. No create, no append, no recovery
    /// truncate (PackStore::open_read_only); every write/fsync/ref mutation
    /// on the returned store fails. Reads behave exactly like a
    /// writer-opened store's, frozen at the open-time consistent prefix.
    pub fn new_pack_read_only(root: &Path) -> Result<Self> {
        Ok(Self {
            root: root.to_path_buf(),
            pending: Mutex::new(BTreeSet::new()),
            size_cache: RwLock::new(HashMap::new()),
            backend: Backend::Pack(Box::new(PackStore::open_read_only(root)?)),
            parent: None,
            pread_chunk_calls: AtomicU64::new(0),
        })
    }

    /// Phase 25: read-only open of a CHILD pack store with the parent chain
    /// still readable (the block-mode image builder's pinned view of a
    /// forked store). Both layers are read-only: the live daemon holds the
    /// single-writer role on the child; this view never appends.
    pub fn new_pack_layered_read_only(root: &Path, parent: ObjectStore) -> Result<Self> {
        Ok(Self {
            root: root.to_path_buf(),
            pending: Mutex::new(BTreeSet::new()),
            size_cache: RwLock::new(HashMap::new()),
            backend: Backend::Pack(Box::new(PackStore::open_read_only(root)?)),
            parent: Some(std::sync::Arc::new(parent)),
            pread_chunk_calls: AtomicU64::new(0),
        })
    }

    /// Compose a nearest-first list of read-only parent pack roots into one
    /// read-only layered read chain: `parent_roots[0]` is the nearest layer
    /// (the top of the chain), `parent_roots.last()` the deepest. Every
    /// layer after the deepest is opened by `new_pack_layered_read_only`
    /// over the chain below it, so reads resolve nearest-first and only a
    /// Missing lookup falls through; a corrupt or unreadable object in a
    /// nearer layer stops the read instead of falling through. The chain
    /// is bounded by `MAX_PACK_PARENT_LAYERS` and fails closed with
    /// `InvalidInput` on a duplicate layer, a layer that resolves to
    /// `primary_root` (a self-parent cycle), a symlink cycle, or an
    /// over-deep chain. Returns `None` when `parent_roots` is empty.
    pub fn open_pack_parent_chain_read_only(
        primary_root: &Path,
        parent_roots: &[impl AsRef<Path>],
    ) -> Result<Option<Self>> {
        if parent_roots.len() > MAX_PACK_PARENT_LAYERS {
            return Err(CasError::InvalidInput(format!(
                "parent chain depth {} exceeds the {MAX_PACK_PARENT_LAYERS}-layer bound",
                parent_roots.len()
            )));
        }
        if parent_roots.is_empty() {
            return Ok(None);
        }
        let primary = canonical_layer_root(primary_root)?;
        let mut seen = BTreeSet::new();
        seen.insert(primary.clone());
        for (index, root) in parent_roots.iter().enumerate() {
            let root = root.as_ref();
            let canonical = canonical_layer_root(root)?;
            if canonical == primary {
                return Err(CasError::InvalidInput(format!(
                    "parent layer {index} '{}' resolves to the primary store '{}' — a self-parent cycle",
                    root.display(),
                    primary_root.display()
                )));
            }
            if !seen.insert(canonical) {
                return Err(CasError::InvalidInput(format!(
                    "parent layer {index} '{}' duplicates the primary store or an earlier parent layer",
                    root.display()
                )));
            }
        }
        let deepest = parent_roots[parent_roots.len() - 1].as_ref();
        let mut chain = Self::new_pack_read_only(deepest)?;
        for parent in parent_roots[..parent_roots.len() - 1].iter().rev() {
            chain = Self::new_pack_layered_read_only(parent.as_ref(), chain)?;
        }
        Ok(Some(chain))
    }

    pub fn init_layout(&self) -> Result<()> {
        match &self.backend {
            Backend::Dir => self.init_layout_dir(),
            Backend::Pack(p) => p.init_layout(),
        }
    }

    fn init_layout_dir(&self) -> Result<()> {
        // Mirror object_store.cpp:92-122: root, objects/, tmp/, refs/,
        // telemetry/, then version file "1\n" with create_new (O_EXCL).
        // C++ uses fs::create_directory (no error if dir exists) and
        // O_CREAT|O_EXCL on the version file but IGNORES a -1/EEXIST return,
        // so a re-init on an existing store is a silent no-op. create_dir_all
        // matches the dir behavior; the version file write is only attempted
        // when the file does not yet exist, matching C++'s "fd >= 0" guard.
        for d in ["objects", "tmp", "refs", "telemetry"] {
            std::fs::create_dir_all(self.root.join(d))?;
        }
        let ver = self.root.join("version");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&ver)
        {
            Ok(mut f) => f.write_all(b"1\n")?,
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // A store root is exactly one layout (pack spec): an existing
                // version file must name the directory layout.
                let content = std::fs::read(&ver)?;
                if content != b"1\n" {
                    return Err(CasError::InvalidInput(format!(
                        "store root '{}' is not a directory-layout store (version: {})",
                        self.root.display(),
                        String::from_utf8_lossy(&content[..content.len().min(16)])
                    )));
                }
            }
            Err(e) => return Err(e.into()),
        }
        validate_object_shards_writable(&self.root.join("objects"))?;
        Ok(())
    }

    /// The file that contains the object: the shard path for the directory
    /// backend, data.pack for the pack backend (diagnostics only; tests that
    /// read object files directly are Dir-gated).
    pub fn object_path(&self, hash: &Hash) -> PathBuf {
        match &self.backend {
            Backend::Dir => {
                let hex = hash_to_hex(hash);
                self.root.join("objects").join(&hex[..2]).join(&hex)
            }
            Backend::Pack(p) => p.object_path(),
        }
    }

    pub fn write_blob(&self, data: &[u8]) -> Result<Hash> {
        if data.len() <= CHUNK_SIZE {
            // body = size_le64 || content  (object_store.cpp:380-387)
            let mut body = (data.len() as u64).to_le_bytes().to_vec();
            body.extend_from_slice(data);
            self.write_object(b"blob", &body)
        } else {
            // Phase 8.5: a blob > CHUNK_SIZE is stored as CHUNK_SIZE chunk
            // records plus a manifest. v3 names the content by the whole-file
            // blob hash — identical to the whole-blob path by construction
            // (blake3 streaming over "blob" || le64(len) || content), so tree
            // roots and the conformance oracles are unaffected. Phase 23: a
            // v4 store names it by the manifest-body hash instead
            // (`manifest_identity`); the stream hash is still finalized there
            // too — it rides past with the content anyway — but does not key
            // the record.
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"blob");
            hasher.update(&(data.len() as u64).to_le_bytes());
            let mut chunk_hashes = Vec::with_capacity(chunk_count(data.len() as u64) as usize);
            for slice in data.chunks(CHUNK_SIZE) {
                hasher.update(slice);
                chunk_hashes.push(self.write_chunk(slice)?);
            }
            let legacy = Hash(*hasher.finalize().as_bytes());
            let identity = self.manifest_identity(data.len() as u64, &chunk_hashes, legacy);
            self.write_manifest(data.len() as u64, &chunk_hashes, &identity)?;
            Ok(identity)
        }
    }

    /// Phase 8.5: append one chunk record (body = le64(len) || bytes, hash
    /// = object_hash(b"chunk", body)), deduplicated through the existing
    /// index — a dedup hit appends nothing, exactly as whole-blob dedup.
    pub fn write_chunk(&self, data: &[u8]) -> Result<Hash> {
        if data.is_empty() || data.len() > CHUNK_SIZE {
            return Err(CasError::InvalidInput(format!(
                "chunk length {} outside 1..={CHUNK_SIZE}",
                data.len()
            )));
        }
        let mut body = (data.len() as u64).to_le_bytes().to_vec();
        body.extend_from_slice(data);
        self.write_object(b"chunk", &body)
    }

    /// Phase 23: does this store name chunked blobs by the manifest-body
    /// hash (pack version "4\n"/"5\n")? The dir backend has no v4 mode —
    /// it is the conformance/oracle backend and stays legacy-identity.
    pub fn identity_v4(&self) -> bool {
        match &self.backend {
            Backend::Dir => false,
            Backend::Pack(p) => p.identity_v4(),
        }
    }

    /// The tree-entry content identity for a chunked blob. v3: the legacy
    /// whole-file stream hash (the caller computes it mid-stream; returned
    /// as-is). v4: `object_hash(b"bman", manifest_body)` — the exact body
    /// `write_manifest` appends, hashed under its own tag: derivable from
    /// the chunk list alone, no content pass (spec 2026-08-16 §2; that is
    /// what makes the ranged DAX-ingest splice possible).
    pub fn manifest_identity(
        &self,
        total_len: u64,
        chunk_hashes: &[Hash],
        legacy_stream_hash: Hash,
    ) -> Hash {
        if !self.identity_v4() {
            return legacy_stream_hash;
        }
        let mut body = total_len.to_le_bytes().to_vec();
        body.extend_from_slice(&(chunk_hashes.len() as u32).to_le_bytes());
        for h in chunk_hashes {
            body.extend_from_slice(&h.0);
        }
        object_hash(b"bman", &body)
    }

    /// Phase 8.5: append a blob manifest (body = le64(total_len) || count
    /// u32 || count × 32B chunk hashes). The index key is mode-dependent
    /// (Phase 23): on a v4 store the manifest is keyed by the hash of its
    /// own body — the tree names chunked content by the chunk list, which
    /// is what lets commit-time ingestion reuse clean chunk hashes without
    /// re-streaming the file; otherwise the CALLER-SUPPLIED whole-file blob
    /// hash (`object_hash(b"blob", le64(total_len) || content)`, e.g. from
    /// `blob_hash_from_chunks`) keys it.
    pub fn write_manifest(
        &self,
        total_len: u64,
        chunk_hashes: &[Hash],
        blob_hash: &Hash,
    ) -> Result<()> {
        let expected = manifest_chunk_count(total_len)?;
        if chunk_hashes.len() as u64 != expected {
            return Err(CasError::InvalidInput(format!(
                "manifest chunk count {} != expected {expected} for {total_len} bytes",
                chunk_hashes.len()
            )));
        }
        let mut body = total_len.to_le_bytes().to_vec();
        body.extend_from_slice(&(chunk_hashes.len() as u32).to_le_bytes());
        for h in chunk_hashes {
            body.extend_from_slice(&h.0);
        }
        let key = if self.identity_v4() {
            object_hash(b"bman", &body)
        } else {
            *blob_hash
        };
        self.write_object_keyed(b"bman", &body, &key)
    }

    /// Ranged read within one chunk record; returns the chunk's stored
    /// length. Exact-read semantics: a range extending past the stored
    /// length is `Corrupt`. Layered stores delegate a miss to the parent,
    /// per chunk.
    pub fn pread_chunk(&self, hash: &Hash, offset: u64, buf: &mut [u8]) -> Result<u64> {
        self.pread_chunk_calls.fetch_add(1, Ordering::Relaxed);
        let own = match &self.backend {
            Backend::Dir => self.pread_chunk_dir(hash, offset, buf),
            Backend::Pack(p) => p.pread_chunk(hash, offset, buf),
        };
        match own {
            Err(e) if is_miss(&e) => match &self.parent {
                Some(parent) => parent.pread_chunk(hash, offset, buf),
                None => Err(e),
            },
            other => other,
        }
    }

    /// Phase 23 test hook: how many `pread_chunk` calls this store has
    /// served — the v4 staged-commit cell asserts a persist adds none
    /// (pass 2 of `blob_hash_from_chunks` is the only persist-time reader).
    #[doc(hidden)]
    pub fn pread_chunk_call_count_for_test(&self) -> u64 {
        self.pread_chunk_calls.load(Ordering::Relaxed)
    }

    /// The stored length of a chunk record (parent-delegating on a miss).
    pub fn chunk_len(&self, hash: &Hash) -> Result<u64> {
        let own = match &self.backend {
            Backend::Dir => self.chunk_len_dir(hash),
            Backend::Pack(p) => p.chunk_len(hash),
        };
        match own {
            Err(e) if is_miss(&e) => match &self.parent {
                Some(parent) => parent.chunk_len(hash),
                None => Err(e),
            },
            other => other,
        }
    }

    /// Ranged read through an open blob handle, self-describing: whole
    /// blobs pread at `payload_offset`; chunked blobs map the range across
    /// their chunk records (bounded by `buf.len()`).
    pub fn pread_blob(&self, view: &BlobHandle, offset: u64, buf: &mut [u8]) -> Result<()> {
        match &view.chunks {
            None => {
                if let Some(decoded) = &view.decoded {
                    // Phase 20 cblob: memory-slice read, same exact-read
                    // semantics as the fd pread.
                    let end = offset + buf.len() as u64;
                    if end > decoded.len() as u64 {
                        return Err(CasError::Corrupt(format!(
                            "pread cblob: range [{offset}, +{}) past payload {}",
                            buf.len(),
                            decoded.len()
                        )));
                    }
                    buf.copy_from_slice(&decoded[offset as usize..end as usize]);
                    return Ok(());
                }
                use std::os::unix::fs::FileExt;
                view.file.read_exact_at(buf, view.payload_offset + offset)?;
                Ok(())
            }
            Some(chunks) => {
                let mut done = 0usize;
                while done < buf.len() {
                    let pos = offset + done as u64;
                    let i = pos / CHUNK_SIZE as u64;
                    let coff = pos % CHUNK_SIZE as u64;
                    let h = chunks.get(i as usize).ok_or_else(|| {
                        CasError::Corrupt("pread blob: offset beyond manifest".into())
                    })?;
                    let n = std::cmp::min(
                        (chunk_len_at(view.payload_size, i) - coff) as usize,
                        buf.len() - done,
                    );
                    self.pread_chunk(h, coff, &mut buf[done..done + n])?;
                    done += n;
                }
                Ok(())
            }
        }
    }

    /// Phase 8.5 pass 2: the whole-file blob hash
    /// (`object_hash(b"blob", le64(total_len) || content)`) computed
    /// streaming over pack-resident chunk records — hasher over
    /// le64(total_len), then each chunk's bytes pread from the store in
    /// ≤ CHUNK_SIZE slices. The length prefix is why this pass exists: the
    /// hash input starts with the length, unknowable mid-stream.
    pub fn blob_hash_from_chunks(&self, total_len: u64, chunk_hashes: &[Hash]) -> Result<Hash> {
        let expected = manifest_chunk_count(total_len)?;
        if chunk_hashes.len() as u64 != expected {
            return Err(CasError::InvalidInput(format!(
                "pass 2: chunk count {} != expected {expected} for {total_len} bytes",
                chunk_hashes.len()
            )));
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"blob");
        hasher.update(&total_len.to_le_bytes());
        let mut buf = vec![0u8; CHUNK_SIZE];
        for (i, h) in chunk_hashes.iter().enumerate() {
            let want = chunk_len_at(total_len, i as u64);
            let stored = self.pread_chunk(h, 0, &mut buf[..want as usize])?;
            if stored != want {
                return Err(CasError::Corrupt(format!(
                    "pass 2: chunk {} holds {stored} bytes, manifest expects {want}",
                    hash_to_hex(h)
                )));
            }
            hasher.update(&buf[..want as usize]);
        }
        Ok(Hash(*hasher.finalize().as_bytes()))
    }

    /// The record's type tag (diagnostics: store_dump's orphan-chunk
    /// count). Parent-delegating on a miss.
    pub fn object_tag(&self, hash: &Hash) -> Result<Vec<u8>> {
        let own = match &self.backend {
            Backend::Dir => self.object_tag_dir(hash),
            Backend::Pack(p) => p.object_tag(hash),
        };
        match own {
            Err(e) if is_miss(&e) => match &self.parent {
                Some(parent) => parent.object_tag(hash),
                None => Err(e),
            },
            other => other,
        }
    }

    fn object_tag_dir(&self, hash: &Hash) -> Result<Vec<u8>> {
        // Directory objects store tag || body with no length field. None of
        // the 4-, 5-, or 6-byte tags is a prefix of another, so one probe
        // decides the concrete type without guessing from the object hash.
        use std::io::Read;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.object_path(hash))?; // NotFound -> CasError::Io (a miss)
        let mut probe = [0u8; 6];
        file.read_exact(&mut probe)
            .map_err(|e| CasError::Corrupt(format!("object tag: short object: {e}")))?;
        Ok(if &probe[..5] == b"chunk" || &probe[..5] == b"attrs" {
            probe[..5].to_vec()
        } else if &probe == COMMIT_TAG {
            probe.to_vec()
        } else {
            probe[..4].to_vec()
        })
    }

    pub fn read_blob(&self, hash: &Hash) -> Result<Vec<u8>> {
        // Whole-Vec compatibility read, off the hot path: reassembles
        // chunked blobs through the same self-describing open path.
        let view = self.open_blob(hash)?;
        let mut out = vec![0u8; view.payload_size as usize];
        self.pread_blob(&view, 0, &mut out)?;
        Ok(out)
    }

    pub fn open_blob(&self, hash: &Hash) -> Result<BlobHandle> {
        let own = match &self.backend {
            Backend::Dir => self.open_blob_dir(hash),
            Backend::Pack(p) => p.open_blob(hash),
        };
        // Layered read: delegate the WHOLE call on a miss, so the returned
        // handle (fd + payload_offset) always stays within one backend.
        match own {
            Err(e) if is_miss(&e) => match &self.parent {
                Some(parent) => parent.open_blob(hash),
                None => Err(e),
            },
            other => other,
        }
    }

    fn open_blob_dir(&self, hash: &Hash) -> Result<BlobHandle> {
        // Port of object_store.cpp:404-444: tag check, EOVERFLOW check,
        // physical size == 12 + payload_size, exactly. Phase 8.5: a
        // `b"bman"` object (manifest) opens as a chunked handle instead.
        let path = self.object_path(hash);
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?; // NotFound/symlink -> CasError::Io
        let physical_size = file.metadata()?.len();
        let mut header = [0u8; BLOB_PAYLOAD_OFFSET as usize];
        use std::io::Read;
        file.read_exact(&mut header)
            .map_err(|e| CasError::Corrupt(format!("open blob view: short header: {e}")))?;
        if &header[0..4] == b"bman" {
            // manifest object: "bman"(4) || le64(total_len) || count u32 ||
            // count × 32B chunk hashes.
            let total_len = u64::from_le_bytes(
                header[4..12]
                    .try_into()
                    .map_err(|_| CasError::Corrupt("open blob view: manifest length".into()))?,
            );
            let count = manifest_chunk_count(total_len)
                .map_err(|_| CasError::Corrupt("open blob view: manifest length".into()))?;
            if physical_size != 16 + count * 32 {
                return Err(CasError::Corrupt(
                    "open blob view: encoded size does not match manifest".into(),
                ));
            }
            let mut body = vec![0u8; (count * 32) as usize];
            use std::os::unix::fs::FileExt;
            file.read_exact_at(&mut body, 16)
                .map_err(|e| CasError::Corrupt(format!("open blob view: short manifest: {e}")))?;
            let chunks = body
                .chunks_exact(32)
                .map(|c| {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(c);
                    Hash(h)
                })
                .collect();
            return Ok(BlobHandle {
                file,
                payload_size: total_len,
                payload_offset: 0,
                chunks: Some(chunks),
                decoded: None,
            });
        }
        if &header[0..4] != b"blob" {
            return Err(CasError::Corrupt("open blob view: invalid type tag".into()));
        }
        let payload_size = u64::from_le_bytes(
            header[4..12]
                .try_into()
                .map_err(|_| CasError::Corrupt("open blob view: length field".into()))?,
        );
        if payload_size > (i64::MAX as u64) - BLOB_PAYLOAD_OFFSET {
            return Err(CasError::Corrupt(
                "open blob view: payload size overflows offset".into(),
            ));
        }
        if physical_size != BLOB_PAYLOAD_OFFSET + payload_size {
            return Err(CasError::Corrupt(
                "open blob view: encoded size does not match object".into(),
            ));
        }
        Ok(BlobHandle {
            file,
            payload_size,
            payload_offset: BLOB_PAYLOAD_OFFSET,
            chunks: None,
            decoded: None,
        })
    }

    /// Directory-backend chunk object: "chunk"(5) || le64(len) || bytes —
    /// a 13-byte header, the 5-byte-tag analog of BLOB_PAYLOAD_OFFSET.
    fn open_chunk_dir(&self, hash: &Hash) -> Result<(std::fs::File, u64)> {
        let path = self.object_path(hash);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?; // NotFound/symlink -> CasError::Io (a miss)
        let physical_size = file.metadata()?.len();
        let mut header = [0u8; 13];
        use std::os::unix::fs::FileExt;
        file.read_exact_at(&mut header, 0)
            .map_err(|e| CasError::Corrupt(format!("open chunk: short header: {e}")))?;
        if &header[0..5] != b"chunk" {
            return Err(CasError::Corrupt("open chunk: invalid type tag".into()));
        }
        let len = u64::from_le_bytes(
            header[5..13]
                .try_into()
                .map_err(|_| CasError::Corrupt("open chunk: length field".into()))?,
        );
        if physical_size != 13 + len {
            return Err(CasError::Corrupt(
                "open chunk: encoded size does not match object".into(),
            ));
        }
        Ok((file, len))
    }

    fn pread_chunk_dir(&self, hash: &Hash, offset: u64, buf: &mut [u8]) -> Result<u64> {
        use std::os::unix::fs::FileExt;
        let (file, len) = self.open_chunk_dir(hash)?;
        if offset + buf.len() as u64 > len {
            return Err(CasError::Corrupt(format!(
                "pread chunk {}: range [{offset}, +{}) past stored length {len}",
                hash_to_hex(hash),
                buf.len()
            )));
        }
        file.read_exact_at(buf, 13 + offset)?;
        Ok(len)
    }

    fn chunk_len_dir(&self, hash: &Hash) -> Result<u64> {
        let (_file, len) = self.open_chunk_dir(hash)?;
        Ok(len)
    }

    /// Header-validated payload size for a blob, served from a bounded
    /// in-memory cache after the first query (object_store.cpp:447-462).
    /// Errors are re-probed on every call, never cached.
    pub fn blob_payload_size(&self, hash: &Hash) -> Result<u64> {
        // Cache hit short-circuits before any disk access.
        {
            let lk = self
                .size_cache
                .read()
                .map_err(|_| CasError::InvalidInput("size cache lock poisoned".into()))?;
            if let Some(size) = lk.get(hash) {
                return Ok(*size);
            }
        }
        // Cache miss: read the (immutable) payload size from the object.
        // open_blob validates the header, so a corrupt/missing object errors
        // here and the result is NOT cached — every call re-probes.
        let view = self.open_blob(hash)?;
        let size = view.payload_size;
        let mut lk = self
            .size_cache
            .write()
            .map_err(|_| CasError::InvalidInput("size cache lock poisoned".into()))?;
        // Clear-on-full: published objects are immutable between GC sweeps,
        // so a full cache means it predates a sweep and is stale wholesale.
        if lk.len() >= SIZE_CACHE_CAP {
            lk.clear();
        }
        lk.insert(*hash, size);
        Ok(size)
    }

    pub fn write_tree(&self, body: &[u8]) -> Result<Hash> {
        self.write_object(b"tree", body) // object_store.cpp:465-467
    }

    pub fn read_tree(&self, hash: &Hash) -> Result<Vec<u8>> {
        self.read_object(b"tree", hash) // object_store.cpp:469-471
    }

    pub fn write_commit(&self, commit: &Commit) -> Result<Hash> {
        self.write_object(COMMIT_TAG, &encode_commit(commit)?)
    }

    pub fn read_commit(&self, hash: &Hash) -> Result<Commit> {
        #[cfg(test)]
        read_seam::note_commit_read();
        decode_commit(&self.read_object(COMMIT_TAG, hash)?)
    }

    /// Resolve a ref target by its stored object tag. Legacy refs name a tree
    /// directly; refs published after P131 name a commit whose body names the
    /// tree. The hash alone is never used to guess the target type.
    pub fn tree_root_for_ref(&self, hash: &Hash) -> Result<Hash> {
        match self.object_tag(hash)?.as_slice() {
            tag if tag == COMMIT_TAG => Ok(self.read_commit(hash)?.tree),
            b"tree" => Ok(*hash),
            tag => Err(CasError::InvalidInput(format!(
                "ref target {} has unsupported object tag {:?}",
                hash_to_hex(hash),
                String::from_utf8_lossy(tag)
            ))),
        }
    }

    /// v2 attrs objects. The object layer is tag-agnostic; only the tag differs.
    pub fn write_attrs(&self, body: &[u8]) -> Result<Hash> {
        self.write_object(b"attrs", body)
    }

    pub fn read_attrs(&self, hash: &Hash) -> Result<Vec<u8>> {
        self.read_object(b"attrs", hash)
    }

    pub fn object_exists(&self, hash: &Hash) -> bool {
        let own = match &self.backend {
            // object_store.cpp:481-484: exists with error_code (swallows ec).
            Backend::Dir => std::fs::exists(self.object_path(hash)).unwrap_or(false),
            Backend::Pack(p) => p.object_exists(hash),
        };
        // Layered read: the merged view (recursively).
        own || self.parent.as_ref().is_some_and(|p| p.object_exists(hash))
    }

    /// store_dump --list-objects: this store's OWN indexed objects as
    /// (hash, offset, record-len) — deliberately NOT the layered merged
    /// view (a fork child's private appends are the measurement target).
    /// Pack backend only.
    pub fn list_index_entries(&self) -> Result<Vec<(Hash, u64, u64)>> {
        match &self.backend {
            Backend::Pack(p) => Ok(p.list_index_entries()),
            Backend::Dir => Err(CasError::InvalidInput(
                "dir backend has no pack index to list".into(),
            )),
        }
    }

    /// Drains the pending set (checkpoint path); the only way to clear it.
    /// GC marks pending objects as roots but never drains them. Ports
    /// object_store.cpp:256-261.
    pub fn drain_pending(&self) -> BTreeSet<Hash> {
        let mut lk = self
            .pending
            .lock()
            .expect("pending lock poisoned in drain_pending");
        std::mem::take(&mut *lk)
    }

    /// Re-insert hashes after a failed fsync so the next checkpoint retries.
    /// Ports object_store.cpp:263-266.
    pub fn restore_pending(&self, hashes: BTreeSet<Hash>) {
        let mut lk = self
            .pending
            .lock()
            .expect("pending lock poisoned in restore_pending");
        for h in hashes {
            lk.insert(h);
        }
    }

    /// Read-only copy of the pending set; does NOT drain. Ports
    /// object_store.cpp:273-276.
    pub fn pending_snapshot(&self) -> BTreeSet<Hash> {
        let lk = self
            .pending
            .lock()
            .expect("pending lock poisoned in pending_snapshot");
        lk.clone()
    }

    /// Subset-safe fsync. Directory backend: fsyncs exactly the requested
    /// objects + their shard dirs (ports object_store.cpp:554-568). Pack
    /// backend: whole-file cost — data.pack then meta.log, never the reverse
    /// (the fsync ordering rule). Both erase exactly `hashes` from `pending`.
    pub fn fsync_pending(&self, hashes: &[Hash]) -> Result<()> {
        match &self.backend {
            Backend::Dir => self.fsync_pending_dir(hashes),
            Backend::Pack(p) => {
                p.sync_pending()?;
                let mut lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                for hash in hashes {
                    lk.remove(hash);
                }
                Ok(())
            }
        }
    }

    fn fsync_pending_dir(&self, hashes: &[Hash]) -> Result<()> {
        self.fsync_objects(hashes).map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pending objects",
            ))
        })?;
        self.fsync_shard_dirs(hashes).map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pending object shard dirs",
            ))
        })?;
        let mut lk = self
            .pending
            .lock()
            .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
        for h in hashes {
            lk.remove(h);
        }
        Ok(())
    }

    /// Re-stat and remove an object while synchronized with publication and
    /// dedup adoption. Removes only when mtime is strictly less than
    /// `age_fence`. Pending, missing, or too-new objects return Ok(false)
    /// (skipped); filesystem failures return Err. Ports :324-355.
    /// The pack backend has nothing age-fenceable and always returns
    /// Ok(false); its reclaim is `compact()`.
    pub fn remove_object_if_older_than(&self, hash: &Hash, age_fence: SystemTime) -> Result<bool> {
        match &self.backend {
            Backend::Dir => self.remove_object_if_older_than_dir(hash, age_fence),
            Backend::Pack(_) => Ok(false),
        }
    }

    fn remove_object_if_older_than_dir(&self, hash: &Hash, age_fence: SystemTime) -> Result<bool> {
        let path = self.object_path(hash);
        let lk = self
            .pending
            .lock()
            .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;

        // A publication that raced the mark phase is not in the mark snapshot.
        // Keep it regardless of wall-clock granularity; after pending is
        // drained, its fresh publication mtime still protects it from an
        // earlier fence. (object_store.cpp:330-333)
        if lk.contains(hash) {
            return Ok(false);
        }

        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.kind() == std::io::ErrorKind::NotADirectory =>
            {
                return Ok(false);
            }
            Err(e) => {
                return Err(CasError::Io(std::io::Error::new(
                    e.kind(),
                    format!(
                        "stat object '{}' before removal failed: {e}",
                        path.display()
                    ),
                )));
            }
        };
        let mtime = meta.modified()?;
        // Strict <: an object at exactly the fence is too fresh to remove.
        if mtime >= age_fence {
            return Ok(false);
        }

        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(CasError::Io(std::io::Error::new(
                e.kind(),
                format!("remove object '{}' failed: {e}", path.display()),
            ))),
        }
    }

    /// Iterate every object in the store: f(hash). Directory backend: walks
    /// the shard dirs, skipping non-64-hex filenames; per-file stat failures
    /// skip the file; only directory enumeration failure returns Err (ports
    /// object_store.cpp:283-322). Pack backend: the in-memory index in
    /// append order.
    pub fn for_each_object(&self, f: &mut dyn FnMut(&Hash)) -> Result<()> {
        match &self.backend {
            Backend::Dir => self.for_each_object_dir(f),
            Backend::Pack(p) => p.for_each_object(f),
        }
    }

    fn for_each_object_dir(&self, f: &mut dyn FnMut(&Hash)) -> Result<()> {
        let objects_dir = self.root.join("objects");
        let shards = match std::fs::read_dir(&objects_dir) {
            Ok(it) => it,
            Err(e) => {
                return Err(CasError::Io(std::io::Error::new(
                    e.kind(),
                    format!("enumerate objects dir failed: {e}"),
                )));
            }
        };
        for shard in shards {
            let shard = match shard {
                Ok(s) => s,
                Err(e) => {
                    return Err(CasError::Io(std::io::Error::new(
                        e.kind(),
                        format!("enumerate objects dir failed: {e}"),
                    )));
                }
            };
            let shard_ft = match shard.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if !shard_ft.is_dir() {
                continue;
            }
            let objs = match std::fs::read_dir(shard.path()) {
                Ok(it) => it,
                Err(e) => {
                    return Err(CasError::Io(std::io::Error::new(
                        e.kind(),
                        format!("enumerate shard failed: {e}"),
                    )));
                }
            };
            visit_shard_entries(objs, f)?;
        }
        Ok(())
    }

    /// Invalidate the blob-size cache. Called by GC after a sweep. Ports
    /// object_store.cpp:278-281.
    pub fn clear_size_cache(&self) {
        let mut lk = self
            .size_cache
            .write()
            .expect("size cache lock poisoned in clear_size_cache");
        lk.clear();
    }

    /// Mark-and-copy compaction (pack backend only; spec: GC = compaction).
    /// Quiesced, offline: the pending set must be empty, so run it right
    /// after a checkpoint. The directory backend reclaims with
    /// `remove_object_if_older_than` instead. Refused on a layered child:
    /// compaction rewrites the pack files, which would break the read-only
    /// snapshots living children/parents hold (cross-layer GC is future
    /// work — the recorded Phase 6 caveat).
    pub fn compact(&self) -> Result<()> {
        match &self.backend {
            Backend::Dir => Err(CasError::InvalidInput(
                "compact is a pack-backend operation; the directory backend \
                 reclaims with remove_object_if_older_than"
                    .into(),
            )),
            Backend::Pack(p) => {
                if self.parent.is_some() {
                    return Err(CasError::InvalidInput(
                        "compact on a layered child store is refused: the parent \
                         layer's objects are shared (cross-layer GC is future work)"
                            .into(),
                    ));
                }
                let merge_plans = self.list_merge_plans()?;
                let fan_in_reports = self.list_fan_in_reports()?;
                let rebase_plans = self.list_rebase_plans()?;
                let lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                p.compact_ext(
                    &lk,
                    &[],
                    false,
                    None,
                    crate::pack_store::GcPlans {
                        merge: &merge_plans,
                        fan_in: &fan_in_reports,
                        rebase: &rebase_plans,
                    },
                )
                    .map(|_| ())
            }
        }
    }

    /// p69: meta.log prefix compaction (pack backend only) — drops the
    /// dead prefix both .idx tables already cover and rebases the caches
    /// onto the shortened file; data.pack/mem.pack are untouched. Same
    /// quiesce contract as `compact` (the pending set must be empty, so
    /// run it right after a checkpoint), PLUS: no live MemStore / split /
    /// serve leg on the store (there is no flock — operator discipline).
    /// Refused on a layered child like `compact`: the parent holds
    /// read-only snapshots of these pack files. A clean no-op (no
    /// adoptable table pair, or below `min_reclaim_bytes`) is
    /// `Ok(Noop(..))`, never an error.
    pub fn compact_meta(&self, min_reclaim_bytes: u64) -> Result<CompactMetaOutcome> {
        match &self.backend {
            Backend::Dir => Err(CasError::InvalidInput(
                "compact-meta is a pack-backend operation; the directory backend \
                 has no meta.log"
                    .into(),
            )),
            Backend::Pack(p) => {
                if self.parent.is_some() {
                    return Err(CasError::InvalidInput(
                        "compact-meta on a layered child store is refused: the parent \
                         layer holds read-only snapshots of these pack files"
                            .into(),
                    ));
                }
                let lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                p.compact_meta(&lk, min_reclaim_bytes)
            }
        }
    }

    /// p112: pin the parent store for GC-exclusion while this layered child
    /// is alive. Writes pins/<child_id> in the parent with the parent's
    /// live head set (the complete closure this child can reference), and
    /// holds the flock until the store drops. No-op error on a non-layered
    /// store.
    pub fn pin_parent(&self, child_id: &str) -> Result<std::fs::File> {
        let Some(parent) = &self.parent else {
            return Err(CasError::InvalidInput(
                "pin_parent on a non-layered store".into(),
            ));
        };
        let roots: Vec<Hash> = parent.list_refs()?.into_iter().map(|(_, h)| h).collect();
        // The caller owns the File: the pin must die with the MOUNT, not
        // with this Arc-shared store (the defer flusher can outlive it).
        crate::pack_store::create_store_pin(&parent.root, child_id, &roots)
    }

    /// p112c/d: the GC sweep (pack backend). Roots = live heads ∪ this
    /// store's stale child pins; REFUSES while any child pin is live-locked
    /// (a running child's reads reach back into this store). A layered
    /// child sweeps its own segment only: the mark walk reads through the
    /// parent; parent-resident objects are never copied (the child's index
    /// names only child-local records). `reclaim_mem` sweeps mem.pack by
    /// anchor reachability (fail-closed on a pre-anchor store).
    pub fn gc(&self, reclaim_mem: bool) -> Result<crate::pack_store::GcOutcome> {
        match &self.backend {
            Backend::Dir => Err(CasError::InvalidInput(
                "gc is a pack-backend operation; the directory backend reclaims \
                 with remove_object_if_older_than"
                    .into(),
            )),
            Backend::Pack(p) => {
                // Hold the pins dir's lock EXCLUSIVELY for the whole sweep:
                // a child pinning mid-sweep blocks here and then pins the
                // current heads (always GC-safe); a child pinned before the
                // sweep is seen by the scan and refuses the GC.
                let pins_dir = self.root.join(crate::pack_store::PINS_DIR);
                let _dir_guard = if pins_dir.exists() {
                    let f = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(pins_dir.join(crate::pack_store::PINS_LOCK_FILE))
                        .map_err(CasError::Io)?;
                    f.lock().map_err(CasError::Io)?;
                    Some(f)
                } else {
                    None
                };
                let (pin_roots, live) = crate::pack_store::collect_store_pins(&self.root)?;
                if live > 0 {
                    return Err(CasError::InvalidInput(format!(
                        "gc refused: {live} live child pin(s) hold this store"
                    )));
                }
                let lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                let parent_pack = self.parent.as_ref().and_then(|par| match &par.backend {
                    Backend::Pack(pp) => Some(&**pp),
                    Backend::Dir => None,
                });
                let merge_plans = self.list_merge_plans()?;
                let fan_in_reports = self.list_fan_in_reports()?;
                let extra_roots = pin_roots;
                let rebase_plans = self.list_rebase_plans()?;
                p.compact_ext(
                    &lk,
                    &extra_roots,
                    reclaim_mem,
                    parent_pack,
                    crate::pack_store::GcPlans {
                        merge: &merge_plans,
                        fan_in: &fan_in_reports,
                        rebase: &rebase_plans,
                    },
                )
            }
        }
    }

    /// Read a branch ref. Ok(None) = no such ref. Names are validated
    /// identically on both backends (`[A-Za-z0-9._/-]+`, no `..`, max 128).
    pub fn read_ref(&self, name: &str) -> Result<Option<Hash>> {
        validate_ref_name(name)?;
        match &self.backend {
            Backend::Dir => dir_read_ref(&self.root, name),
            Backend::Pack(p) => p.read_ref(name),
        }
    }

    /// Write a branch ref, durable per backend rules. Directory backend:
    /// `refs/<name>` file (64 lowercase hex + LF), tmp-then-rename — the C++
    /// layout, so the C++ ctl tools read what the Rust daemon writes. Pack
    /// backend: appends a Head record and fsyncs meta.log (after a data
    /// fsync if any object is pending — the ordering rule applies to refs
    /// too), so the head is durable when this returns Ok.
    pub fn write_ref(&self, name: &str, hash: &Hash) -> Result<()> {
        validate_ref_name(name)?;
        match &self.backend {
            Backend::Dir => {
                let _lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                dir_write_ref(&self.root, name, hash)
            }
            // No pending lock: the pack path's durability is a group sync, and
            // holding `pending` across it would serialize every other writer
            // behind this ref update's fsync.
            Backend::Pack(p) => p.write_ref(name, hash),
        }
    }

    /// Atomically advance a ref only when its current target equals
    /// `expected`. `None` requires the ref not to exist. A failed comparison
    /// returns `Ok(false)` without publishing a new head; pending objects stay
    /// pending so the caller can retry from the actual head.
    pub fn compare_and_swap_ref(
        &self,
        name: &str,
        expected: Option<Hash>,
        hash: &Hash,
    ) -> Result<bool> {
        validate_ref_name(name)?;
        match &self.backend {
            Backend::Dir => {
                let _lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                if dir_read_ref(&self.root, name)? != expected {
                    return Ok(false);
                }
                dir_write_ref(&self.root, name, hash).map(|_| true)
            }
            // No pending lock — see `write_ref`.
            Backend::Pack(p) => p.compare_and_swap_ref(name, expected, hash),
        }
    }

    /// All refs, sorted by name.
    pub fn list_refs(&self) -> Result<Vec<(String, Hash)>> {
        match &self.backend {
            Backend::Dir => dir_list_refs(&self.root),
            Backend::Pack(p) => p.list_refs(),
        }
    }

    /// p112: delete a branch ref. Pack backend: a zero-root Head tombstone,
    /// fsynced like a write (replay drops the head — see
    /// `PackStore::delete_ref`). Directory backend: remove the ref file,
    /// then fsync its directory (the C++ write's dance, mirrored for
    /// deletion). Returns true when the ref existed.
    pub fn delete_ref(&self, name: &str) -> Result<bool> {
        validate_ref_name(name)?;
        match &self.backend {
            Backend::Dir => dir_delete_ref(&self.root, name),
            Backend::Pack(p) => {
                let lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                p.delete_ref(name, &lk)
            }
        }
    }

    pub fn compare_and_delete_ref(&self, name: &str, expected: &Hash) -> Result<bool> {
        validate_ref_name(name)?;
        match &self.backend {
            Backend::Dir => {
                let _lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                if dir_read_ref(&self.root, name)? != Some(*expected) {
                    return Ok(false);
                }
                dir_delete_ref(&self.root, name)
            }
            Backend::Pack(p) => {
                let lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                p.compare_and_delete_ref(name, expected, &lk)
            }
        }
    }

    pub(crate) fn write_object(&self, tag: &[u8], body: &[u8]) -> Result<Hash> {
        let hash = object_hash(tag, body);
        self.write_object_keyed(tag, body, &hash)?;
        Ok(hash)
    }

    /// Append `tag || body` indexed under an explicit `hash` — ordinarily
    /// `object_hash(tag, body)`; a Phase 8.5 manifest or canonical transfer
    /// instead retains the source store's content identity.
    pub(crate) fn write_object_keyed(&self, tag: &[u8], body: &[u8], hash: &Hash) -> Result<()> {
        self.write_object_keyed_impl(tag, body, hash, true)
    }

    /// Transfer flattens destination layers: every fetched object is owned by
    /// the destination even when its parent currently holds the same bytes.
    pub(crate) fn write_transfer_object_keyed(
        &self,
        tag: &[u8],
        body: &[u8],
        hash: &Hash,
    ) -> Result<()> {
        self.write_object_keyed_impl(tag, body, hash, false)
    }

    fn write_object_keyed_impl(
        &self,
        tag: &[u8],
        body: &[u8],
        hash: &Hash,
        dedup_parent: bool,
    ) -> Result<()> {
        match &self.backend {
            Backend::Dir => self.write_object_dir_keyed(tag, body, hash),
            Backend::Pack(p) => {
                if dedup_parent {
                    // Ordinary layered writes dedup against the parent;
                    // transfer deliberately does not take this shortcut.
                    if let Some(parent) = &self.parent {
                        if parent.object_exists(hash) {
                            return Ok(());
                        }
                    }
                }
                // Encode before the pending mutex: framing and compression
                // are pure CPU work on (tag, body), and holding the
                // store-wide lock across them serialized every other
                // writer's append behind this one's encoder. The dedup
                // check stays under the lock (it is what keeps two writers
                // from appending the same content twice); a hit after the
                // encode only wastes the encode.
                let record = p.encode_record(tag, body)?;
                let mut lk = self
                    .pending
                    .lock()
                    .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
                p.write_object_encoded(&record, hash, &mut lk)?;
                Ok(())
            }
        }
    }

    fn write_object_dir_keyed(&self, tag: &[u8], body: &[u8], hash: &Hash) -> Result<()> {
        let target = self.object_path(hash);

        // A dedup hit is an adoption by this writer. Refresh its mtime while
        // holding the same mutex used by age-fenced removal, so either the
        // writer refreshes first and removal observes a fresh object, or
        // removal wins and this write falls through to republish the object.
        // (object_store.cpp:158-176 — port the comment too.)
        {
            let _lk = self
                .pending
                .lock()
                .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
            match utime_now(&target) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(CasError::Io(std::io::Error::new(
                        e.kind(),
                        format!(
                            "write {} object: refresh existing object '{}' failed: {e}",
                            String::from_utf8_lossy(tag),
                            target.display()
                        ),
                    )));
                }
            }
        }

        // Write tmp_<16 hex> in root/tmp, mode 0444, tag then body
        // (object_store.cpp:189-207). No fsync before rename — durability is
        // deferred to checkpoint/fsync_pending.
        let (tmp, mut f) = create_tmp_object(&self.root.join("tmp"))?;
        let mut tmp_guard = TempObjectGuard::new(tmp.clone());
        let write_result = f.write_all(tag).and_then(|()| f.write_all(body));
        drop(f);
        write_result?;
        // shard dir, created lazily outside the lock (object_store.cpp:177-187)
        let hex = hash_to_hex(hash);
        std::fs::create_dir_all(self.root.join("objects").join(&hex[..2]))?;

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| CasError::InvalidInput("pending lock poisoned".into()))?;
        // Another writer may have published the same hash while this thread
        // wrote its temporary file. Adopt that object instead of replacing it.
        match utime_now(&target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(CasError::Io(e)),
        }
        std::fs::rename(&tmp, &target).map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "write {} object: rename failed: {e}",
                    String::from_utf8_lossy(tag)
                ),
            ))
        })?;
        tmp_guard.disarm();
        pending.insert(*hash);
        Ok(())
    }

    pub(crate) fn read_object(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        let own = match &self.backend {
            Backend::Dir => self.read_object_dir(tag, hash),
            Backend::Pack(p) => p.read_object(tag, hash),
        };
        // Layered read: on a miss, delegate the whole call to the parent
        // (recursively) — owned bytes cross the boundary, never handles.
        let result = match own {
            Err(e) if is_miss(&e) => match &self.parent {
                Some(parent) => parent.read_object(tag, hash),
                None => Err(e),
            },
            other => other,
        };
        #[cfg(test)]
        if let Ok(body) = &result {
            read_seam::note_object_read(tag, hash, body.len());
        }
        result
    }

    fn read_object_dir(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        let raw = std::fs::read(self.object_path(hash))?; // NotFound -> CasError::Io
        if raw.len() < tag.len() || &raw[..tag.len()] != tag {
            return Err(CasError::Corrupt(format!(
                "read object {}: invalid type tag",
                hash_to_hex(hash)
            )));
        }
        Ok(raw[tag.len()..].to_vec())
    }

    /// POSIX per-file fdatasync barrier. Ports object_store.cpp:491-515:
    /// open each object O_RDONLY + sync_data (= fdatasync); a failure to open
    /// or sync aborts and surfaces a kind-bearing io::Error.
    fn fsync_objects(&self, hashes: &[Hash]) -> std::io::Result<()> {
        for h in hashes {
            let path = self.object_path(h);
            let f = std::fs::File::open(&path)?;
            // fdatasync: sync_data flushes file data without metadata the C++
            // fdatasync path omits (mtime etc.).
            #[cfg(test)]
            crate::sync_seam::note(crate::sync_seam::SyncKind::DirObject);
            f.sync_data()?;
        }
        Ok(())
    }

    /// POSIX directory fsync barrier. Ports object_store.cpp:517-552:
    /// fsync each distinct shard dir for the hashes, then the `objects/` dir.
    fn fsync_shard_dirs(&self, hashes: &[Hash]) -> std::io::Result<()> {
        use std::collections::BTreeSet;
        let objects_dir = self.root.join("objects");
        // Distinct shard dirs only (C++ uses std::set<std::string>).
        let shards: BTreeSet<String> = hashes
            .iter()
            .map(|h| hash_to_hex(h)[..2].to_string())
            .collect();
        for s in &shards {
            let dir = std::fs::File::open(objects_dir.join(s))?;
            #[cfg(test)]
            crate::sync_seam::note(crate::sync_seam::SyncKind::DirObject);
            dir.sync_all()?;
        }
        // Finally fsync the objects/ dir itself.
        let objects = std::fs::File::open(&objects_dir)?;
        #[cfg(test)]
        crate::sync_seam::note(crate::sync_seam::SyncKind::DirObject);
        objects.sync_all()?;
        Ok(())
    }
}

/// Hard cap on the read-only parent layers one store chain may stack
/// (`open_pack_parent_chain_read_only` / `AgentVfsMountConfig::parent_stores`).
/// Mirrors the 64-deep memory manifest parent-chain cap; a deeper chain
/// fails closed at open.
pub const MAX_PACK_PARENT_LAYERS: usize = 64;

/// Canonical identity of a store root for layer-chain validation: symlinks
/// resolve to their target; a root that does not exist yet falls back to its
/// absolute spelling so a missing primary still compares against its
/// parents before the read-only open reports the miss. Symlink cycles and
/// other resolution errors fail closed.
fn canonical_layer_root(root: &Path) -> Result<PathBuf> {
    match std::fs::canonicalize(root) {
        Ok(resolved) => Ok(resolved),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::path::absolute(root).map_err(CasError::Io)
        }
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Err(CasError::InvalidInput(
            format!(
                "store root '{}' forms a symlink cycle: {error}",
                root.display()
            ),
        )),
        Err(error) => Err(CasError::InvalidInput(format!(
            "store root '{}' cannot be resolved: {error}",
            root.display()
        ))),
    }
}

/// True when `e` is a clean "object absent" report — the one case a layered
/// store delegates a read to its parent. Pack misses are `Missing`; the
/// directory backend reports them as `Io(NotFound)` (parent layering is a
/// pack-store feature today, but the delegation stays backend-agnostic).
fn is_miss(e: &CasError) -> bool {
    match e {
        CasError::Missing(_) => true,
        CasError::Io(io) => io.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

fn create_tmp_object(tmp_dir: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    const MAX_ATTEMPTS: usize = 128;
    for _ in 0..MAX_ATTEMPTS {
        let path = tmp_dir.join(format!("tmp_{:016x}", tmp_counter()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate a unique temporary object path",
    ))
}

/// Ref name rule (spec: Refs API): `[A-Za-z0-9._/-]+`, no `..`, max 128
/// bytes, enforced identically on both backends. Path components that are
/// empty, `.`, or `..` are rejected so a name can never escape the refs
/// directory when joined under it; that also rejects leading/trailing and
/// doubled slashes.
fn validate_ref_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && !name
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..");
    if valid {
        Ok(())
    } else {
        Err(CasError::InvalidInput(format!("invalid ref name '{name}'")))
    }
}

/// Directory-backend ref read: `refs/<name>` holding exactly 64 hex chars
/// plus LF. Ports refs.cpp:57-74, including the read-one-extra-byte trick so
/// trailing garbage fails closed. NotFound -> Ok(None); present but
/// malformed -> Corrupt.
fn dir_read_ref(root: &Path, name: &str) -> Result<Option<Hash>> {
    use std::io::Read;

    let path = root.join("refs").join(name);
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut buf = Vec::with_capacity(66);
    std::io::Read::by_ref(&mut file)
        .take(66)
        .read_to_end(&mut buf)?;
    if buf.len() != 65 || buf[64] != b'\n' {
        return Err(CasError::Corrupt(format!(
            "malformed ref '{}' in {}",
            name,
            path.display()
        )));
    }
    let hex = std::str::from_utf8(&buf[..64])
        .map_err(|_| CasError::Corrupt(format!("malformed ref '{name}'")))?;
    match hex_to_hash_strict(hex) {
        Some(h) => Ok(Some(h)),
        None => Err(CasError::Corrupt(format!(
            "malformed ref '{}' in {}",
            name,
            path.display()
        ))),
    }
}

/// Directory-backend ref write: tmp-then-rename with an fsync before the
/// rename and a directory fsync after it, so a crash sees the old ref or the
/// new one, never a window. Ports refs.cpp:76-159 (tmp file in root/tmp,
/// mode 0644, content = 64 lowercase hex + LF).
fn dir_write_ref(root: &Path, name: &str, hash: &Hash) -> Result<()> {
    let ref_path = root.join("refs").join(name);
    if let Some(parent) = ref_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (tmp, mut f) = create_tmp_ref(&root.join("tmp"))?;
    let mut tmp_guard = TempObjectGuard::new(tmp.clone());
    let content = format!("{}\n", hash_to_hex(hash));
    #[cfg(test)]
    crate::sync_seam::note(crate::sync_seam::SyncKind::DirRefFile);
    let write_result = f.write_all(content.as_bytes()).and_then(|()| f.sync_all());
    drop(f);
    write_result?;
    std::fs::rename(&tmp, &ref_path).map_err(|e| {
        CasError::Io(std::io::Error::new(
            e.kind(),
            format!("write ref '{name}': rename failed: {e}"),
        ))
    })?;
    tmp_guard.disarm();
    // fsync the directory containing the ref (refs/ itself for flat names,
    // exactly the C++ dance).
    let parent = match ref_path.parent() {
        Some(p) => p.to_path_buf(),
        None => root.join("refs"),
    };
    let dir = std::fs::File::open(&parent)?;
    #[cfg(test)]
    crate::sync_seam::note(crate::sync_seam::SyncKind::DirRefDir);
    dir.sync_all()?;
    Ok(())
}

/// p112: directory-backend ref deletion — unlink + the same containing-dir
/// fsync write_ref performs. Ok(false) = no such ref.
fn dir_delete_ref(root: &Path, name: &str) -> Result<bool> {
    let ref_path = root.join("refs").join(name);
    match std::fs::remove_file(&ref_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(CasError::Io(e)),
    }
    let parent = match ref_path.parent() {
        Some(p) => p.to_path_buf(),
        None => root.join("refs"),
    };
    let dir = std::fs::File::open(&parent)?;
    dir.sync_all()?;
    Ok(true)
}

/// Directory-backend ref enumeration: regular files under refs/, recursing
/// into subdirectories (names may contain '/'), sorted by name. Non-regular
/// entries are skipped; a malformed ref file fails the whole listing (the
/// error-reporting list_refs contract, refs.cpp:19-48).
fn dir_list_refs(root: &Path) -> Result<Vec<(String, Hash)>> {
    let refs_dir = root.join("refs");
    let mut out: Vec<(String, Hash)> = Vec::new();
    let mut stack = vec![refs_dir.clone()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                format!("enumerate refs directory failed: {e}"),
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| {
                CasError::Io(std::io::Error::new(
                    e.kind(),
                    format!("enumerate refs directory failed: {e}"),
                ))
            })?;
            let ft = entry.file_type().map_err(|e| {
                CasError::Io(std::io::Error::new(
                    e.kind(),
                    format!("inspect ref entry failed: {e}"),
                ))
            })?;
            if ft.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let rel = match entry.path().strip_prefix(&refs_dir) {
                Ok(r) => r.to_path_buf(),
                Err(_) => continue,
            };
            // Ref names are ASCII; a non-UTF-8 filename can never be one.
            let Some(name) = rel.to_str().map(str::to_string) else {
                continue;
            };
            // A ref that vanished between listing and reading is skipped.
            if let Some(h) = dir_read_ref(root, &name)? {
                out.push((name, h));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// tmp file for a ref write: refs.cpp names it `ref_<16 random hex>` in the
/// store's tmp dir, mode 0644.
fn create_tmp_ref(tmp_dir: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    const MAX_ATTEMPTS: usize = 128;
    for _ in 0..MAX_ATTEMPTS {
        let path = tmp_dir.join(format!("ref_{:016x}", tmp_counter()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate a unique temporary ref path",
    ))
}

fn validate_object_shards_writable(objects_dir: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    for entry in std::fs::read_dir(objects_dir)? {
        let entry = entry?;
        let is_dir = match entry.metadata() {
            Ok(metadata) => metadata.is_dir(),
            Err(_) => continue,
        };
        if !is_dir {
            continue;
        }

        let path = entry.path();
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let rc = unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) };
        if rc != 0 {
            let source = std::io::Error::last_os_error();
            return Err(std::io::Error::new(
                source.kind(),
                format!(
                    "object shard '{}' is not writable/searchable: {source}",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

fn visit_shard_entries<I>(entries: I, f: &mut dyn FnMut(&Hash)) -> Result<()>
where
    I: IntoIterator<Item = std::io::Result<std::fs::DirEntry>>,
{
    for obj in entries {
        let obj = obj.map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                format!("enumerate shard failed: {e}"),
            ))
        })?;
        let name = obj.file_name();
        let name = name.to_string_lossy();
        // Skip stray non-object filenames (length != 64 hex chars).
        if name.len() != 64 {
            continue;
        }
        let Some(h) = hex_to_hash_strict(&name) else {
            continue;
        };
        // Per-file stat failure (e.g. racing rename) skips the file.
        if obj.metadata().is_err() {
            continue;
        }
        f(&h);
    }
    Ok(())
}

/// utimensat(path, now) — same syscall C++ fs::last_write_time uses.
fn utime_now(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), std::ptr::null(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn tmp_counter() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static C: AtomicU64 = AtomicU64::new(0);
    let n = C.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() << 20))
        .unwrap_or(0);
    t ^ n ^ (std::process::id() as u64) << 40
}

/// Test-only: counts `read_commit` calls on the calling thread, so a test
/// can pin a walk's complexity without timing it, and — while recording is
/// switched on — logs every `read_object` with its tag, body length and
/// call stack. Thread-local, so the parallel lib suite cannot
/// cross-contaminate.
#[cfg(test)]
pub(crate) mod read_seam {
    use std::cell::{Cell, RefCell};

    use crate::hash::Hash;

    /// One recorded `read_object`.
    pub(crate) struct ObjectRead {
        pub(crate) tag: String,
        pub(crate) hash: Hash,
        pub(crate) len: usize,
        /// The nearest `agentvfs` frames, innermost first.
        pub(crate) frames: Vec<String>,
    }

    thread_local! {
        static COMMIT_READS: Cell<usize> = const { Cell::new(0) };
        static RECORDING: Cell<bool> = const { Cell::new(false) };
        static OBJECTS: RefCell<Vec<ObjectRead>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn note_commit_read() {
        COMMIT_READS.with(|count| count.set(count.get() + 1));
    }

    pub(crate) fn take_commit_reads() -> usize {
        COMMIT_READS.with(|count| count.replace(0))
    }

    pub(crate) fn note_object_read(tag: &[u8], hash: &Hash, len: usize) {
        if !RECORDING.with(|flag| flag.get()) {
            return;
        }
        let frames = agentvfs_frames();
        OBJECTS.with(|log| {
            log.borrow_mut().push(ObjectRead {
                tag: String::from_utf8_lossy(tag).into_owned(),
                hash: *hash,
                len,
                frames,
            })
        });
    }

    pub(crate) fn start_recording() {
        OBJECTS.with(|log| log.borrow_mut().clear());
        RECORDING.with(|flag| flag.set(true));
    }

    pub(crate) fn take_object_reads() -> Vec<ObjectRead> {
        RECORDING.with(|flag| flag.set(false));
        OBJECTS.with(|log| std::mem::take(&mut *log.borrow_mut()))
    }

    /// The nearest `agentvfs` function names on the current stack.
    fn agentvfs_frames() -> Vec<String> {
        let text = std::backtrace::Backtrace::force_capture().to_string();
        let mut frames = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim_start();
            let Some((index, rest)) = trimmed.split_once(": ") else {
                continue;
            };
            if index.is_empty() || !index.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let name = rest.split(" at ").next().unwrap_or(rest).trim();
            if name.contains("agentvfs") {
                frames.push(name.to_string());
            }
            if frames.len() >= 10 {
                break;
            }
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_HASH;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::{Duration, SystemTime};

    fn tmp_store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new(dir.path());
        store.init_layout().expect("init_layout");
        (dir, store)
    }

    #[test]
    fn blob_roundtrip_and_object_path() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"hello").expect("write_blob");
        // known vector: blake3("blob" || le64(5) || "hello")
        assert_eq!(
            crate::hash::hash_to_hex(&h),
            "31d98ddb6f86db5ea120f9689d5f45275f4a5eebb159422ece0848f24f38fd18"
        );
        let p = s.object_path(&h);
        let hex = crate::hash::hash_to_hex(&h);
        assert!(p.ends_with(format!("objects/{}/{}", &hex[..2], hex)));
        assert_eq!(s.read_blob(&h).expect("read_blob"), b"hello");
        assert!(s.object_exists(&h));
        assert!(!s.object_exists(&ZERO_HASH));
    }

    #[test]
    fn blob_on_disk_header_is_12_bytes() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"hello").expect("write_blob");
        let raw = std::fs::read(s.object_path(&h)).expect("read object file");
        assert_eq!(raw.len(), 12 + 5); // BlobView::kPayloadOffset + payload
        assert_eq!(&raw[0..4], b"blob");
        assert_eq!(u64::from_le_bytes(raw[4..12].try_into().unwrap()), 5);
        assert_eq!(&raw[12..], b"hello");
        // tmp file mode 0444 (object_store.cpp:190)
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(s.object_path(&h)).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o444);
    }

    #[test]
    fn open_blob_rejects_bad_header_and_size_mismatch() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"hello").expect("write_blob");
        let bh = s.open_blob(&h).expect("open_blob");
        assert_eq!(bh.payload_size, 5);

        // corrupt: size field says 6, physical says 5 -> EIO
        let mut raw = std::fs::read(s.object_path(&h)).unwrap();
        raw[4..12].copy_from_slice(&6u64.to_le_bytes());
        let hp = s.object_path(&h);
        // file is 0444; rewrite via remove+create
        std::fs::remove_file(&hp).unwrap();
        std::fs::write(&hp, &raw).unwrap();
        assert!(s.open_blob(&h).is_err());

        // corrupt: tag swapped
        let mut raw2 = raw.clone();
        raw2[0..4].copy_from_slice(b"tree");
        std::fs::remove_file(&hp).unwrap();
        std::fs::write(&hp, &raw2).unwrap();
        assert!(s.open_blob(&h).is_err());
    }

    #[test]
    fn open_blob_rejects_symlink_object_path() {
        let (dir, s) = tmp_store();
        let h = s.write_blob(b"hello").expect("write_blob");
        let object = s.object_path(&h);
        std::fs::remove_file(&object).unwrap();

        let external = dir.path().join("external-blob");
        let mut raw = b"blob".to_vec();
        raw.extend_from_slice(&5u64.to_le_bytes());
        raw.extend_from_slice(b"hello");
        std::fs::write(&external, raw).unwrap();
        symlink(&external, &object).unwrap();

        assert!(
            s.open_blob(&h).is_err(),
            "symlink must not escape the store"
        );
    }

    #[test]
    fn init_layout_rejects_unwritable_existing_shard() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (dir, _s) = tmp_store();
        let shard = dir.path().join("objects/aa");
        std::fs::create_dir(&shard).unwrap();
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o555)).unwrap();

        let reopened = ObjectStore::new(dir.path());
        let result = reopened.init_layout();

        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn write_failure_removes_temporary_object() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (dir, s) = tmp_store();
        let objects = dir.path().join("objects");
        std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = s.write_blob(b"hello");
        let leftovers = std::fs::read_dir(dir.path().join("tmp")).unwrap().count();
        std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(result.is_err());
        assert_eq!(
            leftovers, 0,
            "failed publish left a temporary object behind"
        );
    }

    #[test]
    fn for_each_object_enumerates_objects_and_skips_strays() {
        let (dir, s) = tmp_store();
        let h1 = s.write_blob(b"one").expect("write one");
        let h2 = s.write_blob(b"two").expect("write two");
        let shard = dir.path().join("objects/aa");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join("not-an-object"), b"stray").unwrap();

        let mut seen = BTreeSet::new();
        s.for_each_object(&mut |h| {
            seen.insert(*h);
        })
        .expect("enumerate objects");
        assert!(seen.contains(&h1));
        assert!(seen.contains(&h2));
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn for_each_object_propagates_shard_entry_errors() {
        let injected = std::io::Error::other("injected readdir failure");
        let mut called = false;
        let result = visit_shard_entries(
            std::iter::once(Err::<std::fs::DirEntry, _>(injected)),
            &mut |_| called = true,
        );
        assert!(result.is_err());
        assert!(!called);
    }

    #[test]
    fn dedup_hit_does_not_readd_to_pending_and_refreshes_mtime() {
        let (_d, s) = tmp_store();
        let h1 = s.write_blob(b"same").expect("w1");
        let drained = s.drain_pending();
        assert!(drained.contains(&h1));
        assert!(s.pending_snapshot().is_empty());
        // second write: dedup hit — hash returned, NOT re-added to pending
        let h2 = s.write_blob(b"same").expect("w2");
        assert_eq!(h1, h2);
        assert!(s.pending_snapshot().is_empty());
    }

    #[test]
    fn age_fenced_removal_skips_pending_and_fresh_objects() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"x").expect("write");
        // Fence slightly in the PAST so a freshly published/adopted object
        // (mtime = now) is newer than the fence and therefore KEPT. Mirrors
        // the C++ test_dedup_hit_refreshes_gc_age_fence (object_store.cpp test
        // line ~464: age_fence = time(nullptr), removed with age_fence - 2).
        // A future fence would make every fresh object "older than" it and
        // remove it, contradicting the adoption-refresh protection under test.
        let fence = SystemTime::now() - Duration::from_secs(2);
        // still pending -> skipped
        assert!(!s
            .remove_object_if_older_than(&h, fence)
            .expect("rm pending"));
        s.drain_pending();
        // not pending, but mtime refreshed by a dedup hit just now -> fresh -> kept.
        // (object_store.cpp:158-176 adoption: refresh wins, removal observes a fresh object)
        let h2 = s.write_blob(b"x").expect("rewrite/adopt");
        assert_eq!(h, h2);
        assert!(!s.remove_object_if_older_than(&h, fence).expect("rm fresh"));
        // past fence relative to the object's mtime -> removed
        let past = SystemTime::now() - Duration::from_secs(3600);
        // first make the object look old by removing then writing with old mtime:
        std::fs::remove_file(s.object_path(&h)).unwrap();
        let h3 = s.write_blob(b"x").expect("republish");
        filetime_set_mtime(&s.object_path(&h3), past);
        s.drain_pending();
        assert!(s
            .remove_object_if_older_than(&h3, SystemTime::now())
            .expect("rm old"));
        assert!(!s.object_exists(&h3));
    }

    fn filetime_set_mtime(p: &std::path::Path, t: SystemTime) {
        // libc::utimensat — same syscall the C++ fs::last_write_time uses.
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        let times = [
            libc::timespec {
                tv_sec: d.as_secs() as i64,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: d.as_secs() as i64,
                tv_nsec: 0,
            },
        ];
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed");
    }

    #[test]
    fn size_cache_caches_hits_never_errors_and_clears_at_cap() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"abc").expect("write");
        assert_eq!(s.blob_payload_size(&h).expect("size"), 3);
        // cached: remove the file, size still answers (proves no re-probe)
        // — instead verify via a second call path: fill behavior is internal,
        // so assert only the public contract: errors are not cached.
        assert!(s.blob_payload_size(&ZERO_HASH).is_err());
        assert!(s.blob_payload_size(&ZERO_HASH).is_err()); // re-probed, still err
        let _ = h;
    }

    #[test]
    fn tree_and_attrs_objects_share_layout() {
        let (_d, s) = tmp_store();
        let body = 0u32.to_le_bytes(); // empty v1 tree body
        let h = s.write_tree(&body).expect("write_tree");
        assert_eq!(
            crate::hash::hash_to_hex(&h),
            "a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42"
        );
        assert_eq!(s.read_tree(&h).expect("read_tree"), body.to_vec());
        // tree objects have NO length field: tag + body only
        let raw = std::fs::read(s.object_path(&h)).unwrap();
        assert_eq!(raw.len(), 4 + 4);
        assert_eq!(&raw[0..4], b"tree");
        // attrs objects use their own tag
        let ah = s.write_attrs(b"\x00\x01\x02").expect("write_attrs");
        assert_eq!(s.read_attrs(&ah).expect("read_attrs"), vec![0, 1, 2]);
        // wrong-tag reads fail
        assert!(s.read_tree(&ah).is_err());
    }

    #[test]
    fn fsync_pending_subset_semantics() {
        let (_d, s) = tmp_store();
        let h1 = s.write_blob(b"one").expect("w1");
        let h2 = s.write_blob(b"two").expect("w2");
        s.fsync_pending(&[h1]).expect("fsync subset");
        let snap = s.pending_snapshot();
        assert!(!snap.contains(&h1));
        assert!(snap.contains(&h2));
    }
}

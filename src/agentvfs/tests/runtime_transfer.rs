//! Runtime-linked commit transfer integration tests: the AVC4
//! runtime-compatibility block end to end, the loud `ClosureMode::FsOnly`
//! refusal for runtime-linked commits, the AVPB0001 FS+Mem bundle (dense
//! and sparse-v4 memory closures) across independent store pairs, thin /
//! range / resume / tamper fetch discipline, the restart+GC closure, and
//! the pure `RuntimeReusePolicy` verdicts derived from real stores.
//!
//! No KVM, no QEMU, no Firecracker: every snapshot fixture is synthesized
//! through the public codecs (`encode_manifest` / `encode_sparse_manifest`)
//! and landed through the same record shapes the real capture paths write.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use agentvfs::commit::{
    decode_commit, encode_commit, runtime_reuse, Commit, RuntimeCompat, RuntimeReuseBlock,
    RuntimeReuseDecision, RuntimeReuseInputs, MAX_RUNTIME_COMPAT_STR_BYTES, MAX_RUNTIME_VCPUS,
};
use agentvfs::error::Result;
use agentvfs::hash::{object_hash, Hash, ZERO_HASH};
use agentvfs::memsnap::{
    encode_manifest, encode_sparse_manifest, is_mem_closure_tag, load_manifest,
    verify_memory_closure, zero_chunk_hash, BlockManifest, Manifest, SparseBlock, SparseManifest,
    SparseRun, CHUNK_TAG, MANIFEST_VERSION_BITMAP, MANIFEST_VERSION_FC,
    MMAN_TAG, MTAIL_TAG, PAGE_SIZE,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::MemStore;
use agentvfs::transfer::{
    export_commit_artifact, export_commit_bundle, fetch_commit,
    fetch_commit_bundle, read_commit_bundle_header, ClosureMode, FileArtifactSource,
};
use agentvfs::tree_serialize::serialize_working_tree_v2;
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};
use agentvfs::CasError;

// -- fixtures -----------------------------------------------------------------

/// One pack root shared by the FS store and the mem store — the production
/// layout both halves use.
fn pack_store(version: &[u8; 2]) -> (tempfile::TempDir, ObjectStore, MemStore) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("version"), version).unwrap();
    let store = ObjectStore::new_pack(&root);
    store.init_layout().unwrap();
    let mem = MemStore::open(&root).unwrap();
    (dir, store, mem)
}

fn fs_history(store: &ObjectStore) -> (Hash, Hash) {
    let blob = store.write_blob(b"payload").unwrap();
    let wt = WorkingTree::new();
    wt.upsert(
        b"/file",
        Entry {
            kind: EntryKind::Blob,
            hash: blob,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let base_tree = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap();
    let base = store
        .write_commit(&Commit::new(base_tree, Vec::new(), 11))
        .unwrap();
    wt.upsert(
        b"/extra",
        Entry {
            kind: EntryKind::Blob,
            hash: store.write_blob(b"extra").unwrap(),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let head_tree = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap();
    let head = store
        .write_commit(&Commit::new(head_tree, vec![base], 12))
        .unwrap();
    (base, head)
}

/// `fs_history` with the base file sized past one FS chunk (1 MiB), so the
/// bundle's filesystem section is itself multi-megabyte.
fn fs_history_large(store: &ObjectStore, blob_len: usize) -> (Hash, Hash) {
    let blob = store.write_blob(&vec![7u8; blob_len]).unwrap();
    let wt = WorkingTree::new();
    wt.upsert(
        b"/file",
        Entry {
            kind: EntryKind::Blob,
            hash: blob,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let base_tree = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap();
    let base = store
        .write_commit(&Commit::new(base_tree, Vec::new(), 21))
        .unwrap();
    wt.upsert(
        b"/extra",
        Entry {
            kind: EntryKind::Blob,
            hash: store.write_blob(b"extra").unwrap(),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let head_tree = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap();
    let head = store
        .write_commit(&Commit::new(head_tree, vec![base], 22))
        .unwrap();
    (base, head)
}

fn page(fill: u8, salt: u64) -> [u8; 4096] {
    let mut p = [fill; 4096];
    p[..8].copy_from_slice(&salt.to_le_bytes());
    p
}

fn chunk_body(p: &[u8; 4096]) -> Vec<u8> {
    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
    body.extend_from_slice(p);
    body
}

fn tail_body(bytes: &[u8]) -> Vec<u8> {
    let mut body = (bytes.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(bytes);
    body
}

/// A legal QEMU-style stream prefix for the dense (v1/v2) manifests: the
/// decoders pin only the first eight bytes (magic + version 3).
fn qemu_prefix() -> Vec<u8> {
    let mut prefix = 0x5145_564du32.to_be_bytes().to_vec(); // "QEVM"
    prefix.extend_from_slice(&3u32.to_be_bytes());
    prefix.push(0x07);
    prefix.extend_from_slice(&4u32.to_be_bytes());
    prefix.extend_from_slice(b"qemx");
    prefix
}

fn dense_manifest(
    version: u32,
    prefix: Vec<u8>,
    page_hashes: Vec<Hash>,
    tail: Hash,
    fs_root: Hash,
) -> Manifest {
    Manifest {
        version,
        prefix,
        section_id: 1,
        instance_id: 2,
        version_id: 3,
        blocks: vec![BlockManifest {
            name: if version == MANIFEST_VERSION_FC {
                b"fc-mem".to_vec()
            } else {
                b"pc.ram".to_vec()
            },
            used_length: page_hashes.len() as u64 * PAGE_SIZE,
            page_hashes,
        }],
        tail_hash: tail,
        branch: "main".into(),
        fs_root,
    }
}

/// The zero-page chunk record body (`le64(4096) ‖ 4096 zero bytes`) — the
/// tests cannot reach the pub(crate) builder, so they frame it themselves.
fn zero_chunk_body() -> Vec<u8> {
    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
    body.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
    body
}

/// Land one dense snapshot (chunks + mtail + manifest) exactly like the
/// capture paths do: the zero chunk prime, anchor first, records, commit.
fn seed_dense_snapshot(
    mem: &mut MemStore,
    fs_root: Hash,
    pages: &[Option<[u8; 4096]>],
) -> Result<Hash> {
    let zero = zero_chunk_hash();
    mem.write_record(CHUNK_TAG, &zero_chunk_body())?;
    let mut page_hashes = Vec::new();
    for slot in pages {
        page_hashes.push(match slot {
            Some(p) => mem.write_record(CHUNK_TAG, &chunk_body(p))?,
            None => zero,
        });
    }
    let tail_hash = mem.write_record(MTAIL_TAG, &tail_body(b"vmstate-blob"))?;
    let m = dense_manifest(
        MANIFEST_VERSION_BITMAP,
        qemu_prefix(),
        page_hashes,
        tail_hash,
        fs_root,
    );
    let mbody = encode_manifest(&m)?;
    let mhash = object_hash(MMAN_TAG, &mbody);
    mem.note_mem_anchor(&fs_root, &mhash)?;
    mem.write_record(MMAN_TAG, &mbody)?;
    mem.commit()?;
    Ok(mhash)
}

/// The sparse-v4 chain fixture: a dense FC full plus two Diff layers.
/// Returns (anchor leaf mman, the resolved dense page map).
fn seed_sparse_chain(mem: &mut MemStore, fs_root: Hash) -> Result<(Hash, Vec<Hash>)> {
    let zero = zero_chunk_hash();
    mem.write_record(CHUNK_TAG, &zero_chunk_body())?;
    let base: Vec<Hash> = (0..8u8)
        .map(|i| match i {
            3 => zero,
            _ => mem
                .write_record(CHUNK_TAG, &chunk_body(&page(i + 1, i as u64)))
                .unwrap(),
        })
        .collect();
    let root_tail = mem.write_record(MTAIL_TAG, &tail_body(b"root-vmstate"))?;
    let root = dense_manifest(
        MANIFEST_VERSION_FC,
        Vec::new(),
        base.clone(),
        root_tail,
        fs_root,
    );
    let root_body = encode_manifest(&root)?;
    let root_hash = object_hash(MMAN_TAG, &root_body);
    mem.note_mem_anchor(&fs_root, &root_hash)?;
    mem.write_record(MMAN_TAG, &root_body)?;

    // Layer 1: zero-override slot 0, novel chunk at slot 6.
    let novel6 = mem.write_record(CHUNK_TAG, &chunk_body(&page(200, 0xA0)))?;
    let tail1 = mem.write_record(MTAIL_TAG, &tail_body(b"layer1-vmstate"))?;
    let layer1 = SparseManifest {
        depth: 1,
        parent: root_hash,
        section_id: 1,
        instance_id: 2,
        version_id: 3,
        block: SparseBlock {
            name: b"fc-mem".to_vec(),
            used_length: 8 * PAGE_SIZE,
            nonzero_runs: vec![SparseRun { start: 6, len: 1 }],
            hashes: vec![novel6],
            zero_runs: vec![SparseRun { start: 0, len: 1 }],
        },
        tail_hash: tail1,
        branch: "main".into(),
        fs_root,
    };
    let layer1_body = encode_sparse_manifest(&layer1)?;
    let layer1_hash = object_hash(MMAN_TAG, &layer1_body);
    mem.write_record(MMAN_TAG, &layer1_body)?;

    // Layer 2: re-dirty slot 0, dedup-hit of base slot 1 at slot 3.
    let redirty0 = mem.write_record(CHUNK_TAG, &chunk_body(&page(201, 0xB0)))?;
    let tail2 = mem.write_record(MTAIL_TAG, &tail_body(b"layer2-vmstate"))?;
    let layer2 = SparseManifest {
        depth: 2,
        parent: layer1_hash,
        section_id: 1,
        instance_id: 2,
        version_id: 3,
        block: SparseBlock {
            name: b"fc-mem".to_vec(),
            used_length: 8 * PAGE_SIZE,
            nonzero_runs: vec![SparseRun { start: 0, len: 1 }, SparseRun { start: 3, len: 1 }],
            hashes: vec![redirty0, base[1]],
            zero_runs: vec![],
        },
        tail_hash: tail2,
        branch: "main".into(),
        fs_root,
    };
    let layer2_body = encode_sparse_manifest(&layer2)?;
    let layer2_hash = object_hash(MMAN_TAG, &layer2_body);
    mem.note_mem_anchor(&fs_root, &layer2_hash)?;
    mem.write_record(MMAN_TAG, &layer2_body)?;
    mem.commit()?;

    let mut expected = base.clone();
    expected[0] = redirty0; // layer 2 re-dirty over layer 1's zero override
    expected[3] = base[1]; // the dedup-hit slot
    expected[6] = novel6;
    Ok((layer2_hash, expected))
}

fn runtime_commit(store: &ObjectStore, tree: Hash, parents: Vec<Hash>, mman: Hash) -> Hash {
    let mut commit = Commit::new(tree, parents, 42);
    commit.runtime_snapshot_ref = Some(mman);
    store.write_commit(&commit).unwrap()
}

/// An in-memory Range transport with call accounting and an injectable
/// per-call failure (the resume tests).
struct MemSource {
    bytes: Vec<u8>,
    ranges: RefCell<Vec<(u64, u64)>>,
    calls: Cell<u64>,
    fail_call: Cell<Option<u64>>,
}

impl MemSource {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            ranges: RefCell::new(Vec::new()),
            calls: Cell::new(0),
            fail_call: Cell::new(None),
        }
    }
}

impl agentvfs::memsnap::RangeSource for MemSource {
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
                "injected bundle transport interruption".into(),
            ));
        }
        let end = offset
            .checked_add(len)
            .ok_or_else(|| CasError::InvalidInput("range overflow".into()))?;
        if end > self.bytes.len() as u64 {
            return Err(CasError::Corrupt("range exceeds bundle".into()));
        }
        Ok(self.bytes[offset as usize..end as usize].to_vec())
    }
}

const COMPAT_A: fn() -> RuntimeCompat = || {
    RuntimeCompat::new("qemu", "8.2.2", 4 * 1024 * 1024 * 1024, 4, "pc-q35-8.2")
};
const COMPAT_B: fn() -> RuntimeCompat =
    || RuntimeCompat::new("firecracker", "1.7.0", 2 * 1024 * 1024 * 1024, 2, "microvm");

// -- AVC1-4: the runtime-compat field's encoding layering ----------------------

#[test]
fn avc1_2_3_bytes_are_untouched_and_avc4_only_when_needed() {
    let mut bare = Commit::new(object_hash(b"tree", b"t"), vec![], 0);
    let avc1 = encode_commit(&bare).unwrap();
    assert_eq!(&avc1[..4], b"AVC1");
    bare.turn_id = Some(7);
    let avc2 = encode_commit(&bare).unwrap();
    assert_eq!(&avc2[..4], b"AVC2");
    bare.tool_call_id = Some("call-1".into());
    bare.turn_id = None;
    let avc2b = encode_commit(&bare).unwrap();
    assert_eq!(&avc2b[..4], b"AVC2");
    bare.tool_call_id = None;
    bare.edit_ops = vec![agentvfs::commit::EditOp {
        path: b"/f".to_vec(),
        start: 0,
        end: 1,
        replacement: b"x".to_vec(),
    }];
    let avc3 = encode_commit(&bare).unwrap();
    assert_eq!(&avc3[..4], b"AVC3");
    bare.edit_ops = Vec::new();
    bare.runtime_compat = Some(COMPAT_A());
    let avc4 = encode_commit(&bare).unwrap();
    assert_eq!(&avc4[..4], b"AVC4");
    // AVC4 = the bare AVC1 body plus the canonical compat block and the
    // (empty) edit-op count.
    assert_eq!(avc4.len(), avc1.len() + 4 + "qemu".len() + 4 + "8.2.2".len() + 8 + 4 + 4 + "pc-q35-8.2".len() + 4);
    assert_eq!(decode_commit(&avc4).unwrap(), bare);

    // Commit hashes are content hashes of these bodies: the same commit
    // without the field hashes identically to its historical encoding.
    let legacy_hash = object_hash(agentvfs::commit::COMMIT_TAG, &avc1);
    let decoded = decode_commit(&avc1).unwrap();
    assert_eq!(object_hash(agentvfs::commit::COMMIT_TAG, &encode_commit(&decoded).unwrap()), legacy_hash);
}

#[test]
fn avc4_survives_store_roundtrip_and_fs_only_transfer() {
    // A compat-carrying commit without a runtime link is an ordinary
    // filesystem-only commit: it stores, fetches, and keeps its identity.
    let (_src_dir, source, _src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, _dst_mem) = pack_store(b"5\n");
    let (_base, head) = fs_history(&source);
    let mut commit = source.read_commit(&head).unwrap();
    commit.runtime_compat = Some(COMPAT_A());
    let linked = source.write_commit(&commit).unwrap();
    let fetched = fetch_commit(&source, &linked, &destination, "remotes/agent/main", None).unwrap();
    assert_eq!(fetched.commit, linked);
    let back = destination.read_commit(&linked).unwrap();
    assert_eq!(back.runtime_compat.as_ref(), Some(&COMPAT_A()));
    assert_eq!(back.runtime_snapshot_ref, None);
    // Byte identity: the destination's stored commit body equals the
    // source's canonical AVC4 encoding.
    assert_eq!(
        object_hash(agentvfs::commit::COMMIT_TAG, &encode_commit(&back).unwrap()),
        object_hash(agentvfs::commit::COMMIT_TAG, &encode_commit(&commit).unwrap())
    );
}

#[test]
fn avc4_rejects_corrupt_and_legacy_readers_reject_avc4() {
    let mut commit = Commit::new(object_hash(b"tree", b"t"), vec![], 0);
    commit.runtime_compat = Some(COMPAT_A());
    let body = encode_commit(&commit).unwrap();
    assert!(decode_commit(&body[..body.len() - 1]).is_err());
    let mut trailing = body.clone();
    trailing.push(0);
    assert!(decode_commit(&trailing).is_err());
    // An AVC4 body under the AVC1 magic: the compat flag bit is unknown to
    // the old reader — loud, never a silent ignore.
    let mut disguised = body.clone();
    disguised[..4].copy_from_slice(b"AVC1");
    assert!(decode_commit(&disguised).is_err());
    // Encoder bounds.
    let mut over = Commit::new(object_hash(b"tree", b"t"), vec![], 0);
    let mut big = COMPAT_A();
    big.machine = "m".repeat(MAX_RUNTIME_COMPAT_STR_BYTES + 1);
    over.runtime_compat = Some(big);
    assert!(encode_commit(&over).is_err());
    let mut vcpus = Commit::new(object_hash(b"tree", b"t"), vec![], 0);
    let mut many = COMPAT_A();
    many.vcpus = MAX_RUNTIME_VCPUS + 1;
    vcpus.runtime_compat = Some(many);
    assert!(encode_commit(&vcpus).is_err());
    let mut zero_mem = Commit::new(object_hash(b"tree", b"t"), vec![], 0);
    let mut bad = COMPAT_A();
    bad.mem_bytes = 4097;
    zero_mem.runtime_compat = Some(bad);
    assert!(encode_commit(&zero_mem).is_err());
}

// -- FsOnly: runtime links are refused loudly, never silently stripped --------

#[test]
fn fs_only_transfer_paths_refuse_runtime_links_loudly() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let mman = seed_dense_snapshot(&mut src_mem, head_tree, &[Some(page(1, 1)), None]).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);
    // The runtime ref is a memory identity: the FS store does not hold it,
    // so an FS-only protocol cannot preserve it — every FS-only path
    // refuses loudly instead of silently stripping the link.
    assert!(!source.object_exists(&mman));
    let mut stream = Vec::new();
    assert!(agentvfs::transfer::export_commit_closure(&source, &linked, &mut stream).is_err());
    let _ = &mut dst_mem;
    assert!(fetch_commit(&source, &linked, &destination, "remotes/agent/main", None).is_err());
    assert_eq!(destination.read_ref("remotes/agent/main").unwrap(), None);
    let mut artifact = Vec::new();
    assert!(export_commit_artifact(&source, &linked, &mut artifact).is_err());
    assert!(artifact.is_empty());
}

// -- bundle round-trips --------------------------------------------------------

#[test]
fn dense_bundle_roundtrip_across_store_versions() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let mman = seed_dense_snapshot(
        &mut src_mem,
        head_tree,
        &[Some(page(1, 1)), None, Some(page(2, 2))],
    )
    .unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);

    let mut bundle = Vec::new();
    let exported = export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();
    assert_eq!(exported.commit, linked);
    assert_eq!(exported.runtime_refs, vec![mman]);
    assert_eq!(exported.bundle_bytes as usize, bundle.len());

    // Deterministic: a second export is byte-identical.
    let mut second = Vec::new();
    let again = export_commit_bundle(&source, &src_mem, &linked, &mut second).unwrap();
    assert_eq!(bundle, second);
    assert_eq!(exported, again);

    // The header reads back over any Range transport.
    let header = read_commit_bundle_header(&MemSource::new(bundle.clone()), "").unwrap();
    assert_eq!(header.root, linked);
    assert_eq!(header.mode, ClosureMode::IncludeRuntime);
    assert_eq!(header.runtime_ref_count, 1);
    assert_eq!(header.mem_section_root, mman);

    let transport = MemSource::new(bundle.clone());
    let outcome = fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &transport,
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();
    assert_eq!(outcome.transfer.commit, linked);
    assert_eq!(outcome.runtime_refs, vec![mman]);
    assert_eq!(
        destination.read_ref("remotes/agent/main").unwrap(),
        Some(linked)
    );

    // The destination memory closure is complete and identity-preserving.
    let resolved = load_manifest(&dst_mem, &mman).unwrap();
    assert_eq!(resolved.version, MANIFEST_VERSION_BITMAP);
    assert_eq!(resolved.blocks[0].page_hashes[1], zero_chunk_hash());
    verify_memory_closure(&dst_mem, &[mman]).unwrap();
    // The source's plaintext records and the destination's are identical.
    let tail_hash = resolved.tail_hash;
    assert_eq!(
        src_mem.read_record(MTAIL_TAG, &tail_hash).unwrap(),
        dst_mem.read_record(MTAIL_TAG, &tail_hash).unwrap()
    );
}

#[test]
fn sparse_bundle_roundtrip_resolves_the_parent_chain() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let (leaf, expected_pages) = seed_sparse_chain(&mut src_mem, head_tree).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], leaf);

    let mut bundle = Vec::new();
    let exported = export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();
    assert_eq!(exported.runtime_refs, vec![leaf]);
    // The chain's three manifests, their tails, and every distinct chunk
    // (7 base chunks + 2 novel + the zero chunk) ride the memory section.
    assert_eq!(exported.mem_records, 3 + 3 + 10);

    let outcome = fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &MemSource::new(bundle),
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();
    assert_eq!(outcome.runtime_refs, vec![leaf]);
    // The resolved dense page map matches the chain composition, slot by
    // slot — identity preserved, parent chain intact on the destination.
    let resolved = load_manifest(&dst_mem, &leaf).unwrap();
    assert_eq!(resolved.blocks[0].page_hashes, expected_pages);
    verify_memory_closure(&dst_mem, &[leaf]).unwrap();
    // The leaf's own tail is layer 2's vmstate.
    assert_eq!(
        dst_mem.read_record(MTAIL_TAG, &resolved.tail_hash).unwrap(),
        tail_body(b"layer2-vmstate")
    );
}

#[test]
fn bundle_is_thin_over_a_seeded_destination_and_coalesces_ranges() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"5\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let mman = seed_dense_snapshot(&mut src_mem, head_tree, &[Some(page(9, 9)), Some(page(8, 8))])
        .unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);
    let mut bundle = Vec::new();
    let exported = export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();

    // Thin: the base history is already present.
    fetch_commit(&source, &base, &destination, "seed", None).unwrap();
    let transport = MemSource::new(bundle.clone());
    let thin = fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &transport,
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();
    assert!(thin.transfer.stats.objects_present > 0);
    assert!(thin.transfer.stats.objects < exported.fs.stats.objects);

    // Coalescing: a min_run over the whole bundle fetches one data range
    // per section (plus the header and the two index/header reads).
    let (_full_dir, full, mut full_mem) = pack_store(b"2\n");
    let whole = MemSource::new(bundle);
    let coalesced = fetch_commit_bundle(
        &full,
        &mut full_mem,
        &whole,
        "",
        &linked,
        "remotes/agent/main",
        None,
        exported.bundle_bytes,
    )
    .unwrap();
    assert_eq!(coalesced.ranges_fetched, 3);
    assert_eq!(whole.ranges.borrow().len(), 7);
    assert_eq!(
        full.read_ref("remotes/agent/main").unwrap(),
        Some(linked)
    );
}

#[test]
fn bundle_transport_failure_resumes_and_never_publishes_partially() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let mman = seed_dense_snapshot(&mut src_mem, head_tree, &[Some(page(3, 3))]).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);
    let mut bundle = Vec::new();
    export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();

    let transport = MemSource::new(bundle.clone());
    // Fail the SECOND fs data range (after the first range landed records).
    transport.fail_call.set(Some(5));
    assert!(fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &transport,
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .is_err());
    assert_eq!(destination.read_ref("remotes/agent/main").unwrap(), None);
    let root = dst_dir.path().join("store");
    drop(dst_mem);
    drop(destination);
    let destination = ObjectStore::new_pack(&root);
    destination.init_layout().unwrap();
    let mut dst_mem = MemStore::open(&root).unwrap();
    // Retry after reopening both halves: completed ranges are durable and
    // already-fetched objects are skipped rather than appended again.
    let resumed = fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &MemSource::new(bundle),
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();
    assert!(resumed.transfer.stats.objects_present > 0);
    assert_eq!(
        destination.read_ref("remotes/agent/main").unwrap(),
        Some(linked)
    );
}

#[test]
fn tampered_bundle_records_never_publish() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let mman = seed_dense_snapshot(&mut src_mem, head_tree, &[Some(page(4, 4))]).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);
    let mut bundle = Vec::new();
    export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();

    // Flip a byte in the last (memory-section) record: the per-record hash
    // check refuses it and nothing is published.
    let mut corrupt = bundle.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &MemSource::new(corrupt),
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .is_err());
    assert_eq!(destination.read_ref("remotes/agent/main").unwrap(), None);

    // Flip a byte inside the header: the header blake3 refuses it.
    let mut bad_header = bundle.clone();
    bad_header[20] ^= 1;
    assert!(read_commit_bundle_header(&MemSource::new(bad_header), "").is_err());

    // A local file import takes the same path through FileArtifactSource.
    let path = std::env::temp_dir().join(format!(
        "agentvfs-bundle-{}-{}",
        std::process::id(),
        linked
    ));
    std::fs::write(&path, &bundle).unwrap();
    let file = FileArtifactSource::open(&path).unwrap();
    let (_dst2_dir, destination2, mut dst_mem2) = pack_store(b"5\n");
    fetch_commit_bundle(
        &destination2,
        &mut dst_mem2,
        &file,
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();
    assert_eq!(
        destination2.read_ref("remotes/agent/main").unwrap(),
        Some(linked)
    );
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn export_refuses_a_source_with_incomplete_memory() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    // A manifest naming a chunk that was never written: the closure walk
    // fails at export — an incomplete bundle is never produced.
    let tail = src_mem.write_record(MTAIL_TAG, &tail_body(b"t")).unwrap();
    let mut pages: Vec<Hash> = (0..2).map(|i| object_hash(CHUNK_TAG, format!("ghost-{i}").as_bytes())).collect();
    pages.push(zero_chunk_hash());
    let m = dense_manifest(MANIFEST_VERSION_BITMAP, qemu_prefix(), pages, tail, head_tree);
    let mbody = encode_manifest(&m).unwrap();
    let mman = object_hash(MMAN_TAG, &mbody);
    src_mem.note_mem_anchor(&head_tree, &mman).unwrap();
    src_mem.write_record(MMAN_TAG, &mbody).unwrap();
    src_mem.commit().unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);
    let mut bundle = Vec::new();
    assert!(export_commit_bundle(&source, &src_mem, &linked, &mut bundle).is_err());
    assert!(bundle.is_empty());
    let _ = &mut dst_mem;
    let _ = &destination;
}

#[test]
fn avc4_machine_json_config_is_bounded_but_supported() {
    let machine = serde_json::json!({
        "arch": "x86_64",
        "config": {"vcpu_count": 2, "mem_size_mib": 512, "track_dirty_pages": false}
    })
    .to_string();
    let compat = RuntimeCompat::new("firecracker", "1.8.0", 512 * 1024 * 1024, 2, &machine);
    let mut commit = Commit::new(Hash([1; 32]), Vec::new(), 42);
    commit.runtime_compat = Some(compat);
    let body = encode_commit(&commit).unwrap();
    assert_eq!(decode_commit(&body).unwrap(), commit);

    let too_long = "x".repeat(MAX_RUNTIME_COMPAT_STR_BYTES + 1);
    commit.runtime_compat = Some(RuntimeCompat::new("firecracker", "1.8.0", 4096, 1, &too_long));
    assert!(encode_commit(&commit).is_err());
}

#[test]
fn memory_verify_fails_closed_on_a_missing_chunk() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("version"), b"2\n").unwrap();
    let mut mem = MemStore::open(tmp.path()).unwrap();
    let ghost = object_hash(CHUNK_TAG, b"never-landed");
    let tail = mem.write_record(MTAIL_TAG, &tail_body(b"t")).unwrap();
    let m = dense_manifest(
        MANIFEST_VERSION_BITMAP,
        qemu_prefix(),
        vec![ghost, zero_chunk_hash()],
        tail,
        ZERO_HASH,
    );
    let mbody = encode_manifest(&m).unwrap();
    let mman = object_hash(MMAN_TAG, &mbody);
    mem.write_record(MMAN_TAG, &mbody).unwrap();
    mem.commit().unwrap();
    let err = verify_memory_closure(&mem, &[mman]).unwrap_err();
    assert!(
        err.to_string().contains("missing") || err.to_string().contains("mem record"),
        "{err}"
    );
    // The closure whitelist is exactly the three memory tags.
    assert!(is_mem_closure_tag(MMAN_TAG) && is_mem_closure_tag(MTAIL_TAG) && is_mem_closure_tag(CHUNK_TAG));
    assert!(!is_mem_closure_tag(b"blob"));
}

// -- restart + GC: the runtime link stays resolvable ---------------------------

#[test]
fn runtime_link_survives_destination_restart_and_mem_gc() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let (leaf, expected_pages) = seed_sparse_chain(&mut src_mem, head_tree).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], leaf);

    let mut bundle = Vec::new();
    export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();
    fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &MemSource::new(bundle),
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();

    // Restart both halves, then run the full GC with the memory sweep.
    let root = dst_dir.path().join("store");
    drop(destination);
    drop(dst_mem);
    checkpoint_reopen_and_gc(&root, linked, leaf, &expected_pages);
}

fn checkpoint_reopen_and_gc(root: &std::path::Path, linked: Hash, leaf: Hash, expected_pages: &[Hash]) {
    let destination = ObjectStore::new_pack(root);
    // init_layout runs the open-path recovery: heads replay from meta.log.
    destination.init_layout().unwrap();
    let dst_mem = MemStore::open(root).unwrap();
    assert_eq!(destination.read_ref("remotes/agent/main").unwrap(), Some(linked));
    destination.gc(true).unwrap();
    // After the sweep the commit still resolves, and its runtime link
    // resolves to a complete memory closure.
    let commit = destination.read_commit(&linked).unwrap();
    assert_eq!(commit.runtime_snapshot_ref, Some(leaf));
    let resolved = load_manifest(&dst_mem, &leaf).unwrap();
    assert_eq!(resolved.blocks[0].page_hashes, expected_pages);
    verify_memory_closure(&dst_mem, &[leaf]).unwrap();
}

#[test]
fn layered_source_bundle_collects_memory_from_every_layer() {
    let (_parent_dir, parent, mut parent_mem) = pack_store(b"2\n");
    let (_base, parent_head) = fs_history(&parent);
    let parent_tree = parent.read_commit(&parent_head).unwrap().tree;
    let parent_mman = seed_dense_snapshot(&mut parent_mem, parent_tree, &[Some(page(11, 11))]).unwrap();
    let parent_linked = runtime_commit(&parent, parent_tree, vec![parent_head], parent_mman);
    parent.write_ref("main", &parent_linked).unwrap();

    let child_dir = tempfile::tempdir().unwrap();
    let child_root = child_dir.path().join("child");
    let child = ObjectStore::new_pack_layered(&child_root, parent);
    child.init_layout().unwrap();
    let mut child_mem = MemStore::open(&child_root).unwrap();
    let wt = WorkingTree::new();
    wt.upsert(
        b"/child-file",
        Entry {
            kind: EntryKind::Blob,
            hash: child.write_blob(b"child").unwrap(),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        },
    );
    let child_tree = serialize_working_tree_v2(&wt, &child, &mut Vec::new(), None).unwrap();
    let child_mman = seed_dense_snapshot(&mut child_mem, child_tree, &[Some(page(12, 12))]).unwrap();
    let child_linked = runtime_commit(&child, child_tree, vec![parent_linked], child_mman);
    child.write_ref("main", &child_linked).unwrap();

    let reader = agentvfs::memsnap::LayeredMemoryReader::new(vec![&child_mem, &parent_mem]).unwrap();
    let mut bundle = Vec::new();
    let exported = export_commit_bundle(&child, &reader, &child_linked, &mut bundle).unwrap();
    assert_eq!(exported.runtime_refs.len(), 2);

    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let transport = MemSource::new(bundle);
    fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &transport,
        "",
        &child_linked,
        "remotes/layered/main",
        None,
        1,
    )
    .unwrap();
    verify_memory_closure(&dst_mem, &[parent_mman, child_mman]).unwrap();
    assert_eq!(load_manifest(&dst_mem, &parent_mman).unwrap().fs_root, parent_tree);
    assert_eq!(load_manifest(&dst_mem, &child_mman).unwrap().fs_root, child_tree);
    let root = _dst_dir.path().join("store");
    drop(destination);
    drop(dst_mem);
    let reopened = ObjectStore::new_pack(&root);
    reopened.init_layout().unwrap();
    let reopened_mem = MemStore::open(&root).unwrap();
    reopened.gc(true).unwrap();
    verify_memory_closure(&reopened_mem, &[parent_mman, child_mman]).unwrap();
}

#[test]
fn bundle_roundtrip_matrix_spans_store_format_versions() {
    for (source_version, destination_version) in [
        (b"2\n", b"3\n"),
        (b"2\n", b"5\n"),
        (b"3\n", b"2\n"),
        (b"4\n", b"5\n"),
        (b"5\n", b"4\n"),
    ] {
        let (_src_dir, source, mut src_mem) = pack_store(source_version);
        let (_dst_dir, destination, mut dst_mem) = pack_store(destination_version);
        let (base, head) = fs_history(&source);
        let head_tree = source.read_commit(&head).unwrap().tree;
        let mman = seed_dense_snapshot(&mut src_mem, head_tree, &[Some(page(1, 1)), None]).unwrap();
        let linked = runtime_commit(&source, head_tree, vec![base], mman);
        let mut bundle = Vec::new();
        export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();
        fetch_commit_bundle(
            &destination,
            &mut dst_mem,
            &MemSource::new(bundle),
            "",
            &linked,
            "remotes/protocol/main",
            None,
            1,
        )
        .unwrap();
        assert_eq!(destination.read_ref("remotes/protocol/main").unwrap(), Some(linked));
        assert_eq!(load_manifest(&dst_mem, &mman).unwrap().fs_root, head_tree);
        verify_memory_closure(&dst_mem, &[mman]).unwrap();
    }
}

// -- RuntimeReusePolicy derived from real stores --------------------------------

#[test]
fn runtime_reuse_decides_from_real_commits_and_manifests() {
    let (_dir, store, mut mem) = pack_store(b"2\n");
    let (base, head) = fs_history(&store);
    let head_tree = store.read_commit(&head).unwrap().tree;
    let base_tree = store.read_commit(&base).unwrap().tree;
    let mman = seed_dense_snapshot(&mut mem, base_tree, &[Some(page(5, 5))]).unwrap();
    let manifest = load_manifest(&mem, &mman).unwrap();
    let compat = COMPAT_A();

    // The reuse shape: a fast-forward checkpoint whose final tree equals
    // the base commit's tree (the no-op-FS-delta checkpoint).
    let candidate_same_tree = Commit {
        runtime_compat: Some(compat.clone()),
        ..Commit::new(base_tree, vec![base], 43)
    };
    let decide = |candidate: &Commit,
                  base_tree: Hash,
                  manifest_fs_root: Hash,
                  base_compat: Option<&RuntimeCompat>,
                  allow_legacy: bool| {
        runtime_reuse(RuntimeReuseInputs {
            base_tree,
            candidate_tree: candidate.tree,
            manifest_fs_root,
            base_compat,
            candidate_compat: candidate.runtime_compat.as_ref(),
            allow_legacy_unsafe: allow_legacy,
        })
    };

    // Final tree exactly equal + manifest.fs_root == tree + equal compat:
    // Reuse, independently of the candidate's ancestry.
    assert_eq!(
        decide(
            &candidate_same_tree,
            base_tree,
            manifest.fs_root,
            Some(&compat),
            false
        ),
        RuntimeReuseDecision::Reuse
    );
    // A two-parent merge may select a snapshot paired with its final tree.
    let merge_same_tree = Commit {
        runtime_compat: Some(compat.clone()),
        ..Commit::new(base_tree, vec![base, head], 44)
    };
    assert_eq!(
        decide(&merge_same_tree, base_tree, manifest.fs_root, Some(&compat), false),
        RuntimeReuseDecision::Reuse
    );
    let merge_new_tree = Commit {
        runtime_compat: Some(compat.clone()),
        ..Commit::new(head_tree, vec![base, head], 44)
    };
    assert_eq!(
        decide(&merge_new_tree, base_tree, manifest.fs_root, Some(&compat), false),
        RuntimeReuseDecision::Recapture(RuntimeReuseBlock::TreeChanged)
    );
    // A genuinely new tree: recapture.
    let new_tree_commit = Commit {
        runtime_compat: Some(compat.clone()),
        ..store.read_commit(&head).unwrap()
    };
    assert_eq!(
        decide(
            &new_tree_commit,
            base_tree,
            manifest.fs_root,
            Some(&compat),
            false
        ),
        RuntimeReuseDecision::Recapture(RuntimeReuseBlock::TreeChanged)
    );
    // The manifest recorded against a different tree: fs_root mismatch.
    assert_eq!(
        decide(
            &candidate_same_tree,
            base_tree,
            head_tree,
            Some(&compat),
            false
        ),
        RuntimeReuseDecision::Recapture(RuntimeReuseBlock::FsRootMismatch)
    );
    // An incompatible runtime shape: recapture.
    let other = COMPAT_B();
    assert_eq!(
        decide(
            &candidate_same_tree,
            base_tree,
            manifest.fs_root,
            Some(&other),
            false
        ),
        RuntimeReuseDecision::Recapture(RuntimeReuseBlock::CompatIncompatible)
    );
    // Missing compat fail-closed; the explicit legacy escape lifts it only
    // when BOTH sides are legacy.
    assert_eq!(
        decide(&candidate_same_tree, base_tree, manifest.fs_root, None, false),
        RuntimeReuseDecision::Recapture(RuntimeReuseBlock::CompatMissing)
    );
    assert_eq!(
        decide(&candidate_same_tree, base_tree, manifest.fs_root, None, true),
        RuntimeReuseDecision::Recapture(RuntimeReuseBlock::CompatMissing)
    );
    let legacy_candidate = Commit {
        runtime_compat: None,
        ..candidate_same_tree.clone()
    };
    assert_eq!(
        decide(&legacy_candidate, base_tree, manifest.fs_root, None, true),
        RuntimeReuseDecision::Reuse
    );
}

#[test]
fn closure_mode_walk_collects_refs_without_touching_fs_objects() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (base, head) = fs_history(&source);
    let head_tree = source.read_commit(&head).unwrap().tree;
    let mman = seed_dense_snapshot(&mut src_mem, head_tree, &[Some(page(6, 6))]).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);
    // The runtime ref is a memory identity: the FS store must not hold it.
    assert!(!source.object_exists(&mman));
    // An FS-only export of the same history refuses loudly (the link is
    // never silently stripped).
    let mut artifact = Vec::new();
    assert!(export_commit_artifact(&source, &linked, &mut artifact).is_err());
    let _ = head;
}

#[test]
fn bundle_refs_cover_every_ancestor_commit() {
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let (base, head) = fs_history(&source);
    let base_tree = store_tree(&source, base);
    let head_tree = store_tree(&source, head);
    let mman_base = seed_dense_snapshot(&mut src_mem, base_tree, &[Some(page(1, 1))]).unwrap();
    let mman_head =
        seed_dense_snapshot(&mut src_mem, head_tree, &[Some(page(2, 2)), Some(page(3, 3))]).unwrap();
    let mut base_commit = source.read_commit(&base).unwrap();
    base_commit.runtime_snapshot_ref = Some(mman_base);
    let base = source.write_commit(&base_commit).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman_head);

    let mut bundle = Vec::new();
    let exported = export_commit_bundle(&source, &src_mem, &linked, &mut bundle).unwrap();
    // Both ancestors' runtime refs ride the bundle, ascending.
    let mut want = BTreeSet::new();
    want.insert(mman_base);
    want.insert(mman_head);
    assert_eq!(exported.runtime_refs, want.into_iter().collect::<Vec<_>>());
    let outcome = fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &MemSource::new(bundle),
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();
    assert_eq!(outcome.runtime_refs.len(), 2);
    verify_memory_closure(&dst_mem, &outcome.runtime_refs).unwrap();
    assert_eq!(
        destination.read_commit(&base).unwrap().runtime_snapshot_ref,
        Some(mman_base)
    );
}

fn store_tree(store: &ObjectStore, commit: Hash) -> Hash {
    store.read_commit(&commit).unwrap().tree
}

/// A `Write` double that forwards into a buffer while accounting every
/// write: the count, the largest single write, and the total. The
/// structural streaming assertions below read only these counters — no
/// memory estimates.
#[derive(Default)]
struct ProbeWriter {
    bytes: Vec<u8>,
    writes: usize,
    max_write: usize,
}

impl std::io::Write for ProbeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.writes += 1;
        self.max_write = self.max_write.max(buf.len());
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Structural proof that `export_commit_bundle` streams instead of
/// buffering: over a multi-megabyte closure (a >1-chunk FS blob plus 1000
/// distinct memory pages), the caller's writer observes only bounded
/// windows — the small AVPB header, the section's header+index metadata,
/// and the section copies' fixed-size `std::io::copy` chunks — never a
/// section-sized write, and never a handful of giant writes. The streamed
/// bytes still form a complete, fetchable bundle. (The old buffered
/// implementation wrote the whole FS section and the whole memory section
/// as two single write_all calls over these very fixtures.)
#[test]
fn bundle_export_streams_bounded_writes_over_a_large_closure() {
    const WRITE_BOUND: usize = 128 * 1024;
    let (_src_dir, source, mut src_mem) = pack_store(b"2\n");
    let (base, head) = fs_history_large(&source, 1_572_864); // 1.5 MiB blob
    let head_tree = store_tree(&source, head);
    let pages: Vec<Option<[u8; 4096]>> = (0..1000u64)
        .map(|i| Some(page((i % 251) as u8 + 1, i)))
        .collect();
    let mman = seed_dense_snapshot(&mut src_mem, head_tree, &pages).unwrap();
    let linked = runtime_commit(&source, head_tree, vec![base], mman);

    let mut probe = ProbeWriter::default();
    let outcome = export_commit_bundle(&source, &src_mem, &linked, &mut probe).unwrap();
    assert_eq!(probe.bytes.len() as u64, outcome.bundle_bytes);
    assert!(
        outcome.bundle_bytes > 5 * 1024 * 1024,
        "the closure must be far larger than the write bound: {}",
        outcome.bundle_bytes
    );
    assert_eq!(
        outcome.mem_records, 1003,
        "1000 page chunks + the zero chunk + the mtail + the mman"
    );
    assert!(
        probe.max_write <= WRITE_BOUND,
        "largest single write {} bytes exceeds the {WRITE_BOUND}-byte window",
        probe.max_write
    );
    assert!(
        probe.writes >= 64,
        "only {} writes: sections were buffered, not streamed",
        probe.writes
    );

    // The streamed bundle is a complete AVPB: it fetches back into a fresh
    // store pair and its memory closure verifies.
    let (_dst_dir, destination, mut dst_mem) = pack_store(b"3\n");
    let fetched = fetch_commit_bundle(
        &destination,
        &mut dst_mem,
        &MemSource::new(probe.bytes),
        "",
        &linked,
        "remotes/agent/main",
        None,
        1,
    )
    .unwrap();
    assert_eq!(fetched.runtime_refs, vec![mman]);
    verify_memory_closure(&dst_mem, &[mman]).unwrap();
    assert_eq!(
        destination.read_ref("remotes/agent/main").unwrap(),
        Some(linked)
    );
}

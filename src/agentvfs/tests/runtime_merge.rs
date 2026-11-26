//! Runtime selection for merge publication and the runtime-checkpoint
//! publication path, exercised through the Repository PUBLIC API only:
//! `merge_plan` / `merge_commit_with_provenance[_and_runtime]` /
//! `publish_runtime_checkpoint` / `reset_to_target` / `merge_status` /
//! `store.gc`. Every snapshot fixture is synthesized through the memsnap
//! codecs and landed with the same record shapes the capture paths write;
//! no VMM, no QEMU, no KVM.

use std::path::PathBuf;

use agentvfs::commit::{decode_commit, encode_commit, Commit, RuntimeCompat};
use agentvfs::error::Result;
use agentvfs::hash::{object_hash, Hash, ZERO_HASH};
use agentvfs::memsnap::{
    encode_manifest, is_mem_closure_tag, load_manifest, verify_memory_closure, zero_chunk_hash,
    BlockManifest, Manifest, CHUNK_TAG, MANIFEST_VERSION_BITMAP, MMAN_TAG, MTAIL_TAG, PAGE_SIZE,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::MemStore;
use agentvfs::repository::{CommitProvenance, Repository, RuntimeSelection};
use agentvfs::tree_serialize::serialize_working_tree_v2;
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

// -- fixtures -----------------------------------------------------------------

/// One pack root hosting BOTH the FS store and the memory half, like the
/// production layout.
fn repo_fixture(version: &[u8; 2]) -> (tempfile::TempDir, Repository, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("version"), version).unwrap();
    let store = ObjectStore::new_pack(&root);
    store.init_layout().unwrap();
    (dir, Repository::new(store), root)
}

fn file_tree(store: &ObjectStore, files: &[(&str, &[u8])]) -> Hash {
    let wt = WorkingTree::new();
    for (name, content) in files {
        wt.upsert(
            name.as_bytes(),
            Entry {
                kind: EntryKind::Blob,
                hash: store.write_blob(content).unwrap(),
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
    }
    serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap()
}

#[allow(clippy::too_many_arguments)]
fn branch_commit(
    store: &ObjectStore,
    branch: &str,
    tree: Hash,
    parents: Vec<Hash>,
    mman: Option<Hash>,
    compat: Option<&RuntimeCompat>,
    session: u64,
) -> Hash {
    let mut commit = Commit::new(tree, parents, 1_000 + session);
    commit.session_id = session;
    commit.label = format!("side-{session}");
    if let Some(mman) = mman {
        commit.runtime_snapshot_ref = Some(mman);
    }
    if let Some(compat) = compat {
        commit.runtime_compat = Some(compat.clone());
    }
    let hash = store.write_commit(&commit).unwrap();
    store.write_ref(branch, &hash).unwrap();
    hash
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

fn zero_chunk_body() -> Vec<u8> {
    let mut body = PAGE_SIZE.to_le_bytes().to_vec();
    body.extend_from_slice(&[0u8; PAGE_SIZE as usize]);
    body
}

/// A legal QEMU-style stream prefix; the dense decoders pin only the first
/// eight bytes.
fn qemu_prefix() -> Vec<u8> {
    let mut prefix = 0x5145_564du32.to_be_bytes().to_vec(); // "QEVM"
    prefix.extend_from_slice(&3u32.to_be_bytes());
    prefix.push(0x07);
    prefix.extend_from_slice(&4u32.to_be_bytes());
    prefix.extend_from_slice(b"qemx");
    prefix
}

fn dense_manifest(page_hashes: Vec<Hash>, tail: Hash, fs_root: Hash) -> Manifest {
    Manifest {
        version: MANIFEST_VERSION_BITMAP,
        prefix: qemu_prefix(),
        section_id: 1,
        instance_id: 2,
        version_id: 3,
        blocks: vec![BlockManifest {
            name: b"pc.ram".to_vec(),
            used_length: page_hashes.len() as u64 * PAGE_SIZE,
            page_hashes,
        }],
        tail_hash: tail,
        branch: "main".into(),
        fs_root,
    }
}

/// Land a complete snapshot for `fs_root`: zero chunk, page chunks, mtail,
/// anchor, manifest, commit. The record set is complete and verifiable.
fn seed_snapshot(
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
    let tail_hash = mem.write_record(MTAIL_TAG, &tail_body(b"vmstate"))?;
    let m = dense_manifest(page_hashes, tail_hash, fs_root);
    let mbody = encode_manifest(&m)?;
    let mhash = object_hash(MMAN_TAG, &mbody);
    mem.note_mem_anchor(&fs_root, &mhash)?;
    mem.write_record(MMAN_TAG, &mbody)?;
    mem.commit()?;
    Ok(mhash)
}

/// A manifest whose page chunks were NEVER landed: the closure walk fails.
fn seed_manifest_with_missing_memory(mem: &mut MemStore, fs_root: Hash) -> Result<Hash> {
    let tail_hash = mem.write_record(MTAIL_TAG, &tail_body(b"t"))?;
    let pages = vec![object_hash(CHUNK_TAG, b"ghost-chunk"), zero_chunk_hash()];
    let m = dense_manifest(pages, tail_hash, fs_root);
    let mbody = encode_manifest(&m)?;
    let mhash = object_hash(MMAN_TAG, &mbody);
    mem.write_record(MMAN_TAG, &mbody)?;
    mem.commit()?;
    Ok(mhash)
}

fn compat_a() -> RuntimeCompat {
    RuntimeCompat::new("qemu", "8.2.2", 4 * 1024 * 1024 * 1024, 4, "pc-q35-8.2")
}

fn compat_b() -> RuntimeCompat {
    RuntimeCompat::new("qemu", "9.0.0", 8 * 1024 * 1024 * 1024, 8, "pc-q35-9.0")
}

fn is_would_block(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::WouldBlock
}

/// The shared-ancestor same-tree merge fixture. The merge machinery gives
/// the merged tree its own serialized identity, so the fixture first runs a
/// link-free `merge_plan` to LEARN that identity, then rewrites both sides
/// as commits naming it (with the requested runtime links) and captures the
/// snapshots against it — the shape where a snapshot is reusable.
struct SideLink {
    /// Carry a runtime link at all.
    linked: bool,
    compat: Option<RuntimeCompat>,
    /// The snapshot is paired with a DIFFERENT tree (an invalid capture).
    invalid_fs_root: bool,
}

struct SameTreeFixture {
    _dir: tempfile::TempDir,
    repo: Repository,
    root: PathBuf,
    base: Hash,
    ours: Hash,
    theirs: Hash,
    tree: Hash,
    ours_mman: Hash,
    theirs_mman: Hash,
}

fn same_tree_fixture(ours: SideLink, theirs: SideLink) -> SameTreeFixture {
    let (dir, repo, root) = repo_fixture(b"2\n");
    let store = repo.store();
    let base_tree = file_tree(store, &[("base", b"v0")]);
    let base = store
        .write_commit(&Commit::new(base_tree, Vec::new(), 1))
        .unwrap();
    store.write_ref("main", &base).unwrap();
    store.write_ref("feature", &base).unwrap();

    // Phase 1: link-free sides over identical content — the plan reveals
    // the identity the merge machinery assigns to this tree.
    let content = file_tree(store, &[("base", b"v0"), ("shared", b"same")]);
    let ours_draft = store
        .write_commit(&Commit::new(content, vec![base], 10))
        .unwrap();
    store.write_ref("main", &ours_draft).unwrap();
    let theirs_draft = store
        .write_commit(&Commit::new(content, vec![base], 20))
        .unwrap();
    store.write_ref("feature", &theirs_draft).unwrap();
    let draft_plan = repo.merge_plan("feature", "main").unwrap();
    let tree = draft_plan.tree.expect("identical trees merge cleanly");
    repo.merge_abort(&draft_plan.id).unwrap();

    // Phase 2: the runtime sides — snapshots pair with the REAL merge tree
    // (or a deliberately wrong one), commits name the real merge tree.
    let mem = &mut MemStore::open(&root).unwrap();
    let ours_mman = seed_snapshot(
        mem,
        if ours.invalid_fs_root { base_tree } else { tree },
        &[Some(page(1, 1)), None],
    )
    .unwrap();
    let theirs_mman = seed_snapshot(
        mem,
        if theirs.invalid_fs_root { base_tree } else { tree },
        &[Some(page(2, 2))],
    )
    .unwrap();
    let ours_hash = branch_commit(
        store,
        "main",
        tree,
        vec![base],
        ours.linked.then_some(ours_mman),
        ours.compat.as_ref(),
        10,
    );
    let theirs_hash = branch_commit(
        store,
        "feature",
        tree,
        vec![base],
        theirs.linked.then_some(theirs_mman),
        theirs.compat.as_ref(),
        20,
    );
    SameTreeFixture {
        _dir: dir,
        repo,
        root,
        base,
        ours: ours_hash,
        theirs: theirs_hash,
        tree,
        ours_mman,
        theirs_mman,
    }
}

// -- merge runtime selection ---------------------------------------------------

#[test]
fn merge_automatic_selects_the_ours_snapshot_on_a_same_tree_merge() {
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
        SideLink { linked: false, compat: None, invalid_fs_root: false },
    );
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    assert_eq!(plan.ours, fx.ours);
    assert_eq!(plan.theirs, fx.theirs);
    let provenance = CommitProvenance {
        agent_id: "agent-a".into(),
        task_id: "task-b".into(),
        session_id: 7,
        policy_version: 3,
        label: "turn=7 tool_call=merge".into(),
    };
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &provenance, RuntimeSelection::Automatic, false)
        .unwrap();
    assert_eq!(published.root, fx.tree);
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    // The two-parent merge carries OURS' snapshot and its compatibility.
    assert_eq!(merge_commit.parents, vec![fx.ours, fx.theirs]);
    assert_eq!(merge_commit.runtime_snapshot_ref, Some(fx.ours_mman));
    assert_eq!(merge_commit.runtime_compat.as_ref(), Some(&compat_a()));
    // Provenance and turn/tool encoding follow the standard path.
    assert_eq!(merge_commit.agent_id, "agent-a");
    assert_eq!(merge_commit.task_id, "task-b");
    assert_eq!(merge_commit.session_id, 7);
    assert_eq!(merge_commit.turn_id, Some(7));
    assert_eq!(merge_commit.tool_call_id.as_deref(), Some("merge"));
    assert!(merge_commit.label.starts_with("merge "));
    // The AVC4 encoding is exactly what the compat block selects, and the
    // decode/encode round trip is the identity.
    let body = encode_commit(&merge_commit).unwrap();
    assert_eq!(&body[..4], b"AVC4");
    assert_eq!(decode_commit(&body).unwrap(), merge_commit);
    // The merge commit's manifest resolves and pairs with the merge tree.
    let mem = MemStore::open(&fx.root).unwrap();
    let manifest = load_manifest(&mem, &fx.ours_mman).unwrap();
    assert_eq!(manifest.fs_root, fx.tree);
    verify_memory_closure(&mem, &[fx.ours_mman]).unwrap();
}

#[test]
fn merge_automatic_falls_through_to_theirs_when_ours_is_invalid() {
    // Ours' snapshot is complete but paired with the WRONG tree; theirs is
    // valid. The automatic search skips ours and reuses theirs.
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: true },
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
    );
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Automatic, false)
        .unwrap();
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.runtime_snapshot_ref, Some(fx.theirs_mman));
    assert_eq!(merge_commit.runtime_compat.as_ref(), Some(&compat_a()));

    // An explicit THEIRS selection wins even though ours is also linked.
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Theirs, false)
        .unwrap();
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.runtime_snapshot_ref, Some(fx.theirs_mman));
}

#[test]
fn merge_explicit_selection_rejects_an_invalid_link_loudly() {
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: true },
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
    );
    let head_before = fx.repo.store().read_ref("main").unwrap();

    // Explicit OURS: ours' link is invalid (fs_root pairing) — loud, and
    // nothing is published; the plan survives for a corrected retry.
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let plan_id = plan.id;
    let err = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan_id, &CommitProvenance::default(), RuntimeSelection::Ours, false)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("not reusable"), "{err}");
    assert_eq!(fx.repo.store().read_ref("main").unwrap(), head_before);
    assert!(fx.repo.merge_status(&plan_id).is_ok(), "the plan survives");

    // Explicit THEIRS against an invalid theirs side is equally loud.
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: true },
    );
    let head_before = fx.repo.store().read_ref("main").unwrap();
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let err = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Theirs, false)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("not reusable"), "{err}");
    assert_eq!(fx.repo.store().read_ref("main").unwrap(), head_before);

    // The AUTOMATIC search over the same shape silently falls through the
    // invalid ours to the valid theirs.
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: true },
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
    );
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Automatic, false)
        .unwrap();
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.runtime_snapshot_ref, Some(fx.theirs_mman));
}

#[test]
fn merge_automatic_is_fail_closed_on_legacy_snapshots_without_opt_in() {
    // Ours carries a runtime link but NO compatibility block (pre-AVC4
    // lineage): the automatic search skips it (fail closed) and finds no
    // reusable side — the merge carries no runtime link.
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: None, invalid_fs_root: false },
        SideLink { linked: false, compat: None, invalid_fs_root: false },
    );
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Automatic, false)
        .unwrap();
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.runtime_snapshot_ref, None, "fail closed");
    assert_eq!(merge_commit.runtime_compat, None);
}

#[test]
fn merge_legacy_snapshot_reuse_requires_the_explicit_opt_in() {
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: None, invalid_fs_root: false },
        SideLink { linked: false, compat: None, invalid_fs_root: false },
    );
    // Without the opt-in the explicit selection refuses the legacy side...
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let err = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Ours, false)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("CompatMissing"), "{err}");
    // ...with it, the legacy snapshot is reused: link present, compat block
    // still absent (reuse never invents one).
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Ours, true)
        .unwrap();
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.runtime_snapshot_ref, Some(fx.ours_mman));
    assert_eq!(merge_commit.runtime_compat, None);
    verify_memory_closure(&MemStore::open(&fx.root).unwrap(), &[fx.ours_mman]).unwrap();
}

#[test]
fn merge_explicit_theirs_on_an_unlinked_side_carries_no_runtime() {
    // Theirs has no link at all: the explicit selection honestly yields a
    // link-free merge commit — there was nothing to reuse.
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
        SideLink { linked: false, compat: None, invalid_fs_root: false },
    );
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Theirs, false)
        .unwrap();
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.runtime_snapshot_ref, None);
    assert_eq!(merge_commit.runtime_compat, None);
}

#[test]
fn merge_selection_none_and_a_new_tree_attach_no_runtime() {
    let (dir, repo, _root) = repo_fixture(b"2\n");
    let store = repo.store();
    let base_tree = file_tree(store, &[("base", b"v0")]);
    let base = store.write_commit(&Commit::new(base_tree, Vec::new(), 1)).unwrap();
    store.write_ref("main", &base).unwrap();
    store.write_ref("feature", &base).unwrap();
    // Divergent disjoint additions: the merge tree is genuinely NEW (it
    // equals neither parent's tree), so no snapshot may be reused.
    let ours_tree = file_tree(store, &[("base", b"v0"), ("a", b"a")]);
    let theirs_tree = file_tree(store, &[("base", b"v0"), ("b", b"b")]);
    let ours = branch_commit(store, "main", ours_tree, vec![base], None, None, 10);
    let theirs = branch_commit(store, "feature", theirs_tree, vec![base], None, None, 20);
    let _ = theirs;

    let plan = repo.merge_plan("feature", "main").unwrap();
    let published = repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Automatic, false)
        .unwrap();
    let merge_commit = store.read_commit(&published.commit).unwrap();
    assert_ne!(published.root, ours_tree);
    assert_ne!(published.root, theirs_tree);
    assert_eq!(merge_commit.runtime_snapshot_ref, None, "a new tree recaptures");

    // RuntimeSelection::None never attaches a link even on a same-tree
    // merge where a snapshot would be available.
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
        SideLink { linked: false, compat: None, invalid_fs_root: false },
    );
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::None, false)
        .unwrap();
    let merge_commit = fx.repo.store().read_commit(&published.commit).unwrap();
    assert_eq!(merge_commit.runtime_snapshot_ref, None);
    let _ = (ours, dir);
}

#[test]
fn prepared_merge_commit_retry_validates_runtime_consistency() {
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
        SideLink { linked: false, compat: None, invalid_fs_root: false },
    );
    let provenance = CommitProvenance::default();

    // Prepare: the plan is minted with a prepared commit, then the CAS
    // fails because the branch advanced — the crash-after-prepare shape.
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    // Advance the branch to a genuinely different tree (the base): the
    // revert to theirs would be a same-tree no-op.
    let revert = fx.repo.revert("main", &fx.base).unwrap();
    assert_ne!(revert.commit, fx.ours);
    let err = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &provenance, RuntimeSelection::Automatic, false)
        .unwrap_err();
    assert!(is_would_block(&err), "{err}");
    let prepared = fx
        .repo
        .merge_status(&plan.id)
        .unwrap()
        .prepared_commit
        .expect("the prepared commit survives the failed CAS");
    let prepared_commit = fx.repo.store().read_commit(&prepared).unwrap();
    assert_eq!(prepared_commit.runtime_snapshot_ref, Some(fx.ours_mman));
    assert_eq!(prepared_commit.parents, vec![fx.ours, fx.theirs]);
    let _ = revert;

    // Restore the branch head and retry: the prepared commit is validated
    // (tree, parents, AND runtime link + compat against the recomputed
    // selection) and published unchanged.
    fx.repo.reset_to_target("main", fx.tree, Some(fx.ours)).unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &provenance, RuntimeSelection::Automatic, false)
        .unwrap();
    assert_eq!(published.commit, prepared, "the prepared commit is reused");
    assert_eq!(published.root, fx.tree);
    assert_eq!(
        fx.repo.store().read_ref("main").unwrap(),
        Some(published.commit)
    );
    assert!(fx.repo.merge_status(&plan.id).is_err(), "the plan is consumed");
}

#[test]
fn forged_prepared_commit_runtime_fields_are_rejected() {
    // A fresh fixture: forge a prepared commit whose runtime link names
    // the OTHER side's snapshot — the recomputed selection is ours', so
    // publication must refuse loudly instead of trusting the record.
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
    );
    let mut plan = fx.repo.merge_plan("feature", "main").unwrap();
    let mut forged = Commit::new(plan.tree.unwrap(), vec![fx.ours, fx.theirs], 5);
    forged.runtime_snapshot_ref = Some(fx.theirs_mman);
    forged.runtime_compat = Some(compat_a());
    let forged_hash = fx.repo.store().write_commit(&forged).unwrap();
    plan.prepared_commit = Some(forged_hash);
    fx.repo.store().write_merge_plan(&plan).unwrap();
    let err = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Automatic, false)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("runtime link does not match"), "{err}");
    // Nothing was published and the forged plan remains durable.
    assert_eq!(
        fx.repo.store().read_ref("main").unwrap(),
        Some(fx.ours)
    );
    assert!(fx.repo.merge_status(&plan.id).is_ok());

    // A forged commit with NO runtime link where the selection expects one
    // is refused the same way.
    let mut plan = fx.repo.merge_plan("feature", "main").unwrap();
    let mut stripped = Commit::new(plan.tree.unwrap(), vec![fx.ours, fx.theirs], 6);
    stripped.runtime_compat = Some(compat_a());
    let stripped_hash = fx.repo.store().write_commit(&stripped).unwrap();
    plan.prepared_commit = Some(stripped_hash);
    fx.repo.store().write_merge_plan(&plan).unwrap();
    let err = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Automatic, false)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("runtime link does not match"), "{err}");
    assert_eq!(fx.repo.store().read_ref("main").unwrap(), Some(fx.ours));
}

#[test]
fn merged_runtime_snapshot_survives_gc() {
    let fx = same_tree_fixture(
        SideLink { linked: true, compat: Some(compat_a()), invalid_fs_root: false },
        SideLink { linked: false, compat: None, invalid_fs_root: false },
    );
    let plan = fx.repo.merge_plan("feature", "main").unwrap();
    let published = fx
        .repo
        .merge_commit_with_provenance_and_runtime(&plan.id, &CommitProvenance::default(), RuntimeSelection::Automatic, false)
        .unwrap();
    // The full GC with the memory sweep: the merge commit anchors its
    // snapshot through the live branch head.
    fx.repo.store().gc(true).unwrap();
    let mem = &mut MemStore::open(&fx.root).unwrap();
    verify_memory_closure(mem, &[fx.ours_mman]).unwrap();
    let manifest = load_manifest(mem, &fx.ours_mman).unwrap();
    assert_eq!(manifest.fs_root, fx.tree);
    assert_eq!(
        fx.repo.store().read_commit(&published.commit).unwrap().runtime_snapshot_ref,
        Some(fx.ours_mman)
    );
}

// -- publish_runtime_checkpoint --------------------------------------------------

fn checkpoint_fixture() -> (tempfile::TempDir, Repository, PathBuf, Hash, Hash) {
    let (dir, repo, root) = repo_fixture(b"2\n");
    let store = repo.store();
    let tree = file_tree(store, &[("f", b"checkpoint")]);
    let mem = &mut MemStore::open(&root).unwrap();
    let mman = seed_snapshot(mem, tree, &[Some(page(5, 5)), None]).unwrap();
    (dir, repo, root, tree, mman)
}

#[test]
fn publish_runtime_checkpoint_mints_avc4_and_enforces_the_pairing() {
    let (_dir, repo, root, tree, mman) = checkpoint_fixture();
    let provenance = CommitProvenance {
        agent_id: "agent-a".into(),
        task_id: "task-b".into(),
        session_id: 9,
        policy_version: 1,
        label: "turn=9 tool_call=checkpoint".into(),
    };
    let published = repo
        .publish_runtime_checkpoint("main", tree, None, mman, &compat_a(), &provenance)
        .unwrap();
    assert_eq!(published.root, tree);
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(published.commit));
    let commit = repo.store().read_commit(&published.commit).unwrap();
    assert!(commit.parents.is_empty(), "an unborn branch makes a root commit");
    assert_eq!(commit.runtime_snapshot_ref, Some(mman));
    assert_eq!(commit.runtime_compat.as_ref(), Some(&compat_a()));
    assert_eq!(commit.turn_id, Some(9));
    assert_eq!(commit.tool_call_id.as_deref(), Some("checkpoint"));
    assert_eq!(commit.session_id, 9);
    assert_eq!(&encode_commit(&commit).unwrap()[..4], b"AVC4");

    // Wrong fs_root pairing: complete memory, but the manifest belongs to
    // another tree — never published.
    let other_tree = file_tree(repo.store(), &[("other", b"x")]);
    let wrong = {
        let mem = &mut MemStore::open(&root).unwrap();
        seed_snapshot(mem, other_tree, &[Some(page(6, 6))]).unwrap()
    };
    let head_before = repo.store().read_ref("main").unwrap();
    let err = repo
        .publish_runtime_checkpoint("main", tree, Some(published.commit), wrong, &compat_a(), &provenance)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("does not pair"), "{err}");
    assert_eq!(repo.store().read_ref("main").unwrap(), head_before);

    // Missing memory: the manifest names chunks that were never landed —
    // never published.
    let ghost = {
        let mem = &mut MemStore::open(&root).unwrap();
        seed_manifest_with_missing_memory(mem, tree).unwrap()
    };
    let err = repo
        .publish_runtime_checkpoint("main", tree, Some(published.commit), ghost, &compat_a(), &provenance)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(repo.store().read_ref("main").unwrap(), head_before);
    let _ = is_mem_closure_tag(MMAN_TAG);
}

#[test]
fn publish_runtime_checkpoint_is_idempotent_for_identical_state() {
    let (_dir, repo, _root, tree, mman) = checkpoint_fixture();
    let first = repo
        .publish_runtime_checkpoint("main", tree, None, mman, &compat_a(), &CommitProvenance::default())
        .unwrap();
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(first.commit));

    // Exactly the same tree + manifest + compat with the current head as
    // expected-old: idempotent reuse, no new commit, ref unmoved.
    let again = repo
        .publish_runtime_checkpoint("main", tree, Some(first.commit), mman, &compat_a(), &CommitProvenance::default())
        .unwrap();
    assert_eq!(again.commit, first.commit);
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(first.commit));
    let objects_before = repo.store().list_index_entries().unwrap().len();
    let third = repo
        .publish_runtime_checkpoint("main", tree, Some(first.commit), mman, &compat_a(), &CommitProvenance::default())
        .unwrap();
    assert_eq!(third.commit, first.commit);
    assert_eq!(
        repo.store().list_index_entries().unwrap().len(),
        objects_before,
        "the idempotent path mints nothing"
    );
}

#[test]
fn publish_runtime_checkpoint_idempotence_still_requires_the_memory_closure() {
    let (_dir, repo, root, tree, mman) = checkpoint_fixture();
    let first = repo
        .publish_runtime_checkpoint("main", tree, None, mman, &compat_a(), &CommitProvenance::default())
        .unwrap();
    std::fs::remove_file(root.join("mem.pack")).unwrap();
    let error = repo
        .publish_runtime_checkpoint(
            "main",
            tree,
            Some(first.commit),
            mman,
            &compat_a(),
            &CommitProvenance::default(),
        )
        .unwrap_err();
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
    ));
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(first.commit));
}

#[test]
fn publish_runtime_checkpoint_recaptures_on_a_new_manifest_or_compat() {
    let (_dir, repo, root, tree, mman) = checkpoint_fixture();
    let first = repo
        .publish_runtime_checkpoint("main", tree, None, mman, &compat_a(), &CommitProvenance::default())
        .unwrap();

    // Same tree, NEW manifest: a recapture — a new single-parent commit,
    // never swallowed by a same-tree no-op.
    let mman2 = {
        let mem = &mut MemStore::open(&root).unwrap();
        seed_snapshot(mem, tree, &[Some(page(7, 7)), Some(page(8, 8))]).unwrap()
    };
    let second = repo
        .publish_runtime_checkpoint("main", tree, Some(first.commit), mman2, &compat_a(), &CommitProvenance::default())
        .unwrap();
    assert_ne!(second.commit, first.commit);
    assert_eq!(second.root, tree);
    let commit = repo.store().read_commit(&second.commit).unwrap();
    assert_eq!(commit.parents, vec![first.commit], "single parent");
    assert_eq!(commit.runtime_snapshot_ref, Some(mman2));
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(second.commit));

    // Same tree, same manifest, NEW compat: also a recapture.
    let third = repo
        .publish_runtime_checkpoint("main", tree, Some(second.commit), mman2, &compat_b(), &CommitProvenance::default())
        .unwrap();
    assert_ne!(third.commit, second.commit);
    let commit = repo.store().read_commit(&third.commit).unwrap();
    assert_eq!(commit.parents, vec![second.commit]);
    assert_eq!(commit.runtime_snapshot_ref, Some(mman2));
    assert_eq!(commit.runtime_compat.as_ref(), Some(&compat_b()));
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(third.commit));
}

#[test]
fn publish_runtime_checkpoint_enforces_expected_old() {
    let (_dir, repo, _root, tree, mman) = checkpoint_fixture();
    let first = repo
        .publish_runtime_checkpoint("main", tree, None, mman, &compat_a(), &CommitProvenance::default())
        .unwrap();

    // A stale expected-old loses with WouldBlock and moves nothing.
    let err = repo
        .publish_runtime_checkpoint("main", tree, None, mman, &compat_a(), &CommitProvenance::default())
        .unwrap_err();
    assert!(is_would_block(&err), "{err}");
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(first.commit));
    let err = repo
        .publish_runtime_checkpoint("main", tree, Some(ZERO_HASH), mman, &compat_a(), &CommitProvenance::default())
        .unwrap_err();
    assert!(is_would_block(&err), "{err}");
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(first.commit));

    // A recapture that races the same way: mint happens, CAS refuses, the
    // branch stays — then the correct expected-old wins.
    let mman2 = {
        let mem = &mut MemStore::open(&_root).unwrap();
        seed_snapshot(mem, tree, &[Some(page(9, 9))]).unwrap()
    };
    let err = repo
        .publish_runtime_checkpoint("main", tree, Some(ZERO_HASH), mman2, &compat_a(), &CommitProvenance::default())
        .unwrap_err();
    assert!(is_would_block(&err), "{err}");
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(first.commit));
    let second = repo
        .publish_runtime_checkpoint("main", tree, Some(first.commit), mman2, &compat_a(), &CommitProvenance::default())
        .unwrap();
    assert_eq!(repo.store().read_ref("main").unwrap(), Some(second.commit));
}

#[test]
fn runtime_checkpoint_survives_gc_and_restart() {
    let (dir, repo, root, tree, mman) = checkpoint_fixture();
    let published = repo
        .publish_runtime_checkpoint("main", tree, None, mman, &compat_a(), &CommitProvenance::default())
        .unwrap();
    let commit_hash = published.commit;
    drop(repo); // the tempdir stays alive: it owns the store directory

    // Restart both halves, run the full GC with the memory sweep, then
    // resolve the runtime link from the recovered store alone.
    let store = ObjectStore::new_pack(&root);
    store.init_layout().unwrap();
    assert_eq!(store.read_ref("main").unwrap(), Some(commit_hash));
    store.gc(true).unwrap();
    let commit = store.read_commit(&commit_hash).unwrap();
    assert_eq!(commit.runtime_snapshot_ref, Some(mman));
    assert_eq!(commit.runtime_compat.as_ref(), Some(&compat_a()));
    let mem = &mut MemStore::open(&root).unwrap();
    verify_memory_closure(mem, &[mman]).unwrap();
    let manifest = load_manifest(mem, &mman).unwrap();
    assert_eq!(manifest.fs_root, tree);
    drop(dir);
}

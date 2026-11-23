//! Deployment parity for repository semantics. Host-only arms never construct
//! an AgentVfs or a RAFS image; sandbox arms retain the existing AgentVfs path.

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use agentvfs::attrs::{derive_inode_id, write_attrs_block, AttrsBlock};
use agentvfs::merge_state::{MergePlan, MergeResolution};
use agentvfs::repository::Repository;
use agentvfs::tree_delta::DeltaOp;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use agentvfs::{Entry, EntryKind, Hash, ObjectStore, WorkingTree};
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::api::filesystem::{Context, FileSystem, ZeroCopyReader, ZeroCopyWriter};
use nydus_api::ConfigV2;

fn cas<T>(result: agentvfs::Result<T>) -> io::Result<T> {
    result.map_err(|e| io::Error::other(e.to_string()))
}

struct HostWorkspace {
    repo: Repository,
    tree: WorkingTree,
}

impl HostWorkspace {
    fn new(store: &Path) -> io::Result<Self> {
        let store = ObjectStore::new_pack(store);
        cas(store.init_layout())?;
        Ok(Self {
            repo: Repository::new(store),
            tree: WorkingTree::new(),
        })
    }

    fn open(store: &Path) -> io::Result<Self> {
        let store = ObjectStore::new_pack(store);
        cas(store.init_layout())?;
        let ws = Self {
            repo: Repository::new(store),
            tree: WorkingTree::new(),
        };
        ws.sync()?;
        Ok(ws)
    }

    fn seed(store: &Path, parent: &HostWorkspace, base: Hash) -> io::Result<Self> {
        let ws = Self::new(store)?;
        ws.repo
            .fetch_ref(parent.store(), "main", "remotes/base/main", None)?;
        assert!(cas(ws.store().compare_and_swap_ref("main", None, &base))?);
        cas(ws.store().delete_ref("remotes/base/main"))?;
        ws.sync()?;
        Ok(ws)
    }

    fn store(&self) -> &ObjectStore {
        self.repo.store()
    }

    fn sync(&self) -> io::Result<()> {
        let Some(head) = cas(self.store().read_ref("main"))? else {
            return Ok(());
        };
        let root = cas(self.store().tree_root_for_ref(&head))?;
        cas(agentvfs::tree_serialize::rebuild_working_tree(
            &root,
            self.store(),
            &self.tree,
        ))?;
        Ok(())
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let hash = cas(self.store().write_blob(data))?;
        let attrs = cas(write_attrs_block(
            self.store(),
            &AttrsBlock {
                xattrs: Vec::new(),
                device: None,
                inode_id: Some(derive_inode_id(&hash, path.as_bytes())),
            },
        ))?;
        self.tree.upsert(
            path.as_bytes(),
            Entry {
                kind: EntryKind::Blob,
                hash,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: Some(attrs),
            },
        );
        Ok(())
    }

    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let entry = self
            .tree
            .lookup(path.as_bytes())
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        cas(self.store().read_blob(&entry.hash))
    }

    fn commit(&self) -> io::Result<Hash> {
        Ok(self.repo.commit_working_tree("main", &self.tree)?.commit)
    }

    fn head(&self) -> Hash {
        self.store().read_ref("main").unwrap().unwrap()
    }

    fn gc(&self) -> io::Result<()> {
        let pending: Vec<_> = self.store().drain_pending().into_iter().collect();
        cas(self.store().fsync_pending(&pending))?;
        cas(self.store().gc(false))?;
        Ok(())
    }
}

fn diff_paths(store: &ObjectStore, base: Hash, merged: Hash) -> Vec<String> {
    let base = store.read_commit(&base).unwrap().tree;
    let merged = store.read_commit(&merged).unwrap().tree;
    let mut paths: Vec<String> = agentvfs::tree_delta::tree_delta(store, &base, &merged)
        .unwrap()
        .into_iter()
        .map(|op| match op {
            DeltaOp::Mkdir { path, .. }
            | DeltaOp::File { path, .. }
            | DeltaOp::Symlink { path, .. }
            | DeltaOp::Delete { path } => path,
        })
        .collect();
    paths.sort();
    paths
}

fn assert_conflict(plan: &MergePlan, store: &ObjectStore) {
    assert_eq!(plan.conflicts.len(), 1);
    let conflict = &plan.conflicts[0];
    assert_eq!(conflict.path, b"/shared.txt");
    assert_eq!(
        store.read_blob(&conflict.base.unwrap().hash).unwrap(),
        b"base"
    );
    assert_eq!(
        store.read_blob(&conflict.ours.unwrap().hash).unwrap(),
        b"parent"
    );
    assert_eq!(
        store.read_blob(&conflict.theirs.unwrap().hash).unwrap(),
        b"child-one"
    );
}

fn assert_final_graph(
    store: &ObjectStore,
    base: Hash,
    parent_head: Hash,
    child1: Hash,
    child2: Hash,
    merged1: Hash,
    merged2: Hash,
) {
    assert_eq!(
        store.read_commit(&merged1).unwrap().parents,
        vec![parent_head, child1]
    );
    assert_eq!(
        store.read_commit(&merged2).unwrap().parents,
        vec![merged1, child2]
    );
    assert_eq!(
        diff_paths(store, base, merged2),
        vec![
            "/child1.txt",
            "/child2.txt",
            "/parent-later.txt",
            "/shared.txt"
        ]
    );
}

#[test]
fn host_only_repository_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let parent_path = tmp.path().join("parent");
    let parent = HostWorkspace::new(&parent_path).unwrap();
    parent.write("/shared.txt", b"base").unwrap();
    let base = parent.commit().unwrap();
    let child1 = HostWorkspace::seed(&tmp.path().join("child1"), &parent, base).unwrap();
    let child2 = HostWorkspace::seed(&tmp.path().join("child2"), &parent, base).unwrap();

    child1.write("/shared.txt", b"child-one").unwrap();
    child1.write("/child1.txt", b"one").unwrap();
    child1.commit().unwrap();
    let child1_head = child1.head();
    child2.write("/child2.txt", b"two").unwrap();
    child2.commit().unwrap();
    let child2_head = child2.head();
    parent.write("/shared.txt", b"parent").unwrap();
    parent.write("/parent-later.txt", b"later").unwrap();
    parent.commit().unwrap();
    let parent_head = parent.head();

    parent
        .repo
        .fetch_ref(child1.store(), "main", "remotes/child1/main", None)
        .unwrap();
    let plan = parent
        .repo
        .merge_plan("remotes/child1/main", "main")
        .unwrap();
    assert_conflict(&plan, parent.store());
    assert!(parent.repo.merge_abort(&plan.id).unwrap());
    assert_eq!(parent.head(), parent_head);
    assert_eq!(parent.read("/shared.txt").unwrap(), b"parent");

    parent
        .repo
        .fetch_ref(child2.store(), "main", "remotes/child2/main", None)
        .unwrap();
    let plan = parent
        .repo
        .merge_plan("remotes/child1/main", "main")
        .unwrap();
    let ready = parent
        .repo
        .merge_resolve(&plan.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    let loser = parent
        .repo
        .merge_plan("remotes/child2/main", "main")
        .unwrap();
    assert!(loser.conflicts.is_empty());
    let merged1 = parent.repo.merge_commit(&ready.id).unwrap();
    let err = parent.repo.merge_commit(&loser.id).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(parent.head(), merged1.commit);
    assert_eq!(
        parent.repo.merge_status(&loser.id).unwrap().theirs,
        child2_head
    );
    assert!(parent.repo.merge_abort(&loser.id).unwrap());
    parent
        .write("/stale-view.txt", b"must not publish")
        .unwrap();
    let err = parent.commit().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(parent.head(), merged1.commit);
    parent.tree.remove(b"/stale-view.txt");
    parent.sync().unwrap();
    let plan = parent
        .repo
        .merge_plan("remotes/child2/main", "main")
        .unwrap();
    assert!(plan.conflicts.is_empty());
    let merged2 = parent.repo.merge_commit(&plan.id).unwrap();
    parent.sync().unwrap();
    assert_final_graph(
        parent.store(),
        base,
        parent_head,
        child1_head,
        child2_head,
        merged1.commit,
        merged2.commit,
    );

    drop(child1);
    drop(child2);
    parent.gc().unwrap();
    drop(parent);
    let parent = HostWorkspace::open(&parent_path).unwrap();
    assert_eq!(parent.read("/shared.txt").unwrap(), b"child-one");
    assert_eq!(parent.read("/child1.txt").unwrap(), b"one");
    assert_eq!(parent.read("/child2.txt").unwrap(), b"two");
    assert_eq!(parent.read("/parent-later.txt").unwrap(), b"later");
    assert_final_graph(
        parent.store(),
        base,
        parent_head,
        child1_head,
        child2_head,
        merged1.commit,
        merged2.commit,
    );

    let base_root = parent.store().read_commit(&base).unwrap().tree;
    assert_eq!(parent.repo.reset_to_tree("main", base_root).unwrap(), base);
    parent.sync().unwrap();
    assert_eq!(parent.read("/shared.txt").unwrap(), b"base");
    assert!(parent.tree.lookup(b"/child1.txt").is_none());
    let merged2_root = parent.store().read_commit(&merged2.commit).unwrap().tree;
    assert_eq!(
        parent
            .repo
            .reset_to_target("main", merged2_root, Some(merged2.commit))
            .unwrap(),
        merged2.commit
    );
    parent.sync().unwrap();
    cas(parent.store().delete_ref("remotes/child1/main")).unwrap();
    cas(parent.store().delete_ref("remotes/child2/main")).unwrap();
    parent.gc().unwrap();
    assert!(parent.store().read_commit(&child1_head).is_ok());
    assert!(parent.store().read_commit(&child2_head).is_ok());
    assert_final_graph(
        parent.store(),
        base,
        parent_head,
        child1_head,
        child2_head,
        merged1.commit,
        merged2.commit,
    );
}

#[test]
fn host_disjoint_merge_order_is_deterministic() {
    fn run(reverse: bool) -> Hash {
        let tmp = tempfile::tempdir().unwrap();
        let parent = HostWorkspace::new(&tmp.path().join("parent")).unwrap();
        let base = parent.commit().unwrap();
        let child1 = HostWorkspace::seed(&tmp.path().join("child1"), &parent, base).unwrap();
        let child2 = HostWorkspace::seed(&tmp.path().join("child2"), &parent, base).unwrap();
        child1.write("/a.txt", b"a").unwrap();
        child1.commit().unwrap();
        child2.write("/b.txt", b"b").unwrap();
        child2.commit().unwrap();
        parent.write("/parent.txt", b"parent").unwrap();
        parent.commit().unwrap();

        let children = if reverse {
            [&child2, &child1]
        } else {
            [&child1, &child2]
        };
        let mut expected_parent = parent.head();
        for child in children {
            let child_head = child.head();
            parent
                .repo
                .fetch_ref(child.store(), "main", "remotes/input/main", None)
                .unwrap();
            let plan = parent
                .repo
                .merge_plan("remotes/input/main", "main")
                .unwrap();
            assert!(plan.conflicts.is_empty());
            let merged = parent.repo.merge_commit(&plan.id).unwrap();
            assert_eq!(
                parent.store().read_commit(&merged.commit).unwrap().parents,
                vec![expected_parent, child_head]
            );
            expected_parent = merged.commit;
            parent.sync().unwrap();
            cas(parent.store().delete_ref("remotes/input/main")).unwrap();
        }
        assert_eq!(parent.read("/a.txt").unwrap(), b"a");
        assert_eq!(parent.read("/b.txt").unwrap(), b"b");
        assert_eq!(parent.read("/parent.txt").unwrap(), b"parent");
        assert_eq!(
            diff_paths(parent.store(), base, expected_parent),
            vec!["/a.txt", "/b.txt", "/parent.txt"]
        );
        parent.store().read_commit(&expected_parent).unwrap().tree
    }

    assert_eq!(run(false), run(true));
}

struct Fixture {
    _tmp: tempfile::TempDir,
    bootstrap: PathBuf,
    blobs: PathBuf,
}

static FIXTURE: OnceLock<Fixture> = OnceLock::new();

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(|| {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("etc")).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello").unwrap();
        std::fs::write(src.join("etc/issue"), b"issue").unwrap();
        let blobs = tmp.path().join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        let bootstrap = tmp.path().join("boot.rafs");
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let image = std::env::var("NYDUS_IMAGE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                manifest
                    .ancestors()
                    .nth(2)
                    .unwrap()
                    .join("thirdparty/nydus/target/debug/nydus-image")
            });
        let out = Command::new(image)
            .arg("create")
            .arg("-t")
            .arg("dir-rafs")
            .arg("-B")
            .arg(&bootstrap)
            .arg("-D")
            .arg(&blobs)
            .arg(&src)
            .output()
            .unwrap();
        assert!(out.status.success(), "nydus-image failed: {out:?}");
        Fixture {
            _tmp: tmp,
            bootstrap,
            blobs,
        }
    })
}

fn mount(store: &Path, parent: Option<&Path>, cache: &Path) -> AgentVfs {
    std::fs::create_dir_all(cache).unwrap();
    let f = fixture();
    let parent_line = parent
        .map(|p| format!(r#", "parent_store": "{}""#, p.display()))
        .unwrap_or_default();
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main"{} }}
}}"#,
        f.blobs.display(),
        cache.display(),
        store.display(),
        parent_line
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).unwrap();
    let cfg: ConfigV2 = serde_json::from_str(&json).unwrap();
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &f.bootstrap).unwrap()
}

fn ctx() -> Context {
    Context::default()
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn read_file(fs: &AgentVfs, path: &str) -> Vec<u8> {
    let c = ctx();
    let e = fs
        .lookup(&c, 1, &cstr(path.trim_start_matches('/')))
        .unwrap();
    let (handle, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0).unwrap();
    let handle = handle.unwrap();
    let mut out = Vec::new();
    let mut offset = 0;
    loop {
        let mut writer = VecWriter::default();
        let n = fs
            .read(&c, e.inode, handle, &mut writer, 4096, offset, None, 0)
            .unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&writer.0[..n]);
        offset += n as u64;
    }
    fs.release(&c, e.inode, 0, handle, false, false, None)
        .unwrap();
    fs.forget(&c, e.inode, 1);
    out
}

fn write_file(fs: &AgentVfs, path: &str, data: &[u8]) {
    let c = ctx();
    let name = path.trim_start_matches('/');
    match fs.lookup(&c, 1, &cstr(name)) {
        Ok(e) if e.inode != 0 => {
            let (handle, _, _) = fs
                .open(&c, e.inode, (libc::O_WRONLY | libc::O_TRUNC) as u32, 0)
                .unwrap();
            let handle = handle.unwrap();
            let mut reader = SliceReader::new(data);
            fs.write(
                &c,
                e.inode,
                handle,
                &mut reader,
                data.len() as u32,
                0,
                None,
                false,
                0,
                0,
            )
            .unwrap();
            fs.flush(&c, e.inode, handle, 0).unwrap();
            fs.release(&c, e.inode, 0, handle, false, false, None)
                .unwrap();
            fs.forget(&c, e.inode, 1);
        }
        Ok(_) | Err(_) => {
            let args = CreateIn {
                flags: 0,
                mode: 0o644,
                umask: 0,
                fuse_flags: 0,
            };
            let (e, handle, _, _) = fs.create(&c, 1, &cstr(name), args).unwrap();
            let handle = handle.unwrap();
            let mut reader = SliceReader::new(data);
            fs.write(
                &c,
                e.inode,
                handle,
                &mut reader,
                data.len() as u32,
                0,
                None,
                false,
                0,
                0,
            )
            .unwrap();
            fs.flush(&c, e.inode, handle, 0).unwrap();
            fs.release(&c, e.inode, 0, handle, false, false, None)
                .unwrap();
            fs.forget(&c, e.inode, 1);
        }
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
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(&mut self.0[start..])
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
        let n = buf.len().min(self.data.len() - self.pos);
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
        let n = count.min(self.data.len() - self.pos);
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

#[test]
fn sandbox_only_repository_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let parent_path = tmp.path().join("parent");
    let parent = mount(&parent_path, None, &tmp.path().join("cache-p"));
    write_file(&parent, "/shared.txt", b"base");
    parent.commit().unwrap();
    let base = parent.object_store().read_ref("main").unwrap().unwrap();
    let state = parent.save_state().unwrap();
    let child1 = mount(
        &tmp.path().join("child1"),
        Some(&parent_path),
        &tmp.path().join("cache-c1"),
    );
    child1.restore_state(&state).unwrap();
    let child2 = mount(
        &tmp.path().join("child2"),
        Some(&parent_path),
        &tmp.path().join("cache-c2"),
    );
    child2.restore_state(&state).unwrap();

    write_file(&child1, "/shared.txt", b"child-one");
    write_file(&child1, "/child1.txt", b"one");
    child1.commit().unwrap();
    let child1_head = child1.object_store().read_ref("main").unwrap().unwrap();
    write_file(&child2, "/child2.txt", b"two");
    child2.commit().unwrap();
    let child2_head = child2.object_store().read_ref("main").unwrap().unwrap();
    write_file(&parent, "/shared.txt", b"parent");
    write_file(&parent, "/parent-later.txt", b"later");
    parent.commit().unwrap();
    let parent_head = parent.object_store().read_ref("main").unwrap().unwrap();

    parent
        .fetch_ref(child1.object_store(), "main", "remotes/child1/main", None)
        .unwrap();
    let plan = parent.merge_plan("remotes/child1/main", "main").unwrap();
    assert_conflict(&plan, parent.object_store());
    assert!(parent.merge_abort(&plan.id).unwrap());
    assert_eq!(
        parent.object_store().read_ref("main").unwrap(),
        Some(parent_head)
    );
    assert_eq!(read_file(&parent, "/shared.txt"), b"parent");
    let plan = parent.merge_plan("remotes/child1/main", "main").unwrap();
    let ready = parent
        .merge_resolve(&plan.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    let merged1 = parent.merge_commit(&ready.id).unwrap();
    parent
        .fetch_ref(child2.object_store(), "main", "remotes/child2/main", None)
        .unwrap();
    let plan = parent.merge_plan("remotes/child2/main", "main").unwrap();
    assert!(plan.conflicts.is_empty());
    let merged2 = parent.merge_commit(&plan.id).unwrap();
    assert_final_graph(
        parent.object_store(),
        base,
        parent_head,
        child1_head,
        child2_head,
        merged1.commit,
        merged2.commit,
    );

    drop(child1);
    drop(child2);
    let pending: Vec<_> = parent.object_store().drain_pending().into_iter().collect();
    parent.object_store().fsync_pending(&pending).unwrap();
    parent.gc_store(false).unwrap();
    drop(parent);
    let parent = mount(&parent_path, None, &tmp.path().join("cache-p-reopen"));
    assert_eq!(read_file(&parent, "/shared.txt"), b"child-one");
    assert_eq!(read_file(&parent, "/child1.txt"), b"one");
    assert_eq!(read_file(&parent, "/child2.txt"), b"two");
    assert_eq!(read_file(&parent, "/parent-later.txt"), b"later");
    assert_final_graph(
        parent.object_store(),
        base,
        parent_head,
        child1_head,
        child2_head,
        merged1.commit,
        merged2.commit,
    );
}

#[test]
fn mixed_repository_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let parent_path = tmp.path().join("parent");
    let sandbox_parent = mount(&parent_path, None, &tmp.path().join("cache-p"));
    write_file(&sandbox_parent, "/shared.txt", b"base");
    sandbox_parent.commit().unwrap();
    let base = sandbox_parent
        .object_store()
        .read_ref("main")
        .unwrap()
        .unwrap();
    let state = sandbox_parent.save_state().unwrap();
    drop(sandbox_parent);
    let parent = HostWorkspace::open(&parent_path).unwrap();
    let sandbox_child = mount(
        &tmp.path().join("sandbox-child"),
        Some(&parent_path),
        &tmp.path().join("cache-sc"),
    );
    sandbox_child.restore_state(&state).unwrap();
    let host_child = HostWorkspace::seed(&tmp.path().join("host-child"), &parent, base).unwrap();

    write_file(&sandbox_child, "/shared.txt", b"child-one");
    write_file(&sandbox_child, "/child1.txt", b"one");
    sandbox_child.commit().unwrap();
    let child1_head = sandbox_child
        .object_store()
        .read_ref("main")
        .unwrap()
        .unwrap();
    host_child.write("/child2.txt", b"two").unwrap();
    host_child.commit().unwrap();
    let child2_head = host_child.head();
    parent.write("/shared.txt", b"parent").unwrap();
    parent.write("/parent-later.txt", b"later").unwrap();
    parent.commit().unwrap();
    let parent_head = parent.head();

    parent
        .repo
        .fetch_ref(
            sandbox_child.object_store(),
            "main",
            "remotes/child1/main",
            None,
        )
        .unwrap();
    let plan = parent
        .repo
        .merge_plan("remotes/child1/main", "main")
        .unwrap();
    assert_conflict(&plan, parent.store());
    assert!(parent.repo.merge_abort(&plan.id).unwrap());
    assert_eq!(parent.head(), parent_head);
    assert_eq!(parent.read("/shared.txt").unwrap(), b"parent");
    let plan = parent
        .repo
        .merge_plan("remotes/child1/main", "main")
        .unwrap();
    let ready = parent
        .repo
        .merge_resolve(&plan.id, b"/shared.txt", MergeResolution::Theirs)
        .unwrap();
    let merged1 = parent.repo.merge_commit(&ready.id).unwrap();
    parent.sync().unwrap();
    parent
        .repo
        .fetch_ref(host_child.store(), "main", "remotes/child2/main", None)
        .unwrap();
    let plan = parent
        .repo
        .merge_plan("remotes/child2/main", "main")
        .unwrap();
    assert!(plan.conflicts.is_empty());
    let merged2 = parent.repo.merge_commit(&plan.id).unwrap();
    parent.sync().unwrap();
    assert_final_graph(
        parent.store(),
        base,
        parent_head,
        child1_head,
        child2_head,
        merged1.commit,
        merged2.commit,
    );

    drop(sandbox_child);
    drop(host_child);
    parent.gc().unwrap();
    drop(parent);
    let parent = HostWorkspace::open(&parent_path).unwrap();
    assert_eq!(parent.read("/shared.txt").unwrap(), b"child-one");
    assert_eq!(parent.read("/child1.txt").unwrap(), b"one");
    assert_eq!(parent.read("/child2.txt").unwrap(), b"two");
    assert_eq!(parent.read("/parent-later.txt").unwrap(), b"later");
    assert_final_graph(
        parent.store(),
        base,
        parent_head,
        child1_head,
        child2_head,
        merged1.commit,
        merged2.commit,
    );
}

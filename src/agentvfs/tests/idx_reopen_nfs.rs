//! Same cold-reopen merge check as idx_reopen_dedup, but rooted wherever
//! AGENTVFS_TEST_ROOT points — the evaluation stores live on NFS, where a
//! just-renamed table's mapping is the interesting case.

use agentvfs::hash::Hash;
use agentvfs::object_store::ObjectStore;

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).expect("mkdir dst");
    for entry in std::fs::read_dir(src).expect("read src") {
        let entry = entry.expect("dir entry");
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&entry.path(), &dst_path);
        } else {
            std::fs::copy(entry.path(), dst_path).expect("copy file");
        }
    }
}

#[test]
fn cold_reopen_merge_on_configured_root_keeps_objects_usable() {
    let base = std::env::var("AGENTVFS_TEST_ROOT").unwrap_or_else(|_| {
        std::env::temp_dir().to_string_lossy().into_owned()
    });
    let work = std::path::Path::new(&base).join(format!("idx-nfs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("mkdir work");

    let root = work.join("store");
    let store = ObjectStore::new_pack(&root);
    store.init_layout().expect("init layout");
    let bodies: Vec<Vec<u8>> = (0..256u32)
        .map(|i| format!("nfs-body-{i}").into_bytes())
        .collect();
    let hashes: Vec<Hash> = bodies
        .iter()
        .map(|body| store.write_blob(body).expect("write blob"))
        .collect();
    store
        .compare_and_swap_ref("main", None, &hashes[0])
        .expect("create ref");
    drop(store);

    let copy = work.join("copy");
    copy_dir(&root, &copy);
    let store = ObjectStore::new_pack(&copy);
    store.init_layout().expect("open the copied store");

    let lost: Vec<&Hash> = hashes
        .iter()
        .filter(|hash| store.read_blob(hash).is_err())
        .collect();
    assert!(
        lost.is_empty(),
        "{} of {} objects unreadable after a cold-reopen merge on {}",
        lost.len(),
        hashes.len(),
        base
    );

    let pack = copy.join("data.pack");
    let before = std::fs::metadata(&pack).expect("stat pack").len();
    let again = store.write_blob(&bodies[0]).expect("re-write blob");
    assert_eq!(again, hashes[0]);
    let after = std::fs::metadata(&pack).expect("stat pack").len();
    assert_eq!(before, after, "dedup must hold after a cold-reopen merge");

    let _ = std::fs::remove_dir_all(&work);
}

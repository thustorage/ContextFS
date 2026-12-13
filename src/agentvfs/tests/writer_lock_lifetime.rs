//! Stress the create -> drop -> reopen pattern that intermittently fails
//! under a loaded `pack_store` run with "already has a live writer". On a
//! conflict it reports every fd still pointing inside the store root, so the
//! holder of `writer.lock` is visible instead of guessed.

use agentvfs::ObjectStore;

/// Does `tempfile::tempdir()` hand two threads the same directory name?
/// tempfile re-seeds a fastrand RNG per call, and fastrand seeds per thread
/// from the clock — threads started in the same instant would then collide,
/// and two stores on one path fight over writer.lock.
#[test]
fn concurrent_tempdirs_are_unique() {
    let mut names = Vec::new();
    for _ in 0..20 {
        let round: Vec<String> = (0..64)
            .map(|_| {
                std::thread::spawn(|| {
                    let dir = tempfile::tempdir().unwrap();
                    dir.path().file_name().unwrap().to_string_lossy().to_string()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        names.extend(round);
    }
    let total = names.len();
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    println!("created {total} tempdirs, {} distinct", sorted.len());
    assert_eq!(
        sorted.len(),
        total,
        "duplicate tempdir names under concurrency"
    );
}

fn fds_under(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return out;
    };
    for entry in entries.flatten() {
        if let Ok(target) = std::fs::read_link(entry.path()) {
            if target.starts_with(root) {
                out.push(format!(
                    "fd {} -> {}",
                    entry.file_name().to_string_lossy(),
                    target.display()
                ));
            }
        }
    }
    out
}

fn round(root: &std::path::Path) -> Result<(), String> {
    {
        let store = ObjectStore::new_pack(root);
        store.init_layout().map_err(|e| format!("create: {e}"))?;
        let hash = store.write_blob(b"payload").map_err(|e| format!("write: {e}"))?;
        let pending: Vec<_> = store.drain_pending().into_iter().collect();
        store
            .fsync_pending(&pending)
            .map_err(|e| format!("checkpoint: {e}"))?;
        store
            .write_ref("main", &hash)
            .map_err(|e| format!("write_ref: {e}"))?;
    }
    let reopened = ObjectStore::new_pack(root);
    reopened.init_layout().map_err(|e| {
        format!(
            "reopen after drop: {e}\nopen fds under {}: {:#?}",
            root.display(),
            fds_under(root)
        )
    })?;
    Ok(())
}

#[test]
fn reopen_after_drop_never_sees_a_live_writer() {
    for index in 0..300 {
        let dir = tempfile::tempdir().unwrap();
        if let Err(report) = round(dir.path()) {
            panic!("round {index}: {report}");
        }
    }
}

#[test]
fn concurrent_reopen_after_drop_never_sees_a_live_writer() {
    let handles: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for index in 0..100 {
                    let dir = tempfile::tempdir().unwrap();
                    if let Err(report) = round(dir.path()) {
                        panic!("thread round {index}: {report}");
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
}

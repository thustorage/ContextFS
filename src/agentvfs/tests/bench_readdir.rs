//! Phase 7.5 diagnostic bench (not a pass/fail test — `#[ignore]`d by
//! default): times the `AgentVfs` opendir/readdir sweep in-process, with a
//! RAFS base shaped like Gate 7's corpus (20 dirs × 100 base children) and
//! an optional overlay tree of N_OVL files elsewhere (default 10,000,
//! matching Gate 7's ~11.6k-entry tree). Run:
//!   cargo test -p agentvfs --test bench_readdir -- --ignored --nocapture
//! Env: N_OVL=0 skips the overlay seeding.

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use agentvfs::inode_table::ROOT_ID;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::api::filesystem::{Context, DirEntry, Entry, FileSystem};
use nydus_api::ConfigV2;

fn nydus_image() -> PathBuf {
    std::env::var("NYDUS_IMAGE").map(PathBuf::from).unwrap_or_else(|_| {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest
            .ancestors()
            .nth(2)
            .unwrap_or_else(|| manifest.parent().unwrap())
            .join("thirdparty/nydus/target/debug/nydus-image")
    })
}

fn build_rafs(src: &Path, bootstrap: &Path, blobs: &Path) {
    std::fs::create_dir_all(blobs).expect("mkdir blobs");
    let out = Command::new(nydus_image())
        .arg("create")
        .arg("-t")
        .arg("dir-rafs")
        .arg("-B")
        .arg(bootstrap)
        .arg("-D")
        .arg(blobs)
        .arg(src)
        .output()
        .expect("run nydus-image");
    assert!(
        out.status.success(),
        "nydus-image failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn mount(bootstrap: &Path, blobs: &Path, tmp: &Path) -> AgentVfs {
    let store = tmp.join("store");
    let cache = tmp.join("cache");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
    let json = format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "compressed": false, "validate": false, "filecache": {{ "work_dir": "{}" }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }},
  "agentvfs": {{ "store": "{}", "branch": "main" }}
}}"#,
        blobs.display(),
        cache.display(),
        store.display()
    );
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    AgentVfs::new(&doc.agentvfs, Arc::new(cfg), bootstrap).expect("AgentVfs::new")
}

fn ctx() -> Context {
    Context::default()
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// Lookup every component of `path` from the root; the returned entry holds
/// one ref (the caller forgets), intermediates are forgotten.
fn lp(fs: &AgentVfs, path: &str) -> io::Result<Entry> {
    let c = ctx();
    let comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() {
        return fs.lookup(&c, ROOT_ID, &cstr("."));
    }
    let mut ino = ROOT_ID;
    let mut entry = None;
    for comp in comps {
        let e = fs.lookup(&c, ino, &cstr(comp))?;
        if ino != ROOT_ID {
            fs.forget(&c, ino, 1);
        }
        ino = e.inode;
        entry = Some(e);
    }
    Ok(entry.expect("non-empty component list"))
}

fn mkdir_file(fs: &AgentVfs, dir: &str, name: &str) -> io::Result<()> {
    let c = ctx();
    let pino = lp(fs, dir)?.inode;
    let args = CreateIn {
        flags: 0,
        mode: 0o644,
        umask: 0,
        fuse_flags: 0,
    };
    let (e, h, _, _) = fs.create(&c, pino, &cstr(name), args)?;
    let h = h.expect("handle");
    fs.release(&c, e.inode, 0, h, false, false, None)?;
    fs.forget(&c, pino, 1);
    fs.forget(&c, e.inode, 1);
    Ok(())
}

fn sweep(fs: &AgentVfs, dir_ino: u64) -> io::Result<usize> {
    let c = ctx();
    let (h, _) = fs.opendir(&c, dir_ino, 0)?;
    let h = h.expect("dir handle");
    let mut n = 0usize;
    let mut offset = 0u64;
    loop {
        let mut batch = 0usize;
        fs.readdir(&c, dir_ino, h, 0, offset, &mut |_de: DirEntry| {
            batch += 1;
            Ok(1)
        })?;
        if batch == 0 {
            break;
        }
        n += batch;
        offset = n as u64;
    }
    fs.releasedir(&c, dir_ino, 0, h)?;
    Ok(n)
}

#[test]
#[ignore]
fn bench_readdir_sweep() {
    let n_ovl: usize = std::env::var("N_OVL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let src = root.join("src");
    for d in 0..20 {
        let dir = src.join(format!("d{d:02}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..100 {
            std::fs::write(dir.join(format!("f{f}.txt")), b"bench file\n").expect("write");
        }
    }
    let bootstrap = root.join("boot.rafs");
    let blobs = root.join("blobs");
    build_rafs(&src, &bootstrap, &blobs);
    let fs = mount(&bootstrap, &blobs, root);

    // Seed the overlay elsewhere so the tree carries Gate 7's ~10k entries.
    if n_ovl > 0 {
        let c = ctx();
        fs.mkdir(&c, ROOT_ID, &cstr("ovl"), 0o755, 0).expect("mkdir /ovl");
        let per_dir = 100;
        let n_dirs = n_ovl / per_dir;
        for d in 0..n_dirs {
            let dname = format!("od{d:03}");
            let oino = lp(&fs, "/ovl").unwrap().inode;
            fs.mkdir(&c, oino, &cstr(&dname), 0o755, 0).expect("mkdir od");
            for f in 0..per_dir {
                mkdir_file(&fs, &format!("/ovl/{dname}"), &format!("f{f}")).unwrap();
            }
        }
        let mut tree_entries = 0usize;
        fs.working_tree()
            .for_each_including_deleted(&mut |_, _| tree_entries += 1);
        println!("tree_entries={tree_entries}");
    }

    // Warm pass (RAFS meta/inode caches), then 5 measured rounds × 20 dirs.
    let dinos: Vec<u64> = (0..20)
        .map(|d| lp(&fs, &format!("/d{d:02}")).unwrap().inode)
        .collect();
    for &ino in &dinos {
        assert_eq!(sweep(&fs, ino).unwrap(), 100);
    }
    let mut samples: Vec<u128> = Vec::new();
    for _ in 0..5 {
        for &ino in &dinos {
            let t0 = Instant::now();
            sweep(&fs, ino).unwrap();
            samples.push(t0.elapsed().as_micros());
        }
    }
    samples.sort_unstable();
    let p50 = samples[samples.len() / 2];
    let min = samples[0];
    let max = *samples.last().unwrap();
    println!(
        "BENCH readdir_sweep n={} p50={p50}us min={min}us max={max}us (100 base children/dir, n_ovl={n_ovl})",
        samples.len()
    );

    // Reference: stat pass over the same 100 children of one dir.
    let t0 = Instant::now();
    for f in 0..100 {
        lp(&fs, &format!("/d00/f{f}.txt")).unwrap();
    }
    println!("BENCH stat_pass_100 {}us", t0.elapsed().as_micros());

    // Decompose: the vfs_bench sweep pays a dir-path lookup (the C opendir(3)
    // resolves the path) + FUSE OPENDIR + READDIRs. Time each side.
    let mut lp_samples: Vec<u128> = Vec::new();
    for _ in 0..5 {
        for d in 0..20 {
            let t0 = Instant::now();
            let e = lp(&fs, &format!("/d{d:02}")).unwrap();
            lp_samples.push(t0.elapsed().as_micros());
            fs.forget(&ctx(), e.inode, 1);
        }
    }
    lp_samples.sort_unstable();
    println!(
        "BENCH dir_lookup n={} p50={}us min={}us max={}us",
        lp_samples.len(),
        lp_samples[lp_samples.len() / 2],
        lp_samples[0],
        lp_samples[lp_samples.len() - 1]
    );

    // Bisect: opendir+releasedir only (dir_snapshot cost, no readdir walk).
    let mut od: Vec<u128> = Vec::new();
    let mut rd: Vec<u128> = Vec::new();
    for _ in 0..5 {
        for &ino in &dinos {
            let t0 = Instant::now();
            let (h, _) = fs.opendir(&ctx(), ino, 0).unwrap();
            od.push(t0.elapsed().as_micros());
            let t1 = Instant::now();
            fs.releasedir(&ctx(), ino, 0, h.unwrap()).unwrap();
            rd.push(t1.elapsed().as_micros());
        }
    }
    od.sort_unstable();
    rd.sort_unstable();
    println!(
        "BENCH opendir_only n={} p50={}us min={}us max={}us",
        od.len(),
        od[od.len() / 2],
        od[0],
        od[od.len() - 1]
    );
    println!(
        "BENCH releasedir_only n={} p50={}us min={}us max={}us",
        rd.len(),
        rd[rd.len() / 2],
        rd[0],
        rd[rd.len() - 1]
    );

    // Bisect: sweep of an overlay-heavy dir (100 overlay children, no RAFS
    // walk) — separates the RAFS base-child path from the table/handle path.
    if n_ovl > 0 {
        let oino = lp(&fs, "/ovl/od000").unwrap().inode;
        let mut os: Vec<u128> = Vec::new();
        for _ in 0..20 {
            let t0 = Instant::now();
            sweep(&fs, oino).unwrap();
            os.push(t0.elapsed().as_micros());
        }
        os.sort_unstable();
        println!(
            "BENCH overlay_sweep n={} p50={}us min={}us max={}us (100 overlay children)",
            os.len(),
            os[os.len() / 2],
            os[0],
            os[os.len() - 1]
        );
    }

    // The guest kernel serves getdents via FUSE_READDIRPLUS (probe, Phase
    // 7.5): time THAT handler — opendir + readdirplus pages + releasedir,
    // forgetting each plus entry's ref as the kernel would.
    let mut rp: Vec<u128> = Vec::new();
    for _ in 0..5 {
        for &ino in &dinos {
            let c = ctx();
            let t0 = Instant::now();
            let (h, _) = fs.opendir(&c, ino, 0).unwrap();
            let h = h.unwrap();
            let mut offset = 0u64;
            let mut forgets: Vec<u64> = Vec::new();
            loop {
                let mut batch = 0usize;
                fs.readdirplus(&c, ino, h, 0, offset, &mut |de: DirEntry, _e: Entry| {
                    batch += 1;
                    forgets.push(de.ino);
                    Ok(1)
                })
                .unwrap();
                if batch == 0 {
                    break;
                }
                offset += batch as u64;
            }
            fs.releasedir(&c, ino, 0, h).unwrap();
            for f in forgets {
                fs.forget(&c, f, 1);
            }
            rp.push(t0.elapsed().as_micros());
        }
    }
    rp.sort_unstable();
    println!(
        "BENCH readdirplus_sweep n={} p50={}us min={}us max={}us (100 base children/dir)",
        rp.len(),
        rp[rp.len() / 2],
        rp[0],
        rp[rp.len() - 1]
    );
}

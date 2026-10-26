use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use agentvfs::{AgentVfs, AgentVfsConfigDoc};
use fuse_backend_rs::abi::fuse_abi::{FsOptions, OpenOptions, FUSE_ATTR_DAX};
use fuse_backend_rs::api::filesystem::{Context, FileSystem};
use nydus_api::ConfigV2;

fn nydus_image() -> PathBuf {
    std::env::var("NYDUS_IMAGE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .join("thirdparty/nydus/target/debug/nydus-image")
        })
}

fn mount(root: &Path) -> AgentVfs {
    let fixture = std::env::var_os("RELLESS_FIXTURE").map(PathBuf::from);
    let (bootstrap, blobs) = if let Some(fixture) = &fixture {
        (fixture.join("boot-dax.rafs"), fixture.join("blobs-dax"))
    } else {
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello"), vec![7u8; 8192]).unwrap();
        let blobs = root.join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        let bootstrap = root.join("boot.rafs");
        let out = Command::new(nydus_image())
            .args(["create", "-t", "dir-rafs", "-B"])
            .arg(&bootstrap)
            .arg("-D")
            .arg(&blobs)
            .args(["--compressor", "none"])
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (bootstrap, blobs)
    };
    let cache = root.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let cfg = Arc::new(
        serde_json::from_value::<ConfigV2>(serde_json::json!({
            "version": 2,
            "backend": {"type": "localfs", "localfs": {"dir": blobs}},
            "cache": {"type": "blobcache", "compressed": false, "validate": false,
                      "filecache": {"work_dir": cache}},
            "rafs": {"mode": "direct", "validate": false, "enable_xattr": true}
        }))
        .unwrap(),
    );
    let mut mount = serde_json::json!({"store": root.join("store"), "dax": true});
    if fixture.is_some() {
        mount["dax_prefixes"] = serde_json::json!(["/opt/miniconda3", "/usr"]);
        mount["dax_exclude_prefixes"] = serde_json::json!(["/opt/miniconda3/conda-meta"]);
    }
    let doc: AgentVfsConfigDoc = serde_json::from_value(serde_json::json!({
        "agentvfs": mount
    }))
    .unwrap();
    AgentVfs::new(&doc.agentvfs, cfg, &bootstrap).unwrap()
}

#[test]
fn negotiated_relless_open_is_counted() {
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("AGENTVFS_CENSUS_DIR", tmp.path());
    let fs = mount(tmp.path());
    let mut vfs_opts = fuse_backend_rs::api::VfsOptions::default();
    vfs_opts.no_open = false;
    vfs_opts.no_writeback = true;
    let vfs = fuse_backend_rs::api::Vfs::new(vfs_opts);
    vfs.mount(Box::new(fs), "/").unwrap();
    let ctx = Context::default();
    let path = std::env::var("RELLESS_PATH").unwrap_or_else(|_| "hello".into());
    let mut inode = 1;
    let mut attr_flags = 0;
    for part in path.trim_matches('/').split('/') {
        let entry = vfs
            .lookup(&ctx, inode.into(), &std::ffi::CString::new(part).unwrap())
            .unwrap();
        inode = entry.inode;
        attr_flags = entry.attr_flags;
    }
    assert_ne!(attr_flags & FUSE_ATTR_DAX, 0);
    let opts = vfs.init(FsOptions::all()).unwrap();
    assert!(opts.contains(FsOptions::AGENTVFS_RELLESS));
    let (handle, open_opts, _) = vfs
        .open(&ctx, inode.into(), libc::O_RDONLY as u32, 0)
        .unwrap();
    assert_eq!(handle, None);
    assert!(open_opts.contains(OpenOptions::AGENTVFS_RELLESS));

    let path = tmp
        .path()
        .join(format!("census-fs-{}.jsonl", std::process::id()));
    let mut text = String::new();
    for _ in 0..60 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        text = std::fs::read_to_string(&path).unwrap();
        if text
            .lines()
            .any(|line| line.contains("\"type\":\"snap\"") && line.contains("\"open.relless\""))
        {
            break;
        }
    }
    let last = text
        .lines()
        .rev()
        .find_map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).ok()?;
            (row.get("type")?.as_str()? == "snap").then_some(row)
        })
        .expect("census snapshot");
    assert_eq!(last["stages"]["open.relless"][0], 1, "{text}");
}

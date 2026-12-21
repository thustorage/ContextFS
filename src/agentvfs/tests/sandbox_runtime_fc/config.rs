use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::time::Duration;

use agentvfs::hash::Hash;
use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    derive_sandbox_paths, derived_sockets_checked, ensure_fifo, firecracker_process_spec,
    nydusd_process_spec, nydusd_restore_process_spec, open_fifo_nonblocking, render_nydusd_config,
    render_nydusd_config_with_options, resolve_nydusd_sources, sandbox_media_paths,
    serve_socket_paths, write_nydusd_config, write_nydusd_config_with_options,
    FC_MAX_UNIX_SOCKET_BYTES, FIRECRACKER_LOG_FILE, GUEST_FIFO_FILE, GUEST_LOG_FILE,
    MEMSERVE_SOCK_ENV, NYDUSD_CONFIG_FILE, NYDUSD_STDERR_LOG_FILE,
};
use agentvfs::sandbox_runtime::MAX_UNIX_SOCKET_PATH_BYTES;
use agentvfs::sandbox_runtime_process::StdioSpec;
use serde_json::json;

use crate::common::{is_fifo, parse_config, TestDir};

fn full_config_value(dir: &TestDir) -> serde_json::Value {
    let sandbox_dir = dir.join("sb");
    let socket_dir = dir.join("s");
    let store = dir.join("store");
    let parent = dir.join("parent");
    let bootstrap = dir.join("boot.rafs");
    let blobs = dir.join("blobs");
    let cache = dir.join("mycache");
    let fc_sock = socket_dir.join("fc.sock");
    json!({
        "sandbox_dir": sandbox_dir.to_string_lossy(),
        "store": store.to_string_lossy(),
        "parent_store": parent.to_string_lossy(),
        "branch": "main",
        "bootstrap": bootstrap.to_string_lossy(),
        "nydusd": {
            "binary": "/usr/bin/nydusd",
            "request_queues": 4,
            "entry_timeout_ms": 1500,
            "attr_timeout_ms": 250,
            "blobs_dir": blobs.to_string_lossy(),
            "cache_dir": cache.to_string_lossy(),
        },
        "vmm": "firecracker",
        "firecracker": {
            "binary": "/usr/bin/firecracker",
            "kernel_image": dir.join("vmlinuz").to_string_lossy(),
            "initrd": dir.join("initrd.cpio.gz").to_string_lossy(),
            "vcpu_count": 2,
            "mem_size_mib": 1024,
            "boot_args": "console=ttyS0 reboot=k panic=1 pci=off custom=1",
        },
        "mem": {"capture": "fs_only"},
        "socket_dir": socket_dir.to_string_lossy(),
        "agentvfs": {"fc_api_sock": fc_sock.to_string_lossy()},
    })
}

#[test]
fn nydusd_config_render_maps_fs_only_fields() {
    let dir = TestDir::new("cfg1");
    let config = parse_config(full_config_value(&dir));
    let rendered = render_nydusd_config(&config).expect("render config");
    assert_eq!(rendered["version"], json!(2));
    assert_eq!(rendered["backend"]["type"], json!("localfs"));
    assert_eq!(
        rendered["backend"]["localfs"]["dir"],
        json!(dir.join("blobs").to_string_lossy())
    );
    assert_eq!(rendered["cache"]["type"], json!("blobcache"));
    assert_eq!(rendered["cache"]["compressed"], json!(false));
    assert_eq!(rendered["cache"]["validate"], json!(false));
    assert_eq!(
        rendered["cache"]["filecache"]["work_dir"],
        json!(dir.join("mycache").to_string_lossy())
    );
    assert_eq!(rendered["rafs"]["mode"], json!("direct"));
    assert_eq!(rendered["rafs"]["validate"], json!(false));
    assert_eq!(rendered["rafs"]["enable_xattr"], json!(true));
    let agentvfs = &rendered["agentvfs"];
    assert_eq!(
        agentvfs["store"],
        json!(dir.join("store").to_string_lossy())
    );
    assert_eq!(agentvfs["branch"], json!("main"));
    assert_eq!(
        agentvfs["parent_store"],
        json!(dir.join("parent").to_string_lossy())
    );
    assert_eq!(agentvfs["entry_timeout_secs"], json!(1.5));
    assert_eq!(agentvfs["attr_timeout_secs"], json!(0.25));
    assert_eq!(
        agentvfs["fc_api_sock"],
        json!(dir.join("s").join("fc.sock").to_string_lossy())
    );
    let text = rendered.to_string();
    for forbidden in ["block", "memserve", "dax", "dax_window", "runtime/prepare"] {
        assert!(
            !text.contains(forbidden),
            "fs_only nydusd config must not contain {forbidden:?}: {text}"
        );
    }
    let written_path = dir.join("rendered.json");
    let written = write_nydusd_config(&config, &written_path).expect("write config");
    assert_eq!(written, rendered);
    let on_disk: serde_json::Value =
        serde_json::from_slice(&fs::read(&written_path).unwrap()).unwrap();
    assert_eq!(on_disk, rendered);
    assert_eq!(
        fs::metadata(&written_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn nydusd_config_renders_recursive_parent_stores_chain() {
    let dir = TestDir::new("cfgchain");
    let config = parse_config(full_config_value(&dir));
    let parent = dir.join("parent");
    let grand = dir.join("grand");
    let great = dir.join("great");

    let single = render_nydusd_config_with_options(&config, None, &[parent.clone()])
        .expect("single layer chain renders");
    assert_eq!(
        single["agentvfs"]["parent_store"],
        json!(parent.to_string_lossy())
    );
    assert!(single["agentvfs"].get("parent_stores").is_none());

    let chain = vec![parent.clone(), grand.clone(), great.clone()];
    let rendered = render_nydusd_config_with_options(&config, None, &chain)
        .expect("recursive chain renders");
    assert_eq!(
        rendered["agentvfs"]["parent_store"],
        json!(parent.to_string_lossy())
    );
    assert_eq!(
        rendered["agentvfs"]["parent_stores"],
        json!(vec![
            parent.to_string_lossy(),
            grand.to_string_lossy(),
            great.to_string_lossy(),
        ])
    );
    let written_path = dir.join("chain.json");
    let written =
        write_nydusd_config_with_options(&config, &written_path, None, &chain).unwrap();
    assert_eq!(written, rendered);
    let on_disk: serde_json::Value =
        serde_json::from_slice(&fs::read(&written_path).unwrap()).unwrap();
    assert_eq!(on_disk, rendered);
    assert_eq!(
        fs::metadata(&written_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let mismatched = render_nydusd_config_with_options(
        &config,
        None,
        &[grand.clone(), parent.clone()],
    )
    .expect_err("direct parent must be the nearest chain entry");
    assert!(
        mismatched
            .to_string()
            .contains("must equal the nearest parent_stores entry"),
        "unexpected error: {mismatched}"
    );
    let relative = render_nydusd_config_with_options(
        &config,
        None,
        &[parent.clone(), PathBuf::from("relative/grand")],
    )
    .expect_err("relative layer rejected");
    assert!(
        relative.to_string().contains("must be absolute"),
        "unexpected error: {relative}"
    );

    let parentless = parse_config(json!({
        "sandbox_dir": dir.join("sb2").to_string_lossy(),
        "store": dir.join("store2").to_string_lossy(),
        "branch": "main",
        "bootstrap": dir.join("boot.rafs").to_string_lossy(),
        "nydusd": {"binary": "/usr/bin/nydusd"},
        "vmm": "firecracker",
        "mem": {"capture": "fs_only"},
        "socket_dir": dir.join("s2").to_string_lossy(),
    }));
    let unexpected = render_nydusd_config_with_options(&parentless, None, &[parent.clone()])
        .expect_err("chain requires a matching direct parent");
    assert!(
        unexpected
            .to_string()
            .contains("must equal the nearest parent_stores entry"),
        "unexpected error: {unexpected}"
    );
}

#[test]
fn nydusd_source_and_cache_paths_default_from_bootstrap() {
    let dir = TestDir::new("cfg2");
    let bootstrap = dir.join("p0").join("boot.rafs");
    let config = parse_config(json!({
        "sandbox_dir": dir.join("sb").to_string_lossy(),
        "store": dir.join("store").to_string_lossy(),
        "branch": "main",
        "bootstrap": bootstrap.to_string_lossy(),
        "nydusd": {"binary": "/usr/bin/nydusd"},
        "vmm": "firecracker",
        "mem": {"capture": "fs_only"},
        "socket_dir": dir.join("s").to_string_lossy(),
    }));
    let sources = resolve_nydusd_sources(&config).unwrap();
    assert_eq!(sources.bootstrap, bootstrap);
    assert_eq!(sources.blobs_dir, dir.join("p0").join("blobs"));
    assert_eq!(sources.cache_dir, dir.join("sb").join("cache"));
    let rendered = render_nydusd_config(&config).unwrap();
    assert_eq!(rendered["agentvfs"]["entry_timeout_secs"], json!(1.0));
    assert_eq!(rendered["agentvfs"]["attr_timeout_secs"], json!(1.0));
    assert!(rendered["agentvfs"].get("parent_store").is_none());
    assert!(rendered["agentvfs"].get("fc_api_sock").is_none());

    let rafs_only = parse_config(json!({
        "sandbox_dir": dir.join("sb2").to_string_lossy(),
        "store": dir.join("store2").to_string_lossy(),
        "branch": "main",
        "rafs": dir.join("alt").join("boot.rafs").to_string_lossy(),
        "nydusd": {"binary": "/usr/bin/nydusd"},
        "vmm": "firecracker",
        "mem": {"capture": "fs_only"},
        "socket_dir": dir.join("s2").to_string_lossy(),
    }));
    let sources = resolve_nydusd_sources(&rafs_only).unwrap();
    assert_eq!(sources.bootstrap, dir.join("alt").join("boot.rafs"));
    assert_eq!(sources.blobs_dir, dir.join("alt").join("blobs"));
}

#[test]
fn short_socket_paths_are_validated_for_every_derived_leaf() {
    let dir = TestDir::new("cfg3");
    let base = parse_config(full_config_value(&dir));
    let sockets = derived_sockets_checked(&base).expect("short derived sockets");
    assert!(sockets.vhost.as_os_str().len() <= FC_MAX_UNIX_SOCKET_BYTES);
    assert!(sockets.nydusd_api.as_os_str().len() <= FC_MAX_UNIX_SOCKET_BYTES);
    assert!(sockets.firecracker_api.as_os_str().len() <= FC_MAX_UNIX_SOCKET_BYTES);

    // socket_dir itself fits, but every derived leaf exceeds sun_path.
    let too_long = format!("/{}", "x".repeat(99));
    assert_eq!(too_long.len(), 100);
    assert!(too_long.len() <= MAX_UNIX_SOCKET_PATH_BYTES);
    let mut bad = base.clone();
    bad.socket_dir = too_long.into();
    assert!(bad.validate().is_err());
    assert!(derived_sockets_checked(&bad).is_err());

    // Boundary: socket_dir + "/vhost.sock" is exactly 107 bytes -> allowed.
    let boundary = format!("/{}", "y".repeat(95));
    let mut ok = base.clone();
    ok.socket_dir = boundary.clone().into();
    assert_eq!(boundary.len(), 96);
    let sockets = derived_sockets_checked(&ok).expect("boundary socket_dir valid");
    assert_eq!(sockets.vhost.as_os_str().len(), FC_MAX_UNIX_SOCKET_BYTES);
    // One byte longer -> rejected.
    let mut over = base;
    over.socket_dir = format!("/{}", "y".repeat(96)).into();
    assert!(derived_sockets_checked(&over).is_err());
}

#[test]
fn nydusd_process_spec_matches_virtiofs_argv_and_stdio() {
    let dir = TestDir::new("cfg4");
    let config = parse_config(full_config_value(&dir));
    let state_dir = dir.join("state");
    let paths = derive_sandbox_paths(&config, &state_dir).unwrap();
    let media = sandbox_media_paths(&config);
    assert_eq!(
        media.nydusd_config,
        config.sandbox_dir.join(NYDUSD_CONFIG_FILE)
    );
    assert_eq!(
        media.nydusd_stderr_log,
        config.sandbox_dir.join(NYDUSD_STDERR_LOG_FILE)
    );
    let spec = nydusd_process_spec(&config, &paths).unwrap();
    assert_eq!(spec.program, config.nydusd.binary);
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "virtiofs".to_string(),
            "--sock".to_string(),
            paths.vhost_socket.to_string_lossy().into_owned(),
            "--rlimit-nofile".to_string(),
            "0".to_string(),
            "--apisock".to_string(),
            paths.nydusd_api_socket.to_string_lossy().into_owned(),
            "--log-file".to_string(),
            media.nydusd_log.to_string_lossy().into_owned(),
            "--config".to_string(),
            media.nydusd_config.to_string_lossy().into_owned(),
            "--bootstrap".to_string(),
            dir.join("boot.rafs").to_string_lossy().into_owned(),
            "--request-queues".to_string(),
            "4".to_string(),
        ]
    );
    assert_eq!(
        spec.current_dir.as_deref(),
        Some(config.sandbox_dir.as_path())
    );
    assert_eq!(spec.stdin, StdioSpec::Null);
    assert_eq!(spec.stdout, StdioSpec::Null);
    assert_eq!(spec.stderr, StdioSpec::File(media.nydusd_stderr_log));
    assert!(spec
        .env
        .iter()
        .all(|(key, _)| key != "AGENTVFS_MEMSERVE_SOCK"));

    let mut single_queue = config.clone();
    single_queue.nydusd.request_queues = 1;
    let spec = nydusd_process_spec(&single_queue, &paths).unwrap();
    assert!(spec.args.iter().all(|arg| arg != "--request-queues"));
}

#[test]
fn firecracker_process_spec_uses_serial_fifo_and_guest_logs() {
    let dir = TestDir::new("cfg5");
    let config = parse_config(full_config_value(&dir));
    let state_dir = dir.join("state");
    let paths = derive_sandbox_paths(&config, &state_dir).unwrap();
    let media = sandbox_media_paths(&config);
    fs::create_dir_all(&config.sandbox_dir).unwrap();
    ensure_fifo(&media.fifo).unwrap();
    let fifo = open_fifo_nonblocking(&media.fifo).unwrap();
    let spec = firecracker_process_spec(&config, &paths, &fifo, "sb-1").unwrap();
    assert_eq!(spec.program, config.firecracker.as_ref().unwrap().binary);
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "--api-sock".to_string(),
            paths.firecracker_api_socket.to_string_lossy().into_owned(),
            "--id".to_string(),
            "agentvfs-fc-sb-1".to_string(),
        ]
    );
    assert_eq!(
        spec.current_dir.as_deref(),
        Some(config.socket_dir.as_path())
    );
    assert_eq!(
        spec.stdin,
        StdioSpec::Fd(std::os::fd::AsRawFd::as_raw_fd(&fifo))
    );
    assert_eq!(spec.stdout, StdioSpec::File(media.guest_log.clone()));
    assert_eq!(spec.stderr, StdioSpec::File(media.firecracker_log.clone()));
    assert_eq!(media.guest_log, config.sandbox_dir.join(GUEST_LOG_FILE));
    assert_eq!(
        media.firecracker_log,
        config.sandbox_dir.join(FIRECRACKER_LOG_FILE)
    );

    let mut no_fc = config;
    no_fc.firecracker = None;
    assert!(firecracker_process_spec(&no_fc, &paths, &fifo, "sb-1").is_err());
}

#[test]
fn fifo_creation_open_and_roundtrip() {
    let dir = TestDir::new("cfg6");
    fs::create_dir_all(dir.path()).unwrap();
    let fifo_path = dir.join(GUEST_FIFO_FILE);
    ensure_fifo(&fifo_path).unwrap();
    assert!(is_fifo(&fifo_path));
    assert_eq!(
        fs::metadata(&fifo_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut host = open_fifo_nonblocking(&fifo_path).unwrap();
    host.write_all(b"DRAIN 7\n").unwrap();
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo_path)
        .unwrap();
    let mut payload = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while payload.len() < 8 && std::time::Instant::now() < deadline {
        let mut chunk = [0u8; 64];
        match reader.read(&mut chunk) {
            Ok(read) if read > 0 => payload.extend_from_slice(&chunk[..read]),
            Ok(_) => std::thread::sleep(Duration::from_millis(5)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(error) => panic!("fifo read failed: {error}"),
        }
    }
    assert_eq!(payload, b"DRAIN 7\n");

    // Re-creating over an existing FIFO replaces it; a regular file is refused.
    ensure_fifo(&fifo_path).unwrap();
    assert!(is_fifo(&fifo_path));
    let regular = dir.write_file("not-a-fifo", b"x");
    assert!(ensure_fifo(&regular).is_err());
}


#[test]
fn live_config_renders_typed_dax_fc_api_sock_and_per_sandbox_restore_env() {
    let dir = TestDir::new("cfglive");
    let socket_dir = dir.join("s");
    let value = json!({
        "sandbox_dir": dir.join("sb").to_string_lossy(),
        "store": dir.join("store").to_string_lossy(),
        "branch": "main",
        "bootstrap": dir.join("boot.rafs").to_string_lossy(),
        "nydusd": {"binary": "/usr/bin/nydusd"},
        "vmm": "firecracker",
        "firecracker": {
            "binary": "/usr/bin/firecracker",
            "kernel_image": dir.join("vmlinuz").to_string_lossy(),
            "vcpu_count": 1,
            "mem_size_mib": 512,
        },
        "mem": {
            "capture": "live_deferred",
            "land": "deferred",
            "dirty": "union",
            "prefault": "required",
            "root_guard": "swap_clean",
            "sparse": true,
            "flatten_every": 16,
        },
        "socket_dir": socket_dir.to_string_lossy(),
        "agentvfs": {"dax_window_mib": 64},
    });
    let config = parse_config(value);
    let rendered = render_nydusd_config(&config).expect("render live config");
    assert_eq!(rendered["agentvfs"]["dax"], json!(true));
    // Derived fc.sock is passed for exact DAX dirty ingestion when the
    // typed fc_api_sock is omitted.
    assert_eq!(
        rendered["agentvfs"]["fc_api_sock"],
        json!(socket_dir.join("fc.sock").to_string_lossy())
    );
    let state_dir = dir.join("state");
    let paths = derive_sandbox_paths(&config, &state_dir).unwrap();
    let boot = nydusd_process_spec(&config, &paths).unwrap();
    assert!(boot
        .env
        .iter()
        .all(|(key, _)| key != MEMSERVE_SOCK_ENV));
    assert!(boot
        .env_removes
        .iter()
        .any(|key| key == MEMSERVE_SOCK_ENV));
    let (front, backend) = serve_socket_paths(&paths);
    assert_eq!(
        (front.file_name().unwrap(), backend.file_name().unwrap()),
        (
            std::ffi::OsStr::new("srv.sock"),
            std::ffi::OsStr::new("srvb.sock")
        )
    );
    let restore = nydusd_restore_process_spec(&config, &paths, &backend, Hash([7; 32])).unwrap();
    let env: Vec<(&std::ffi::OsStr, &std::ffi::OsStr)> = restore
        .env
        .iter()
        .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
        .collect();
    assert!(env.contains(&(
        std::ffi::OsStr::new(MEMSERVE_SOCK_ENV),
        backend.as_os_str()
    )));
    assert!(env.contains(&(
        std::ffi::OsStr::new("AGENTVFS_RUNTIME_COMMIT"),
        std::ffi::OsStr::new(agentvfs::hash::hash_to_hex(&Hash([7; 32])).as_str())
    )));
    // The restore env is per-sandbox ProcessSpec only; the typed config
    // itself carries no environment knob.
    assert!(!serde_json::to_string(&config).unwrap().contains(MEMSERVE_SOCK_ENV));
}

#[test]
fn execution_seed_config_is_explicit_and_validated() {
    let dir = TestDir::new("cfgexecution");
    let mut value = full_config_value(&dir);
    value["mem"] = json!({
        "capture": "live_deferred",
        "land": "deferred",
        "dirty": "union",
        "prefault": "required",
        "root_guard": "swap_clean",
        "sparse": true,
        "flatten_every": 16,
    });
    value["execution_seed"] = json!({
        "commit": "01".repeat(32),
        "manifest": "02".repeat(32),
        "generation": 1,
    });
    let mut config = parse_config(value);
    assert!(config.execution_seed.is_some());
    config.execution_seed.as_mut().unwrap().manifest = None;
    assert!(config.validate().is_err());
    config.execution_seed.as_mut().unwrap().manifest = Some(Hash([2; 32]));
    let parent = config.parent_store.clone();
    config.parent_store = None;
    assert!(config.validate().is_err());
    config.parent_store = parent;
    config.mem.capture = agentvfs::sandbox_runtime::CaptureMode::FsOnly;
    assert!(config.validate().is_err());
}

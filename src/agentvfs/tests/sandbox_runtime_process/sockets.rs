use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};

use agentvfs::sandbox_runtime::MAX_UNIX_SOCKET_PATH_BYTES;
use agentvfs::sandbox_runtime_process::{
    clear_stale_socket, ensure_socket_dir, probe_unix_socket, short_socket_path,
    validate_socket_path, ProcessError, SocketProbe,
};

use crate::common::{
    assert_leak_free, assert_socket_absent, serial_guard, snapshot_process, test_root, TestDir,
};

#[test]
fn short_socket_path_shortens_long_names_and_validates_bounds() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("socket");
    let socket_dir = dir.join("s");
    ensure_socket_dir(&socket_dir).expect("ensure socket dir");
    assert_eq!(
        std::fs::metadata(&socket_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    ensure_socket_dir(&socket_dir).expect("ensure socket dir idempotent");
    validate_socket_path(&socket_dir).expect("valid socket dir");

    let direct = short_socket_path(&socket_dir, "vhost.sock").expect("direct path");
    assert_eq!(direct, socket_dir.join("vhost.sock"));
    assert!(direct.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES);

    let long_name = "x".repeat(180);
    let shortened = short_socket_path(&socket_dir, &long_name).expect("shortened path");
    assert_eq!(shortened.parent(), Some(socket_dir.as_path()));
    assert!(shortened.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES);
    assert_ne!(shortened.file_name().unwrap(), long_name.as_str());
    let file_name = shortened.file_name().unwrap().to_string_lossy().to_string();
    assert!(file_name.starts_with('s'), "hashed leaf: {file_name}");
    assert_eq!(
        short_socket_path(&socket_dir, &long_name).expect("deterministic"),
        shortened
    );
    let other = short_socket_path(&socket_dir, &"y".repeat(180)).expect("other path");
    assert_ne!(
        other, shortened,
        "distinct names map to distinct short paths"
    );

    // Invalid socket paths.
    assert!(matches!(
        validate_socket_path(std::path::Path::new("relative.sock")),
        Err(ProcessError::SocketPathInvalid { .. })
    ));
    assert!(matches!(
        validate_socket_path(std::path::Path::new("")),
        Err(ProcessError::SocketPathInvalid { .. })
    ));
    let nul_path =
        std::path::PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad\0name".to_vec()));
    assert!(matches!(
        validate_socket_path(&nul_path),
        Err(ProcessError::SocketPathInvalid { .. })
    ));
    let too_long = format!("/mnt/disk/{}", "a".repeat(MAX_UNIX_SOCKET_PATH_BYTES));
    match validate_socket_path(std::path::Path::new(&too_long)) {
        Err(ProcessError::SocketPathTooLong {
            bytes, max_bytes, ..
        }) => {
            assert_eq!(bytes, too_long.len());
            assert_eq!(max_bytes, MAX_UNIX_SOCKET_PATH_BYTES);
        }
        other => panic!("expected SocketPathTooLong, got {other:?}"),
    }
    assert!(matches!(
        short_socket_path(&socket_dir, ""),
        Err(ProcessError::SocketPathInvalid { .. })
    ));
    assert!(matches!(
        short_socket_path(&socket_dir, "a/b"),
        Err(ProcessError::SocketPathInvalid { .. })
    ));
    assert!(matches!(
        short_socket_path(&socket_dir, ".."),
        Err(ProcessError::SocketPathInvalid { .. })
    ));

    // Near-limit directories: the hashed leaf shrinks to fit, then errors
    // once even the minimum 8-hex leaf cannot fit.
    let near_max_97 = format!("/mnt/disk/{}", "a".repeat(97 - "/mnt/disk/".len()));
    assert_eq!(near_max_97.len(), 97);
    let fits = short_socket_path(std::path::Path::new(&near_max_97), &long_name)
        .expect("minimum hashed leaf fits at length 107");
    assert_eq!(fits.as_os_str().len(), MAX_UNIX_SOCKET_PATH_BYTES);
    let near_max_100 = format!("/mnt/disk/{}", "a".repeat(100 - "/mnt/disk/".len()));
    assert_eq!(near_max_100.len(), 100);
    assert!(matches!(
        short_socket_path(std::path::Path::new(&near_max_100), &long_name),
        Err(ProcessError::SocketPathTooLong { .. })
    ));
    let over_max = format!("/mnt/disk/{}", "a".repeat(MAX_UNIX_SOCKET_PATH_BYTES));
    assert!(matches!(
        short_socket_path(std::path::Path::new(&over_max), &long_name),
        Err(ProcessError::SocketPathTooLong { .. })
    ));

    assert_leak_free(&baseline, test_root().as_path(), &[], &[]);
}

#[test]
fn stale_socket_probe_and_cleanup_safety() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("probe");
    let socket_dir = dir.join("s");
    ensure_socket_dir(&socket_dir).expect("ensure socket dir");

    let absent = short_socket_path(&socket_dir, "absent.sock").expect("path");
    assert_eq!(
        probe_unix_socket(&absent).expect("probe absent"),
        SocketProbe::Absent
    );
    assert!(!clear_stale_socket(&absent).expect("clear absent"));
    assert_socket_absent(&absent);

    let live_path = short_socket_path(&socket_dir, "live.sock").expect("path");
    let listener = UnixListener::bind(&live_path).expect("bind live fixture");
    assert_eq!(
        probe_unix_socket(&live_path).expect("probe live"),
        SocketProbe::Live
    );
    let client = UnixStream::connect(&live_path).expect("live socket accepts connect");
    drop(client);
    match clear_stale_socket(&live_path) {
        Err(ProcessError::SocketLive { path }) => {
            assert_eq!(path, live_path.display().to_string());
        }
        other => panic!("expected SocketLive, got {other:?}"),
    }
    assert!(live_path.exists(), "live socket must remain untouched");
    assert_eq!(
        probe_unix_socket(&live_path).expect("probe still live"),
        SocketProbe::Live
    );
    drop(listener);
    assert_eq!(
        probe_unix_socket(&live_path).expect("probe stale"),
        SocketProbe::Stale
    );
    assert!(clear_stale_socket(&live_path).expect("clear stale"));
    assert_socket_absent(&live_path);
    assert!(!clear_stale_socket(&live_path).expect("clear absent again"));

    // A shortened long-name socket follows the same stale cleanup path.
    let long_path = short_socket_path(&socket_dir, &"z".repeat(180)).expect("short path");
    assert!(long_path.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES);
    let long_listener = UnixListener::bind(&long_path).expect("bind long-name fixture");
    drop(long_listener);
    assert_eq!(
        probe_unix_socket(&long_path).expect("probe stale long"),
        SocketProbe::Stale
    );
    assert!(clear_stale_socket(&long_path).expect("clear stale long"));
    assert_socket_absent(&long_path);

    // Non-socket paths are never removed.
    let regular = dir.join("regular");
    std::fs::write(&regular, b"keep").expect("write regular file");
    assert!(matches!(
        probe_unix_socket(&regular).expect("probe regular"),
        SocketProbe::NotSocket { .. }
    ));
    assert!(matches!(
        clear_stale_socket(&regular),
        Err(ProcessError::SocketNotSocket { .. })
    ));
    assert_eq!(std::fs::read(&regular).unwrap(), b"keep");

    let link = dir.join("link.sock");
    symlink(&regular, &link).expect("create symlink");
    assert!(matches!(
        probe_unix_socket(&link).expect("probe symlink"),
        SocketProbe::NotSocket { .. }
    ));
    assert!(matches!(
        clear_stale_socket(&link),
        Err(ProcessError::SocketNotSocket { .. })
    ));
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink must remain untouched"
    );

    let directory_path = dir.join("dir.sock");
    std::fs::create_dir(&directory_path).expect("create directory");
    assert!(matches!(
        probe_unix_socket(&directory_path).expect("probe directory"),
        SocketProbe::NotSocket { .. }
    ));
    assert!(matches!(
        clear_stale_socket(&directory_path),
        Err(ProcessError::SocketNotSocket { .. })
    ));
    assert!(directory_path.is_dir());

    assert_leak_free(&baseline, test_root().as_path(), &[], &[]);
}

use std::path::PathBuf;

use agentvfs::sandbox_runtime::{
    parse_legacy_compat_str, parse_legacy_compat_value, parse_v1_config_str, parse_v1_config_value,
    CaptureMode, ConfigError, RuntimeConfigV1, DEFAULT_FC_BOOT_ARGS, FIRECRACKER_API_SOCKET_NAME,
    MAX_UNIX_SOCKET_PATH_BYTES, NYDUSD_API_SOCKET_NAME, NYDUSD_VHOST_SOCKET_NAME,
};
use serde_json::{json, Value};

const FS_ONLY_FIXTURE: &str = include_str!("../sandbox_runtime/fixtures/config_v1_fs_only.json");
const LIVE_FIXTURE: &str = include_str!("../sandbox_runtime/fixtures/config_v1_live_deferred.json");
const LEGACY_FIXTURE: &str = include_str!("../sandbox_runtime/fixtures/legacy_compat.json");

fn fs_only_value() -> Value {
    serde_json::from_str(FS_ONLY_FIXTURE).expect("fs_only golden fixture JSON")
}

fn live_value() -> Value {
    serde_json::from_str(LIVE_FIXTURE).expect("live golden fixture JSON")
}

fn fs_only_config() -> RuntimeConfigV1 {
    parse_v1_config_str(FS_ONLY_FIXTURE).expect("fs_only golden fixture parses")
}

#[test]
fn phase0_golden_configs_stay_byte_compatible() {
    let original = fs_only_value();
    let config = parse_v1_config_value(original.clone()).expect("fs_only golden parses");
    assert!(config.firecracker.is_none());
    assert!(config.nydusd.blobs_dir.is_none());
    assert!(config.nydusd.cache_dir.is_none());
    assert_eq!(serde_json::to_value(&config).unwrap(), original);

    let original = live_value();
    let config = parse_v1_config_value(original.clone()).expect("live golden parses");
    assert!(config.firecracker.is_none());
    assert_eq!(serde_json::to_value(&config).unwrap(), original);
}

#[test]
fn extended_fs_only_fields_roundtrip_and_defaults() {
    let mut value = fs_only_value();
    value["nydusd"]["blobs_dir"] = json!("/mnt/disk/fixture/blobs");
    value["nydusd"]["cache_dir"] = json!("/mnt/disk/fixture/cache");
    value["firecracker"] = json!({
        "binary": "/usr/bin/firecracker",
        "kernel_image": "/mnt/disk/fixture/vmlinuz",
    });
    let config = parse_v1_config_value(value.clone()).expect("minimal firecracker settings parse");
    let firecracker = config.firecracker.as_ref().unwrap();
    assert_eq!(firecracker.vcpu_count, 1);
    assert_eq!(firecracker.mem_size_mib, 512);
    assert!(firecracker.initrd.is_none());
    assert_eq!(firecracker.boot_args_or_default(), DEFAULT_FC_BOOT_ARGS);
    assert_eq!(
        config.nydusd.blobs_dir.as_deref(),
        Some(std::path::Path::new("/mnt/disk/fixture/blobs"))
    );
    assert_eq!(
        config.nydusd.cache_dir.as_deref(),
        Some(std::path::Path::new("/mnt/disk/fixture/cache"))
    );

    let mut full = value;
    full["firecracker"] = json!({
        "binary": "/usr/bin/firecracker",
        "kernel_image": "/mnt/disk/fixture/vmlinuz",
        "initrd": "/mnt/disk/fixture/initrd",
        "vcpu_count": 2,
        "mem_size_mib": 1024,
        "boot_args": "console=ttyS0 reboot=k panic=1 pci=off",
    });
    let config = parse_v1_config_value(full.clone()).expect("full firecracker settings parse");
    let serde_roundtrip = serde_json::to_value(&config).unwrap();
    assert_eq!(serde_roundtrip, full);
    let again = parse_v1_config_value(serde_roundtrip).unwrap();
    assert_eq!(again, config);
}

#[test]
fn extended_field_validation_errors_are_structured() {
    let mut value = fs_only_value();
    value["firecracker"] = json!({"binary": "relative/fc", "kernel_image": "/mnt/k/vmlinux"});
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "firecracker.binary"),
        "unexpected error: {error:?}"
    );

    let mut value = fs_only_value();
    value["firecracker"] = json!({"binary": "/usr/bin/fc", "kernel_image": "relative/vmlinux"});
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "firecracker.kernel_image"),
        "unexpected error: {error:?}"
    );

    let mut value = fs_only_value();
    value["firecracker"] = json!({
        "binary": "/usr/bin/fc",
        "kernel_image": "/mnt/k/vmlinux",
        "initrd": "relative/initrd",
    });
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "firecracker.initrd"),
        "unexpected error: {error:?}"
    );

    let mut value = fs_only_value();
    value["firecracker"] = json!({
        "binary": "/usr/bin/fc",
        "kernel_image": "/mnt/k/vmlinux",
        "vcpu_count": 0,
    });
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "firecracker.vcpu_count"),
        "unexpected error: {error:?}"
    );

    let mut value = fs_only_value();
    value["firecracker"] = json!({
        "binary": "/usr/bin/fc",
        "kernel_image": "/mnt/k/vmlinux",
        "mem_size_mib": 0,
    });
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "firecracker.mem_size_mib"),
        "unexpected error: {error:?}"
    );

    for boot_args in [json!(""), json!("console=ttyS0\u{0}bad")] {
        let mut value = fs_only_value();
        value["firecracker"] = json!({
            "binary": "/usr/bin/fc",
            "kernel_image": "/mnt/k/vmlinux",
            "boot_args": boot_args,
        });
        let error = parse_v1_config_value(value).unwrap_err();
        assert!(
            matches!(error, ConfigError::InvalidField { ref field, .. } if field == "firecracker.boot_args"),
            "unexpected error: {error:?}"
        );
    }

    let mut value = fs_only_value();
    value["nydusd"]["blobs_dir"] = json!("relative/blobs");
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "nydusd.blobs_dir"),
        "unexpected error: {error:?}"
    );

    let mut value = fs_only_value();
    value["nydusd"]["cache_dir"] = json!("relative/cache");
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "nydusd.cache_dir"),
        "unexpected error: {error:?}"
    );

    // Phase 2 live-deferred sandboxes boot Firecracker, so the typed
    // firecracker section is accepted for live_deferred configs too (the
    // Phase 0 golden fixture omits it and still round-trips byte-identically).
    let mut value = live_value();
    value["firecracker"] = json!({"binary": "/usr/bin/fc", "kernel_image": "/mnt/k/vmlinux"});
    let config = parse_v1_config_value(value).expect("live_deferred accepts firecracker settings");
    assert_eq!(config.mem.capture, CaptureMode::LiveDeferred);
    assert!(config.firecracker.is_some());
}

#[test]
fn fs_only_derived_socket_paths_are_validated_against_sun_len() {
    let suffix = format!("/{NYDUSD_VHOST_SOCKET_NAME}");
    let boundary = MAX_UNIX_SOCKET_PATH_BYTES - suffix.len();
    let max_dir = format!("/{}", "a".repeat(boundary - 1));
    assert_eq!(max_dir.len(), boundary);

    let mut value = fs_only_value();
    value["socket_dir"] = json!(max_dir);
    let config = parse_v1_config_value(value).expect("boundary socket_dir must be accepted");
    let derived = config.derived_sockets().unwrap();
    assert_eq!(derived.vhost, PathBuf::from(format!("{max_dir}{suffix}")));
    assert_eq!(derived.vhost.as_os_str().len(), MAX_UNIX_SOCKET_PATH_BYTES);
    assert_eq!(
        derived.nydusd_api.file_name().unwrap(),
        NYDUSD_API_SOCKET_NAME
    );

    let over_dir = format!("/{}", "a".repeat(boundary));
    let mut value = fs_only_value();
    value["socket_dir"] = json!(over_dir);
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(
            error,
            ConfigError::InvalidField { ref field, .. } if field == "socket_dir/vhost.sock"
        ),
        "expected derived vhost socket error, got {error:?}"
    );

    let max_path = format!("/{}", "a".repeat(MAX_UNIX_SOCKET_PATH_BYTES - 1));
    let mut value = fs_only_value();
    value["socket_dir"] = json!(max_path);
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(
            error,
            ConfigError::InvalidField { ref field, .. } if field == "socket_dir/vhost.sock"
        ),
        "expected derived socket error at full socket_dir bound, got {error:?}"
    );

    let over_max = format!("/{}", "a".repeat(MAX_UNIX_SOCKET_PATH_BYTES));
    let mut value = fs_only_value();
    value["socket_dir"] = json!(over_max);
    let error = parse_v1_config_value(value).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "socket_dir"),
        "expected socket_dir bound error, got {error:?}"
    );

    // Phase 0 live_deferred golden behavior keeps accepting the full SUN_LEN
    // bound for socket_dir; derived fs_only sockets are enforced only for
    // fs_only configs.
    let mut value = live_value();
    value["socket_dir"] = json!(max_path);
    let config = parse_v1_config_value(value).expect("live_deferred socket_dir bound unchanged");
    assert_eq!(
        config.socket_dir.as_os_str().len(),
        MAX_UNIX_SOCKET_PATH_BYTES
    );

    // Explicit fc_api_sock is honored; absent it derives fc.sock.
    let mut value = fs_only_value();
    let socket_dir = value["socket_dir"].as_str().unwrap().to_string();
    object_remove(&mut value["agentvfs"], "fc_api_sock");
    let config = parse_v1_config_value(value).unwrap();
    let derived = config.derived_sockets().unwrap();
    assert_eq!(
        derived.firecracker_api,
        PathBuf::from(format!("{socket_dir}/{FIRECRACKER_API_SOCKET_NAME}"))
    );

    let base = fs_only_config();
    let derived = base.derived_sockets().unwrap();
    assert_eq!(
        derived.firecracker_api,
        base.agentvfs.fc_api_sock.clone().unwrap()
    );
    assert_eq!(
        derived.firecracker_api.file_name().unwrap(),
        FIRECRACKER_API_SOCKET_NAME
    );
}

fn object_remove(value: &mut Value, key: &str) {
    value
        .as_object_mut()
        .unwrap_or_else(|| panic!("expected object while removing {key}"))
        .remove(key);
}

#[test]
fn legacy_config_isolation_is_preserved() {
    let error = parse_legacy_compat_str(FS_ONLY_FIXTURE).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { ref field, .. } if field == "config_kind"),
        "v1 config must not parse as legacy: {error:?}"
    );
    let error = parse_v1_config_str(LEGACY_FIXTURE).unwrap_err();
    assert_eq!(error, ConfigError::LegacyCompatDocument);

    let mut legacy: Value = serde_json::from_str(LEGACY_FIXTURE).unwrap();
    legacy["firecracker"] = json!({"binary": "/usr/bin/fc", "kernel_image": "/mnt/k/vmlinux"});
    assert!(
        parse_legacy_compat_value(legacy).is_err(),
        "legacy parser must reject v1 firecracker settings"
    );

    let mut value = fs_only_value();
    value["block"] = json!(true);
    assert!(matches!(
        parse_v1_config_value(value).unwrap_err(),
        ConfigError::UnsupportedInV1 { ref field, .. } if field == "block"
    ));
}

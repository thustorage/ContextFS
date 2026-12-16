use std::path::PathBuf;

use agentvfs::sandbox_runtime::{
    parse_legacy_compat_str, parse_legacy_compat_value, parse_v1_config_str, parse_v1_config_value,
    CaptureMode, ConfigError, LegacyCapture, LegacyEvidenceLabel, LegacyLand, LegacyVmm,
    RuntimeConfigV1, MAX_UNIX_SOCKET_PATH_BYTES,
};
use serde_json::{json, Value};

use crate::common::{json_fixture, read_fixture};

fn set_path(root: &mut Value, path: &[&str], value: Value) {
    let mut target = root;
    for segment in &path[..path.len() - 1] {
        target = target
            .get_mut(*segment)
            .unwrap_or_else(|| panic!("missing fixture path segment {segment}"));
    }
    let last = path[path.len() - 1];
    let object = target
        .as_object_mut()
        .unwrap_or_else(|| panic!("fixture path parent of {last} is not an object"));
    object.insert(last.to_string(), value);
}

fn live_config() -> RuntimeConfigV1 {
    parse_v1_config_str(&read_fixture("config_v1_live_deferred.json")).unwrap()
}

#[test]
fn v1_live_deferred_config_golden_roundtrips() {
    let original = json_fixture("config_v1_live_deferred.json");
    let config = parse_v1_config_value(original.clone()).unwrap();
    assert_eq!(config.vmm, agentvfs::sandbox_runtime::VmmV1::Firecracker);
    assert_eq!(config.mem.capture, CaptureMode::LiveDeferred);
    assert_eq!(
        config.mem.land,
        Some(agentvfs::sandbox_runtime::LandModeV1::Deferred)
    );
    assert_eq!(
        config.agentvfs.fc_api_sock.as_deref(),
        Some(std::path::Path::new(
            "/mnt/disk/pando-sandbox-runtime-phase0/contract0/sock/live/fc.sock"
        ))
    );
    let reserialized = serde_json::to_value(&config).unwrap();
    assert_eq!(reserialized, original, "v1 config golden drifted");
}

#[test]
fn v1_fs_only_config_golden_roundtrips() {
    let original = json_fixture("config_v1_fs_only.json");
    let config = parse_v1_config_value(original.clone()).unwrap();
    assert_eq!(config.mem.capture, CaptureMode::FsOnly);
    assert!(config.mem.land.is_none());
    assert!(config.mem.dirty.is_none());
    assert!(config.mem.prefault.is_none());
    assert!(config.mem.root_guard.is_none());
    let reserialized = serde_json::to_value(&config).unwrap();
    assert_eq!(reserialized, original, "fs_only config golden drifted");
}

#[test]
fn legacy_compat_config_is_separate_and_named() {
    let text = read_fixture("legacy_compat.json");
    let legacy = parse_legacy_compat_str(&text).unwrap();
    assert_eq!(legacy.config_kind, "legacy_compat");
    assert_eq!(legacy.vmm, LegacyVmm::Qemu);
    assert_eq!(legacy.capture, LegacyCapture::File);
    assert_eq!(legacy.land, LegacyLand::Sync);
    assert!(legacy.block);
    assert_eq!(
        legacy.evidence_label,
        LegacyEvidenceLabel::LegacyRegressionOnly
    );
    assert!(legacy.mem_file.is_some());

    let v1_err = parse_v1_config_str(&text).unwrap_err();
    assert_eq!(v1_err, ConfigError::LegacyCompatDocument);

    let v1_text = read_fixture("config_v1_live_deferred.json");
    let legacy_err = parse_legacy_compat_str(&v1_text).unwrap_err();
    assert!(matches!(
        legacy_err,
        ConfigError::InvalidField { ref field, .. } if field == "config_kind"
    ));
}

#[test]
fn legacy_config_requires_mem_file_only_for_file_capture() {
    let mut value = json_fixture("legacy_compat.json");
    set_path(&mut value, &["mem_file"], Value::Null);
    let err = parse_legacy_compat_value(value).unwrap_err();
    assert_eq!(
        serde_json::to_value(&err).unwrap(),
        json!({"kind": "missing_field", "field": "mem_file"})
    );

    let mut value = json_fixture("legacy_compat.json");
    set_path(&mut value, &["capture"], json!("live"));
    let err = parse_legacy_compat_value(value).unwrap_err();
    assert_eq!(
        serde_json::to_value(&err).unwrap(),
        json!({
            "kind": "invalid_field",
            "field": "mem_file",
            "reason": "mem_file is only valid with legacy capture=file"
        })
    );
}

#[test]
fn v1_rejects_every_legacy_encoding_with_structured_error() {
    let fixture = json_fixture("config_v1_legacy_rejections.json");
    let base = json_fixture("config_v1_live_deferred.json");
    let cases = fixture["cases"].as_array().expect("cases array");
    assert!(!cases.is_empty());
    for case in cases {
        let mut config = base.clone();
        let path: Vec<&str> = case["set"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        let value = if case["value"].is_null() {
            Value::Null
        } else {
            case["value"].clone()
        };
        set_path(&mut config, &path, value);
        let error =
            parse_v1_config_value(config).expect_err(&format!("case {} must fail", case["name"]));
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            case["expect"],
            "case {} error mismatch",
            case["name"]
        );
    }
}

#[test]
fn v1_validation_enforces_paths_sizes_and_mem_policy() {
    let max_path = format!("/{}", "a".repeat(MAX_UNIX_SOCKET_PATH_BYTES - 1));
    assert_eq!(max_path.len(), MAX_UNIX_SOCKET_PATH_BYTES);
    let mut config = live_config();
    config.socket_dir = PathBuf::from(&max_path);
    config
        .validate()
        .expect("SUN_LEN boundary must be inclusive");

    config.socket_dir = PathBuf::from(format!("{max_path}a"));
    let err = config.validate().unwrap_err();
    assert_eq!(
        serde_json::to_value(&err).unwrap(),
        json!({
            "kind": "invalid_field",
            "field": "socket_dir",
            "reason": format!(
                "socket path is {} bytes, over the SUN_LEN-safe bound {MAX_UNIX_SOCKET_PATH_BYTES}",
                MAX_UNIX_SOCKET_PATH_BYTES + 1
            )
        })
    );

    let mut config = live_config();
    config.sandbox_dir = PathBuf::from("relative/sandbox");
    let err = config.validate().unwrap_err();
    assert!(matches!(
        err,
        ConfigError::InvalidField { ref field, .. } if field == "sandbox_dir"
    ));

    let mut config = live_config();
    config.mem.root_guard = None;
    assert_eq!(
        config.validate().unwrap_err(),
        ConfigError::MissingField {
            field: "mem.root_guard".into()
        }
    );

    let mut config = live_config();
    config.mem.flatten_every = Some(65);
    let err = config.validate().unwrap_err();
    assert!(matches!(
        err,
        ConfigError::InvalidField { ref field, .. } if field == "mem.flatten_every"
    ));

    let mut config = parse_v1_config_str(&read_fixture("config_v1_fs_only.json")).unwrap();
    config.mem.land = Some(agentvfs::sandbox_runtime::LandModeV1::Deferred);
    let err = config.validate().unwrap_err();
    assert_eq!(
        err,
        ConfigError::FieldForbidden {
            field: "mem.land".into(),
            capture: CaptureMode::FsOnly
        }
    );

    let mut config = live_config();
    config.agentvfs.dax_window_mib = Some(0);
    assert!(config.validate().is_err());

    let mut config = live_config();
    config.rafs = None;
    config.bootstrap = None;
    assert!(config.validate().is_err());
}

#[test]
fn v1_capture_modes_cover_only_fs_only_and_live_deferred() {
    let fs_only = parse_v1_config_str(&read_fixture("config_v1_fs_only.json")).unwrap();
    assert_eq!(fs_only.mem.capture, CaptureMode::FsOnly);
    let live = live_config();
    assert_eq!(live.mem.capture, CaptureMode::LiveDeferred);
    assert!(live.mem.is_live_deferred());
    assert!(!fs_only.mem.is_live_deferred());
}

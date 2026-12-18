use agentvfs::hash::Hash;
use agentvfs::sandbox_runtime::{
    parse_v1_config_value, CheckpointRef, ForkServeMode, OperationBody, SandboxHandle, SandboxId,
};
use serde_json::json;

use crate::common::json_fixture;

#[test]
fn fork_serve_selector_and_pool_bounds_validate() {
    let original = json_fixture("config_v1_live_deferred.json");
    assert!(original.get("fork_serve").is_none());
    let config = parse_v1_config_value(original.clone()).expect("default fork_serve parses");
    assert_eq!(config.fork_serve, ForkServeMode::Family);
    let reserialized = serde_json::to_value(&config).unwrap();
    assert_eq!(
        reserialized, original,
        "default fork_serve must not change config JSON"
    );

    let mut per_child = original.clone();
    per_child["fork_serve"] = json!("per_child");
    let parsed = parse_v1_config_value(per_child).expect("per_child fork_serve parses");
    assert_eq!(parsed.fork_serve, ForkServeMode::PerChild);
    let mut explicit_family = original.clone();
    explicit_family["fork_serve"] = json!("family");
    assert_eq!(
        parse_v1_config_value(explicit_family)
            .expect("family fork_serve parses")
            .fork_serve,
        ForkServeMode::Family
    );
    let mut bogus = original.clone();
    bogus["fork_serve"] = json!("shared");
    assert!(parse_v1_config_value(bogus).is_err());

    // pool.fc_warm is bounded by the pure-FC pool capacity (0..=32).
    let mut at_cap = original.clone();
    at_cap["pool"] = json!({"fc_warm": 32});
    let config = parse_v1_config_value(at_cap).expect("fc_warm=32 accepted");
    assert_eq!(config.pool.fc_warm, 32);
    let mut over_cap = original.clone();
    over_cap["pool"] = json!({"fc_warm": 33});
    let error = parse_v1_config_value(over_cap).expect_err("fc_warm=33 rejected");
    assert!(
        error.to_string().contains("pool.fc_warm"),
        "unexpected error: {error}"
    );
    let mut zero = original;
    zero["pool"] = json!({"fc_warm": 0});
    assert_eq!(parse_v1_config_value(zero).unwrap().pool.fc_warm, 0);
}

#[test]
fn fork_receipt_and_child_outcomes_unchanged_wire() {
    let body = OperationBody::Fork {
        parent: CheckpointRef {
            commit: Hash([0x11; 32]),
            manifest: Some(Hash([0x22; 32])),
            generation: 1,
        },
        children: vec![
            SandboxHandle {
                sandbox_id: SandboxId::new("child-a").unwrap(),
                generation: 2,
            },
            SandboxHandle {
                sandbox_id: SandboxId::new("child-b").unwrap(),
                generation: 3,
            },
        ],
    };
    let value = serde_json::to_value(&body).unwrap();
    assert_eq!(
        value,
        json!({
            "kind": "fork",
            "parent": {
                "commit": "11".repeat(32),
                "manifest": "22".repeat(32),
                "generation": 1
            },
            "children": [
                {"sandbox_id": "child-a", "generation": 2},
                {"sandbox_id": "child-b", "generation": 3}
            ]
        })
    );
    let parsed: OperationBody = serde_json::from_value(value).unwrap();
    assert_eq!(parsed, body);
}

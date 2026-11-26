//! Versioned JSON merge policies (P-rename/policy task part C) exercised
//! end-to-end through `three_way_merge_ctx`: keyed arrays, sets, counters,
//! ordered arrays, RFC 6901 longest-prefix resolution, pointer-precise
//! conflict details in the decision report, and fail-closed behavior for
//! illegal or unknown policies. The strict default (no policy) must stay
//! identical to the legacy merger.

use agentvfs::hash::Hash;
use agentvfs::merge::{
    MergeContext, MergeOptions, MergeStage, StageOutcome, three_way_merge, three_way_merge_ctx,
};
use agentvfs::merge_policy::{
    parse_json_merge_policy, pointer_matches_prefix, JsonMergePolicy, JsonNodePolicy,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::serialize_working_tree_v2;
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

fn tmp_store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = ObjectStore::new(dir.path());
    store.init_layout().expect("init_layout");
    (dir, store)
}

fn blob(store: &ObjectStore, content: &[u8]) -> Entry {
    Entry {
        kind: EntryKind::Blob,
        hash: store.write_blob(content).expect("write blob"),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    }
}

fn commit_entries(store: &ObjectStore, entries: &[(&str, Entry)], parents: Vec<Hash>) -> Hash {
    let wt = WorkingTree::new();
    for (path, entry) in entries {
        wt.upsert(path.as_bytes(), *entry);
    }
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize v2");
    store
        .write_commit(&agentvfs::Commit::new(root, parents, 0))
        .expect("write commit")
}

fn options_with_policy(policy: JsonMergePolicy) -> MergeOptions {
    MergeOptions {
        json_policy: Some(policy),
        ..MergeOptions::default()
    }
}

fn run(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
    options: &MergeOptions,
) -> agentvfs::merge::MergeRun {
    let registry = agentvfs::merge_plugins::PluginRegistry::new();
    let ctx = MergeContext::new(options.clone(), &registry).expect("context validates");
    three_way_merge_ctx(store, base, ours, theirs, &ctx).expect("merge runs")
}

fn tree_lookup(tree: &agentvfs::working_tree::WorkingTree) -> Entry {
    tree.lookup(b"/c.json").expect("c.json in merged tree")
}

fn expect_conflicts(
    run: agentvfs::merge::MergeRun,
) -> (Vec<agentvfs::merge::MergeConflict>, agentvfs::merge::MergeReport) {
    let report = run.report;
    match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => (conflicts, report),
        agentvfs::merge::MergeTreeOutcome::Merged(_) => {
            panic!("expected conflicts, got a clean merge")
        }
    }
}

#[test]
fn strict_default_without_policy_matches_legacy() {
    let (_dir, s) = tmp_store();
    let base = commit_entries(&s, &[("/c.json", blob(&s, br#"{"a":{"x":1},"b":0}"#))], vec![]);
    let ours = commit_entries(&s, &[("/c.json", blob(&s, br#"{"a":{"x":2},"b":0}"#))], vec![base]);
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, br#"{"a":{"x":1},"b":9}"#))], vec![base]);

    // Legacy entry point.
    let outcome = three_way_merge(&s, &base, &ours, &theirs).expect("legacy merge");
    let legacy_tree = match outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(ref conflicts) => {
            panic!("expected clean strict merge, got {} conflicts", conflicts.len())
        }
    };
    // ctx entry point without a policy: same tree identity after
    // serialization.
    let ctx_run = run(&s, &base, &ours, &theirs, &MergeOptions::default());
    let ctx_tree = match ctx_run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(ref conflicts) => {
            panic!("expected clean ctx merge, got {} conflicts", conflicts.len())
        }
    };
    let mut written_a = Vec::new();
    let mut written_b = Vec::new();
    let root_a = serialize_working_tree_v2(&legacy_tree, &s, &mut written_a, None).unwrap();
    let root_b = serialize_working_tree_v2(&ctx_tree, &s, &mut written_b, None).unwrap();
    assert_eq!(root_a, root_b, "no-policy ctx merge equals the legacy merge");

    // Strict arrays still fail closed with no policy.
    let base2 = commit_entries(&s, &[("/c.json", blob(&s, br#"[1,2]"#))], vec![]);
    let ours2 = commit_entries(&s, &[("/c.json", blob(&s, br#"[1,3]"#))], vec![base2]);
    let theirs2 = commit_entries(&s, &[("/c.json", blob(&s, br#"[1,4]"#))], vec![base2]);
    let (conflicts, _) = expect_conflicts(run(&s, &base2, &ours2, &theirs2, &MergeOptions::default()));
    assert_eq!(conflicts.len(), 1);
}

fn keyed_policy() -> JsonMergePolicy {
    parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"/rows":{"policy":"keyed_array","key":"id"}}}"#,
    )
    .expect("policy parses")
}

#[test]
fn keyed_array_policy_merges_by_key_end_to_end() {
    let (_dir, s) = tmp_store();
    let policy = keyed_policy();
    let base = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"b1"},{"id":2,"v":"b2"}]}"#))],
        vec![],
    );
    let ours = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"o1"},{"id":2,"v":"b2"},{"id":3,"v":"o3"}]}"#))],
        vec![base],
    );
    let theirs = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"b1"},{"id":2,"v":"t2"}]}"#))],
        vec![base],
    );

    let keyed_run = run(&s, &base, &ours, &theirs, &options_with_policy(policy));
    let tree = match keyed_run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(ref conflicts) => {
            panic!("expected clean keyed-array merge, got {} conflicts", conflicts.len())
        }
    };
    let merged = agentvfs::structured_merge::parse_json(
        &s.read_blob(&tree_lookup(&tree).hash).unwrap(),
    )
    .unwrap();
    assert_eq!(merged["rows"][0], serde_json::json!({"id": 1, "v": "o1"}));
    assert_eq!(merged["rows"][1], serde_json::json!({"id": 2, "v": "t2"}));
    assert_eq!(merged["rows"][2], serde_json::json!({"id": 3, "v": "o3"}));
    // The Json stage applied.
    let trace = keyed_run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/c.json".to_vec())
        .expect("json path traced");
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Json))
        .expect("json stage present");
    assert!(matches!(stage.outcome, StageOutcome::Applied));
}

#[test]
fn json_pointer_conflict_details_ride_the_report() {
    let (_dir, s) = tmp_store();
    let policy = keyed_policy();
    let base = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"b"}],"note":"x"}"#))],
        vec![],
    );
    let ours = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"o"}],"note":"x"}"#))],
        vec![base],
    );
    let theirs = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"t"}],"note":"x"}"#))],
        vec![base],
    );
    let run = run(&s, &base, &ours, &theirs, &options_with_policy(policy));
    let (conflicts, report) = expect_conflicts(run);
    assert_eq!(conflicts.len(), 1);
    let trace = report
        .paths
        .iter()
        .find(|trace| trace.path == b"/c.json".to_vec())
        .expect("conflicted json path traced");
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Json))
        .expect("json stage present");
    let StageOutcome::Conflict { reason } = &stage.outcome else {
        panic!("expected a conflicted json stage: {:?}", stage.outcome);
    };
    assert!(reason.contains("/rows/1"), "{reason}");
    assert!(!stage.json_conflicts.is_empty());
    assert_eq!(stage.json_conflicts[0].pointer, "/rows/1/v");
    // Deterministic serialization of the pointer details.
    let bytes = serde_json::to_vec(&stage.json_conflicts).unwrap();
    let bytes_again = serde_json::to_vec(&stage.json_conflicts).unwrap();
    assert_eq!(bytes, bytes_again);
}

#[test]
fn set_and_counter_policies_merge_end_to_end() {
    let (_dir, s) = tmp_store();
    let policy = parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"/tags":{"policy":"set"},"/hits":{"policy":"counter","min":0,"max":1000}}}"#,
    )
    .unwrap();
    let base = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"tags":["a","b"],"hits":10}"#))],
        vec![],
    );
    let ours = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"tags":["a","b","c"],"hits":15}"#))],
        vec![base],
    );
    let theirs = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"tags":["b","d"],"hits":12}"#))],
        vec![base],
    );
    let counter_run = run(&s, &base, &ours, &theirs, &options_with_policy(policy));
    let tree = match counter_run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(ref conflicts) => {
            panic!("expected clean set+counter merge, got {} conflicts", conflicts.len())
        }
    };
    let merged =
        agentvfs::structured_merge::parse_json(&s.read_blob(&tree_lookup(&tree).hash).unwrap())
            .unwrap();
    assert_eq!(merged["tags"], serde_json::json!(["b", "c", "d"]));
    assert_eq!(merged["hits"], 17);

    // Counter bound violation still conflicts end-to-end.
    let policy = parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"/hits":{"policy":"counter","min":0,"max":15}}}"#,
    )
    .unwrap();
    let ours = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"tags":["a","b"],"hits":12}"#))],
        vec![base],
    );
    let theirs = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"tags":["a","b"],"hits":14}"#))],
        vec![base],
    );
    let (conflicts, _) = expect_conflicts(run(&s, &base, &ours, &theirs, &options_with_policy(policy)));
    assert_eq!(conflicts.len(), 1);
}

#[test]
fn ordered_array_policy_merges_disjoint_positions() {
    let (_dir, s) = tmp_store();
    let policy = parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"/seq":{"policy":"ordered_array","max_elements":64,"max_distance":16}}}"#,
    )
    .unwrap();
    let base = commit_entries(&s, &[("/c.json", blob(&s, br#"{"seq":["a","b","c","d"]}"#))], vec![]);
    let ours = commit_entries(&s, &[("/c.json", blob(&s, br#"{"seq":["A","b","c","d"]}"#))], vec![base]);
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, br#"{"seq":["a","b","C","d"]}"#))], vec![base]);
    let ordered_run = run(&s, &base, &ours, &theirs, &options_with_policy(policy.clone()));
    let tree = match ordered_run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(ref conflicts) => {
            panic!("expected clean ordered-array merge, got {} conflicts", conflicts.len())
        }
    };
    let merged =
        agentvfs::structured_merge::parse_json(&s.read_blob(&tree_lookup(&tree).hash).unwrap())
            .unwrap();
    assert_eq!(merged["seq"], serde_json::json!(["A", "b", "C", "d"]));

    // Same position changed on both sides stays a conflict.
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, br#"{"seq":["Z","b","c","d"]}"#))], vec![base]);
    let (conflicts, report) =
        expect_conflicts(run(&s, &base, &ours, &theirs, &options_with_policy(policy)));
    assert_eq!(conflicts.len(), 1);
    let trace = report
        .paths
        .iter()
        .find(|trace| trace.path == b"/c.json".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Json))
        .unwrap();
    assert!(matches!(stage.outcome, StageOutcome::Conflict { .. }));
    assert_eq!(stage.json_conflicts[0].pointer, "/seq");
}

#[test]
fn scalars_and_delete_edit_still_conflict_under_policies() {
    let (_dir, s) = tmp_store();
    let policy = keyed_policy();
    // Scalar both-changed conflicts even under a policy config.
    let base = commit_entries(&s, &[("/c.json", blob(&s, br#"{"n":1}"#))], vec![]);
    let ours = commit_entries(&s, &[("/c.json", blob(&s, br#"{"n":2}"#))], vec![base]);
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, br#"{"n":3}"#))], vec![base]);
    let (conflicts, report) =
        expect_conflicts(run(&s, &base, &ours, &theirs, &options_with_policy(policy.clone())));
    assert_eq!(conflicts.len(), 1);
    let trace = report
        .paths
        .iter()
        .find(|trace| trace.path == b"/c.json".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Json))
        .unwrap();
    assert_eq!(stage.json_conflicts[0].pointer, "/n");
    assert!(stage.json_conflicts[0].reason.contains("scalar"));

    // Delete/edit conflicts record their pointer too.
    let ours = commit_entries(&s, &[("/c.json", blob(&s, br#"{}"#))], vec![base]);
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, br#"{"n":3}"#))], vec![base]);
    let (conflicts, report) = expect_conflicts(run(&s, &base, &ours, &theirs, &options_with_policy(policy)));
    assert_eq!(conflicts.len(), 1);
    let trace = report
        .paths
        .iter()
        .find(|trace| trace.path == b"/c.json".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Json))
        .unwrap();
    assert_eq!(stage.json_conflicts[0].pointer, "/n");
}

#[test]
fn unicode_pointer_selects_the_intended_counter() {
    let (_dir, s) = tmp_store();
    let policy = parse_json_merge_policy(
        r#"{"version":1,"default":"strict","rules":{"/计数":{"policy":"counter","min":0,"max":100}}}"#.as_bytes(),
    )
    .unwrap();
    let base = commit_entries(&s, &[("/c.json", blob(&s, r#"{"计数":1}"#.as_bytes()))], vec![]);
    let ours = commit_entries(&s, &[("/c.json", blob(&s, r#"{"计数":2}"#.as_bytes()))], vec![base]);
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, r#"{"计数":3}"#.as_bytes()))], vec![base]);
    let run = run(&s, &base, &ours, &theirs, &options_with_policy(policy));
    let tree = match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => {
            panic!("Unicode counter did not merge: {conflicts:?}")
        }
    };
    let bytes = s.read_blob(&tree_lookup(&tree).hash).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["计数"], 4);
}

#[test]
fn explicit_conflict_rule_blocks_recursive_object_merging() {
    let (_dir, s) = tmp_store();
    let policy = parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"/locked":"conflict"}}"#,
    )
    .unwrap();
    let base = commit_entries(&s, &[("/c.json", blob(&s, br#"{"locked":{"a":1,"b":1}}"#))], vec![]);
    let ours = commit_entries(&s, &[("/c.json", blob(&s, br#"{"locked":{"a":2,"b":1}}"#))], vec![base]);
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, br#"{"locked":{"a":1,"b":3}}"#))], vec![base]);
    let (conflicts, report) = expect_conflicts(run(
        &s,
        &base,
        &ours,
        &theirs,
        &options_with_policy(policy),
    ));
    assert_eq!(conflicts.len(), 1);
    let trace = report.paths.iter().find(|trace| trace.path == b"/c.json".to_vec()).unwrap();
    let stage = trace.stages.iter().find(|stage| matches!(stage.stage, MergeStage::Json)).unwrap();
    assert_eq!(stage.json_conflicts[0].pointer, "/locked");
    assert!(stage.json_conflicts[0].reason.contains("conflict policy"));
}

#[test]
fn keyed_array_rejects_non_scalar_identities() {
    let (_dir, s) = tmp_store();
    let base = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":{"x":1},"v":"base"}]}"#))],
        vec![],
    );
    let ours = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":{"x":1},"v":"ours"}]}"#))],
        vec![base],
    );
    let theirs = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":{"x":1},"v":"theirs"}]}"#))],
        vec![base],
    );
    let (_, report) = expect_conflicts(run(
        &s,
        &base,
        &ours,
        &theirs,
        &options_with_policy(keyed_policy()),
    ));
    let trace = report.paths.iter().find(|trace| trace.path == b"/c.json".to_vec()).unwrap();
    let stage = trace.stages.iter().find(|stage| matches!(stage.stage, MergeStage::Json)).unwrap();
    assert!(stage.json_conflicts[0].reason.contains("scalar object key"));
}

#[test]
fn illegal_or_unknown_policies_fail_closed() {
    // Unknown policy kind rejected at parse.
    assert!(parse_json_merge_policy(br#"{"version":1,"default":{"policy":"mystery"}}"#).is_err());
    // Unknown version rejected at parse.
    assert!(parse_json_merge_policy(br#"{"version":99,"default":"strict"}"#).is_err());
    // Out-of-bounds counter rejected at validate.
    assert!(parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"/n":{"policy":"counter","min":5,"max":1}}}"#
    )
    .is_err());
    // Malformed RFC 6901 pointer rejected.
    assert!(parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"rows":{"policy":"set"}}}"#
    )
    .is_err());
    // Duplicate top-level keys rejected by the strict parser.
    assert!(parse_json_merge_policy(br#"{"version":1,"default":"strict","default":"set"}"#).is_err());

    // A policy naming a keyed array with an empty key fails at validate.
    let policy = JsonMergePolicy {
        version: 1,
        default: JsonNodePolicy::Strict,
        rules: std::collections::BTreeMap::from([(
            "/rows".to_string(),
            JsonNodePolicy::KeyedArray {
                key: String::new(),
            },
        )]),
    };
    assert!(policy.validate().is_err());

    // A hand-built valid policy is accepted and its summary is canonical.
    let policy = JsonMergePolicy {
        version: 1,
        default: JsonNodePolicy::Strict,
        rules: std::collections::BTreeMap::from([(
            "/rows".to_string(),
            JsonNodePolicy::Set,
        )]),
    };
    policy.validate().unwrap();
    assert_eq!(policy.summary(), "default=strict /rows=set");
}

#[test]
fn pointer_prefix_resolution_follows_rfc6901_longest_prefix() {
    assert!(pointer_matches_prefix("/rows/0/id", "/rows"));
    assert!(!pointer_matches_prefix("/rowsX", "/rows"));
    assert!(pointer_matches_prefix("/a~1b/c", "/a~1b"));
    assert!(!pointer_matches_prefix("/a", "/a~1b"));
    assert!(!pointer_matches_prefix("/rows/0", "/rows/"));
    assert!(pointer_matches_prefix("/rows//0", "/rows/"));
    assert!(!pointer_matches_prefix("/other", "/"));
    assert!(pointer_matches_prefix("//child", "/"));
    let policy = parse_json_merge_policy(
        br#"{"version":1,"default":"strict","rules":{"/rows":{"policy":"set"},"/rows/0":{"policy":"ordered_array","max_elements":8,"max_distance":4}}}"#,
    )
    .unwrap();
    assert!(matches!(
        policy.resolve("/rows/0"),
        JsonNodePolicy::OrderedArray { .. }
    ));
    assert!(matches!(policy.resolve("/rows/3"), JsonNodePolicy::Set));
    assert!(matches!(policy.resolve("/other"), JsonNodePolicy::Strict));
}

#[test]
fn policy_details_persist_with_the_plan_extras() {
    let (_dir, s) = tmp_store();
    let policy = keyed_policy();
    let base = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"b"}]}"#))],
        vec![],
    );
    let ours = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"o"}]}"#))],
        vec![base],
    );
    let theirs = commit_entries(
        &s,
        &[("/c.json", blob(&s, br#"{"rows":[{"id":1,"v":"t"}]}"#))],
        vec![base],
    );
    let run = run(&s, &base, &ours, &theirs, &options_with_policy(policy));
    let (conflicts, report) = expect_conflicts(run);

    // Persist a plan plus its extras; the pointer details must round-trip.
    let mut plan = agentvfs::merge_state::MergePlan {
        id: agentvfs::hash::ZERO_HASH,
        target_branch: "workspaces/json/main".to_string(),
        base,
        ours,
        theirs,
        kind: agentvfs::merge::MergeKind::Merge,
        tree: None,
        prepared_commit: None,
        status: agentvfs::merge_state::MergePlanStatus::Open,
        conflicts,
    };
    plan.id = agentvfs::merge_state::merge_plan_id(&plan).unwrap();
    s.write_merge_plan(&plan).unwrap();
    s.write_merge_plan_extras(&plan.id, &agentvfs::merge_state::MergePlanExtras::new(plan.id, report.clone()))
        .unwrap();
    let extras = s.read_merge_plan_extras(&plan.id).unwrap().unwrap();
    assert_eq!(extras.report, report);
    let trace = extras
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/c.json".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Json))
        .unwrap();
    assert_eq!(stage.json_conflicts[0].pointer, "/rows/1/v");
}

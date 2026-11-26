use std::collections::BTreeMap;
use std::path::PathBuf;

use agentvfs::commit::Commit;
use agentvfs::hash::{Hash, ZERO_HASH};
use agentvfs::merge::MergeStage;
use agentvfs::merge_plugins::{PluginIdentityConfig, PluginLimits, SemanticPluginConfig};
use agentvfs::merge_policy::{JsonMergePolicy, JsonNodePolicy};
use agentvfs::rename_detect::RenameOptions;
use agentvfs::repository::Repository;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};
use agentvfs::ObjectStore;

fn store() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::new(dir.path());
    store.init_layout().unwrap();
    (dir, Repository::new(store))
}

fn blob(store: &ObjectStore, content: &[u8]) -> Entry {
    Entry {
        kind: EntryKind::Blob,
        hash: store.write_blob(content).unwrap(),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    }
}

fn commit(store: &ObjectStore, entries: &[(&str, Entry)], parents: Vec<Hash>) -> Hash {
    let wt = WorkingTree::new();
    for (path, entry) in entries {
        wt.upsert(path.as_bytes(), *entry);
    }
    let root = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).unwrap();
    store.write_commit(&Commit::new(root, parents, 0)).unwrap()
}

fn entries(store: &ObjectStore, commit: Hash) -> BTreeMap<Vec<u8>, Entry> {
    let root = store.read_commit(&commit).unwrap().tree;
    let wt = WorkingTree::new();
    rebuild_working_tree(&root, store, &wt).unwrap();
    let mut entries = BTreeMap::new();
    wt.for_each(&mut |path, entry| {
        entries.insert(path.to_vec(), *entry);
    });
    entries
}

fn enable_rename(repo: &mut Repository) {
    repo.configure_merge(
        agentvfs::merge::MergeOptions {
            rename: RenameOptions {
                enabled: true,
                ..RenameOptions::default()
            },
            ..agentvfs::merge::MergeOptions::default()
        },
        None,
    )
        .unwrap();
}

#[test]
fn repository_rename_follow_has_extras_and_exact_merged_content() {
    let (_dir, mut repo) = store();
    enable_rename(&mut repo);
    let store = repo.store();
    let base = commit(store, &[("/old", blob(store, b"one\ntwo\n"))], Vec::new());
    store.write_ref("base", &base).unwrap();
    let ours = commit(store, &[("/new", blob(store, b"one\ntwo\n"))], vec![base]);
    store.write_ref("ours", &ours).unwrap();
    let theirs = commit(store, &[("/old", blob(store, b"one\ntwo edited\n"))], vec![base]);
    store.write_ref("theirs", &theirs).unwrap();

    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert_eq!(plan.base, base);
    assert_eq!(plan.ours, ours);
    assert_eq!(plan.theirs, theirs);
    assert!(matches!(plan.status, agentvfs::merge_state::MergePlanStatus::Ready));
    let report = repo.merge_report(&plan.id).unwrap().unwrap();
    assert_eq!(report.renames.len(), 1);
    assert_ne!(report.options_digest, ZERO_HASH);
    assert!(repo.store().read_merge_plan_extras(&plan.id).unwrap().unwrap().options.is_some());

    let merged = repo.merge_commit(&plan.id).unwrap().commit;
    let merged_entries = entries(store, merged);
    assert!(!merged_entries.contains_key(b"/old".as_slice()));
    let content = store.read_blob(&merged_entries[b"/new".as_slice()].hash).unwrap();
    assert_eq!(content, b"one\ntwo edited\n");
    assert_eq!(store.read_commit(&merged).unwrap().parents, vec![ours, theirs]);
}

#[test]
fn repository_divergent_replan_reuses_only_matching_rename_resolutions() {
    let (_dir, mut repo) = store();
    enable_rename(&mut repo);
    let store = repo.store();
    let moved = blob(store, b"moved");
    let base = commit(store, &[("/old", moved)], Vec::new());
    store.write_ref("base", &base).unwrap();
    let ours = commit(store, &[("/na", moved)], vec![base]);
    store.write_ref("ours", &ours).unwrap();
    let theirs = commit(store, &[("/nb", moved)], vec![base]);
    store.write_ref("theirs", &theirs).unwrap();

    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert_eq!(plan.conflicts.len(), 2);
    let na = repo
        .merge_resolve(
            &plan.id,
            b"/na",
            agentvfs::merge_state::MergeResolution::Ours,
        )
        .unwrap();
    assert_eq!(na.conflicts.len(), 2);
    let nb = repo
        .merge_resolve(
            &plan.id,
            b"/nb",
            agentvfs::merge_state::MergeResolution::Delete,
        )
        .unwrap();
    assert!(matches!(nb.status, agentvfs::merge_state::MergePlanStatus::Ready));

    let advanced = commit(
        store,
        &[("/na", moved), ("/later", blob(store, b"later"))],
        vec![ours],
    );
    store.compare_and_swap_ref("ours", Some(ours), &advanced).unwrap();
    let replanned = repo.merge_replan(&plan.id).unwrap();
    assert!(matches!(replanned.status, agentvfs::merge_state::MergePlanStatus::Ready));
    assert!(replanned.conflicts.iter().all(|conflict| conflict.resolution.is_some()));
    assert_eq!(replanned.ours, advanced);

    let merged = repo.merge_commit(&replanned.id).unwrap().commit;
    let merged_entries = entries(store, merged);
    assert!(merged_entries.contains_key(b"/na".as_slice()));
    assert!(merged_entries.contains_key(b"/later".as_slice()));
    assert!(!merged_entries.contains_key(b"/nb".as_slice()));
    assert!(!merged_entries.contains_key(b"/old".as_slice()));
}

#[test]
fn repository_json_policy_merges_keyed_rows_and_counter() {
    let (_dir, mut repo) = store();
    let mut rules = BTreeMap::new();
    rules.insert(
        "/rows".into(),
        JsonNodePolicy::KeyedArray { key: "id".into() },
    );
    rules.insert(
        "/hits".into(),
        JsonNodePolicy::Counter { min: 0, max: 100 },
    );
    repo.configure_merge(
        agentvfs::merge::MergeOptions {
            json_policy: Some(JsonMergePolicy {
                version: agentvfs::merge_policy::JSON_MERGE_POLICY_VERSION,
                default: JsonNodePolicy::Strict,
                rules,
            }),
            ..agentvfs::merge::MergeOptions::default()
        },
        None,
    )
        .unwrap();
    let store = repo.store();
    let base = commit(
        store,
        &[("/config.json", blob(store, br#"{"rows":[{"id":"a","v":1}],"hits":10}"#))],
        Vec::new(),
    );
    store.write_ref("base", &base).unwrap();
    let ours = commit(
        store,
        &[("/config.json", blob(store, br#"{"rows":[{"id":"a","v":2}],"hits":10}"#))],
        vec![base],
    );
    store.write_ref("ours", &ours).unwrap();
    let theirs = commit(
        store,
        &[("/config.json", blob(store, br#"{"rows":[{"id":"a","v":1},{"id":"b","v":3}],"hits":12}"#))],
        vec![base],
    );
    store.write_ref("theirs", &theirs).unwrap();

    let plan = repo.merge_plan("theirs", "ours").unwrap();
    let merged = repo.merge_commit(&plan.id).unwrap().commit;
    let merged_entries = entries(store, merged);
    let content = store.read_blob(&merged_entries[b"/config.json".as_slice()].hash).unwrap();
    let value = agentvfs::structured_merge::parse_json(&content).unwrap();
    assert_eq!(value["hits"], 12);
    assert_eq!(value["rows"].as_array().unwrap().len(), 2);
    assert_eq!(value["rows"][0]["v"], 2);
    assert_eq!(value["rows"][1]["v"], 3);
}

fn python3() -> PathBuf {
    let output = std::process::Command::new("which")
        .arg("python3")
        .output()
        .unwrap();
    assert!(output.status.success());
    PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[test]
fn repository_semantic_plugin_uses_the_operator_registry() {
    let (_dir, mut repo) = store();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/merge_plugins/ast_semantic_merge.py");
    let mut registry = agentvfs::merge_plugins::PluginRegistry::new();
    registry
        .register_semantic(SemanticPluginConfig {
            identity: PluginIdentityConfig {
                name: "pyast".into(),
                command: python3(),
                args: vec![script.to_string_lossy().into_owned()],
                limits: PluginLimits::default(),
            },
            path_suffix: ".py".into(),
        })
        .unwrap();
    let expected_identity = registry.plugin_identity_hash("semantic", "pyast").unwrap();
    repo.configure_merge(
        agentvfs::merge::MergeOptions {
            semantic_plugins: vec!["pyast".into()],
            ..agentvfs::merge::MergeOptions::default()
        },
        Some(registry),
    )
        .unwrap();
    let store = repo.store();
    let base_source = b"def a():\n    return 1\n\ndef b():\n    return 2\n";
    let ours_source = b"def a():\n    return 10\n\ndef b():\n    return 2\n";
    let theirs_source = b"def a():\n    return 1\n\ndef b():\n    return 20\n";
    let base = commit(store, &[("/code.py", blob(store, base_source))], Vec::new());
    store.write_ref("base", &base).unwrap();
    let ours = commit(store, &[("/code.py", blob(store, ours_source))], vec![base]);
    store.write_ref("ours", &ours).unwrap();
    let theirs = commit(store, &[("/code.py", blob(store, theirs_source))], vec![base]);
    store.write_ref("theirs", &theirs).unwrap();

    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert!(matches!(plan.status, agentvfs::merge_state::MergePlanStatus::Ready));
    let report = repo.merge_report(&plan.id).unwrap().unwrap();
    let plugin_stage = report
        .paths
        .iter()
        .flat_map(|path| path.stages.iter())
        .find(|stage| matches!(stage.stage, MergeStage::SemanticPlugin { .. }))
        .unwrap();
    assert_eq!(plugin_stage.plugin_identity, Some(expected_identity));
    let merged = repo.merge_commit(&plan.id).unwrap().commit;
    let merged_entries = entries(store, merged);
    let content = store.read_blob(&merged_entries[b"/code.py".as_slice()].hash).unwrap();
    assert!(String::from_utf8_lossy(&content).contains("return 10"));
    assert!(String::from_utf8_lossy(&content).contains("return 20"));
    assert!(matches!(plan.kind, agentvfs::merge::MergeKind::Merge));
}

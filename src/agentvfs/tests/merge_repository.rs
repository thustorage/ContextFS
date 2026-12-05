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

fn configure_text(repo: &mut Repository, text: agentvfs::merge::TextMergeOptions) {
    repo.configure_merge(
        agentvfs::merge::MergeOptions {
            text,
            ..agentvfs::merge::MergeOptions::default()
        },
        None,
    )
    .unwrap();
}

/// Commit base/ours/theirs for one path and publish the `base`/`ours`/
/// `theirs` refs merge_plan consumes.
fn three_commits(
    store: &ObjectStore,
    path: &str,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
) -> (Hash, Hash, Hash) {
    let base_commit = commit(store, &[(path, blob(store, base))], Vec::new());
    store.write_ref("base", &base_commit).unwrap();
    let ours_commit = commit(store, &[(path, blob(store, ours))], vec![base_commit]);
    store.write_ref("ours", &ours_commit).unwrap();
    let theirs_commit = commit(store, &[(path, blob(store, theirs))], vec![base_commit]);
    store.write_ref("theirs", &theirs_commit).unwrap();
    (base_commit, ours_commit, theirs_commit)
}

fn path_stages<'a>(
    report: &'a agentvfs::merge::MergeReport,
    path: &[u8],
) -> &'a [agentvfs::merge::StageTrace] {
    &report
        .paths
        .iter()
        .find(|trace| trace.path == path)
        .expect("path traced")
        .stages
}

fn text_stage<'a>(
    report: &'a agentvfs::merge::MergeReport,
    path: &[u8],
) -> &'a agentvfs::merge::StageTrace {
    path_stages(report, path)
        .iter()
        .find(|stage| matches!(stage.stage, agentvfs::merge::MergeStage::Text))
        .expect("text stage traced")
}

fn merged_content(store: &ObjectStore, merged: Hash, path: &str) -> Vec<u8> {
    let hash = entries(store, merged)[path.as_bytes()].hash;
    store.read_blob(&hash).unwrap()
}

#[test]
fn text_merge_options_default_is_the_historical_budget() {
    assert_eq!(
        agentvfs::merge::TextMergeOptions::default(),
        agentvfs::merge::TextMergeOptions {
            enabled: true,
            max_blob_bytes: 4 * 1024 * 1024,
            max_output_bytes: 8 * 1024 * 1024,
            max_diff_distance: 256,
        }
    );
    assert_eq!(
        agentvfs::merge::MergeOptions::default().text,
        agentvfs::merge::TextMergeOptions::default()
    );
    let mut disabled = agentvfs::merge::MergeOptions::default();
    disabled.text.enabled = false;
    assert_ne!(disabled.digest(), agentvfs::merge::MergeOptions::default().digest());
}

#[test]
fn repository_text_merge_default_budgets_merge_and_trace_applied() {
    let (_dir, mut repo) = store();
    configure_text(&mut repo, agentvfs::merge::TextMergeOptions::default());
    let store = repo.store();
    three_commits(
        store,
        "/notes.txt",
        b"a\nb\nc\nd\n",
        b"a\nours\nc\nd\n",
        b"a\nb\ntheirs\nd\n",
    );

    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert!(plan.conflicts.is_empty());
    let report = repo.merge_report(&plan.id).unwrap().unwrap();
    // Fixed stage order preserved: Operations, Chunks, Json, Text.
    let stages = path_stages(&report, b"/notes.txt");
    assert_eq!(stages.len(), 4);
    assert!(matches!(stages[0].stage, agentvfs::merge::MergeStage::Operations));
    assert!(matches!(stages[1].stage, agentvfs::merge::MergeStage::Chunks));
    assert!(matches!(stages[2].stage, agentvfs::merge::MergeStage::Json));
    assert!(matches!(stages[3].stage, agentvfs::merge::MergeStage::Text));
    let expected_hash = store.write_blob(b"a\nours\ntheirs\nd\n").unwrap();
    assert!(matches!(
        text_stage(&report, b"/notes.txt").outcome,
        agentvfs::merge::StageOutcome::Applied
    ));
    assert_eq!(
        text_stage(&report, b"/notes.txt").output_hash,
        Some(expected_hash)
    );

    let merged = repo.merge_commit(&plan.id).unwrap().commit;
    assert_eq!(
        merged_content(store, merged, "/notes.txt"),
        b"a\nours\ntheirs\nd\n"
    );
}

#[test]
fn repository_text_merge_disabled_fails_closed_with_audit_reason() {
    let (_dir, mut repo) = store();
    let (_dir2, mut repo2) = store();
    configure_text(
        &mut repo,
        agentvfs::merge::TextMergeOptions {
            enabled: false,
            ..agentvfs::merge::TextMergeOptions::default()
        },
    );
    let store = repo.store();
    let base = commit(
        store,
        &[
            ("/notes.txt", blob(store, b"a\nb\nc\nd\n")),
            ("/config.json", blob(store, br#"{"a":1,"b":2}"#)),
        ],
        Vec::new(),
    );
    store.write_ref("base", &base).unwrap();
    let ours = commit(
        store,
        &[
            ("/notes.txt", blob(store, b"a\nours\nc\nd\n")),
            ("/config.json", blob(store, br#"{"a":3,"b":2}"#)),
        ],
        vec![base],
    );
    store.write_ref("ours", &ours).unwrap();
    let theirs = commit(
        store,
        &[
            ("/notes.txt", blob(store, b"a\nb\ntheirs\nd\n")),
            ("/config.json", blob(store, br#"{"a":1,"b":4}"#)),
        ],
        vec![base],
    );
    store.write_ref("theirs", &theirs).unwrap();

    // Non-overlapping text edits become an explicit conflict; the JSON
    // layer is untouched and still merges its disjoint keys.
    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].path, b"/notes.txt".to_vec());
    assert_eq!(
        plan.conflicts[0].kind,
        agentvfs::merge::MergeConflictKind::BothModified
    );

    let report = repo.merge_report(&plan.id).unwrap().unwrap();
    let text = text_stage(&report, b"/notes.txt");
    match &text.outcome {
        agentvfs::merge::StageOutcome::NotApplicable { reason } => {
            assert!(reason.contains("disabled"), "{reason}")
        }
        other => panic!("expected a disabled text stage, got {other:?}"),
    }
    // Every other layer kept its fixed order and decision.
    let stages = path_stages(&report, b"/notes.txt");
    assert_eq!(stages.len(), 4);
    assert!(matches!(stages[2].outcome, agentvfs::merge::StageOutcome::NotApplicable { .. }));
    let json_stage = path_stages(&report, b"/config.json")
        .iter()
        .find(|stage| matches!(stage.stage, agentvfs::merge::MergeStage::Json))
        .expect("json stage traced");
    assert!(matches!(json_stage.outcome, agentvfs::merge::StageOutcome::Applied));

    // The identical input auto-merges under the default configuration:
    // only the option flips the outcome.
    configure_text(&mut repo2, agentvfs::merge::TextMergeOptions::default());
    let store2 = repo2.store();
    three_commits(store2, "/notes.txt", b"a\nb\nc\nd\n", b"a\nours\nc\nd\n", b"a\nb\ntheirs\nd\n");
    let plan2 = repo2.merge_plan("theirs", "ours").unwrap();
    assert!(plan2.conflicts.is_empty());
    let merged = repo2.merge_commit(&plan2.id).unwrap().commit;
    assert_eq!(
        merged_content(store2, merged, "/notes.txt"),
        b"a\nours\ntheirs\nd\n"
    );
}

#[test]
fn repository_text_merge_distance_budget_fails_closed_then_merges_with_oracle() {
    let file = |first: &str, tenth: &str, last: &str| -> Vec<u8> {
        (1..=20)
            .map(|n| {
                let content = match n {
                    1 => first,
                    10 => tenth,
                    20 => last,
                    _ => "filler",
                };
                format!("{content}-{n:02}\n")
            })
            .collect::<String>()
            .into_bytes()
    };
    let base_bytes = file("base", "base", "base");
    let ours_bytes = file("ours", "base", "ours");
    let theirs_bytes = file("base", "theirs", "base");
    // Independent oracle: ours' first/last lines with theirs' tenth line.
    let oracle = file("ours", "theirs", "ours");

    let (_dir2, mut repo2) = store();
    // A distance budget of 3 is below ours' edit distance (4): the stage
    // must fail conservative instead of guessing.
    let (_dir, mut repo) = store();
    configure_text(
        &mut repo,
        agentvfs::merge::TextMergeOptions {
            max_diff_distance: 3,
            ..agentvfs::merge::TextMergeOptions::default()
        },
    );
    let store = repo.store();
    three_commits(store, "/notes.txt", &base_bytes, &ours_bytes, &theirs_bytes);
    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].path, b"/notes.txt".to_vec());
    let report = repo.merge_report(&plan.id).unwrap().unwrap();
    assert!(matches!(
        text_stage(&report, b"/notes.txt").outcome,
        agentvfs::merge::StageOutcome::Rejected { .. }
    ));

    // Enlarging the budget merges the same inputs to the byte-exact oracle.
    configure_text(
        &mut repo2,
        agentvfs::merge::TextMergeOptions {
            max_diff_distance: agentvfs::merge::TextMergeOptions::MAX_DIFF_DISTANCE_LIMIT,
            ..agentvfs::merge::TextMergeOptions::default()
        },
    );
    let store2 = repo2.store();
    three_commits(store2, "/notes.txt", &base_bytes, &ours_bytes, &theirs_bytes);
    let plan2 = repo2.merge_plan("theirs", "ours").unwrap();
    assert!(plan2.conflicts.is_empty());
    let merged = repo2.merge_commit(&plan2.id).unwrap().commit;
    assert_eq!(merged_content(store2, merged, "/notes.txt"), oracle);
}

#[test]
fn repository_text_merge_blob_budget_binds_each_side() {
    let file = |first: &str, last: &str| -> Vec<u8> {
        (1..=16384)
            .map(|n| match n {
                1 => format!("{first}\n"),
                16384 => format!("{last}\n"),
                _ => format!("filler line {n:05} padding\n"),
            })
            .collect::<String>()
            .into_bytes()
    };
    let base_bytes = file("base-00001", "base-16384");
    let ours_bytes = file("ours-00001", "base-16384");
    let theirs_bytes = file("base-00001", "theirs-16384");
    let oracle = file("ours-00001", "theirs-16384");
    assert!(base_bytes.len() > 64 * 1024);
    assert!(base_bytes.len() < 4 * 1024 * 1024);

    let (_dir2, mut repo2) = store();
    // 64 KiB per-side budget: every side is oversized → conservative
    // conflict, never a partial read or a guess.
    let (_dir, mut repo) = store();
    configure_text(
        &mut repo,
        agentvfs::merge::TextMergeOptions {
            max_blob_bytes: 64 * 1024,
            ..agentvfs::merge::TextMergeOptions::default()
        },
    );
    let store = repo.store();
    three_commits(store, "/big.txt", &base_bytes, &ours_bytes, &theirs_bytes);
    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    let report = repo.merge_report(&plan.id).unwrap().unwrap();
    assert!(matches!(
        text_stage(&report, b"/big.txt").outcome,
        agentvfs::merge::StageOutcome::Rejected { .. }
    ));

    // The same inputs merge under the default 4 MiB budget.
    configure_text(&mut repo2, agentvfs::merge::TextMergeOptions::default());
    let store2 = repo2.store();
    three_commits(store2, "/big.txt", &base_bytes, &ours_bytes, &theirs_bytes);
    let plan2 = repo2.merge_plan("theirs", "ours").unwrap();
    assert!(plan2.conflicts.is_empty());
    let merged = repo2.merge_commit(&plan2.id).unwrap().commit;
    assert_eq!(merged_content(store2, merged, "/big.txt"), oracle);
}

#[test]
fn repository_text_merge_output_budget_bounds_generated_result() {
    let tail_base = b"tail-base\n".as_slice();
    let tail_theirs = b"tail-theirs\n".as_slice();
    let mut base_bytes = vec![b'y'; 512 * 1024];
    base_bytes.push(b'\n');
    base_bytes.extend_from_slice(tail_base);
    let mut ours_bytes = vec![b'z'; 512 * 1024];
    ours_bytes.push(b'\n');
    ours_bytes.extend_from_slice(&base_bytes);
    let mut theirs_bytes = base_bytes.clone();
    theirs_bytes.truncate(theirs_bytes.len() - tail_base.len());
    theirs_bytes.extend_from_slice(tail_theirs);
    let mut oracle = ours_bytes.clone();
    oracle.truncate(oracle.len() - tail_base.len());
    oracle.extend_from_slice(tail_theirs);

    let (_dir2, mut repo2) = store();
    // A 256 KiB output budget rejects the ~1 MiB merged result even though
    // the diffs themselves are trivial (distance 1 and 2).
    let (_dir, mut repo) = store();
    configure_text(
        &mut repo,
        agentvfs::merge::TextMergeOptions {
            max_output_bytes: 256 * 1024,
            ..agentvfs::merge::TextMergeOptions::default()
        },
    );
    let store = repo.store();
    three_commits(store, "/huge.txt", &base_bytes, &ours_bytes, &theirs_bytes);
    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    let report = repo.merge_report(&plan.id).unwrap().unwrap();
    assert!(matches!(
        text_stage(&report, b"/huge.txt").outcome,
        agentvfs::merge::StageOutcome::Rejected { .. }
    ));

    // The default 8 MiB output budget merges the same inputs exactly.
    configure_text(&mut repo2, agentvfs::merge::TextMergeOptions::default());
    let store2 = repo2.store();
    three_commits(store2, "/huge.txt", &base_bytes, &ours_bytes, &theirs_bytes);
    let plan2 = repo2.merge_plan("theirs", "ours").unwrap();
    assert!(plan2.conflicts.is_empty());
    let merged = repo2.merge_commit(&plan2.id).unwrap().commit;
    assert_eq!(merged_content(store2, merged, "/huge.txt"), oracle);
}

#[test]
fn repository_text_merge_rejects_zero_and_over_limit_budgets() {
    let cases = [
        (
            agentvfs::merge::TextMergeOptions {
                max_blob_bytes: 0,
                ..agentvfs::merge::TextMergeOptions::default()
            },
            "text.max_blob_bytes",
        ),
        (
            agentvfs::merge::TextMergeOptions {
                max_output_bytes: 0,
                ..agentvfs::merge::TextMergeOptions::default()
            },
            "text.max_output_bytes",
        ),
        (
            agentvfs::merge::TextMergeOptions {
                max_diff_distance: 0,
                ..agentvfs::merge::TextMergeOptions::default()
            },
            "text.max_diff_distance",
        ),
        (
            agentvfs::merge::TextMergeOptions {
                max_diff_distance: agentvfs::merge::TextMergeOptions::MAX_DIFF_DISTANCE_LIMIT + 1,
                ..agentvfs::merge::TextMergeOptions::default()
            },
            "text.max_diff_distance",
        ),
        (
            agentvfs::merge::TextMergeOptions {
                max_blob_bytes: agentvfs::merge::TextMergeOptions::MAX_BLOB_BYTES_LIMIT + 1,
                ..agentvfs::merge::TextMergeOptions::default()
            },
            "text.max_blob_bytes",
        ),
        (
            agentvfs::merge::TextMergeOptions {
                max_output_bytes: agentvfs::merge::TextMergeOptions::MAX_OUTPUT_BYTES_LIMIT + 1,
                ..agentvfs::merge::TextMergeOptions::default()
            },
            "text.max_output_bytes",
        ),
    ];
    for (text, field) in cases {
        let (_dir, mut repo) = store();
        let error = repo
            .configure_merge(
                agentvfs::merge::MergeOptions {
                    text,
                    ..agentvfs::merge::MergeOptions::default()
                },
                None,
            )
            .expect_err("invalid text budget must fail closed");
        assert!(
            error.to_string().contains(field),
            "error {error:?} must name {field}"
        );
    }

    // A rejected configure leaves the repository on its previous options:
    // the follow-up merge keeps working instead of inheriting the bad
    // configuration.
    let (_dir, mut repo) = store();
    let error = repo
        .configure_merge(
            agentvfs::merge::MergeOptions {
                text: agentvfs::merge::TextMergeOptions {
                    max_blob_bytes: 0,
                    ..agentvfs::merge::TextMergeOptions::default()
                },
                ..agentvfs::merge::MergeOptions::default()
            },
            None,
        )
        .expect_err("zero blob budget must be rejected");
    assert!(error.to_string().contains("text.max_blob_bytes"));
    let store = repo.store();
    three_commits(store, "/notes.txt", b"a\nb\nc\nd\n", b"a\nours\nc\nd\n", b"a\nb\ntheirs\nd\n");
    let plan = repo.merge_plan("theirs", "ours").unwrap();
    assert!(plan.conflicts.is_empty());
    let merged = repo.merge_commit(&plan.id).unwrap().commit;
    assert_eq!(
        merged_content(store, merged, "/notes.txt"),
        b"a\nours\ntheirs\nd\n"
    );
}

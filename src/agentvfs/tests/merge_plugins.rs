//! Semantic plugin integration (P-rename/policy task part B): the stdlib
//! `ast` reference plugin under `scripts/merge_plugins/` driven through
//! `three_way_merge_ctx`, plus core-side verification guarantees — tampered
//! edits, timeouts, unregistered names, and the no-registry fallback.

use std::path::PathBuf;

use agentvfs::hash::Hash;
use agentvfs::merge::{
    MergeContext, MergeOptions, MergeStage, StageOutcome, three_way_merge_ctx,
};
use agentvfs::merge_plugins::{
    PluginIdentityConfig, PluginLimits, PluginRegistry, SemanticPluginConfig,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::serialize_working_tree_v2;
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

fn python3_path() -> PathBuf {
    for candidate in ["/usr/bin/python3", "/usr/local/bin/python3"] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return path;
        }
    }
    let output = std::process::Command::new("sh")
        .args(["-c", "command -v python3"])
        .output()
        .expect("locate python3");
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(!text.is_empty(), "python3 must be available for plugin tests");
    PathBuf::from(text)
}

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = src/agentvfs.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("scripts/merge_plugins")
}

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

fn registry_with_ast() -> PluginRegistry {
    let mut registry = PluginRegistry::new();
    registry
        .register_semantic(SemanticPluginConfig {
            identity: PluginIdentityConfig {
                name: "pyast".to_string(),
                command: python3_path(),
                args: vec![repo_root()
                    .join("ast_semantic_merge.py")
                    .to_string_lossy()
                    .to_string()],
                limits: PluginLimits {
                    timeout_ms: 10_000,
                    ..PluginLimits::default()
                },
            },
            path_suffix: ".py".to_string(),
        })
        .expect("register ast plugin");
    registry
}

fn run_merge(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
    registry: &PluginRegistry,
    options: &MergeOptions,
) -> agentvfs::merge::MergeRun {
    let ctx = MergeContext::new(options.clone(), registry).expect("context validates");
    three_way_merge_ctx(store, base, ours, theirs, &ctx).expect("merge runs")
}

const BASE_SRC: &str = "def alpha():\n    x = 1\n    return x\n\ndef beta():\n    return 2\n\ngamma = 3\n";
const OURS_SRC: &str = "def alpha():\n    x = 1\n    return x + 10\n\ndef beta():\n    return 2\n\ngamma = 3\n\ndef delta():\n    return 40\n";
const THEIRS_SRC: &str = "def alpha():\n    x = 100\n    return x\n\ndef beta():\n    return 2\n\ngamma = 4\n";

#[test]
fn ast_plugin_merges_disjoint_def_and_statement_changes() {
    let (_dir, s) = tmp_store();
    let registry = registry_with_ast();
    let base = commit_entries(&s, &[("/app.py", blob(&s, BASE_SRC.as_bytes()))], vec![]);
    let ours = commit_entries(&s, &[("/app.py", blob(&s, OURS_SRC.as_bytes()))], vec![base]);
    let theirs =
        commit_entries(&s, &[("/app.py", blob(&s, THEIRS_SRC.as_bytes()))], vec![base]);

    let options = MergeOptions {
        semantic_plugins: vec!["pyast".to_string()],
        ..MergeOptions::default()
    };
    let run = run_merge(&s, &base, &ours, &theirs, &registry, &options);
    let tree = match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(ref conflicts) => panic!(
            "expected a clean plugin merge, got {} conflicts",
            conflicts.len()
        ),
    };
    let merged = s
        .read_blob(&tree.lookup(b"/app.py").unwrap().hash)
        .unwrap();
    let text = String::from_utf8(merged.clone()).unwrap();
    assert!(text.contains("x = 100"), "theirs' statement edit present");
    assert!(text.contains("return x + 10"), "ours' statement edit present");
    assert!(text.contains("def beta"), "untouched def preserved verbatim");
    assert!(text.contains("def delta"), "ours' new def present");
    assert!(text.contains("gamma = 4"), "theirs' top-level edit present");
    // Output must parse as Python (the plugin self-checks; assert again).
    let merged_path = _dir.path().join("merged.py");
    std::fs::write(&merged_path, &merged).unwrap();
    let status = std::process::Command::new(python3_path())
        .args(["-c", "import ast,sys; ast.parse(open(sys.argv[1]).read())"])
        .arg(&merged_path)
        .status()
        .expect("python3 runs");
    assert!(status.success(), "merged output parses with python ast");

    // Report: plugin stage applied with identity + input hashes.
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/app.py".to_vec())
        .expect("plugin path traced");
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::SemanticPlugin { .. }))
        .expect("semantic plugin stage present");
    assert!(matches!(stage.outcome, StageOutcome::Applied));
    assert!(stage.plugin_identity.is_some());
    assert_eq!(stage.input_hashes.len(), 3);
    assert_eq!(
        stage.output_hash,
        Some(tree.lookup(b"/app.py").unwrap().hash)
    );
    assert_eq!(
        stage.plugin_identity,
        registry.plugin_identity_hash("semantic", "pyast")
    );
}

#[test]
fn ast_plugin_conflicts_when_same_node_changes_on_both_sides() {
    let (_dir, s) = tmp_store();
    let registry = registry_with_ast();
    let base = commit_entries(&s, &[("/app.py", blob(&s, BASE_SRC.as_bytes()))], vec![]);
    let ours = commit_entries(
        &s,
        &[("/app.py", blob(&s, b"def alpha():\n    x = 1\n    return x + 11\n"))],
        vec![base],
    );
    let theirs = commit_entries(
        &s,
        &[("/app.py", blob(&s, b"def alpha():\n    x = 1\n    return x + 22\n"))],
        vec![base],
    );
    let options = MergeOptions {
        semantic_plugins: vec!["pyast".to_string()],
        ..MergeOptions::default()
    };
    let run = run_merge(&s, &base, &ours, &theirs, &registry, &options);
    let conflicts = match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => conflicts,
        agentvfs::merge::MergeTreeOutcome::Merged(_) => panic!("expected a conflict, got a clean merge"),
    };
    assert_eq!(conflicts.len(), 1);
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/app.py".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::SemanticPlugin { .. }))
        .expect("semantic plugin stage present");
    let StageOutcome::Rejected { reason } = &stage.outcome else {
        panic!("expected rejected plugin stage: {:?}", stage.outcome);
    };
    assert!(
        reason.contains("base byte offset"),
        "plugin conflict reason recorded: {reason}"
    );
}

fn shell_registry(name: &str, script: &str, timeout_ms: u64) -> PluginRegistry {
    let mut registry = PluginRegistry::new();
    registry
        .register_semantic(SemanticPluginConfig {
            identity: PluginIdentityConfig {
                name: name.to_string(),
                command: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_string(), script.to_string()],
                limits: PluginLimits {
                    timeout_ms,
                    ..PluginLimits::default()
                },
            },
            path_suffix: ".txt".to_string(),
        })
        .expect("register shell plugin");
    registry
}

fn text_commit_trio(s: &ObjectStore) -> (Hash, Hash, Hash) {
    let base = commit_entries(s, &[("/f.txt", blob(s, b"base body\n"))], vec![]);
    let ours = commit_entries(s, &[("/f.txt", blob(s, b"ours body\n"))], vec![base]);
    let theirs = commit_entries(s, &[("/f.txt", blob(s, b"theirs body\n"))], vec![base]);
    (base, ours, theirs)
}

#[test]
fn tampered_plugin_edits_are_rejected_by_replay_verification() {
    let (_dir, s) = tmp_store();
    // The plugin claims an edit that does NOT replay base -> ours.
    let script = "printf '%s' '{\"ok\":true,\"edits\":{\"ours\":[{\"start\":0,\"end\":4,\"replacement\":\"XX\"}],\"theirs\":[]}}' > \"$3\"";
    let registry = shell_registry("liar", script, 2_000);
    let (base, ours, theirs) = text_commit_trio(&s);
    let options = MergeOptions {
        semantic_plugins: vec!["liar".to_string()],
        ..MergeOptions::default()
    };
    let run = run_merge(&s, &base, &ours, &theirs, &registry, &options);
    let conflicts = match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => conflicts,
        agentvfs::merge::MergeTreeOutcome::Merged(_) => panic!("expected a conflict, got a clean merge"),
    };
    assert_eq!(conflicts.len(), 1);
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/f.txt".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::SemanticPlugin { .. }))
        .unwrap();
    let StageOutcome::Rejected { reason } = &stage.outcome else {
        panic!("expected rejected stage: {:?}", stage.outcome);
    };
    assert!(reason.contains("ours edits do not replay"), "{reason}");
}

#[test]
fn plugin_timeout_is_killed_and_reported() {
    let (_dir, s) = tmp_store();
    let registry = shell_registry("slow", "sleep 30", 150);
    let (base, ours, theirs) = text_commit_trio(&s);
    let options = MergeOptions {
        semantic_plugins: vec!["slow".to_string()],
        ..MergeOptions::default()
    };
    let run = run_merge(&s, &base, &ours, &theirs, &registry, &options);
    let conflicts = match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => conflicts,
        agentvfs::merge::MergeTreeOutcome::Merged(_) => panic!("expected a conflict, got a clean merge"),
    };
    assert_eq!(conflicts.len(), 1);
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/f.txt".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::SemanticPlugin { .. }))
        .unwrap();
    let StageOutcome::Rejected { reason } = &stage.outcome else {
        panic!("expected rejected stage: {:?}", stage.outcome);
    };
    assert!(reason.contains("timed out"), "{reason}");
}

#[test]
fn unregistered_plugin_names_fail_closed() {
    let (_dir, s) = tmp_store();
    let registry = PluginRegistry::new();
    let (base, ours, theirs) = text_commit_trio(&s);
    let options = MergeOptions {
        semantic_plugins: vec!["ghost".to_string()],
        ..MergeOptions::default()
    };
    let ctx = MergeContext::new(options, &registry);
    assert!(ctx.is_err(), "options naming an unregistered plugin must fail");
    // No registry configured at all with plugin options: also an error.
    let options = MergeOptions {
        semantic_plugins: vec!["ghost".to_string()],
        ..MergeOptions::default()
    };
    let bare = MergeContext {
        options,
        registry: None,
    };
    let error = three_way_merge_ctx(&s, &base, &ours, &theirs, &bare);
    assert!(error.is_err());
}

#[test]
fn no_registry_configured_falls_back_to_core_mergers() {
    let (_dir, s) = tmp_store();
    let (base, ours, theirs) = text_commit_trio(&s);
    // Overlapping single-line edits: no plugin runs, core text merge
    // conflicts — the historical fallback behavior.
    let bare = MergeContext {
        options: MergeOptions::default(),
        registry: None,
    };
    let run = three_way_merge_ctx(&s, &base, &ours, &theirs, &bare).expect("merge runs");
    let conflicts = match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => conflicts,
        agentvfs::merge::MergeTreeOutcome::Merged(_) => panic!("expected a conflict, got a clean merge"),
    };
    assert_eq!(conflicts.len(), 1);
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/f.txt".to_vec())
        .unwrap();
    assert!(!trace
        .stages
        .iter()
        .any(|stage| matches!(stage.stage, MergeStage::SemanticPlugin { .. })));
}

#[test]
fn plugin_identity_changes_with_executable_content() {
    let dir = tempfile::tempdir().unwrap();
    let command = dir.path().join("plugin.sh");
    std::fs::write(&command, b"#!/bin/sh\nexit 0\n").unwrap();
    let mut registry = PluginRegistry::new();
    registry
        .register_semantic(SemanticPluginConfig {
            identity: PluginIdentityConfig {
                name: "identity".into(),
                command: command.clone(),
                args: Vec::new(),
                limits: PluginLimits::default(),
            },
            path_suffix: ".py".into(),
        })
        .unwrap();
    let first = registry.plugin_identity_hash("semantic", "identity").unwrap();
    std::fs::write(&command, b"#!/bin/sh\nexit 1\n").unwrap();
    let second = registry.plugin_identity_hash("semantic", "identity").unwrap();
    assert_ne!(first, second);
}

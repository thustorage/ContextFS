//! Binary plugin integration (P-rename/policy task part D): the stdlib
//! `zipfile` reference plugin under `scripts/merge_plugins/` merging
//! disjoint ZIP entries through `three_way_merge_ctx`; core-side format
//! detection, structural validation of plugin output, capability metadata,
//! and tamper rejection.

use std::path::PathBuf;

use agentvfs::binary_format::{validate_zip, FormatDescriptor, ZipEntrySummary, ZipValidationLimits};
use agentvfs::hash::Hash;
use agentvfs::merge::{MergeContext, MergeOptions, MergeStage, StageOutcome, three_way_merge_ctx};
use agentvfs::merge_plugins::{
    BinaryCapabilities, BinaryPluginConfig, PluginIdentityConfig, PluginLimits, PluginRegistry,
    SemanticPluginConfig,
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

/// Minimal STORED-method ZIP writer (deterministic bytes) for fixtures.
fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut records = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = agentvfs::binary_format::crc32(data);
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        out.extend_from_slice(&0u16.to_le_bytes()); // version
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        records.push((offset, crc, data.len() as u32, name_bytes));
    }
    let cd_offset = out.len() as u32;
    for (offset, crc, size, name_bytes) in &records {
        central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        central.extend_from_slice(&0u16.to_le_bytes()); // version made
        central.extend_from_slice(&0u16.to_le_bytes()); // version need
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // method
        central.extend_from_slice(&0u16.to_le_bytes()); // time
        central.extend_from_slice(&0u16.to_le_bytes()); // date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // int attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    out.extend_from_slice(&(records.len() as u16).to_le_bytes());
    out.extend_from_slice(&(records.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

fn zip_registry(extra: Option<BinaryPluginConfig>) -> PluginRegistry {
    let mut registry = PluginRegistry::new();
    registry
        .register_format(FormatDescriptor {
            name: "zip".to_string(),
            magic_offset: 0,
            magic: b"PK\x03\x04".to_vec(),
        })
        .expect("register zip format");
    if let Some(config) = extra {
        registry.register_binary(config).expect("register plugin");
    }
    registry
}

fn zip_plugin(name: &str, script: &str) -> BinaryPluginConfig {
    BinaryPluginConfig {
        identity: PluginIdentityConfig {
            name: name.to_string(),
            command: python3_path(),
            args: vec![repo_root().join(script).to_string_lossy().to_string()],
            limits: PluginLimits {
                timeout_ms: 10_000,
                ..PluginLimits::default()
            },
        },
        format: "zip".to_string(),
        capabilities: BinaryCapabilities {
            reads_base: true,
            reads_ours: true,
            reads_theirs: true,
            regenerate: true,
            custom_output: true,
        },
    }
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

#[test]
fn zip_plugin_merges_disjoint_entries_end_to_end() {
    let (_dir, s) = tmp_store();
    let registry = zip_registry(Some(zip_plugin("zipmerge", "zip_disjoint_merge.py")));
    // base: a/b/c; ours edits a and adds d; theirs edits b and deletes c.
    let base_zip = stored_zip(&[("a", b"one"), ("b", b"two"), ("c", b"three")]);
    let ours_zip = stored_zip(&[("a", b"ONE"), ("b", b"two"), ("c", b"three"), ("d", b"new")]);
    let theirs_zip = stored_zip(&[("a", b"one"), ("b", b"TWO")]);
    let base = commit_entries(&s, &[("/data.zip", blob(&s, &base_zip))], vec![]);
    let ours = commit_entries(&s, &[("/data.zip", blob(&s, &ours_zip))], vec![base]);
    let theirs = commit_entries(&s, &[("/data.zip", blob(&s, &theirs_zip))], vec![base]);

    let options = MergeOptions {
        binary_plugins: vec!["zipmerge".to_string()],
        ..MergeOptions::default()
    };
    let run = run_merge(&s, &base, &ours, &theirs, &registry, &options);
    let tree = match run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(ref conflicts) => panic!(
            "expected a clean zip plugin merge, got {} conflicts",
            conflicts.len()
        ),
    };
    let merged_bytes = s
        .read_blob(&tree.lookup(b"/data.zip").unwrap().hash)
        .unwrap();
    // The core validated the plugin output before taking it; assert the
    // entry-level merge result.
    let summary = validate_zip(&merged_bytes, &ZipValidationLimits::default())
        .expect("merged zip is structurally valid");
    let names: Vec<&str> = summary
        .entries
        .iter()
        .map(|entry: &ZipEntrySummary| entry.name.as_str())
        .collect();
    assert_eq!(names, vec!["a", "b", "d"]);
    // Entry payloads ride the local headers of the merged archive.
    assert!(merged_bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x03, 0x04]));
    assert!(contains_entry(&merged_bytes, b"ONE"));
    assert!(contains_entry(&merged_bytes, b"TWO"));
    assert!(contains_entry(&merged_bytes, b"new"));
    assert!(!contains_entry(&merged_bytes, b"three"));

    // Report: binary plugin stage applied with identity + input hashes.
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/data.zip".to_vec())
        .expect("binary path traced");
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::BinaryPlugin { .. }))
        .expect("binary plugin stage present");
    assert!(matches!(stage.outcome, StageOutcome::Applied));
    assert_eq!(
        stage.plugin_identity,
        registry.plugin_identity_hash("binary", "zipmerge")
    );
    assert_eq!(stage.input_hashes.len(), 3);
    assert_eq!(
        stage.input_hashes[0].1,
        agentvfs::hash::object_hash(b"blob", &base_zip)
    );
    assert_eq!(stage.output_hash, Some(tree.lookup(b"/data.zip").unwrap().hash));
    // Capability metadata surfaced through the registry.
    let config = registry.binary("zipmerge").unwrap();
    assert!(config.capabilities.reads_base && config.capabilities.reads_ours);
    assert!(config.capabilities.custom_output);
}

fn contains_entry(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|window| window == needle)
}

#[test]
fn zip_plugin_conflicting_entry_conflicts() {
    let (_dir, s) = tmp_store();
    let registry = zip_registry(Some(zip_plugin("zipmerge2", "zip_disjoint_merge.py")));
    let base_zip = stored_zip(&[("a", b"one")]);
    let ours_zip = stored_zip(&[("a", b"OURS")]);
    let theirs_zip = stored_zip(&[("a", b"THEIRS")]);
    let base = commit_entries(&s, &[("/data.zip", blob(&s, &base_zip))], vec![]);
    let ours = commit_entries(&s, &[("/data.zip", blob(&s, &ours_zip))], vec![base]);
    let theirs = commit_entries(&s, &[("/data.zip", blob(&s, &theirs_zip))], vec![base]);

    let options = MergeOptions {
        binary_plugins: vec!["zipmerge2".to_string()],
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
        .find(|trace| trace.path == b"/data.zip".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::BinaryPlugin { .. }))
        .unwrap();
    let StageOutcome::Rejected { reason } = &stage.outcome else {
        panic!("expected rejected stage: {:?}", stage.outcome);
    };
    assert!(reason.contains("modified on both sides"), "{reason}");
}

#[test]
fn tampered_binary_output_fails_format_validation() {
    let (_dir, s) = tmp_store();
    // A plugin that writes garbage instead of a zip.
    let mut registry = PluginRegistry::new();
    registry
        .register_format(FormatDescriptor {
            name: "zip".to_string(),
            magic_offset: 0,
            magic: b"PK\x03\x04".to_vec(),
        })
        .unwrap();
    registry
        .register_binary(BinaryPluginConfig {
            identity: PluginIdentityConfig {
                name: "zipbad".to_string(),
                command: PathBuf::from("/bin/sh"),
                args: vec![
                    "-c".to_string(),
                    "printf '%s' '{\"ok\":true}' > \"$3\"; printf 'not a zip' > \"$5\""
                        .to_string(),
                ],
                limits: PluginLimits {
                    timeout_ms: 2_000,
                    ..PluginLimits::default()
                },
            },
            format: "zip".to_string(),
            capabilities: BinaryCapabilities {
                reads_base: true,
                reads_ours: true,
                reads_theirs: true,
                regenerate: false,
                custom_output: true,
            },
        })
        .unwrap();
    let base_zip = stored_zip(&[("a", b"one")]);
    let base = commit_entries(&s, &[("/data.zip", blob(&s, &base_zip))], vec![]);
    commit_entries(&s, &[("/data.zip", blob(&s, &base_zip))], vec![base]);

    let options = MergeOptions {
        binary_plugins: vec!["zipbad".to_string()],
        ..MergeOptions::default()
    };
    // BOTH sides must differ from base, or the equality short-circuit
    // takes ours before any plugin runs.
    let ours_zip = stored_zip(&[("a", b"one"), ("b", b"two")]);
    let theirs_zip = stored_zip(&[("a", b"one"), ("c", b"three")]);
    let ours = commit_entries(&s, &[("/data.zip", blob(&s, &ours_zip))], vec![base]);
    let theirs = commit_entries(&s, &[("/data.zip", blob(&s, &theirs_zip))], vec![base]);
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
        .find(|trace| trace.path == b"/data.zip".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::BinaryPlugin { .. }))
        .unwrap();
    let StageOutcome::Rejected { reason } = &stage.outcome else {
        panic!("expected rejected stage: {:?}", stage.outcome);
    };
    assert!(reason.contains("validation"), "{reason}");
}

#[test]
fn plugin_names_are_validated_against_their_declared_kind() {
    let mut registry = zip_registry(Some(zip_plugin("ziponly", "zip_disjoint_merge.py")));
    registry
        .register_semantic(SemanticPluginConfig {
            identity: PluginIdentityConfig {
                name: "pyast".into(),
                command: PathBuf::from("/bin/sh"),
                args: Vec::new(),
                limits: PluginLimits::default(),
            },
            path_suffix: ".py".into(),
        })
        .unwrap();

    let wrong_binary = MergeOptions {
        binary_plugins: vec!["pyast".into()],
        ..MergeOptions::default()
    };
    let error = match MergeContext::new(wrong_binary, &registry) {
        Err(error) => error,
        Ok(_) => panic!("semantic-only name passed binary validation"),
    };
    assert!(error.to_string().contains("binary plugin"), "{error}");

    let wrong_semantic = MergeOptions {
        semantic_plugins: vec!["ziponly".into()],
        ..MergeOptions::default()
    };
    let error = match MergeContext::new(wrong_semantic, &registry) {
        Err(error) => error,
        Ok(_) => panic!("binary-only name passed semantic validation"),
    };
    assert!(error.to_string().contains("semantic plugin"), "{error}");
}

#[test]
fn format_mismatch_is_not_applicable_and_falls_through() {
    let (_dir, s) = tmp_store();
    let registry = zip_registry(Some(zip_plugin("ziponly", "zip_disjoint_merge.py")));
    // Base is plain text: no format detection, plugin not applicable.
    let base = commit_entries(&s, &[("/data.zip", blob(&s, b"plain text"))], vec![]);
    let ours = commit_entries(&s, &[("/data.zip", blob(&s, b"OURS text"))], vec![base]);
    let theirs = commit_entries(&s, &[("/data.zip", blob(&s, b"THEIRS text"))], vec![base]);
    let options = MergeOptions {
        binary_plugins: vec!["ziponly".to_string()],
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
        .find(|trace| trace.path == b"/data.zip".to_vec())
        .unwrap();
    let stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::BinaryPlugin { .. }))
        .unwrap();
    let StageOutcome::NotApplicable { reason } = &stage.outcome else {
        panic!("expected not-applicable stage: {:?}", stage.outcome);
    };
    assert!(reason.contains("matches no registered format"), "{reason}");
    // Registry detection itself is deterministic.
    assert_eq!(registry.formats().detect(&base_zip_of()).unwrap().name, "zip");
    assert!(registry.formats().detect(b"plain text").is_none());
}

fn base_zip_of() -> Vec<u8> {
    stored_zip(&[("x", b"y")])
}

#[test]
fn zip_validator_rejects_structural_tampering() {
    let zip = stored_zip(&[("a", b"payload")]);
    validate_zip(&zip, &ZipValidationLimits::default()).expect("valid");
    let mut broken = zip.clone();
    let eocd = broken.len() - 22;
    broken[eocd + 12] = 0xff; // zip64 sentinel in cd_size
    broken[eocd + 13] = 0xff;
    assert!(validate_zip(&broken, &ZipValidationLimits::default()).is_err());
    // CRC tampering caught for stored entries.
    let mut flipped = zip.clone();
    let pos = flipped.windows(7).position(|w| w == b"payload").unwrap();
    flipped[pos] = b'P';
    assert!(validate_zip(&flipped, &ZipValidationLimits::default()).is_err());
    // Not a zip.
    assert!(validate_zip(b"nope", &ZipValidationLimits::default()).is_err());
}

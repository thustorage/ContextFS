//! store_dump: host-side inspection of an AgentVFS pack store (Phase 4).
//! Reads a branch ref, rebuilds the committed tree, and prints paths,
//! sizes, and hashes; stats one path; or lists orphaned objects (durable
//! blobs no ref's tree references — Tier 2 payloads after a crash, e.g.).
//! Phase 8.5: sizes/hashes reassemble chunked blobs (manifest + chunks —
//! the tree-visible hash IS the whole-file blob hash, so --stat needs no
//! content walk), and the orphan walk follows manifests to their chunks
//! and counts orphan chunk records separately.
//!
//! Host debug/assertion tool for the gate scripts; std-only argument
//! parsing (no clap). Phase 5 decides whether it grows into the control
//! client.
//!
//! usage: store_dump <store-root> [--branch <name>] [--list] [--stat <path>] [--orphans]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;

use agentvfs::commit::COMMIT_TAG;
use agentvfs::hash::{hash_to_hex, Hash};
use agentvfs::merge_state::MergeResolution;
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::deserialize_tree_entries;
use agentvfs::working_tree::{Entry, EntryKind};

fn usage() -> ! {
    eprintln!(
        "usage: store_dump <store-root> [--branch <name>] [--root <hex>] [--list] [--stat <path>] [--orphans]\n\
         \n\
         Opens the pack store at <store-root> and inspects committed state.\n\
         \n\
         Options:\n\
         \x20 --branch <name>  branch ref to read (default \"main\")\n\
         \x20 --root <hex>     committed root hash to read directly (overrides --branch)\n\
         \x20 --list           print every tree entry (default when no action is given)\n\
         \x20 --stat <path>    print a single path's entry\n\
         \x20 --list-objects   print every indexed object of this store's OWN pack\n\
         \x20                  (never the layered parent): hash<TAB>tag<TAB>record_len\n\
         \x20 --orphans        list objects unreachable from ALL refs (mark-walk\n\
         \x20                  from every ref head, same semantics as compaction)\n\
         \n\
         Entry lines: path=<p> kind=<k> size=<n|-> mode=<octal> uid=<u> gid=<g> \\\n\
         hash=<hex> attrs=<hex|->"
    );
    std::process::exit(2);
}

fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Blob => "blob",
        EntryKind::Tree => "tree",
        EntryKind::Symlink => "symlink",
        EntryKind::Deleted => "deleted",
        EntryKind::Device => "device",
        EntryKind::Fifo => "fifo",
        EntryKind::Socket => "socket",
    }
}

/// --list-objects: every indexed object of this store's own pack as
/// hash<TAB>tag<TAB>record_len. The tag is read out of each record's frame
/// in data.pack (AVD1 | payload_len u32 | tag_len u8 | tag | body | crc).
fn list_objects(store: &ObjectStore, root: &Path) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::FileExt as _;

    let entries = store.list_index_entries().map_err(|e| e.to_string())?;
    let pack = std::fs::File::open(root.join("data.pack"))
        .map_err(|e| format!("open data.pack: {e}"))?;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for (h, off, rlen) in &entries {
        let mut head = [0u8; 9];
        pack.read_at(&mut head, *off)
            .map_err(|e| format!("read record header at {off}: {e}"))?;
        if &head[..4] != b"AVD1" {
            return Err(format!("record at {off}: bad frame magic"));
        }
        let tag_len = head[8] as usize;
        let mut tag = vec![0u8; tag_len];
        pack.read_at(&mut tag, off + 9)
            .map_err(|e| format!("read record tag at {off}: {e}"))?;
        let tag = String::from_utf8_lossy(&tag);
        writeln!(out, "{}\t{}\t{}", hash_to_hex(h), tag, rlen)
            .map_err(|e| format!("write: {e}"))?;
    }
    out.flush().map_err(|e| format!("flush: {e}"))?;
    Ok(())
}

/// Rebuild the full path → entry map of the committed tree at `root`
/// (explicit-stack DFS, same walk as `rebuild_working_tree` but keeping the
/// per-tree hashes so --orphans and --list see identical state).
fn load_tree(store: &ObjectStore, root: &Hash) -> Result<BTreeMap<Vec<u8>, Entry>, String> {
    let mut out: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    let mut stack: Vec<(Hash, Vec<u8>)> = vec![(*root, b"/".to_vec())];
    while let Some((hash, prefix)) = stack.pop() {
        let body = store
            .read_tree(&hash)
            .map_err(|e| format!("read tree {}: {e}", hash_to_hex(&hash)))?;
        let entries = deserialize_tree_entries(&body)
            .map_err(|e| format!("corrupt tree object {}: {e}", hash_to_hex(&hash)))?;
        for (name, entry) in entries {
            let path: Vec<u8> = if prefix.as_slice() == b"/" {
                let mut p = b"/".to_vec();
                p.extend_from_slice(&name);
                p
            } else {
                let mut p = prefix.clone();
                p.push(b'/');
                p.extend_from_slice(&name);
                p
            };
            if entry.kind == EntryKind::Tree {
                stack.push((entry.hash, path.clone()));
            }
            out.insert(path, entry);
        }
    }
    Ok(out)
}

/// Payload size line field: blobs and symlinks with a materialized object
/// report their payload size; everything else `-`.
fn size_field(store: &ObjectStore, e: &Entry) -> String {
    match e.kind {
        EntryKind::Blob | EntryKind::Symlink if !e.hash.is_zero() => store
            .blob_payload_size(&e.hash)
            .map(|n| n.to_string())
            .unwrap_or_else(|_| "?".to_string()),
        _ => "-".to_string(),
    }
}

fn print_entry(store: &ObjectStore, path: &[u8], e: &Entry) {
    let attrs = e.attrs.map(|h| hash_to_hex(&h)).unwrap_or_else(|| "-".to_string());
    println!(
        "path={} kind={} size={} mode={:06o} uid={} gid={} hash={} attrs={}",
        String::from_utf8_lossy(path),
        kind_name(e.kind),
        size_field(store, e),
        e.mode,
        e.uid,
        e.gid,
        hash_to_hex(&e.hash),
        attrs,
    );
}

/// Orphaned objects: every object in the store minus the mark-walk closure
/// of ALL ref heads (same semantics as pack compaction: commits followed via
/// parent/tree links and trees via tree/attrs/blob hashes, then blob
/// manifests followed to their chunk records — a missing or corrupt object
/// fails closed).
fn orphans(store: &ObjectStore) -> Result<Vec<Hash>, String> {
    let refs = store.list_refs().map_err(|e| format!("list refs: {e}"))?;
    let mut marked: BTreeSet<Hash> = BTreeSet::new();
    let mut stack: Vec<Hash> = refs.iter().map(|(_, root)| *root).collect();
    for stored in store.list_merge_plans().map_err(|e| e.to_string())? {
        marked.insert(stored.object_hash);
        stack.push(stored.plan.base);
        stack.push(stored.plan.ours);
        stack.push(stored.plan.theirs);
        if let Some(tree) = stored.plan.tree {
            stack.push(tree);
        }
        if let Some(commit) = stored.plan.prepared_commit {
            stack.push(commit);
        }
        for conflict in &stored.plan.conflicts {
            if let Some(MergeResolution::Entry(entry)) = conflict.resolution {
                if entry.kind == EntryKind::Tree && !entry.hash.is_zero() {
                    stack.push(entry.hash);
                } else if !entry.hash.is_zero() {
                    marked.insert(entry.hash);
                }
                if let Some(attrs) = entry.attrs {
                    marked.insert(attrs);
                }
            }
        }
    }
    for stored in store.list_rebase_plans().map_err(|e| e.to_string())? {
        marked.insert(stored.object_hash);
        let plan = stored.plan;
        stack.extend([plan.merge.base, plan.merge.ours, plan.merge.theirs, plan.original_head, plan.onto]);
        stack.extend(plan.remaining);
        if let Some(tree) = plan.merge.tree {
            stack.push(tree);
        }
        if let Some(commit) = plan.merge.prepared_commit {
            stack.push(commit);
        }
        if let Some(commit) = plan.prepared_commit {
            stack.push(commit);
        }
        for conflict in plan.merge.conflicts {
            if let Some(MergeResolution::Entry(entry)) = conflict.resolution {
                if entry.kind == EntryKind::Tree && !entry.hash.is_zero() {
                    stack.push(entry.hash);
                } else if !entry.hash.is_zero() {
                    marked.insert(entry.hash);
                }
                if let Some(attrs) = entry.attrs {
                    marked.insert(attrs);
                }
            }
        }
    }
    let mut seen_versions: BTreeSet<Hash> = BTreeSet::new();
    while let Some(t) = stack.pop() {
        if !seen_versions.insert(t) {
            continue;
        }
        marked.insert(t);
        if store.object_tag(&t).map_err(|e| e.to_string())?.as_slice() == COMMIT_TAG {
            let commit = store.read_commit(&t).map_err(|e| e.to_string())?;
            stack.push(commit.tree);
            stack.extend(commit.parents);
            if let Some(state) = commit.agent_state_ref {
                marked.insert(state);
            }
            if let Some(runtime) = commit.runtime_snapshot_ref {
                marked.insert(runtime);
            }
            continue;
        }
        let body = store
            .read_tree(&t)
            .map_err(|e| format!("mark: read tree {}: {e}", hash_to_hex(&t)))?;
        let entries = deserialize_tree_entries(&body)
            .map_err(|e| format!("mark: corrupt tree object {}: {e}", hash_to_hex(&t)))?;
        for (_name, e) in entries {
            if let Some(ah) = e.attrs {
                if !ah.is_zero() {
                    marked.insert(ah);
                }
            }
            match e.kind {
                EntryKind::Tree => stack.push(e.hash),
                EntryKind::Deleted => {}
                _ => {
                    if !e.hash.is_zero() {
                        marked.insert(e.hash);
                    }
                }
            }
        }
    }
    // Phase 8.5: a marked blob stored as a manifest keeps its chunk records
    // live. Tolerant like size_field: an unreadable blob contributes no
    // chunks (its own hash stays marked regardless).
    let marked_snapshot: Vec<Hash> = marked.iter().copied().collect();
    for h in marked_snapshot {
        if let Ok(view) = store.open_blob(&h) {
            if let Some(chunks) = view.chunks {
                for ch in chunks {
                    marked.insert(ch);
                }
            }
        }
    }
    let mut out = Vec::new();
    store
        .for_each_object(&mut |h| {
            if !marked.contains(h) {
                out.push(*h);
            }
        })
        .map_err(|e| format!("enumerate objects: {e}"))?;
    Ok(out)
}

fn main() -> ExitCode {
    let mut store_root: Option<String> = None;
    let mut branch = "main".to_string();
    let mut list = false;
    let mut stat_path: Option<String> = None;
    let mut want_orphans = false;
    let mut want_objects = false;
    let mut root_hex: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--branch" => branch = args.next().unwrap_or_else(|| usage()),
            "--list" => list = true,
            "--stat" => stat_path = Some(args.next().unwrap_or_else(|| usage())),
            "--orphans" => want_orphans = true,
            "--list-objects" => want_objects = true,
            // Direct root-hash inspection (a checkpoint's committed root,
            // e.g.) — no ref needed.
            "--root" => root_hex = Some(args.next().unwrap_or_else(|| usage())),
            s if !s.starts_with('-') && store_root.is_none() => store_root = Some(s.to_string()),
            _ => usage(),
        }
    }
    let store_root = store_root.unwrap_or_else(|| usage());
    // No action flag defaults to --list (the tree is the primary view).
    if !list && stat_path.is_none() && !want_orphans && !want_objects {
        list = true;
    }

    // Read-only open: the store may be a live daemon's append target, and a
    // read-write open would recovery-truncate records appended after the
    // last fsync anchor, corrupting the store under the owner's feet.
    let store = match ObjectStore::new_pack_read_only(Path::new(&store_root)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("store_dump: open store '{}': {e}", store_root);
            return ExitCode::FAILURE;
        }
    };

    if want_objects {
        return match list_objects(&store, Path::new(&store_root)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("store_dump: --list-objects '{}': {e}", store_root);
                ExitCode::FAILURE
            }
        };
    }

    if list || stat_path.is_some() {
        let root = match &root_hex {
            Some(h) => match agentvfs::hash::hex_to_hash_strict(h) {
                Some(r) => r,
                None => {
                    eprintln!("store_dump: --root '{h}' is not a 64-hex hash");
                    return ExitCode::FAILURE;
                }
            },
            None => match store.read_ref(&branch) {
                Ok(Some(h)) => h,
                Ok(None) => {
                    eprintln!("store_dump: branch '{branch}' not found");
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    eprintln!("store_dump: read ref '{branch}': {e}");
                    return ExitCode::FAILURE;
                }
            },
        };
        let root = match store.tree_root_for_ref(&root) {
            Ok(root) => root,
            Err(e) => {
                eprintln!("store_dump: resolve ref target: {e}");
                return ExitCode::FAILURE;
            }
        };
        if let Some(h) = &root_hex {
            println!("root={h}");
        } else {
            println!("branch={} root={}", branch, hash_to_hex(&root));
        }
        let tree = match load_tree(&store, &root) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("store_dump: {e}");
                return ExitCode::FAILURE;
            }
        };
        if list {
            for (path, entry) in &tree {
                print_entry(&store, path, entry);
            }
            println!("entries={}", tree.len());
        }
        if let Some(p) = &stat_path {
            let normalized = if p.starts_with('/') {
                p.clone()
            } else {
                format!("/{p}")
            };
            let normalized = if normalized.len() > 1 && normalized.ends_with('/') {
                normalized.trim_end_matches('/').to_string()
            } else {
                normalized
            };
            match tree.get(normalized.as_bytes()) {
                Some(entry) => print_entry(&store, normalized.as_bytes(), entry),
                None => {
                    eprintln!("store_dump: no such path: {normalized}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    if want_orphans {
        match orphans(&store) {
            Ok(found) => {
                for h in &found {
                    println!("{}", hash_to_hex(h));
                }
                // Phase 8.5: orphan chunk records counted separately (Tier 2
                // chunk payloads after a crash pre-checkpoint, e.g.).
                let orphan_chunks = found
                    .iter()
                    .filter(|h| {
                        store
                            .object_tag(h)
                            .map(|t| t == b"chunk")
                            .unwrap_or(false)
                    })
                    .count();
                println!("orphans={}", found.len());
                println!("orphan_chunks={orphan_chunks}");
            }
            Err(e) => {
                eprintln!("store_dump: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    ExitCode::SUCCESS
}

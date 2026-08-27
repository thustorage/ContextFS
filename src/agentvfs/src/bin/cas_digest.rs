//! Rust cas-digest: same CLI and dump format as the C++ oracle
//! (src/cas/digest_main.cpp). --v1 byte-parity is Gate 1. --v2 selects the v2
//! write path (`ingest_v2` + `serialize_working_tree_v2`); the C++ has no v2
//! write path, so the Rust v2 output IS the reference (task 14).
use std::path::PathBuf;

use agentvfs::hash::{hash_to_hex, hex_to_hash_strict, Hash};
use agentvfs::ingest::{ingest_v1, ingest_v2};
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::{
    rebuild_working_tree, serialize_working_tree_v1, serialize_working_tree_v2,
};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

fn usage() -> ! {
    eprintln!(
        "usage: cas_digest [--v1|--v2] [--store DIR] [--apply OPS] <dir>\n       cas_digest --v1 --rebuild <hex> --store DIR --dump"
    );
    std::process::exit(2);
}

/// Consume one shell-like whitespace-delimited token and return the untouched
/// remainder.  This mirrors the `operator>>` calls in the C++ oracle while
/// leaving the post-path remainder intact for `write <path> <content...>`.
fn next_token(input: &str) -> (&str, &str) {
    let trimmed = input.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let end = trimmed
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    trimmed.split_at(end)
}

fn apply_ops(ops_path: &str, store: &ObjectStore, wt: &WorkingTree) {
    let text = std::fs::read_to_string(ops_path).expect("read ops file");
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (op, rest) = next_token(line);
        match op {
            "write" => {
                let (path, remainder) = next_token(rest);
                // C++ uses getline after extracting the path and removes one
                // leading ASCII space. Preserve any additional spaces in the
                // content verbatim (and preserve a leading tab, which C++ does
                // not strip).
                let content = remainder.strip_prefix(' ').unwrap_or(remainder);
                let h = store.write_blob(content.as_bytes()).expect("write_blob");
                wt.upsert(
                    path.as_bytes(),
                    Entry {
                        kind: EntryKind::Blob,
                        hash: h,
                        mode: 0o100644,
                        uid: 0,
                        gid: 0,
                        attrs: None,
                    },
                );
            }
            "remove" => {
                let (path, _) = next_token(rest);
                wt.remove(path.as_bytes());
            }
            "rename" => {
                // C++ reads `ss >> a >> b` (two whitespace-delimited tokens).
                let (a, rest) = next_token(rest);
                let (b, _) = next_token(rest);
                wt.rename_entry_with_store(store, a.as_bytes(), b.as_bytes())
                    .expect("rename_entry_with_store");
            }
            other => eprintln!("ignoring unknown op: {other}"),
        }
    }
}

/// Phase 23 (§5): make the digest self-describing re: identity mode — a
/// one-line store-mode header derived from the store's own `version` file
/// (layout + the compression and identity axes). It rides STDERR: the
/// conformance oracles diff this binary's STDOUT byte-exactly against the
/// C++ `cas-digest`, which prints no such line, so stdout must stay
/// untouched.
fn eprint_store_mode(store_root: &std::path::Path) {
    let version = std::fs::read(store_root.join("version"))
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_else(|_| "?".to_string());
    let (layout, compress, identity) = match version.as_str() {
        "1" => ("dir", "off", "v3"), // the dir backend has no v4 mode
        "2" | "6" => ("pack", "off", "v3"), // 6..9: p69 meta-compacted variants
        "3" | "7" => ("pack", "on", "v3"),
        "4" | "8" => ("pack", "off", "v4"),
        "5" | "9" => ("pack", "on", "v4"),
        _ => ("?", "?", "?"),
    };
    eprintln!(
        "cas-digest store mode: version={version} layout={layout} compress={compress} identity={identity}"
    );
}

fn dump(wt: &WorkingTree) {
    wt.for_each_including_deleted(&mut |path, e| {
        println!(
            "{:02x}{:02x}{:02x}{:02x} {} {:o} {}",
            e.hash.0[0],
            e.hash.0[1],
            e.hash.0[2],
            e.hash.0[3],
            e.kind as u8,
            e.mode,
            String::from_utf8_lossy(path)
        );
    });
}

fn main() {
    let mut store_dir: Option<PathBuf> = None;
    let mut ops: Option<String> = None;
    let mut rebuild_hex: Option<String> = None;
    let mut src: Option<String> = None;
    let mut dump_mode = false;
    // v2 opt-in. Default (no flag, or --v1) keeps the v1 write path so the
    // Gate 1 byte-parity oracle is untouched; --v2 selects ingest_v2 +
    // serialize_working_tree_v2.
    let mut v2 = false;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--v1" => {} // default; explicit for clarity / parity with the C++ CLI
            "--v2" => v2 = true,
            "--store" => store_dir = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--apply" => ops = Some(args.next().unwrap_or_else(|| usage())),
            "--rebuild" => rebuild_hex = Some(args.next().unwrap_or_else(|| usage())),
            "--dump" => dump_mode = true,
            s if !s.starts_with('-') => src = Some(s.to_string()),
            _ => usage(),
        }
    }
    let store_path = store_dir.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("cas-digest-rs-{}", std::process::id()))
    });
    let store = ObjectStore::new(&store_path);
    store.init_layout().expect("init_layout");
    eprint_store_mode(&store_path);
    let wt = WorkingTree::new();

    if let Some(hex) = rebuild_hex {
        let root: Hash = hex_to_hash_strict(&hex).unwrap_or_else(|| usage());
        rebuild_working_tree(&root, &store, &wt).expect("rebuild");
        dump(&wt);
        return;
    }
    let src = src.unwrap_or_else(|| usage());
    // --apply ops are a v1 test harness (they upsert raw Blob entries with no
    // attrs); a v2 ingest still runs first so the source tree is populated, but
    // ops stay v1-shaped. v2 determinism is asserted in lib tests, not here.
    if v2 {
        ingest_v2(std::path::Path::new(&src), &store, &wt).expect("ingest_v2");
    } else {
        ingest_v1(std::path::Path::new(&src), &store, &wt).expect("ingest_v1");
    }
    if let Some(ops) = ops {
        apply_ops(&ops, &store, &wt);
    }
    if dump_mode {
        dump(&wt);
        return;
    }
    let mut written = Vec::new();
    let root = if v2 {
        serialize_working_tree_v2(&wt, &store, &mut written, None).expect("serialize_v2")
    } else {
        serialize_working_tree_v1(&wt, &store, &mut written, None).expect("serialize_v1")
    };
    println!("{}", hash_to_hex(&root));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaced_write_content_matches_cpp_oracle_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let ops = tmp.path().join("ops");
        std::fs::write(&ops, "write /message hello  world\n").unwrap();
        let store_path = tmp.path().join("store");
        let store = ObjectStore::new(&store_path);
        store.init_layout().unwrap();
        let wt = WorkingTree::new();

        apply_ops(ops.to_str().unwrap(), &store, &wt);

        let entry = wt.lookup(b"/message").expect("write op entry");
        assert_eq!(store.read_blob(&entry.hash).unwrap(), b"hello  world");
    }

    #[test]
    fn next_token_preserves_cpp_remainder_rules() {
        let (op, rest) = next_token("  write   /p  hello world");
        assert_eq!(op, "write");
        let (path, remainder) = next_token(rest);
        assert_eq!(path, "/p");
        assert_eq!(
            remainder.strip_prefix(' ').unwrap_or(remainder),
            " hello world"
        );
    }
}

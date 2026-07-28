//! Rust cas-digest: same CLI and dump format as the C++ oracle
//! (src/cas/digest_main.cpp). --v1 byte-parity is Gate 1. --v2 selects the v2
//! write path (`ingest_v2` + `serialize_working_tree_v2`); the C++ has no v2
//! write path, so the Rust v2 output IS the reference (task 14).
use std::path::PathBuf;

use agentvfs::hash::{hash_to_hex, hex_to_hash_strict, Hash};
use agentvfs::ingest::{ingest_v1, ingest_v2};
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v1, serialize_working_tree_v2};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

fn usage() -> ! {
    eprintln!(
        "usage: cas_digest [--v1|--v2] [--store DIR] [--apply OPS] <dir>\n       cas_digest --v1 --rebuild <hex> --store DIR --dump"
    );
    std::process::exit(2);
}

fn apply_ops(ops_path: &str, store: &ObjectStore, wt: &WorkingTree) {
    let text = std::fs::read_to_string(ops_path).expect("read ops file");
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut it = line.splitn(4, ' ');
        match it.next().unwrap_or("") {
            "write" => {
                let path = it.next().unwrap_or("");
                let content = it.next().unwrap_or("");
                let h = store.write_blob(content.as_bytes()).expect("write_blob");
                wt.upsert(
                    path.as_bytes(),
                    Entry { kind: EntryKind::Blob, hash: h, mode: 0o100644,
                            uid: 0, gid: 0, attrs: None },
                );
            }
            "remove" => {
                let path = it.next().unwrap_or("");
                wt.remove(path.as_bytes());
            }
            "rename" => {
                // C++ reads `ss >> a >> b` (two whitespace-delimited tokens).
                // splitn(4) yields [op, src, dst, ...] so the two paths land in
                // distinct slots; re-splitting a single slot (as the literal
                // splitn(3) form did) collapses src into dst and renames to "".
                let a = it.next().unwrap_or("");
                let b = it.next().unwrap_or("");
                wt.rename_entry(a.as_bytes(), b.as_bytes());
            }
            other => eprintln!("ignoring unknown op: {other}"),
        }
    }
}

fn dump(wt: &WorkingTree) {
    wt.for_each_including_deleted(&mut |path, e| {
        println!(
            "{:02x}{:02x}{:02x}{:02x} {} {:o} {}",
            e.hash.0[0], e.hash.0[1], e.hash.0[2], e.hash.0[3],
            e.kind as u8, e.mode,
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

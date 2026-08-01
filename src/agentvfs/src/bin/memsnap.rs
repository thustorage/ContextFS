//! memsnap: Phase 9a CAS-shaped memory snapshots — split a QEMU migration
//! stream into content-addressed page chunks in a store's mem.pack, and
//! regenerate a valid stream from a manifest for stock QEMU `-incoming`.
//! Host-side orchestrator tool for the gate scripts; std-only argument
//! parsing (no clap), same discipline as store_dump.
//!
//! usage: memsnap split <vmstate> <store-root>
//!          -> prints the snapshot's manifest hash (hex) on stdout
//!        memsnap join [--light <lazy-block>] <manifest-hex> <store-root> <out-stream>
//!          -> writes the regenerated migration stream (--light: page-less,
//!             for the Phase 9b uffd-served restore)
//!        memsnap export <manifest-hex> <store-root> <out-file>
//!          -> writes the immutable fetch artifact (Phase 9.5)
//!        memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]
//!          -> range-fetches the snapshot's missing records from the
//!             artifact, prints FETCHED stats
//!        memsnap serve <lazy-block> <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> -- <qemu argv...>
//!          -> Phase 9b: spawn the child QEMU (we are its parent, so
//!             ptrace is permitted), inject a uffd MISSING registration
//!             into its pc.ram VMA, then serve faults from the CAS image;
//!             prints SERVED stats at child exit

use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agentvfs::hash::hex_to_hash_strict;
use agentvfs::memsnap::{
    export_artifact, fetch_snapshot, join_stream, join_stream_light, split_stream, CurlSource,
};
use agentvfs::memserve;
use agentvfs::pack_store::MemStore;

fn usage() -> ! {
    eprintln!(
        "usage: memsnap split <vmstate> <store-root>\n\
         \x20      memsnap join [--light] <manifest-hex> <store-root> <out-stream>\n\
         \x20      memsnap export <manifest-hex> <store-root> <out-file>\n\
         \x20      memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]\n\
         \x20      memsnap serve <manifest-hex> <store-root> --qmp <sock> --ready <file> -- <qemu argv...>"
    );
    std::process::exit(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }
    let result = match args[1].as_str() {
        "split" if args.len() == 4 => {
            let f = match std::fs::File::open(&args[2]) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("memsnap: open {}: {e}", args[2]);
                    return ExitCode::FAILURE;
                }
            };
            let mut r = BufReader::new(f);
            let root = Path::new(&args[3]);
            MemStore::open(root).and_then(|mut store| split_stream(&mut r, &mut store))
                .map(|h| {
                    println!("{h}");
                })
        }
        "join" if args.len() == 5 || (args.len() == 7 && args[2] == "--light") => {
            let (lazy, mhash, root, out_path) = if args.len() == 7 {
                (Some(args[3].as_bytes()), &args[4], &args[5], &args[6])
            } else {
                (None, &args[2], &args[3], &args[4])
            };
            let mhash = match hex_to_hash_strict(mhash) {
                Some(h) => h,
                None => {
                    eprintln!("memsnap: invalid manifest hash hex");
                    return ExitCode::FAILURE;
                }
            };
            let out = match std::fs::File::create(out_path) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("memsnap: create {out_path}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let mut w = BufWriter::new(out);
            MemStore::open(Path::new(root)).and_then(|store| {
                if let Some(lazy) = lazy {
                    join_stream_light(&store, &mhash, lazy, &mut w)
                } else {
                    join_stream(&store, &mhash, &mut w)
                }
            })
        }
        "export" if args.len() == 5 => {
            let mhash = match hex_to_hash_strict(&args[2]) {
                Some(h) => h,
                None => {
                    eprintln!("memsnap: invalid manifest hash hex");
                    return ExitCode::FAILURE;
                }
            };
            let out = match std::fs::File::create(&args[4]) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("memsnap: create {}: {e}", args[4]);
                    return ExitCode::FAILURE;
                }
            };
            let mut w = BufWriter::new(out);
            MemStore::open(Path::new(&args[3]))
                .and_then(|store| export_artifact(&store, &mhash, &mut w))
                .map(|total| {
                    println!("EXPORTED bytes={total}");
                })
        }
        "fetch" if args.len() == 5 || (args.len() == 7 && args[5] == "--proxy") => {
            let mhash = match hex_to_hash_strict(&args[2]) {
                Some(h) => h,
                None => {
                    eprintln!("memsnap: invalid manifest hash hex");
                    return ExitCode::FAILURE;
                }
            };
            let proxy = if args.len() == 7 {
                Some(args[6].clone())
            } else {
                None
            };
            let src = CurlSource {
                base: args[3].clone(),
                proxy,
            };
            MemStore::open(Path::new(&args[4]))
                .and_then(|mut store| fetch_snapshot(&mhash, "", &src, &mut store))
                .map(|stats| {
                    println!(
                        "FETCHED records={} present={} bytes={}",
                        stats.records_fetched, stats.already_present, stats.bytes_fetched
                    );
                })
        }
        "serve"
            if args.len() >= 14
                && args[5] == "--qmp"
                && args[7] == "--ready"
                && args[9] == "--stream"
                && args[11] == "--" =>
        {
            let lazy = args[2].as_bytes().to_vec();
            let mhash = match hex_to_hash_strict(&args[3]) {
                Some(h) => h,
                None => {
                    eprintln!("memsnap: invalid manifest hash hex");
                    return ExitCode::FAILURE;
                }
            };
            let qmp = PathBuf::from(&args[6]);
            let ready = PathBuf::from(&args[8]);
            let stream = PathBuf::from(&args[10]);
            let qemu_argv: Vec<String> = args[12..].to_vec();
            MemStore::open(Path::new(&args[4])).and_then(|store| {
                let m = memserve::load_manifest(&store, &mhash)?;
                let mut log = |line: &str| eprintln!("memsnap serve: {line}");
                memserve::serve_child(
                    &store, Path::new(&args[4]), &m, &lazy, &qmp, &stream, &ready, &qemu_argv, &mut log,
                )
            })
            .map(|stats| {
                println!(
                    "SERVED faults={} pages={} bytes={}",
                    stats.faults, stats.pages_served, stats.bytes_served
                );
            })
        }
        _ => usage(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("memsnap: {e}");
            ExitCode::FAILURE
        }
    }
}

//! memsnap: Phase 9a CAS-shaped memory snapshots — split a QEMU migration
//! stream into content-addressed page chunks in a store's mem.pack, and
//! regenerate a valid stream from a manifest for stock QEMU `-incoming`.
//! Host-side orchestrator tool for the gate scripts; std-only argument
//! parsing (no clap), same discipline as store_dump.
//!
//! usage: memsnap split <vmstate> <store-root>
//!          -> prints the snapshot's manifest hash (hex) on stdout
//!        memsnap join <manifest-hex> <store-root> <out-stream>
//!          -> writes the regenerated migration stream
//!        memsnap export <manifest-hex> <store-root> <out-file>
//!          -> writes the immutable fetch artifact (Phase 9.5)
//!        memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]
//!          -> range-fetches the snapshot's missing records from the
//!             artifact, prints FETCHED stats

use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::process::ExitCode;

use agentvfs::hash::hex_to_hash_strict;
use agentvfs::memsnap::{export_artifact, fetch_snapshot, join_stream, split_stream, CurlSource};
use agentvfs::pack_store::MemStore;

fn usage() -> ! {
    eprintln!(
        "usage: memsnap split <vmstate> <store-root>\n\
         \x20      memsnap join <manifest-hex> <store-root> <out-stream>\n\
         \x20      memsnap export <manifest-hex> <store-root> <out-file>\n\
         \x20      memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]"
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
        "join" if args.len() == 5 => {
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
                .and_then(|store| join_stream(&store, &mhash, &mut w))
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

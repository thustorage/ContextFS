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

use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::process::ExitCode;

use agentvfs::hash::hex_to_hash_strict;
use agentvfs::memsnap::{join_stream, split_stream};
use agentvfs::pack_store::MemStore;

fn usage() -> ! {
    eprintln!(
        "usage: memsnap split <vmstate> <store-root>\n\
         \x20      memsnap join <manifest-hex> <store-root> <out-stream>"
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

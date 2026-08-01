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
//!        memsnap serve <lazy-block> <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] -- <qemu argv...>
//!          -> Phase 9b: spawn the child QEMU (we are its parent, so
//!             ptrace is permitted), inject a uffd MISSING registration
//!             into its pc.ram VMA, then serve faults from the CAS image;
//!             prints SERVED stats at child exit. Phase 9.7: --fetch
//!             resolves local chunk misses against the remote export
//!             artifact (fetch-on-fault, coalesced --fetch-window
//!             records, content-verified, adopted into the store);
//!             prints FETCHED stats after SERVED

use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agentvfs::hash::hex_to_hash_strict;
use agentvfs::memsnap::{
    export_artifact, fetch_prefix, fetch_snapshot, join_stream, join_stream_light, split_stream,
    CurlSource,
};
use agentvfs::memserve;
use agentvfs::pack_store::MemStore;
use agentvfs::{CasError, Result};

fn usage() -> ! {
    eprintln!(
        "usage: memsnap split <vmstate> <store-root>\n\
         \x20      memsnap join [--light] <manifest-hex> <store-root> <out-stream>\n\
         \x20      memsnap export <manifest-hex> <store-root> <out-file>\n\
         \x20      memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]\n\
         \x20      memsnap serve <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] -- <qemu argv...>"
    );
    std::process::exit(2)
}

fn bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap serve: {what}"))
}

/// The Phase 9b/9.7 serve arm: split at `--`, walk the flag pairs in any
/// order (the gate9b invocation parses identically).
fn serve_cmd(args: &[String]) -> Result<()> {
    let dash = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| bad_usage("missing `--` before the qemu argv"))?;
    let head = &args[2..dash];
    let qemu_argv: Vec<String> = args[dash + 1..].to_vec();
    if head.len() < 3 || qemu_argv.is_empty() {
        return Err(bad_usage(
            "want <lazy-block> <manifest-hex> <store-root> + flags + `--` + qemu argv",
        ));
    }
    let lazy = head[0].as_bytes().to_vec();
    let Some(mhash) = hex_to_hash_strict(&head[1]) else {
        return Err(bad_usage("invalid manifest hash hex"));
    };
    let root = PathBuf::from(&head[2]);
    let (mut qmp, mut ready, mut stream) = (None, None, None);
    let (mut fetch, mut proxy) = (None, None);
    let mut window = 32usize;
    let mut i = 3;
    while i < head.len() {
        let val = |i: usize| -> Result<&String> {
            head.get(i + 1)
                .ok_or_else(|| bad_usage("flag missing its value"))
        };
        match head[i].as_str() {
            "--qmp" => {
                qmp = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--ready" => {
                ready = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--stream" => {
                stream = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--fetch" => {
                fetch = Some(val(i)?.clone());
                i += 2;
            }
            "--proxy" => {
                proxy = Some(val(i)?.clone());
                i += 2;
            }
            "--fetch-window" => {
                window = val(i)?
                    .parse()
                    .map_err(|_| bad_usage("--fetch-window: not a number"))?;
                i += 2;
            }
            other => return Err(bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let (qmp, ready, stream) = (
        qmp.ok_or_else(|| bad_usage("missing --qmp"))?,
        ready.ok_or_else(|| bad_usage("missing --ready"))?,
        stream.ok_or_else(|| bad_usage("missing --stream"))?,
    );

    let mut log = |line: &str| eprintln!("memsnap serve: {line}");
    let (m, chunks, fetch_stats) = if let Some(url) = fetch {
        let Some((base, name)) = url.rsplit_once('/') else {
            return Err(bad_usage("--fetch: artifact URL has no '/'"));
        };
        if name.is_empty() {
            return Err(bad_usage("--fetch: artifact URL ends in '/'"));
        }
        // A fresh target needs no preparation: a root that does not exist
        // at all is created as a pack-layout store (an existing root keeps
        // MemStore::open's layout guard).
        let root_path = Path::new(&root);
        if !root_path.exists() {
            std::fs::create_dir_all(root_path).map_err(CasError::Io)?;
            std::fs::write(root_path.join("version"), b"2\n").map_err(CasError::Io)?;
        }
        let mut store = MemStore::open(&root)?;
        let src = CurlSource {
            base: base.to_string(),
            proxy,
        };
        // Pre-warm: manifest + tail eagerly (the serve cannot map one
        // fault without the manifest); chunks lazily, on fault.
        let (m, header_len, pre) = fetch_prefix(&mhash, name, &src, &mut store)?;
        log(&format!(
            "pre-warm: manifest+tail (fetched {} present {} bytes {})",
            pre.records_fetched, pre.already_present, pre.bytes_fetched
        ));
        let stats = std::sync::Arc::new(memserve::ServeFetchStats::default());
        let chunks = memserve::shared_chunks(memserve::FetchingChunks::new(
            store,
            src,
            name.to_string(),
            &m,
            header_len,
            window,
            std::sync::Arc::clone(&stats),
            Box::new(|line: &str| eprintln!("memsnap serve: {line}")),
        ));
        (m, chunks, Some(stats))
    } else {
        if proxy.is_some() {
            return Err(bad_usage("--proxy requires --fetch"));
        }
        let store = MemStore::open(&root)?;
        let m = memserve::load_manifest(&store, &mhash)?;
        (m, memserve::shared_chunks(memserve::LocalChunks::new(store)), None)
    };
    let stats = memserve::serve_child(
        &m, &lazy, &qmp, &stream, &ready, &qemu_argv, chunks, &mut log,
    )?;
    println!(
        "SERVED faults={} pages={} bytes={}",
        stats.faults, stats.pages_served, stats.bytes_served
    );
    if let Some(fs) = fetch_stats {
        let (records, bytes, batches, retries) = fs.snapshot();
        println!("FETCHED records={records} bytes={bytes} batches={batches} retries={retries}");
    }
    Ok(())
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
        "serve" => serve_cmd(&args),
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

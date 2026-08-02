//! memsnap: Phase 9a CAS-shaped memory snapshots — split a QEMU migration
//! stream into content-addressed page chunks in a store's mem.pack, and
//! regenerate a valid stream from a manifest for stock QEMU `-incoming`.
//! Host-side orchestrator tool for the gate scripts; std-only argument
//! parsing (no clap), same discipline as store_dump.
//!
//! usage: memsnap split <vmstate> <store-root>
//!          -> prints the snapshot's manifest hash (hex) on stdout
//!        memsnap split --firecracker --mem-file <path> --vmstate <path> --store <dir> --fs-root <hex|none>
//!          -> Phase 9d: split a raw Firecracker mem file (headerless guest
//!             RAM) into the store; prints the manifest hash. --fs-root
//!             names the paired FS tree; 'none' records an explicit
//!             unpaired snapshot
//!        memsnap join [--light <lazy-block>] <manifest-hex> <store-root> <out-stream>
//!          -> writes the regenerated migration stream (--light: page-less,
//!             for the Phase 9b uffd-served restore)
//!        memsnap join --firecracker --manifest <hex> --store <dir> --out <path>
//!          -> Phase 9d: regenerate a byte-equivalent mem file (zero slots
//!             stay holes) for the stock File-backend restore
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
//!        memsnap serve --firecracker --manifest <hex> --store <dir> --sock <uds> --backend-sock <uds> [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N]
//!          -> Phase 9d: the two-uffd handler — accept Firecracker's uffd
//!             handshake on --sock and the vendored nydusd's cooperative
//!             registration on --backend-sock, poll both, serve guest-RAM
//!             faults from the CAS image (UFFDIO_COPY / UFFDIO_ZEROPAGE);
//!             prints SERVED_PEER per-stream stats and SERVED totals when
//!             every peer is gone (or after --count faults). Phase 9e:
//!             --fetch resolves local chunk misses against the remote
//!             export artifact (pre-warm manifest+tail, then fetch-on-fault,
//!             coalesced --fetch-window records, content-verified, adopted
//!             into the store — one fetch path shared by both streams);
//!             prints FETCHED stats after SERVED

use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agentvfs::hash::{hex_to_hash_strict, ZERO_HASH};
use agentvfs::memsnap::{
    export_artifact, fetch_prefix, fetch_snapshot, join_stream, join_stream_light, split_stream,
    CurlSource,
};
use agentvfs::memsnap_fc::{join_firecracker, split_firecracker};
use agentvfs::memserve;
use agentvfs::memserve_fc;
use agentvfs::pack_store::MemStore;
use agentvfs::{CasError, Result};

fn usage() -> ! {
    eprintln!(
        "usage: memsnap split <vmstate> <store-root>\n\
         \x20      memsnap split --firecracker --mem-file <path> --vmstate <path> --store <dir> --fs-root <hex|none>\n\
         \x20      memsnap join [--light] <manifest-hex> <store-root> <out-stream>\n\
         \x20      memsnap join --firecracker --manifest <hex> --store <dir> --out <path>\n\
         \x20      memsnap export <manifest-hex> <store-root> <out-file>\n\
         \x20      memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]\n\
         \x20      memsnap serve <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] -- <qemu argv...>\n\
         \x20      memsnap serve --firecracker --manifest <hex> --store <dir> --sock <uds> --backend-sock <uds> [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N]"
    );
    std::process::exit(2)
}

fn bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap serve: {what}"))
}

fn fc_bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap --firecracker: {what}"))
}

/// Phase 9d split: flag pairs in any order; --fs-root is required so an
/// unpaired snapshot is an explicit decision ('none'), never a default.
fn fc_split_cmd(args: &[String]) -> Result<()> {
    let (mut mem_file, mut vmstate, mut store, mut fs_root) = (None, None, None, None);
    let mut i = 3; // args[1] = "split", args[2] = "--firecracker"
    while i < args.len() {
        let val = |i: usize| -> Result<&String> {
            args.get(i + 1)
                .ok_or_else(|| fc_bad_usage("flag missing its value"))
        };
        match args[i].as_str() {
            "--mem-file" => {
                mem_file = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--vmstate" => {
                vmstate = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--store" => {
                store = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--fs-root" => {
                fs_root = Some(val(i)?.clone());
                i += 2;
            }
            other => return Err(fc_bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let (mem_file, vmstate, store) = (
        mem_file.ok_or_else(|| fc_bad_usage("missing --mem-file"))?,
        vmstate.ok_or_else(|| fc_bad_usage("missing --vmstate"))?,
        store.ok_or_else(|| fc_bad_usage("missing --store"))?,
    );
    let fs_root = match fs_root.as_deref() {
        None => {
            return Err(fc_bad_usage(
                "missing --fs-root (<hex>, or 'none' for an explicitly unpaired snapshot)",
            ))
        }
        Some("none") => ZERO_HASH,
        Some(hex) => hex_to_hash_strict(hex)
            .ok_or_else(|| fc_bad_usage("--fs-root: invalid hash hex"))?,
    };
    let f = std::fs::File::open(&mem_file)
        .map_err(|e| CasError::InvalidInput(format!("open {}: {e}", mem_file.display())))?;
    let mem_size = f.metadata().map_err(CasError::Io)?.len();
    let vmstate_bytes = std::fs::read(&vmstate)
        .map_err(|e| CasError::InvalidInput(format!("read {}: {e}", vmstate.display())))?;
    let mut r = BufReader::new(f);
    let mut store = MemStore::open(&store)?;
    let h = split_firecracker(&mut r, mem_size, &vmstate_bytes, fs_root, &mut store)?;
    println!("{h}");
    Ok(())
}

fn fc_join_cmd(args: &[String]) -> Result<()> {
    let (mut manifest, mut store, mut out) = (None, None, None);
    let mut i = 3; // args[1] = "join", args[2] = "--firecracker"
    while i < args.len() {
        let val = |i: usize| -> Result<&String> {
            args.get(i + 1)
                .ok_or_else(|| fc_bad_usage("flag missing its value"))
        };
        match args[i].as_str() {
            "--manifest" => {
                manifest = Some(val(i)?.clone());
                i += 2;
            }
            "--store" => {
                store = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--out" => {
                out = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            other => return Err(fc_bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let (manifest, store, out) = (
        manifest.ok_or_else(|| fc_bad_usage("missing --manifest"))?,
        store.ok_or_else(|| fc_bad_usage("missing --store"))?,
        out.ok_or_else(|| fc_bad_usage("missing --out"))?,
    );
    let mhash = hex_to_hash_strict(&manifest)
        .ok_or_else(|| fc_bad_usage("--manifest: invalid hash hex"))?;
    let out = std::fs::File::create(&out)
        .map_err(|e| CasError::InvalidInput(format!("create {}: {e}", out.display())))?;
    let store = MemStore::open(&store)?;
    join_firecracker(&store, &mhash, &out)
}

/// Phase 9d serve: `memsnap serve --firecracker` — the two-uffd handler.
/// Flag pairs in any order; --count/--once bound the serve for tests
/// (default: until every established stream's peer is gone). Phase 9e:
/// --fetch pre-warms manifest+tail from the remote export artifact, then
/// resolves every local chunk miss on fault through 9.7's fetching
/// resolver (one fetch path shared by the firecracker and backend
/// streams).
fn fc_serve_cmd(args: &[String]) -> Result<()> {
    let (mut manifest, mut store, mut sock, mut backend_sock) = (None, None, None, None);
    let (mut fetch, mut proxy) = (None, None);
    let mut window = 32usize;
    let mut count: Option<u64> = None;
    let mut i = 3; // args[1] = "serve", args[2] = "--firecracker"
    while i < args.len() {
        let val = |i: usize| -> Result<&String> {
            args.get(i + 1)
                .ok_or_else(|| fc_bad_usage("flag missing its value"))
        };
        match args[i].as_str() {
            "--manifest" => {
                manifest = Some(val(i)?.clone());
                i += 2;
            }
            "--store" => {
                store = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--sock" => {
                sock = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--backend-sock" => {
                backend_sock = Some(PathBuf::from(val(i)?));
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
                    .map_err(|_| fc_bad_usage("--fetch-window: not a number"))?;
                i += 2;
            }
            "--count" => {
                count = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--count: not a number"))?,
                );
                i += 2;
            }
            "--once" => {
                count = Some(1);
                i += 1;
            }
            other => return Err(fc_bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let (manifest, store, sock, backend_sock) = (
        manifest.ok_or_else(|| fc_bad_usage("missing --manifest"))?,
        store.ok_or_else(|| fc_bad_usage("missing --store"))?,
        sock.ok_or_else(|| fc_bad_usage("missing --sock"))?,
        backend_sock.ok_or_else(|| fc_bad_usage("missing --backend-sock"))?,
    );
    let mhash = hex_to_hash_strict(&manifest)
        .ok_or_else(|| fc_bad_usage("--manifest: invalid hash hex"))?;
    let mut log = |line: &str| eprintln!("memsnap serve: {line}");
    let (m, chunks, fetch_stats) = if let Some(url) = fetch {
        let Some((base, name)) = url.rsplit_once('/') else {
            return Err(fc_bad_usage("--fetch: artifact URL has no '/'"));
        };
        if name.is_empty() {
            return Err(fc_bad_usage("--fetch: artifact URL ends in '/'"));
        }
        // A fresh target needs no preparation: a root that does not exist
        // at all is created as a pack-layout store (an existing root keeps
        // MemStore::open's layout guard).
        if !store.exists() {
            std::fs::create_dir_all(&store).map_err(CasError::Io)?;
            std::fs::write(store.join("version"), b"2\n").map_err(CasError::Io)?;
        }
        let mut store = MemStore::open(&store)?;
        let src = CurlSource {
            base: base.to_string(),
            proxy,
        };
        // Pre-warm: manifest + tail eagerly (the serve cannot map one
        // fault without the manifest); chunks lazily, on fault.
        let (m, header_len, pre) = fetch_prefix(&mhash, name, &src, &mut store)?;
        if m.version != agentvfs::memsnap::MANIFEST_VERSION_FC {
            return Err(fc_bad_usage(
                "not a firecracker manifest (use plain memsnap serve for QEMU snapshots)",
            ));
        }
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
            return Err(fc_bad_usage("--proxy requires --fetch"));
        }
        let store = MemStore::open(&store)?;
        let m = memserve_fc::load_fc_manifest(&store, &mhash)?;
        (m, memserve::shared_chunks(memserve::LocalChunks::new(store)), None)
    };
    let stats = memserve_fc::serve_fc(
        &m,
        &sock,
        &backend_sock,
        chunks,
        count,
        &mut log,
    )?;
    for s in &stats.streams {
        println!(
            "SERVED_PEER role={} faults={} pages={} bytes={}",
            s.role, s.faults, s.pages_served, s.bytes_served
        );
    }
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
        "split" if args.len() > 2 && args[2] == "--firecracker" => fc_split_cmd(&args),
        "join" if args.len() > 2 && args[2] == "--firecracker" => fc_join_cmd(&args),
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
        "serve" if args.len() > 2 && args[2] == "--firecracker" => fc_serve_cmd(&args),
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

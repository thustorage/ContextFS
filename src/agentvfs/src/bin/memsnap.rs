//! memsnap: Phase 9a CAS-shaped memory snapshots — split a QEMU migration
//! stream into content-addressed page chunks in a store's mem.pack, and
//! regenerate a valid stream from a manifest for stock QEMU `-incoming`.
//! Host-side orchestrator tool for the gate scripts; std-only argument
//! parsing (no clap), same discipline as store_dump.
//!
//! usage: memsnap split [--hash-threads N] <vmstate> <store-root>
//!          -> prints the snapshot's manifest hash (hex) on stdout;
//!             <vmstate> of '-' reads the stream from stdin (Phase 11: the
//!             split overlaps capture when QEMU migrates straight into an
//!             exec: pipe); --hash-threads N sets the page-hash pool width
//!             (default: available_parallelism, capped at 8; 1 = the
//!             original sequential path). A file input advertising the
//!             mapped-ram capability is split by the fixed-offset codec
//!             (Phase 11 Design item 3); stdin is legacy streams only
//!        memsnap split --firecracker --mem-file <path> --vmstate <path> --store <dir> --fs-root <hex|none> [--hash-threads N]
//!          -> Phase 9d: split a raw Firecracker mem file (headerless guest
//!             RAM) into the store; prints the manifest hash. --fs-root
//!             names the paired FS tree; 'none' records an explicit
//!             unpaired snapshot
//!        memsnap join [--light <lazy-block>] [--format legacy|mapped-ram] <manifest-hex> <store-root> <out-stream>
//!          -> writes the regenerated migration stream (--light: page-less,
//!             for the Phase 9b uffd-served restore). Output format defaults
//!             to the manifest prefix's detected format (Phase 11: mapped-ram
//!             snapshots regenerate fixed-offset streams); --format forces
//!             the framing, but the prefix is emitted verbatim, so a
//!             contradicting format defers to the destination's capability
//!             settings
//!        memsnap join --firecracker --manifest <hex> --store <dir> --out <path>
//!          -> Phase 9d: regenerate a byte-equivalent mem file (zero slots
//!             stay holes) for the stock File-backend restore
//!        memsnap export <manifest-hex> <store-root> <out-file>
//!          -> writes the immutable fetch artifact (Phase 9.5)
//!        memsnap export-thint <thint-hex> <store-root> <out-file>
//!          -> writes a touched-set (thint) record in its wire form (Phase
//!             11: the orchestrator moves it to the fetch origin as a plain
//!             file; a serve on a fresh store adopts it via --hints-file)
//!        memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]
//!          -> range-fetches the snapshot's missing records from the
//!             artifact, prints FETCHED stats
//!        memsnap serve <lazy-block> <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault] -- <qemu argv...>
//!          -> Phase 9b: spawn the child QEMU (we are its parent, so
//!             ptrace is permitted), inject a uffd MISSING registration
//!             into its pc.ram VMA, then serve faults from the CAS image;
//!             prints SERVED stats at child exit. Phase 9.7: --fetch
//!             resolves local chunk misses against the remote export
//!             artifact (fetch-on-fault, coalesced --fetch-window
//!             records, content-verified, adopted into the store);
//!             prints FETCHED stats after SERVED. Phase 11: --readahead N
//!             caps the fill extent in pages (default 32; 0 = one page per
//!             fault); every COPY-served slot is recorded and written as a
//!             thint record at exit (TOUCHED <hex>); --hints <hex>
//!             prefetches a prior serve's thint record (hard error if it
//!             names another manifest) and --prefault also copies the
//!             hinted slots into guest RAM once serving is ready.
//!             --hints-file <path> adopts the thint record from its
//!             exported wire form first (memsnap export-thint) — the
//!             cross-host path, where the fresh target store has never
//!             seen the record
//!        memsnap serve --firecracker --manifest <hex> --store <dir> --sock <uds> --backend-sock <uds> [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault]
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
//!             prints FETCHED stats after SERVED. Phase 11: --readahead /
//!             --hints / --prefault as above (prefault starts when the
//!             firecracker handshake lands — registration just went live);
//!             the thint record (TOUCHED <hex>) is written when the serve
//!             returns

use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agentvfs::hash::{hex_to_hash_strict, Hash, ZERO_HASH};
use agentvfs::memsnap::{
    adopt_thint_record, decode_manifest, default_hash_threads, export_artifact, export_thint_record,
    fetch_prefix, fetch_snapshot, join_stream, join_stream_light, load_thint, split_stream_with,
    CurlSource, Manifest, Thint, MMAN_TAG,
};
use agentvfs::memsnap_fc::{join_firecracker, split_firecracker_with};
use agentvfs::memsnap_mapped::{
    join_mapped, join_mapped_light, prefix_has_mapped_ram, sniff_config, split_mapped,
};
use agentvfs::memserve;
use agentvfs::memserve_fc;
use agentvfs::pack_store::MemStore;
use agentvfs::{CasError, Result};

fn usage() -> ! {
    eprintln!(
        "usage: memsnap split [--hash-threads N] <vmstate> <store-root> ('-' = stdin, legacy streams only)\n\
         \x20      memsnap split --firecracker --mem-file <path> --vmstate <path> --store <dir> --fs-root <hex|none> [--hash-threads N]\n\
         \x20      memsnap join [--light <lazy-block>] [--format legacy|mapped-ram] <manifest-hex> <store-root> <out-stream>\n\
         \x20      memsnap join --firecracker --manifest <hex> --store <dir> --out <path>\n\
         \x20      memsnap export <manifest-hex> <store-root> <out-file>\n\
         \x20      memsnap export-thint <thint-hex> <store-root> <out-file>\n\
         \x20      memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]\n\
         \x20      memsnap serve <lazy-block> <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault] -- <qemu argv...>\n\
         \x20      memsnap serve --firecracker --manifest <hex> --store <dir> --sock <uds> --backend-sock <uds> [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault]"
    );
    std::process::exit(2)
}

fn bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap serve: {what}"))
}

fn fc_bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap --firecracker: {what}"))
}

/// Load + validate the serve's hints against the manifest being served.
/// `--hints <hex>` names a record already in the store; `--hints-file
/// <path>` adopts the record's exported wire form first (`memsnap
/// export-thint`) — the cross-host path, where a fresh target store has
/// never seen the record. `load_thint` hard-errors on a manifest mismatch
/// either way (a wrong hint set would prefetch the wrong pages).
fn load_serve_hints(
    store: &mut MemStore,
    hints: Option<&str>,
    hints_file: Option<&std::path::Path>,
    mhash: &Hash,
    m: &Manifest,
) -> Result<Option<Thint>> {
    let h = match (hints, hints_file) {
        (None, None) => return Ok(None),
        (Some(hex), None) => hex_to_hash_strict(hex).ok_or_else(|| {
            CasError::InvalidInput("memsnap serve: --hints: invalid hash hex".into())
        })?,
        (None, Some(path)) => {
            let bytes = std::fs::read(path).map_err(|e| {
                CasError::InvalidInput(format!("memsnap serve: --hints-file {}: {e}", path.display()))
            })?;
            adopt_thint_record(store, &bytes)?
        }
        (Some(_), Some(_)) => {
            return Err(CasError::InvalidInput(
                "memsnap serve: --hints and --hints-file are mutually exclusive".into(),
            ));
        }
    };
    Ok(Some(load_thint(store, &h, mhash, m)?))
}

/// Map a validated thint record to (manifest block index, bitmap) pairs —
/// load_thint already pinned every block name to this manifest.
fn thint_pairs(m: &Manifest, t: &Thint) -> Vec<(usize, Vec<u8>)> {
    t.blocks
        .iter()
        .map(|tb| {
            let idx = m
                .blocks
                .iter()
                .position(|b| b.name == tb.name)
                .expect("load_thint validated the block names");
            (idx, tb.bitmap.clone())
        })
        .collect()
}

/// Phase 9d split: flag pairs in any order; --fs-root is required so an
/// unpaired snapshot is an explicit decision ('none'), never a default.
fn fc_split_cmd(args: &[String]) -> Result<()> {
    let (mut mem_file, mut vmstate, mut store, mut fs_root) = (None, None, None, None);
    let mut threads = default_hash_threads();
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
            "--hash-threads" => {
                threads = val(i)?
                    .parse()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| fc_bad_usage("--hash-threads: not a number >= 1"))?;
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
    let h = split_firecracker_with(&mut r, mem_size, &vmstate_bytes, fs_root, &mut store, threads)?;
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
    let mut readahead = 32usize;
    let mut hints_hex: Option<String> = None;
    let mut hints_file: Option<PathBuf> = None;
    let mut prefault = false;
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
            "--readahead" => {
                readahead = val(i)?
                    .parse()
                    .map_err(|_| fc_bad_usage("--readahead: not a number"))?;
                i += 2;
            }
            "--hints" => {
                hints_hex = Some(val(i)?.clone());
                i += 2;
            }
            "--hints-file" => {
                hints_file = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--prefault" => {
                prefault = true;
                i += 1;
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
    if prefault && hints_hex.is_none() && hints_file.is_none() {
        return Err(fc_bad_usage("--prefault requires --hints or --hints-file"));
    }
    let mhash = hex_to_hash_strict(&manifest)
        .ok_or_else(|| fc_bad_usage("--manifest: invalid hash hex"))?;
    let mut log = |line: &str| eprintln!("memsnap serve: {line}");
    let (m, chunks, fetch_stats, hints) = if let Some(url) = fetch {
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
        let hints = load_serve_hints(&mut store, hints_hex.as_deref(), hints_file.as_deref(), &mhash, &m)?;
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
        (m, chunks, Some(stats), hints)
    } else {
        if proxy.is_some() {
            return Err(fc_bad_usage("--proxy requires --fetch"));
        }
        let mut store = MemStore::open(&store)?;
        let m = memserve_fc::load_fc_manifest(&store, &mhash)?;
        let hints = load_serve_hints(&mut store, hints_hex.as_deref(), hints_file.as_deref(), &mhash, &m)?;
        (m, memserve::shared_chunks(memserve::LocalChunks::new(store)), None, hints)
    };
    // Phase 11: the touched-set recorder (written as the thint record when
    // the serve returns) and, with --hints, the prefetch thread — store
    // warming rides the two-uffd serve; the prefault half starts inside
    // serve_fc_full when the firecracker handshake lands.
    let touched = std::sync::Arc::new(std::sync::Mutex::new(memserve::TouchedSet::new(&m)));
    if let Some(t) = &hints {
        let pf_chunks = std::sync::Arc::clone(&chunks);
        let pf_m = m.clone();
        let pf_pairs = thint_pairs(&m, t);
        std::thread::spawn(move || {
            let mut plog = |line: &str| eprintln!("memsnap serve: {line}");
            for (bi, bitmap) in &pf_pairs {
                if let Err(e) = memserve::prefetch_hints(&pf_chunks, &pf_m.blocks[*bi], bitmap, &mut plog)
                {
                    // A hint is an optimization: the fault path re-hits any
                    // real failure loudly, so a stopped prefetch just logs.
                    plog(&format!("hint prefetch stopped: {e}"));
                    return;
                }
            }
            plog("hint prefetch done");
        });
    }
    let opts = memserve_fc::FcServeOpts {
        readahead,
        touched: Some(std::sync::Arc::clone(&touched)),
        prefault: if prefault {
            hints.as_ref().map(|t| thint_pairs(&m, t))
        } else {
            None
        },
    };
    let stats = memserve_fc::serve_fc_full(
        &m,
        &sock,
        &backend_sock,
        std::sync::Arc::clone(&chunks),
        count,
        &opts,
        &mut log,
    )?;
    for s in &stats.streams {
        println!(
            "SERVED_PEER role={} faults={} pages={} bytes={} extents={}",
            s.role, s.faults, s.pages_served, s.bytes_served, s.extents_served
        );
    }
    println!(
        "SERVED faults={} pages={} bytes={} extents={}",
        stats.faults, stats.pages_served, stats.bytes_served, stats.extents_served
    );
    let th = {
        let t = touched.lock().unwrap();
        memserve::write_thint(&chunks, &m, &mhash, &t)?
    };
    println!("TOUCHED {th}");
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
    let mut readahead = 32usize;
    let mut hints_hex: Option<String> = None;
    let mut hints_file: Option<PathBuf> = None;
    let mut prefault = false;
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
            "--readahead" => {
                readahead = val(i)?
                    .parse()
                    .map_err(|_| bad_usage("--readahead: not a number"))?;
                i += 2;
            }
            "--hints" => {
                hints_hex = Some(val(i)?.clone());
                i += 2;
            }
            "--hints-file" => {
                hints_file = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--prefault" => {
                prefault = true;
                i += 1;
            }
            other => return Err(bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let (qmp, ready, stream) = (
        qmp.ok_or_else(|| bad_usage("missing --qmp"))?,
        ready.ok_or_else(|| bad_usage("missing --ready"))?,
        stream.ok_or_else(|| bad_usage("missing --stream"))?,
    );
    if prefault && hints_hex.is_none() && hints_file.is_none() {
        return Err(bad_usage("--prefault requires --hints or --hints-file"));
    }

    let mut log = |line: &str| eprintln!("memsnap serve: {line}");
    let (m, chunks, fetch_stats, hints) = if let Some(url) = fetch {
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
        let hints = load_serve_hints(&mut store, hints_hex.as_deref(), hints_file.as_deref(), &mhash, &m)?;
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
        (m, chunks, Some(stats), hints)
    } else {
        if proxy.is_some() {
            return Err(bad_usage("--proxy requires --fetch"));
        }
        let mut store = MemStore::open(&root)?;
        let m = memserve::load_manifest(&store, &mhash)?;
        let hints = load_serve_hints(&mut store, hints_hex.as_deref(), hints_file.as_deref(), &mhash, &m)?;
        (m, memserve::shared_chunks(memserve::LocalChunks::new(store)), None, hints)
    };
    let opts = memserve::ServeChildOpts {
        readahead,
        hints,
        prefault,
    };
    let outcome = memserve::serve_child(
        &m,
        &lazy,
        &qmp,
        &stream,
        &ready,
        &qemu_argv,
        std::sync::Arc::clone(&chunks),
        &opts,
        &mut log,
    )?;
    println!(
        "SERVED faults={} pages={} bytes={} extents={}",
        outcome.stats.faults, outcome.stats.pages_served, outcome.stats.bytes_served,
        outcome.stats.extents_served
    );
    let th = memserve::write_thint(&chunks, &m, &mhash, &outcome.touched)?;
    println!("TOUCHED {th}");
    if let Some(fs) = fetch_stats {
        let (records, bytes, batches, retries) = fs.snapshot();
        println!("FETCHED records={records} bytes={bytes} batches={batches} retries={retries}");
    }
    Ok(())
}

/// The QEMU split: `memsnap split [--hash-threads N] <vmstate> <store-root>`.
/// `<vmstate>` of `-` reads the stream from stdin — a blocking source whose
/// short reads the parser's read_exact loops over (Phase 11: the split
/// overlaps capture when QEMU migrates straight into an exec: pipe).
/// Phase 11 Design item 3: a file input is sniffed for the mapped-ram
/// capability (the configuration record's capability list) and dispatched
/// to the fixed-offset codec; stdin stays legacy-only — mapped-ram pages
/// sit at fixed file offsets, so its split needs pread on a seekable file
/// (QEMU itself restricts the capability to file: URIs).
fn split_cmd(args: &[String]) -> Result<()> {
    let mut threads = default_hash_threads();
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 2; // args[1] = "split"
    while i < args.len() {
        match args[i].as_str() {
            "--hash-threads" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| CasError::InvalidInput("memsnap split: flag missing its value".into()))?;
                threads = v
                    .parse()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| CasError::InvalidInput("memsnap split: --hash-threads wants a number >= 1".into()))?;
                i += 2;
            }
            other => {
                positional.push(other);
                i += 1;
            }
        }
    }
    let [vmstate, root] = positional.as_slice() else {
        usage();
    };
    let mut store = MemStore::open(Path::new(root))?;
    let h = if *vmstate == "-" {
        let stdin = std::io::stdin();
        let mut r = BufReader::new(stdin.lock());
        let probe = sniff_config(&mut r)?;
        if probe.mapped_ram {
            // Loud, not a misparse: the legacy parser would otherwise trip
            // over MappedRamHeader bytes with a confusing record error.
            return Err(CasError::InvalidInput(
                "memsnap split: the stream lists the mapped-ram capability — its pages \
                 sit at fixed file offsets, so split needs a seekable file: \
                 'memsnap split <vmstate> <store-root>' (stdin is legacy streams only)"
                    .into(),
            ));
        }
        // Re-chain the probed bytes so the legacy parser re-reads them from
        // byte 0 (raw holds everything the sniff consumed, including a
        // partial field at a truncation point).
        let mut head = probe.raw;
        if let Some(t) = probe.next {
            head.push(t);
        }
        let mut chained = std::io::Cursor::new(head).chain(r);
        split_stream_with(&mut chained, &mut store, threads)?
    } else {
        let f = std::fs::File::open(vmstate)
            .map_err(|e| CasError::InvalidInput(format!("open {vmstate}: {e}")))?;
        let mapped = {
            let mut fr = &f;
            let probe = sniff_config(&mut fr)?;
            fr.seek(SeekFrom::Start(0)).map_err(CasError::Io)?;
            probe.mapped_ram
        };
        if mapped {
            split_mapped(&f, &mut store, threads)?
        } else {
            // Malformed config sniff or a plain legacy stream: the strict
            // legacy parser owns the canonical error either way.
            let mut r = BufReader::new(f);
            split_stream_with(&mut r, &mut store, threads)?
        }
    };
    println!("{h}");
    Ok(())
}

/// The `--format` override's parsed value (join output framing).
enum OutFormat {
    Legacy,
    Mapped,
}

fn parse_join_format(v: &str) -> Result<OutFormat> {
    match v {
        "legacy" => Ok(OutFormat::Legacy),
        "mapped-ram" => Ok(OutFormat::Mapped),
        other => Err(CasError::InvalidInput(format!(
            "memsnap join: --format wants legacy|mapped-ram, got '{other}'"
        ))),
    }
}

/// The QEMU join: `memsnap join [--light <lazy-block>] [--format legacy|mapped-ram]
/// <manifest-hex> <store-root> <out-stream>`. The default output format
/// follows the manifest prefix's capability list (Phase 11: a mapped-ram
/// snapshot regenerates a mapped-ram stream). --format forces the framing,
/// but the prefix — the configuration record, capability list included — is
/// always emitted verbatim, so a format that contradicts the prefix shifts
/// capability validation to the destination's migration settings (QEMU
/// checks the received list against its own, savevm.c:346-405); auto is the
/// sane path.
fn join_cmd(args: &[String]) -> Result<()> {
    let mut lazy: Option<Vec<u8>> = None;
    let mut format: Option<OutFormat> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 2; // args[1] = "join"
    while i < args.len() {
        let a = args[i].as_str();
        let val = |i: usize| -> Result<&String> {
            args.get(i + 1)
                .ok_or_else(|| CasError::InvalidInput("memsnap join: flag missing its value".into()))
        };
        match a {
            "--light" => {
                lazy = Some(val(i)?.as_bytes().to_vec());
                i += 2;
            }
            "--format" => {
                format = Some(parse_join_format(val(i)?)?);
                i += 2;
            }
            _ if a.starts_with("--format=") => {
                format = Some(parse_join_format(&a["--format=".len()..])?);
                i += 1;
            }
            _ if a.starts_with("--") => {
                return Err(CasError::InvalidInput(format!(
                    "memsnap join: unknown flag '{a}'"
                )));
            }
            _ => {
                positional.push(a);
                i += 1;
            }
        }
    }
    let [mhash, root, out_path] = positional.as_slice() else {
        usage();
    };
    let mhash = hex_to_hash_strict(mhash)
        .ok_or_else(|| CasError::InvalidInput("memsnap join: invalid manifest hash hex".into()))?;
    let out = std::fs::File::create(out_path)
        .map_err(|e| CasError::InvalidInput(format!("create {out_path}: {e}")))?;
    let store = MemStore::open(Path::new(root))?;
    let format = match format {
        Some(f) => f,
        None => {
            let mbody = store.read_record(MMAN_TAG, &mhash)?;
            let m = decode_manifest(&mbody)?;
            if prefix_has_mapped_ram(&m.prefix) {
                OutFormat::Mapped
            } else {
                OutFormat::Legacy
            }
        }
    };
    match (format, lazy) {
        (OutFormat::Mapped, None) => join_mapped(&store, &mhash, &out),
        (OutFormat::Mapped, Some(l)) => join_mapped_light(&store, &mhash, &l, &out),
        (OutFormat::Legacy, lazy) => {
            let mut w = BufWriter::new(out);
            match lazy {
                None => join_stream(&store, &mhash, &mut w),
                Some(l) => join_stream_light(&store, &mhash, &l, &mut w),
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }
    let result = match args[1].as_str() {
        "split" if args.len() > 2 && args[2] == "--firecracker" => fc_split_cmd(&args),
        "join" if args.len() > 2 && args[2] == "--firecracker" => fc_join_cmd(&args),
        "split" => split_cmd(&args),
        "join" => join_cmd(&args),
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
        "export-thint" if args.len() == 5 => {
            let thint = match hex_to_hash_strict(&args[2]) {
                Some(h) => h,
                None => {
                    eprintln!("memsnap: invalid thint hash hex");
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
                .and_then(|store| export_thint_record(&store, &thint, &mut w))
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

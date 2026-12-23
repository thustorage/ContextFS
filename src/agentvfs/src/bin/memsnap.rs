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
//!        memsnap split --firecracker (--mem-file <path> | --live --pid <fc-pid> --memfd-fd <n> --mem-size <bytes> [--maps-fd <n>]) --vmstate <path> --store <dir> --fs-root <hex|none> [--hash-threads N] [--incremental [--parent-manifest <hex>]]
//!          -> Phase 9d: split a raw Firecracker mem file (headerless guest
//!             RAM) into the store; prints the manifest hash. --fs-root
//!             names the paired FS tree; 'none' records an explicit
//!             unpaired snapshot. --incremental treats the mem file as a
//!             Diff snapshot (track_dirty_pages): only present extents
//!             (SEEK_DATA) are hashed, hole slots inherit their chunk from
//!             --parent-manifest's snapshot — a complete manifest, equal to
//!             a full split of the merged memory contents; without a parent
//!             the split degenerates to a full one (holes are zero pages).
//!             --live (p46/Leg-2) reads guest RAM straight from a paused
//!             FC process's guest_mem memfd instead of a mem file: the fd
//!             arrives inherited (--memfd-fd; the adapter brokered it via
//!             pidfd_open/pidfd_getfd — siblings cannot, under yama=1),
//!             --maps-fd optionally supplies the same identity-bound
//!             /proc/<fc-pid>/maps text inherited from the ancestor
//!             (otherwise --pid's /proc maps are read), --mem-size the
//!             guest RAM size; present =
//!             mincore on this split's own RO mapping. --mem-file is not
//!             given in this mode (the memfd is the page source).
//!             --dirty-bitmap <path> (live+incremental only, no parentless
//!             full form) replaces the mincore census with the vendored
//!             FC's GET /vm/guest-dirty-log body — the adapter fetched it
//!             in the same pause — as the present set: the true-dirty
//!             contract for vCPU-written pages. CAVEAT (measured
//!             2026-08-25): KVM's log does not see host-side writes into
//!             guest RAM (vhost-user/DAX backend, vring updates), so a
//!             dirty-restricted split can restore stale pages on this
//!             stack — the module doc on memsnap_fc has the terms; a
//!             lineage that restores must union another dirty source or
//!             keep the mincore census
//!        memsnap prefault-plan --firecracker --pid <fc-pid> --memfd-fd <n> --mem-size <bytes> [--maps-fd <n>] [--pagemap-fd <n>] [--smaps-fd <n>] [--parent-manifest <hex> --store <dir>]
//!          -> Phase 56: the pre-fault census over a PAUSED FC process —
//!             the safe pre-fault set for the stale-safe live split:
//!             mincore-absent ∩ pagemap-bit-62-swapped (pages the split
//!             would miss that hold real guest dirt in swap), translated
//!             memfd-offset→GPA (the 3–4 GiB MMIO32 hole skipped) and
//!             coalesced. Prints EXACTLY {"ranges":[{"gpa":<int>,
//!             "size":<int>},...]} on stdout (empty set = {"ranges":[]});
//!             diagnostics on stderr only. --memfd-fd/--mem-size are the
//!             live split's broker flags (the adapter pidfd-brokered the
//!             memfd); --pagemap-fd <n> is the same brokering for
//!             /proc/<fc-pid>/pagemap — required when memsnap runs as a
//!             sibling of FC (yama=1 denies it PTRACE_MODE_READ; the
//!             adapter, FC's ancestor, can). The size gate
//!             AGENTVFS_PREFAULT_MAX_MIB (default 256) is a loud nonzero
//!             exit when exceeded, never a silent empty plan; a parentless
//!             live split has nothing to inherit and needs no plan at all.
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
//!        memsnap extract-tail <manifest-hex> <store-root> <out-file>
//!          -> writes the manifest's tail payload (Phase 29: for a
//!             Firecracker snapshot the vmstate file verbatim, so a
//!             cross-host child regenerates it from its fetched store
//!             alone; for a QEMU snapshot the post-RAM stream tail)
//!        memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]
//!          -> range-fetches the snapshot's missing records from the
//!             artifact, prints FETCHED stats
//!        memsnap serve <lazy-block> <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault] [--prefetch-min-run N] [--prefetch-all] -- <qemu argv...>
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
//!             seen the record. Phase 12: --prefetch-min-run N floors the
//!             prefetch GET span in records (default 1019 × 4126 B > 4 MiB
//!             — the dfdaemon scheduler engages only past 4 MiB). Spans
//!             extend over every consecutive missing record to the artifact
//!             end even at N=1 (Gate 12 finding: on a fresh store the warm
//!             volume is a superset of Phase 11's per-slot walk, not its
//!             equal); the hinted prefetch is default-on and logs PREFETCH
//!             spans=... adopted=... bytes=... fetched=... when done;
//!             WITHOUT hints the unconditional artifact-order warm is
//!             opt-in via --prefetch-all (default off: no prefetch work
//!             at all, the exact Phase-11 behavior)
//!        memsnap serve --pool <ctl-sock> --ram-size-mib <N> --qmp <sock> --ready <file> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--prefetch-min-run N] [--prefetch-all] -- <qemu argv...>
//!          -> Phase 12 (Track C): a one-shot warm-pool slot. Runs the
//!             snapshot-free prefix (spawn QEMU → VMA wait → inject uffd →
//!             dup), then binds <ctl-sock> — a completed connect(2) on it
//!             is the pool manager's slot-ready signal — and blocks for
//!             ONE newline-terminated JSON assign line carrying the
//!             snapshot-pinned inputs the direct arm takes on its command
//!             line: {"manifest":"<hex>","store":"<path>",
//!             "light_stream":"<path>","lazy_block":"<name>",
//!             "fetch":null|"<url>","proxy":null|"<url>",
//!             "hints":null|"<hex>","hints_file":null|"<path>",
//!             "prefault":false} (assign fetch/proxy override the slot's
//!             CLI --fetch/--proxy defaults; --stream/--hints/--hints-file/
//!             --prefault are assign fields, not CLI flags, here;
//!             --prefetch-min-run/--prefetch-all stay slot-wide CLI knobs —
//!             the no-hints warm is opt-in, default off, as in the direct
//!             arm). The manifest's lazy block must have used_length ==
//!             --ram-size-mib (the slot/snapshot shape pin). Replies one
//!             JSON line: {"ok":true,"ready":"<ready-file>"} right after
//!             the ready file, or {"ok":false,"error":"..."} on a loud
//!             failure (the child is killed, the process exits nonzero).
//!             One-shot: at child exit the slot writes the thint and
//!             prints SERVED/TOUCHED(/FETCHED) as the direct arm — a pool
//!             that wants no thint write drains slots with SIGTERM (spec
//!             Design 11/12)
//!        memsnap serve --firecracker --manifest <hex> --store <dir> (--sock <uds> --backend-sock <uds>)... [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault] [--prefetch-min-run N] [--prefetch-all]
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
//!             returns. Phase 12: --prefetch-min-run / --prefetch-all as
//!             above (hinted prefetch default-on; the no-hints
//!             unconditional warm opt-in). p119 FAMILY: --sock and
//!             --backend-sock REPEAT (one pair per child, zipped by
//!             position; exactly one of each = the single-pair shape) to
//!             serve a whole fork family from ONE process — one manifest,
//!             one shared chunk source, 2N listeners (pair order = child
//!             order); eager --manifest only (a pool slot serves one
//!             child) and the threaded serve only. Exit prints, per
//!             stream, SERVED_PEER ... child={i} (family mode only) plus
//!             one SERVED_CHILD child={i} faults=... rollup per child —
//!             the fork harness's per-child served_bytes source
//!        memsnap serve --firecracker --assign-sock <uds> --store <dir> --sock <uds> --backend-sock <uds> [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--prefetch-min-run N] [--prefetch-all]
//!          -> Phase 12 (Track C, Design 9): a one-shot FC warm-pool slot —
//!             the Phase 9d serve with the manifest deferred. Binds --sock,
//!             --backend-sock, then --assign-sock (a completed connect(2) on
//!             it is the pool manager's slot-ready signal; the FIRST
//!             connection is the assign channel) and blocks for ONE
//!             newline-terminated JSON assign line {"manifest":"<hex>",
//!             "hints":null|"<hex>","hints_file":null|"<path>",
//!             "prefault":false} — the snapshot-pinned inputs the eager arm
//!             takes as --manifest/--hints/--hints-file/--prefault (those
//!             four are assign fields here, not CLI flags). Validation is
//!             loud — manifest hex, manifest loads from --store (the
//!             fetch_prefix pre-warm under --fetch), hints load against the
//!             manifest, prefault needs hints: {"ok":false,"error":...} +
//!             nonzero exit on failure, {"ok":true} once resolved and armed.
//!             The accept loop starts only then, so a handshake that beats
//!             the assign parks in the kernel backlog and is processed after
//!             resolution (logged) — the 9d manifest-precedes-load
//!             constraint, enforced by construction. SERVED/SERVED_PEER/
//!             FETCHED/TOUCHED at exit exactly as the eager arm (one-shot; a
//!             pool that wants no thint write drains slots with SIGTERM,
//!             spec Design 11/12)

use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agentvfs::hash::{hash_to_hex, hex_to_hash_strict, Hash, ZERO_HASH};
use agentvfs::memserve;
use agentvfs::memserve_fc;
use agentvfs::memsnap::{
    adopt_thint_record, decode_manifest, default_hash_threads, export_artifact,
    export_thint_record, extract_tail, fetch_prefix, fetch_snapshot, join_stream,
    join_stream_light, load_thint, split_stream_with, zero_chunk_hash, CurlSource, Manifest, Thint,
    MMAN_TAG, PAGE_SIZE,
};
use agentvfs::memsnap_fc::{
    join_firecracker_layered, parse_guest_mem_maps, parse_guest_mem_maps_va,
    split_firecracker_incremental_layered, split_firecracker_live_dirty_layered,
    split_firecracker_live_layered, split_firecracker_with, LiveSplit,
};
use agentvfs::memsnap_mapped::{
    join_mapped, join_mapped_light, prefix_has_mapped_ram, sniff_config, split_mapped,
};
use agentvfs::memsnap_prefault::{
    decide_swap_proof, guest_smaps_path, prefault_census, prefault_max_bytes_from_env,
    prefault_proc_root, prefault_swap_floor_mib_from_env, read_guest_smaps_swap,
    read_swap_evidence, SwapProof, PREFAULT_MAX_MIB_ENV, PREFAULT_SWAP_FLOOR_MIB_ENV,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::pack_store::{CompactMetaOutcome, MemStore};
use agentvfs::{CasError, Result};

fn usage() -> ! {
    eprintln!(
        "usage: memsnap split [--hash-threads N] <vmstate> <store-root> ('-' = stdin, legacy streams only)\n\
         \x20      memsnap split --firecracker (--mem-file <path> | --live --pid <fc-pid> --memfd-fd <n> --mem-size <bytes> [--maps-fd <n>] [--dirty-bitmap <path>]) --vmstate <path> --store <dir> [--parent-store <dir>] --fs-root <hex|none> [--hash-threads N] [--incremental [--parent-manifest <hex>]] [--defer-land]\n\
         \x20      memsnap prefault-plan --firecracker --pid <fc-pid> --memfd-fd <n> --mem-size <bytes> [--maps-fd <n>] [--pagemap-fd <n>] [--smaps-fd <n>] [--parent-manifest <hex> --store <dir> [--parent-store <dir>]]\n\
         \x20      memsnap join [--light <lazy-block>] [--format legacy|mapped-ram] <manifest-hex> <store-root> <out-stream>\n\
         \x20      memsnap join --firecracker --manifest <hex> --store <dir> [--parent-store <dir>] --out <path>\n\
         \x20      memsnap export <manifest-hex> <store-root> <out-file> (a v4 source exports as the resolved dense-v3 artifact; prints its artifact_mhash)\n\
         \x20      memsnap export-thint <thint-hex> <store-root> <out-file>\n\
         \x20      memsnap extract-tail <manifest-hex> <store-root> <out-file>\n\
         \x20      memsnap manifest-head <manifest-hex> <store-root> [--parent-store <dir>] (one JSON head line: version/depth/parent/tail/fs_root/pages — no page-map expansion)\n\
         \x20      memsnap dump-manifest <manifest-hex> <store-root>\n\
         \x20      memsnap fetch <manifest-hex> <artifact-url> <store-root> [--proxy <url>]\n\
         \x20      memsnap serve <lazy-block> <manifest-hex> <store-root> --qmp <sock> --ready <file> --stream <light-stream> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault] [--prefetch-min-run N] [--prefetch-all] -- <qemu argv...>\n\
         \x20      memsnap serve --pool <ctl-sock> --ram-size-mib <N> --qmp <sock> --ready <file> [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--prefetch-min-run N] [--prefetch-all] -- <qemu argv...>\n\
         \x20      memsnap serve --firecracker --manifest <hex> --store <dir> [--parent-store <dir>] (--sock <uds> --backend-sock <uds>)... [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--hints <hex> | --hints-file <path>] [--prefault] [--prefetch-min-run N] [--prefetch-all] [--echo [--echo-queue N]] (repeat --sock/--backend-sock per child for the p119 family serve; --echo needs >=2 children)\n\
         \x20      memsnap serve --firecracker --assign-sock <uds> --store <dir> [--parent-store <dir>] --sock <uds> --backend-sock <uds> [--count N|--once] [--fetch <artifact-url>] [--proxy <url>] [--fetch-window N] [--readahead N] [--prefetch-min-run N] [--prefetch-all]\n\
         \x20      memsnap compact-meta --store <dir> [--min-reclaim-mb <n>]\n\
         \x20      memsnap bundle-export <commit-hex> <store-root> <out-file>\n\
         \x20          -> writes the AVPB0001 FS+Mem commit bundle (the filesystem closure artifact\n\
         \x20             plus the identity-preserving memory closure for every runtime ref the\n\
         \x20             commit history names); prints BUNDLE bytes/fs_objects/mem_records/refs\n\
         \x20      memsnap bundle-fetch <commit-hex> <artifact-path|url> <store-root> <ref> [--expected-old <hex>] [--proxy <url>] [--min-run <bytes>]\n\
         \x20          -> range-fetches a bundle into the store pair (pack + mem share the root),\n\
         \x20             verifies the complete FS+Mem closure, commits the memory before the ref\n\
         \x20             CAS, then publishes; prints FETCHED stats"
    );
    std::process::exit(2)
}

fn bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap serve: {what}"))
}

fn fc_bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap --firecracker: {what}"))
}

const INHERITED_MAPS_READ_LIMIT: u64 = 64 * 1024 * 1024;

/// Read the ancestor-brokered `/proc/<pid>/maps` text from an inherited fd
/// with a bounded read; the fd is owned and closed on return.
fn read_inherited_maps_fd(fd: i32) -> Result<String> {
    if fd < 0 {
        return Err(fc_bad_usage("--maps-fd: negative fd"));
    }
    let file = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
    let mut bytes = Vec::new();
    file.take(INHERITED_MAPS_READ_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(CasError::Io)?;
    if bytes.len() as u64 > INHERITED_MAPS_READ_LIMIT {
        return Err(fc_bad_usage(
            "--maps-fd: maps text exceeds the bounded read",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|e| fc_bad_usage(&format!("--maps-fd: non-UTF-8 maps text: {e}")))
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
                CasError::InvalidInput(format!(
                    "memsnap serve: --hints-file {}: {e}",
                    path.display()
                ))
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

/// The layered form of `load_serve_hints`: `--hints` resolves nearest-first
/// through the child and read-only parent stores; `--hints-file` still
/// adopts the verified record into the writable primary (child) store.
fn load_serve_hints_layered(
    store: &mut MemStore,
    parent_layers: &[MemStore],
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
                CasError::InvalidInput(format!(
                    "memsnap serve: --hints-file {}: {e}",
                    path.display()
                ))
            })?;
            adopt_thint_record(store, &bytes)?
        }
        (Some(_), Some(_)) => {
            return Err(CasError::InvalidInput(
                "memsnap serve: --hints and --hints-file are mutually exclusive".into(),
            ));
        }
    };
    if parent_layers.is_empty() {
        Ok(Some(load_thint(store, &h, mhash, m)?))
    } else {
        let reader = memserve::layered_memory_reader(store, parent_layers)?;
        Ok(Some(memserve::load_thint_from_reader(
            &reader, &h, mhash, m,
        )?))
    }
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
/// --incremental treats the mem file as a Diff snapshot (track_dirty_pages,
/// snapshot_type Diff): only present extents are hashed and hole slots
/// inherit their chunk from --parent-manifest's snapshot (no parent: the
/// split degenerates to a full one, with hole reads skipped).
/// --live (p46) swaps the page source to the paused FC process's
/// guest_mem memfd: --memfd-fd is the brokered, inherited fd; --pid is
/// only read for the /proc maps region parse; --mem-size carries the
/// guest RAM size (the memfd's own length is the full cumulative space,
/// so it cross-checks the tiling).
/// --defer-land (live + --incremental only) splits the checkpoint into
/// capture and land inside ONE process: the capture does the present-set,
/// the hashing and the dedup-miss copies but mutates the store NOT AT ALL
/// (the misses are buffered, the manifest hash computed pure, the guest
/// mappings dropped), prints `captured <mhash>` and blocks on stdin; on
/// EOF or a `land` line it takes the p70 append epoch, replays the buffer,
/// writes the mtail + manifest, commits, prints `landed <mhash>` and
/// exits — the VM's pause window is the capture alone. A `discard`/`abort`
/// line drops the buffered capture without touching the store and exits
/// cleanly (the Phase 2 safe pre-land abort; the caller keeps stdin open
/// until the child is gone so no EOF-triggered land can race the kill).
fn fc_split_cmd(args: &[String]) -> Result<()> {
    let (mut mem_file, mut vmstate, mut store, mut fs_root) = (None, None, None, None);
    let mut parent: Option<String> = None;
    let mut incremental = false;
    let mut live = false;
    let mut defer_land = false;
    let mut dirty_bitmap: Option<PathBuf> = None;
    let mut maps_fd: Option<i32> = None;
    let mut parent_stores: Vec<PathBuf> = Vec::new();
    let (mut live_pid, mut live_fd, mut live_size) = (None, None, None);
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
            "--parent-store" => {
                parent_stores.push(PathBuf::from(val(i)?));
                i += 2;
            }
            "--fs-root" => {
                fs_root = Some(val(i)?.clone());
                i += 2;
            }
            "--incremental" => {
                incremental = true;
                i += 1;
            }
            "--defer-land" => {
                defer_land = true;
                i += 1;
            }
            "--parent-manifest" => {
                parent = Some(val(i)?.clone());
                i += 2;
            }
            "--live" => {
                live = true;
                i += 1;
            }
            "--pid" => {
                if !live {
                    return Err(fc_bad_usage("--pid requires --live"));
                }
                live_pid = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--pid: not a number"))?,
                );
                i += 2;
            }
            "--memfd-fd" => {
                if !live {
                    return Err(fc_bad_usage("--memfd-fd requires --live"));
                }
                live_fd = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--memfd-fd: not a number"))?,
                );
                i += 2;
            }
            "--mem-size" => {
                if !live {
                    return Err(fc_bad_usage("--mem-size requires --live"));
                }
                live_size = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--mem-size: not a number"))?,
                );
                i += 2;
            }
            "--maps-fd" => {
                if !live {
                    return Err(fc_bad_usage("--maps-fd requires --live"));
                }
                maps_fd = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--maps-fd: not a number"))?,
                );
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
            "--dirty-bitmap" => {
                if !live {
                    return Err(fc_bad_usage("--dirty-bitmap requires --live"));
                }
                dirty_bitmap = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            other => return Err(fc_bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let live = match (live, live_pid, live_fd, live_size) {
        (false, None, None, None) => None,
        (true, Some(pid), Some(fd), Some(size)) => {
            if pid == 0 || fd < 0 || size == 0 || size % PAGE_SIZE != 0 {
                return Err(fc_bad_usage(
                    "--live: --pid/--memfd-fd/--mem-size out of range",
                ));
            }
            Some((pid, fd, size))
        }
        (true, _, _, _) => {
            return Err(fc_bad_usage(
                "--live requires all of --pid, --memfd-fd and --mem-size",
            ))
        }
        (false, _, _, _) => return Err(fc_bad_usage("--pid/--memfd-fd/--mem-size require --live")),
    };
    let (vmstate, store_root) = (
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
        Some(hex) => {
            hex_to_hash_strict(hex).ok_or_else(|| fc_bad_usage("--fs-root: invalid hash hex"))?
        }
    };
    let parent = match parent {
        None => None,
        Some(hex) => Some(
            hex_to_hash_strict(&hex)
                .ok_or_else(|| fc_bad_usage("--parent-manifest: invalid hash hex"))?,
        ),
    };
    if parent.is_some() && !incremental {
        return Err(fc_bad_usage("--parent-manifest requires --incremental"));
    }
    if !parent_stores.is_empty() && parent.is_none() {
        return Err(fc_bad_usage(
            "--parent-store requires --parent-manifest (the layered parent is read for parent-manifest resolution)",
        ));
    }
    if let (Some(_), false) = (&dirty_bitmap, incremental) {
        return Err(fc_bad_usage("--dirty-bitmap requires --incremental"));
    }
    if let (Some(_), None) = (&dirty_bitmap, parent.as_ref()) {
        return Err(fc_bad_usage(
            "--dirty-bitmap requires --parent-manifest (the parentless full form is the mincore census)",
        ));
    }
    if defer_land && live.is_none() {
        return Err(fc_bad_usage(
            "--defer-land requires --live (the two-phase live split)",
        ));
    }
    if defer_land && !incremental {
        return Err(fc_bad_usage(
            "--defer-land requires --incremental (a warm-store live Diff checkpoint)",
        ));
    }
    if defer_land && mem_file.is_some() {
        return Err(fc_bad_usage(
            "--defer-land is a live-split mode; --mem-file is the file source",
        ));
    }
    let dirty_log = match &dirty_bitmap {
        None => None,
        Some(path) => Some(
            std::fs::read(path)
                .map_err(|e| CasError::InvalidInput(format!("read {}: {e}", path.display())))?,
        ),
    };
    let vmstate_bytes = std::fs::read(&vmstate)
        .map_err(|e| CasError::InvalidInput(format!("read {}: {e}", vmstate.display())))?;
    let (mut store, parent_layers) =
        memserve::open_memory_layers_with_parents(&store_root, &parent_stores)?;
    if let Some((pid, fd, mem_size)) = live {
        // p46: no mem file is opened or read — the pages come from the
        // brokered memfd fd, the regions from the FC process's maps.
        let regions = match maps_fd {
            Some(fd) => {
                let maps = read_inherited_maps_fd(fd)?;
                agentvfs::sandbox_runtime_capture::parse_guest_mem_maps_text(&maps, mem_size)?
            }
            None => parse_guest_mem_maps(pid, mem_size)?,
        };
        let memfd = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
        let out = match dirty_log {
            // the dirty-bitmap contract: the FC API body IS the present set
            None => split_firecracker_live_layered(
                &memfd,
                &regions,
                mem_size,
                &vmstate_bytes,
                fs_root,
                &mut store,
                threads,
                parent.as_ref(),
                defer_land,
                &parent_layers,
            )?,
            Some(body) => split_firecracker_live_dirty_layered(
                &memfd,
                &regions,
                mem_size,
                &vmstate_bytes,
                fs_root,
                &mut store,
                threads,
                parent.as_ref(),
                &body,
                defer_land,
                &parent_layers,
            )?,
        };
        drop(parent_layers);
        match out {
            LiveSplit::Landed(h) => println!("{h}"),
            LiveSplit::Captured(capture) => {
                // --defer-land: the capture is done and guest-independent
                // (the mappings are dropped — the VM can resume); report
                // the final mhash, then block for the land trigger: stdin
                // EOF or one `land` line, whichever comes first.
                let mhash = capture.mhash();
                println!("captured {mhash}");
                std::io::stdout().flush().map_err(CasError::Io)?;
                let mut stdin = std::io::stdin().lock();
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = stdin.read_line(&mut line).map_err(CasError::Io)?;
                    let trimmed = line.trim();
                    if n == 0 || trimmed == "land" {
                        break;
                    }
                    if trimmed == "abort" || trimmed == "discard" {
                        // Safe pre-land abort: drop the buffered capture with
                        // no store mutation and exit cleanly.
                        return Ok(());
                    }
                }
                let land_started = std::time::Instant::now();
                let h = capture.land(&mut store)?;
                if std::env::var_os("AGENTVFS_RUNTIME_PROFILE").is_some_and(|value| value == "1") {
                    eprintln!(
                        "agentvfs-profile memsnap land total_us={}",
                        land_started.elapsed().as_micros()
                    );
                }
                println!("landed {h}");
            }
        }
        return Ok(());
    }
    // The file page source: present unless --live replaced it with the
    // brokered memfd (handled above).
    let f = match mem_file {
        Some(p) => std::fs::File::open(&p)
            .map_err(|e| CasError::InvalidInput(format!("open {}: {e}", p.display())))?,
        None => {
            return Err(fc_bad_usage(
                "missing --mem-file (or --live for the memfd source)",
            ))
        }
    };
    let mem_size = f.metadata().map_err(CasError::Io)?.len();
    let h = if incremental {
        split_firecracker_incremental_layered(
            &f,
            mem_size,
            &vmstate_bytes,
            fs_root,
            &mut store,
            threads,
            parent.as_ref(),
            &parent_layers,
        )?
    } else {
        let mut r = BufReader::new(f);
        split_firecracker_with(
            &mut r,
            mem_size,
            &vmstate_bytes,
            fs_root,
            &mut store,
            threads,
        )?
    };
    drop(parent_layers);
    println!("{h}");
    Ok(())
}

/// Phase 56 prefault-plan: flag pairs in any order. All three live flags
/// are the split's own (--pid/--memfd-fd/--mem-size); --pagemap-fd adds
/// the adapter-brokered /proc/<fc-pid>/pagemap fd for the sibling case
/// (yama=1 denies a sibling PTRACE_MODE_READ on FC — the ancestor
/// brokers). --parent-manifest + --store supply the split's parent for
/// the parent-chunk-non-zero union (the measured-divergence fallback —
/// see the module header); omitted for a parentless full, where bit-62
/// alone scopes. FC MUST be paused: the census photographs the pause
/// instant the pre-fault runs against (a running VM's residency is a
/// moving target and the plan would be stale by construction).
/// p56b: BEFORE the census, the global swap evidence gates the whole
/// leg — swap-in-use ≤ AGENTVFS_PREFAULT_SWAP_FLOOR_MIB short-circuits
/// to the sanctioned empty plan with `proof=swap-clean scope=global` on
/// stderr (the stale-inherit class is provably empty; see the module
/// header); swap in use keeps today's census + size gate, with
/// `proof=swap-in-use` riding the census diagnostics.
/// p56c: a global refusal is not the end — the guest_mem VMAs' own
/// smaps `Swap:` sum is read next (brokered like the pagemap fd via
/// --smaps-fd; this host's ~4 GiB of standing daemon swap keeps the
/// global counter over any floor, and the daemon's slots are not the
/// guest's) and ≤ floor short-circuits the same way with `proof=
/// swap-clean scope=guest`. Both floors are the same knob; the guest
/// read is loud on any failure, never a silent weaker proof.
fn prefault_plan_cmd(args: &[String]) -> Result<()> {
    let (mut pid, mut memfd_fd, mut mem_size, mut pagemap_fd, mut smaps_fd) =
        (None, None, None, None, None);
    let (mut parent_hex, mut store_dir, mut maps_fd) = (None, None, None);
    let mut parent_stores: Vec<PathBuf> = Vec::new();
    let mut i = 3; // args[1] = "prefault-plan", args[2] = "--firecracker"
    while i < args.len() {
        let val = |i: usize| -> Result<&String> {
            args.get(i + 1)
                .ok_or_else(|| fc_bad_usage("flag missing its value"))
        };
        match args[i].as_str() {
            "--pid" => {
                pid = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--pid: not a number"))?,
                );
                i += 2;
            }
            "--memfd-fd" => {
                memfd_fd = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--memfd-fd: not a number"))?,
                );
                i += 2;
            }
            "--mem-size" => {
                mem_size = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--mem-size: not a number"))?,
                );
                i += 2;
            }
            "--maps-fd" => {
                maps_fd = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--maps-fd: not a number"))?,
                );
                i += 2;
            }
            "--pagemap-fd" => {
                pagemap_fd = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--pagemap-fd: not a number"))?,
                );
                i += 2;
            }
            "--smaps-fd" => {
                smaps_fd = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--smaps-fd: not a number"))?,
                );
                i += 2;
            }
            "--parent-manifest" => {
                parent_hex = Some(val(i)?.clone());
                i += 2;
            }
            "--store" => {
                store_dir = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--parent-store" => {
                parent_stores.push(PathBuf::from(val(i)?));
                i += 2;
            }
            other => return Err(fc_bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let pid = pid.ok_or_else(|| fc_bad_usage("missing --pid <fc-pid>"))?;
    let fd = memfd_fd.ok_or_else(|| fc_bad_usage("missing --memfd-fd <n>"))?;
    let mem_size = mem_size.ok_or_else(|| fc_bad_usage("missing --mem-size <bytes>"))?;
    if pid == 0 || fd < 0 || mem_size == 0 || mem_size % PAGE_SIZE != 0 {
        return Err(fc_bad_usage("--pid/--memfd-fd/--mem-size out of range"));
    }
    if !parent_stores.is_empty() && (parent_hex.is_none() || store_dir.is_none()) {
        return Err(fc_bad_usage(
            "--parent-store requires --parent-manifest and --store",
        ));
    }
    // Both knobs parse before any check so a malformed value is always
    // loud, whichever way the swap counter reads.
    let max_bytes = prefault_max_bytes_from_env()?;
    // p56b: the swap evidence FIRST — one meminfo read, and a clean
    // counter proves the stale-inherit class empty without the census's
    // parent-manifest read + mincore/pagemap walk (the sanctioned empty
    // plan: proof=swap-clean scope=global on stderr, exit 0 — the module
    // header's output contract).
    let floor_mib = prefault_swap_floor_mib_from_env()?;
    let swap = read_swap_evidence(&prefault_proc_root())?;
    if swap.proven_clean(floor_mib) {
        eprintln!(
            "PREFAULT-PLAN {} swap-used={}KiB swap-total={}KiB floor={floor_mib}MiB \
             ({PREFAULT_SWAP_FLOOR_MIB_ENV}) — no swap in use anywhere: a re-dirtied \
             guest page cannot be out of RAM, the stale-inherit class is provably \
             empty",
            SwapProof::CleanGlobal.marker(),
            swap.used_kib(),
            swap.total_kib,
        );
        println!("{{\"ranges\":[]}}");
        return Ok(());
    }
    // p56c: the per-VM refinement. The global counter is dirty — on this
    // host it always is (~4 GiB of standing daemon swap, p56b measured)
    // — but the daemon's slots are not the guest's: the guest_mem VMAs'
    // own smaps `Swap:` sum is the per-VM counter, and when THAT is ≤
    // floor the stale-inherit class is provably empty for THIS VM. Read
    // lazily (the global fast path above stays one meminfo read) and
    // loudly: the open needs PTRACE_MODE_READ on FC — yama=1 denies a
    // sibling, so the adapter brokers /proc/<fc-pid>/smaps via
    // --smaps-fd exactly like the pagemap fd — and a missing or
    // malformed file is an error, never a silent fall-through to a
    // weaker proof.
    let smaps = match smaps_fd {
        Some(s) if s >= 0 => unsafe {
            <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(s)
        },
        _ => {
            let path = guest_smaps_path(&prefault_proc_root(), pid);
            std::fs::File::open(&path).map_err(|e| {
                fc_bad_usage(&format!(
                    "open {}: {e} — a sibling cannot read it under yama=1; have the \
                     adapter broker it and pass --smaps-fd",
                    path.display()
                ))
            })?
        }
    };
    let guest = read_guest_smaps_swap(&smaps, mem_size)?;
    drop(smaps);
    if decide_swap_proof(&swap, Some(&guest), floor_mib) == SwapProof::CleanGuest {
        eprintln!(
            "PREFAULT-PLAN {} swap-used={}KiB guest-swap={}KiB guest-vmas={} \
             floor={floor_mib}MiB ({PREFAULT_SWAP_FLOOR_MIB_ENV}) — the swap in use \
             is not this VM's: no guest_mem page can be out of RAM, the \
             stale-inherit class is provably empty for THIS VM",
            SwapProof::CleanGuest.marker(),
            swap.used_kib(),
            guest.swap_kib,
            guest.vmas,
        );
        println!("{{\"ranges\":[]}}");
        return Ok(());
    }
    // The parent union: read the parent manifest's one block of per-slot
    // chunk hashes nearest-first through the primary store and any
    // read-only --parent-store layers. A v4 sparse parent resolves through
    // its chain — the census needs the full per-slot map.
    let parent = match (&parent_hex, &store_dir) {
        (None, None) => None,
        (Some(hex), Some(dir)) => {
            let ph = hex_to_hash_strict(hex)
                .ok_or_else(|| fc_bad_usage("--parent-manifest: invalid hash hex"))?;
            let layers = memserve::open_memory_layers_read_only(dir, &parent_stores)?;
            let (store, parent_layers) = layers
                .split_first()
                .expect("read-only layered open returns the primary");
            let pm = memserve::load_manifest_layered(store, parent_layers, &ph)
                .map_err(|e| fc_bad_usage(&format!("--parent-manifest: {e}")))?;
            if pm.blocks.len() != 1 {
                return Err(fc_bad_usage(
                    "--parent-manifest: expected the firecracker single-block shape",
                ));
            }
            Some(
                pm.blocks
                    .into_iter()
                    .next()
                    .expect("len checked")
                    .page_hashes,
            )
        }
        _ => {
            return Err(fc_bad_usage(
                "--parent-manifest and --store come together (both, or neither)",
            ))
        }
    };
    // The census never faults a page (mincore + pagemap only), so it can
    // run before the pause without moving residency — but the adapter
    // runs it in-pause by design (the photographed instant is the one
    // the pre-fault and the split's re-walk see).
    let spans = match maps_fd {
        Some(fd) => {
            let maps = read_inherited_maps_fd(fd)?;
            agentvfs::sandbox_runtime_capture::parse_guest_mem_maps_va_text(&maps, mem_size)?
        }
        None => parse_guest_mem_maps_va(pid, mem_size)?,
    };
    // SAFETY: both fds arrive inherited from the adapter (pidfd_getfd),
    // owned from here on. pagemap falls back to the direct path for the
    // ancestor case; a masked-bits pagemap is caught loudly in the
    // census, not silently here.
    let memfd = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
    let pagemap = match pagemap_fd {
        Some(p) if p >= 0 => unsafe {
            <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(p)
        },
        _ => std::fs::File::open(format!("/proc/{pid}/pagemap")).map_err(|e| {
            fc_bad_usage(&format!(
                "open /proc/{pid}/pagemap: {e} — a sibling cannot read it under yama=1; \
                 have the adapter broker it and pass --pagemap-fd"
            ))
        })?,
    };
    let census = prefault_census(
        &pagemap,
        &memfd,
        &spans,
        mem_size,
        max_bytes,
        parent.as_deref(),
    )?;
    let s = &census.stats;
    eprintln!(
        "PREFAULT-PLAN {} swap-used={}KiB guest-swap={}KiB floor={floor_mib}MiB \
         ({PREFAULT_SWAP_FLOOR_MIB_ENV}) regions={} present(mincore)={} absent(mincore)={} \
         present(pagemap)={} swapped(pagemap)={} scoped={} of-which-parent={} \
         ranges={} bytes={} gate={}MiB ({PREFAULT_MAX_MIB_ENV})",
        SwapProof::InUse.marker(),
        swap.used_kib(),
        guest.swap_kib,
        spans.len(),
        s.mincore_present_pages,
        s.mincore_absent_pages,
        s.pagemap_present_pages,
        s.pagemap_swapped_pages,
        s.scoped_pages,
        s.parent_residual_pages,
        s.ranges,
        s.bytes,
        max_bytes / (1 << 20),
    );
    println!(
        "{}",
        serde_json::to_string(&census.plan).map_err(|e| CasError::Io(e.into()))?
    );
    Ok(())
}

fn fc_join_cmd(args: &[String]) -> Result<()> {
    let (mut manifest, mut store, mut out) = (None, None, None);
    let mut parent_stores: Vec<PathBuf> = Vec::new();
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
            "--parent-store" => {
                parent_stores.push(PathBuf::from(val(i)?));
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
    let layers = memserve::open_memory_layers_read_only(&store, &parent_stores)?;
    let (store, parent_layers) = layers
        .split_first()
        .expect("read-only layered open returns the primary");
    join_firecracker_layered(store, &mhash, &out, parent_layers)
}

/// What fc_resolve produced: the validated manifest, the shared chunk
/// resolver (local or fetching), the fetch accounting (Some under --fetch),
/// and the validated hints.
struct FcResolved {
    m: Manifest,
    chunks: memserve::SharedChunks,
    fetch_stats: Option<std::sync::Arc<memserve::ServeFetchStats>>,
    hints: Option<Thint>,
}

/// The store/manifest/hints half of an FC serve, shared by both manifest
/// modes (the eager arm resolves it at startup, the deferred arm at
/// assign). Exactly the Phase 9d/9e flow: under --fetch the manifest + tail
/// pre-warm rides the remote export artifact (the serve cannot map one
/// fault without the manifest) and chunks resolve lazily on fault through
/// the shared fetching resolver; without it the manifest loads from the
/// local store. The hints, when given, validate against the manifest
/// (load_thint hard-errors on a mismatch — a wrong hint set would prefetch
/// the wrong pages).
#[allow(clippy::too_many_arguments)]
fn fc_resolve(
    store: &Path,
    parent_stores: &[PathBuf],
    fetch: Option<String>,
    proxy: Option<String>,
    window: usize,
    mhash: &Hash,
    hints_hex: Option<&str>,
    hints_file: Option<&Path>,
    log: &mut dyn FnMut(&str),
) -> Result<FcResolved> {
    if let Some(url) = fetch {
        if !parent_stores.is_empty() {
            return Err(fc_bad_usage(
                "--parent-store is not supported with --fetch (the fetch target is the primary store only)",
            ));
        }
        let Some((base, name)) = url.rsplit_once('/') else {
            return Err(fc_bad_usage("--fetch: artifact URL has no '/'"));
        };
        if name.is_empty() {
            return Err(fc_bad_usage("--fetch: artifact URL ends in '/'"));
        }
        // A fresh target needs no preparation: a root that does not exist
        // at all is created as a pack-layout store (an existing root keeps
        // MemStore::open's layout guard). p117: the version follows the
        // creation-time compression default, like the daemon's store.
        if !store.exists() {
            std::fs::create_dir_all(store).map_err(CasError::Io)?;
            let ver: &[u8; 2] = if agentvfs::pack_store::default_compress() {
                agentvfs::pack_store::PACK_VERSION_COMPRESSED
            } else {
                agentvfs::pack_store::PACK_VERSION
            };
            std::fs::write(store.join("version"), ver).map_err(CasError::Io)?;
        }
        let mut store = MemStore::open(store)?;
        let src = CurlSource {
            base: base.to_string(),
            proxy,
        };
        // Pre-warm: manifest + tail eagerly (the serve cannot map one
        // fault without the manifest); chunks lazily, on fault.
        let (m, area, pre) = fetch_prefix(mhash, name, &src, &mut store)?;
        if m.version != agentvfs::memsnap::MANIFEST_VERSION_FC {
            return Err(fc_bad_usage(
                "not a firecracker manifest (use plain memsnap serve for QEMU snapshots)",
            ));
        }
        let hints = load_serve_hints(
            &mut store,
            hints_hex,
            hints_file,
            &agentvfs::memsnap::manifest_content_hash(&m)?,
            &m,
        )?;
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
            area,
            window,
            std::sync::Arc::clone(&stats),
            Box::new(|line: &str| eprintln!("memsnap serve: {line}")),
        ));
        Ok(FcResolved {
            m,
            chunks,
            fetch_stats: Some(stats),
            hints,
        })
    } else {
        if proxy.is_some() {
            return Err(fc_bad_usage("--proxy requires --fetch"));
        }
        let (mut store, parent_layers) =
            memserve::open_memory_layers_with_parents(store, parent_stores)?;
        let m = if parent_layers.is_empty() {
            memserve_fc::load_fc_manifest(&store, mhash)?
        } else {
            memserve_fc::load_fc_manifest_layered(&store, &parent_layers, mhash)?
        };
        let hints = load_serve_hints_layered(
            &mut store,
            &parent_layers,
            hints_hex,
            hints_file,
            &agentvfs::memsnap::manifest_content_hash(&m)?,
            &m,
        )?;
        let chunks = if parent_layers.is_empty() {
            memserve::shared_chunks(memserve::LocalChunks::new(store))
        } else {
            memserve::shared_chunks(memserve::LayeredLocalChunks::new(store, parent_layers)?)
        };
        Ok(FcResolved {
            m,
            chunks,
            fetch_stats: None,
            hints,
        })
    }
}

/// The FC prefetch thread (Phase 11 Design 4; Phase 12 Track B): with hints
/// it warms the hinted set (big spans under a fetching resolver, the
/// Phase-11 per-slot walk on a local one) — default-on; WITHOUT hints it
/// drives unconditional artifact-order runs only when `prefetch_all`
/// (--prefetch-all, default off: the frozen --fetch-without-hints gate
/// arms must see zero prefetch work); either drive no-ops on a local-only
/// resolver. The eager arm spawns it before the serve, so the warm rides
/// the wait for the restore-driven handshakes; the deferred arm spawns it
/// at assign resolution — the manifest it warms against did not exist
/// before (spawn_prefetch_thread's doc).
fn spawn_fc_prefetch(
    chunks: &memserve::SharedChunks,
    m: &Manifest,
    hints: Option<&Thint>,
    prefetch_min_run: usize,
    prefetch_all: bool,
) {
    // No hints and no --prefetch-all: the exact Phase-11 behavior — no
    // prefetch thread at all.
    if hints.is_none() && !prefetch_all {
        return;
    }
    let pf_chunks = std::sync::Arc::clone(chunks);
    let pf_m = m.clone();
    let pf_pairs = hints.map(|t| thint_pairs(m, t));
    std::thread::spawn(move || {
        let mut plog = |line: &str| eprintln!("memsnap serve: {line}");
        match pf_pairs {
            Some(pairs) => {
                for (bi, bitmap) in &pairs {
                    if let Err(e) = memserve::prefetch_hints(
                        &pf_chunks,
                        &pf_m.blocks[*bi],
                        bitmap,
                        prefetch_min_run,
                        &mut plog,
                    ) {
                        // A hint is an optimization: the fault path re-hits any
                        // real failure loudly, so a stopped prefetch just logs.
                        plog(&format!("hint prefetch stopped: {e}"));
                        return;
                    }
                }
                plog("hint prefetch done");
            }
            None => {
                if let Err(e) =
                    memserve::prefetch_drive(&pf_chunks, prefetch_min_run, None, &mut plog)
                {
                    plog(&format!("prefetch stopped: {e}"));
                }
            }
        }
    });
}

/// Both FC manifest modes' exit half, byte-for-byte the Phase 9d/9e/11
/// output: the per-stream SERVED_PEER lines, the SERVED totals, the thint
/// record (TOUCHED), FETCHED under --fetch. `family` (p119, more than one
/// --sock/--backend-sock pair) appends ` child={i}` to every SERVED_PEER
/// (1-based, the pair order) and adds one SERVED_CHILD rollup line per
/// child — the fork harness's per-child served_bytes source when one
/// serve process owns the family; the single-pair lines are unchanged.
/// `AGENTVFS_MEMSNAP_TIMING=1` adds independent SERVED_TIMING lines and
/// threaded serves also emit them when each worker finishes.
fn fc_serve_tail(
    stats: memserve_fc::FcServeStats,
    touched: &std::sync::Arc<std::sync::Mutex<memserve::TouchedSet>>,
    chunks: &memserve::SharedChunks,
    m: &Manifest,
    fetch_stats: Option<&std::sync::Arc<memserve::ServeFetchStats>>,
    family: bool,
) -> Result<()> {
    for s in &stats.streams {
        if std::env::var_os("AGENTVFS_MEMSNAP_TIMING").is_some_and(|value| value == "1") {
            println!("{}", memserve_fc::served_timing(s));
        }
        if family {
            println!(
                "SERVED_PEER role={} faults={} pages={} bytes={} extents={} child={}",
                s.role,
                s.faults,
                s.pages_served,
                s.bytes_served,
                s.extents_served,
                s.child + 1
            );
        } else {
            println!(
                "SERVED_PEER role={} faults={} pages={} bytes={} extents={}",
                s.role, s.faults, s.pages_served, s.bytes_served, s.extents_served
            );
        }
    }
    if family {
        // One rollup per child (1-based, pair order), aggregating that
        // child's streams. Children with no established stream print
        // zeros — the absence is the evidence.
        let n = stats
            .streams
            .iter()
            .map(|s| s.child)
            .max()
            .map_or(0, |c| c + 1);
        for i in 0..n {
            let (mut f, mut p, mut b, mut e) = (0u64, 0u64, 0u64, 0u64);
            for s in stats.streams.iter().filter(|s| s.child == i) {
                f += s.faults;
                p += s.pages_served;
                b += s.bytes_served;
                e += s.extents_served;
            }
            println!(
                "SERVED_CHILD child={} faults={} pages={} bytes={} extents={}",
                i + 1,
                f,
                p,
                b,
                e
            );
        }
    }
    for e in &stats.echo {
        println!(
            "ECHO_CHILD child={} sent_pages={} filled_pages={} eexist_pages={} dropped_pages={} no_target_pages={} errors={}",
            e.child + 1,
            e.sent_pages,
            e.filled_pages,
            e.eexist_pages,
            e.dropped_pages,
            e.no_target_pages,
            e.errors,
        );
    }
    println!(
        "SERVED faults={} pages={} bytes={} extents={}",
        stats.faults, stats.pages_served, stats.bytes_served, stats.extents_served
    );
    let th = {
        let canonical = agentvfs::memsnap::manifest_content_hash(m)?;
        let t = touched.lock().unwrap();
        memserve::write_thint(chunks, m, &canonical, &t)?
    };
    println!("TOUCHED {th}");
    if let Some(fs) = fetch_stats {
        let (records, bytes, batches, retries) = fs.snapshot();
        println!("FETCHED records={records} bytes={bytes} batches={batches} retries={retries}");
    }
    Ok(())
}

/// Phase 9d serve: `memsnap serve --firecracker` — the two-uffd handler.
/// Flag pairs in any order; --count/--once bound the serve for tests
/// (default: until every established stream's peer is gone). Phase 9e:
/// --fetch pre-warms manifest+tail from the remote export artifact, then
/// resolves every local chunk miss on fault through 9.7's fetching
/// resolver (one fetch path shared by the firecracker and backend
/// streams). Phase 12 (Track C, Design 9): --assign-sock in place of
/// --manifest defers the manifest into the pool slot's assign message;
/// --hints/--hints-file/--prefault move with it (assign fields, not CLI
/// flags, in that mode).
fn fc_serve_cmd(args: &[String]) -> Result<()> {
    let (mut manifest, mut assign_sock, mut store) = (None, None, None);
    let mut parent_stores: Vec<PathBuf> = Vec::new();
    // p119: --sock/--backend-sock REPEAT for a family serve — one pair per
    // child, zipped by position (one of each = the single-pair shape,
    // bit-for-bit).
    let mut socks: Vec<PathBuf> = Vec::new();
    let mut backend_socks: Vec<PathBuf> = Vec::new();
    let (mut fetch, mut proxy) = (None, None);
    let mut window = 32usize;
    let mut count: Option<u64> = None;
    let mut readahead = 32usize;
    let mut hints_hex: Option<String> = None;
    let mut hints_file: Option<PathBuf> = None;
    let mut prefault = false;
    let mut prefetch_min_run = memserve::PREFETCH_MIN_RUN_DEFAULT;
    let mut prefetch_all = false;
    let mut echo = false;
    let mut echo_queue = 64usize;
    let mut cow = false;
    let mut cow_lower_fd = None;
    let mut cow_mem_size = None;
    let mut cow_fc_api = None;
    let mut cow_vcpus = 1usize;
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
            "--assign-sock" => {
                assign_sock = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--store" => {
                store = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--parent-store" => {
                parent_stores.push(PathBuf::from(val(i)?));
                i += 2;
            }
            "--sock" => {
                socks.push(PathBuf::from(val(i)?));
                i += 2;
            }
            "--backend-sock" => {
                backend_socks.push(PathBuf::from(val(i)?));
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
            "--prefetch-min-run" => {
                prefetch_min_run = val(i)?
                    .parse()
                    .map_err(|_| fc_bad_usage("--prefetch-min-run: not a number"))?;
                i += 2;
            }
            "--prefetch-all" => {
                prefetch_all = true;
                i += 1;
            }
            "--cow" => {
                cow = true;
                i += 1;
            }
            "--cow-lower-fd" => {
                cow_lower_fd = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--cow-lower-fd: not a number"))?,
                );
                i += 2;
            }
            "--cow-mem-size" => {
                cow_mem_size = Some(
                    val(i)?
                        .parse()
                        .map_err(|_| fc_bad_usage("--cow-mem-size: not a number"))?,
                );
                i += 2;
            }
            "--cow-fc-api" => {
                cow_fc_api = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--cow-vcpus" => {
                cow_vcpus = val(i)?
                    .parse()
                    .map_err(|_| fc_bad_usage("--cow-vcpus: not a number"))?;
                i += 2;
            }
            "--echo" => {
                echo = true;
                i += 1;
            }
            "--echo-queue" => {
                echo_queue = val(i)?
                    .parse()
                    .map_err(|_| fc_bad_usage("--echo-queue: not a number"))?;
                if echo_queue == 0 {
                    return Err(fc_bad_usage("--echo-queue must be positive"));
                }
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
    let store = store.ok_or_else(|| fc_bad_usage("missing --store"))?;
    if socks.is_empty() {
        return Err(fc_bad_usage("missing --sock"));
    }
    if backend_socks.is_empty() {
        return Err(fc_bad_usage("missing --backend-sock"));
    }
    if socks.len() != backend_socks.len() {
        return Err(fc_bad_usage(&format!(
            "--sock/--backend-sock count mismatch ({} vs {}): they zip by position, one \
             pair per child (repeat both flags for a family serve)",
            socks.len(),
            backend_socks.len()
        )));
    }
    // p119 family shape (more than one pair): eager-manifest only (a pool
    // slot serves ONE child) and threaded-only (the serial loop is the
    // single-pair A/B reference and stays so).
    if socks.len() > 1 {
        if assign_sock.is_some() {
            return Err(fc_bad_usage(
                "family serve (repeated --sock/--backend-sock) is an eager --manifest mode; \
                 --assign-sock pool slots stay single-pair",
            ));
        }
        if memserve_fc::fc_serve_serial() {
            return Err(fc_bad_usage(
                "family serve (repeated --sock/--backend-sock) requires the threaded serve; \
                 unset AGENTVFS_FC_SERVE_THREADS=0",
            ));
        }
    }
    if echo && socks.len() == 1 {
        return Err(fc_bad_usage(
            "--echo requires a family serve (repeat --sock/--backend-sock)",
        ));
    }
    if cow {
        if assign_sock.is_some() {
            return Err(fc_bad_usage("--cow requires eager socket pairs"));
        }
        let manifest = manifest
            .as_deref()
            .ok_or_else(|| fc_bad_usage("--cow requires --manifest"))?;
        hex_to_hash_strict(manifest).ok_or_else(|| fc_bad_usage("--manifest: invalid hash hex"))?;
        let lower_fd = cow_lower_fd.ok_or_else(|| fc_bad_usage("--cow requires --cow-lower-fd"))?;
        let mem_size = cow_mem_size.ok_or_else(|| fc_bad_usage("--cow requires --cow-mem-size"))?;
        let default_fc_api = cow_fc_api.unwrap_or_default();
        let fc_apis: Vec<&Path> = socks.iter().map(|_| default_fc_api.as_path()).collect();
        let pairs: Vec<(PathBuf, PathBuf)> = socks
            .iter()
            .cloned()
            .zip(backend_socks.iter().cloned())
            .collect();
        return agentvfs::cow::serve_cow_family(lower_fd, mem_size, &fc_apis, cow_vcpus, &pairs);
    }
    let mut log = |line: &str| eprintln!("memsnap serve: {line}");
    // The two manifest modes: --manifest up front (the Phase 9d behavior —
    // no assign listener) or --assign-sock (Phase 12's deferred pool slot).
    match (manifest, assign_sock) {
        (Some(_), Some(_)) => Err(fc_bad_usage(
            "--manifest and --assign-sock are mutually exclusive (eager vs deferred manifest)",
        )),
        (None, None) => Err(fc_bad_usage(
            "missing --manifest (or --assign-sock for the deferred pool slot)",
        )),
        (Some(manifest), None) => {
            if prefault && hints_hex.is_none() && hints_file.is_none() {
                return Err(fc_bad_usage("--prefault requires --hints or --hints-file"));
            }
            let mhash = hex_to_hash_strict(&manifest)
                .ok_or_else(|| fc_bad_usage("--manifest: invalid hash hex"))?;
            let FcResolved {
                m,
                chunks,
                fetch_stats,
                hints,
            } = fc_resolve(
                &store,
                &parent_stores,
                fetch,
                proxy,
                window,
                &mhash,
                hints_hex.as_deref(),
                hints_file.as_deref(),
                &mut log,
            )?;
            let chunks = if socks.len() > 1 {
                memserve::cached_chunks(chunks, memserve::FAMILY_PAGE_CACHE_PAGES)
            } else {
                chunks
            };
            // Phase 11: the touched-set recorder (written as the thint
            // record when the serve returns). The prefetch thread spawns
            // before the serve — its warm rides the wait for the
            // restore-driven handshakes; the prefault half starts inside
            // serve_fc_full when the firecracker handshake lands.
            let touched = std::sync::Arc::new(std::sync::Mutex::new(memserve::TouchedSet::new(&m)));
            spawn_fc_prefetch(&chunks, &m, hints.as_ref(), prefetch_min_run, prefetch_all);
            let opts = memserve_fc::FcServeOpts {
                readahead,
                touched: Some(std::sync::Arc::clone(&touched)),
                prefault: if prefault {
                    hints.as_ref().map(|t| thint_pairs(&m, t))
                } else {
                    None
                },
                echo,
                echo_queue,
            };
            // p116/p119: one pair runs today's dispatch unchanged —
            // AGENTVFS_FC_SERVE_THREADS=0 forces the serial serve loop
            // (the p114-and-before single poll loop, the A/B and
            // exact-fault-count escape hatch), the default the threaded
            // path (per-stream workers). More than one pair is the
            // family serve: resolve once (above), bind ALL pairs before
            // any accept (bind-before-serve — a restore may connect the
            // moment its sockets exist), one threaded coordinator.
            let stats = if socks.len() == 1 {
                let (sock, backend_sock) = (&socks[0], &backend_socks[0]);
                if memserve_fc::fc_serve_serial() {
                    let (front_listener, back_listener) =
                        memserve_fc::bind_fc_listeners(sock, backend_sock)?;
                    memserve_fc::serve_fc_serial(
                        &m,
                        front_listener,
                        back_listener,
                        std::sync::Arc::clone(&chunks),
                        count,
                        &opts,
                        &mut log,
                    )
                } else {
                    memserve_fc::serve_fc_full(
                        &m,
                        sock,
                        backend_sock,
                        std::sync::Arc::clone(&chunks),
                        count,
                        &opts,
                        &mut log,
                    )
                }
            } else {
                let pairs: Vec<(PathBuf, PathBuf)> = socks
                    .iter()
                    .cloned()
                    .zip(backend_socks.iter().cloned())
                    .collect();
                memserve_fc::serve_fc_family_socks(
                    &m,
                    &pairs,
                    std::sync::Arc::clone(&chunks),
                    count,
                    &opts,
                    &mut log,
                )
            };
            fc_serve_tail(
                stats?,
                &touched,
                &chunks,
                &m,
                fetch_stats.as_ref(),
                socks.len() > 1,
            )
        }
        (None, Some(assign_sock)) => {
            // Slot-shape misuse is loud at spawn, before any socket exists:
            // the snapshot-pinned inputs are assign fields in this mode.
            for (present, flag) in [
                (hints_hex.is_some(), "--hints"),
                (hints_file.is_some(), "--hints-file"),
                (prefault, "--prefault"),
            ] {
                if present {
                    return Err(fc_bad_usage(&format!(
                        "{flag} is an assign-message field in assign mode, not a CLI flag"
                    )));
                }
            }
            if proxy.is_some() && fetch.is_none() {
                return Err(fc_bad_usage("--proxy requires --fetch"));
            }
            if let Some(url) = &fetch {
                match url.rsplit_once('/') {
                    Some((_, name)) if !name.is_empty() => {}
                    Some(_) => return Err(fc_bad_usage("--fetch: artifact URL ends in '/'")),
                    None => return Err(fc_bad_usage("--fetch: artifact URL has no '/'")),
                }
            }
            fc_serve_deferred(
                assign_sock,
                store,
                parent_stores,
                socks[0].clone(),
                backend_socks[0].clone(),
                fetch,
                proxy,
                window,
                count,
                readahead,
                prefetch_min_run,
                prefetch_all,
                &mut log,
            )
        }
    }
}

/// Phase 12 (Track C, Design 9): the deferred-manifest FC pool slot. Bind
/// order is the readiness contract: the handshake listeners first (they are
/// restore-driven — both land inside the consumer's PUT /snapshot/load — so
/// a bound listener with no accept loop behind it yet is safe: the kernel
/// backlog queues the connection), the assign listener LAST, so a completed
/// connect(2) on it proves all three exist. The FIRST connection is the
/// assign channel (one-shot; a probe that closes before sending a line
/// fails the slot loudly). The assign resolves with every check loud —
/// {"ok":false,"error":...} + nonzero exit on any failure — and the accept
/// loop on the handshake listeners starts only after {"ok":true}: a
/// handshake that beats the assign parks in the kernel backlog and is
/// processed after resolution (the 9d manifest-precedes-load constraint,
/// enforced by construction and logged).
#[allow(clippy::too_many_arguments)]
fn fc_serve_deferred(
    assign_sock: PathBuf,
    store: PathBuf,
    parent_stores: Vec<PathBuf>,
    sock: PathBuf,
    backend_sock: PathBuf,
    fetch: Option<String>,
    proxy: Option<String>,
    window: usize,
    count: Option<u64>,
    readahead: usize,
    prefetch_min_run: usize,
    prefetch_all: bool,
    log: &mut dyn FnMut(&str),
) -> Result<()> {
    let (front_listener, back_listener) = memserve_fc::bind_fc_listeners(&sock, &backend_sock)?;
    if assign_sock.exists() {
        std::fs::remove_file(&assign_sock).map_err(CasError::Io)?;
    }
    let assign_listener = UnixListener::bind(&assign_sock).map_err(CasError::Io)?;
    log(&format!(
        "manifest deferred: waiting for one assign line on {} (handshakes queue until it resolves)",
        assign_sock.display()
    ));
    let (conn, _) = assign_listener.accept().map_err(CasError::Io)?;
    drop(assign_listener);
    let mut cr = conn.try_clone().map_err(CasError::Io)?;
    let mut cw = conn;

    // Everything up to the serve loop validates loud — the error reply is
    // best-effort (the pool manager may be gone), then the process exits
    // nonzero.
    let reply_err = |w: &mut UnixStream, e: CasError| -> CasError {
        let line = memserve::pool_reply_err(&e.to_string());
        let _ = w.write_all(line.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
        e
    };
    let assign =
        match memserve::read_ctl_line(&mut cr).and_then(|l| memserve_fc::FcAssign::parse(&l)) {
        Ok(a) => a,
        Err(e) => return Err(reply_err(&mut cw, e)),
    };
    if assign.prefault && assign.hints.is_none() && assign.hints_file.is_none() {
        return Err(reply_err(
            &mut cw,
            fc_bad_usage("assign.prefault requires hints or hints_file"),
        ));
    }
    let Some(mhash) = hex_to_hash_strict(&assign.manifest) else {
        return Err(reply_err(
            &mut cw,
            fc_bad_usage("assign.manifest: invalid hash hex"),
        ));
    };
    let built = fc_resolve(
        &store,
        &parent_stores,
        fetch,
        proxy,
        window,
        &mhash,
        assign.hints.as_deref(),
        assign.hints_file.as_deref(),
        log,
    );
    let FcResolved {
        m,
        chunks,
        fetch_stats,
        hints,
    } = match built {
        Ok(t) => t,
        Err(e) => return Err(reply_err(&mut cw, e)),
    };

    // Armed: the manifest is resolved and the accept loop starts next — the
    // pool manager may now issue the consumer's PUT /snapshot/load. The
    // reply side stays open until the slot exits (the QEMU pool's
    // reply-conn shape).
    let ok_line = serde_json::json!({"ok": true}).to_string();
    let _ = cw.write_all(ok_line.as_bytes());
    let _ = cw.write_all(b"\n");
    let _ = cw.flush();
    // A handshake that beat the assign has been parked in the kernel
    // backlog since its connect; say so, then serve it like any other.
    for (listener, role) in [
        (&front_listener, "firecracker"),
        (&back_listener, "backend"),
    ] {
        if memserve_fc::accept_pending(listener) {
            log(&format!(
                "{role} handshake arrived before the assign; processing now that the manifest is resolved"
            ));
        }
    }
    let touched = std::sync::Arc::new(std::sync::Mutex::new(memserve::TouchedSet::new(&m)));
    spawn_fc_prefetch(&chunks, &m, hints.as_ref(), prefetch_min_run, prefetch_all);
    let opts = memserve_fc::FcServeOpts {
        readahead,
        touched: Some(std::sync::Arc::clone(&touched)),
        prefault: if assign.prefault {
            hints.as_ref().map(|t| thint_pairs(&m, t))
        } else {
            None
        },
        echo: false,
        echo_queue: 0,
    };
    // p116: the same dispatch as the eager arm — AGENTVFS_FC_SERVE_THREADS=0
    // forces the serial loop; the default is the threaded path (the
    // listeners here are already bound, so the serial arm skips straight
    // to serve_fc_serial).
    let stats = if memserve_fc::fc_serve_serial() {
        memserve_fc::serve_fc_serial(
            &m,
            front_listener,
            back_listener,
            std::sync::Arc::clone(&chunks),
            count,
            &opts,
            log,
        )
    } else {
        memserve_fc::serve_fc_listeners(
            &m,
            front_listener,
            back_listener,
            std::sync::Arc::clone(&chunks),
            count,
            &opts,
            log,
        )
    }?;
    fc_serve_tail(stats, &touched, &chunks, &m, fetch_stats.as_ref(), false)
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
    let mut prefetch_min_run = memserve::PREFETCH_MIN_RUN_DEFAULT;
    let mut prefetch_all = false;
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
            "--prefetch-min-run" => {
                prefetch_min_run = val(i)?
                    .parse()
                    .map_err(|_| bad_usage("--prefetch-min-run: not a number"))?;
                i += 2;
            }
            "--prefetch-all" => {
                prefetch_all = true;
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
        // MemStore::open's layout guard). p117: the version follows the
        // creation-time compression default, like the daemon's store.
        let root_path = Path::new(&root);
        if !root_path.exists() {
            std::fs::create_dir_all(root_path).map_err(CasError::Io)?;
            let ver: &[u8; 2] = if agentvfs::pack_store::default_compress() {
                agentvfs::pack_store::PACK_VERSION_COMPRESSED
            } else {
                agentvfs::pack_store::PACK_VERSION
            };
            std::fs::write(root_path.join("version"), ver).map_err(CasError::Io)?;
        }
        let mut store = MemStore::open(&root)?;
        let src = CurlSource {
            base: base.to_string(),
            proxy,
        };
        // Pre-warm: manifest + tail eagerly (the serve cannot map one
        // fault without the manifest); chunks lazily, on fault.
        let (m, area, pre) = fetch_prefix(&mhash, name, &src, &mut store)?;
        let hints = load_serve_hints(
            &mut store,
            hints_hex.as_deref(),
            hints_file.as_deref(),
            &mhash,
            &m,
        )?;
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
            area,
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
        let hints = load_serve_hints(
            &mut store,
            hints_hex.as_deref(),
            hints_file.as_deref(),
            &mhash,
            &m,
        )?;
        (
            m,
            memserve::shared_chunks(memserve::LocalChunks::new(store)),
            None,
            hints,
        )
    };
    let opts = memserve::ServeChildOpts {
        readahead,
        hints,
        prefault,
        prefetch_min_run,
        prefetch_all,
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
        outcome.stats.faults,
        outcome.stats.pages_served,
        outcome.stats.bytes_served,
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

/// The pool slot's loud-failure path after the prefix: reply {"ok":false}
/// on the ctl connection (best effort — the pool manager may be gone),
/// kill the registered-but-unserved child, and propagate the error (the
/// process then exits nonzero).
fn pool_die(
    w: Option<&mut UnixStream>,
    prefix: &mut memserve::ServePrefix,
    e: CasError,
) -> CasError {
    if let Some(w) = w {
        let line = memserve::pool_reply_err(&e.to_string());
        let _ = w.write_all(line.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    prefix.kill();
    e
}

/// Phase 12 Track C (Design 8): `memsnap serve --pool` — a one-shot warm
/// pool slot for the QEMU arm. Flag pairs in any order up to `--`; the
/// qemu argv after `--` is the slot shape, as the direct arm's. The
/// snapshot-pinned inputs arrive in ONE newline-terminated JSON assign
/// line on --pool's ctl socket (the shapes are in the usage text);
/// --stream/--hints/--hints-file/--prefault are assign fields here, not
/// CLI flags.
fn serve_pool_cmd(args: &[String]) -> Result<()> {
    let dash = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| bad_usage("missing `--` before the qemu argv"))?;
    let head = &args[2..dash];
    let qemu_argv: Vec<String> = args[dash + 1..].to_vec();
    if qemu_argv.is_empty() {
        return Err(bad_usage(
            "want --pool <ctl-sock> --ram-size-mib <N> + flags + `--` + qemu argv",
        ));
    }
    let (mut ctl, mut ram_mib, mut qmp, mut ready) = (None, None, None, None);
    let (mut fetch, mut proxy) = (None, None);
    let mut window = 32usize;
    let mut readahead = 32usize;
    let mut prefetch_min_run = memserve::PREFETCH_MIN_RUN_DEFAULT;
    let mut prefetch_all = false;
    let mut i = 0;
    while i < head.len() {
        let val = |i: usize| -> Result<&String> {
            head.get(i + 1)
                .ok_or_else(|| bad_usage("flag missing its value"))
        };
        match head[i].as_str() {
            "--pool" => {
                ctl = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--ram-size-mib" => {
                ram_mib = Some(
                    val(i)?
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n >= 1)
                        .ok_or_else(|| bad_usage("--ram-size-mib: not a number >= 1"))?,
                );
                i += 2;
            }
            "--qmp" => {
                qmp = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--ready" => {
                ready = Some(PathBuf::from(val(i)?));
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
            "--prefetch-min-run" => {
                prefetch_min_run = val(i)?
                    .parse()
                    .map_err(|_| bad_usage("--prefetch-min-run: not a number"))?;
                i += 2;
            }
            "--prefetch-all" => {
                prefetch_all = true;
                i += 1;
            }
            "--stream" | "--hints" | "--hints-file" | "--prefault" => {
                return Err(bad_usage(&format!(
                    "'{}' is an assign-message field in pool mode, not a CLI flag",
                    head[i]
                )));
            }
            other => return Err(bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let (ctl, ram_mib, qmp, ready) = (
        ctl.ok_or_else(|| bad_usage("missing --pool"))?,
        ram_mib.ok_or_else(|| bad_usage("missing --ram-size-mib"))?,
        qmp.ok_or_else(|| bad_usage("missing --qmp"))?,
        ready.ok_or_else(|| bad_usage("missing --ready"))?,
    );
    let ram_bytes = ram_mib
        .checked_mul(1 << 20)
        .ok_or_else(|| bad_usage("--ram-size-mib: too large"))?;

    let mut log = |line: &str| eprintln!("memsnap serve: {line}");
    // Pool phase a: the snapshot-free prefix. The slot's RAM size stands in
    // for the manifest block's used_length — the manifest doesn't exist
    // until the assign.
    let mut prefix = memserve::serve_spawn_prefix(ram_bytes, &qemu_argv, &mut log)?;

    // Pool phase b: publish + wait. The ctl listener is bound ONLY now, so
    // a completed connect(2) on it is the pool manager's slot-ready signal
    // (its existence proves the registration is live). One-shot: a single
    // connection is accepted, then the listener is dropped.
    if ctl.exists() {
        if let Err(e) = std::fs::remove_file(&ctl) {
            return Err(pool_die(None, &mut prefix, CasError::Io(e)));
        }
    }
    let listener = match UnixListener::bind(&ctl) {
        Ok(l) => l,
        Err(e) => return Err(pool_die(None, &mut prefix, CasError::Io(e))),
    };
    let (conn, _) = match listener.accept() {
        Ok(c) => c,
        Err(e) => return Err(pool_die(None, &mut prefix, CasError::Io(e))),
    };
    let mut cr = match conn.try_clone() {
        Ok(r) => r,
        Err(e) => return Err(pool_die(None, &mut prefix, CasError::Io(e))),
    };
    let mut cw = conn;
    drop(listener);

    // Pool phase c: the assign. Everything up to the serve loop validates
    // loud — the child has been registered-but-unserved since the prefix,
    // so an assign that can't serve must kill it, never stall it.
    let assign =
        match memserve::read_ctl_line(&mut cr).and_then(|l| memserve::PoolAssign::parse(&l)) {
        Ok(a) => a,
        Err(e) => return Err(pool_die(Some(&mut cw), &mut prefix, e)),
    };
    if assign.prefault && assign.hints.is_none() && assign.hints_file.is_none() {
        return Err(pool_die(
            Some(&mut cw),
            &mut prefix,
            bad_usage("assign.prefault requires hints or hints_file"),
        ));
    }
    // fetch/proxy: the assign's fields override the slot's CLI defaults.
    let fetch = assign.fetch.clone().or(fetch);
    let proxy = assign.proxy.clone().or(proxy);
    if proxy.is_some() && fetch.is_none() {
        return Err(pool_die(
            Some(&mut cw),
            &mut prefix,
            bad_usage("assign.proxy (or --proxy) without a fetch target"),
        ));
    }
    let Some(mhash) = hex_to_hash_strict(&assign.manifest) else {
        return Err(pool_die(
            Some(&mut cw),
            &mut prefix,
            bad_usage("assign.manifest: invalid hash hex"),
        ));
    };

    // The store/manifest/hints half — serve_cmd's two arms, with the
    // assign's fields in place of the positionals/flags.
    let built = (|| {
        if let Some(url) = fetch {
            let Some((base, name)) = url.rsplit_once('/') else {
                return Err(bad_usage("--fetch: artifact URL has no '/'"));
            };
            if name.is_empty() {
                return Err(bad_usage("--fetch: artifact URL ends in '/'"));
            }
            // A fresh target needs no preparation: a root that does not
            // exist at all is created as a pack-layout store (an existing
            // root keeps MemStore::open's layout guard). p117: the version
            // follows the creation-time compression default.
            if !assign.store.exists() {
                std::fs::create_dir_all(&assign.store).map_err(CasError::Io)?;
                let ver: &[u8; 2] = if agentvfs::pack_store::default_compress() {
                    agentvfs::pack_store::PACK_VERSION_COMPRESSED
                } else {
                    agentvfs::pack_store::PACK_VERSION
                };
                std::fs::write(assign.store.join("version"), ver).map_err(CasError::Io)?;
            }
            let mut store = MemStore::open(&assign.store)?;
            let src = CurlSource {
                base: base.to_string(),
                proxy,
            };
            // Pre-warm: manifest + tail eagerly (the serve cannot map one
            // fault without the manifest); chunks lazily, on fault.
            let (m, area, pre) = fetch_prefix(&mhash, name, &src, &mut store)?;
            let hints = load_serve_hints(
                &mut store,
                assign.hints.as_deref(),
                assign.hints_file.as_deref(),
                &mhash,
                &m,
            )?;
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
                area,
                window,
                std::sync::Arc::clone(&stats),
                Box::new(|line: &str| eprintln!("memsnap serve: {line}")),
            ));
            Ok((m, chunks, Some(stats), hints))
        } else {
            let mut store = MemStore::open(&assign.store)?;
            let m = memserve::load_manifest(&store, &mhash)?;
            let hints = load_serve_hints(
                &mut store,
                assign.hints.as_deref(),
                assign.hints_file.as_deref(),
                &mhash,
                &m,
            )?;
            Ok((
                m,
                memserve::shared_chunks(memserve::LocalChunks::new(store)),
                None,
                hints,
            ))
        }
    })();
    let (m, chunks, fetch_stats, hints) = match built {
        Ok(t) => t,
        Err(e) => return Err(pool_die(Some(&mut cw), &mut prefix, e)),
    };

    let Some(blk) = m
        .blocks
        .iter()
        .find(|b| b.name == assign.lazy_block.as_bytes())
    else {
        return Err(pool_die(
            Some(&mut cw),
            &mut prefix,
            bad_usage(&format!(
                "assign.lazy_block '{}' not in the manifest",
                assign.lazy_block
            )),
        ));
    };
    let blk_index = m
        .blocks
        .iter()
        .position(|b| b.name == assign.lazy_block.as_bytes())
        .expect("found above");
    // The slot/snapshot shape pin: the served block must span exactly the
    // RAM the prefix registered — a wrong-snapshot assign would otherwise
    // surface as missing-page kills mid-serve.
    if blk.used_length != ram_bytes {
        return Err(pool_die(
            Some(&mut cw),
            &mut prefix,
            bad_usage(&format!(
                "assign.lazy_block '{}': used_length {} != the slot's --ram-size-mib ({} bytes)",
                assign.lazy_block, blk.used_length, ram_bytes
            )),
        ));
    }
    let blk = blk.clone();
    if let Err(e) = std::fs::File::open(&assign.light_stream) {
        return Err(pool_die(
            Some(&mut cw),
            &mut prefix,
            CasError::InvalidInput(format!(
                "assign.light_stream {}: {e}",
                assign.light_stream.display()
            )),
        ));
    }

    let opts = memserve::ServeChildOpts {
        readahead,
        hints,
        prefault: assign.prefault,
        prefetch_min_run,
        prefetch_all,
    };
    // The slot's warm starts at assign — the manifest/block it warms
    // against didn't exist before (spawn_prefetch_thread's doc).
    let prefault_tx = memserve::spawn_prefetch_thread(&chunks, &blk, &opts);
    // The ok reply rides the ready file: it goes out from inside the tail,
    // right after the ready write, so a received ok implies a live serve.
    let mut ok_sent = false;
    let tail = {
        let ok_line = memserve::pool_reply_ok(&ready);
        let w = &mut cw;
        let ok_sent_ref = &mut ok_sent;
        let on_ready: Box<dyn FnOnce() + '_> = Box::new(move || {
            let _ = w.write_all(ok_line.as_bytes());
            let _ = w.write_all(b"\n");
            let _ = w.flush();
            *ok_sent_ref = true;
        });
        memserve::serve_assign_tail(
            prefix,
            &m,
            &blk,
            blk_index,
            &qmp,
            &assign.light_stream,
            &ready,
            std::sync::Arc::clone(&chunks),
            &opts,
            prefault_tx,
            Some(on_ready),
            &mut log,
        )
    };
    let outcome = match tail {
        Ok(o) => o,
        Err(e) => {
            // A failure before the ready write still owes the manager the
            // loud reply; after it, ok already went out and the nonzero
            // exit is the signal (the direct arm's semantics).
            if !ok_sent {
                let line = memserve::pool_reply_err(&e.to_string());
                let _ = cw.write_all(line.as_bytes());
                let _ = cw.write_all(b"\n");
                let _ = cw.flush();
            }
            return Err(e);
        }
    };
    println!(
        "SERVED faults={} pages={} bytes={} extents={}",
        outcome.stats.faults,
        outcome.stats.pages_served,
        outcome.stats.bytes_served,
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
                let v = args.get(i + 1).ok_or_else(|| {
                    CasError::InvalidInput("memsnap split: flag missing its value".into())
                })?;
                threads = v.parse().ok().filter(|n| *n >= 1).ok_or_else(|| {
                    CasError::InvalidInput(
                        "memsnap split: --hash-threads wants a number >= 1".into(),
                    )
                })?;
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
            args.get(i + 1).ok_or_else(|| {
                CasError::InvalidInput("memsnap join: flag missing its value".into())
            })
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

fn cm_bad_usage(what: &str) -> CasError {
    CasError::InvalidInput(format!("memsnap compact-meta: {what}"))
}

/// p69: `memsnap compact-meta --store <dir> [--min-reclaim-mb <n>]` — drop
/// meta.log's dead prefix (the envelopes both .idx tables already cover)
/// and rebase the caches onto the shortened file (PackStore::compact_meta's
/// crash-safe ordering; data.pack/mem.pack untouched). The store must be
/// quiesced: no daemon, split, or serve leg live on it (there is no flock
/// — operator discipline). Default min-reclaim: 64 MiB.
fn compact_meta_cmd(args: &[String]) -> Result<()> {
    let mut store: Option<PathBuf> = None;
    let mut min_reclaim_mb: u64 = 64;
    let mut i = 2; // args[1] = "compact-meta"
    while i < args.len() {
        let val = |i: usize| -> Result<&String> {
            args.get(i + 1)
                .ok_or_else(|| cm_bad_usage("flag missing its value"))
        };
        match args[i].as_str() {
            "--store" => {
                store = Some(PathBuf::from(val(i)?));
                i += 2;
            }
            "--min-reclaim-mb" => {
                min_reclaim_mb = val(i)?
                    .parse()
                    .map_err(|_| cm_bad_usage("--min-reclaim-mb: not a number"))?;
                i += 2;
            }
            other => return Err(cm_bad_usage(&format!("unknown flag '{other}'"))),
        }
    }
    let store = store.ok_or_else(|| cm_bad_usage("missing --store"))?;
    // An existing store only (MemStore::open's strictness): init_layout
    // would happily CREATE a missing one.
    std::fs::read(store.join("version")).map_err(CasError::Io)?;
    let os = ObjectStore::new_pack(&store);
    os.init_layout()?;
    match os.compact_meta(min_reclaim_mb.saturating_mul(1024 * 1024))? {
        CompactMetaOutcome::Done(r) => println!(
            "COMPACTED cutoff={} reclaimed={} meta_len={} carried_heads={} mem_b_len={}->{} data_b_len={}->{} version={}->{}",
            r.cutoff,
            r.reclaimed,
            r.meta_len,
            r.carried_heads,
            r.mem_b_len.0,
            r.mem_b_len.1,
            r.data_b_len.0,
            r.data_b_len.1,
            r.version.0,
            r.version.1,
        ),
        CompactMetaOutcome::Noop(reason) => println!("NOTHING TO DO: {reason}"),
    }
    Ok(())
}

/// `memsnap bundle-export <commit-hex> <store-root> <out-file>` — the
/// AVPB0001 FS+Mem commit bundle (Phase: runtime-linked transfer). The
/// store root must hold BOTH the pack layout (commits/trees/blobs) and the
/// mem layout (mem.pack) — they share one root by construction. Prints
/// `BUNDLE bytes=... fs_objects=... mem_records=... refs=<n>`.
fn bundle_export_cmd(args: &[String]) -> Result<()> {
    let [commit_hex, root, out_path] = match args.get(2..5) {
        Some(slice) => [slice[0].as_str(), slice[1].as_str(), slice[2].as_str()],
        None => usage(),
    };
    let root_hash = hex_to_hash_strict(commit_hex).ok_or_else(|| {
        CasError::InvalidInput("memsnap bundle-export: invalid commit hash hex".into())
    })?;
    let out = std::fs::File::create(out_path)
        .map_err(|e| CasError::InvalidInput(format!("create {out_path}: {e}")))?;
    let mut w = BufWriter::new(out);
    let store = ObjectStore::new_pack(Path::new(root));
    let mem = MemStore::open(Path::new(root))?;
    let outcome = agentvfs::transfer::export_commit_bundle(&store, &mem, &root_hash, &mut w)?;
    println!(
        "BUNDLE bytes={} fs_objects={} mem_records={} refs={}",
        outcome.bundle_bytes,
        outcome.fs.stats.objects,
        outcome.mem_records,
        outcome.runtime_refs.len()
    );
    Ok(())
}

/// `memsnap bundle-fetch <commit-hex> <artifact-path|url> <store-root> <ref>
/// [--expected-old <hex>] [--proxy <url>] [--min-run <bytes>]` — Range fetch
/// of an AVPB bundle into the store pair (pack + mem share the root), the
/// full FS+Mem closure verified and the memory committed before the ref CAS.
/// Prints `FETCHED objects=... present=... ranges=... bytes=... refs=<n>`.
fn bundle_fetch_cmd(args: &[String]) -> Result<()> {
    let mut positional: Vec<&str> = Vec::new();
    let mut expected_old: Option<Hash> = None;
    let mut proxy: Option<String> = None;
    let mut min_run = 1u64;
    let mut i = 2;
    while i < args.len() {
        let val = |i: usize| -> Result<&String> {
            args.get(i + 1).ok_or_else(|| {
                CasError::InvalidInput("memsnap bundle-fetch: flag missing its value".into())
            })
        };
        match args[i].as_str() {
            "--expected-old" => {
                let v = val(i)?.clone();
                expected_old = Some(hex_to_hash_strict(&v).ok_or_else(|| {
                    CasError::InvalidInput(
                        "memsnap bundle-fetch: --expected-old: invalid hash hex".into(),
                    )
                })?);
                i += 2;
            }
            "--proxy" => {
                proxy = Some(val(i)?.clone());
                i += 2;
            }
            "--min-run" => {
                min_run = val(i)?.parse().map_err(|_| {
                    CasError::InvalidInput("memsnap bundle-fetch: --min-run: not a number".into())
                })?;
                i += 2;
            }
            other => {
                positional.push(other);
                i += 1;
            }
        }
    }
    let [commit_hex, location, root, remote_ref] = match positional.as_slice() {
        [a, b, c, d] => [*a, *b, *c, *d],
        _ => usage(),
    };
    let root_hash = hex_to_hash_strict(commit_hex).ok_or_else(|| {
        CasError::InvalidInput("memsnap bundle-fetch: invalid commit hash hex".into())
    })?;
    let store = ObjectStore::new_pack(Path::new(root));
    let mut mem = MemStore::open(Path::new(root))?;
    // The fetch appends records: hold the p70 append epoch so this
    // instance's cursor is repaired against a live daemon's mem half.
    let _epoch = mem.begin_append_epoch()?;
    let outcome = if location.contains("://") {
        let (base, name) = location
            .rsplit_once('/')
            .ok_or_else(|| CasError::InvalidInput("memsnap bundle-fetch: URL has no '/'".into()))?;
        if name.is_empty() {
            return Err(CasError::InvalidInput(
                "memsnap bundle-fetch: URL ends in '/'".into(),
            ));
        }
        let src = agentvfs::memsnap::CurlSource {
            base: base.to_string(),
            proxy,
        };
        agentvfs::transfer::fetch_commit_bundle(
            &store,
            &mut mem,
            &src,
            name,
            &root_hash,
            remote_ref,
            expected_old,
            min_run,
        )?
    } else {
        let src = agentvfs::transfer::FileArtifactSource::open(Path::new(location))?;
        agentvfs::transfer::fetch_commit_bundle(
            &store,
            &mut mem,
            &src,
            "",
            &root_hash,
            remote_ref,
            expected_old,
            min_run,
        )?
    };
    println!(
        "FETCHED objects={} present={} ranges={} bytes={} refs={}",
        outcome.transfer.stats.objects,
        outcome.transfer.stats.objects_present,
        outcome.ranges_fetched,
        outcome.bytes_fetched,
        outcome.runtime_refs.len()
    );
    Ok(())
}

/// `memsnap manifest-head <manifest-hex> <store-root> [--parent-store <dir>]`:
/// the read-only head probe, resolving the manifest nearest-first through
/// the primary store and optional read-only parent layers.
fn manifest_head_cmd(args: &[String]) -> Result<()> {
    let mut parent_stores: Vec<PathBuf> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--parent-store" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    CasError::InvalidInput(
                        "memsnap manifest-head: --parent-store missing its value".into(),
                    )
                })?;
                parent_stores.push(PathBuf::from(value));
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(CasError::InvalidInput(format!(
                    "memsnap manifest-head: unknown flag '{other}'"
                )));
            }
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    if positional.len() != 2 {
        return Err(CasError::InvalidInput(
            "memsnap manifest-head: want <manifest-hex> <store-root> [--parent-store <dir>]".into(),
        ));
    }
    let mhash = hex_to_hash_strict(&positional[0])
        .ok_or_else(|| CasError::InvalidInput("memsnap: invalid manifest hash hex".into()))?;
    let layers = memserve::open_memory_layers_read_only(Path::new(&positional[1]), &parent_stores)?;
    let (store, parent_layers) = layers
        .split_first()
        .expect("read-only layered open returns the primary");
    let head = memserve::manifest_head_layered(store, parent_layers, &mhash)?;
    println!(
        "{}",
        serde_json::json!({
            "version": head.version,
            "depth": head.depth,
            "parent": head.parent.map(|p| hash_to_hex(&p)),
            "tail": hash_to_hex(&head.tail_hash),
            "fs_root": hash_to_hex(&head.fs_root),
            "branch": head.branch,
            "pages": head.page_count,
            "blocks": head.block_count,
        })
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }
    let result = match args[1].as_str() {
        "split" if args.len() > 2 && args[2] == "--firecracker" => fc_split_cmd(&args),
        "prefault-plan" if args.len() > 2 && args[2] == "--firecracker" => prefault_plan_cmd(&args),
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
                .map(|out| {
                    // The artifact's OWN manifest hash: a v4 source resolves
                    // to a dense v3 artifact whose mman hash differs from
                    // the source mhash (the explicit cross-host contract —
                    // fetch URLs / adoption / artifact filenames use THIS
                    // one; the source vmstate/light identities keep the
                    // source's).
                    println!(
                        "EXPORTED bytes={} artifact_mhash={}",
                        out.bytes,
                        hash_to_hex(&out.manifest)
                    );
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
        "extract-tail" if args.len() == 5 => {
            let mhash = match hex_to_hash_strict(&args[2]) {
                Some(h) => h,
                None => {
                    eprintln!("memsnap: invalid manifest hash hex");
                    return ExitCode::FAILURE;
                }
            };
            MemStore::open(Path::new(&args[3]))
                .and_then(|store| extract_tail(&store, &mhash))
                .and_then(|bytes| {
                    std::fs::write(&args[4], &bytes)
                        .map_err(CasError::Io)
                        .map(|_| println!("EXTRACTED bytes={}", bytes.len()))
                })
        }
        "manifest-head" => manifest_head_cmd(&args),
        "dump-manifest" if args.len() == 4 => {
            // Read-only inspection: resolve one mman record (a v4 chain
            // expands through its parents) and print one
            // `<global-slot>\t<chunk-hash-hex>` line per page slot, with a
            // `# zero=<hex> fs_root=<hex> branch=<name> blocks=<n>` header.
            // The recurrence classifier (scripts/spike/mot-recurrence.py)
            // diffs these dumps across a checkpoint chain.
            let mhash = match hex_to_hash_strict(&args[2]) {
                Some(h) => h,
                None => {
                    eprintln!("memsnap: invalid manifest hash hex");
                    return ExitCode::FAILURE;
                }
            };
            MemStore::open(Path::new(&args[3])).and_then(|store| {
                let m = agentvfs::memsnap::load_manifest(&store, &mhash)?;
                println!(
                    "# zero={} fs_root={} branch={} blocks={}",
                    hash_to_hex(&zero_chunk_hash()),
                    hash_to_hex(&m.fs_root),
                    m.branch,
                    m.blocks.len()
                );
                let stdout = std::io::stdout();
                let mut out = BufWriter::new(stdout.lock());
                let mut slot = 0u64;
                for blk in &m.blocks {
                    for h in &blk.page_hashes {
                        writeln!(out, "{slot}\t{}", hash_to_hex(h)).map_err(CasError::Io)?;
                        slot += 1;
                    }
                }
                out.flush().map_err(CasError::Io)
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
        "serve" if args.len() > 2 && args[2] == "--pool" => serve_pool_cmd(&args),
        "serve" => serve_cmd(&args),
        "compact-meta" => compact_meta_cmd(&args),
        "bundle-export" if args.len() == 5 => bundle_export_cmd(&args),
        "bundle-fetch" => bundle_fetch_cmd(&args),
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

#[cfg(test)]
mod tests {
    //! The --dirty-bitmap and --defer-land flags' rejection cases: both
    //! contract knobs are live+incremental forms ONLY — every other
    //! combination is a loud usage error before any file is opened or the
    //! VM read.
    use super::fc_split_cmd;

    fn run(args: &[&str]) -> String {
        let argv: Vec<String> = std::iter::once("memsnap")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect();
        fc_split_cmd(&argv).err().expect("must fail").to_string()
    }

    #[test]
    fn dirty_bitmap_requires_live() {
        let e = run(&[
            "split",
            "--firecracker",
            "--dirty-bitmap",
            "/tmp/dirty.json",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
            "--incremental",
        ]);
        assert!(e.contains("--dirty-bitmap requires --live"), "{e}");
    }

    #[test]
    fn dirty_bitmap_requires_incremental() {
        let e = run(&[
            "split",
            "--firecracker",
            "--live",
            "--pid",
            "1",
            "--memfd-fd",
            "3",
            "--mem-size",
            "4096",
            "--dirty-bitmap",
            "/tmp/dirty.json",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
        ]);
        assert!(e.contains("--dirty-bitmap requires --incremental"), "{e}");
    }

    #[test]
    fn dirty_bitmap_requires_parent_manifest() {
        let e = run(&[
            "split",
            "--firecracker",
            "--live",
            "--pid",
            "1",
            "--memfd-fd",
            "3",
            "--mem-size",
            "4096",
            "--dirty-bitmap",
            "/tmp/dirty.json",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
            "--incremental",
        ]);
        assert!(
            e.contains("--dirty-bitmap requires --parent-manifest"),
            "{e}"
        );
    }

    #[test]
    fn dirty_bitmap_requires_its_value() {
        let e = run(&[
            "split",
            "--firecracker",
            "--live",
            "--pid",
            "1",
            "--memfd-fd",
            "3",
            "--mem-size",
            "4096",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
            "--dirty-bitmap",
        ]);
        assert!(e.contains("flag missing its value"), "{e}");
    }

    #[test]
    fn parent_manifest_still_requires_incremental() {
        // the pre-existing rule is unchanged by the new flag
        let e = run(&[
            "split",
            "--firecracker",
            "--live",
            "--pid",
            "1",
            "--memfd-fd",
            "3",
            "--mem-size",
            "4096",
            "--parent-manifest",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
        ]);
        assert!(
            e.contains("--parent-manifest requires --incremental"),
            "{e}"
        );
    }

    #[test]
    fn defer_land_requires_live() {
        let e = run(&[
            "split",
            "--firecracker",
            "--defer-land",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
            "--incremental",
        ]);
        assert!(e.contains("--defer-land requires --live"), "{e}");
    }

    #[test]
    fn defer_land_requires_incremental() {
        let e = run(&[
            "split",
            "--firecracker",
            "--live",
            "--pid",
            "1",
            "--memfd-fd",
            "3",
            "--mem-size",
            "4096",
            "--defer-land",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
        ]);
        assert!(e.contains("--defer-land requires --incremental"), "{e}");
    }

    #[test]
    fn maps_fd_requires_live() {
        let e = run(&[
            "split",
            "--firecracker",
            "--maps-fd",
            "3",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
            "--incremental",
        ]);
        assert!(e.contains("--maps-fd requires --live"), "{e}");
    }

    #[test]
    fn maps_fd_requires_its_value() {
        let e = run(&[
            "split",
            "--firecracker",
            "--live",
            "--pid",
            "1",
            "--memfd-fd",
            "3",
            "--mem-size",
            "4096",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
            "--incremental",
            "--maps-fd",
        ]);
        assert!(e.contains("flag missing its value"), "{e}");
    }

    #[test]
    fn defer_land_rejects_the_mem_file_source() {
        let e = run(&[
            "split",
            "--firecracker",
            "--live",
            "--pid",
            "1",
            "--memfd-fd",
            "3",
            "--mem-size",
            "4096",
            "--defer-land",
            "--mem-file",
            "/tmp/mem",
            "--vmstate",
            "/tmp/vmstate",
            "--store",
            "/tmp/store",
            "--fs-root",
            "none",
            "--incremental",
        ]);
        assert!(e.contains("--defer-land is a live-split mode"), "{e}");
    }
}

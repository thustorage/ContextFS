//! Census detail stream (spike instrumentation, 2026-08-28): per-handle
//! chain records and a lookup path-depth histogram, sizing the fs-arm
//! op-count levers (FOPEN_NOFLUSH scope, no_opendir revival, compound/walk
//! fusion). The aggregate census (census.rs) answers "how many of each op";
//! this answers "what does one opened file cost end-to-end" and "how deep
//! are positive lookups" — the two numbers the lever sizing needs.
//!
//! Armed by `AGENTVFS_CENSUS_DETAIL=1` WITH the census armed
//! (`AGENTVFS_CENSUS_DIR` set — chain lines ride its file). Disarmed = one
//! atomic load + branch per call site, no allocation. This is spike
//! instrumentation, not a record config: the chain path takes two mutexes
//! per open/release and a write+flush per release (~150 ms/step at the
//! dig's ~21k releases — recorded as spike overhead, never gated on).
//!
//! Line shapes (same JSONL file as the census):
//!   {"type":"chain","mono_ms":M,"ino":I,"ro":0|1,"base":0|1,"reads":R,
//!    "rbytes":B,"writes":W,"wbytes":WB,"held_ms":H}
//! Snap lines gain a "detail" object:
//!   "detail":{"lu_depth":[d0..d11],"chains":N}
//! lu_depth buckets: [0] = parent depth unknown (post-swap residue),
//! [1..=10] = path depth, [11] = deeper. Depth state is rebuilt lazily from
//! lookups and cleared on tree swaps; a swapped lineage's surviving inodes
//! re-enter at their next lookup as parent-unknown (recorded skew).
//!
//! Sizing reads:
//! - NOFLUSH scope = flush.ro gauge / total flush (stage counters).
//! - Compound-fusion scope = chain lines with ro=1, writes=0,
//!   rbytes <= threshold.
//! - Walk-fusion scope = sum over depth buckets of (d-1)*count / total
//!   positive lookups.
//!
//! p75 TTL-lever sizing (2026-08-29): two more line shapes pricing the
//! revalidation class (the p74 §4bh top count class — lookup+getattr 29%
//! of ops). Both timeouts are currently 1.0 s (vfs.rs defaults), so the
//! sizing question is the repetition structure BEYOND 1 s:
//!   {"type":"lk","mono_ms":M,"h":H,"miss":0|1}   per genuine lookup exit
//!   {"type":"ga","mono_ms":M,"ino":I}            per genuine getattr
//! H = FNV-1a(swap_epoch || parent || name) — the epoch (bumped by
//! clear_depth) keeps a reminted parent id from conflating two dirs across
//! a tree swap. The offline report simulates cached-entry absorption at
//! candidate TTLs (window anchored at the last SERVED arrival — a hit does
//! not extend a dentry's timeout). Probe-class exits (rb_pack, dot
//! entries) are excluded, matching the stage-gauge semantics.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Arms the detail stream; requires the census itself armed (the chain
/// lines are written through the census file).
pub const ENV_DETAIL: &str = "AGENTVFS_CENSUS_DETAIL";

struct Chain {
    ro: bool,
    base: bool,
    reads: u32,
    rbytes: u64,
    writes: u32,
    wbytes: u64,
    t0: Instant,
}

struct Detail {
    chains: Mutex<HashMap<u64, Chain>>,
    /// inode -> path depth (children of the mount root = 1).
    depth: Mutex<HashMap<u64, u16>>,
    /// [0] parent-unknown, [1..=10] depth, [11] deeper than 10.
    depth_hist: [AtomicU64; 12],
    chains_emitted: AtomicU64,
    /// p75: tree-swap epoch mixed into the lookup name hash (a reminted
    /// parent id after a swap must not join the pre-swap name stream).
    epoch: AtomicU64,
}

static DETAIL: OnceLock<Option<Detail>> = OnceLock::new();

fn get() -> Option<&'static Detail> {
    DETAIL
        .get_or_init(|| {
            let armed = std::env::var(ENV_DETAIL).as_deref() == Ok("1")
                && crate::census::get().is_some();
            armed.then(|| Detail {
                chains: Mutex::new(HashMap::new()),
                depth: Mutex::new(HashMap::new()),
                depth_hist: Default::default(),
                chains_emitted: AtomicU64::new(0),
                epoch: AtomicU64::new(0),
            })
        })
        .as_ref()
}

/// True when the detail stream is armed (cheap gate for call sites that
/// would otherwise build arguments).
pub fn armed() -> bool {
    get().is_some()
}

/// Open of a real handle (RB_PACK/O_PATH never reach here).
pub fn open(handle: u64, ro: bool, base: bool) {
    if let Some(d) = get() {
        d.chains.lock().unwrap().insert(
            handle,
            Chain {
                ro,
                base,
                reads: 0,
                rbytes: 0,
                writes: 0,
                wbytes: 0,
                t0: Instant::now(),
            },
        );
    }
}

pub fn read(handle: u64, bytes: u64) {
    if let Some(d) = get() {
        if let Some(c) = d.chains.lock().unwrap().get_mut(&handle) {
            c.reads += 1;
            c.rbytes += bytes;
        }
    }
}

pub fn write_req(handle: u64, bytes: u64) {
    if let Some(d) = get() {
        if let Some(c) = d.chains.lock().unwrap().get_mut(&handle) {
            c.writes += 1;
            c.wbytes += bytes;
        }
    }
}

/// Last-close of a handle: emit the chain record. `ino` is the FUSE inode
/// from the release request (joins against the depth stream offline).
pub fn release(handle: u64, ino: u64) {
    if let Some(d) = get() {
        let c = d.chains.lock().unwrap().remove(&handle);
        if let (Some(c), Some(census)) = (c, crate::census::get()) {
            d.chains_emitted.fetch_add(1, Ordering::Relaxed);
            census.write_event(&format!(
                "{{\"type\":\"chain\",\"mono_ms\":{},\"ino\":{},\"ro\":{},\"base\":{},\"reads\":{},\"rbytes\":{},\"writes\":{},\"wbytes\":{},\"held_ms\":{}}}",
                census.event_mono_ms(),
                ino,
                c.ro as u8,
                c.base as u8,
                c.reads,
                c.rbytes,
                c.writes,
                c.wbytes,
                c.t0.elapsed().as_millis()
            ));
        }
    }
}

/// Successful positive lookup: record the child's path depth. The negative
/// (inode:0) and error exits never reach here.
pub fn lookup_ok(parent: u64, child: u64) {
    if let Some(d) = get() {
        let mut depth = d.depth.lock().unwrap();
        let d_child = if parent == crate::inode_table::ROOT_ID {
            Some(1)
        } else {
            depth.get(&parent).map(|p| p.saturating_add(1))
        };
        match d_child {
            Some(dv) => {
                depth.insert(child, dv);
                d.depth_hist[(dv as usize).min(11)].fetch_add(1, Ordering::Relaxed);
            }
            // Post-swap residue: the parent survived with no depth record.
            None => {
                d.depth_hist[0].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Inode eviction: drop the depth entry so a re-minted id re-derives.
pub fn forget(ino: u64) {
    if let Some(d) = get() {
        d.depth.lock().unwrap().remove(&ino);
    }
}

/// Tree swap (rollback/branch-select rebuild): the inode table resets, so
/// depth state is invalid — clear it rather than serve stale depths.
pub fn clear_depth() {
    if let Some(d) = get() {
        d.depth.lock().unwrap().clear();
        d.epoch.fetch_add(1, Ordering::Relaxed);
    }
}

/// p75: FNV-1a over the swap epoch, parent id, and the name bytes — the
/// repetition key for the lookup TTL sizing (a hash, never the path: the
/// stream is a spike artifact and guest paths stay out of it).
fn name_hash(epoch: u64, parent: u64, name: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in epoch
        .to_le_bytes()
        .into_iter()
        .chain(parent.to_le_bytes())
        .chain(name.iter().copied())
    {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// p75: one genuine lookup exit (miss or hit). Probe-class exits (rb_pack,
/// dot entries) never reach here, matching the stage gauges.
pub fn lookup_name(parent: u64, name: &[u8], miss: bool) {
    if let Some(d) = get() {
        if let Some(census) = crate::census::get() {
            let h = name_hash(d.epoch.load(Ordering::Relaxed), parent, name);
            census.write_event(&format!(
                "{{\"type\":\"lk\",\"mono_ms\":{},\"h\":{},\"miss\":{}}}",
                census.event_mono_ms(),
                h,
                miss as u8
            ));
        }
    }
}

/// p75: one genuine getattr arrival (the attr-TTL sizing stream).
/// p75b: carries the mode so the report can split dirs from files — the
/// §4bi storm attribution (dir-attr invalidation on child mutations vs
/// file attr_version races) decides which kernel patch the lever is.
pub fn getattr_req(ino: u64, mode: u32) {
    if let Some(d) = get() {
        let _ = d;
        if let Some(census) = crate::census::get() {
            census.write_event(&format!(
                "{{\"type\":\"ga\",\"mono_ms\":{},\"ino\":{},\"mode\":{}}}",
                census.event_mono_ms(),
                ino,
                mode
            ));
        }
    }
}

/// p81: fh0 readdir/readdirplus dir-cache miss, carrying the dir inode (the
/// mandatory-cache site in `dir_entries_fh0`; the inert 17-O knob path is
/// not instrumented). Repeat misses on one inode = invalidation-re-touch
/// (the cache never evicts — unbounded, version/epoch-checked), first miss
/// on an inode ≈ first touch: the split prices the patch-vs-drop lever.
pub fn opendir_miss(ino: u64) {
    if let Some(d) = get() {
        let _ = d;
        if let Some(census) = crate::census::get() {
            census.write_event(&format!(
                "{{\"type\":\"om\",\"mono_ms\":{},\"ino\":{}}}",
                census.event_mono_ms(),
                ino
            ));
        }
    }
}

/// Extra snap fields, or None when disarmed (the snap line is unchanged).
pub fn snap_fields() -> Option<String> {
    let d = get()?;
    let hist: Vec<String> = d
        .depth_hist
        .iter()
        .map(|b| b.load(Ordering::Relaxed).to_string())
        .collect();
    Some(format!(
        "\"lu_depth\":[{}],\"chains\":{}",
        hist.join(","),
        d.chains_emitted.load(Ordering::Relaxed)
    ))
}

#[cfg(test)]
mod tests {
    // The process-global detail state can arm at most once per test binary
    // and depends on the census global (which test binaries never arm), so
    // these tests exercise only the disarmed contract — the armed path is
    // covered by the p72 spike dig's offline analysis.
    use super::*;

    #[test]
    fn disarmed_is_noop_and_never_panics() {
        assert!(!armed());
        open(7, true, true);
        read(7, 4096);
        write_req(7, 4096);
        release(7, 42);
        lookup_ok(1, 2);
        forget(2);
        clear_depth();
        lookup_name(1, b"no-such-file", true);
        getattr_req(2, 0o40755);
        assert!(snap_fields().is_none());
    }
}

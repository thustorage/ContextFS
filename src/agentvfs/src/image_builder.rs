//! Phase 25 block-hybrid: the async base-image builder and the checkpoint
//! harvest driver (spec:
//! docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md
//! §2/§4). CAS remains the sole source of truth; images are LOCAL derived
//! artifacts, content-keyed `base-<roothash>.img` under the configured
//! images_dir, never shipped across hosts (a cross-host child rebuilds from
//! the fetched CAS store).
//!
//! One build:
//!   1. `AgentVfs::new_view` pins a read-only view at the committed root
//!      (RO pack open, WorkingTree rebuilt from `root`, no threads, no
//!      scratch wipe) — the walk races nothing, and a lagging build can
//!      never mix generations.
//!   2. The committed merged view is materialized to a staging dir through
//!      the crate's own FileSystem read path (the S-c spike's
//!      store_materialize route — the serve path minus kernel transport).
//!      Hardlinks (equal st_ino) are re-linked, fifos mkfifo'd, sockets
//!      bound; real device nodes CANNOT be staged unprivileged and fail
//!      loudly (recorded deficit — the agent-state base family carries
//!      none; the guest's /dev is devtmpfs at runtime).
//!   3. `mke2fs -d` populates a sparse image from staging (measured: mode
//!      and second-granularity mtime preserved; uid/gid copied from the
//!      staging files = the daemon's euid/egid — wrong for the guest).
//!      mke2fs -d drops nanosecond mtimes (recorded: image-arm mtimes are
//!      sec-exact; the CAS store keeps ns).
//!   4. One batched `debugfs -w -f` pass re-stamps i_uid/i_gid per entry
//!      whose owner differs from the daemon's euid/egid (46k cmd/s measured
//!      — the fsdig8-scale pass is ~2.3 s; total build stays under the S-c
//!      10 s kill bar).
//!   5. Atomic rename to the content key; staging wiped.
//!
//! The queue is latest-only: a checkpoint kicks the builder with the new
//! root; completed images are kept forever (content-keyed — a rollback to
//! an older root reuses its image). Build failures on the async path are
//! logged, never fatal to the checkpoint that already committed; the
//! synchronous `build_one` (the ensure-image verb) reports them.
//!
//! Phase 60b (build debounce, default-off `build_debounce_ms` knob): the
//! worker holds a pending kick for a quiesce window before starting its
//! build — a kick landing during the hold replaces the root and resets the
//! quiet clock, so a commit burst produces ONE build of the last root,
//! started only after the stream goes quiet. Intermediate roots are never
//! started (the same drop-on-overwrite that already handles supersession;
//! `ensure_image` rebuilds on demand). The hold rides the speculative kick
//! path ONLY: `build_one` (the synchronous consumer) never debounces.
//!
//! Phase 61 (lazy build, default-off `lazy_build` knob): the speculative
//! kick itself is suppressed at its one site (`finish_checkpoint`) — no
//! async build ever starts, the worker stays parked, and a fork/restore
//! naming the root pays the synchronous `build_one` explicitly. Correctness
//! is untouched by construction: builds were always speculative (CAS is the
//! truth, images are derived), and `build_debounce_ms` is moot here (no
//! kicks ⇒ nothing to hold). Each suppressed kick debug-logs.
//!
//! Phase 57 (async harvest, default-off adapter knob): the checkpoint
//! harvest splits at the freeze point. `capture_upper` (in-verb, inside
//! the adapter's pause+freeze window) takes only the durable sparse copy —
//! the CAPTURED watermark (on-device by default; tmpfs-class when the p59c
//! capture_dir knob relocates it); `land_harvest` + the caller's serialize/
//! `write_ref`/`finish_checkpoint` (post-verb, while the guest runs)
//! complete the land — LANDED. The parse only ever reads the COPY, so
//! content safety is by construction; the ordering hazards (a racing
//! rollback/fork/branch_select/next commit) are closed by the control-
//! mutex force-land guard in `vfs.rs`. Crash between capture and land =
//! the checkpoint never existed: CAS untouched, no ref moved, and the
//! orphaned `.copy-*` is loudly discarded at the next daemon start.
//!
//! Paths under images_dir (daemon-owned artifacts):
//!   base-<hex>.img          content-keyed base images
//!   uppers/upper-<hex>.img  per-checkpoint sparse upper copies (state triple)
//!   .build-<hex>.img        in-flight image (never served until renamed)
//!   .staging-<hex>/         mke2fs staging
//!   .harvest-work/          harvest scratch (content dumps, cmdfiles)
//!   .cache/                 the builder views' own blobcache (never the
//!                           live daemon's filecache — one cache dir, two
//!                           readers, is not a supported nydus shape)
//! p59c relocation (block `capture_dir` knob, default off): the harvest
//!   staging copy (`uppers/.copy-<pid>`) and the `.harvest-work/` scratch
//!   move to a per-run `<capture_dir>/agentvfs-<pid>/` on another
//!   filesystem (typically tmpfs) — off the saturated images_dir device.
//!   The state triple's `uppers/upper-<hex>.img` leg NEVER moves:
//!   `finish_checkpoint` renames on-device, or sparse-copies back on EXDEV.
//! Adapter-owned (the daemon only ever READS through these symlinks):
//!   upper.img               -> the running VM's current upper
//!   base.ext4               -> the current generation's base image

#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, FileSystem, ZeroCopyWriter,
};

use crate::hash::{hash_to_hex, Hash};
use crate::inode_table::ROOT_ID;
use crate::upper_harvest::{self, HarvestStats};
use crate::vfs::{AgentVfs, AgentVfsMountConfig, BlockConfig};

/// In-image upper dir of the adapter's overlay layout.
const UPPER_DIR: &str = "/upper";

/// One image build's accounting (the ensure-image verb's payload).
#[derive(Clone, Debug, serde::Serialize)]
pub struct BuildReport {
    /// The content-keyed image path.
    pub image: String,
    /// True when this call built; false when the content key was already
    /// present (reuse across restores/forks).
    pub built: bool,
    pub wall_ms: u64,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub bytes: u64,
    /// debugfs re-stamp commands of the uid/gid fix pass.
    pub sif_cmds: u64,
}

/// The block-mode shared state: builder + the checkpoint harvest driver.
/// One per mount, Arc-shared into `CheckpointHandle`. The builder owns the
/// mount config / RAFS config / bootstrap its views need.
pub(crate) struct BlockShared {
    cfg: BlockConfig,
    /// p59c: the per-run capture relocation root
    /// (`<capture_dir>/agentvfs-<pid>`), None when the knob is off. Holds
    /// this daemon's `uppers/.copy-*` staging and `.harvest-work/`
    /// scratch; pid-namespaced so a shared capture_dir (typically
    /// /dev/shm) never has one daemon's restart sweep touching another
    /// daemon's live staging.
    capture_root: Option<PathBuf>,
    builder: ImageBuilder,
    /// The staging upper copy awaiting its commit's root hash (set by
    /// capture_upper, consumed by finish_checkpoint). Phase 57: the slot
    /// IS the CAPTURED watermark — a durable freeze-point copy (on-device;
    /// tmpfs-class under the p59c capture_dir knob) whose CAS land has not
    /// run (async harvest) or is mid-verb (the sync path's transient hold
    /// between capture and land). At most one: latest-only, a second
    /// capture force-lands the first.
    pending: Mutex<Option<PendingCapture>>,
    /// Phase 57 round-3: the last async-harvest land this daemon COMPLETED
    /// (capture seq + landed root) — the status verb's disambiguator for a
    /// transport-class land failure (the adapter's land POST died; the
    /// daemon finished the land anyway): a probe that finds
    /// `pending_capture: None` can tell "landed by the daemon" (seq match
    /// → re-base) from "discarded/restarted" (the real vanished case).
    /// Sync-path commits do not record here (their root returns in the
    /// verb response; no probe reads it), so a remembered capture seq can
    /// only ever match its own land. Process state — resets on restart,
    /// which is exactly the restarted half of the vanished case.
    last_landed: Mutex<Option<(u64, String)>>,
    /// Phase 36: the incremental-harvest baseline (the last committed
    /// harvest's change keys + content hashes). Consulted only when the
    /// live upper's host (dev, ino) matches — a rebound/forked upper drops
    /// to a full harvest — and dropped on any harvest failure.
    baseline: Mutex<Option<upper_harvest::HarvestBaseline>>,
}

/// Phase 57: one freeze-point capture (the CAPTURED watermark's payload).
/// The copy is durable on the images_dir device (`sparse_copy`
/// sync_all()s); with the p59c `capture_dir` knob set it lives on the
/// capture filesystem instead — tmpfs-class lifetime: it survives a
/// daemon restart (the restart sweep still applies) and dies on host
/// reboot, the same lifetime class as the paused VM whose upper it
/// snapshots. Either way the CAS has NOT advanced — the checkpoint does
/// not exist as a rollback target until `land_harvest` + the caller's
/// `write_ref` complete it; the land's durability watermark stays the CAS
/// apply + `write_ref` + the on-device triple naming.
#[derive(Clone, Debug)]
pub(crate) struct PendingCapture {
    /// The staging copy (`uppers/.copy-<pid>` under images_dir, or the
    /// same name under the p59c capture root's own `uppers/` when the
    /// knob is set), named by the new root at `finish_checkpoint`.
    copy: PathBuf,
    /// The live upper's host identity at capture time — the Phase 36
    /// baseline's consult key (a rebind/fork repoints it).
    upper_dev: u64,
    upper_ino: u64,
    /// Monotone per-daemon capture sequence (the watermark's id).
    seq: u64,
    copy_ms: u64,
}

/// The capture verb's payload (Phase 57, async harvest).
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct CaptureReceipt {
    pub seq: u64,
    pub copy_ms: u64,
}

static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

/// p62 capacity-guard decision (unit-tested): is `avail_bytes` of
/// capture-filesystem headroom enough for this daemon's capture set? The
/// set peaks at one upper-sized staging copy plus harvest scratch; 2x the
/// upper covers one concurrent fork child's own pid-namespaced copy on a
/// SHARED capture filesystem (typically /dev/shm).
fn capture_headroom_ok(avail_bytes: u64, upper_bytes: u64) -> bool {
    avail_bytes >= upper_bytes.saturating_mul(2)
}

/// p62: create the per-run capture root and verify the capture
/// filesystem's headroom before it is trusted with the capture set. Any
/// failure (uncreatable root, unstatable fs, headroom under the floor)
/// is the caller's signal to fall back to the on-device layout — with
/// capture_dir a harness default since the armed-bundle flip (§4ar), a
/// bad capture fs must never fail the mount.
fn prepare_capture_root(root: &Path, upper_mb: u64) -> io::Result<()> {
    for d in ["uppers", ".harvest-work"] {
        std::fs::create_dir_all(root.join(d))?;
    }
    let c_path = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let avail = st.f_bavail.saturating_mul(st.f_frsize);
    let upper_bytes = upper_mb.saturating_mul(1024 * 1024);
    if !capture_headroom_ok(avail, upper_bytes) {
        return Err(io::Error::other(format!(
            "capture fs headroom {avail} B < 2x upper {upper_bytes} B"
        )));
    }
    Ok(())
}

impl BlockShared {
    pub(crate) fn new(
        mount_cfg: &AgentVfsMountConfig,
        rafs_cfg: Arc<nydus_api::ConfigV2>,
        bootstrap: &Path,
    ) -> io::Result<Arc<Self>> {
        let cfg = mount_cfg
            .block
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block config absent"))?;
        let images_dir = PathBuf::from(&cfg.images_dir);
        for d in ["", "uppers", ".cache", ".harvest-work"] {
            std::fs::create_dir_all(if d.is_empty() {
                images_dir.clone()
            } else {
                images_dir.join(d)
            })?;
        }
        // p59c relocation: the per-run capture root mirrors the uppers/ +
        // .harvest-work layout on the configured capture filesystem. The
        // sweep below only ever covers THIS daemon's own root — a shared
        // capture_dir (typically /dev/shm across fork children) must never
        // have one daemon discarding another's live staging; a dead OTHER
        // daemon's root is left alone, its residue bounded by the capture
        // filesystem's own lifetime (host reboot clears tmpfs).
        let capture_root = cfg
            .capture_dir
            .as_ref()
            .map(|c| Path::new(c).join(format!("agentvfs-{}", std::process::id())))
            .and_then(|root| match prepare_capture_root(&root, cfg.upper_mb) {
                Ok(()) => Some(root),
                Err(e) => {
                    // p62 capacity guard: capture_dir is the harness DEFAULT
                    // since the armed-bundle flip (§4ar), so an unusable or
                    // undersized capture filesystem must never fail the
                    // mount — fall back to the on-device layout, loudly.
                    log::warn!(
                        "agentvfs block: capture root {} unusable ({e}); \
                         falling back to the on-device layout",
                        root.display()
                    );
                    None
                }
            });
        // Phase 57 crash drill: an unlanded capture must be detectable and
        // loudly discarded at restart. A `.copy-*` left behind by a dead
        // daemon cannot be landed by its successor (the CAS land needs the
        // capturing daemon's tree state; crash-in-CAPTURED means the
        // checkpoint never existed — the spec's watermark semantics), and
        // the name is GC-safe by construction. The store stays consistent:
        // nothing was committed, no ref moved. p59c: BOTH staging dirs are
        // swept — images_dir's uppers/ (the knob-off location) and the
        // capture root's own (an in-process remount re-derives the same
        // per-run root; a fresh process's new pid never touches the dead
        // daemon's root — see the capture_root note above).
        let sweep_copies = |uppers: &Path| -> io::Result<()> {
            for ent in std::fs::read_dir(uppers)? {
                let ent = ent?;
                let name = ent.file_name();
                let Some(name) = name.to_str() else { continue };
                if name.starts_with(".copy-") {
                    log::warn!(
                        "agentvfs block: discarding unlanded capture staging \
                         {} (the daemon died between capture and land — the \
                         checkpoint never existed; CAS untouched)",
                        ent.path().display()
                    );
                    std::fs::remove_file(ent.path())?;
                }
            }
            Ok(())
        };
        sweep_copies(&images_dir.join("uppers"))?;
        if let Some(root) = &capture_root {
            sweep_copies(&root.join("uppers"))?;
        }
        Ok(Arc::new(Self {
            builder: ImageBuilder::new(
                mount_cfg.clone(),
                rafs_cfg.clone(),
                bootstrap.to_path_buf(),
                cfg.clone(),
            ),
            cfg,
            capture_root,
            pending: Mutex::new(None),
            last_landed: Mutex::new(None),
            baseline: Mutex::new(None),
        }))
    }

    fn images_dir(&self) -> PathBuf {
        PathBuf::from(&self.cfg.images_dir)
    }

    /// The checkpoint verb's block arm, called FIRST under the control mutex
    /// (the adapter has the VM paused): sparse-copy the live upper, harvest
    /// it, and state-merge it into the working tree. The copy lingers under
    /// a staging name until `finish_checkpoint` names it by the new root.
    /// Phase 57: literally the two async-harvest halves back-to-back —
    /// `capture_upper` + `land_harvest` — so the sync (default) path and
    /// the split path cannot diverge.
    pub(crate) fn harvest_checkpoint(
        &self,
        wt: &crate::working_tree::WorkingTree,
        store: &crate::object_store::ObjectStore,
        table: &crate::inode_table::InodeTable,
        ctx: &crate::vfs::ScratchIngestCtx,
    ) -> io::Result<HarvestStats> {
        let _receipt = self.capture_upper()?;
        self.land_harvest(wt, store, table, ctx)
    }

    /// Phase 57 capture half (in-verb, inside the pause+freeze window):
    /// metadata check + the freeze-point sparse copy of the live upper.
    /// Measured cost 9–52 ms (§4z); the copy `sync_all()`s — CAPTURED is
    /// durable-as-a-copy on the images_dir device the moment this returns
    /// (with the p59c `capture_dir` knob set the copy is tmpfs-class
    /// instead: it survives daemon restarts and dies on host reboot, the
    /// same lifetime class as the paused VM whose upper it snapshots) —
    /// but the CAS has not advanced and no ref moved. Sets the CAPTURED
    /// watermark slot (latest-only: the caller force-lands any previous
    /// capture first).
    pub(crate) fn capture_upper(&self) -> io::Result<CaptureReceipt> {
        let dir = self.images_dir();
        let live = dir.join("upper.img");
        let meta = std::fs::metadata(&live).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "agentvfs block: live upper {} unreadable (the adapter must \
                     attach it before checkpointing): {e}",
                    live.display()
                ),
            )
        })?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("agentvfs block: live upper {} is not a non-empty file", live.display()),
            ));
        }
        // p59c: stage the copy on the capture root's own uppers/ when the
        // knob is set (off the saturated images_dir device), else
        // images_dir's — the knob-off shape, byte-identical.
        let uppers = match &self.capture_root {
            Some(root) => root.join("uppers"),
            None => dir.join("uppers"),
        };
        std::fs::create_dir_all(&uppers).map_err(|e| {
            io::Error::new(e.kind(), format!("block: mkdir {}: {e}", uppers.display()))
        })?;
        let copy = uppers.join(format!(".copy-{}", std::process::id()));
        let t_copy = std::time::Instant::now();
        sparse_copy(&live, &copy).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "block: sparse-copy {} -> {}: {e}",
                    live.display(),
                    copy.display()
                ),
            )
        })?;
        let copy_ms = t_copy.elapsed().as_millis() as u64;
        use std::os::unix::fs::MetadataExt;
        let cap = PendingCapture {
            copy,
            upper_dev: meta.dev(),
            upper_ino: meta.ino(),
            seq: CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed) + 1,
            copy_ms,
        };
        let receipt = CaptureReceipt {
            seq: cap.seq,
            copy_ms: cap.copy_ms,
        };
        *self.pending.lock().expect("pending capture poisoned") = Some(cap);
        Ok(receipt)
    }

    /// Phase 57 land half (post-verb, while the guest runs): parse the COPY
    /// + state-merge it into the working tree + install the next baseline.
    ///
    /// Runs under the caller's control mutex; the caller completes the land
    /// with serialize/`write_ref`/`finish_checkpoint` (`commit_tail`). Any
    /// failure discards the capture loudly — never fabricate a LANDED
    /// watermark, and never let a stale copy wedge the next verb (the next
    /// harvest re-captures fresh; crash-in-CAPTURED = the checkpoint never
    /// existed).
    pub(crate) fn land_harvest(
        &self,
        wt: &crate::working_tree::WorkingTree,
        store: &crate::object_store::ObjectStore,
        table: &crate::inode_table::InodeTable,
        ctx: &crate::vfs::ScratchIngestCtx,
    ) -> io::Result<HarvestStats> {
        let cap = self
            .pending
            .lock()
            .expect("pending capture poisoned")
            .clone()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "block: land with no pending capture (it already landed, or \
                     the daemon restarted before land — crash-in-CAPTURED means \
                     the checkpoint never existed; see the .copy-* discard)",
                )
            })?;
        match self.land_harvest_cap(&cap, wt, store, table, ctx) {
            Ok(stats) => Ok(stats),
            Err(e) => {
                // Loud discard: the slot clears so the next verb proceeds
                // fresh (a deterministic parse failure must not wedge the
                // lineage into an unlandable state).
                self.discard_pending(&cap, &format!("land failed: {e}"));
                Err(e)
            }
        }
    }

    /// `land_harvest` minus the pending-slot bookkeeping (the sync path
    /// shares it through `harvest_checkpoint` with the slot freshly set).
    fn land_harvest_cap(
        &self,
        cap: &PendingCapture,
        wt: &crate::working_tree::WorkingTree,
        store: &crate::object_store::ObjectStore,
        table: &crate::inode_table::InodeTable,
        ctx: &crate::vfs::ScratchIngestCtx,
    ) -> io::Result<HarvestStats> {
        // Harvest the COPY: it is the artifact the state triple keeps, so
        // it is exactly what must be parsed. p59c: the scratch rides the
        // capture root when the knob is set — the debugfs content dumps
        // and cmdfiles leave the images_dir device too.
        let work = match &self.capture_root {
            Some(root) => root.join(".harvest-work"),
            None => self.images_dir().join(".harvest-work"),
        };
        std::fs::remove_dir_all(&work).or_else(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        })?;
        std::fs::create_dir_all(&work)?;
        // Phase 36: the incremental baseline applies only while the live
        // upper is the SAME host file it was built from (a rebind/fork
        // repoints it — the old baseline drops to a full harvest). Take it
        // now: any failure below leaves the slot empty (conservative).
        let prior = self.baseline.lock().expect("baseline poisoned").take();
        let consult = prior.filter(|b| b.upper_dev == cap.upper_dev && b.upper_ino == cap.upper_ino);
        let (harvest, seed) = upper_harvest::parse_upper(&cap.copy, UPPER_DIR, &work, consult.as_ref())
            .map_err(|e| io::Error::new(e.kind(), format!("block: parse upper: {e}")))?;
        let t_apply = std::time::Instant::now();
        let mut hashes = std::collections::BTreeMap::new();
        let mut stats =
            upper_harvest::apply(&harvest, ctx, wt, store, table, &mut hashes)
                .map_err(|e| io::Error::new(e.kind(), format!("block: apply: {e}")))?;
        stats.apply_ms = t_apply.elapsed().as_millis() as u64;
        stats.copy_ms = cap.copy_ms;
        stats.wall_ms += harvest.wall.as_millis() as u64;
        // Only a fully merged harvest becomes the next baseline.
        *self.baseline.lock().expect("baseline poisoned") = Some(seed.into_baseline(
            cap.upper_dev,
            cap.upper_ino,
            hashes,
        ));
        Ok(stats)
    }

    /// Drop a pending capture (a failed land, or superseded cleanup): clear
    /// the slot when it still names `cap` and remove the staging copy.
    fn discard_pending(&self, cap: &PendingCapture, why: &str) {
        let mut pending = self.pending.lock().expect("pending capture poisoned");
        if pending.as_ref().map(|p| p.seq) == Some(cap.seq) {
            *pending = None;
            drop(pending);
            log::warn!(
                "agentvfs block: discarding unlanded capture #{} ({}): {}",
                cap.seq,
                why,
                cap.copy.display()
            );
            let _ = std::fs::remove_file(&cap.copy);
        }
    }

    /// Phase 57 watermark queries (under the caller's control mutex by
    /// convention; the slot itself is a leaf lock).
    pub(crate) fn has_pending_capture(&self) -> bool {
        self.pending
            .lock()
            .expect("pending capture poisoned")
            .is_some()
    }

    /// The CAPTURED capture's sequence id, for the status verb's honest
    /// unlanded-state surface.
    pub(crate) fn pending_capture_seq(&self) -> Option<u64> {
        self.pending
            .lock()
            .expect("pending capture poisoned")
            .as_ref()
            .map(|c| c.seq)
    }

    /// Phase 57 round-3: remember a completed land (called from
    /// `land_locked`'s success arm — every async land path funnels there).
    pub(crate) fn record_landed(&self, seq: u64, root: &Hash) {
        *self.last_landed.lock().expect("last landed poisoned") =
            Some((seq, hash_to_hex(root)));
    }

    /// The last completed land's `(seq, hex root)`, for the status verb.
    pub(crate) fn last_landed(&self) -> Option<(u64, String)> {
        self.last_landed
            .lock()
            .expect("last landed poisoned")
            .clone()
    }

    /// After the commit's `write_ref` lands: name the upper copy by the new
    /// root (the state triple's third leg) and kick the async builder.
    /// p59c: with the capture relocated onto another filesystem the
    /// same-device rename fails EXDEV; the fallback sparse-copies the leg
    /// back on-device — sync_all + parent fsync — so the triple is durable
    /// on the images_dir device BEFORE this returns, then unlinks the
    /// tmpfs staging (best effort: a leftover is swept at the next
    /// restart).
    ///
    /// p61 lazy build: the kick (this is the daemon's only speculative-kick
    /// site — every commit/land tail funnels here) is suppressed when the
    /// knob is on; the triple's upper leg still lands durably above, CAS is
    /// still the truth, and the synchronous `ensure_image`/`build_one`
    /// consumer path still builds on demand. One DEBUG line per suppressed
    /// kick is the observability; `build_debounce_ms` is moot (no kick ⇒
    /// nothing to hold).
    pub(crate) fn finish_checkpoint(&self, root: &Hash) -> io::Result<()> {
        let hex = hash_to_hex(root);
        let pending = self
            .pending
            .lock()
            .expect("pending capture poisoned")
            .take();
        if let Some(cap) = pending {
            let uppers = self.images_dir().join("uppers");
            let finalp = uppers.join(format!("upper-{hex}.img"));
            if let Err(e) = std::fs::rename(&cap.copy, &finalp) {
                if e.raw_os_error() != Some(libc::EXDEV) {
                    return Err(e);
                }
                sparse_copy(&cap.copy, &finalp)?;
                fsync_dir(&uppers)?;
                let _ = std::fs::remove_file(&cap.copy);
            } else {
                fsync_dir(&uppers)?;
            }
        }
        if self.cfg.lazy_build {
            log::debug!(
                "agentvfs block: lazy_build suppressed the speculative build \
                 kick for {hex} (ensure_image builds on demand)"
            );
        } else {
            self.builder.kick(*root);
        }
        Ok(())
    }

    /// The ensure-image verb (adapter, generation boundaries): synchronously
    /// build (or reuse) the base image for `root`; optionally mint a fresh
    /// upper image (the overlay /upper + /work skeleton) of `upper_mb`.
    pub(crate) fn ensure_image(&self, root: &Hash, fresh_upper: bool) -> io::Result<EnsureReport> {
        let build = self.builder.build_one(*root)?;
        let upper = if fresh_upper {
            Some(self.fresh_upper()?)
        } else {
            None
        };
        Ok(EnsureReport { build, upper })
    }

    /// The restore-path verb (adapter, generation boundaries): restore
    /// `path` as committed at `root` into the OFFLINE upper `upper_img`.
    pub(crate) fn restore_path(
        &self,
        root: &Hash,
        path: &[u8],
        upper_img: &Path,
    ) -> io::Result<crate::upper_restore::RestoreReport> {
        self.builder.restore_path(*root, path, upper_img)
    }

    /// The gc-images verb (adapter, periodic): sweep dead content-keyed
    /// images. `keep` is the live set — every ref head's hex plus the
    /// caller's physical-stability anchors (the lineage birth root). Only a
    /// file positively identified as a content-keyed derived artifact
    /// (`base-<64hex>.img`, `uppers/upper-<64hex>.img`) whose key is NOT in
    /// `keep` is removed; every other name (the upper.img/base.ext4
    /// symlinks, in-flight .build-*/.copy-*/.staging-* files, the
    /// .cache/.harvest-work dirs, adapter-minted upper-fresh-*) is kept by
    /// construction. Sweeping is always correctness-safe: CAS is the truth
    /// and the swept image rebuilds on demand via ensure_image (≤7 s).
    pub(crate) fn gc_images(
        &self,
        keep: &std::collections::BTreeSet<String>,
    ) -> io::Result<GcImagesReport> {
        let dir = self.images_dir();
        let mut rep = GcImagesReport {
            kept: 0,
            swept: 0,
            bytes_freed: 0,
        };
        for (scan, prefix) in [(dir.clone(), "base-"), (dir.join("uppers"), "upper-")] {
            let rd = match std::fs::read_dir(&scan) {
                Ok(rd) => rd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("block gc: read_dir {}: {e}", scan.display()),
                    ))
                }
            };
            for ent in rd {
                let ent = ent?;
                let name = ent.file_name();
                let Some(name) = name.to_str() else { continue };
                // Positive identification of a content-keyed artifact:
                // <prefix><64 hex>.img. Anything else stays.
                let Some(hex) = name
                    .strip_prefix(prefix)
                    .and_then(|s| s.strip_suffix(".img"))
                else {
                    continue;
                };
                if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                if keep.contains(hex) {
                    rep.kept += 1;
                    continue;
                }
                // st_blocks: the real allocated bytes (a sparse upper reports
                // its true footprint, not the logical size).
                let bytes = ent
                    .metadata()
                    .map(|m| std::os::unix::fs::MetadataExt::blocks(&m) * 512)
                    .unwrap_or(0);
                std::fs::remove_file(ent.path()).map_err(|e| {
                    io::Error::new(e.kind(), format!("block gc: remove {name}: {e}"))
                })?;
                rep.swept += 1;
                rep.bytes_freed += bytes;
            }
        }
        Ok(rep)
    }

    /// A fresh upper image: sparse `upper_mb` MiB ext4 holding the overlay's
    /// /upper and /work skeleton dirs.
    fn fresh_upper(&self) -> io::Result<String> {
        let dir = self.images_dir();
        let path = dir.join(format!("upper-fresh-{}-{}.img", std::process::id(), seq()));
        let f = std::fs::File::create(&path)?;
        f.set_len(self.cfg.upper_mb << 20)?;
        drop(f);
        run_tool(
            "mke2fs",
            &[
                "-q".into(),
                "-t".into(),
                "ext4".into(),
                "-F".into(),
                path.display().to_string(),
            ],
        )?;
        run_tool(
            "debugfs",
            &[
                "-w".into(),
                "-R".into(),
                "mkdir /upper".into(),
                path.display().to_string(),
            ],
        )?;
        run_tool(
            "debugfs",
            &[
                "-w".into(),
                "-R".into(),
                "mkdir /work".into(),
                path.display().to_string(),
            ],
        )?;
        Ok(path.display().to_string())
    }
}

/// The ensure-image verb's payload.
#[derive(Clone, Debug, serde::Serialize)]
pub struct EnsureReport {
    #[serde(flatten)]
    pub build: BuildReport,
    /// Freshly minted upper image path, when requested.
    pub upper: Option<String>,
}

/// The gc-images verb's payload.
#[derive(Clone, Debug, serde::Serialize)]
pub struct GcImagesReport {
    /// Content-keyed images kept (live ref heads + the caller's keep list).
    pub kept: u64,
    /// Content-keyed images swept (dead keys — rebuildable from CAS on
    /// demand via ensure_image).
    pub swept: u64,
    /// Allocated bytes freed (st_blocks × 512: a sparse upper reports its
    /// real footprint, not the logical size).
    pub bytes_freed: u64,
}

static SEQ: AtomicU64 = AtomicU64::new(0);
fn seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// p60a pacing primitive: kick writeback of every dirty page in `path`
/// NOW (`SYNC_FILE_RANGE_WRITE` alone — the async flush; never the WAIT
/// halves, which would re-couple the builder to writeback depth) so the
/// builder's output enters writeback immediately instead of accumulating
/// into the GiB-scale standing Dirty that stalls concurrent verbs'
/// fsync-class calls behind the writeback queue. Best-effort by design:
/// pacing is a hint, not a durability step — a host/fs without
/// `sync_file_range` just runs today's unpaced behavior (debug-logged).
fn pace_writeback(path: &Path) {
    use std::os::unix::io::AsRawFd;
    // O_WRONLY (never truncate): sync_file_range wants a writable fd on
    // some kernels; we own every path this is called on.
    let f = std::fs::OpenOptions::new().write(true).open(path);
    match f {
        Ok(f) => {
            // nbytes=0 extends the range to end-of-file; the WRITE flag
            // flushes only DIRTY pages, so holes in a sparse image cost
            // nothing.
            let rc =
                unsafe { libc::sync_file_range(f.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
            if rc != 0 {
                log::debug!(
                    "agentvfs block: pacer sync_file_range {}: {}",
                    path.display(),
                    io::Error::last_os_error()
                );
            }
        }
        Err(e) => log::debug!(
            "agentvfs block: pacer open {}: {}",
            path.display(),
            e
        ),
    }
}

/// p60a pacing primitive: drop `path`'s CLEAN pages from the cache
/// (`POSIX_FADV_DONTNEED`). Only ever called on staging AFTER mke2fs -d
/// has consumed the tree (evict-then-reread would ADD device reads) —
/// the just-front-loaded pages have entered writeback, so the sweep lets
/// the subsequent rm reclaim without churn. Best-effort, same as above.
fn drop_clean_pages(path: &Path) {
    use std::os::unix::io::AsRawFd;
    let f = std::fs::File::open(path);
    match f {
        Ok(f) => {
            let rc = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
            if rc != 0 {
                log::debug!(
                    "agentvfs block: pacer fadvise(DONTNEED) {}: {}",
                    path.display(),
                    io::Error::from_raw_os_error(rc)
                );
            }
        }
        Err(e) => log::debug!(
            "agentvfs block: pacer open {}: {}",
            path.display(),
            e
        ),
    }
}

/// Zero-block-skipping file copy (sparse upper images are mostly holes):
/// 1 MiB windows, all-zero windows never written; the tail ftruncate keeps
/// the logical size exact. Returns the logical size.
/// Sparse copy of a (paused, frozen) upper image: SEEK_DATA/SEEK_HOLE over
/// the extent map so holes are neither read nor scanned (the 512 MB upper
/// is ~15–30% allocated at dig scale — the previous read-everything +
/// zero-scan windowed loop paid full-image reads per checkpoint). Falls
/// back to the byte loop when the host fs can't map holes (EOPNOTSUPP/
/// EINVAL/ENXIO-at-start).
fn sparse_copy(src: &Path, dst: &Path) -> io::Result<u64> {
    use std::os::unix::fs::FileExt;
    let i = std::fs::File::open(src)?;
    let o = std::fs::File::create(dst)?;
    let len = i.metadata()?.len();
    if copy_sparse_extents(&i, &o, len).is_ok() {
        o.set_len(len)?;
        o.sync_all()?;
        return Ok(len);
    }
    // Fallback: windowed read + zero-scan (the pre-Phase-36 shape).
    let mut off = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    while off < len {
        let want = std::cmp::min(buf.len() as u64, len - off) as usize;
        let slice = buf.get_mut(..want).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "sparse_copy window")
        })?;
        i.read_exact_at(slice, off)?;
        if !slice.iter().all(|&b| b == 0) {
            o.write_all_at(slice, off)?;
        }
        off += want as u64;
    }
    o.set_len(len)?;
    o.sync_all()?;
    Ok(len)
}

/// Extent-mapped copy (the sparse_copy fast path).
fn copy_sparse_extents(i: &std::fs::File, o: &std::fs::File, len: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;
    let src = i.as_raw_fd();
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while off < len {
        let data = unsafe { libc::lseek64(src, off as i64, libc::SEEK_DATA) };
        if data < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENXIO) {
                return Ok(()); // no data extent at/past off — the tail is hole
            }
            return Err(e); // the caller falls back to the byte loop
        }
        let mut cur = data as u64;
        let hole = unsafe { libc::lseek64(src, cur as i64, libc::SEEK_HOLE) };
        if hole < 0 {
            return Err(io::Error::last_os_error());
        }
        let end = std::cmp::min(hole as u64, len);
        while cur < end {
            let want = std::cmp::min(buf.len() as u64, end - cur) as usize;
            let slice = buf.get_mut(..want).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "sparse extent window")
            })?;
            i.read_exact_at(slice, cur)?;
            o.write_all_at(slice, cur)?;
            cur += want as u64;
        }
        off = end;
    }
    Ok(())
}

fn run_tool(prog: &str, args: &[String]) -> io::Result<()> {
    let out = std::process::Command::new(prog).args(args).output()?;
    if !out.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{prog} rc={:?}: {}{}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The builder
// ---------------------------------------------------------------------------

/// Latest-only async builder. The worker holds a Weak to its own inner
/// state, so daemon drop never joins an in-flight build: the thread
/// finishes its (content-keyed, atomic-rename) build or dies with the
/// process; a partial build is never served.
pub(crate) struct ImageBuilder {
    inner: Arc<BuilderInner>,
}

struct BuilderInner {
    /// p60b: the latest-wins slot now stamps each kick's arrival — the
    /// worker's hold reads its age against the debounce window.
    slot: Mutex<Option<(Hash, Instant)>>,
    cv: Condvar,
    stop: AtomicBool,
    /// p60b: kicks overwritten in the slot while still pending (dropped
    /// unbuilt — superseded by a newer kick). Swapped to 0 at each build
    /// start so the built line's `skipped=M` reports the kicks THIS build
    /// coalesced; the sum over lines is the run's skipped-storm count.
    skipped: AtomicU64,
    /// One build at a time per daemon (async worker and the sync ensure
    /// verb share the same staging path convention; the queue's
    /// latest-only shape makes concurrent builds pointless anyway).
    build_lock: Mutex<()>,
    mount_cfg: AgentVfsMountConfig,
    rafs_cfg: Arc<nydus_api::ConfigV2>,
    bootstrap: PathBuf,
    cfg: BlockConfig,
}

impl ImageBuilder {
    fn new(
        mount_cfg: AgentVfsMountConfig,
        rafs_cfg: Arc<nydus_api::ConfigV2>,
        bootstrap: PathBuf,
        cfg: BlockConfig,
    ) -> Self {
        let inner = Arc::new(BuilderInner {
            slot: Mutex::new(None),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            skipped: AtomicU64::new(0),
            build_lock: Mutex::new(()),
            mount_cfg,
            rafs_cfg,
            bootstrap,
            cfg,
        });
        let weak = Arc::downgrade(&inner);
        std::thread::Builder::new()
            .name("agentvfs-image-builder".into())
            .spawn(move || builder_loop(weak))
            .expect("spawn image builder");
        Self { inner }
    }

    /// Point the queue at `root` (a later kick replaces an unstarted older
    /// request; an in-flight build finishes — its image is content-keyed and
    /// always valid). p60b: each kick stamps its arrival; one that
    /// overwrites a still-pending kick counts it skipped (dropped unbuilt —
    /// the supersession today's slot already performs).
    fn kick(&self, root: Hash) {
        let mut slot = self.inner.slot.lock().expect("builder slot poisoned");
        if slot.replace((root, Instant::now())).is_some() {
            self.inner.skipped.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.cv.notify_one();
    }

    /// Synchronous build-or-reuse (the ensure-image verb; the adapter's
    /// generation-boundary path).
    pub(crate) fn build_one(&self, root: Hash) -> io::Result<BuildReport> {
        let _g = self.inner.build_lock.lock().expect("build lock poisoned");
        build_image(
            &self.inner.mount_cfg,
            &self.inner.rafs_cfg,
            &self.inner.bootstrap,
            &self.inner.cfg,
            &root,
        )
    }

    /// The restore-path verb (Phase 28's inverse harvest, wired): restore
    /// `path` as committed at `root` into the OFFLINE upper image
    /// `upper_img` — the adapter's single-file restore at a generation
    /// boundary. Rides the same pinned view a build does (the builder's own
    /// blobcache, never the live daemon's filecache work dir). No build
    /// lock: a restore touches no builder staging path.
    pub(crate) fn restore_path(
        &self,
        root: Hash,
        path: &[u8],
        upper_img: &Path,
    ) -> io::Result<crate::upper_restore::RestoreReport> {
        let dir = PathBuf::from(&self.inner.cfg.images_dir);
        let view_cfg = builder_rafs_cfg(&self.inner.rafs_cfg, &dir.join(".cache"))?;
        let view = AgentVfs::new_view(
            &self.inner.mount_cfg,
            view_cfg,
            &self.inner.bootstrap,
            &root,
        )?;
        view.restore_path_into_upper(path, upper_img)
    }
}

impl Drop for ImageBuilder {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        self.inner.cv.notify_all();
        // No join: the worker's Weak lapses and it exits at the next wait;
        // an in-flight build is content-keyed and atomic-renamed, so an
        // abandoned mid-build temp file is garbage, never served.
    }
}

fn builder_loop(weak: std::sync::Weak<BuilderInner>) {
    loop {
        // p60b acquire: take the pending root only once its last kick's
        // age has reached the debounce window — waiting WITHOUT taking
        // the slot, so a kick landing during the hold replaces the root
        // AND resets the quiet clock: only the last root of a burst ever
        // starts, ~the window after the stream goes quiet (the overwrite
        // drop is today's supersession; ensure_image rebuilds on demand).
        // Window 0 (default) saturates to an immediate take — today's
        // behavior, byte-identical.
        let (root, held_ms, skipped) = {
            let inner = match weak.upgrade() {
                Some(i) => i,
                None => return,
            };
            let mut slot = inner.slot.lock().expect("builder slot poisoned");
            let window = std::time::Duration::from_millis(inner.cfg.build_debounce_ms);
            loop {
                if inner.stop.load(Ordering::Relaxed) {
                    return;
                }
                if let Some((r, at)) = *slot {
                    let rest = window.saturating_sub(at.elapsed());
                    if rest.is_zero() {
                        let held_ms = at.elapsed().as_millis() as u64;
                        let skipped = inner.skipped.swap(0, Ordering::Relaxed);
                        slot.take();
                        break (r, held_ms, skipped);
                    }
                    // A kick during the wait replaces the slot (new root,
                    // fresh clock); the re-check below re-reads it. The
                    // worker holds NO build lock here — the synchronous
                    // ensure path never queues behind a hold.
                    slot = inner
                        .cv
                        .wait_timeout(slot, rest)
                        .expect("builder slot poisoned")
                        .0;
                } else {
                    slot = inner.cv.wait(slot).expect("builder slot poisoned");
                }
            }
        };
        let Some(inner) = weak.upgrade() else { return };
        let _g = inner.build_lock.lock().expect("build lock poisoned");
        let r = build_image(
            &inner.mount_cfg,
            &inner.rafs_cfg,
            &inner.bootstrap,
            &inner.cfg,
            &root,
        );
        drop(_g);
        match r {
            // p60a: the `paced=1` marker rides the line when the knob is
            // on. p60b: the debounce knobs add the slot hold time + the
            // kicks this build coalesced away (the skipped-storm count) —
            // the validation round greps these `block: built` lines.
            Ok(rep) if rep.built => log::info!(
                "agentvfs block: built {} ({} files, {} bytes, {} ms{}{})",
                rep.image,
                rep.files,
                rep.bytes,
                rep.wall_ms,
                if inner.cfg.build_pacer { ", paced=1" } else { "" },
                if inner.cfg.build_debounce_ms > 0 {
                    format!(", held_ms={held_ms}, skipped={skipped}")
                } else {
                    String::new()
                }
            ),
            Ok(_) => {}
            Err(e) => log::warn!(
                "agentvfs block: async build of {} failed: {e} \
                 (the ensure-image path rebuilds on demand at the next generation boundary)",
                hash_to_hex(&root)
            ),
        }
    }
}

/// One content-keyed build (sync path + async worker share it).
fn build_image(
    mount_cfg: &AgentVfsMountConfig,
    rafs_cfg: &Arc<nydus_api::ConfigV2>,
    bootstrap: &Path,
    cfg: &BlockConfig,
    root: &Hash,
) -> io::Result<BuildReport> {
    let t0 = Instant::now();
    let hex = hash_to_hex(root);
    let dir = PathBuf::from(&cfg.images_dir);
    let final_img = dir.join(format!("base-{hex}.img"));
    if final_img.exists() {
        return Ok(BuildReport {
            image: final_img.display().to_string(),
            built: false,
            wall_ms: 0,
            files: 0,
            dirs: 0,
            symlinks: 0,
            bytes: 0,
            sif_cmds: 0,
        });
    }
    let staging = dir.join(format!(".staging-{hex}"));
    std::fs::remove_dir_all(&staging).or_else(not_found_ok)?;
    std::fs::create_dir_all(&staging)?;

    // The pinned view at `root`, with the builder's own blobcache (never
    // the live daemon's filecache work dir). p60a: the materialize loop
    // paces writeback per staged file when the knob is on.
    let view_cfg = builder_rafs_cfg(rafs_cfg, &dir.join(".cache"))?;
    let view = AgentVfs::new_view(mount_cfg, view_cfg, bootstrap, root)?;
    let walk = materialize_view(&view, &staging, cfg.build_pacer)?;

    // Size heuristic: content × 4/3 + 64 MiB, 256 MiB granularity, floor
    // 512 MiB (S-c: 3.01 GB content in a 4 GiB image = ratio 1.33).
    let size_mb = std::cmp::max(
        512u64,
        (walk.bytes * 4 / 3 + (64 << 20)).div_ceil(256 << 20) * 256,
    );
    let tmp_img = dir.join(format!(".build-{hex}.img"));
    let _ = std::fs::remove_file(&tmp_img);
    {
        let f = std::fs::File::create(&tmp_img)?;
        f.set_len(size_mb << 20)?;
    }
    run_tool(
        "mke2fs",
        &[
            "-q".into(),
            "-t".into(),
            "ext4".into(),
            "-F".into(),
            "-d".into(),
            staging.display().to_string(),
            tmp_img.display().to_string(),
        ],
    )?;
    // p60a: front-load the fresh image's writeback right after mke2fs
    // wrote it (async kick, never a wait) so the rename's fsync_dir below
    // doesn't queue behind a dirty multi-GiB image.
    if cfg.build_pacer {
        pace_writeback(&tmp_img);
    }

    // uid/gid re-stamp: mke2fs -d copies the staging files' ownership (the
    // daemon's euid/egid); fix every entry that disagrees with the view.
    let sif_cmds = fix_ownership(&tmp_img, &walk)?;
    // p60a: staging's last reader (mke2fs) is done — drop the now-clean
    // staging pages from the carried file list (no re-walk) so the rm
    // below doesn't churn reclaim. NEVER before this point: evicting
    // pages mke2fs hasn't read yet would add device reads.
    if cfg.build_pacer {
        for p in &walk.staged {
            drop_clean_pages(p);
        }
    }
    std::fs::remove_dir_all(&staging)?;
    std::fs::rename(&tmp_img, &final_img)?;
    fsync_dir(&dir)?;
    Ok(BuildReport {
        image: final_img.display().to_string(),
        built: true,
        wall_ms: t0.elapsed().as_millis() as u64,
        files: walk.files,
        dirs: walk.dirs,
        symlinks: walk.symlinks,
        bytes: walk.bytes,
        sif_cmds,
    })
}

/// Clone the mount's RAFS config with the cache redirected to the builder's
/// own work dir (serde round-trip: the vendored ConfigV2 shape is not this
/// crate's business).
fn builder_rafs_cfg(
    base: &Arc<nydus_api::ConfigV2>,
    cache_dir: &Path,
) -> io::Result<Arc<nydus_api::ConfigV2>> {
    let mut v = serde_json::to_value(base.as_ref()).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidData, format!("ConfigV2 to json: {e}"))
    })?;
    let work_dir = v
        .get_mut("cache")
        .and_then(|c| c.get_mut("filecache"))
        .and_then(|f| f.get_mut("work_dir"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ConfigV2 without cache.filecache.work_dir (the builder view needs its own blobcache)",
            )
        })?;
    *work_dir = serde_json::Value::String(cache_dir.display().to_string());
    let cfg: nydus_api::ConfigV2 = serde_json::from_value(v).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidData, format!("ConfigV2 from json: {e}"))
    })?;
    Ok(Arc::new(cfg))
}

fn not_found_ok(e: io::Error) -> io::Result<()> {
    if e.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(e)
    }
}

/// Copy every guest-visible xattr of `ino` onto the staging path
/// (lsetxattr — never follows the link). The view's listxattr already
/// filters the reserved `agentvfs.*` names. Any set failure is loud: an
/// image that silently dropped a capability xattr would boot a subtly
/// broken guest.
fn carry_xattrs(fs: &AgentVfs, ctx: &Context, ino: u64, dest: &Path) -> io::Result<()> {
    use fuse_backend_rs::api::filesystem::ListxattrReply;
    // Two-phase: size=0 yields the count; the sized re-query yields bytes.
    let count = match fs.listxattr(ctx, ino, 0)? {
        ListxattrReply::Count(n) => n,
        ListxattrReply::Names(n) => {
            // Some backends answer names directly at size 0; take them.
            return carry_xattrs_named(fs, ctx, ino, dest, n);
        }
    };
    if count == 0 {
        return Ok(());
    }
    let names = match fs.listxattr(ctx, ino, count)? {
        ListxattrReply::Names(n) => n,
        ListxattrReply::Count(_) => {
            return Err(io::Error::other("listxattr sized query returned count"));
        }
    };
    carry_xattrs_named(fs, ctx, ino, dest, names)
}

fn carry_xattrs_named(
    fs: &AgentVfs,
    ctx: &Context,
    ino: u64,
    dest: &Path,
    names: Vec<u8>,
) -> io::Result<()> {
    use fuse_backend_rs::api::filesystem::GetxattrReply;
    let cdest = CString::new(dest.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "xattr dest path NUL"))?;
    for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let cname = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "xattr name NUL"))?;
        let size = match fs.getxattr(ctx, ino, &cname, 0)? {
            GetxattrReply::Count(n) => n,
            GetxattrReply::Value(d) => d.len() as u32,
        };
        let data = match fs.getxattr(ctx, ino, &cname, size)? {
            GetxattrReply::Value(d) => d,
            GetxattrReply::Count(_) => {
                return Err(io::Error::other("getxattr sized query returned count"));
            }
        };
        // SAFETY: cdest/cname are NUL-terminated; the value buffer is
        // exact-sized.
        let rc = unsafe {
            libc::lsetxattr(
                cdest.as_ptr(),
                cname.as_ptr(),
                data.as_ptr() as *const libc::c_void,
                data.len(),
                0,
            )
        };
        if rc != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "agentvfs block: staging setxattr {:?} on {} failed: {}",
                    String::from_utf8_lossy(name),
                    dest.display(),
                    io::Error::last_os_error()
                ),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The staging walk (the S-c store_materialize route, productionized)
// ---------------------------------------------------------------------------

/// Walk accounting + the uid/gid fix list for the re-stamp pass.
struct WalkStats {
    files: u64,
    dirs: u64,
    symlinks: u64,
    bytes: u64,
    /// (image-absolute path, uid, gid) of every entry whose owner differs
    /// from the process euid:egid, plus any non-root:root entry — the
    /// re-stamp pass's input.
    fixes: Vec<(Vec<u8>, u32, u32)>,
    /// Deferred dir mtimes (children writes bump dir mtimes — applied
    /// after the walk, deepest-first).
    dir_mtimes: Vec<(PathBuf, i64, i64)>,
    /// p60a: every staged regular file's path — carried while the knob is
    /// on so the post-mke2fs DONTNEED pass needs no re-walk. Left empty
    /// knob-off (byte-identical behavior).
    staged: Vec<PathBuf>,
}

#[derive(Default)]
struct VecWriter(Vec<u8>);

impl io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ZeroCopyWriter for VecWriter {
    fn available_bytes(&self) -> usize {
        usize::MAX
    }
    fn write_from(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let start = self.0.len();
        self.0.resize(start + count, 0);
        // SAFETY: the FileVolatileSlice borrows the Vec tail for the
        // duration of the read only; read_exact_at_volatile fills it or
        // errors.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                self.0.get_mut(start..start + count).unwrap_or(&mut []),
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        Ok(count)
    }
}

fn set_mtime(path: &Path, sec: i64, nsec: i64) {
    let times = [
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
    ];
    let c = match CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(c) => c,
        Err(_) => return,
    };
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

/// Materialize the view's merged committed view into `dest` (which must be
/// empty). See the module docs for the fidelity contract. `paced` (p60a
/// knob): kick writeback per staged file so Dirty never stands deep.
fn materialize_view(view: &AgentVfs, dest: &Path, paced: bool) -> io::Result<WalkStats> {
    let mut st = WalkStats {
        files: 0,
        dirs: 0,
        symlinks: 0,
        bytes: 0,
        fixes: Vec::new(),
        dir_mtimes: Vec::new(),
        staged: Vec::new(),
    };
    let euid = unsafe { libc::geteuid() };
    let egid = unsafe { libc::getegid() };
    // The image root: the staging root itself (fixed to the view's root
    // owner — 0:0 for the agent-state family — by the same pass).
    let ctx = Context::default();
    let root_attr = view.getattr(&ctx, ROOT_ID, None)?.0;
    if root_attr.st_uid != euid || root_attr.st_gid != egid {
        st.fixes.push((b"/".to_vec(), root_attr.st_uid, root_attr.st_gid));
    }
    // st_ino -> first staged path (hardlink re-linking).
    let mut links: std::collections::HashMap<u64, PathBuf> = std::collections::HashMap::new();
    walk_dir(view, ROOT_ID, dest, dest, &mut st, &mut links, euid, egid, paced)?;
    // Dir mtimes last, deepest-first (children writes already landed).
    st.dir_mtimes.sort_by(|a, b| b.0.cmp(&a.0));
    for (p, sec, nsec) in &st.dir_mtimes {
        set_mtime(p, *sec, *nsec);
    }
    Ok(st)
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    fs: &AgentVfs,
    ino: u64,
    dest: &Path,
    root: &Path,
    st: &mut WalkStats,
    links: &mut std::collections::HashMap<u64, PathBuf>,
    euid: libc::uid_t,
    egid: libc::gid_t,
    paced: bool,
) -> io::Result<()> {
    let c = Context::default();
    let (h, _) = fs.opendir(&c, ino, 0)?;
    let h = h.ok_or_else(|| io::Error::other("dir handle"))?;
    let mut entries = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdir(&c, ino, h, 0, offset, &mut |de: DirEntry| {
            batch.push((de.name.to_vec(), de.ino, de.type_));
            Ok(1)
        })?;
        if batch.is_empty() {
            break;
        }
        offset += batch.len() as u64;
        entries.extend(batch);
    }
    fs.releasedir(&c, ino, 0, h)?;
    entries.sort();

    for (name, _child_ino, ty) in entries {
        if name == b"." || name == b".." {
            continue;
        }
        let cname = CString::new(name.as_slice()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "entry name with NUL")
        })?;
        let e = fs.lookup(&c, ino, &cname)?;
        let child_dest = dest.join(String::from_utf8_lossy(&name).as_ref());
        let rel = {
            let mut p = child_dest
                .strip_prefix(root)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
                .as_os_str()
                .as_bytes()
                .to_vec();
            p.insert(0, b'/');
            p
        };
        if e.attr.st_uid != euid || e.attr.st_gid != egid {
            st.fixes.push((rel.clone(), e.attr.st_uid, e.attr.st_gid));
        }
        let mode = e.attr.st_mode & 0o7777;
        let tyi = ty as i32;
        if tyi == libc::DT_DIR as i32 {
            std::fs::create_dir(&child_dest)?;
            std::fs::set_permissions(
                &child_dest,
                std::os::unix::fs::PermissionsExt::from_mode(mode),
            )?;
            st.dirs += 1;
            st.dir_mtimes
                .push((child_dest.clone(), e.attr.st_mtime, e.attr.st_mtime_nsec));
            walk_dir(fs, e.inode, &child_dest, root, st, links, euid, egid, paced)?;
        } else if tyi == libc::DT_LNK as i32 {
            let target = fs.readlink(&c, e.inode)?;
            // SAFETY: readlink returns raw target bytes; OsString on
            // Unix is exactly a byte string.
            std::os::unix::fs::symlink(
                PathBuf::from(unsafe {
                    std::ffi::OsString::from_encoded_bytes_unchecked(target)
                }),
                &child_dest,
            )?;
            set_mtime(&child_dest, e.attr.st_mtime, e.attr.st_mtime_nsec);
            st.symlinks += 1;
        } else if tyi == libc::DT_REG as i32 {
            if let Some(first) = links.get(&e.attr.st_ino) {
                std::fs::hard_link(first, &child_dest)?;
            } else {
                let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0)?;
                let h = h.ok_or_else(|| io::Error::other("file handle"))?;
                let mut out = Vec::new();
                loop {
                    let mut w = VecWriter::default();
                    let n =
                        fs.read(&c, e.inode, h, &mut w, 1 << 20, out.len() as u64, None, 0)?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(w.0.get(..n).unwrap_or(&[]));
                    if n < (1 << 20) {
                        break;
                    }
                }
                fs.release(&c, e.inode, 0, h, false, false, None)?;
                std::fs::write(&child_dest, &out)?;
                std::fs::set_permissions(
                    &child_dest,
                    std::os::unix::fs::PermissionsExt::from_mode(mode),
                )?;
                set_mtime(&child_dest, e.attr.st_mtime, e.attr.st_mtime_nsec);
                // p60a per-file granularity (37–39k cheap open+kick
                // pairs): the just-staged file's dirty pages enter
                // writeback NOW (async) instead of joining a standing
                // GiB backlog. No DONTNEED here — mke2fs -d re-reads the
                // staging tree right after the walk.
                if paced {
                    pace_writeback(&child_dest);
                    st.staged.push(child_dest.clone());
                }
                st.bytes += out.len() as u64;
                st.files += 1;
                links.insert(e.attr.st_ino, child_dest.clone());
            }
        } else if tyi == libc::DT_FIFO as i32 {
            let cpath = CString::new(child_dest.as_os_str().as_encoded_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "fifo path NUL"))?;
            let rc = unsafe { libc::mkfifo(cpath.as_ptr(), mode) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        } else if tyi == libc::DT_SOCK as i32 {
            // Binding a unix listener materializes a socket fs entry.
            let l = std::os::unix::net::UnixListener::bind(&child_dest)?;
            drop(l);
        } else if tyi == libc::DT_CHR as i32 || tyi == libc::DT_BLK as i32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "agentvfs block: device node at {:?} cannot be staged \
                     unprivileged — base images carrying real devices are \
                     unsupported (recorded deficit)",
                    String::from_utf8_lossy(&rel)
                ),
            ));
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "agentvfs block: unknown dirent type {tyi} at {:?}",
                    String::from_utf8_lossy(&rel)
                ),
            ));
        }
        // Guest-visible xattrs ride the staging files (mke2fs -d carries
        // them; probe-verified). A set that fails (e.g. security.capability
        // unprivileged) is a LOUD failure — never silently dropped content.
        carry_xattrs(fs, &c, e.inode, &child_dest)?;
        if e.inode != ROOT_ID {
            fs.forget(&c, e.inode, 1);
        }
    }
    Ok(())
}

/// The batched `debugfs -w -f` re-stamp pass (46k cmd/s measured): one
/// `sif <path> i_uid|i_gid N` per field per fix. Returns the command count.
fn fix_ownership(img: &Path, walk: &WalkStats) -> io::Result<u64> {
    if walk.fixes.is_empty() {
        return Ok(0);
    }
    let mut cmds = Vec::new();
    for (path, uid, gid) in &walk.fixes {
        let p = String::from_utf8_lossy(path);
        if p.contains('"') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("agentvfs block: path with '\"' cannot re-stamp: {p:?}"),
            ));
        }
        cmds.push(format!("sif \"{p}\" i_uid {uid}"));
        cmds.push(format!("sif \"{p}\" i_gid {gid}"));
    }
    let n = cmds.len() as u64;
    let cmdfile = img.with_extension("sif.cmds");
    std::fs::write(&cmdfile, cmds.join("\n"))?;
    let out = std::process::Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cmdfile)
        .arg(img)
        .output()?;
    let _ = std::fs::remove_file(&cmdfile);
    if !out.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "debugfs sif pass rc={:?}: {}{}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        ));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_headroom_boundary() {
        let upper = 512 * 1024 * 1024u64;
        assert!(!capture_headroom_ok(0, upper));
        assert!(!capture_headroom_ok(2 * upper - 1, upper));
        assert!(capture_headroom_ok(2 * upper, upper));
        assert!(capture_headroom_ok(3 * upper, upper));
        // saturating: 2x a huge upper pins the floor at u64::MAX, so any
        // real avail still refuses (never wraps into a pass)
        assert!(!capture_headroom_ok(u64::MAX - 1, u64::MAX / 2 + 1));
        // a zero upper needs zero headroom (degenerate-true; upper_mb > 0
        // is enforced at mount, so this case is unreachable in practice)
        assert!(capture_headroom_ok(0, 0));
    }

    #[test]
    fn prepare_capture_root_creates_layout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("agentvfs-test");
        prepare_capture_root(&root, 512).expect("prepare_capture_root");
        assert!(root.join("uppers").is_dir());
        assert!(root.join(".harvest-work").is_dir());
    }

    #[test]
    fn prepare_capture_root_uncreatable_is_err() {
        // a root under a regular FILE can never be created — the guard's
        // Err is what flips the daemon to the on-device fallback (never
        // a mount failure).
        let tmp = tempfile::tempdir().expect("tempdir");
        let f = tmp.path().join("a-file");
        std::fs::write(&f, b"x").expect("write");
        assert!(prepare_capture_root(&f.join("sub"), 512).is_err());
    }
}

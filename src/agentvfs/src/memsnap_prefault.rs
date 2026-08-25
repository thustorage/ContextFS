//! Phase 56: the pre-fault census — `memsnap prefault-plan`, the
//! absent-set half of the stale-safe live capture. Spec:
//! docs/superpowers/specs/
//! 2026-08-21-agentvfs-phase56-capture-arc-design.md (Leg 1, "The
//! scoping decision").
//!
//! The hole this closes: a guest page re-dirtied, then swapped out, then
//! captured at a pause is mincore-absent, and the live split's absent
//! slots INHERIT the parent manifest's chunk (`memsnap_fc.rs`
//! split_present_pages) — the split silently records the parent's stale
//! bytes (p49, STALE-PROVEN). The fix: in-pause, pre-fault exactly those
//! pages resident again via FC's `PUT /vm/pre-fault-memory`
//! (KVM_PRE_FAULT_MEMORY), so the split's own mincore re-walk sees them.
//! This census computes that set; it never faults or reads a page.
//!
//! TWO views, both needed — the p49 oracle's own measured finding
//! (`scripts/spike/p49-stale-inherit-oracle.py`, Pagemap class):
//! - mincore(2) on this process's own RO mapping of the brokered memfd
//!   (`memsnap_fc::mincore_region` — the same call the live split's
//!   present-set walk makes): the PAGE-CACHE view. Absent here = the slot
//!   the split will miss and inherit. This is the view that DEFINES the
//!   danger set.
//! - /proc/<fc-pid>/pagemap bits 63/62 over FC's own guest_mem mappings:
//!   FC's PTE view. Neither call faults a page (p49's fault-free oracle
//!   property; content reads are what fault).
//!
//! The two diverge on shmem (p49 measured): a clean-dropped page is
//! pagemap-absent but mincore-PRESENT (dontneed → pagemap F, mincore T),
//! and a swapped-out page is pagemap bit-62 with no page-cache page.
//! The census therefore intersects: **mincore-absent ∩ (pagemap-bit-62 ∪
//! parent-chunk-non-zero)** — pages the split will miss whose miss is
//! DANGEROUS. Why bit 62 counts: a swap entry is PTE evidence the page
//! once existed with real content FC previously mapped; the miss then
//! hands the split stale parent bytes. Everything else mincore-absent
//! with a zero parent chunk is either mincore-present (no miss at all),
//! or PTE-unmapped with nothing to lose — never-touched anon slots and
//! the thin post-restore mass (~4 GiB of never-materialized pages at
//! the adapter's shape), which pre-faulting would materialize inside
//! the pause at the exact cost the fix exists to avoid (p49's pread
//! arm: 6.7–12× there).
//!
//! THE MEASURED DIVERGENCE (p56 oracle run, 2026-08-21): bit-62 alone
//! scoped EMPTY on the real reproduction — S stayed pagemap-UNMAPPED
//! (bit 63 clear, bit 62 clear) through the whole pressure→pause→arms
//! timeline while mincore-absent and provably carrying re-dirtied
//! content (ARM1/ARM2 inherited STALE parent bytes; the oracle's
//! plan-must-name-S assertion tripped with 0 ranges). Guest writes land
//! through KVM's EPT mappings of the memfd, not FC's userspace PTEs;
//! reclaim then unmaps FC's PTE cleanly with no swap entry, so bit 62
//! never appears. The fallback the header doc below pre-recorded for
//! exactly this ("union with parent chunk non-zero") is therefore
//! IMPLEMENTED, not residual: a parent-manifest slot holding a non-zero
//! chunk is content the split would silently re-inherit — a miss there
//! is dangerous regardless of PTE state. The caller supplies the
//! parent's per-slot chunks with --parent-manifest/--store.
//!
//! ACCEPTED RESIDUAL (updated, recorded so it is not rediscovered): a
//! re-dirtied, evicted page whose PARENT chunk is the zero chunk — dirt
//! newer than the parent snapshot itself — still escapes: the split
//! inherits the zero chunk and the child reads zeros for real dirt.
//! Closing it means pre-faulting the raw absent set, the blowup the
//! scoping decision exists to avoid.
//!
//! p56b (the measured abstention fix): the p56 gate REFUSED every
//! steady-state Diff in the prefault-ON A/B (out/p56-live-prefault-ab:
//! scoped 2685–2768 MiB, thin post-restore shape ∩ full-resident parent
//! — prefault_skipped set on 6/9 live checkpoints), so the fix was
//! armed but abstaining in the common case, each abstention an
//! ACCEPTED-RISK skip under the §4af operating bound. The fix's own
//! gate, on swap evidence: a dirty shmem/memfd page can only leave RAM
//! via swap (shmem's writeback target IS the swap area — reclaim
//! allocates the page's swap slot before it drops the page, and the
//! slot stays allocated until the page is faulted back), so a
//! non-resident re-dirtied page's only residence is an allocated swap
//! slot, counted in the GLOBAL swap-used counter
//! (/proc/meminfo SwapTotal−SwapFree; p56b oracle-measured, and
//! cross-checked against /proc/swaps' per-device Used column — identical
//! to the kB at every timeline point). Swap-in-use ≤ floor ⇒ the
//! stale-inherit class is PROVABLY empty — no re-dirtied page can be out
//! of RAM — and abstaining from the census is a proven-safe skip. Swap
//! IN use does not attribute (the slots could be any process's) ⇒
//! today's census + size gate run unchanged. Per-process attribution is
//! NOT observable for this class: the EPT-dirtied page has no host PTE,
//! so FC's status VmSwap stayed flat (264–996 kB) while the global
//! counter moved 4.2→6.4 GiB under the oracle's pressure pass — but the
//! guest_mem VMA's smaps `Swap:` field DID carry the evicted shmem mass
//! (0 → 840 MiB, dropping 4 kB exactly when the control page faulted
//! back; a possible VM-scoped refinement, needs the ancestor's smaps
//! read). The global counter stays the sound signal: one read, no
//! per-VMA parse, no brokering.
//!
//! p56c (the per-VM refinement): the p56b global proof never fired on
//! this host — it carries ~4 GiB of STANDING daemon swap, so the
//! floor-0 counter reads dirty at every instant the adapter plans, and
//! the armed fix abstained as an accepted-risk skip on the live
//! checkpoints (the p56b A/B, out/p56b-live-prefault-ab: the size gate
//! refused at 2685–2748 MiB scoped on 6/9). But the p56b run also
//! recorded the refinement path above: the guest_mem VMA's smaps
//! `Swap:` sum tracked the evicted GUEST mass exactly (0 → 840 MiB
//! under the oracle's pressure; −4 kB on the control page's one-page
//! fault-back; −~100 MiB on ARM4's 25k-page pre-fault) — the swap slot
//! is accounted to the shmem VMA even though the EPT-dirtied page left
//! no host PTE for the per-process counters. p56c makes the proof
//! per-VM, in decision order: (a) global clean stays the fast path
//! (scope=global — one meminfo read, unchanged); (b) global dirty now
//! reads the guest_mem VMAs' smaps `Swap:` sum, and THAT ≤ floor fires
//! the same empty-plan proof with scope=guest — the daemon's slots are
//! not the guest's, so the stale-inherit class is provably empty for
//! THIS VM regardless of the host's other swap; (c) guest dirty keeps
//! today's census + size gate untouched (a swapped guest page IS in the
//! guest's sum, so guest-dirty must refuse). The floor knob binds both
//! scopes. The smaps read needs PTRACE_MODE_READ on FC (yama=1: a
//! sibling gets EPERM, same as pagemap/memfd), so the adapter brokers
//! /proc/<fc-pid>/smaps via --smaps-fd exactly like the pagemap fd; the
//! guest_mem lines inside it are identified and tiling-validated by the
//! SAME maps parse the census aims at (parse_guest_mem_spans_str — no
//! new heuristics), and AGENTVFS_PREFAULT_PROC_ROOT remaps both reads
//! (<root>/meminfo, <root>/<pid>/smaps) for the synthetic tests.
//! ACCEPTED RESIDUAL (recorded): the guest sum counts the VM's slots,
//! not pages-with-parent-content — the p56 residual (dirt newer than
//! the parent, zero parent chunk) is untouched by scoping, and a
//! floor > 0 weakens BOTH scopes from proof to bound, unchanged.
//!
//! Output contract (pinned, the adapter codes against it): the plan
//! serializes to EXACTLY `{"ranges":[{"gpa":<int>,"size":<int>},...]}` —
//! guest-physical, page-aligned, coalesced, ascending; diagnostics go
//! to stderr only. Exceeding the size gate is a loud nonzero exit,
//! never a silent empty plan. The one sanctioned empty plan is the
//! swap-clean proof: stdout `{"ranges":[]}`, stderr `proof=swap-clean
//! scope=global|guest` (p56c: the scope distinguishes the counter that
//! proved it), exit 0 — a proven-safe abstention, distinct from the
//! size gate's accepted-risk refusal (whose stderr carries no clean
//! proof= marker).

use std::fs::File;
use std::os::unix::fs::FileExt;

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memsnap::{zero_chunk_hash, PAGE_SIZE};
use crate::memsnap_fc::{mincore_region, LiveRegionVa};

/// One coalesced pre-fault range, in guest-physical space — the exact
/// element shape the FC API's `PUT /vm/pre-fault-memory` body carries
/// (`{"ranges":[{"gpa":…,"size":…}]}`), so the adapter passes the plan
/// through verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct PrefaultRange {
    pub gpa: u64,
    pub size: u64,
}

/// The pre-fault plan: coalesced GPA ranges, ascending by memfd offset
/// (== ascending GPA for the x86_64 layout; the region gap only ever
/// widens it). Serializes to the pinned JSON shape and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PrefaultPlan {
    pub ranges: Vec<PrefaultRange>,
}

/// The census's own accounting, printed to stderr by the CLI — the
/// absent-vs-prefault residual the adapter records in its checkpoint
/// metrics (`absent_pages`, `prefault_pages`, spec Leg 1 wiring).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PrefaultStats {
    /// mincore-resident (page-cache view): pages the split's walk WILL
    /// hash — these are never in the plan.
    pub mincore_present_pages: u64,
    /// mincore-absent: the slots the split would inherit from the
    /// parent (the whole hole, before scoping).
    pub mincore_absent_pages: u64,
    /// pagemap bit 63 set over the guest_mem tiling (FC PTE view).
    pub pagemap_present_pages: u64,
    /// pagemap bit 62 set (FC PTE view) — the once-existed-then-swapped
    /// set, before the mincore intersect.
    pub pagemap_swapped_pages: u64,
    /// Pages scoped ONLY through the parent-chunk-non-zero union (p56's
    /// measured-divergence fallback): mincore-absent, not bit-62, parent
    /// chunk non-zero. Zero when no parent manifest was supplied.
    pub parent_residual_pages: u64,
    /// The intersection: pages in the emitted plan.
    pub scoped_pages: u64,
    /// Ranges after coalescing.
    pub ranges: usize,
    /// Total scoped bytes.
    pub bytes: u64,
}

/// A census result: the plan plus the stats it was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefaultCensus {
    pub plan: PrefaultPlan,
    pub stats: PrefaultStats,
}

/// The size-gate env knob (MiB). Unset → DEFAULT_PREFAULT_MAX_MIB;
/// the value must be a number ≥ 1.
pub const PREFAULT_MAX_MIB_ENV: &str = "AGENTVFS_PREFAULT_MAX_MIB";

/// The default size-gate ceiling, 256 MiB = 1/16 of the adapter's 4 GiB
/// guest (`mem_size_mib: 4096`, adapters_fc.py:371) — the spec's "a
/// fraction of mem_size" shape. The arithmetic, from the recorded
/// evidence:
/// - What the gate must make impossible: pre-faulting the raw absent set
///   on the thin post-restore shape (~57k present of 1,048,576 pages ≈
///   4 GiB, §4af) — the blowup p49's pread arm measured at 6.7–12×.
///   256 MiB is ~16× under it.
/// - What the gate must let through: the operating set. It is tiny by
///   construction — scoped pages must be held swapped through the pause,
///   which p49's operating bound puts at ~27 GiB of competing host-anon
///   pressure, never observed in any 6-cell A/B (the swapped-set size
///   itself was never recorded — UNVERIFIED; re-measure in the p56
///   spike).
/// - The cost when the gate does bind: 256 MiB of swap-in at a
///   conservative 2 GiB/s device read is ~128 ms (this host's bench
///   NVMe throughput is UNMEASURED — leg-3 open question), inside the
///   fs-arm live pause window (345 ms §4p; c46 STAMPED #3 median ≤ 900 /
///   max ≤ 1100 ms) and far inside the blowup it prevents. PTE
///   population alone measured ~16 ms/GiB (§4af mlock).
///
/// A house default to re-freeze with the spike's measured numbers, not a
/// law; exceeding it is always a loud failure (size_gate), never a
/// silent skip.
pub const DEFAULT_PREFAULT_MAX_MIB: u64 = 256;

const MIB: u64 = 1 << 20;

/// pagemap entries per pread (the p49 oracle's census chunk; 8 MiB of
/// pagemap for a 4 GiB guest, zero faults).
const PAGEMAP_CHUNK_ENTRIES: usize = 65536;

/// FC's PTE view of one page, from an 8-byte pagemap entry: bit 63
/// present, bit 62 swapped (mutually exclusive in practice; present wins
/// when both are set — the p49 oracle's entry() uses the same
/// precedence). Unmapped = no PTE: never touched, or dropped without a
/// swap entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PteState {
    Present,
    Swapped,
    Unmapped,
}

fn pte_state(entry: u64) -> PteState {
    if entry >> 63 & 1 == 1 {
        PteState::Present
    } else if entry >> 62 & 1 == 1 {
        PteState::Swapped
    } else {
        PteState::Unmapped
    }
}

/// Mirror of Firecracker's x86_64 `arch_memory_regions` (thirdparty/
/// firecracker src/vmm/src/arch/x86_64/mod.rs:116): guest RAM below the
/// 32-bit MMIO hole, then above it, then above the 64-bit hole — MMIO32
/// = [3 GiB, 4 GiB) (`MMIO32_MEM_SIZE` 1 GiB ending at 4 GiB,
/// layout.rs:98-100), MMIO64 = [256 GiB, 512 GiB) (layout.rs:124-126).
/// The adapter's 4 GiB shape yields the two regions the census walks:
/// GPA [0, 3 GiB) at memfd offset 0, GPA [4 GiB, 5 GiB) at offset
/// 3 GiB — memfd offsets are the CUMULATIVE length sum (the same
/// arithmetic memsnap_fc's split documents), which is exactly what
/// region_gpas cross-checks against the observed tiling.
pub fn arch_dram_regions_x86_64(mem_size: u64) -> Vec<(u64, u64)> {
    const MMIO32_START: u64 = 3 << 30;
    const MMIO32_LEN: u64 = 1 << 30;
    const MMIO64_START: u64 = 256 << 30;
    const MMIO64_LEN: u64 = 256 << 30;
    let mut regions = Vec::new();
    let mut cursor = 0u64; // GPA cursor; holes advance it past each gap
    let mut remaining = mem_size;
    for (gap_start, gap_len) in [(MMIO32_START, MMIO32_LEN), (MMIO64_START, MMIO64_LEN)] {
        let before_gap = gap_start - cursor;
        if remaining <= before_gap {
            regions.push((cursor, remaining));
            return regions;
        }
        regions.push((cursor, before_gap));
        remaining -= before_gap;
        cursor = gap_start + gap_len;
    }
    regions.push((cursor, remaining));
    regions
}

/// The GPA base of every memfd region: the arch mirror recomputed
/// host-side and CROSS-CHECKED against the observed guest_mem tiling —
/// if FC's mappings do not match the computed Dram layout exactly, the
/// GPAs would be guesses, and the census refuses (the spec's
/// loud-never-guess rule). The agentvfs fork has no guest-memory-regions
/// API to ask for the layout (verified absent in its parsed_request.rs /
/// rpc_interface.rs); the cross-checked mirror is the honest substitute.
fn region_gpas(spans: &[LiveRegionVa], mem_size: u64) -> Result<Vec<(&LiveRegionVa, u64)>> {
    let mirror = arch_dram_regions_x86_64(mem_size);
    if mirror.len() != spans.len() {
        return Err(CasError::InvalidInput(format!(
            "guest_mem tiling has {} regions but the x86_64 arch_memory_regions mirror \
             for {mem_size:#x} bytes computes {} — refusing to guess GPAs \
             (aarch64 or a custom layout?)",
            spans.len(),
            mirror.len()
        )));
    }
    let mut out = Vec::with_capacity(spans.len());
    let mut want_off = 0u64;
    for ((gpa, len), span) in mirror.iter().zip(spans) {
        if span.region.file_off != want_off
            || span.region.len != *len
            || span.vbase % PAGE_SIZE != 0
        {
            return Err(CasError::InvalidInput(format!(
                "guest_mem region at file offset {:#x} (len {:#x}) does not match the \
                 arch mirror region GPA {gpa:#x} (len {len:#x}) at offset {want_off:#x} — \
                 refusing to guess GPAs",
                span.region.file_off, span.region.len
            )));
        }
        out.push((span, *gpa));
        want_off += len;
    }
    Ok(out)
}

/// Run-length encode a per-region page-selection bitmap: (first_page,
/// run_len) for every maximal true run. Runs never span regions — each
/// region is encoded separately, and a region boundary is a GPA gap (the
/// 3–4 GiB MMIO hole) anyway, so cross-region adjacency is not GPA
/// adjacency.
fn page_runs(sel: &[bool]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < sel.len() {
        if !sel[i] {
            i += 1;
            continue;
        }
        let first = i;
        while i < sel.len() && sel[i] {
            i += 1;
        }
        runs.push((first, i - first));
    }
    runs
}

/// One region's scoped pages as GPA ranges: the memfd-offset→GPA
/// translation itself (region base + in-region page offset).
fn scoped_ranges(gpa_base: u64, scoped: &[bool]) -> Vec<PrefaultRange> {
    page_runs(scoped)
        .into_iter()
        .map(|(first, count)| PrefaultRange {
            gpa: gpa_base + (first as u64) * PAGE_SIZE,
            size: (count as u64) * PAGE_SIZE,
        })
        .collect()
}

/// The pause-window guard: a scoped set larger than the ceiling is a
/// loud failure, never a silent empty plan — the caller decides
/// skip-vs-die (the adapter records the residual and proceeds with
/// today's behavior, the §4af operating-bound posture).
fn size_gate(bytes: u64, max_bytes: u64) -> Result<()> {
    if bytes > max_bytes {
        return Err(CasError::InvalidInput(format!(
            "scoped pre-fault set {bytes} bytes ({} MiB) exceeds the {PREFAULT_MAX_MIB_ENV} \
             ceiling {max_bytes} bytes ({} MiB) — refusing to emit a plan that would \
             blow the pause window (raise the knob or record the residual)",
            bytes / MIB,
            max_bytes / MIB
        )));
    }
    Ok(())
}

/// Parse the env knob's value (None = unset → the default). Pure so the
/// rules are unit-testable without env races between parallel tests.
pub fn parse_prefault_max_mib(val: Option<&str>) -> Result<u64> {
    match val {
        None => Ok(DEFAULT_PREFAULT_MAX_MIB),
        Some(s) => {
            let mib = s.trim().parse::<u64>().map_err(|_| {
                CasError::InvalidInput(format!("{PREFAULT_MAX_MIB_ENV}: {s:?} is not a MiB count"))
            })?;
            if mib == 0 {
                return Err(CasError::InvalidInput(format!(
                    "{PREFAULT_MAX_MIB_ENV}: a 0 MiB ceiling can never pass — unset it \
                     for the {DEFAULT_PREFAULT_MAX_MIB} MiB default"
                )));
            }
            Ok(mib)
        }
    }
}

/// The size-gate ceiling in bytes, from the environment.
pub fn prefault_max_bytes_from_env() -> Result<u64> {
    let mib = match std::env::var(PREFAULT_MAX_MIB_ENV) {
        Ok(v) => parse_prefault_max_mib(Some(&v))?,
        Err(std::env::VarError::NotPresent) => parse_prefault_max_mib(None)?,
        Err(std::env::VarError::NotUnicode(v)) => {
            parse_prefault_max_mib(Some(&v.to_string_lossy()))?
        }
    };
    mib.checked_mul(MIB).ok_or_else(|| {
        CasError::InvalidInput(format!("{PREFAULT_MAX_MIB_ENV}: {mib} MiB overflows u64 bytes"))
    })
}

/// The swap-floor env knob (MiB): the swap-clean proof fires when the
/// global swap-in-use counter is at or below this. Unset → 0 — any
/// allocated slot, a single page of an unrelated daemon, makes per-culprit
/// attribution impossible, so clean means EXACTLY clean by default; hosts
/// with a standing nonzero swap-used can raise the floor explicitly,
/// trading proof strength for coverage (a floor of N MiB accepts
/// "the evicted set was under N MiB of someone's slots" — no longer a
/// proof, a bound). Unlike the size gate, 0 is the valid default here.
pub const PREFAULT_SWAP_FLOOR_MIB_ENV: &str = "AGENTVFS_PREFAULT_SWAP_FLOOR_MIB";

/// p56b: the /proc root the swap evidence reads (`<root>/meminfo`).
/// Overridable ONLY for synthetic-/proc tests (the RBAPPLY_PROC house
/// pattern, rbapply.c `proc_root`); the adapter, oracles and driver
/// never set it.
pub const PREFAULT_PROC_ROOT_ENV: &str = "AGENTVFS_PREFAULT_PROC_ROOT";

/// The global swap state at one instant, from a single /proc/meminfo
/// read — the cheapest sound source: one open, no per-device summation
/// (/proc/swaps) and no per-process walk (smaps), and SwapTotal−SwapFree
/// is the same allocated-slot counter the kernel exports in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapEvidence {
    pub total_kib: u64,
    pub free_kib: u64,
}

impl SwapEvidence {
    /// Swap-in-use in KiB: the allocated-slot counter the proof reads.
    pub fn used_kib(&self) -> u64 {
        self.total_kib.saturating_sub(self.free_kib)
    }

    /// The p56b proof: swap-in-use at or below the floor (u128 compare —
    /// the floor is env-supplied and must not overflow the decision).
    /// A used counter of 0 — no swap configured, or none allocated —
    /// means no shmem page's content is stashed in a swap slot, so every
    /// re-dirtied guest page is still in RAM and the stale-inherit class
    /// is empty.
    pub fn proven_clean(&self, floor_mib: u64) -> bool {
        swap_kib_within_floor(self.used_kib(), floor_mib)
    }
}

/// Parse /proc/meminfo's SwapTotal/SwapFree pair. Both lines must be
/// present: a host with no swap configured reports `SwapTotal: 0 kB`
/// (used 0 — the proof fires, correctly: with no swap area a dirty
/// shmem page can never leave RAM), which is distinct from a missing
/// line (not /proc/meminfo — loud, never zero by accident).
pub fn parse_swap_evidence(meminfo: &str) -> Result<SwapEvidence> {
    let mut total = None;
    let mut free = None;
    for line in meminfo.lines() {
        let kv: Vec<&str> = line.split_whitespace().collect();
        if kv.len() < 2 {
            continue;
        }
        let val = || -> Result<u64> {
            kv[1].parse::<u64>().map_err(|_| {
                CasError::InvalidInput(format!("meminfo: {line:?} value is not a KiB count"))
            })
        };
        match kv[0] {
            "SwapTotal:" => total = Some(val()?),
            "SwapFree:" => free = Some(val()?),
            _ => {}
        }
    }
    match (total, free) {
        (Some(total_kib), Some(free_kib)) if free_kib <= total_kib => Ok(SwapEvidence {
            total_kib,
            free_kib,
        }),
        (Some(_), Some(free_kib)) => Err(CasError::InvalidInput(format!(
            "meminfo: SwapFree {free_kib} kB exceeds SwapTotal — not a live counter pair"
        ))),
        _ => Err(CasError::InvalidInput(
            "meminfo: SwapTotal/SwapFree lines not found — not /proc/meminfo".into(),
        )),
    }
}

/// Read the swap evidence from `<proc_root>/meminfo`. Called BEFORE the
/// census (the expensive part: parent-manifest read + mincore/pagemap
/// walk, 50–94 ms measured prefault_us in the p56 A/B) — the meminfo
/// read is one open+read, microseconds.
pub fn read_swap_evidence(proc_root: &std::path::Path) -> Result<SwapEvidence> {
    let path = proc_root.join("meminfo");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| CasError::InvalidInput(format!("read {}: {e}", path.display())))?;
    parse_swap_evidence(&text)
}

/// p56c: the guest-scoped swap evidence at one instant — the smaps
/// `Swap:` sum over the guest_mem VMAs, the per-VM form of
/// SwapEvidence. Measured (the p56b oracle timeline): this sum tracked
/// the evicted GUEST mass exactly (0 → 840 MiB under the pressure pass;
/// −4 kB on the control page's fault-back; −~100 MiB on ARM4's
/// 25k-page pre-fault) while FC's own VmSwap stayed flat — the
/// EPT-dirtied page leaves no host PTE for the per-process counters,
/// but its swap slot is accounted to the shmem VMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestSwapEvidence {
    /// The guest_mem VMAs' `Swap:` sum, KiB.
    pub swap_kib: u64,
    /// guest_mem VMAs summed (diagnostics; the tiling's region count).
    pub vmas: usize,
}

/// Parse the guest-scoped swap evidence out of a `/proc/<pid>/smaps`
/// text: sum the `Swap:` field of every guest_mem VMA. The VMA headers
/// are identified and validated by the SAME parse the census aims with
/// — every guest_mem header line (identical maps line shape) is
/// collected and run through parse_guest_mem_spans_str (single inode,
/// exact tiling of [0, mem_size)) — so the guest scope is exactly the
/// VMAs the plan would pre-fault, no second heuristic. Block boundaries
/// are the smaps header lines (first token `hex-hex`); the p49 oracle's
/// looser `len>=6` test would misattribute the fields of a PATHLESS
/// (5-column) anonymous VMA to the VMA above it, so this parse does not
/// use it. Missing smaps content, a guest VMA whose block carries no
/// `Swap:` line, a non-numeric value, or a sum that overflows is LOUD —
/// the empty-plan proof must never fire on a guess about what was not
/// read.
pub fn parse_guest_smaps_swap(smaps: &str, mem_size: u64) -> Result<GuestSwapEvidence> {
    let mut headers = String::new();
    let mut in_guest = false;
    let mut block_had_swap = false;
    let mut swap_kib = 0u64;
    for line in smaps.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let is_header = cols.len() >= 5
            && cols[0].split_once('-').is_some_and(|(lo, hi)| {
                !lo.is_empty()
                    && !hi.is_empty()
                    && lo.chars().all(|c| c.is_ascii_hexdigit())
                    && hi.chars().all(|c| c.is_ascii_hexdigit())
            });
        if is_header {
            if in_guest && !block_had_swap {
                return Err(CasError::InvalidInput(
                    "smaps: a guest_mem VMA block carries no Swap: line — not a live \
                     /proc/<pid>/smaps"
                        .into(),
                ));
            }
            in_guest = cols[5..].join(" ") == crate::memsnap_fc::GUEST_MEM_MAPS_PATH;
            if in_guest {
                headers.push_str(line);
                headers.push('\n');
                block_had_swap = false;
            }
            continue;
        }
        if in_guest && cols.first().copied() == Some("Swap:") {
            let kb = cols
                .get(1)
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(|| {
                    CasError::InvalidInput(format!(
                        "smaps: Swap: value {:?} is not a KiB count",
                        cols.get(1)
                    ))
                })?;
            swap_kib = swap_kib.checked_add(kb).ok_or_else(|| {
                CasError::InvalidInput("smaps: the guest_mem Swap: sum overflows u64".into())
            })?;
            block_had_swap = true;
        }
    }
    if in_guest && !block_had_swap {
        return Err(CasError::InvalidInput(
            "smaps: a guest_mem VMA block carries no Swap: line — not a live \
             /proc/<pid>/smaps"
                .into(),
        ));
    }
    let vmas = crate::memsnap_fc::parse_guest_mem_spans_str(&headers, mem_size)?.len();
    Ok(GuestSwapEvidence { swap_kib, vmas })
}

/// Read the guest-scoped swap evidence from an open smaps file — the
/// fd the adapter brokered (it opened /proc/<fc-pid>/smaps as FC's
/// ancestor; yama=1 denies the sibling plan process the open) or the
/// AGENTVFS_PREFAULT_PROC_ROOT test path. One seq_file read, no page of
/// the target is ever touched.
pub fn read_guest_smaps_swap(smaps: &File, mem_size: u64) -> Result<GuestSwapEvidence> {
    use std::io::Read as _;
    let mut text = String::new();
    let mut f = smaps;
    f.read_to_string(&mut text)
        .map_err(|e| CasError::InvalidInput(format!("read smaps: {e}")))?;
    parse_guest_smaps_swap(&text, mem_size)
}

/// The smaps path under a /proc root — `<root>/<pid>/smaps`. The
/// p56c test seam beside read_swap_evidence's `<root>/meminfo`:
/// AGENTVFS_PREFAULT_PROC_ROOT remaps both, so a synthetic root drives
/// the whole decision without a live FC.
pub fn guest_smaps_path(proc_root: &std::path::Path, pid: u32) -> std::path::PathBuf {
    proc_root.join(format!("{pid}/smaps"))
}

/// The KiB-vs-floor compare both scopes share (u128: the floor is
/// env-supplied and must not overflow the decision; the boundary is
/// inclusive — used == floor fires).
pub fn swap_kib_within_floor(kib: u64, floor_mib: u64) -> bool {
    kib as u128 * 1024 <= floor_mib as u128 * MIB as u128
}

/// The p56c gate decision, in order: (a) the p56b global fast path; (b)
/// the per-VM refinement — global dirty, but the guest_mem smaps sum is
/// ≤ floor; (c) neither, so today's census + size gate run. `guest` is
/// None until the global check has NOT fired (the CLI reads smaps
/// lazily — the fast path stays one meminfo read), so a dirty global
/// with no guest evidence is decision (c), never a silent guest-clean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapProof {
    /// Global swap-in-use ≤ floor: no swap content anywhere, the class
    /// is empty for every VM on the host.
    CleanGlobal,
    /// Global dirty but the guest's own sum ≤ floor: the in-use slots
    /// are not this VM's, the class is empty for THIS VM.
    CleanGuest,
    /// Neither proof: the census + size gate decide (accepted-risk
    /// abstention shape unchanged).
    InUse,
}

/// The pure decision core over both evidences (unit-testable without
/// env races; the CLI calls it after reading what the order requires).
pub fn decide_swap_proof(
    global: &SwapEvidence,
    guest: Option<&GuestSwapEvidence>,
    floor_mib: u64,
) -> SwapProof {
    if global.proven_clean(floor_mib) {
        SwapProof::CleanGlobal
    } else if guest.is_some_and(|g| swap_kib_within_floor(g.swap_kib, floor_mib)) {
        SwapProof::CleanGuest
    } else {
        SwapProof::InUse
    }
}

impl SwapProof {
    /// The stderr marker the plan prints — the exact tokens the adapter
    /// greps and the oracle asserts: `proof=swap-clean scope=global` /
    /// `proof=swap-clean scope=guest` for the two empty-plan proofs,
    /// `proof=swap-in-use` for the census path. p56b's marker was the
    /// scope-less `proof=swap-clean`; the clean arm now always carries a
    /// scope, or the guest refinement would be indistinguishable in the
    /// record (the adapter maps scope=guest to its own distinct
    /// prefault_proof value).
    pub fn marker(&self) -> &'static str {
        match self {
            SwapProof::CleanGlobal => "proof=swap-clean scope=global",
            SwapProof::CleanGuest => "proof=swap-clean scope=guest",
            SwapProof::InUse => "proof=swap-in-use",
        }
    }
}

/// Parse a plan stderr's proof marker back — the executable grammar the
/// adapter and the p49 oracle grep: the first line carrying a proof=
/// token decides. A clean marker without a scope (the p56b shape, no
/// emitter produces it anymore), an unknown proof value, or no marker
/// at all is None — never a guess.
pub fn parse_proof_marker(stderr: &str) -> Option<SwapProof> {
    let line = stderr.lines().find(|l| l.contains("proof="))?;
    [SwapProof::CleanGuest, SwapProof::CleanGlobal, SwapProof::InUse]
        .into_iter()
        .find(|p| line.contains(p.marker()))
}

/// Parse the floor knob (None = unset → 0). Pure, like
/// parse_prefault_max_mib, so the rules are unit-testable without env
/// races between parallel tests.
pub fn parse_prefault_swap_floor_mib(val: Option<&str>) -> Result<u64> {
    match val {
        None => Ok(0),
        Some(s) => s.trim().parse::<u64>().map_err(|_| {
            CasError::InvalidInput(format!(
                "{PREFAULT_SWAP_FLOOR_MIB_ENV}: {s:?} is not a MiB count"
            ))
        }),
    }
}

/// The swap floor in MiB, from the environment.
pub fn prefault_swap_floor_mib_from_env() -> Result<u64> {
    match std::env::var(PREFAULT_SWAP_FLOOR_MIB_ENV) {
        Ok(v) => parse_prefault_swap_floor_mib(Some(&v)),
        Err(std::env::VarError::NotPresent) => parse_prefault_swap_floor_mib(None),
        Err(std::env::VarError::NotUnicode(v)) => {
            parse_prefault_swap_floor_mib(Some(&v.to_string_lossy()))
        }
    }
}

/// The /proc root for the swap evidence (pure half; the default is
/// testable without env races).
pub fn prefault_proc_root_from(val: Option<&str>) -> std::path::PathBuf {
    val.filter(|s| !s.is_empty())
        .map_or_else(|| std::path::PathBuf::from("/proc"), Into::into)
}

/// The /proc root from the environment (test-only override knob).
pub fn prefault_proc_root() -> std::path::PathBuf {
    prefault_proc_root_from(std::env::var(PREFAULT_PROC_ROOT_ENV).ok().as_deref())
}

/// The census: over the brokered memfd's guest_mem regions, the safe
/// pre-fault set = mincore-absent ∩ (pagemap-bit-62 ∪
/// parent-chunk-non-zero), translated to guest-physical ranges and
/// size-gated. `pagemap` is FC's
/// /proc/<fc-pid>/pagemap (opened directly or brokered — reading it
/// needs PTRACE_MODE_READ on FC, which a sibling does not have under
/// yama=1; an ancestor passes it with --pagemap-fd); `spans` came from
/// parse_guest_mem_maps_va; `max_bytes` from prefault_max_bytes_from_env;
/// `parent` is the split's --parent-manifest per-slot chunk space (None =
/// parentless full: no inheritance, no staleness, bit-62 alone scopes —
/// see the measured-divergence note above). The parent union needs no
/// page reads either (hash comparisons only), so the census still cannot
/// change the residency it reports.
pub fn prefault_census(
    pagemap: &File,
    memfd: &File,
    spans: &[LiveRegionVa],
    mem_size: u64,
    max_bytes: u64,
    parent: Option<&[Hash]>,
) -> Result<PrefaultCensus> {
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(CasError::InvalidInput(format!(
            "mem size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
        )));
    }
    let page_count = (mem_size / PAGE_SIZE) as usize;
    if let Some(p) = parent {
        if p.len() != page_count {
            return Err(CasError::InvalidInput(format!(
                "parent manifest has {} pages, the tiling {page_count} — the plan \
                 would scope the wrong snapshot",
                p.len()
            )));
        }
    }
    let zero = zero_chunk_hash();
    let regions = region_gpas(spans, mem_size)?;
    let mut stats = PrefaultStats::default();
    let mut ranges: Vec<PrefaultRange> = Vec::new();
    for (span, gpa_base) in regions {
        // The split's view: absent here is the miss the census scopes.
        let resident = mincore_region(memfd, &span.region)?;
        let n = resident.len();
        // FC's view, chunked like the p49 oracle's census.
        let first_entry = span.vbase / PAGE_SIZE;
        let mut swapped = vec![false; n];
        let mut got = 0usize;
        while got < n {
            let chunk = PAGEMAP_CHUNK_ENTRIES.min(n - got);
            let mut buf = vec![0u8; chunk * 8];
            pagemap
                .read_exact_at(&mut buf, (first_entry + got as u64) * 8)
                .map_err(|e| {
                    CasError::InvalidInput(format!(
                        "read pagemap entry {:#x}: {e}",
                        first_entry + got as u64
                    ))
                })?;
            for (i, e) in buf.chunks_exact(8).enumerate() {
                match pte_state(u64::from_le_bytes(e.try_into().expect("chunks_exact(8)"))) {
                    PteState::Present => stats.pagemap_present_pages += 1,
                    PteState::Swapped => {
                        stats.pagemap_swapped_pages += 1;
                        swapped[got + i] = true;
                    }
                    PteState::Unmapped => {}
                }
            }
            got += chunk;
        }
        // The intersect-and-union and the accounting. The parent's page
        // space is linear over the memfd (slot == file_off/4096 + i), the
        // same arithmetic split_present_pages inherits by.
        let base_slot = (span.region.file_off / PAGE_SIZE) as usize;
        let scoped: Vec<bool> = (0..n)
            .map(|i| {
                let danger = swapped[i]
                    || parent.is_some_and(|p| p[base_slot + i] != zero);
                danger && resident[i] & 1 == 0
            })
            .collect();
        for i in 0..n {
            if resident[i] & 1 != 0 {
                stats.mincore_present_pages += 1;
            } else {
                stats.mincore_absent_pages += 1;
                if scoped[i] {
                    stats.scoped_pages += 1;
                    if !swapped[i] {
                        stats.parent_residual_pages += 1;
                    }
                }
            }
        }
        ranges.extend(scoped_ranges(gpa_base, &scoped));
    }
    stats.ranges = ranges.len();
    stats.bytes = ranges.iter().map(|r| r.size).sum();
    // A pagemap that reads ALL-zero while the page cache holds resident
    // pages is not a live state (a loaded guest always leaves some FC
    // PTE behind) — it is bit masking or the wrong fd, and an empty plan
    // built on it would be silently wrong. Loud, never a guess.
    if stats.pagemap_present_pages == 0
        && stats.pagemap_swapped_pages == 0
        && stats.mincore_present_pages > 0
    {
        return Err(CasError::InvalidInput(format!(
            "pagemap reads all-zero over {} guest_mem pages while mincore shows {} \
             resident — the entry bits are masked or the fd is wrong; the adapter \
             (FC's ancestor) must broker /proc/<fc-pid>/pagemap via --pagemap-fd",
            stats.mincore_present_pages + stats.mincore_absent_pages,
            stats.mincore_present_pages
        )));
    }
    size_gate(stats.bytes, max_bytes)?;
    Ok(PrefaultCensus {
        plan: PrefaultPlan { ranges },
        stats,
    })
}

#[cfg(test)]
mod tests {
    //! The p56 census's pure cores — region mirror, pagemap
    //! classification, coalescing, GPA translation, the size gate, the
    //! env knob, the pinned JSON — the p56b/p56c swap-evidence cores
    //! (meminfo, the guest-smaps parse, the scoped decision and its
    //! markers) — plus one plumbing test over a REAL memfd + this
    //! process's own /proc maps and pagemap (swapped pages
    //! cannot be produced in a unit test; the bit-62 arm is covered by
    //! the classification tests).
    use super::*;

    #[test]
    fn arch_mirror_matches_the_recorded_shapes() {
        let single = |mib: u64| vec![(0u64, mib * MIB)];
        // ≤ 3 GiB: one identity region (mem_size_mib under the hole).
        assert_eq!(arch_dram_regions_x86_64(2 * MIB * 1024), single(2048));
        assert_eq!(arch_dram_regions_x86_64(3 << 30), single(3072));
        // the adapter's 4 GiB shape: the spec's pinned two regions
        assert_eq!(
            arch_dram_regions_x86_64(4 << 30),
            vec![(0, 3 << 30), (4 << 30, 1 << 30)]
        );
        // larger guests continue above the hole, one region per gap
        assert_eq!(
            arch_dram_regions_x86_64(6 << 30),
            vec![(0, 3 << 30), (4 << 30, 3 << 30)]
        );
        // past the 64-bit MMIO hole at [256 GiB, 512 GiB)
        assert_eq!(
            arch_dram_regions_x86_64(258 << 30),
            vec![(0, 3 << 30), (4 << 30, 252 << 30), (512 << 30, 3 << 30)]
        );
        // every shape tiles exactly, page-aligned
        for mib in [2u64, 2048, 3072, 4096, 6144, 264192] {
            let size = mib * MIB;
            assert_eq!(size % PAGE_SIZE, 0);
            assert_eq!(
                arch_dram_regions_x86_64(size).iter().map(|r| r.1).sum::<u64>(),
                size,
                "{mib} MiB shape must tile exactly"
            );
        }
    }

    #[test]
    fn pte_state_reads_the_pagemap_bits() {
        assert_eq!(pte_state(0), PteState::Unmapped);
        // PFN bits alone (what an unprivileged-but-ptrace-allowed reader
        // sees masked) are unmapped, not swapped
        assert_eq!(pte_state(0x0000_00ff_ffff_f000), PteState::Unmapped);
        assert_eq!(pte_state(1 << 62), PteState::Swapped);
        // bit 62 + soft-dirty/file bits still reads swapped
        assert_eq!(pte_state((1 << 62) | (1 << 55) | (1 << 61)), PteState::Swapped);
        // present wins when both are set (the oracle's precedence)
        assert_eq!(pte_state(1 << 63), PteState::Present);
        assert_eq!(pte_state((1 << 63) | (1 << 62)), PteState::Present);
    }

    #[test]
    fn page_runs_coalesces_adjacent_pages() {
        assert_eq!(page_runs(&[]), vec![]);
        assert_eq!(page_runs(&[false; 8]), vec![]);
        assert_eq!(page_runs(&[true; 8]), vec![(0, 8)]);
        assert_eq!(page_runs(&[true, true, false, true, true, true]), vec![(0, 2), (3, 3)]);
        assert_eq!(
            page_runs(&[false, true, false, true, false, true]),
            vec![(1, 1), (3, 1), (5, 1)]
        );
    }

    #[test]
    fn translation_maps_offsets_to_gpas_per_region() {
        let spans = [
            LiveRegionVa {
                region: crate::memsnap_fc::LiveRegion {
                    file_off: 0,
                    len: 3 << 30,
                },
                vbase: 0x7f1000000000,
            },
            LiveRegionVa {
                region: crate::memsnap_fc::LiveRegion {
                    file_off: 3 << 30,
                    len: 1 << 30,
                },
                vbase: 0x7f2000000000,
            },
        ];
        let regions = region_gpas(&spans, 4 << 30).unwrap();
        assert_eq!(regions[0].1, 0, "region 0 is identity");
        assert_eq!(regions[1].1, 4 << 30, "region 1 jumps the 3–4 GiB hole");
        // in-region runs translate by the region base; a run ending
        // region 0 and one starting region 1 stay two ranges (the MMIO
        // hole is between them — cross-region adjacency is not GPA
        // adjacency)
        let r0 = scoped_ranges(0, &[
            false, // 0x0
            true, true, true, // [0x1000, 0x4000)
            false, false, true, false,
        ]);
        assert_eq!(
            r0,
            vec![
                PrefaultRange { gpa: 0x1000, size: 3 * PAGE_SIZE },
                PrefaultRange { gpa: 0x6000, size: PAGE_SIZE },
            ]
        );
        let r1 = scoped_ranges(4 << 30, &[true]);
        assert_eq!(r1, vec![PrefaultRange { gpa: 4 << 30, size: PAGE_SIZE }]);
        // a tiling that does not match the mirror is refused, never
        // guessed (here: the second region is one page short)
        let short = [
            spans[0],
            LiveRegionVa {
                region: crate::memsnap_fc::LiveRegion {
                    file_off: 3 << 30,
                    len: (1 << 30) - PAGE_SIZE,
                },
                vbase: 0x7f2000000000,
            },
        ];
        assert!(region_gpas(&short, 4 << 30).is_err());
    }

    #[test]
    fn size_gate_trips_loudly() {
        assert!(size_gate(0, 0).is_ok());
        assert!(size_gate(256 * MIB, 256 * MIB).is_ok());
        let err = size_gate(256 * MIB + PAGE_SIZE, 256 * MIB).unwrap_err().to_string();
        assert!(err.contains("256 MiB"), "message shows the set: {err}");
        assert!(err.contains(PREFAULT_MAX_MIB_ENV), "message names the knob: {err}");
    }

    #[test]
    fn knob_parsing_rules() {
        assert_eq!(parse_prefault_max_mib(None).unwrap(), DEFAULT_PREFAULT_MAX_MIB);
        assert_eq!(parse_prefault_max_mib(Some("512")).unwrap(), 512);
        assert_eq!(parse_prefault_max_mib(Some(" 64 ")).unwrap(), 64);
        for bad in ["0", "", "abc", "-1", "1.5"] {
            assert!(parse_prefault_max_mib(Some(bad)).is_err(), "{bad:?} must fail");
        }
    }

    #[test]
    fn swap_floor_parsing_rules() {
        // unset → 0: clean means EXACTLY clean by default (any allocated
        // slot defeats attribution, so the floor must not forgive one)
        assert_eq!(parse_prefault_swap_floor_mib(None).unwrap(), 0);
        assert_eq!(parse_prefault_swap_floor_mib(Some("0")).unwrap(), 0);
        assert_eq!(parse_prefault_swap_floor_mib(Some("16")).unwrap(), 16);
        assert_eq!(parse_prefault_swap_floor_mib(Some(" 4 ")).unwrap(), 4);
        for bad in ["", "abc", "-1", "1.5"] {
            assert!(parse_prefault_swap_floor_mib(Some(bad)).is_err(), "{bad:?} must fail");
        }
    }

    #[test]
    fn swap_evidence_parses_meminfo() {
        // the live shape this host reports (both lines, kB unit)
        let e = parse_swap_evidence(
            "MemTotal:       63407492 kB\n\
             SwapTotal:      8388604 kB\n\
             SwapFree:       3461752 kB\n",
        )
        .unwrap();
        assert_eq!((e.total_kib, e.free_kib), (8_388_604, 3_461_752));
        assert_eq!(e.used_kib(), 4_926_852);
        assert!(!e.proven_clean(0), "4.7 GiB in use is not clean");
        assert!(!e.proven_clean(4096), "floor below the counter must not fire");
        assert!(e.proven_clean(8192), "floor above it fires");
        // the boundary is inclusive: used == floor exactly
        let exact = SwapEvidence { total_kib: 16 * 1024, free_kib: 0 };
        assert!(exact.proven_clean(16), "used 16 MiB == floor 16 MiB");
        assert!(!exact.proven_clean(15), "used above floor must not fire");
        // no swap configured: used 0, the proof correctly fires (a dirty
        // shmem page can never leave RAM without a swap area)
        let none = parse_swap_evidence("SwapTotal:       0 kB\nSwapFree:       0 kB\n").unwrap();
        assert_eq!(none.used_kib(), 0);
        assert!(none.proven_clean(0));
        // the no-pressure clean shape
        let clean = parse_swap_evidence("SwapTotal:  8388604 kB\nSwapFree:  8388604 kB\n").unwrap();
        assert!(clean.proven_clean(0));
        // a floor large enough to overflow u64 MiB→bytes still decides right
        let big = SwapEvidence { total_kib: u64::MAX, free_kib: 0 };
        assert!(big.proven_clean(u64::MAX), "u128 math must not overflow");
        assert!(!big.proven_clean(1 << 10));
        // SwapFree > SwapTotal is not a live counter pair — loud
        let err = parse_swap_evidence("SwapTotal: 10 kB\nSwapFree: 20 kB\n").unwrap_err().to_string();
        assert!(err.contains("exceeds SwapTotal"), "{err}");
        // missing either line is not meminfo — loud, never 0 by accident
        for text in ["", "MemTotal: 1 kB\n", "SwapTotal: 1 kB\n", "SwapFree: 1 kB\n"] {
            let err = parse_swap_evidence(text).unwrap_err().to_string();
            assert!(err.contains("not /proc/meminfo"), "{text:?}: {err}");
        }
        // a malformed value line is loud too
        assert!(parse_swap_evidence("SwapTotal: x kB\nSwapFree: 0 kB\n").is_err());
    }

    /// The swap-clean short-circuit, end to end through a synthetic /proc
    /// (the RBAPPLY_PROC house pattern — AGENTVFS_PREFAULT_PROC_ROOT
    /// points the read at a fixture; the driver never sets it): a clean
    /// counter must produce the sanctioned empty plan on stdout, the
    /// proof marker on stderr, and exit 0, while an in-use counter takes
    /// the census path (which then needs a live FC and is covered by the
    /// oracle/A-B, not here). The real-/proc read rides the same call.
    #[test]
    fn swap_clean_short_circuit_via_synthetic_proc() {
        // the real /proc read must parse what the host reports (any live
        // counter pair; the counters move between reads — total is stable
        // and used must track the pair, presence is what is testable)
        let real = read_swap_evidence(std::path::Path::new("/proc")).expect("real meminfo");
        assert!(real.used_kib() <= real.total_kib);
        assert_eq!(
            read_swap_evidence(&prefault_proc_root_from(None))
                .expect("real meminfo again")
                .total_kib,
            real.total_kib,
            "no override → the real /proc",
        );
        // the synthetic root: rbapply_test.py's proc fixture shape
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("meminfo"),
            "MemTotal: 1000 kB\nSwapTotal: 512 kB\nSwapFree: 512 kB\n",
        )
        .expect("meminfo fixture");
        let clean = read_swap_evidence(tmp.path()).expect("clean fixture");
        assert_eq!(clean.used_kib(), 0);
        assert!(clean.proven_clean(0), "clean counter proves the class empty");
        // the decision the CLI makes on each: clean → the sanctioned empty
        // plan; in-use → the census path (floor 0, one page allocated)
        std::fs::write(
            tmp.path().join("meminfo"),
            "SwapTotal: 512 kB\nSwapFree: 511 kB\n",
        )
        .expect("meminfo fixture 2");
        let in_use = read_swap_evidence(tmp.path()).expect("in-use fixture");
        assert_eq!(in_use.used_kib(), 1);
        assert!(!in_use.proven_clean(0), "any allocated slot defeats the proof");
        assert!(in_use.proven_clean(1), "floor >= used fires (a bound, not a proof)");
        // the override knob resolves the root; empty string = unset
        assert_eq!(prefault_proc_root_from(None), std::path::Path::new("/proc"));
        assert_eq!(
            prefault_proc_root_from(Some("")),
            std::path::Path::new("/proc"),
            "empty override = unset, never /"
        );
        assert_eq!(
            prefault_proc_root_from(Some(tmp.path().to_str().unwrap())),
            tmp.path()
        );
        // a root without meminfo is loud, never a silent clean
        let empty = tempfile::tempdir().expect("tempdir 2");
        let err = read_swap_evidence(empty.path()).unwrap_err().to_string();
        assert!(err.contains("meminfo"), "{err}");
    }

    /// A smaps text in the FC shape: unrelated VMAs (a pathless anon
    /// block, whose `Swap:` must NOT be attributed to the guest just
    /// because it follows a guest VMA), then the two guest_mem blocks
    /// with their `Swap:` fields. `guest_kb` sets each guest block's
    /// Swap: line, `other_kb` the anon block's.
    fn synthetic_smaps(guest_kb: u64, other_kb: u64) -> String {
        format!(
            "7f0000000000-7f0000001000 rw-p 00000000 00:00 0\n\
             Size:                  4 kB\n\
             Swap:                  {other_kb} kB\n\
             500000000000-5000c0000000 rw-s 00000000 00:05 55885        /memfd:guest_mem (deleted)\n\
             Size:             3145728 kB\n\
             Swap:              {guest_kb} kB\n\
             600000000000-600040000000 rw-s c0000000 00:05 55885        /memfd:guest_mem (deleted)\n\
             Size:             1048576 kB\n\
             Swap:              {guest_kb} kB\n"
        )
    }

    /// p56c: the guest-scope parse — only the guest_mem VMAs' Swap:
    /// counts, identified through the SAME tiling validation the census
    /// aims at, loud on every malformation.
    #[test]
    fn guest_smaps_swap_parses_only_the_guest_vmas() {
        // this host's standing shape: the guest clean while 4 GiB of
        // daemon swap sits elsewhere (the anon block here) — the exact
        // case the per-VM proof exists for
        let g = parse_guest_smaps_swap(&synthetic_smaps(0, 4 * 1024 * 1024), 4 << 30)
            .expect("guest-clean smaps");
        assert_eq!(g.swap_kib, 0);
        assert_eq!(g.vmas, 2, "the two guest_mem regions");
        // the oracle's measured pressure shape: the guest sum carries
        // the evicted mass (840 MiB = 860160 kB), split across regions
        let g = parse_guest_smaps_swap(&synthetic_smaps(430_080, 4 * 1024 * 1024), 4 << 30)
            .expect("guest-dirty smaps");
        assert_eq!(g.swap_kib, 860_160, "both guest VMAs sum");
        // the smaps path under a /proc root (the synthetic test seam)
        assert_eq!(
            guest_smaps_path(std::path::Path::new("/proc"), 4242),
            std::path::Path::new("/proc/4242/smaps")
        );
        // the same fixture through the file path: read_guest_smaps_swap
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("s"), synthetic_smaps(0, 1)).expect("fixture");
        let f = std::fs::File::open(tmp.path().join("s")).expect("open");
        let g = read_guest_smaps_swap(&f, 4 << 30).expect("via file");
        assert_eq!(g.swap_kib, 0);
        // this process's own smaps is NOT asserted here: the sibling
        // census tests map a REAL guest_mem memfd in this same process,
        // so a concurrent /proc/self/smaps read legitimately contains
        // guest VMAs — the no-guest-lines guard is covered by the empty
        // text case below instead
        // missing Swap: line inside a guest block is loud — the p49
        // oracle's looser header test (cols>=6) would instead silently
        // attribute the NEXT block's fields
        let missing = "500000000000-5000c0000000 rw-s 00000000 00:05 55885        /memfd:guest_mem (deleted)\n\
                       Size:             3145728 kB\n\
                       600000000000-600040000000 rw-s c0000000 00:05 55885        /memfd:guest_mem (deleted)\n\
                       Size:             1048576 kB\n\
                       Swap:                   8 kB\n";
        let err = parse_guest_smaps_swap(missing, 4 << 30).unwrap_err().to_string();
        assert!(err.contains("no Swap: line"), "{err}");
        // a malformed Swap: value is loud, never 0
        let bad_val = "500000000000-5000c0000000 rw-s 00000000 00:05 55885        /memfd:guest_mem (deleted)\n\
                       Swap:              x kB\n\
                       600000000000-600040000000 rw-s c0000000 00:05 55885        /memfd:guest_mem (deleted)\n\
                       Swap:                   8 kB\n";
        assert!(parse_guest_smaps_swap(bad_val, 4 << 30).is_err());
        // a non-numeric "value" on a header-shaped line is loud, not a
        // skipped guest block
        let bad_addr = synthetic_smaps(0, 0).replacen(
            "500000000000-5000c0000000",
            "500000000000-zzzzzzzzzzzz",
            1,
        );
        assert!(parse_guest_smaps_swap(&bad_addr, 4 << 30).is_err());
        // empty text is loud (no guest VMA at all)
        let err = parse_guest_smaps_swap("", 4 << 30).unwrap_err().to_string();
        assert!(err.contains("no /memfd:guest_mem"), "{err}");
        // the guest scope must tile: two VMAs naming only 3 GiB of the
        // declared 4 GiB is refused (the same never-a-guess rule as the
        // census's own region_gpas)
        let short = "500000000000-5000c0000000 rw-s 00000000 00:05 55885        /memfd:guest_mem (deleted)\n\
                     Swap:                   0 kB\n\
                     600000000000-600030000000 rw-s c0000000 00:05 55885        /memfd:guest_mem (deleted)\n\
                     Swap:                   0 kB\n";
        assert!(parse_guest_smaps_swap(short, 4 << 30).is_err());
    }

    /// p56c: the scoped decision — the order, the floor semantics on
    /// both counters, and the absent-guest case.
    #[test]
    fn swap_proof_scopes_in_order() {
        // this host's no-pressure shape: ~4 GiB daemon swap global, the
        // guest itself clean — the global alone must NOT fire, the guest
        // scope must (THE p56c case)
        let dirty_global = parse_swap_evidence(
            "SwapTotal:  8388604 kB\nSwapFree:  4190568 kB\n", // used 4198036
        )
        .unwrap();
        let clean_guest = GuestSwapEvidence { swap_kib: 0, vmas: 2 };
        assert!(!dirty_global.proven_clean(0), "global alone is dirty");
        assert_eq!(
            decide_swap_proof(&dirty_global, Some(&clean_guest), 0),
            SwapProof::CleanGuest,
            "guest-clean fires despite the daemon swap",
        );
        // the oracle's pressure shape: the guest sum carries ~840 MiB —
        // neither proof may fire (the census must run)
        let dirty_guest = GuestSwapEvidence { swap_kib: 860_160, vmas: 2 };
        assert_eq!(
            decide_swap_proof(&dirty_global, Some(&dirty_guest), 0),
            SwapProof::InUse,
        );
        // global clean wins before the guest is even read (the fast
        // path; the CLI passes None there)
        let clean_global = parse_swap_evidence(
            "SwapTotal:  8388604 kB\nSwapFree:  8388604 kB\n",
        )
        .unwrap();
        assert_eq!(
            decide_swap_proof(&clean_global, None, 0),
            SwapProof::CleanGlobal,
        );
        // and it outranks a DIRTY guest too (global 0 means no swap
        // content anywhere — a nonzero guest sum there would be a
        // counter inconsistency, but the order is still global-first)
        assert_eq!(
            decide_swap_proof(&clean_global, Some(&dirty_guest), 0),
            SwapProof::CleanGlobal,
        );
        // global dirty, no guest evidence: decision (c), never a silent
        // guest-clean (the CLI reads smaps before deciding, so this
        // shape means "not supplied" — loud at the read, InUse here)
        assert_eq!(
            decide_swap_proof(&dirty_global, None, 0),
            SwapProof::InUse,
        );
        // the floor binds BOTH counters: 100 MiB of guest swap fires
        // under a 100 MiB floor (inclusive boundary) but not under 99,
        // and a global counter at exactly 100 MiB used fires on the
        // global path alone
        let guest_100 = GuestSwapEvidence { swap_kib: 100 * 1024, vmas: 2 };
        assert_eq!(
            decide_swap_proof(&dirty_global, Some(&guest_100), 100),
            SwapProof::CleanGuest,
        );
        assert_eq!(
            decide_swap_proof(&dirty_global, Some(&guest_100), 99),
            SwapProof::InUse,
        );
        let global_100 = parse_swap_evidence("SwapTotal: 200000 kB\nSwapFree: 97600 kB\n")
            .unwrap(); // used 102400 kB = 100 MiB exactly
        assert_eq!(
            decide_swap_proof(&global_100, Some(&dirty_guest), 100),
            SwapProof::CleanGlobal,
        );
        assert_eq!(
            decide_swap_proof(&global_100, Some(&dirty_guest), 99),
            SwapProof::InUse,
        );
        // a floor large enough to overflow u64 MiB→bytes still decides
        assert!(swap_kib_within_floor(u64::MAX, u64::MAX), "u128 math");
        assert!(!swap_kib_within_floor(u64::MAX, 1 << 10));
    }

    /// p56c: the marker grammar — the adapter and the oracle parse the
    /// plan's stderr with parse_proof_marker; the scope is what tells
    /// the two clean proofs apart.
    #[test]
    fn proof_markers_round_trip() {
        assert_eq!(SwapProof::CleanGlobal.marker(), "proof=swap-clean scope=global");
        assert_eq!(SwapProof::CleanGuest.marker(), "proof=swap-clean scope=guest");
        assert_eq!(SwapProof::InUse.marker(), "proof=swap-in-use");
        for p in [SwapProof::CleanGlobal, SwapProof::CleanGuest, SwapProof::InUse] {
            let line = format!("PREFAULT-PLAN {} swap-used=1KiB floor=0MiB — …", p.marker());
            assert_eq!(parse_proof_marker(&line), Some(p), "{line}");
        }
        // multi-line stderr: the first proof= line decides
        assert_eq!(
            parse_proof_marker("noise\nPREFAULT-PLAN proof=swap-clean scope=guest x\nmore"),
            Some(SwapProof::CleanGuest),
        );
        // the CLEAN markers are distinct tokens — scope=guest must not
        // parse as the global proof and vice versa
        assert_ne!(
            parse_proof_marker(&format!("x {} x", SwapProof::CleanGuest.marker())),
            Some(SwapProof::CleanGlobal),
        );
        assert_ne!(
            parse_proof_marker(&format!("x {} x", SwapProof::CleanGlobal.marker())),
            Some(SwapProof::CleanGuest),
        );
        // no marker, an unknown proof value, or a scope-less clean (the
        // p56b shape, no longer emitted) is None — never a guess
        assert_eq!(parse_proof_marker("size gate tripped"), None);
        assert_eq!(parse_proof_marker("proof=swap-banana"), None);
        assert_eq!(parse_proof_marker("proof=swap-clean\n"), None);
    }

    #[test]
    fn json_shape_is_pinned() {
        assert_eq!(serde_json::to_string(&PrefaultPlan { ranges: vec![] }).unwrap(),
            r#"{"ranges":[]}"#);
        assert_eq!(
            serde_json::to_string(&PrefaultPlan {
                ranges: vec![
                    PrefaultRange { gpa: 0, size: 2 * PAGE_SIZE },
                    PrefaultRange { gpa: 4 << 30, size: PAGE_SIZE },
                ]
            })
            .unwrap(),
            r#"{"ranges":[{"gpa":0,"size":8192},{"gpa":4294967296,"size":4096}]}"#
        );
    }

    /// The end-to-end census over a synthetic pagemap: swapped pages
    /// cannot be produced against a real process in a unit test, so the
    /// FC PTE view is a crafted file (bit 62 exactly where the test
    /// wants it) and the page-cache view is a real memfd in the 4 GiB
    /// two-region shape. Proves the intersect (swapped-but-resident is
    /// excluded), the coalescing, the hole-jumping GPA translation, the
    /// stats, and the gate firing inside prefault_census.
    #[test]
    fn census_scopes_bit62_against_mincore_with_a_synthetic_pagemap() {
        use std::os::unix::fs::FileExt;
        use std::os::unix::io::FromRawFd;
        const MEM_SIZE: u64 = 4 << 30;
        let r0_pages: u64 = (3 << 30) / PAGE_SIZE;
        let fd = unsafe { libc::syscall(libc::SYS_memfd_create, c"prefault-synth".as_ptr(), 0) };
        assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
        // SAFETY: fresh fd from the syscall above, owned from here on.
        // Named prefault-synth, NOT guest_mem: this test runs beside the
        // real-maps test in one process, and any /memfd:guest_mem lines
        // it leaves in /proc/self/maps would break that parse's tiling.
        let memfd = unsafe { File::from_raw_fd(fd as i32) };
        memfd.set_len(MEM_SIZE).expect("memfd set_len");
        // page-cache-resident pages: region 0 slot 4 (PTE-unmapped) and
        // region 1 slot 1 (also swapped in the synthetic view — the
        // intersect must exclude it).
        let page = [9u8; PAGE_SIZE as usize];
        memfd.write_at(&page, 4 * PAGE_SIZE).expect("write r0");
        memfd.write_at(&page, (r0_pages + 1) * PAGE_SIZE).expect("write r1");

        // the synthetic FC view at a far-away, page-aligned vbase: bit 62
        // on region 0 slots 1-3 and region 1 slot 0, bit 63 on region 1
        // slot 1, everything else no PTE.
        let vbase0: u64 = 0x5000_0000_0000;
        let vbase1: u64 = 0x6000_0000_0000;
        let mut pm = tempfile::tempfile().expect("pagemap tempfile");
        // the real /proc pagemap covers the whole VA span; a synthetic one
        // must be sized to match or the chunked reads run off the end.
        pm.set_len((vbase1 / PAGE_SIZE + (1 << 30) / PAGE_SIZE) * 8)
            .expect("pagemap set_len");
        let entry = |pm: &mut File, vbase: u64, idx: u64, bits: u64| {
            pm.write_all_at(&bits.to_le_bytes(), ((vbase / PAGE_SIZE) + idx) * 8)
                .expect("pagemap entry");
        };
        entry(&mut pm, vbase0, 1, 1 << 62);
        entry(&mut pm, vbase0, 2, 1 << 62);
        entry(&mut pm, vbase0, 3, 1 << 62);
        entry(&mut pm, vbase1, 0, 1 << 62);
        entry(&mut pm, vbase1, 1, 1 << 63);

        let spans = [
            LiveRegionVa {
                region: crate::memsnap_fc::LiveRegion { file_off: 0, len: 3 << 30 },
                vbase: vbase0,
            },
            LiveRegionVa {
                region: crate::memsnap_fc::LiveRegion { file_off: 3 << 30, len: 1 << 30 },
                vbase: vbase1,
            },
        ];
        // 4 scoped pages = 16 KiB; a 12 KiB ceiling must refuse loudly.
        let ceiling = 3 * PAGE_SIZE;
        let err = prefault_census(&pm, &memfd, &spans, MEM_SIZE, ceiling, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds"), "gate message: {err}");
        // and the same census under a roomy ceiling emits the exact plan:
        // region 0 slots 1-3 coalesce to one range at GPA 0x1000; region
        // 1 slot 0 lands at GPA 4 GiB (the 3-4 GiB hole jumped); slot 1
        // (swapped BUT resident) and slot 4 (resident, no PTE) stay out.
        let census = prefault_census(
            &pm, &memfd, &spans, MEM_SIZE, DEFAULT_PREFAULT_MAX_MIB * MIB, None,
        )
        .expect("census");
        assert_eq!(
            census.plan,
            PrefaultPlan {
                ranges: vec![
                    PrefaultRange { gpa: PAGE_SIZE, size: 3 * PAGE_SIZE },
                    PrefaultRange { gpa: 4 << 30, size: PAGE_SIZE },
                ]
            }
        );
        assert_eq!(census.stats.pagemap_swapped_pages, 4);
        assert_eq!(census.stats.pagemap_present_pages, 1);
        assert_eq!(census.stats.scoped_pages, 4);
        assert_eq!(census.stats.ranges, 2);
        assert_eq!(census.stats.bytes, 4 * PAGE_SIZE);
        assert_eq!(census.stats.mincore_present_pages, 2);
        // a pagemap that reads all-zero while pages are resident is the
        // masked-bits failure — loud, never an empty plan.
        let zeros = tempfile::tempfile().expect("zero pagemap");
        zeros
            .set_len((vbase1 / PAGE_SIZE + (1 << 30) / PAGE_SIZE) * 8)
            .expect("zero pagemap set_len");
        let err = prefault_census(&zeros, &memfd, &spans, MEM_SIZE, u64::MAX, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("masked or the fd is wrong"), "guard message: {err}");
    }

    /// The p56 measured-divergence fallback: the p49 reproduction's S is
    /// pagemap-UNMAPPED (no bit 62 — the EPT-dirtied, cleanly-unmapped
    /// path) while its PARENT manifest slot holds a non-zero chunk. The
    /// parent union must scope exactly that page, and ONLY absent ones:
    /// a parent-nonzero slot that is mincore-resident stays out (the
    /// split will hash it fresh anyway). A parent space that disagrees
    /// with the tiling is refused loudly, never scoped by a wrong map.
    #[test]
    fn parent_union_scopes_the_ept_dirtied_evicted_page() {
        use std::os::unix::io::FromRawFd;
        const MEM_SIZE: u64 = 4 << 30;
        let r0_pages: u64 = (3 << 30) / PAGE_SIZE;
        let fd = unsafe { libc::syscall(libc::SYS_memfd_create, c"prefault-parent".as_ptr(), 0) };
        assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
        // SAFETY: fresh fd from the syscall above, owned from here on.
        // Named prefault-parent, not guest_mem, to keep this process's
        // own /memfd:guest_mem tiling (sibling tests) intact.
        let memfd = unsafe { File::from_raw_fd(fd as i32) };
        memfd.set_len(MEM_SIZE).expect("memfd set_len");
        // resident page (parent-nonzero TOO — must stay OUT: the split
        // hashes it fresh) and an absent page (punched).
        let page = [5u8; PAGE_SIZE as usize];
        memfd.write_at(&page, 2 * PAGE_SIZE).expect("write resident");
        memfd.write_at(&page, 5 * PAGE_SIZE).expect("write then punch");
        memfd
            .write_at(&page, (r0_pages + 1) * PAGE_SIZE)
            .expect("write r1 resident");
        let r = unsafe {
            libc::fallocate(
                fd as i32,
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                (5 * PAGE_SIZE) as libc::off_t,
                PAGE_SIZE as libc::off_t,
            )
        };
        assert_eq!(r, 0, "punch: {}", std::io::Error::last_os_error());
        // an all-pagemap-zero view would trip the masked-bits guard (the
        // writes above left page-cache residents), so seed one present
        // entry per region to keep the view honest; no bit 62 anywhere —
        // this test IS the no-swap-entry reproduction.
        let vbase0: u64 = 0x7000_0000_0000;
        let vbase1: u64 = 0x8000_0000_0000;
        let mut pm = tempfile::tempfile().expect("pagemap tempfile");
        pm.set_len((vbase1 / PAGE_SIZE + (1 << 30) / PAGE_SIZE) * 8)
            .expect("pagemap set_len");
        let entry = |pm: &mut File, vbase: u64, idx: u64, bits: u64| {
            pm.write_all_at(&bits.to_le_bytes(), ((vbase / PAGE_SIZE) + idx) * 8)
                .expect("pagemap entry");
        };
        entry(&mut pm, vbase0, 2, 1 << 63);
        entry(&mut pm, vbase1, 1, 1 << 63);
        let spans = [
            LiveRegionVa {
                region: crate::memsnap_fc::LiveRegion { file_off: 0, len: 3 << 30 },
                vbase: vbase0,
            },
            LiveRegionVa {
                region: crate::memsnap_fc::LiveRegion { file_off: 3 << 30, len: 1 << 30 },
                vbase: vbase1,
            },
        ];
        let zero = zero_chunk_hash();
        let nz = crate::hash::Hash([7u8; 32]);
        let mut parent = vec![zero; (MEM_SIZE / PAGE_SIZE) as usize];
        // S analogue: parent chunk non-zero, page absent, PTE unmapped.
        parent[5] = nz;
        // the resident-but-parent-nonzero page (slot 2): must stay out.
        parent[2] = nz;
        let census =
            prefault_census(&pm, &memfd, &spans, MEM_SIZE, DEFAULT_PREFAULT_MAX_MIB * MIB, Some(&parent))
                .expect("census");
        assert_eq!(
            census.plan,
            PrefaultPlan {
                ranges: vec![PrefaultRange { gpa: 5 * PAGE_SIZE, size: PAGE_SIZE }]
            },
            "exactly the parent-nonzero ABSENT page — the EPT-dirtied S",
        );
        assert_eq!(census.stats.parent_residual_pages, 1);
        assert_eq!(census.stats.scoped_pages, 1);
        assert_eq!(census.stats.pagemap_swapped_pages, 0, "no bit 62 anywhere");
        // a parent naming a different page space is refused, never guessed
        let short: Vec<Hash> = parent[..parent.len() - 1].to_vec();
        let err = prefault_census(&pm, &memfd, &spans, MEM_SIZE, u64::MAX, Some(&short))
            .unwrap_err()
            .to_string();
        assert!(err.contains("page"), "mismatch message: {err}");
    }

    /// The plumbing test: a real `guest_mem` memfd in the agentvfs
    /// two-region shape, mapped by THIS process (standing in for FC),
    /// censused through the real /proc/self/maps + /proc/self/pagemap +
    /// mincore paths — the same calls the production path makes against
    /// the paused FC. Nothing can be swapped in a unit test (that needs
    /// host swap pressure), so the plan must be EMPTY; the assertions
    /// that matter are the view counts: pages touched through the
    /// mapping count as pagemap-present (the VA walk is aimed right),
    /// pwrite-only pages are mincore-present but PTE-unmapped (the
    /// KVM-dirtied analogue), and a punched page is mincore-absent.
    #[test]
    fn census_reads_a_real_memfd_and_this_process_pagemap() {
        use std::os::unix::io::FromRawFd;
        const MEM_SIZE: u64 = 4 << 30; // the adapter's shape: 3 GiB + 1 GiB
        let fd = unsafe { libc::syscall(libc::SYS_memfd_create, c"guest_mem".as_ptr(), 0) };
        assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
        // SAFETY: fresh fd from the syscall above, owned from here on.
        let f = unsafe { File::from_raw_fd(fd as i32) };
        f.set_len(MEM_SIZE).expect("memfd set_len");

        // "FC" mappings of the two regions, rw shared like the real ones.
        let map = |off: u64, len: u64| unsafe {
            let a = libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd as i32,
                off as libc::off_t,
            );
            assert!(a != libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
            a.cast::<u8>()
        };
        let r0 = map(0, 3 << 30);
        let r1 = map(3 << 30, 1 << 30);
        // resident + FC-mapped: read region 0's first pages THROUGH the
        // mapping (installs this process's PTEs — pagemap's view). A
        // volatile sum so the reads are not optimized away.
        let mut seen = 0u8;
        for p in 0..3u64 {
            seen ^= unsafe { std::ptr::read_volatile(r0.add((p * PAGE_SIZE) as usize)) };
        }
        assert_eq!(seen, 0, "fresh memfd pages read as zero");
        // resident + PTE-unmapped (the KVM-dirtied analogue): pwrite two
        // pages without touching the mapping, then punch one back out.
        let page = [7u8; PAGE_SIZE as usize];
        f.write_at(&page, 3 * PAGE_SIZE).expect("pwrite untouched");
        f.write_at(&page, 4 * PAGE_SIZE).expect("pwrite then punch");
        let r = unsafe {
            libc::fallocate(
                fd as i32,
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                (4 * PAGE_SIZE) as libc::off_t,
                PAGE_SIZE as libc::off_t,
            )
        };
        assert_eq!(r, 0, "punch: {}", std::io::Error::last_os_error());

        // The sibling live-split tests map their own guest_mem memfds
        // while they run; a guest_mem line from THEM here breaks this
        // process's tiling parse. Bounded retry, then hard fail.
        let spans = {
            let mut last = String::new();
            let mut spans = None;
            for _ in 0..50 {
                match crate::memsnap_fc::parse_guest_mem_maps_va(std::process::id(), MEM_SIZE) {
                    Ok(s) => {
                        spans = Some(s);
                        break;
                    }
                    Err(e) => last = e.to_string(),
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            spans.unwrap_or_else(|| panic!("parse own maps: {last}"))
        };
        assert_eq!(spans.len(), 2, "the two-region agentvfs shape");
        let pagemap = File::open("/proc/self/pagemap").expect("own pagemap");
        let census =
            prefault_census(
                &pagemap,
                &f,
                &spans,
                MEM_SIZE,
                DEFAULT_PREFAULT_MAX_MIB * MIB,
                None,
            )
            .expect("census");
        assert_eq!(census.stats.pagemap_swapped_pages, 0, "no swap in a test");
        assert!(
            census.stats.pagemap_present_pages >= 3,
            "the mapping-touched pages must read pagemap-present: {:?}",
            census.stats
        );
        assert!(
            census.stats.mincore_present_pages > census.stats.pagemap_present_pages,
            "the pwrite-only page is page-cache-resident without a PTE: {:?}",
            census.stats
        );
        assert!(
            census.stats.mincore_absent_pages > 1_000_000,
            "the never-materialized thin mass is mincore-absent: {:?}",
            census.stats
        );
        assert_eq!(census.stats.scoped_pages, 0);
        assert!(census.plan.ranges.is_empty());
        // housekeeping: drop the mappings explicitly (File drops the fd)
        unsafe {
            libc::munmap(r0.cast(), (3 << 30) as usize);
            libc::munmap(r1.cast(), (1 << 30) as usize);
        }
    }
}

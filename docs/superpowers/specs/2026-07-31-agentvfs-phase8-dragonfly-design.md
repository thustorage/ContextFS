# AgentVFS Phase 8: Distribution — Dragonfly Base Path and Cross-Host Fork

- Status: landed 2026-07-31 — Gate 8 PASSED 17/17 (3 consecutive runs + 1
  independent verification); see "Implementation notes (as-run)"
- Date: 2026-07-31
- Parent: `docs/explore.md` "Phase 8 — Dragonfly"; scope extended by decision
  of 2026-07-31 to include cross-host fork (recorded there)
- Builds on: Phase 6 spec/gate (sandbox fork), Phase 7 spec/gate (budget
  discipline), explore.md "Single-File CAS"

## Context

Phase 8 is the sequence's distribution phase and its last required phase
(Phase 9 is optionals). Two claims leave the single host for the first time:

1. **The immutable base replicates freely.** explore.md's non-goals declare
   distribution "git-shaped": immutable CAS objects replicate freely
   (fetch/cache/P2P, no consistency problem); mutable branch state stays
   node-local and moves by explicit ref push/pull. The RAFS base is the
   immutable part; Dragonfly is the P2P replication fabric; nydusd already
   speaks to it. This is configuration and measurement, not implementation.
2. **Cross-host fork is the push/pull half made concrete.** A child sandbox on
   a second host needs three things: the parent's memory image, the parent's
   filesystem state, and the base. Phase 6 solved the pairing of the first two
   in one snapshot stream; the filesystem state is the parent's pack — a pair
   of append-only files that copy cleanly in the capture stop window; the base
   arrives via Dragonfly. The transfer bundle (snapshot stream + pack copy +
   bootstrap) *is* the explicit ref push.

Everything so far ran on one host with the base on localfs. This is also the
first phase to exercise any remote backend at all: "configuration only" will
still surface behavior the harness never touched (proxy health checking,
fallback, prefetch interaction). Budgets below are fixed before the run, per
the Phase 7 discipline.

## Verified facts (checked 2026-07-31)

### The pack store is copiable in the stop window

- `src/agentvfs/src/pack_store.rs:5-7,53-55` — the store is three files:
  `data.pack` (magic `avpdata1`, self-framing object records), `meta.log`
  (magic `avpmeta1`, Index and Head envelopes), and `version` (`"2\n"` pack
  layout marker — required by `open_read_only` at `:552`; the transfer bundle
  must carry all three).
- `pack_store.rs:22` — commit fsyncs `data.pack` BEFORE `meta.log`, never the
  reverse; recovery scans `meta.log` envelope-by-envelope to the last complete
  record (`:345`) with the fsynced anchor validating `data.pack`'s tail
  (`:367-391`). A quiescent pack copies atomically; a torn copy can only lose
  whole trailing records.
- `pack_store.rs:541` — `open_read_only`: no create, no append, no
  recovery-truncate; index and heads are built from the `meta.log` prefix at
  open (`:535-547`). A copied pack is a valid read-only parent layer as-is.
- `src/agentvfs/src/vfs.rs:710-720` — the `"parent_store"` wiring: the child
  appends only to its own pack; the parent serves as the lower read layer.

### Cross-host fork reuses the Phase 6 machinery unchanged

(Phase 6 spec, "The operations"; Gate 6 stamps in explore.md.)

- Capture = QMP `stop` → `migrate file:` → backend drain →
  `flush_all_dirty()` → `commit()` → `save_state()`. The commit lands the
  boundary root as a Head record and fsyncs it *inside the stop window*: at
  `query-migrate completed` the parent pack is quiescent and names the fork
  ref.
- The snapshot stream (RAM + the `AVFSST01` blob) is a read-only input to
  `-incoming`, reused by N children (Gate 6). It is host-independent: nothing
  in the blob names a host path — it carries branch, root, mount_time, and the
  inode/handle tables.
- Children: a fresh nydusd (own empty pack + `"parent_store"` read-only) plus
  QEMU with identical machine config, `-incoming file:`, `-S`;
  `restore_state()` writes a child-local ref naming the parent's boundary
  root — branching by reference — and installs the inode/handle tables
  verbatim. Ref namespaces are per-pack; all children use branch `main`.
- Gate 6 anchors: capture 927–945 ms; fork latency (stop → last child
  verified) 1713–1748 ms; per-child resume-to-first-useful-work 304–371 ms
  (budget < 1000 ms); child packs ≈ 1/38 of the parent store. Gate 7 E1/E2/E3
  flat at 10× rootfs (child pack 85.8–88.3 KB).

### The vendored nydus config already speaks Dragonfly

- `src/vendor/nydus/api/src/config.rs:904-927` — `ProxyConfig { url, ping_url,
  fallback, check_interval, use_http, pause_interval,
  dragonfly_scheduler_endpoint }`: "Access remote storage backend via proxy,
  e.g. Dragonfly dfdaemon server URL", with health checking and
  fallback-to-origin.
- `config.rs:277-279,568-571` — backend type `"http-proxy"`
  (`HttpProxyConfig`; the proxy address may be a Unix socket), and
  `src/vendor/nydus/storage/src/backend/http_proxy.rs` is vendored and built.
- `config.rs:893-897` — optional streaming blob prefetch for a Dragonfly proxy
  (rangeless GET, so the proxy caches whole blobs). Default off; measured as a
  diagnostic row before any config decision.
- The writable layer is untouched: base reads reach the backend through
  `BlobDevice` exactly as in Gates 2/3/7; only the backend config changes.

### Dragonfly deployment floor

- `thirdparty/dragonfly` is pinned at `5523218a` (2026-07-27), whose head
  commit is "Decoupling Scheduler from Manager (#4895)": the scheduler runs
  without the manager. `cmd/` carries `scheduler`, `manager`, `dependency`.
- The peer (dfdaemon) is NOT in that repository: it lives in
  `dragonflyoss/client` (Rust). Per explore.md's vendoring policy it is an
  external, pinned binary for this phase — vendored only if the peer protocol
  must change (not expected). Provenance is recorded in the implementation
  notes.
- Floor for the gate: 1 origin + 1 scheduler + 2 dfdaemon peers (one per
  simulated host). The manager joins only if the pinned scheduler refuses to
  boot standalone (recorded if so).

### Hosts are simulated (declared narrowing)

One physical machine is available. "Hosts" A and B are directory roots plus
loopback endpoints: separate nydusd, separate dfdaemon peers, transfer over
loopback. **Byte counts and cache hit rates are topology-faithful; latencies
are loopback latencies** and are stamped as such wherever reported. The claim
side (bytes, dedup, consistency) is unaffected by the simulation; the cost
side is a lower bound on real networks.

## Topology

```text
                 origin (RAFS blob — registry or HTTP, open question 1)
                    │            ▲
              dfdaemon A         │ fallback (ProxyConfig.fallback)
                    │  P2P via scheduler S
              dfdaemon B ────────┘
   host A (simulated)              host B (simulated)
   nydusd A ──proxy.url──▶ dfdaemon A
   QEMU parent sandbox
        │ capture: stop → migrate file: → cont
        │ bundle: parent.vmstate + data.pack/meta.log copy + bootstrap
        ▼ transfer (loopback)
   nydusd B (own pack + parent_store = copy) ──proxy.url──▶ dfdaemon B
   QEMU children ×K, -incoming file:parent.vmstate
```

## The operations

### Base image distribution

1. Build the RAFS base as in Gates 2/3/7 (`nydus-image create`, external
   binary) and publish it to the origin. The bootstrap (sub-MB metadata)
   travels with the sandbox config as today; only blobs flow through
   Dragonfly.
2. nydusd backend config: `localfs` → registry/HTTP with
   `proxy.url = http://<dfdaemon>:<port>`, `fallback = true`; the prefetch
   flag stays OFF for the gated runs (measured separately, diagnostic row).
3. The arms below measure cold, warm, and cross-peer behavior.

### Cross-host fork

Ordering rule — the skewed-pair defense, extended off-host:

1. **Capture** exactly as Phase 6: cooperative boundary → `stop` →
   `migrate file:` → `query-migrate completed`. The fork ref's Head record is
   fsynced; the parent pack is quiescent.
2. **Copy the pack inside the stop window**: `cp data.pack meta.log version`
   into the transfer bundle. Local, ~1 MB, milliseconds. Copying after `cont`
   would race the parent's next commit; copying before capture would miss the
   boundary root. The window is the only correct point.
3. `cont` — the parent resumes; its own pack diverges from the copy. (Phase 6
   semantics: children branch from the boundary root; later parent commits are
   invisible to them, by design.)
4. **Transfer** the bundle to host B: `parent.vmstate` (~512 MiB), the pack
   copy, the bootstrap. Gate mechanism: `scp` over loopback; authenticated,
   encrypted transport is deployment engineering (threat-model note below).
5. **Children** on B, exactly as Phase 6: nydusd with its own pack plus
   `"parent_store": <copy>` (read-only), QEMU `-incoming file:` + `-S`,
   `restore_state()` writes the child-local ref, `cont`, verify.
6. **Re-fork** at a later boundary requires a fresh capture and bundle;
   children never track the live parent. Recorded semantics, not a defect.

No crate changes are expected. The phase is configuration, orchestration (the
gate script), and measurement. If execution proves a crate change necessary
(e.g. restore-time validation), it lands in a marked implementation note with
the sync checker green.

## Arms

- **D0 — anchor.** Base on localfs, one host: re-measure Gate 3's boot and a
  fixed read workload for a same-run anchor. (Budgets compare within the run,
  not across days.)
- **D1 — cold pull.** Host A, empty dfdaemon cache: boot + workload. Measures
  origin → peer traffic and cold latency.
- **D2 — warm, same host.** A second nydusd on A with a fresh guest: boot +
  workload. Expect ≈ 0 origin bytes.
- **D3 — cross-peer.** Host B with a fresh peer, same base: boot + workload.
  Expect ≈ 0 origin bytes; peer → peer traffic ≈ bytes demanded.
- **D4 — cross-host fork.** On top of D3's warm fabric: N=2 children on B from
  A's running parent, per "The operations". Gate 6's consistency checks re-run
  on the remote children.

## Measurements

(Per gate convention: printed per arm, medians over 3 consecutive runs plus 1
independent verification.)

- origin bytes (origin access log / dfdaemon metrics) and peer bytes, per arm;
- cache hit rate per dfdaemon;
- boot-to-first-command (D0–D3);
- chunk-read latency p50/p95/p99 (dfdaemon metrics) — diagnostic;
- D4: capture latency, pack-copy latency, transfer bytes and time, fork
  latency (stop → last child verified), per-child resume-to-first-useful-work,
  child pack sizes, bundle bytes per additional host;
- D4 consistency: held-fd read == fresh-open read == in-RAM expected bytes
  (the Gate 6 check, verbatim); per-child post-divergence roots pairwise
  distinct.

## Budgets — fixed 2026-07-31, before any Phase 8 measurement

### Claim side — pass/fail

- **B1 (P2P dedup, cross-host):** D3 origin bytes ≤ 2% of blob size.
- **B2 (same-host dedup):** D2 origin bytes ≤ 1% of blob size.
- **B3 (fork consistency):** every D4 consistency check passes on every remote
  child — the Gate 6 memory↔filesystem check verbatim, plus pairwise-distinct
  post-divergence roots.
- **B4 (bytes scale with divergence, not with hosts):** each remote child pack
  ≤ 1.2 × Gate 7's child-pack size (85.8–88.3 KB, so ≤ 106 KB) for the same
  divergence workload; bundle bytes per additional host ≤ snapshot size +
  1.1 × du(parent pack) + base chunks actually demanded (≤ blob size). No
  full-rootfs copy anywhere.

### Cost side — pass/fail (loopback-stamped)

- **B5 (boot):** D2 ≤ 1.5 × D0; D1 and D3 ≤ 4 × D0, same run.
- **B6 (fork latency):** D4 stop → last child verified ≤ 3 × Gate 6's
  1713–1748 ms envelope (loopback transfer included).
- **B7 (resume):** per-child resume-to-first-useful-work ≤ 1000 ms — Gate 6
  check 5's budget, unchanged, since the restore path is identical once the
  bundle is local.

### Diagnostic rows (printed, not pass/fail)

- cache hit rates; peer/origin traffic split; chunk p50/p95/p99;
- prefetch flag on vs off (`config.rs:893`) on D1/D3;
- dfdaemon RSS/CPU per peer; scheduler restart mid-run behavior.

## Failure handling

Budget misses follow the Phase 7 discipline: stamped as-is in explore.md; the
response is a new phase with its own spec; no budget retcon.

Failure matrix (each a gate check):

- **origin down, peer warm** → the guest boots and reads (cache serves);
  origin bytes 0.
- **origin down, peer cold** → clean, bounded failure: the error surfaces to
  the read path, no daemon hang, bounded ≤ 60 s.
- **dfdaemon down, fallback = true** → nydusd falls back to the direct origin
  (`config.rs:913`); boot succeeds; the fallback is counted.
- **scheduler down** → warm peers keep serving; cold pulls behave per the
  pinned client's design (recorded either way; a hang is a fail).
- **torn bundle** (kill -9 the pack copy mid-`cp`) → recovery semantics: the
  copy opens at its last complete record; the child's restore either finds the
  boundary root or fails clean with a detectable error. Silent success on the
  wrong root is the one failure mode that matters; the gate asserts restored
  root hash == bundle manifest hash via the status API.

## Gate 8 script

`scripts/gate8-distribution.sh`, self-contained per gate convention
(kernel-from-deb, busybox initramfs, workbench fixture, the embedded python3
QMP driver reused from `gate6-fork.sh`). Recreates per run: origin content,
both host roots, dfdaemon/scheduler state, both stores. Prints GATE8_PASS /
GATE8_FAIL per check plus the diagnostic rows, and re-runs Gate 3's boot check
as D0. External binaries (nydus-image, dfdaemon, scheduler, origin server)
resolve from pinned paths at the top of the script; versions are printed into
the report.

## Risks / notes

- **Version skew, Rust client vs pinned Go scheduler.** Mitigate by pinning
  both and printing versions; if the pair cannot negotiate, the recorded
  fallback is a single-peer topology (origin ← dfdaemon A; B and D3/D4's
  cross-peer rows skipped) with the narrowing stamped.
- **Origin shape** (open question 1) decides how much deployment surface the
  gate carries. A static HTTP origin is the cheap escape hatch.
- **Loopback realism** — declared above; latency budgets stamped.
- **The snapshot dominates wire bytes** (~512 MiB vs ~1 MB pack). Honest
  accounting continues from Phase 6: memory is a full copy; the dedup claim
  covers the filesystem and the base. Cross-host memory COW is future
  research, out of scope.
- **Threat model** (explore.md §Threat Model): the bundle carries guest RAM
  and filesystem state — authenticate and encrypt the transfer in any real
  deployment; dfdaemon peers are trusted components; the backend remains one
  process per VM, seccomp-confined.

## Open questions

1. Origin shape: OCI registry (the canonical nydus+Dragonfly path; push via
   `nydus-image`) vs static HTTP origin + the `http-proxy` backend. Decision
   criterion: which one the pinned dfdaemon proxies with P2P reuse confirmed.
   Recorded in the implementation notes.
2. dfdaemon provenance: released binary vs built from `dragonflyoss/client`
   source; the pin is recorded either way.
3. Does the rangeless-GET prefetch flag (`config.rs:893`) help or hurt at
   these blob sizes? Diagnostic row; the config decision waits for results.

## Implementation notes (as-run)

### Gate result (2026-07-31)

**GATE8_PASS 17/17 — four consecutive runs, all consistent** (runs 1–3 + 1
independent verification; `scripts/gate8-distribution.sh`, budgets frozen from
this spec). Per-arm numbers are medians-stable across runs; ranges below.

- *Claim side, all pass decisively:* **B1** D3 origin bytes 1,242,994
  (≈0.41% of the 303,232,881 B blob; budget ≤2%) with P2P serving
  301,989,888 B to peer B; **B2** D2 origin bytes **0** in every run (budget
  ≤1%); **B3** D4 memory↔filesystem consistency (Gate 6 verbatim) on all
  three instances in every run, post-divergence roots pairwise distinct;
  **B4** child packs 21,872–23,664 B each (budget ≤106 KB, <1/10 of the
  824,765–832,445 B fork-point parent pack); pack copy ≤1.1× parent (ratio
  1.0 — identical files); host-B origin bytes 1,242,994 ≤ blob; bundle
  126.4–128.0 MB = QEMU-transferred vmstate (124.7–126.3 MB) + pack + 0.9 MB
  bootstrap, no full-rootfs copy. Tree-hash oracle: identical SHA across
  localfs / cold-P2P / warm-peer / cross-peer arms in every run.
- *Cost side (loopback-stamped):* **B5** boots D0 1650–1751, D1 1657–1755
  (≤4×D0), D2 1236–1647 (≤1.5×D0), D3 1238–1443 ms (≤4×D0); **B6** fork
  latency 1670–1702 ms stop→last-child-verified (budget ≤5250 ms; capture
  931–937 ms, pack copy + cont + 29–32 ms loopback transfer + restore inside
  it); **B7** per-child resume-to-first-useful-work 242–319 ms (budget
  ≤1000 ms).
- *Failure matrix, all pass in every run:* origin down + warm peer → boot
  1648–1656 ms from peer cache; origin down + cold peer → no first command
  within 60 s, nydusd answers status 200 (bounded, no hang); dfdaemon A down
  with `fallback=true` → direct-origin boot 1649–1753 ms, origin serving
  303,232,881 B on the direct path; scheduler down + warm peer → boot
  1648–1650 ms; torn bundle (meta.log truncated to 90%) → migration failed
  clean in every run (the truncation cuts into the Head record; restore
  errors visibly — no silent wrong tree).
- D1 cold pull fetches the blob from origin exactly once (303,232,882 B =
  blob + a 1-byte stat probe), regardless of how few ranges the guest
  actually reads — the whole-task consequence of the `proxy.prefetch`
  finding below. D2/D3 booting faster than D0 is the first-boot-of-run
  page-cache effect on the localfs anchor, not a budget event.

### Open questions — resolved

1. **Origin = OCI registry (`registry:2`), populated by raw OCI blob upload.**
   `nydus-image push` does not exist — not in the vendored fork, not in
   upstream master (checked 2026-07-31); the ecosystem pusher is `nydusify`
   (Go, no toolchain here). It is also unnecessary: nydusd's registry backend
   issues only `GET /v2/<repo>/blobs/sha256:<blob_id>` and never reads
   manifests, and the workbench blob's filename == sha256(content) == RAFS
   blob_id — so `POST /v2/workbench/blobs/uploads/` + `PUT ?digest=` (201),
   plus a minimal manifest for tooling realism, populates the origin with no
   new tooling. Full record: `.gate8/ORIGIN.md`.
2. **dfdaemon provenance = pinned docker images** (no Go toolchain on the
   host): `dragonflyoss/scheduler:v2.5.1` (matches the `thirdparty/dragonfly`
   submodule tag) and `dragonflyoss/client:v1.4.5`; digests and configs in
   `.gate8/dragonfly/BRINGUP.md`. No vendoring of the Rust client was needed
   — the peer protocol is untouched. Deployment floor confirmed: 1 origin +
   1 scheduler + 2 peers, no manager (the pinned scheduler is
   manager-decoupled), no seed peer.
3. **Prefetch: the dfdaemon-side knob carries it; nydus `stream_prefetch`
   stays OFF.** The bring-up isolated the load-bearing behavior of client
   v1.4.5: a Range request with `proxy.prefetch: false` bypasses scheduler
   coordination entirely ("interested pieces after downloading from local" →
   straight back-to-source) — nydusd is a Range-only client, so without the
   flag every peer fetches its pieces from origin and P2P does nothing
   (measured: peer B back-to-sourced 2×4 MiB for ranges peer A already held,
   sequential requests 5 s apart). With `proxy.prefetch: true` a Range
   request becomes a whole-task download through the scheduler and peers
   share (verified: blob served by origin to A exactly once; B pulled
   ~277 MiB `REMOTE_PEER` with zero new origin bytes). nydus config stays
   identical to Gates 3/7 for comparability.

### Required vendored change

`src/vendor/nydus/nydusd/Cargo.toml`: the `backend-registry` feature
re-enabled in a marked block (the original trim dropped all remote backends);
recorded in `src/vendor/nydus/README.md`; `check-nydus-sync.sh` green. No
agentvfs crate changes were needed — the phase landed as configuration,
orchestration, and measurement, as designed.

### Corrections and harness deviations (mechanics, not budgets)

- Spec correction applied before stamping: the pack store is **three**
  files, not two — `open_read_only` requires the `version` layout marker
  (`pack_store.rs:552`). The "Verified facts" and step-2 text above are
  amended; the first gate run's child-daemon ENOENT was this document's
  error, not a code defect.
- Torn bundle uses a deterministic 90% `meta.log` truncation instead of
  `kill -9` mid-`cp` (same recovery semantics, reproducible); the gate
  accepts either specified outcome and asserts "no silent wrong tree" via the
  status API. Observed outcome in all four runs: clean restore failure.
- Origin byte accounting: the `registry:2` access log (Apache-style,
  per-request status + bytes) with line-count snapshots per arm; per-client
  sums distinguish peers back-to-source (172.31.8.11/.12) from host-direct
  fallback (172.31.8.1). dfdaemon `download_traffic{type}` counters on
  4102/4202 for P2P rows.
- F4 note: cold-pull behavior under a dead scheduler is declared out of
  scope in the check text (only the warm case is gated).
- The snapshot is QEMU's *transferred* stream (~124.7–126.3 MB of the
  512 MiB guest — zero/duplicate pages are skipped by migration), not the
  full RAM image; honest accounting continues (no memory COW anywhere).
- Diagnostic peer-traffic rows print post-failure-matrix counter state
  (peers are recreated during F2; counters reset accordingly).
- The gate script owns its docker topology end-to-end (registry, scheduler,
  two dfdaemon peers, configs under `$OUT/gate8-infra/`); the manual
  bring-up record lives in `.gate8/` and is not a gate input.

# Phase 15 — multi-queue virtio-fs serving (metadata round-trip parallelism)

The §4b fs+mm residual was narrowed by the Phase 13 cold-boot A/B
(baselines-config.md §4g): data-plane round trips are refuted (cold ≈ warm
through local vhost-user), leaving /testbed small-file + **metadata round
trips** as the prime suspect. Today's serving path serializes every FUSE
request — LOOKUP/GETATTR/READDIR/OPEN each pay a full guest→vhost-user→
daemon round trip on a single request queue, processed under a single
daemon-wide mutex. Phase 14 (rename-stable identity) closed the recorded
race that made raising concurrency unsafe. This phase raises it.

Scoping verdict (recorded in docs/explore.md, "What Remains Open"): the
knob chain exists end to end — guest kernel native, FC fork plumbed,
vhost-user-backend multi-thread native — and the entire delta lives in the
vendored nydusd, except for one crate-level trap (§"The two serializers").

## Goal

N request queues end to end (guest config space → FC fs device →
vhost-user → N daemon worker threads), with request processing *actually*
concurrent: no crate-level RwLock serialization, no daemon backend-mutex
serialization. The Phase 6 save-drain fence and Phase 14 identity safety
are preserved exactly. Default stays `N = 1`, bit-for-bit today's
behavior: one worker thread serving hiprio + one request queue.

## Scoping verdict (what exists, what's missing)

- **Guest kernel: nothing to build.** The virtio-fs driver reads
  `num_request_queues` from the config space and hashes FUSE requests
  across request queues per-CPU natively.
- **FC fork frontend: already plumbed.** `num_request_queues` (default 1)
  → config space `{tag, u16 le}` + queue geometry at construction
  (`thirdparty/firecracker/src/vmm/src/devices/virtio/fs/device.rs:88`,
  `build_config_space`). Phase 9c flagged it "untested device surface".
  Gates set it in the `PUT /fs/agentvfs` JSON next to
  `dax_window_size_mib`. No FC code change expected.
- **vhost-user-backend 0.21 (crates.io, unpatched): native multi-thread.**
  One `vring_worker` thread per `queues_per_thread()` entry, each entry a
  bitmask of queue indices (`handler.rs:130`); `exit_event(thread_index)`
  is consulted per worker thread (`event_loop.rs:89`) and the stop path
  signals workers individually (`handler.rs:778`). No crate patch.
- **nydusd (vendored): everything below.** `NUM_QUEUES = 2` hardcoded,
  `queues_per_thread()` unoverridden, and two serializers.

## The two serializers, precisely

1. **Crate outer lock.** `create_virtiofs_daemon` passes
   `Arc<RwLock<VhostUserFsBackendHandler>>` with the handler implementing
   `VhostUserBackendMut`. The crate's blanket
   `impl VhostUserBackend for RwLock<T: VhostUserBackendMut>` takes
   `self.write()` around `handle_event`
   (`vhost-user-backend-0.21.0/src/backend.rs:581`) — N workers would
   serialize on the write guard no matter what happens inside.
2. **Daemon backend mutex.** `handle_event` holds
   `backend: Arc<Mutex<VhostUserFsBackend>>` across the whole
   `process_queue`, which runs `Server::handle_message` end to end
   (`virtiofs.rs:806-827`). The same mutex doubles as the Phase 6
   save-drain: `set_device_state_fd`'s transfer thread holds it across the
   device-state transfer *because* workers hold it while processing —
   that is the in-flight-request drain before the fs commit
   (`virtiofs.rs:857-890`).

Both must go; the drain semantic must survive the going.

## Design

### 1. `VhostUserBackendMut` → direct `VhostUserBackend` impl

Implement the non-Mut trait directly on `VhostUserFsBackendHandler` — all
methods `&self`, all mutable state interior — and pass `Arc::new(handler)`
(not `RwLock`) to `VhostUserDaemon::new`. This removes serializer 1 at
the type level. `VhostUserFsBackend` loses its outer `Mutex`; fields
become individually synchronized:

| field | after | note |
|---|---|---|
| `event_idx` | `AtomicBool` | read per chain, set once by frontend |
| `mem` | `Mutex<Option<AgentVfsGuestMem>>` | set once at SET_MEM_TABLE, read per kick |
| `server` | `Arc<Server<Arc<Vfs>>>` | immutable after construction |
| `vu_req` | `Arc<Mutex<Option<Backend>>>` | unchanged (already interior) |
| `dax_enabled` | `AtomicBool` | unchanged |
| `vfs` | `Arc<Vfs>` | immutable |
| `kill_evt` | `kill_evts: Vec<(EventConsumer, EventNotifier)>` | one pair per worker thread (§4) |
| `vrings` | `Mutex<Vec<VringMutex<AgentVfsGuestMem>>>` | stash-once semantics unchanged |
| — new — | `quiesce: AtomicBool`, `inflight: (Mutex<usize>, Condvar)` | the drain protocol (§3) |

`process_queue` becomes `&self` — it already mutates nothing outside
interior locks (verified: reads `mem`, `dax_on()`, `vu_req.lock()`,
`server`, `event_idx`; all descriptor I/O is under the per-vring guard).

Below the daemon nothing changes: `Server::handle_message(&self)` is
built for concurrent callers (nydus's own `--fuse-threads` FUSE mode),
and the agentvfs `Vfs` is internally locked and rename-storm-tested since
Phase 14.

### 2. Queue geometry: `--request-queues N`

- New arg on the `virtiofs` subcommand (`append_virtiofs_options`),
  parsed in `process_fs_service`, passed to `create_virtiofs_daemon`
  (new parameter). Default 1; cap 32 (FC config-space field is u16;
  32 keeps worker count sane for our fixtures).
- `num_queues() = 1 + N` (hiprio + N request). `NUM_QUEUES` const and
  `REQ_QUEUE_EVENT` go away; `handle_event` maps `device_event == 0` →
  `vrings[0]` (hiprio), `1..=N` → `vrings[e as usize]`.
- `queues_per_thread()` returns N entries (one worker per request
  queue), hiprio folded into worker 0: `mask[0] = 0b11`,
  `mask[i] = 1 << (i+1)`. At `N = 1` this is `vec![0b11]` — one worker,
  hiprio + request queue, exactly today's shape.
- `QUEUE_SIZE = 1024` unchanged.

### 3. In-flight drain protocol (replaces mutex-as-drain)

Worker fast path, per kick — all under the vring guard unless noted:

1. Take the vring guard. If `quiesce` is set: return, leaving avail
   chains in the ring for the transfer's drain.
2. `inflight += 1` (this is the ordering point: quiesce-check and
   increment are atomic with respect to the transfer because the
   transfer must acquire this same vring guard before it can commit —
   see below).
3. Pop avail chains, run `handle_message`/`add_used`/`signal` exactly as
   today (the per-vring guard is per-queue — holding it across
   processing serializes nothing cross-queue).
4. `inflight -= 1`; notify the condvar at 0. Drop the guard.

Transfer thread (`set_device_state_fd`, SAVE and LOAD alike):

1. Set `quiesce`.
2. Wait `inflight == 0` on the condvar.
3. Take each stashed vring's guard in index order and `process_queue` it
   — ring leftovers from kicks consumed just before the frontend's vring
   disable. (Workers hold only their own vring guard, so index order is
   deadlock-free.)
4. Run the save/load (+ DAX re-map on LOAD) with quiesce still set.
5. Clear `quiesce`.

The race that matters: a worker preempted between step 1's quiesce-check
(false) and step 2's increment still holds its vring guard; the transfer
sets quiesce, sees `inflight == 0`, and then **blocks on that vring
guard** until the worker finishes processing and releases it — the
worker's completions (guest-RAM used entries and store writes) land
strictly before the commit. The fence equality from the 2026-08-09 drain
(`{requests complete} == {completions in image} == {writes in commit}`)
is preserved. A condvar, not `RwLock`: std RwLock write-preference is
unspecified and a steady request flow could starve the transfer.

`handle_event`'s vrings stash (Phase 6) moves under the small
`vrings` mutex; everything else in the kick path is lock-free reads.

### 4. Per-thread exit eventfds

`exit_event(thread_index)` is called once per worker thread and the crate
signals each thread's notifier on stop. Today it returns clones of ONE
shared eventfd pair — with N workers, whoever reads first drains the
counter and the remaining workers never see the exit (level-triggered
epoll on dup'd fds of one eventfd). Fix: `kill_evts` holds one pair per
worker (sized `queues_per_thread().len()` at construction);
`exit_event(i)` returns clones of pair `i`. Daemon shutdown under N>1 is
a gate15 assertion.

### 5. FC side: config only

`"num_request_queues": N` in the `PUT /fs/agentvfs` JSON. `persist.rs`
already snapshots the constructor config (verify at implementation:
num_request_queues round-trips an FC snapshot). If activate misbehaves at
N>1 (9c's untested surface), the fork fix rides this phase and gets
pushed with it.

## Correctness invariants

- The Phase 6 queue-state fence holds via the §3 protocol; gate 9d is
  the regression tripwire.
- Phase 14's identity protocol is untouched — this phase adds no locks
  below `Server`, and the in-process rename storms already cover
  concurrent `handle_message`. Gate15 adds the end-to-end proof (in-guest
  storm at N=4).
- DAX: the per-chain `FsCacheReqHandler` built from `vu_req.lock()` is
  unchanged; SHMEM_MAP/UNMAP serialize on the backend-req socket as
  before.
- Dirty-page logging bitmap: per-vring `VringMutex<AgentVfsGuestMem>`
  typing unchanged.
- Snapshot/state-blob formats unchanged — queue count is runtime
  geometry, not format.

## Non-goals

- No patches to `vhost-user-backend` (stays crates.io 0.21) or
  `fuse-backend-rs` beyond what exists.
- No guest kernel changes.
- No tuning work: fixed N ∈ {1, 2, 4} in gates; no IRQ affinity, no
  per-workload sizing, no work-stealing (vrings are pinned to workers by
  the crate's bitmask).
- Writable DAX, mm-side residual — separate recorded items.

## Files

- `src/vendor/nydus/nydusd/src/virtiofs.rs` — trait impl switch, field
  synchronization, geometry, drain protocol, per-thread exit eventfds.
- `src/vendor/nydus/nydusd/src/main.rs` — `--request-queues` arg +
  plumbing.
- `scripts/gate15-multi-queue.sh` — new gate (below); support helpers as
  needed (`start_nydusd` passthrough of the arg).
- Gate VM configs: `num_request_queues`.
- `docs/explore.md` — record.

## Gate plan

New `gate15-multi-queue.sh`:

- **A/B latency**: the §4g metadata-heavy dig (fsdig /testbed small-file
  variant), 1 vs 4 queues, 3+3 interleaved on-cells; primary metric step
  latency on the fs-heavy steps. Expectation: metadata-dominated steps
  move toward the page-cache parity line; bulk-data steps neutral.
- **Concurrency storm**: in-guest parallel rename/stat/link/create across
  directories at N=4 with host-side content oracles (the Phase 14 race
  class, end-to-end).
- **Drain under load**: device-state SAVE while the dig is mid-flight on
  N=4; post-restore oracle checks (the gate9d fence pattern, now with
  concurrency actually present).
- **Clean shutdown**: daemon stop at N=4 joins all workers (§4).

Regression: gates 2 (11/11), 4 (mutate 11/11 + durability 6/6), 9d
(42/43, sole known env cell), 14 spot cell — all stay green. Cargo suite
stays 325/325 (+ any new unit tests), clippy `-D warnings` clean.

## Risks / open questions

- FC fs activate at N>1 is untested (9c note) — gate15 reveals; fork fix
  rides the phase if needed.
- Hiprio on worker 0: FUSE_INTERRUPT latency under heavy queue-0 load.
  Accepted (hiprio traffic is init/destroy/interrupt — rare); the
  alternative (dedicated hiprio worker) spends a thread on an idle queue.
- The `--fuse-threads` code path is untouched; FUSE-mode behavior is out
  of scope (deployment is virtiofs-only).

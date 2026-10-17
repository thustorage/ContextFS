# p118 — virtio-fs notify channel (design + spike)

Date: 2026-10-17. Status: SPIKE — mechanism unproven; no default change is
proposed here. The spike answers one question: can the daemon push cache
invalidations into a live guest (device-initiated), with byte-exact reply
framing and no guest-visible stall, on the vendored stack?

Parent records: explore.md §4 (the verified platform fact this attacks:
"virtio-fs has no notification queue — host-initiated invalidation is
timeout-driven, not push"), §6.4 (the p39/p40 rollback-coherence record
that fact shapes), §6.7 (the p74/p75 revalidation class: lookup+getattr ≈
29% of ops, invalidation-driven not TTL-bound — the TTL lever was refuted
precisely because the daemon cannot revoke a cached answer), p38 (the
fs-arm in-place swap machinery that today must bump-and-time-out).

## 0. What this changes, and why that is legitimate

Adds ONE vendor extension to the virtio-fs link, in the p73 compound-ro
pattern: an INIT flags2 bit (guest offers, daemon intersects, both stock
ends fall back) plus ONE vendor opcode. No stock behavior changes; a
stock guest against a notify daemon simply never offers the bit, and a
patched guest against a stock daemon learns at INIT that the bit is
missing and never posts a listen.

The extension gives the daemon a device-initiated completion channel:
the guest pre-posts a small pool of long-lived LISTEN requests on the
hiprio queue; the daemon holds them parked and completes one when it has
invalidations to deliver. virtio semantics make this sound: a device may
complete a used buffer at any time and interrupt (the virtio-net rx shape).
The daemon-side park lives in the vendored nydusd's `process_queue`
(src/vendor/nydus/nydusd/src/virtiofs.rs), which already owns
`add_used`/`signal_used_queue` — completing a parked request later is the
same two calls from the same queue lock. No fuse-backend-rs transport
surgery: the LISTEN opcode is intercepted BEFORE `Server::handle_message`,
so Reader/Writer lifetimes never escape the loop iteration.

Non-goals for the spike: raising TTLs (a separate, later, gated
experiment — the op-count win), MAP_SHARED dirty-page resurrection (p40
stays witness-only: the guest cannot invalidate ITS OWN dirty pages, push
or not), the block arm (no virtio-fs data path), QEMU.

## 1. Wire format

All little-endian. The opcode: `FUSE_AGENTVFS_NOTIFY_LISTEN =
0x41470002` (0x4147_0001 is compound-ro; "AG" vendor space). The INIT
bit: `FUSE_AGENTVFS_NOTIFY = 1ULL << 41` (bit 40 is compound-ro).

LISTEN request body (`fuse_agentvfs_notify_listen_in`):

    __u64 max_payload;   /* capacity of the writable reply buffer, bytes */

A LISTEN is an ordinary request with a device-writable out buffer of
`max_payload` bytes. The guest posts NOTIFY_POOL = 4 of them at mount
(after INIT negotiation) and reposts each on completion; a patched guest
therefore keeps ≤4 listens parked at the daemon at all times.

LISTEN reply body (`fuse_agentvfs_notify_batch`):

    __u32 proto;         /* 1 */
    __u32 flags;         /* bit0 INVALIDATE_ALL: drop the batch, revalidate
                            everything (the overflow escape, §3) */
    __u32 count;
    __u32 pad;
    struct fuse_agentvfs_notify_rec records[count];

Record (16-byte header + payload):

    __u32 kind;          /* 1 = INVAL_ENTRY, 2 = INVAL_INODE */
    __u32 namelen;       /* kind 1 only */
    __u64 nodeid;        /* kind 1: parent dir nodeid; kind 2: the inode */
    __u64 off;           /* kind 2 only: page-cache range start */
    __u64 len;           /* kind 2 only: range len; 0 = to EOF */
    u8    name[namelen]; /* kind 1 only */

The guest handler maps kind 1 onto the kernel's existing
`fuse_reverse_inval_entry`-equivalent path (drop the named dentry under
the parent) and kind 2 onto the inval-inode path (drop the inode's cached
attrs + the page-cache range). These are exactly the helpers the
/dev/fuse FUSE_NOTIFY_INVAL_* path uses; the patch reaches them from the
virtiofs completion instead.

## 2. Daemon mechanics (the park)

`process_queue` (nydusd virtiofs.rs), per avail chain, BEFORE
constructing the Server call:

1. Parse just the InHeader through a Reader. If opcode != LISTEN, or the
   mount never negotiated the bit, proceed exactly as today.
2. LISTEN: read the in-body for `max_payload`; park
   `(head_index, chain, max_payload)` in the backend's notify registry
   (a Mutex'd VecDeque, capacity-unbounded — the guest's pool bounds it).
   NO handle_message, NO add_used: the avail slot is consumed, the reply
   is owed later. DescriptorChain owns its GuestMemoryLoadGuard
   (Arc-backed), so parking it past the loop iteration is sound.

Completion (any thread, via the notify service handle the backend
exposes):

1. Lock vring 0's state (the same OnceLock stash the p12 save-drain
   uses; hiprio is queue 0).
2. Pop one parked listen. None → queue the event batch (bounded, §3).
3. Build a VirtioFsWriter from the parked chain, write a normal reply:
   OutHeader{len, error=0, unique=the parked request's unique} ‖ batch.
4. `add_used(head_index, 0)` + `signal_used_queue()` — byte-identical
   framing to any reply because it goes through the same Writer.

Teardown: DESTROY (and daemon shutdown) completes every parked listen
with `error = -ECONNABORTED` so the guest's pending requests resolve
instead of hanging; the guest patch treats that as "channel closed",
frees the requests, and never reposts.

Knob: `AGENTVFS_NOTIFY=1` opts the daemon in (default OFF for the spike —
the INIT bit is only advertised with the knob on). `=0`/unset = stock.
The guest patch is unconditional-on-offer: it offers the bit at INIT and
posts listens iff the daemon advertised it back.

## 3. Overflow, loss, and the honesty contract

Events are rare by construction (control verbs, not per-op traffic), but
the channel must never silently lose one:

- A listen is normally always parked (guest reposts on completion), so
  events complete immediately. When NO listen is parked (mount ramp,
  repost lag), event batches queue daemon-side, capped at 64.
- Overflow of that queue coalesces to ONE batch with INVALIDATE_ALL set —
  the guest drops the batch and treats the mount as fully stale (the
  safe fallback: today the guest revalidates everything every TTL
  anyway).
- The channel is an acceleration, not a dependency: TTL expiry remains
  the backstop for everything the push covered. No correctness argument
  may rest on a push having arrived. (The later TTL-lift experiment is
  where that changes, and it gets its own gate.)

## 4. The spike's consumer: swap-path invalidation push

One consumer only: `rollback_with_delta` (and `branch_select`'s swap)
emits, after the p38 swap, one batch: for every path in the tree delta,
an INVAL_ENTRY (parent nodeid + name — the parent's nodeid is unchanged
by the p38 targeted bump, so the guest's cached dentry for the parent
stays valid) and, for paths that were content-bearing, an INVAL_INODE on
the pre-swap nodeid (drops clean cached pages; dirty pages refuse
invalidation in the guest — the p40 witness record keeps them loud).

Measured outcome for the spike gate: on a live guest (ticker probes +
open fds), in-place rollback's post-swap reads observe new content
WITHOUT waiting out the 1 s TTL, and the serial-observed dig battery
passes (the p38 26/26 shape), with zero wedge/stall evidence. The
rollback wall itself (31–35 ms Gate-5 class) is not the metric — the
visibility envelope is: pre-push it is bounded by the TTL, post-push it
is bounded by the interrupt.

## 5. What the spike must falsify (kill conditions)

1. The park must not stall the hiprio queue: a workload with N parked
   listens must serve FORGET/INTERRUPT traffic unimpeded (hiprio carries
   them). Kill: any guest-visible stall with listens parked.
2. Reply framing must be byte-exact: a completed listen is
   indistinguishable from an ordinary reply (guest logs no
   "request ... not found" / len mismatches). Kill: any kernel log line
   about malformed replies on the notify channel.
3. Completion under contention: a swap-driven batch DURING heavy request
   load must still complete (the queue lock is the only serialization).
   Kill: a lost or torn batch (guest-side count mismatch).
4. Teardown must not hang umount/destroy (parked listens resolve).

## 6. Guest patch shape (vmlinuz-notify = compound stack + this)

`benchmarks/agent-state/kernel-dax/fuse-notify-queue.patch`, a new
VARIANT=notify arm in build-guest-kernel.sh riding the compound stack
(LOCALVERSION -notify):

- `fuse_i.h`: the wire structs, the opcode, the INIT bit, `fc->agentvfs_notify:1`,
  and the pool state (4 in-flight request pointers).
- `fs/fuse/inode.c`: INIT negotiation (offer + intersect, the compound
  precedent), pool alloc/free at mount/destroy.
- `fs/fuse/dev.c` (or virtiofs): post the 4 listens high-priority after
  INIT; the completion callback parses a batch and calls the
  reverse-inval helpers, then reposts. -ECONNABORTED = teardown, free
  instead of repost.
- Fallback: bit absent at INIT → never post (stock behavior, byte-for-
  byte).

## 7. Evidence plan

1. Daemon unit tests (no VM): registry park/pop/overflow-coalesce/
   teardown-drain logic against a fake chain factory; wire-format
   encode/decode round-trip; the pre-handle_message intercept only fires
   on the negotiated opcode.
2. VM spike (gate-style, scripted): boot a patched-kernel guest on a
   notify-armed daemon; assert the 4 listens park (daemon log); drive
   FUSE traffic while parked (kill condition 1); swap-driven batch →
   guest content visible sub-TTL (the §4 consumer measurement); kill
   conditions 2–4 observed clean.
3. The TTL-lift experiment and the revalidation-class measurement are
   explicitly OUT of the spike — they are the follow-on phase, gated on
   this spike's evidence.

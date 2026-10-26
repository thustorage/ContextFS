#!/usr/bin/env bash
# build-guest-kernel.sh — build the DAX guest kernel (vmlinuz-dax).
#
# Vanilla 6.17.13 + fuse-dax-async-removemapping.patch, configured from the
# stock guest kernel's Ubuntu config with virtiofs switched to built-in, so
# the resulting bzImage needs no initramfs module. Installs to
# $FIX/vmlinuz-dax, which gate13 and the FC adapter prefer for DAX runs
# (AGENTVFS_FC_KERNEL / G13_KERNEL override).
#
# COMPOUND_RO=1 additionally applies fuse-compound-ro.patch (p73 B1: the
# vendor compound read-only open — one round trip replacing the RO
# small-file open+read+flush+release chain) and installs vmlinuz-compound
# (LOCALVERSION -compound), leaving vmlinuz-dax untouched.
#
# ATTRCACHE=1 additionally applies fuse-attrcache-keep.patch (p77: the
# getattr-storm fix — atime joins the cache mask, fuse_dir_changed stops
# invalidating dir attrs; §4bl) ON TOP of the compound stack and installs
# vmlinuz-attrcache (LOCALVERSION -attrcache), leaving the others untouched.
# ATIME_ONLY=1 applies only the inode.c half (fuse-atime-cache.patch — the
# §4bl bisect arm) and installs vmlinuz-atimeonly.
#
# PROBE=1 applies fuse-dax-reclaim-probe.patch (p98: reclaim-wedge
# instrumentation — worker/waiter/inflight-removemapping counters, a 1 Hz
# state dump per site, reclaim stage markers) ON TOP of the compound stack,
# installs vmlinuz-daxprobe (LOCALVERSION -daxprobe), then REVERTS the probe
# patch so the shared tree stays at the compound stack.
#
# NOTIFY=1 applies fuse-notify-queue.patch (p118: the device-initiated
# invalidation push channel — the guest parks a 4-LISTEN pool on the
# hiprio queue; the notify-armed daemon completes one per invalidation
# batch) ON TOP of the compound stack and installs vmlinuz-notify
# (LOCALVERSION -notify). Like the compound stack, the notify patch STAYS
# applied (a top-of-stack patch whose reverse-check misfires otherwise);
# building any other variant on a notify-patched tree is the guarded
# error below.
#
# NOTIFY2=1 additionally applies fuse-notify-attrupdate.patch (p120 phase
# 2: the ATTR_UPDATE handler — kind-3 records refresh cached dir attrs in
# place under the ctime discard-older rule — plus fuse_dir_changed_local,
# the armed-only suppression of the local-mutation dir-attr invalidation)
# ON TOP of the notify stack and installs vmlinuz-notify2
# (LOCALVERSION -notify2). It STAYS applied too; building any other
# variant (plain notify included) on a notify2-patched tree is the
# guarded error below.
#
# NOTIFY2PROBE=1 = the notify2 stack PLUS the p98 reclaim probe (the
# harness's fs-arm default kernel: the p120 default flip loses the
# standing wedge instrumentation otherwise). The probe is applied for
# the build and REVERTED at exit (the probe block's trap), so the shared
# tree returns to the notify2 stack — a notify2probe build leaves the
# tree exactly where a notify2 build would.
#
# INVALPROBE=1 = the notify2 stack PLUS fuse-notify-inval-probe.patch
# (p124 spike: observation-only [P124DEBUG] printks across
# fuse_reverse_inval_entry's branches and the notify apply loop's
# kind-1 records). Applied for the build, REVERTED at exit (trap), so
# the shared tree returns to the notify2 stack.
#
# LAZY=1 additionally applies fuse-notify-lazy-inval.patch (p126: the
# epoch lazy invalidation — with the daemon's flags2 bit-42 advertise
# negotiated, the INVALIDATE_ALL apply becomes the stock fc->epoch bump
# instead of the synchronous shrink_dcache_sb; the ~330 ms eager shrink
# collapses to an atomic increment) ON TOP of the notify2 stack and
# installs vmlinuz-notify2lazy (LOCALVERSION -notify2lazy). It STAYS
# applied as the new top-of-stack; building any other variant on a
# lazy-patched tree is the guarded error below (revert the lazy patch
# first).
#
# LAZYPROBE=1 = the lazy stack PLUS the p98 reclaim probe, REVERTED at
# exit (trap) like every probe build — installs vmlinuz-notify2lazyprobe,
# the p126 spike/certification kernel (the harness's wedge self-report
# scans ride the probe).
#
# RELLESS=1 applies fuse-relless-open.patch (DAX read-only release-less
# open: INIT flags2 bit 43 + FOPEN bit 8, the guest turns a negotiated fh0
# open into the no_open lifecycle) ON TOP of the lazy stack and installs
# vmlinuz-relless. It STAYS applied as the new top-of-stack.
# RELLESSPROBE=1 is the relless stack PLUS the p98 reclaim probe, reverted
# at exit — installs vmlinuz-rellessprobe.
#
# Usage: build-guest-kernel.sh
# Env:   KBUILD (default /mnt/disk/agentstate/kbuild)
#        FIX    (default /mnt/disk/agentstate/fc-fixture)
#        BASE_CONFIG (default /boot/config-6.17.0-35-generic; this host
#                    rotated — use the saved /mnt/disk/agentstate/kbuild/
#                    config-6.17.13-dax-base to keep variant A/Bs clean)
#        COMPOUND_RO (default unset; 1 = the p73 compound variant)
#        ATTRCACHE (default unset; 1 = the p77 attrcache variant)
#        ATIME_ONLY (default unset; 1 = the p77 bisect variant)
#        PROBE (default unset; 1 = the p98 reclaim-probe variant)
#        NOTIFY (default unset; 1 = the p118 notify-channel variant)
#        NOTIFY2 (default unset; 1 = the p120 notify phase-2 variant)
#        NOTIFY2PROBE (default unset; 1 = notify2 + the p98 probe — the
#                    harness fs-arm default post-p120-flip)
#        LAZY (default unset; 1 = the p126 epoch-lazy-invalidation variant)
#        LAZYPROBE (default unset; 1 = notify2lazy + the p98 probe)
#        RELLESS (default unset; 1 = lazy + DAX release-less open)
#        RELLESSPROBE (default unset; 1 = relless + the p98 probe)
set -euo pipefail

KVER=6.17.13
KBUILD=${KBUILD:-/mnt/disk/agentstate/kbuild}
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
BASE_CONFIG=${BASE_CONFIG:-/boot/config-6.17.0-35-generic}
PATCHDIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
PATCH=$PATCHDIR/fuse-dax-async-removemapping.patch
NOWAIT_PATCH=$PATCHDIR/fuse-dax-reclaim-nowait.patch
COMPOUND_PATCH=$PATCHDIR/fuse-compound-ro.patch
SKIP_PATCH=$PATCHDIR/fuse-compound-dax-skip.patch
ATTRCACHE_PATCH=$PATCHDIR/fuse-attrcache-keep.patch
ATIME_PATCH=$PATCHDIR/fuse-atime-cache.patch
PROBE_PATCH=$PATCHDIR/fuse-dax-reclaim-probe.patch
NOTIFY_PATCH=$PATCHDIR/fuse-notify-queue.patch
NOTIFY2_PATCH=$PATCHDIR/fuse-notify-attrupdate.patch
INVALPROBE_PATCH=$PATCHDIR/fuse-notify-inval-probe.patch
LAZY_PATCH=$PATCHDIR/fuse-notify-lazy-inval.patch
RELLESS_PATCH=$PATCHDIR/fuse-relless-open.patch
SRC=$KBUILD/linux-$KVER
VARIANT=dax
if [ "${COMPOUND_RO:-}" = "1" ]; then VARIANT=compound; fi
if [ "${ATTRCACHE:-}" = "1" ]; then VARIANT=attrcache; fi
if [ "${ATIME_ONLY:-}" = "1" ]; then VARIANT=atimeonly; fi
if [ "${PROBE:-}" = "1" ]; then VARIANT=daxprobe; fi
if [ "${NOTIFY:-}" = "1" ]; then VARIANT=notify; fi
if [ "${NOTIFY2:-}" = "1" ]; then VARIANT=notify2; fi
if [ "${NOTIFY2PROBE:-}" = "1" ]; then VARIANT=notify2probe; fi
if [ "${INVALPROBE:-}" = "1" ]; then VARIANT=notify2invalprobe; fi
if [ "${LAZY:-}" = "1" ]; then VARIANT=notify2lazy; fi
if [ "${LAZYPROBE:-}" = "1" ]; then VARIANT=notify2lazyprobe; fi
if [ "${RELLESS:-}" = "1" ]; then VARIANT=relless; fi
if [ "${RELLESSPROBE:-}" = "1" ]; then VARIANT=rellessprobe; fi

mkdir -p "$KBUILD" "$FIX"
if [ ! -d "$SRC" ]; then
  [ -f "$KBUILD/linux-$KVER.tar.xz" ] || \
    curl -fSL -o "$KBUILD/linux-$KVER.tar.xz" \
      "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$KVER.tar.xz"
  tar -C "$KBUILD" -xJf "$KBUILD/linux-$KVER.tar.xz"
fi

cd "$SRC"
if patch -p1 -R --dry-run -s < "$PATCH" >/dev/null 2>&1; then
  echo "[kernel-dax] patch already applied"
else
  patch -p1 < "$PATCH"
fi
# p102 reclaim-nowait fix (dax.c only; rides the base stack unconditionally):
# the reclaim worker breaks layouts NON-blocking (dax_break_layout cb=NULL
# -> -ERESTARTSYS on a busy page) and skips to the next busy range instead
# of parking in wait_page_idle on one stubborn inode until the window wedges
# (the p101 wedge). Every variant wants it; there is no config where
# blocking-in-worker wins.
if patch -p1 -R --dry-run -s < "$NOWAIT_PATCH" >/dev/null 2>&1; then
  echo "[kernel-dax] nowait patch already applied"
else
  patch -p1 < "$NOWAIT_PATCH"
fi
# p98 guard-hole fix: skip rides on top of compound and sits inside its
# file.c context, so once skip is applied a bare compound reverse-check
# MISFIRES — and re-applying compound then fuzz-matches duplicate anchors
# and corrupts file.c. skip applied => compound underneath, so probe the
# stack top-first.
compound_stack_present() {
  patch -p1 -R --dry-run -s < "$SKIP_PATCH" >/dev/null 2>&1 && return 0
  patch -p1 -R --dry-run -s < "$COMPOUND_PATCH" >/dev/null 2>&1
}
if [ "$VARIANT" = compound ] || [ "$VARIANT" = attrcache ] || [ "$VARIANT" = atimeonly ] || [ "$VARIANT" = daxprobe ] || [ "$VARIANT" = notify ] || [ "$VARIANT" = notify2 ] || [ "$VARIANT" = notify2probe ] || [ "$VARIANT" = notify2invalprobe ] || [ "$VARIANT" = notify2lazy ] || [ "$VARIANT" = notify2lazyprobe ] || [ "$VARIANT" = relless ] || [ "$VARIANT" = rellessprobe ]; then
  if patch -p1 -R --dry-run -s < "$SKIP_PATCH" >/dev/null 2>&1; then
    echo "[kernel-dax] compound+dax-skip patches already applied"
  elif patch -p1 -R --dry-run -s < "$COMPOUND_PATCH" >/dev/null 2>&1; then
    echo "[kernel-dax] compound patch already applied"
    # p92 follow-up, rides the compound stack unconditionally: never compound
    # a DAX inode (the daemon declines those unconditionally since p91 — the
    # attempt is a guaranteed-wasted round trip, ~44% of compound attempts on
    # the flipped posture). Not a variant: there is no configuration where
    # the skip loses anything (the compound bit is only ever negotiated with
    # our daemon, which always declines S_DAX inodes).
    patch -p1 < "$SKIP_PATCH"
  else
    patch -p1 < "$COMPOUND_PATCH"
    patch -p1 < "$SKIP_PATCH"
  fi
elif compound_stack_present; then
  # The variants share the tree and patches never revert themselves — a
  # dax build on a compound-patched tree would silently ship the vendor
  # opcode in "vmlinuz-dax".
  echo "[kernel-dax] ERROR: compound stack applied but building dax —" >&2
  echo "  revert (patch -p1 -R) or extract a fresh tree." >&2
  exit 1
fi
if [ "$VARIANT" != relless ] && [ "$VARIANT" != rellessprobe ] && patch -p1 -R --dry-run -s < "$RELLESS_PATCH" >/dev/null 2>&1; then
  # The release-less patch is the top of the lazy stack. Check it before
  # every lower guard so another variant cannot silently ship the fh0 path.
  echo "[kernel-dax] ERROR: relless patch applied but building $VARIANT —" >&2
  echo "  revert (patch -p1 -R < $RELLESS_PATCH) first." >&2
  exit 1
fi
if [ "$VARIANT" != notify2lazy ] && [ "$VARIANT" != notify2lazyprobe ] && [ "$VARIANT" != relless ] && [ "$VARIANT" != rellessprobe ] && patch -p1 -R --dry-run -s < "$LAZY_PATCH" >/dev/null 2>&1; then
  # The p126 lazy patch is the top of the notify stack (it rewrites the
  # notify apply loop's INVALIDATE_ALL branch): checked FIRST — on a
  # lazy-patched tree every other variant, the notify2 family included,
  # would silently ship the epoch-bump apply path, and probing any lower
  # layer first would misname the culprit.
  echo "[kernel-dax] ERROR: lazy-inval patch applied but building $VARIANT —" >&2
  echo "  revert (patch -p1 -R < $LAZY_PATCH) first." >&2
  exit 1
fi
if [ "$VARIANT" != notify2 ] && [ "$VARIANT" != notify2probe ] && [ "$VARIANT" != notify2invalprobe ] && [ "$VARIANT" != notify2lazy ] && [ "$VARIANT" != notify2lazyprobe ] && [ "$VARIANT" != relless ] && [ "$VARIANT" != rellessprobe ] && patch -p1 -R --dry-run -s < "$NOTIFY2_PATCH" >/dev/null 2>&1; then
  # Top-of-stack guard, checked FIRST: on a notify2-patched tree every
  # other variant — plain notify included — would silently ship the
  # ATTR_UPDATE handler and the armed-only dir-attr suppression.
  echo "[kernel-dax] ERROR: notify2 patch applied but building $VARIANT —" >&2
  echo "  revert (patch -p1 -R < $NOTIFY2_PATCH) first." >&2
  exit 1
fi
if [ "$VARIANT" = notify2 ] || [ "$VARIANT" = notify2probe ] || [ "$VARIANT" = notify2invalprobe ] || [ "$VARIANT" = notify2lazy ] || [ "$VARIANT" = notify2lazyprobe ] || [ "$VARIANT" = relless ] || [ "$VARIANT" = rellessprobe ]; then
  # Probe the stack TOP-FIRST and never the layers under it: the
  # attrupdate patch's hunks sit INSIDE the notify patch's context, so a
  # notify-only exact reverse-check misfires on a notify2 tree — and a
  # misdetected "not applied" forward-apply fuzz-duplicates hunks (the
  # 2026-10-17 fuse_i.h corruption). notify2 present => the whole notify
  # stack is under it by construction.
  if patch -p1 -R --dry-run -s < "$NOTIFY2_PATCH" >/dev/null 2>&1; then
    echo "[kernel-dax] notify+notify2 patches already applied"
  elif patch -p1 -R --dry-run -s < "$NOTIFY_PATCH" >/dev/null 2>&1; then
    echo "[kernel-dax] notify patch already applied"
    patch -p1 < "$NOTIFY2_PATCH"
  else
    patch -p1 < "$NOTIFY_PATCH"
    patch -p1 < "$NOTIFY2_PATCH"
  fi
  if [ "$VARIANT" = notify2lazy ] || [ "$VARIANT" = notify2lazyprobe ] || [ "$VARIANT" = relless ] || [ "$VARIANT" = rellessprobe ]; then
    # p126: the lazy-invalidation patch rides the notify2 stack and STAYS
    # applied (the new top — the guards above keep the shared tree honest).
    if patch -p1 -R --dry-run -s < "$LAZY_PATCH" >/dev/null 2>&1; then
      echo "[kernel-dax] lazy-inval patch already applied"
    else
      patch -p1 < "$LAZY_PATCH"
    fi
  fi
  if [ "$VARIANT" = relless ] || [ "$VARIANT" = rellessprobe ]; then
    # The release-less patch rides the lazy stack and STAYS applied as the
    # new top; the top-first guard above keeps other variants honest.
    if patch -p1 -R --dry-run -s < "$RELLESS_PATCH" >/dev/null 2>&1; then
      echo "[kernel-dax] relless patch already applied"
    else
      patch -p1 < "$RELLESS_PATCH"
    fi
  fi
  if [ "$VARIANT" = notify2invalprobe ]; then
    # p124 spike: the inval-probe patch rides the notify2 stack for the
    # build and is REVERTED at exit (trap) — the shared tree returns to
    # the notify2 stack exactly as a notify2 build would leave it.
    if patch -p1 -R --dry-run -s < "$INVALPROBE_PATCH" >/dev/null 2>&1; then
      echo "[kernel-dax] inval-probe patch already applied"
    else
      patch -p1 < "$INVALPROBE_PATCH"
    fi
    trap 'patch -p1 -R -s < "$INVALPROBE_PATCH" >/dev/null 2>&1 || true' EXIT
  fi
elif [ "$VARIANT" = notify ]; then
  # p118 notify channel: top of the compound stack, STAYS applied (like
  # compound itself — its hunks sit in fuse_i.h/inode.c/virtio_fs.c next
  # to the compound ones, so a bare compound reverse-check would misfire
  # once notify is applied; the guard below keeps the shared tree honest).
  if patch -p1 -R --dry-run -s < "$NOTIFY_PATCH" >/dev/null 2>&1; then
    echo "[kernel-dax] notify patch already applied"
  else
    patch -p1 < "$NOTIFY_PATCH"
  fi
elif patch -p1 -R --dry-run -s < "$NOTIFY_PATCH" >/dev/null 2>&1; then
  # Same shared-tree guard as the compound stack's: a non-notify build on
  # a notify-patched tree would silently ship the vendor opcode and the
  # hiprio LISTEN pool in another variant's image.
  echo "[kernel-dax] ERROR: notify patch applied but building $VARIANT —" >&2
  echo "  revert (patch -p1 -R < $NOTIFY_PATCH) first." >&2
  exit 1
fi
if [ "$VARIANT" = attrcache ] || [ "$VARIANT" = atimeonly ]; then
  # The atime half of the attrcache patch (the whole file for attrcache,
  # the inode.c-only file for the bisect arm).
  P=$ATTRCACHE_PATCH; [ "$VARIANT" = atimeonly ] && P=$ATIME_PATCH
  if patch -p1 -R --dry-run -s < "$P" >/dev/null 2>&1; then
    echo "[kernel-dax] $VARIANT patch already applied"
  else
    patch -p1 < "$P"
  fi
elif patch -p1 -R --dry-run -s < "$ATTRCACHE_PATCH" >/dev/null 2>&1 || \
     patch -p1 -R --dry-run -s < "$ATIME_PATCH" >/dev/null 2>&1; then
  # Same shared-tree guard: a non-attrcache build on an attrcache-patched
  # tree would silently ship the getattr-storm change.
  echo "[kernel-dax] ERROR: attrcache/atime patch applied but building $VARIANT —" >&2
  echo "  revert (patch -p1 -R) or extract a fresh tree." >&2
  exit 1
fi
if [ "$VARIANT" = daxprobe ] || [ "$VARIANT" = notify2probe ] || [ "$VARIANT" = notify2lazyprobe ] || [ "$VARIANT" = rellessprobe ]; then
  # p98 probe rides the selected stack; revert on any exit so the shared
  # tree stays at that variant's non-probe stack for the next build.
  if patch -p1 -R --dry-run -s < "$PROBE_PATCH" >/dev/null 2>&1; then
    echo "[kernel-dax] probe patch already applied"
  else
    patch -p1 < "$PROBE_PATCH"
  fi
  trap 'patch -p1 -R -s < "$PROBE_PATCH" >/dev/null 2>&1 || true' EXIT
elif patch -p1 -R --dry-run -s < "$PROBE_PATCH" >/dev/null 2>&1; then
  # Same shared-tree guard: a non-probe build on a probe-patched tree would
  # silently ship the reclaim instrumentation.
  echo "[kernel-dax] ERROR: probe patch applied but building $VARIANT —" >&2
  echo "  revert (patch -p1 -R < $PROBE_PATCH) first." >&2
  exit 1
fi

cp "$BASE_CONFIG" .config
# virtiofs built in (no initramfs module); no debug info (build speed);
# no canonical cert files (vanilla tree); tag the release as -dax.
# OVERLAY_FS_REDIRECT_DIR=y (2026-08-17, owner call): the block-hybrid
# overlay root then supports renaming LOWER dirs (stock answers EXDEV) —
# overlayfs records the rename as a trusted.overlay.redirect xattr in the
# upper. The harvest fails loudly on that xattr (upper_harvest.rs);
# redirect reconstruction into CAS remains unfunded.
scripts/config --enable VIRTIO_FS \
  --enable OVERLAY_FS_REDIRECT_DIR \
  --disable DEBUG_INFO_DWARF5 --disable DEBUG_INFO_DWARF4 \
  --disable DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT --disable DEBUG_INFO_BTF \
  --disable DEBUG_INFO_BTF_MODULES --disable GDB_SCRIPTS --disable DEBUG_INFO \
  --set-str SYSTEM_TRUSTED_KEYS "" --set-str SYSTEM_REVOCATION_KEYS "" \
  --set-str LOCALVERSION "-$VARIANT"
make olddefconfig
make -j"$(nproc)" bzImage
# overlayfs stays a MODULE (=m): the block arm's overlay root needs the
# matching overlay.ko in irfs-block-overlay (block-overlay-initrd.sh sources
# fs/overlayfs/overlay.ko from THIS tree). `make bzImage` alone never runs
# the modules modpost, so Module.symvers is absent and a bare
# M=fs/overlayfs build cannot get modversions CRCs — build ALL modules
# (one-time cost on a fresh tree, incremental after) to keep the pair
# coherent.
make -j"$(nproc)" modules

cp arch/x86/boot/bzImage "$FIX/vmlinuz-$VARIANT"
echo "[kernel-dax] installed $FIX/vmlinuz-$VARIANT"
file "$FIX/vmlinuz-$VARIANT"
echo "[kernel-dax] overlay.ko: $SRC/fs/overlayfs/overlay.ko"

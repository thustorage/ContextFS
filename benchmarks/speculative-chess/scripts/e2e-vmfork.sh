#!/usr/bin/env bash
# e2e-vmfork.sh — Phase 10 step-3 end-to-end proof: speculative-chess on real
# Firecracker microVM fork, driven through src/vmfork/fc_backend.py
# (FCForkBackend) with the guest agent (guest/agent.py) persisting the
# app-contract files onto the AgentVFS virtio-fs layer.
#
# Proof shape (all over vsock + the FC/nydusd API sockets, real VMs):
#   start_parent -> ping (real chess engine) -> 2 committed moves
#   -> pre-warm the in-memory search cache (SPECCHESS_CACHE_COST=0.2 knob)
#   -> snapshot (quiesce/pause/create/split/resume)
#   -> fork 2 children; both answer ping with the cache INHERITED (memory COW)
#   -> each child reply_for a DIFFERENT predicted move (c1 gets one cache hit
#      on the warmed position — free; a subprocess candidate would repay)
#      and apply_move commits it (game.json + prepared_response.json delta)
#   -> winner c1: extract_result + pull its fs delta -> M3 file-apply into
#      the parent over vsock (read_file/write_file; nydusd serves exactly one
#      fs frontend per daemon — see fc_backend.py) -> parent checkpoints R1
#   -> verify on the parent over vsock (game state == winner's; applied files
#      byte-compared; sentinel untouched) + store_dump cross-check of R1
#   -> discard both children -> stop_all -> assert zero process leaks
#
# Idempotent: everything lives under $OUT (recreated per run); stale
# firecracker/nydusd/memsnap processes carrying $OUT are swept at entry and
# on exit (the pattern matches only daemon/VMM cmdlines — never this
# launcher). Rootfs artifacts under $P10 are (re)built only when missing or
# the baked SPECCHESS_* knobs mismatch. /tmp/p0 fixtures are read-only.
# Exit 0 only when every assertion passes (E2E_VMFORK_PASS at the end).
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
BENCH=$ROOT/benchmarks/speculative-chess
OUT=${OUT:-/tmp/p10-e2e}
P0=${P0:-/tmp/p0}
P10=${P10:-/tmp/p10}
CACHE_COST=${SPECCHESS_CACHE_COST:-0.2}

log() { printf '\n=== %s\n' "$*" >&2; }

# --- binaries (prebuilt per the phase brief; build only if missing) -------------
[[ -x $ROOT/target/debug/memsnap && -x $ROOT/target/debug/store_dump ]] \
  || cargo build -p agentvfs --bin memsnap --bin store_dump --manifest-path "$ROOT/Cargo.toml" >&2
[[ -x $ROOT/target/debug/nydusd ]] \
  || cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml" >&2
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
if [[ ! -x $FC ]]; then
  FC_DIR=$ROOT/thirdparty/firecracker
  if [[ ! -e $FC_DIR/build/seccomp-shim/libseccomp.so ]]; then
    mkdir -p "$FC_DIR/build/seccomp-shim"
    ln -s /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
  fi
  log "building firecracker"
  ( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" \
      cargo build >&2 )
fi

# --- device access (the gates' preflight) -----------------------------------------
[[ -r /dev/kvm && -w /dev/kvm ]] || { echo "/dev/kvm not accessible to this user" >&2; exit 1; }
[[ -r /dev/userfaultfd && -w /dev/userfaultfd ]] \
  || { echo "/dev/userfaultfd not accessible; run: sudo chmod 0666 /dev/userfaultfd" >&2; exit 1; }

# --- guest rootfs: build if missing or the baked knobs mismatch --------------------
need_build=0
for f in "$P10/vmlinuz" "$P10/initramfs-specchess.cpio.gz" "$P10/boot-source.json"; do
  [[ -e $f ]] || need_build=1
done
AGENT_ENV=$P10/irfs/opt/specchess/agent.env
grep -q "^SPECCHESS_CACHE_COST=$CACHE_COST\$" "$AGENT_ENV" 2>/dev/null || need_build=1
grep -q "^SPECCHESS_WORK_DIR=" "$AGENT_ENV" 2>/dev/null || need_build=1
if [[ $need_build = 1 ]]; then
  log "building the guest rootfs (SPECCHESS_CACHE_COST=$CACHE_COST)"
  SPECCHESS_CACHE_COST=$CACHE_COST bash "$BENCH/guest/build-rootfs.sh" >&2
fi

# --- sweep leftovers; fresh $OUT; cleanup on failure/success via trap --------------
sweep() {
  pkill -f "$OUT/.*\.sock" 2>/dev/null || true
  sleep 0.5
  pkill -9 -f "$OUT/.*\.sock" 2>/dev/null || true
}
trap sweep EXIT
sweep
rm -rf "$OUT"
mkdir -p "$OUT"

# --- the driver (fc_backend composition layer + vsock protocol) ---------------------
log "running the e2e driver (logs under $OUT)"
PYTHONPATH=$BENCH E2E_REPO_ROOT=$ROOT E2E_OUT=$OUT E2E_P0=$P0 E2E_P10=$P10 \
  python3 - <<'PY'
import hashlib
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

from src.vmfork.fc_backend import FCForkBackend

REPO = Path(os.environ["E2E_REPO_ROOT"])
OUT = Path(os.environ["E2E_OUT"])
P0 = Path(os.environ["E2E_P0"])
P10 = Path(os.environ["E2E_P10"])


def log(msg):
    print(f"[e2e {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def sha(data):
    return hashlib.sha256(data).hexdigest()[:16]


def du_bytes(path):
    out = subprocess.run(["du", "-sb", str(path)], capture_output=True,
                         text=True, check=True).stdout
    return int(out.split()[0])


backend = FCForkBackend(OUT, repo_root=REPO, p0=P0, p10=P10, echo=log)
done = False
try:
    log("start_parent: fresh store + nydusd + Firecracker, boot to agent")
    backend.start_parent()
    parent = backend.client
    ping = parent.ping()
    assert ping["engine"] == "chess", \
        f"expected the real chess engine, got {ping['engine']!r} — a stub run is not a valid proof"
    t = backend.timings
    print(f"E2E_PARENT_BOOT boot-to-ping={t['parent_boot_ms']:.0f}ms "
          f"setup={t['parent_setup_ms']:.0f}ms engine={ping['engine']} "
          f"cache_cost={ping['cache']['cost_s']}")

    log("two committed moves on the main line")
    parent.apply_move("e2e4")
    parent.apply_move("e7e5")
    assert parent.extract_result()["game"]["ply"] == 2

    log("pre-warm the search cache (the fork-inheritance value knob)")
    warm = parent.reply_for("d2d4")
    assert warm["cache_hit"] is False and warm["build_s"] >= 0.19, warm
    print(f"E2E_CACHE_WARM parent miss: build_s={warm['build_s']:.3f} "
          f"(SPECCHESS_CACHE_COST=0.2; entry rides the snapshot into every child)")
    sentinel0 = parent.read_file("notes/keep.txt")

    log("snapshot: quiesce -> pause -> Full snapshot -> split -> resume")
    snap = backend.snapshot()
    assert backend.parent_head() == snap.fs_root, \
        f"parent head {backend.parent_head()} != snapshot fs_root {snap.fs_root}"
    parent = backend.client  # snapshot() reconnected; the old client is dead
    t = backend.timings
    print(f"E2E_SNAPSHOT R0={snap.fs_root[:12]}… manifest={snap.manifest[:12]}… "
          f"quiesce={t['quiesce_ms']:.0f}ms pause={t['pause_ms']:.0f}ms "
          f"create={t['snapshot_ms']:.0f}ms split={t['split_ms']:.0f}ms "
          f"resume={t['resume_ms']:.0f}ms verify={t['parent_verify_ms']:.0f}ms")

    log("fork 2 children (layered store + memsnap serve + snapshot/load)")
    c1, c2 = backend.fork(["c1", "c2"])
    t = backend.timings
    print(f"E2E_FORK c1 fork_ms={c1.fork_ms:.0f} (daemons "
          f"{t['daemons_c1_ms']:.0f}ms, load HTTP {c1.load_http}) "
          f"c2 fork_ms={c2.fork_ms:.0f} (daemons {t['daemons_c2_ms']:.0f}ms, "
          f"load HTTP {c2.load_http})")

    for handle in (c1, c2):
        pping = handle.client.ping()
        assert pping["engine"] == "chess", pping
        assert pping["cache"]["entries"] == 1, \
            f"{handle.child_id} did not inherit the warm cache: {pping['cache']}"
    print("E2E_CACHE_INHERIT c1+c2 ping: cache entries=1 — the pre-fork entry "
          "arrived free via memory COW (a subprocess candidate starts at 0)")

    log("children speculate on DIFFERENT predicted moves")
    hit = c1.client.reply_for("d2d4")  # the parent's warmed position: free
    assert hit["cache_hit"] is True and hit["build_s"] == 0.0, hit
    print("E2E_CACHE_HIT c1 reply_for(d2d4): cache_hit=True build_s=0.0 "
          "(a subprocess candidate repays ~0.2s here)")
    r1 = c1.client.reply_for("g1f3")
    assert r1["cache_hit"] is False and r1["build_s"] >= 0.19, r1
    c1.client.apply_move("g1f3")
    r2 = c2.client.reply_for("b1c3")
    assert r2["cache_hit"] is False and r2["build_s"] >= 0.19, r2
    c2.client.apply_move("b1c3")
    print(f"E2E_SPECULATE c1: g1f3 -> {r1['prepared_move']} "
          f"(build {r1['build_s']:.2f}s); c2: b1c3 -> {r2['prepared_move']} "
          f"(build {r2['build_s']:.2f}s)")

    log("winner = c1: extract_result + pull its fs delta")
    wgame = c1.client.extract_result()["game"]
    assert wgame["moves"] == ["e2e4", "e7e5", "g1f3"], wgame
    wfiles = {p: c1.client.read_file(p)
              for p in ("game.json", "prepared_response.json")}

    log("M3 file-apply into the parent over vsock + actor commits + checkpoint")
    parent.apply_move("g1f3")  # the actor's actual move == c1's prediction: a hit
    for path, data in wfiles.items():
        parent.write_file(path, data)
    parent.flush()
    r1root = backend.parent_checkpoint()
    assert r1root != snap.fs_root and backend.parent_head() == r1root, \
        f"R1 {r1root} did not advance past R0 {snap.fs_root}"
    print(f"E2E_M3_APPLY R0 {snap.fs_root[:12]}… -> R1 {r1root[:12]}… "
          f"(applied: {sorted(wfiles)}; the parent's own prepared_response.json "
          f"from the cache warm-up was modified in place)")

    log("verify on the parent over vsock")
    pgame = parent.extract_result()["game"]
    assert pgame == wgame, \
        f"parent game != winner game:\n{pgame}\n{wgame}"
    print(f"E2E_VERIFY_STATE parent game == winner game "
          f"(ply {pgame['ply']}, moves {' '.join(pgame['moves'])})")
    for path, data in wfiles.items():
        got = parent.read_file(path)
        assert got == data, f"{path}: parent bytes != winner bytes"
        print(f"E2E_VERIFY_BYTES {path}: sha256 {sha(data)}… == winner's "
              f"({len(data)} B)")
    assert parent.read_file("notes/keep.txt") == sentinel0
    print("E2E_VERIFY_UNTOUCHED notes/keep.txt byte-identical across the merge "
          "(other files untouched)")

    log("host-side cross-check: store_dump of the parent store at R1")
    dump_copy = OUT / "dump-parent"
    shutil.rmtree(dump_copy, ignore_errors=True)
    shutil.copytree(backend.parent_store, dump_copy, symlinks=True)
    listing = subprocess.run([str(backend.store_dump_bin), str(dump_copy),
                              "--list"], capture_output=True, text=True,
                             check=True).stdout
    lines = listing.splitlines()
    assert lines and lines[0] == f"branch=main root={r1root}", lines[:1]
    paths = {l.split()[0] for l in lines}
    assert "path=/work/game.json" in paths, lines
    assert "path=/work/prepared_response.json" in paths, lines
    print("E2E_VERIFY_STORE store_dump(R1): head == R1; /work/game.json + "
          "/work/prepared_response.json in the tree")
    shutil.rmtree(dump_copy, ignore_errors=True)

    print(f"E2E_DIVERGENCE child stores: c1 {du_bytes(c1.store_dir)} B, "
          f"c2 {du_bytes(c2.store_dir)} B (child-local delta on the shared "
          f"parent store)")

    log("discard both children; stop_all; leak check")
    backend.discard(c1)
    backend.discard(c2)
    assert not c1.store_dir.exists() and not c2.store_dir.exists()
    backend.stop_all()
    strays = backend.stray_processes()
    assert not strays, f"stray processes after stop_all: {strays}"
    print("E2E_NO_LEAKS zero firecracker/nydusd/memsnap processes remain")
    done = True
finally:
    if not done:
        for name in ("guest-parent.log", "fc-parent.log", "nydusd-parent.log",
                     "nydusd-parent.err", "guest-c1.log", "fc-c1.log",
                     "serve-c1.log", "nydusd-c1.log", "nydusd-c1.err",
                     "guest-c2.log", "fc-c2.log", "serve-c2.log",
                     "nydusd-c2.log", "nydusd-c2.err"):
            p = OUT / name
            if p.exists():
                tail = p.read_bytes()[-2048:].decode("utf-8", "replace")
                print(f"--- tail {name} ---\n{tail}", file=sys.stderr)
        try:
            backend.stop_all()
        except Exception as exc:  # cleanup must not mask the failure
            print(f"stop_all during cleanup: {exc}", file=sys.stderr)
        print("E2E_VMFORK_FAIL", flush=True)
        sys.exit(1)

t = backend.timings
snap_total = (t["quiesce_ms"] + t["pause_ms"] + t["snapshot_ms"]
              + t["split_ms"] + t["resume_ms"] + t["parent_verify_ms"])
print(f"E2E_TIMINGS parent_boot={t['parent_boot_ms']:.0f}ms "
      f"snapshot_total={snap_total:.0f}ms (create {t['snapshot_ms']:.0f}, "
      f"split {t['split_ms']:.0f}) fork_c1={t['fork_c1_ms']:.0f}ms "
      f"fork_c2={t['fork_c2_ms']:.0f}ms "
      f"parent_resume={t['resume_ms'] + t['parent_verify_ms']:.0f}ms")
print("E2E_VMFORK_PASS")
PY

# --- defense-in-depth leak assertion (the driver checks too) -----------------------
strays=$(ps -eo pid=,args= | grep -E '(firecracker|nydusd|memsnap)' \
         | grep "$OUT" | grep -v grep || true)
if [[ -n $strays ]]; then
  echo "E2E_VMFORK_FAIL stray processes after stop_all:" >&2
  echo "$strays" >&2
  exit 1
fi
log "artifacts: $OUT (guest/fc/nydusd/serve logs, stores, snapshot)"
echo "E2E_VMFORK_PASS (logs + stores under $OUT)"

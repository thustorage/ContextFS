#!/usr/bin/env bash
# Gate 13 — deltabox-sim component gates (G1 fs backend, G2 memory half,
# G3 coupling), per
# docs/superpowers/specs/2026-08-06-deltabox-simulation-design.md.
#
# Runs inside the privileged deltabox-sim image (stock kernel mechanisms
# only; no host modifications — the container is the isolation boundary).
# Work area and results live under /mnt/disk/tmp/deltabox-sim (host tmp
# policy: all temp under /mnt/disk/tmp).
#
# Budgets (frozen 2026-08-06 from warmup evidence on this host; stamped
# miscalibrations are corrected pre-counted-runs only):
#   G1 switch p50 <= 20 ms at depth <= 64   (D1-raw remount; the paper's
#                                            kernel ioctl cites 1.66 ms
#                                            separately, never blended)
#   G2 fast-restore p50 <= 40 ms            (kill + fs switch || template
#                                            fork + register, ~90 MB RSS)
#   G2 async-warm absorbs >= 30% of CoW faults in a 300 ms idle window
#   criu arms skip loudly when criu is unavailable in the image.
#
# Usage: gate13-deltabox-sim.sh [run-count]   (default 3 counted runs)

set -u
RUNS="${1:-3}"
IMAGE=deltabox-sim:questing
CTX=/mnt/disk/tmp/deltabox-sim
BUILD=/mnt/disk/tmp/dbsim-build
REPO="$(cd "$(dirname "$0")/.." && pwd)"

export DBSIM_BUDGET_G1_SWITCH_P50_US=20000
export DBSIM_BUDGET_G2_FAST_P50_US=40000
export DBSIM_BUDGET_G2_WARM_ABSORB=0.3

# ---- build context (debs are host-fetched, never committed) -------------
if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    echo "[gate13] building $IMAGE"
    test -d "$BUILD/debs" || { echo "[gate13] FAIL: $BUILD/debs missing (deb closure fetch needed)"; exit 2; }
    mkdir -p "$BUILD/py"
    cp "$REPO"/baselines/deltabox-sim/*.py "$BUILD/py/"
    cp "$REPO"/baselines/deltabox-sim/Dockerfile "$BUILD/"
    docker build -q -t "$IMAGE" "$BUILD" >/dev/null || { echo "[gate13] FAIL: image build"; exit 2; }
fi

NCPU=$(nproc)
WARM_CPU=$((NCPU > 2 ? NCPU - 1 : 0))
mkdir -p "$CTX"

pass=0
for r in $(seq 1 "$RUNS"); do
    echo "[gate13] run $r/$RUNS"
    docker run --rm --privileged --entrypoint sh -v "$CTX:/ctx" "$IMAGE" -c \
        "rm -rf /ctx/work-$r /ctx/run-$r; mkdir -p /ctx/work-$r /ctx/run-$r"
    docker run --rm --privileged \
        -e DBSIM_BUDGET_G1_SWITCH_P50_US \
        -e DBSIM_BUDGET_G2_FAST_P50_US \
        -e DBSIM_BUDGET_G2_WARM_ABSORB \
        -v "$CTX:/ctx" \
        "$IMAGE" all --root /ctx/work-$r/inst --out /ctx/run-$r \
        --warm-cpu "$WARM_CPU" \
        > "$CTX/run-$r-gate.log" 2>&1
    rc=$?
    tail -5 "$CTX/run-$r-gate.log"
    if [ $rc -eq 0 ]; then
        pass=$((pass + 1))
        docker run --rm --privileged --entrypoint sh -v "$CTX:/ctx" "$IMAGE" -c \
            "rm -rf /ctx/work-$r" 2>/dev/null || true
    else
        echo "[gate13] run $r FAILED — work dir preserved at $CTX/work-$r"
    fi
done

echo "[gate13] $pass/$RUNS counted runs passed"
[ "$pass" = "$RUNS" ] && echo "GATE13 PASS" || { echo "GATE13 FAIL"; exit 1; }

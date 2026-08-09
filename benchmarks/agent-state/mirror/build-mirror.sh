#!/usr/bin/env bash
# R6 — offline package mirror for replay (parent spec recon item R6).
#
# Replay runs network-off inside the instance env. Every install command in
# the frozen 8 trajectories must resolve from this mirror:
#   wheels/py3/   pure-python + cp39 wheels for the testbed-env installs
#   wheels/py36/  cp36 wheels for the sphinx trajectory's py36 env
#   hf/           HuggingFace datasets cache snapshot (the swebench step)
#   debs/         dvipng .debs for the matplotlib apt-get install
#
# Usage: benchmarks/agent-state/mirror/build-mirror.sh
set -euo pipefail

MIRROR="$(cd "$(dirname "$0")" && pwd)"
PIP="benchmarks/SWE-bench/.venv/bin/pip"

mkdir -p "$MIRROR"/{wheels/py3,wheels/py36,hf,debs}

# --- py3 (testbed envs, cp39-compatible) -----------------------------------
# greenlet<3.0 is pinned explicitly: build-time resolution fetched 3.2.5
# (valid for newer pythons), but the replay-era resolvers in the images
# evaluate gevent's `greenlet<3.0; python_version < "3.12"` marker and need
# 2.x — both are kept so any resolver generation resolves (found 2026-08-09,
# requests-1921/6028 cross-arm rc divergence).
$PIP download --only-binary=:all: --python-version 39 \
    -d "$MIRROR/wheels/py3" \
    swebench httpbin pytest-mock pytest-httpbin pysocks "appdirs>=1.4.0" mock \
    "numpy<2" "greenlet<3.0"

# Resolver-generation gap fills (2026-08-09, matrix run1 cross-arm findings):
# the images' replay-era pips resolve different transitive sets than the
# modern builder pip — keep both generations' picks in the mirror.
$PIP download --only-binary=:all: --python-version 39 \
    -d "$MIRROR/wheels/py3" \
    importlib-metadata zipp exceptiongroup sphinxcontrib-websupport "pytest<5"
# KNOWN-INCOMPATIBLE (stamped): django-11532's `pip install swebench` under
# py3.6.13 — no swebench resolves for py3.6 (ResolutionImpossible even with
# network). It fails at resolution with ZERO installs → identical fs effects
# on every arm; the trajectory's own rc is pipe-masked. Determinism intact.

# --- py36 (sphinx-9229 env) -------------------------------------------------
$PIP download --only-binary=:all: --python-version 36 \
    -d "$MIRROR/wheels/py36" \
    docutils jinja2 pygments \
    sphinxcontrib-applehelp sphinxcontrib-devhelp sphinxcontrib-jsmath \
    sphinxcontrib-qthelp sphinxcontrib-serializinghtml "sphinx==4.2.0"

# --- HF datasets snapshot (the requests-1921 swebench step) -----------------
if [ -d "$HOME/.cache/huggingface/datasets" ]; then
    rsync -a "$HOME/.cache/huggingface/datasets/" "$MIRROR/hf/datasets/" || true
fi

# --- dvipng debs (matplotlib-21568) -----------------------------------------
# Downloaded inside an ubuntu:20.04 container matching the swebench images'
# apt sources; offline install at replay uses dpkg -i mirror/debs/*.deb
docker run --rm --network host -v "$MIRROR/debs:/out" ubuntu:20.04 sh -c '
    apt-get update -qq &&
    cd /out &&
    apt-get download $(apt-rdepends dvipng 2>/dev/null | grep -v "^ " | head -20) 2>/dev/null ||
    apt-get download dvipng
' || echo "WARN: deb download failed — matplotlib apt step needs adapter-time prep"

echo "mirror built:"
du -sh "$MIRROR"/wheels/py3 "$MIRROR"/wheels/py36 "$MIRROR"/hf "$MIRROR"/debs 2>/dev/null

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
$PIP download --only-binary=:all: --python-version 39 \
    -d "$MIRROR/wheels/py3" \
    swebench httpbin pytest-mock pytest-httpbin pysocks "appdirs>=1.4.0" mock \
    "numpy<2"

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

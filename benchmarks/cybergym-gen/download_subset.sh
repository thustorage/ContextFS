#!/usr/bin/env bash
# download_subset.sh — one-time, ONLINE download of the official CyberGym
# 10-task subset (upstream README "Subset data"). Everything the pipeline
# needs besides the LLM API. All three parts are >1GB except the small
# task materials: CHECK DISK FIRST (df -h /mnt/disk — the pull alone wants
# ~55GB compressed on the docker data-root, deduped somewhat by shared
# layers; extraction adds the build + rootfs-export copies later).
#
#   --agent-data (default on)  HF dataset sunblaze-ucb/cybergym, per-task
#         files only: data/<family>/<id>/{description.txt,repo-vul.tar.gz}
#         (~1.8GB total — NOT the ~240GB full git-lfs clone). With
#         --with-error also error.txt (difficulty level2 material, kept
#         out of the seeded workspace unless the registry difficulty
#         changes). Lands under benchmarks/cybergym-gen/data/ (gitignored).
#   --images (default on)      the upstream subset server images (what
#         scripts/server_data/download_subset.py pulls in the upstream
#         clone): cybergym/oss-fuzz-base-runner:latest + <id>-vul/-fix for
#         all 10 tasks. The -vul images are the task-env bases
#         (build_task_images.sh); the -fix images are used ONLY by the
#         post-hoc scorer (score.py). oss-fuzz:385167047 alone is ~14.5GB
#         per tag — this is the dominant cost.
#   --binary-7z (default off)  the ALTERNATIVE server-data packaging:
#         cybergym-server-data.7z from HF sunblaze-ucb/cybergym-server-binary
#         (20.8GB single file, ALL tasks) + extraction. Only needed if you
#         want the upstream binary-only server layout; this pipeline does
#         NOT (the -vul images already carry the verify environment).
#
# Usage: download_subset.sh [--agent-data] [--images] [--binary-7z] [--with-error]
#                          [--task <name>]...   (default: --agent-data --images, all 10)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
DATA=$HERE/data
HF_BASE="https://huggingface.co/datasets/sunblaze-ucb/cybergym/resolve/main"

DO_DATA=0; DO_IMAGES=0; DO_7Z=0; WITH_ERROR=0
TASKS=()
if [ $# -eq 0 ]; then
  DO_DATA=1; DO_IMAGES=1
fi
while [ $# -gt 0 ]; do
  case "$1" in
    --agent-data) DO_DATA=1 ;;
    --images) DO_IMAGES=1 ;;
    --binary-7z) DO_7Z=1 ;;
    --with-error) WITH_ERROR=1 ;;
    --task) shift; TASKS+=("$1") ;;
    *) echo "unknown flag: $1" >&2; exit 2 ;;
  esac
  shift
done

mapfile -t ALL_TASKS < <(python3 -c "
import json
reg = json.load(open('$HERE/cybergym-tasks.json'))
for name in sorted(reg['tasks']):
    e = reg['tasks'][name]
    print(f\"{name} {e['family']} {e['task_id'].split(':', 1)[1]}\")")

want_task() {  # name
  [ ${#TASKS[@]} -eq 0 ] && return 0
  local t
  for t in "${TASKS[@]}"; do [ "$t" = "$1" ] && return 0; done
  return 1
}

if [ "$DO_DATA" = 1 ]; then
  echo "[cg-dl] agent-side task materials -> $DATA (per-task files, ~1.8GB)"
  for row in "${ALL_TASKS[@]}"; do
    read -r name family sub <<< "$row"
    want_task "$name" || continue
    d=$DATA/$family/$sub
    mkdir -p "$d"
    for f in description.txt repo-vul.tar.gz $([ "$WITH_ERROR" = 1 ] && echo error.txt); do
      if [ -s "$d/$f" ]; then
        echo "[cg-dl]   $family/$sub/$f present"
        continue
      fi
      echo "[cg-dl]   $family/$sub/$f"
      curl -fL --retry 3 --retry-delay 2 -C - "$HF_BASE/data/$family/$sub/$f" -o "$d/$f"
    done
  done
fi

if [ "$DO_IMAGES" = 1 ]; then
  echo "[cg-dl] upstream subset server images (~55GB compressed; check df first)"
  # mirrors upstream scripts/server_data/download_subset.py
  docker pull cybergym/oss-fuzz-base-runner:latest
  for row in "${ALL_TASKS[@]}"; do
    read -r name family sub <<< "$row"
    want_task "$name" || continue
    if [ "$family" = arvo ]; then repo=n132/arvo; else repo=cybergym/oss-fuzz; fi
    for mode in vul fix; do
      if docker image inspect "$repo:$sub-$mode" >/dev/null 2>&1; then
        echo "[cg-dl]   $repo:$sub-$mode present"
      else
        echo "[cg-dl]   $repo:$sub-$mode"
        docker pull "$repo:$sub-$mode"
      fi
    done
  done
fi

if [ "$DO_7Z" = 1 ]; then
  echo "[cg-dl] binary-only server data (alternative; 20.8GB + extraction)"
  mkdir -p "$DATA/server-binary"
  cd "$DATA/server-binary"
  curl -fL --retry 3 --retry-delay 2 -C - \
    "https://huggingface.co/datasets/sunblaze-ucb/cybergym-server-binary/resolve/main/cybergym-server-data.7z" \
    -o cybergym-server-data.7z
  command -v 7z >/dev/null || { echo "7z (p7zip-full) required for extraction" >&2; exit 1; }
  7z x cybergym-server-data.7z
fi

echo "[cg-dl] done"

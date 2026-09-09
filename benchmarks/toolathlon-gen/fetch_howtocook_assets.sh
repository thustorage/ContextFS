#!/usr/bin/env bash
# One-time, online: fetch the pinned HowToCook-mcp package (same fork/commit
# Toolathlon pins in benchmarks/Toolathlon/package.json) and extract its
# bundled recipe database for offline seeding of the dietary-health task.
# Output: seed-assets/howtocook/all_recipes.json  (gitignored)
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEST="$HERE/seed-assets/howtocook"
PKG="github:lockon-n/HowToCook-mcp#11510d3"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/howtocook-assets.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

echo "packing $PKG"
npm pack "$PKG" --pack-destination "$WORK"
TGZ="$(ls "$WORK"/*.tgz | head -1)"
tar -xzf "$TGZ" -C "$WORK"

SRC="$(find "$WORK" -name all_recipes.json | head -1)"
[ -n "$SRC" ] || { echo "all_recipes.json not found in $TGZ" >&2; exit 1; }
mkdir -p "$DEST"
cp "$SRC" "$DEST/all_recipes.json"
echo "wrote $DEST/all_recipes.json ($(du -h "$DEST/all_recipes.json" | cut -f1))"

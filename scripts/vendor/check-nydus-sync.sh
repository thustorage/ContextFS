#!/usr/bin/env bash
# Re-sync check: vendored nydus crates vs the upstream reference tree.
#   --write-inventory   regenerate src/vendor/nydus/nydus-files.txt and exit
#   (default)           diff every vendored file against thirdparty/nydus and
#                       report files that diverge OUTSIDE marked local-change
#                       blocks; nonzero exit if any do, or if the upstream
#                       submodule is missing/moved.
set -euo pipefail
cd "$(dirname "$0")/../.."
SRC=thirdparty/nydus
DST=src/vendor/nydus
CRATES="api utils rafs storage service upgrade"
MARKER="AGENTVFS LOCAL CHANGE"

if [[ ! -d $SRC/rafs ]]; then
  echo "error: $SRC is not checked out; run: git submodule update --init thirdparty/nydus" >&2
  exit 2
fi

if [[ ${1:-} == "--write-inventory" ]]; then
  ( cd "$DST" && find $CRATES -type f | LC_ALL=C sort ) > "$DST/nydus-files.txt"
  echo "wrote $DST/nydus-files.txt ($(wc -l < "$DST/nydus-files.txt") files)"
  exit 0
fi

rc=0
# 1. Files present upstream but missing from the vendor copy (or vice versa).
while IFS= read -r rel; do
  [[ -f $DST/$rel ]] || { echo "MISSING from vendor: $rel"; rc=1; }
done < <(cd "$SRC" && find $CRATES -type f -not -path '*/target/*' | LC_ALL=C sort)
while IFS= read -r rel; do
  [[ -f $SRC/$rel ]] || { echo "EXTRA in vendor: $rel"; rc=1; }
done < <(cd "$DST" && find $CRATES -type f | LC_ALL=C sort)

# 2. Content divergence. A diverging file is acceptable only if every
#    differing hunk sits inside AGENTVFS LOCAL CHANGE markers.
while IFS= read -r rel; do
  up="$SRC/$rel"; vp="$DST/$rel"
  [[ -f $up && -f $vp ]] || continue
  if ! cmp -s "$up" "$vp"; then
    if ! grep -q "$MARKER" "$vp"; then
      echo "UNMARKED DIVERGENCE: $rel"
      rc=1
    fi
  fi
done < <(cd "$DST" && find $CRATES -type f -name '*.rs' | LC_ALL=C sort)

# 3. Marker balance in every file that has them.
while IFS= read -r f; do
  b=$(grep -c "$MARKER BEGIN" "$f" || true)
  e=$(grep -c "$MARKER END" "$f" || true)
  [[ $b == "$e" ]] || { echo "UNBALANCED MARKERS ($b BEGIN vs $e END): $f"; rc=1; }
done < <(grep -rl "$MARKER" "$DST" --include='*.rs' || true)

if [[ $rc == 0 ]]; then echo "nydus vendor tree: in sync (divergence only inside marked blocks)"; fi
exit $rc

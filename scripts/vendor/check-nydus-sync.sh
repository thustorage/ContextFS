#!/usr/bin/env bash
# Re-sync check: vendored nydus crates vs the pinned upstream reference tree.
#   --write-inventory   regenerate src/vendor/nydus/nydus-files.txt and exit
#   --self-test         exercise the marked-divergence validator and exit
#   (default)           compare every inventoried file and reject any change
#                       outside balanced AGENTVFS LOCAL CHANGE blocks.
set -euo pipefail
cd "$(dirname "$0")/../.."

SRC=thirdparty/nydus
DST=src/vendor/nydus
INVENTORY=$DST/nydus-files.txt
PINNED_COMMIT=e3190057422fee17f594bb3a5c10741b45dac6ce
TESTS_LINK_TARGET=../../../thirdparty/nydus/tests
CRATES=(api utils rafs storage service upgrade nydusd)
UPSTREAM_CRATES=(api utils rafs storage service upgrade)
ROOT_FILES=(LICENSE-APACHE LICENSE-BSD-3-Clause)

# Vendor-relative -> upstream-relative path mapping for vendored files whose
# upstream home is not the same relative path. The nydusd package copies its
# sources from the upstream root package: the bin sources plus the root
# lib.rs/logger.rs/signal.rs facade they import as `nydus::`, and build.rs.
declare -A UPSTREAM_PATH_OVERRIDE=(
  [nydusd/src/main.rs]=src/bin/nydusd/main.rs
  [nydusd/src/virtiofs.rs]=src/bin/nydusd/virtiofs.rs
  [nydusd/src/api_server_glue.rs]=src/bin/nydusd/api_server_glue.rs
  [nydusd/src/lib.rs]=src/lib.rs
  [nydusd/src/logger.rs]=src/logger.rs
  [nydusd/src/signal.rs]=src/signal.rs
  [nydusd/build.rs]=build.rs
)
# Vendored files with no upstream counterpart (original files written for the
# vendored tree): tracked in the inventory but exempt from divergence
# comparison. nydusd/Cargo.toml is a new, trimmed-down manifest (upstream's
# root Cargo.toml also covers nydusctl/nydus-image/builder).
NO_UPSTREAM_COUNTERPART=(nydusd/Cargo.toml)

write_expected_inventory() {
  (
    cd "$SRC"
    find -L "${UPSTREAM_CRATES[@]}" -type f -not -path '*/target/*'
    printf '%s\n' "${ROOT_FILES[@]}"
    printf '%s\n' "${!UPSTREAM_PATH_OVERRIDE[@]}"
    printf '%s\n' "${NO_UPSTREAM_COUNTERPART[@]}"
  ) | LC_ALL=C sort -u
}

write_vendor_inventory() {
  (
    cd "$DST"
    find "${CRATES[@]}" -type f
    for rel in "${ROOT_FILES[@]}"; do
      [[ -f $rel ]] && printf '%s\n' "$rel"
    done
  ) | LC_ALL=C sort -u
}

# Return success when vendor_path differs from upstream_path only by replacing
# zero or more contiguous upstream regions with balanced local-change blocks.
# Consequently every byte outside those blocks must still occur verbatim and
# in the same order as the pinned upstream file. The marker comment prefix is
# `//` everywhere except TOML manifests, where it is `#`.
check_marked_divergence() {
  local upstream_path=$1
  local vendor_path=$2
  local rel=$3
  local prefix=//
  [[ $rel == *.toml ]] && prefix='#'

  python3 - "$upstream_path" "$vendor_path" "$rel" "$prefix" <<'PY'
import pathlib
import sys

upstream_path, vendor_path, rel, prefix = sys.argv[1:]
upstream = pathlib.Path(upstream_path).read_bytes()
vendor = pathlib.Path(vendor_path).read_bytes()

if upstream == vendor:
    raise SystemExit(0)

begin = f"{prefix} === AGENTVFS LOCAL CHANGE BEGIN:".encode()
end = f"{prefix} === AGENTVFS LOCAL CHANGE END ===".encode()
segments = []
outside = bytearray()
inside = False

for lineno, line in enumerate(vendor.splitlines(keepends=True), 1):
    stripped = line.lstrip()
    is_begin = stripped.startswith(begin)
    is_end = stripped.rstrip(b"\r\n") == end

    if is_begin:
        if inside:
            print(f"NESTED LOCAL CHANGE MARKER: {rel}:{lineno}", file=sys.stderr)
            raise SystemExit(1)
        segments.append(bytes(outside))
        outside.clear()
        inside = True
    elif is_end:
        if not inside:
            print(f"UNMATCHED LOCAL CHANGE END: {rel}:{lineno}", file=sys.stderr)
            raise SystemExit(1)
        inside = False
    elif not inside:
        outside.extend(line)

if inside:
    print(f"UNTERMINATED LOCAL CHANGE BLOCK: {rel}", file=sys.stderr)
    raise SystemExit(1)

segments.append(bytes(outside))
if len(segments) == 1:
    print(f"UNMARKED DIVERGENCE: {rel}", file=sys.stderr)
    raise SystemExit(1)

# The bytes outside each block must partition the upstream file in order. The
# skipped upstream regions are exactly what the corresponding marked blocks
# replace (an empty skipped region represents a marked insertion).
first = segments[0]
last = segments[-1]
if not upstream.startswith(first) or not upstream.endswith(last):
    print(f"DIVERGENCE OUTSIDE LOCAL CHANGE BLOCK: {rel}", file=sys.stderr)
    raise SystemExit(1)

position = len(first)
last_start = len(upstream) - len(last)
for segment in segments[1:-1]:
    found = upstream.find(segment, position, last_start + 1)
    if found < 0:
        print(f"DIVERGENCE OUTSIDE LOCAL CHANGE BLOCK: {rel}", file=sys.stderr)
        raise SystemExit(1)
    position = found + len(segment)

if position > last_start:
    print(f"DIVERGENCE OUTSIDE LOCAL CHANGE BLOCK: {rel}", file=sys.stderr)
    raise SystemExit(1)
PY
}

run_self_test() {
  local test_dir
  test_dir=$(mktemp -d)
  trap 'rm -rf "$test_dir"' RETURN

  printf 'alpha\nbeta\nomega\n' > "$test_dir/upstream"
  cp "$test_dir/upstream" "$test_dir/vendor"
  check_marked_divergence "$test_dir/upstream" "$test_dir/vendor" exact

  printf '%s\n' \
    alpha \
    '// === AGENTVFS LOCAL CHANGE BEGIN: test replacement ===' \
    local-beta \
    '// === AGENTVFS LOCAL CHANGE END ===' \
    omega > "$test_dir/vendor"
  check_marked_divergence "$test_dir/upstream" "$test_dir/vendor" marked

  printf 'alpha\nchanged\nomega\n' > "$test_dir/vendor"
  if check_marked_divergence "$test_dir/upstream" "$test_dir/vendor" unmarked >/dev/null 2>&1; then
    echo "self-test: unmarked divergence was accepted" >&2
    return 1
  fi

  printf '%s\n' \
    alpha \
    '// === AGENTVFS LOCAL CHANGE BEGIN: valid block ===' \
    local-beta \
    '// === AGENTVFS LOCAL CHANGE END ===' \
    changed-outside > "$test_dir/vendor"
  if check_marked_divergence "$test_dir/upstream" "$test_dir/vendor" outside >/dev/null 2>&1; then
    echo "self-test: divergence outside a marked block was accepted" >&2
    return 1
  fi

  printf '%s\n' \
    alpha \
    '// === AGENTVFS LOCAL CHANGE BEGIN: missing end ===' \
    local-beta > "$test_dir/vendor"
  if check_marked_divergence "$test_dir/upstream" "$test_dir/vendor" unbalanced >/dev/null 2>&1; then
    echo "self-test: unbalanced markers were accepted" >&2
    return 1
  fi

  echo "nydus vendor sync checker self-test: ok"
}

case ${1:-} in
  --self-test)
    run_self_test
    exit 0
    ;;
  ""|--write-inventory)
    ;;
  *)
    echo "usage: $0 [--write-inventory|--self-test]" >&2
    exit 2
    ;;
esac

if [[ ! -d $SRC/rafs ]]; then
  echo "error: $SRC is not checked out; run: git submodule update --init thirdparty/nydus" >&2
  exit 2
fi

actual_commit=$(git -C "$SRC" rev-parse HEAD)
if [[ $actual_commit != "$PINNED_COMMIT" ]]; then
  echo "error: $SRC is at $actual_commit, expected $PINNED_COMMIT" >&2
  exit 2
fi

if [[ ${1:-} == "--write-inventory" ]]; then
  tmp_inventory=$(mktemp "$DST/.nydus-files.XXXXXX")
  write_expected_inventory > "$tmp_inventory"
  mv "$tmp_inventory" "$INVENTORY"
  echo "wrote $INVENTORY ($(wc -l < "$INVENTORY") files)"
  exit 0
fi

rc=0
tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir"' EXIT
expected_inventory=$tmp_dir/expected-files.txt
vendor_inventory=$tmp_dir/vendor-files.txt
write_expected_inventory > "$expected_inventory"
write_vendor_inventory > "$vendor_inventory"

if [[ ! -f $INVENTORY ]] || ! cmp -s "$expected_inventory" "$INVENTORY"; then
  echo "STALE INVENTORY: $INVENTORY (regenerate with --write-inventory)"
  if [[ -f $INVENTORY ]]; then
    diff -u "$INVENTORY" "$expected_inventory" || true
  fi
  rc=1
fi

if ! cmp -s "$expected_inventory" "$vendor_inventory"; then
  echo "VENDOR FILE SET MISMATCH:"
  diff -u "$expected_inventory" "$vendor_inventory" || true
  rc=1
fi

while IFS= read -r link; do
  echo "UNEXPECTED SYMLINK: $link"
  rc=1
done < <(cd "$DST" && find "${CRATES[@]}" -type l | LC_ALL=C sort)
for rel in "${ROOT_FILES[@]}"; do
  if [[ -L $DST/$rel ]]; then
    echo "UNEXPECTED SYMLINK: $rel"
    rc=1
  fi
done

if [[ ! -L $DST/tests ]]; then
  echo "MISSING TEST FIXTURE LINK: $DST/tests"
  rc=1
elif [[ $(readlink "$DST/tests") != "$TESTS_LINK_TARGET" ]]; then
  echo "WRONG TEST FIXTURE LINK: $DST/tests -> $(readlink "$DST/tests")"
  echo "expected: $TESTS_LINK_TARGET"
  rc=1
fi

while IFS= read -r rel; do
  skip=0
  for f in "${NO_UPSTREAM_COUNTERPART[@]}"; do
    [[ $rel == "$f" ]] && skip=1
  done
  [[ $skip = 1 ]] && continue
  upstream_path=$SRC/${UPSTREAM_PATH_OVERRIDE[$rel]:-$rel}
  vendor_path=$DST/$rel
  if [[ ! -f $upstream_path || ! -f $vendor_path ]]; then
    continue
  fi
  if ! check_marked_divergence "$upstream_path" "$vendor_path" "$rel"; then
    rc=1
  fi
done < "$expected_inventory"

if [[ $rc == 0 ]]; then
  echo "nydus vendor tree: in sync (all divergence confined to marked blocks)"
fi
exit $rc

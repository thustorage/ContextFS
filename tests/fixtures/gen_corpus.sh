#!/usr/bin/env bash
# Conformance corpus (spec: checked in as a generator, not binary blobs).
# Usage: gen_corpus.sh <outdir>
#
# Fixtures that cannot be directories — a 65535-byte name crossing the
# name_len_u16 boundary, a ZERO_HASH blob entry — live in the Task 9 unit
# tests because no filesystem can represent them; this script generates only
# what the filesystem can express.
set -euo pipefail
OUT=$1
rm -rf "$OUT"; mkdir -p "$OUT"

mkdir -p "$OUT/c01_empty"
mkdir -p "$OUT/c02_single"; echo 'one file' > "$OUT/c02_single/file.txt"
mkdir -p "$OUT/c03_nested/a/b/c"; echo deep > "$OUT/c03_nested/a/b/c/deep.txt"; echo mid > "$OUT/c03_nested/a/mid.txt"
mkdir -p "$OUT/c04_symlink"; echo target > "$OUT/c04_symlink/real.txt"; ln -s real.txt "$OUT/c04_symlink/link.txt"; ln -s /nonexistent "$OUT/c04_symlink/dangling"
mkdir -p "$OUT/c05_utf8"; echo u1 > "$OUT/c05_utf8/Ünïcodé.txt"; echo u2 > "$OUT/c05_utf8/日本語.md"; echo u3 > "$OUT/c05_utf8/emoji-🦀.bin"
# names whose byte order differs from locale collation (en_US would order
# case-insensitively/differently; byte order: 0 < A < Z < _ < a < z)
mkdir -p "$OUT/c06_sort"
for n in 0 A Z _ a z Ab aB "a b" "a-b" "a.b"; do echo x > "$OUT/c06_sort/$n"; done
mkdir -p "$OUT/c07_10k"
for i in $(seq 1 10000); do : > "$OUT/c07_10k/f$i"; done
mkdir -p "$OUT/c08_modes"
echo x > "$OUT/c08_modes/plain";    chmod 644  "$OUT/c08_modes/plain"
echo x > "$OUT/c08_modes/exec";     chmod 755  "$OUT/c08_modes/exec"
echo x > "$OUT/c08_modes/setuid";   chmod 4755 "$OUT/c08_modes/setuid"
echo x > "$OUT/c08_modes/private";  chmod 600  "$OUT/c08_modes/private"
mkdir    "$OUT/c08_modes/dir";      chmod 700  "$OUT/c08_modes/dir"
# non-UTF-8 filename (legal on Linux; both implementations must cope)
mkdir -p "$OUT/c09_nonutf8"
python3 - "$OUT/c09_nonutf8" <<'EOF'
import os, sys
d = os.fsencode(sys.argv[1])
with open(d + b"/raw-\xff\xfe-name", "wb") as f: f.write(b"non-utf8\n")
EOF
# mutation ops applied after ingest, exercising tombstones/renames on both sides
cat > "$OUT/ops1.txt" <<'EOF'
write /newfile.txt added-by-ops
remove /real.txt
rename /link.txt /renamed-link.txt
EOF
echo "corpus written to $OUT"

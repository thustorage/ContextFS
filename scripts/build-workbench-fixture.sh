#!/usr/bin/env bash
# Phase 4 workbench fixture (spec: docs/superpowers/specs/2026-07-29-agentvfs-phase4-durability-design.md,
# section "The mutation ladder" preamble): extend the gate2 ubuntu:24.04
# rootfs tree with host-built STATIC binaries and repack the RAFS image as
# $OUT/boot-workbench.rafs. No guest network, no root; fully reproducible:
# every artifact is rebuilt from source when absent/stale, and versions are
# recorded in $OUT/workbench/VERSIONS.
#
# Produced:
#   rootfs extensions (baked into boot-workbench.rafs):
#     /usr/local/bin/sqlite3      static sqlite3 shell from the official
#                                 amalgamation (sqlite.org, version recorded)
#     /usr/local/bin/mini_build   static "mini-build" probe (compile-shaped
#                                 many-file write/read mix; rung 4)
#     /usr/local/bin/exec_probe   static exec probe v1 (rung 2 overwrites it
#                                 in-guest with v2 and re-runs)
#     /usr/local/bin/wfile        static write+fsync probe (prints FSYNC_ACK;
#                                 the durability matrix's "acknowledged guest
#                                 fsync" primitive)
#   $OUT/workbench/ (host-side + initramfs inputs):
#     bin/exec_probe_v2, bin/wfile     copied into the initramfs /bench dir
#     bench.tar                        ~1,000-file archive with hardlinks,
#                                      symlinks and a fifo (rung 3)
#     rung5.sql                        sqlite ladder script (10k rows)
#     VERSIONS                         fixture version record
#
# The RAFS rebuild also refreshes $OUT/boot.rafs (same tree) so a gate2 rerun
# keeps matching its host-side listing.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
SQLITE_AMALG=${SQLITE_AMALG:-sqlite-amalgamation-3530400}
SQLITE_URL=${SQLITE_URL:-https://sqlite.org/2026/$SQLITE_AMALG.zip}
BENCH_FILES=${BENCH_FILES:-1000}
mkdir -p "$WORK"/{bin,src}

log() { printf '\n=== %s\n' "$*" >&2; }

# --- 0. base tree (same recipe as gate2) -------------------------------------
if [[ ! -d $OUT/rootfs/usr ]]; then
  log "building rootfs from ubuntu:24.04"
  docker export "$(docker create --rm ubuntu:24.04 true)" > "$OUT/rootfs.tar"
  mkdir -p "$OUT/rootfs"
  tar -C "$OUT/rootfs" --xattrs --xattrs-include='*' -xf "$OUT/rootfs.tar"
fi

# --- 1. static probes ----------------------------------------------------------
# Rebuilt only when absent: the sources are heredocs pinned in this script, so
# the binaries are deterministic per script revision (fixture-drift risk 4 in
# the spec: rebuild when absent, record versions).
if [[ ! -x $WORK/bin/exec_probe_v1 ]]; then
  log "building exec_probe v1/v2"
  for v in 1 2; do
    printf '#include <stdio.h>\nint main(void){puts("EXEC_PROBE_V%d");return 0;}\n' "$v" \
      > "$WORK/src/exec_probe_v$v.c"
    gcc -static -O2 -o "$WORK/bin/exec_probe_v$v" "$WORK/src/exec_probe_v$v.c"
  done
fi

if [[ ! -x $WORK/bin/wfile ]]; then
  log "building wfile (write+fsync ack probe)"
  cat > "$WORK/src/wfile.c" <<'C'
/* wfile <path> <payload>: O_CREAT|O_TRUNC write, fsync, close, then print
 * FSYNC_ACK <path> <size>. The durability matrix treats the ack line as the
 * guest-visible "fsync acknowledged" boundary (Tier 2). */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 3) { fprintf(stderr, "usage: wfile <path> <payload>\n"); return 2; }
    int fd = open(argv[1], O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { perror("open"); return 1; }
    size_t n = strlen(argv[2]);
    ssize_t w = write(fd, argv[2], n);
    if (w != (ssize_t)n) { perror("write"); return 1; }
    if (fsync(fd) < 0) { perror("fsync"); return 1; }
    if (close(fd) < 0) { perror("close"); return 1; }
    printf("FSYNC_ACK %s %zd\n", argv[1], w);
    return 0;
}
C
  gcc -static -O2 -o "$WORK/bin/wfile" "$WORK/src/wfile.c"
fi

if [[ ! -x $WORK/bin/mini_build ]]; then
  log "building mini_build (compile-shaped many-file mix)"
  cat > "$WORK/src/mini_build.c" <<'C'
/* mini_build <dir> <n>: compile-shaped many-file I/O probe.
 *  1. "emit"    n deterministic 4 KiB sources  <dir>/src/f%04d.c
 *  2. "compile" read each .c, transform, write <dir>/obj/f%04d.o
 *  3. "link"    concat all .o with 16-byte headers into <dir>/out.a
 *  4. "verify"  re-read out.a, FNV-1a checksum
 * Deterministic: out.a size is exactly n*(16+4096) and the checksum depends
 * only on n, so the host can assert the committed tree's size. Prints
 * MINI_BUILD_OK files=<n> bytes=<out.a size> csum=<fnv64 hex>. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <sys/stat.h>

#define SRCSZ 4096

static void fill_src(unsigned char *buf, int i) {
    /* deterministic pattern derived from i only */
    unsigned x = (unsigned)i * 2654435761u + 1u;
    for (int k = 0; k < SRCSZ; k++) {
        x = x * 1664525u + 1013904223u;
        buf[k] = (unsigned char)(x >> 24);
    }
}

int main(int argc, char **argv) {
    if (argc != 3) { fprintf(stderr, "usage: mini_build <dir> <n>\n"); return 2; }
    const char *dir = argv[1];
    int n = atoi(argv[2]);
    if (n <= 0) return 2;
    char p[4096];
    unsigned char buf[SRCSZ];

    snprintf(p, sizeof(p), "%s/src", dir);  mkdir(p, 0755);
    snprintf(p, sizeof(p), "%s/obj", dir);  mkdir(p, 0755);

    for (int i = 0; i < n; i++) {                    /* emit */
        snprintf(p, sizeof(p), "%s/src/f%04d.c", dir, i);
        FILE *f = fopen(p, "wb");
        if (!f) { perror("emit"); return 1; }
        fill_src(buf, i);
        if (fwrite(buf, 1, SRCSZ, f) != SRCSZ || fclose(f) != 0) { perror("emit"); return 1; }
    }
    for (int i = 0; i < n; i++) {                    /* compile */
        snprintf(p, sizeof(p), "%s/src/f%04d.c", dir, i);
        FILE *f = fopen(p, "rb");
        if (!f || fread(buf, 1, SRCSZ, f) != SRCSZ || fclose(f) != 0) { perror("compile"); return 1; }
        for (int k = 0; k < SRCSZ; k++) buf[k] ^= (unsigned char)(i * 31 + k);
        snprintf(p, sizeof(p), "%s/obj/f%04d.o", dir, i);
        f = fopen(p, "wb");
        if (!f || fwrite(buf, 1, SRCSZ, f) != SRCSZ || fclose(f) != 0) { perror("compile"); return 1; }
    }
    snprintf(p, sizeof(p), "%s/out.a", dir);         /* link */
    FILE *out = fopen(p, "wb");
    if (!out) { perror("link"); return 1; }
    for (int i = 0; i < n; i++) {
        char hdr[16];
        snprintf(hdr, sizeof(hdr), "OBJ%04d:%8d", i, SRCSZ);
        if (fwrite(hdr, 1, 16, out) != 16) { perror("link"); return 1; }
        snprintf(p, sizeof(p), "%s/obj/f%04d.o", dir, i);
        FILE *f = fopen(p, "rb");
        if (!f || fread(buf, 1, SRCSZ, f) != SRCSZ || fclose(f) != 0) { perror("link"); return 1; }
        if (fwrite(buf, 1, SRCSZ, out) != SRCSZ) { perror("link"); return 1; }
        snprintf(p, sizeof(p), "%s/out.a", dir);
    }
    if (fclose(out) != 0) { perror("link"); return 1; }
    uint64_t csum = 1469598103934665603ULL;          /* verify */
    snprintf(p, sizeof(p), "%s/out.a", dir);
    FILE *f = fopen(p, "rb");
    if (!f) { perror("verify"); return 1; }
    size_t r; unsigned long long bytes = 0;
    while ((r = fread(buf, 1, SRCSZ, f)) > 0) {
        bytes += r;
        for (size_t k = 0; k < r; k++) { csum ^= buf[k]; csum *= 1099511628211ULL; }
    }
    fclose(f);
    if ((long long)bytes != (long long)n * (16 + SRCSZ)) { fprintf(stderr, "MINI_BUILD_BADSIZE\n"); return 1; }
    printf("MINI_BUILD_OK files=%d bytes=%llu csum=%016llx\n", n, bytes, (unsigned long long)csum);
    return 0;
}
C
  gcc -static -O2 -o "$WORK/bin/mini_build" "$WORK/src/mini_build.c"
fi

# --- 2. static sqlite3 from the official amalgamation -------------------------
if [[ ! -x $WORK/bin/sqlite3 ]]; then
  log "fetching + building $SQLITE_AMALG"
  if [[ ! -f $WORK/src/$SQLITE_AMALG.zip ]]; then
    curl -fSL --retry 3 -o "$WORK/src/$SQLITE_AMALG.zip" "$SQLITE_URL"
  fi
  unzip -o -q "$WORK/src/$SQLITE_AMALG.zip" -d "$WORK/src"
  gcc -static -O2 -DSQLITE_OMIT_LOAD_EXTENSION -DSQLITE_THREADSAFE=0 \
    -o "$WORK/bin/sqlite3" \
    "$WORK/src/$SQLITE_AMALG/shell.c" "$WORK/src/$SQLITE_AMALG/sqlite3.c" -lm
fi

# --- 3. install into the rootfs tree (RAFS rebuild only when this changes) ----
need_rafs=0
install_probe() { # install_probe <built-binary> <rootfs-dest>
  if [[ ! -f $OUT/rootfs/$2 ]] || ! cmp -s "$1" "$OUT/rootfs/$2"; then
    mkdir -p "$OUT/rootfs/$(dirname "$2")"
    cp "$1" "$OUT/rootfs/$2"
    chmod 755 "$OUT/rootfs/$2"
    need_rafs=1
  fi
}
install_probe "$WORK/bin/sqlite3"      usr/local/bin/sqlite3
install_probe "$WORK/bin/mini_build"   usr/local/bin/mini_build
install_probe "$WORK/bin/exec_probe_v1" usr/local/bin/exec_probe
install_probe "$WORK/bin/wfile"        usr/local/bin/wfile

# Gate 3's in-layer init: switch_root execs this as PID 1 from the layer
# (pivot_root(2) rejects the initramfs rootfs as old root with EINVAL — that
# is what switch_root(8) exists for; see scripts/gate3-boot.sh).
gate3_init=$WORK/gate3-init.sh
cat > "$gate3_init" <<'SH'
#!/bin/sh
# Runs as PID 1 INSIDE the layer (guest root == the AgentVFS mount).
# Pseudo-filesystem path list (spec): the layer never serves these.
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mkdir -p /sys/fs/cgroup
mount -t cgroup2 cgroup2 /sys/fs/cgroup
# NOTE: no `2>/dev/null` here — the redirect would open /dev/null (a device
# node, ENXIO from the layer) before devtmpfs is mounted, aborting the mount.
mount -t devtmpfs devtmpfs /dev || true
mkdir -p /dev/pts /dev/shm /dev/mqueue
mount -t devpts devpts /dev/pts
mount -t tmpfs tmpfs /dev/shm
mount -t mqueue mqueue /dev/mqueue
mkdir -p /run /tmp
mount -t tmpfs tmpfs /run
mkdir -p /run/lock   # after the /run tmpfs, or the mount target is covered
mount -t tmpfs tmpfs /run/lock
mount -t tmpfs tmpfs /tmp
echo "GATE3_ROOT_FSTYPE=$(awk '$2=="/" {print $3}' /proc/mounts)"

# First command via the normal dynamic-loader path (no explicit loader).
/bin/bash -c 'echo GATE3_FIRST_COMMAND; uname -a'

# Verify the pseudo-fs list landed.
n=0
for spec in 'proc /proc proc' 'sysfs /sys sysfs' 'cgroup2 /sys/fs/cgroup cgroup2' \
            'devtmpfs /dev devtmpfs' 'devpts /dev/pts devpts' 'tmpfs /dev/shm tmpfs' \
            'mqueue /dev/mqueue mqueue' 'tmpfs /run tmpfs' 'tmpfs /run/lock tmpfs' \
            'tmpfs /tmp tmpfs'; do
  set -- $spec
  if awk -v m="$2" -v t="$3" '$2==m && $3==t {f=1} END{exit !f}' /proc/mounts; then
    n=$((n+1))
  else
    echo "GATE3_PSEUDO_MISSING $2"
  fi
done
echo "GATE3_PSEUDO_OK $n/10"
echo GATE3_DONE
exec /bin/sh
SH
if [[ ! -f $OUT/rootfs/gate3-init.sh ]] || ! cmp -s "$gate3_init" "$OUT/rootfs/gate3-init.sh"; then
  cp "$gate3_init" "$OUT/rootfs/gate3-init.sh"
  chmod 755 "$OUT/rootfs/gate3-init.sh"
  need_rafs=1
fi

# --- 4. bench.tar: ~1,000 files with hardlinks/symlinks/fifo ------------------
if [[ ! -f $WORK/bench.tar ]]; then
  log "building bench.tar ($BENCH_FILES files + links + fifo)"
  rm -rf "$WORK/bench-src"; mkdir -p "$WORK/bench-src"/{sub,links}
  for i in $(seq 1 "$BENCH_FILES"); do
    d=$(printf 'sub/d%02d' $((i % 20)))
    mkdir -p "$WORK/bench-src/$d"
    printf 'bench file %d\nline two of %d\n' "$i" "$i" > "$WORK/bench-src/$d/f$i.txt"
  done
  ln "$WORK/bench-src/sub/d00/f20.txt" "$WORK/bench-src/links/hard_a"
  ln "$WORK/bench-src/sub/d00/f20.txt" "$WORK/bench-src/links/hard_b"
  ln -s ../sub/d01/f21.txt "$WORK/bench-src/links/sym_a"
  ln -s /nonexistent-target "$WORK/bench-src/links/sym_dangling"
  mkfifo "$WORK/bench-src/links/fifo"
  tar -C "$WORK/bench-src" -cf "$WORK/bench.tar" .
fi

# --- 5. sqlite ladder script (rung 5 / durability row 6) ----------------------
cat > "$WORK/rung5.sql" <<'SQL'
PRAGMA journal_mode=DELETE;
CREATE TABLE IF NOT EXISTS t(id INTEGER PRIMARY KEY, val TEXT);
DELETE FROM t;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<1000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 1001 UNION ALL SELECT x+1 FROM c WHERE x<2000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 2001 UNION ALL SELECT x+1 FROM c WHERE x<3000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 3001 UNION ALL SELECT x+1 FROM c WHERE x<4000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 4001 UNION ALL SELECT x+1 FROM c WHERE x<5000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 5001 UNION ALL SELECT x+1 FROM c WHERE x<6000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 6001 UNION ALL SELECT x+1 FROM c WHERE x<7000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 7001 UNION ALL SELECT x+1 FROM c WHERE x<8000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 8001 UNION ALL SELECT x+1 FROM c WHERE x<9000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
BEGIN;
WITH RECURSIVE c(x) AS (SELECT 9001 UNION ALL SELECT x+1 FROM c WHERE x<10000)
INSERT INTO t SELECT x, printf('row-%d-',x)||hex(randomblob(32)) FROM c;
COMMIT;
SELECT 'ROWCOUNT=' || count(*) FROM t;
PRAGMA integrity_check;
SQL

cat > "$WORK/integrity.sql" <<'SQL'
SELECT 'ROWCOUNT=' || count(*) FROM t;
PRAGMA integrity_check;
SQL

# --- 6. RAFS image -------------------------------------------------------------
nydus_image=$ROOT/thirdparty/nydus/target/debug/nydus-image
if [[ ! -x $nydus_image ]]; then
  log "building nydus-image (fixture tool)"
  cargo build --bin nydus-image --manifest-path "$ROOT/thirdparty/nydus/Cargo.toml"
fi
if [[ $need_rafs = 1 || ! -f $OUT/boot-workbench.rafs ]]; then
  log "packing workbench RAFS image (dir-rafs)"
  "$nydus_image" create -t dir-rafs -B "$OUT/boot-workbench.rafs" -D "$OUT/blobs" "$OUT/rootfs"
  # Same tree as gate2's fixture now: refresh boot.rafs too so a gate2 rerun
  # keeps matching its host-side listing.
  cp "$OUT/boot-workbench.rafs" "$OUT/boot.rafs"
fi

# --- 7. version record ----------------------------------------------------------
{
  echo "sqlite3: $("$WORK/bin/sqlite3" --version)"
  echo "gcc: $(gcc --version | head -1)"
  echo "amalgamation: $SQLITE_URL"
  for b in exec_probe_v1 exec_probe_v2 mini_build wfile; do
    echo "$b: sha256=$(sha256sum "$WORK/bin/$b" | cut -d' ' -f1)"
  done
  echo "bench_files: $BENCH_FILES"
  date -u "+built_utc: %Y-%m-%dT%H:%M:%SZ"
} > "$WORK/VERSIONS"

log "workbench fixture ready (need_rafs=$need_rafs)"
cat "$WORK/VERSIONS" >&2

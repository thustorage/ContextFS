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
#     /usr/local/bin/vfs_bench    static metadata+I/O microbenchmark prober
#                                 (phase 7 performance gate; CSV rows; two
#                                 modes: ro = read-only rows over the baked
#                                 corpus, rw = write-path rows over a fresh
#                                 working set it creates)
#     /usr/local/share/vfsbench/  baked read-only corpus for vfs_bench ro
#                                 (ws/ = 20x100 small files, tput.bin = 256
#                                 MiB incompressible; identical on every arm)
#   phase 7 artifacts (one-time builds, guarded on absence):
#     $OUT/boot-workbench-10x.rafs  10x bulk-padded variant of the workbench
#                                 image (arm E; blobs in $OUT/blobs-10x,
#                                 tree in $OUT/rootfs-10x)
#     $OUT/rootfs.ext4              512 MiB ext4 image pre-populated with the
#                                 1x rootfs (arm D reference)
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
# the spec: rebuild when absent, record versions). Exception: vfs_bench, which
# phase 7 revises — it rebuilds whenever its heredoc's sha256 changes.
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

# vfs_bench: the .c is rewritten every run and rebuilt when its sha256
# changes (marker next to the binary) — see the guard at the end of the
# heredoc below.
cat > "$WORK/src/vfs_bench.c" <<'C'
/* vfs_bench ro <corpusdir>
 * vfs_bench rw <testdir> [nfiles=2000] [throughputMiB=256] [largeMiB=512]
 *
 * Phase 7 performance-gate prober (spec: docs/superpowers/specs/
 * 2026-07-30-agentvfs-phase7-performance-design.md, "Measurement tooling").
 * Metadata + I/O microbenchmark, two modes. All timing uses
 * clock_gettime(CLOCK_MONOTONIC_RAW), ns.
 *
 * ro — comparison mode, run on every arm against an EXISTING corpus (baked
 * into the image at /usr/local/share/vfsbench): ws/ = 20 subdirs x 100
 * small files, tput.bin = one 256 MiB data file. Read-only rows: lookup
 * (first-pass stat, cold; the caller arranges cold cache — the prober
 * never drops caches), stat (warm second pass), open, readdir (per-sweep,
 * n=20), read (4 KiB pread @0) over the ws files, then seq_read_4k,
 * seq_read_1m, rand_read_4k, rand_read_1m and large_read (sequential
 * 1 MiB blocks), all on tput.bin.
 *
 * rw — write-path mode over a fresh working set created inside the
 * measured mount: 20 subdirs x (nfiles/20) files of small deterministic
 * text under <testdir>/ws. Latency rows: create, lookup, stat, open,
 * readdir, read, write (4 KiB pwrite @0), rename (new name, same dir),
 * unlink (the renamed files). Throughput rows: seq/rand x read/write x
 * 4k/1m on one throughputMiB file under <testdir>/tput, plus large_write
 * then large_read: sequential 1 MiB-block write+read of largeMiB under
 * <testdir>/large (block column 1048576).
 *
 * Row formats, one CSV line per op on stdout (per-op latency arrays,
 * qsort, p50/p95/p99):
 *   vfsbench,<op>,<n>,<p50_ns>,<p95_ns>,<p99_ns>
 *   vfsbench,<row>,<block>,<bytes_total>,<ns_total>,<bytes_per_sec>,,
 * Random offsets are block-aligned from a fixed-seed 12345 xorshift —
 * deterministic across runs. In rw mode each throughput/large file is
 * fsynced after its write phase, before the read phase is timed; the
 * latency rows never fsync. rw files are left in place — the caller
 * manages cleanup. On syscall failure: vfsbench_error,<op>,<errno> on
 * stderr, exit 2.
 */
#define _FILE_OFFSET_BITS 64
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <dirent.h>
#include <time.h>
#include <sys/stat.h>
#include <sys/types.h>

#define MIB (1024 * 1024)

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void die(const char *op, int err) {
    fprintf(stderr, "vfsbench_error,%s,%d\n", op, err);
    exit(2);
}

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static uint64_t pct(const uint64_t *v, size_t n, int p) {
    size_t i = (n * (size_t)p) / 100;
    if (i >= n) i = n - 1;
    return v[i];
}

static void report_lat(const char *op, uint64_t *v, size_t n) {
    qsort(v, n, sizeof(uint64_t), cmp_u64);
    printf("vfsbench,%s,%zu,%llu,%llu,%llu\n", op, n,
           (unsigned long long)pct(v, n, 50),
           (unsigned long long)pct(v, n, 95),
           (unsigned long long)pct(v, n, 99));
}

struct trow { const char *row; uint64_t block, bytes, ns; };

static void report_tput(const struct trow *t) {
    uint64_t bps = t->ns ? t->bytes * 1000000000ULL / t->ns : 0;
    printf("vfsbench,%s,%llu,%llu,%llu,%llu,,\n", t->row,
           (unsigned long long)t->block, (unsigned long long)t->bytes,
           (unsigned long long)t->ns, (unsigned long long)bps);
}

static uint64_t rng_state = 12345;   /* fixed seed: deterministic offsets */
static uint64_t xorshift64(void) {
    uint64_t x = rng_state;
    x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    rng_state = x;
    return x;
}

/* full pread/pwrite, retrying short counts; die on error or EOF */
static void xpread(int fd, void *buf, size_t n, off_t off, const char *op) {
    char *p = buf;
    while (n > 0) {
        ssize_t r = pread(fd, p, n, off);
        if (r < 0) die(op, errno);
        if (r == 0) die(op, EIO);
        p += r; n -= (size_t)r; off += r;
    }
}
static void xpwrite(int fd, const void *buf, size_t n, off_t off, const char *op) {
    const char *p = buf;
    while (n > 0) {
        ssize_t w = pwrite(fd, p, n, off);
        if (w < 0) die(op, errno);
        p += w; n -= (size_t)w; off += w;
    }
}

static void xmkdir(const char *path, const char *op) {
    if (mkdir(path, 0755) < 0 && errno != EEXIST) die(op, errno);
}

/* sequential pass (rw=1 write, rw=0 read) over size bytes; returns ns */
static uint64_t seq_pass(int fd, uint64_t size, uint64_t block,
                         unsigned char *wbuf, unsigned char *rbuf,
                         int rw, const char *op) {
    uint64_t t0 = now_ns();
    for (uint64_t off = 0; off < size; off += block) {
        if (rw) xpwrite(fd, wbuf, (size_t)block, (off_t)off, op);
        else    xpread(fd, rbuf, (size_t)block, (off_t)off, op);
    }
    return now_ns() - t0;
}

/* random pass: one op per block, block-aligned offsets, fixed seed */
static uint64_t rand_pass(int fd, uint64_t size, uint64_t block,
                          unsigned char *wbuf, unsigned char *rbuf,
                          int rw, const char *op) {
    uint64_t nblocks = size / block;
    uint64_t t0, j;
    rng_state = 12345;
    t0 = now_ns();
    for (j = 0; j < nblocks; j++) {
        uint64_t off = (xorshift64() % nblocks) * block;
        if (rw) xpwrite(fd, wbuf, (size_t)block, (off_t)off, op);
        else    xpread(fd, rbuf, (size_t)block, (off_t)off, op);
    }
    return now_ns() - t0;
}

static void usage(void) {
    fprintf(stderr,
        "usage: vfs_bench ro <corpusdir>\n"
        "       vfs_bench rw <testdir> [nfiles=2000] [throughputMiB=256] [largeMiB=512]\n");
}

/* --- shared working-set passes (ro and rw) ----------------------------------
 * All iterate ws/d%02d/f%05ld.txt for d in 0..19, i in 0..per_dir-1. */

/* stat() over the set; op tags the die() row */
static void ws_stat_pass(const char *ws, uint64_t *lat, long per_dir,
                         const char *op) {
    char dpath[4112], path[4160];
    size_t k = 0;
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        for (long i = 0; i < per_dir; i++) {
            struct stat st;
            snprintf(path, sizeof path, "%s/f%05ld.txt", dpath, i);
            uint64_t t0 = now_ns();
            if (stat(path, &st) < 0) die(op, errno);
            lat[k++] = now_ns() - t0;
        }
    }
}

/* open(O_RDONLY)+close over the set */
static void ws_open_pass(const char *ws, uint64_t *lat, long per_dir,
                         const char *op) {
    char dpath[4112], path[4160];
    size_t k = 0;
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        for (long i = 0; i < per_dir; i++) {
            snprintf(path, sizeof path, "%s/f%05ld.txt", dpath, i);
            uint64_t t0 = now_ns();
            int fd = open(path, O_RDONLY);
            if (fd < 0) die(op, errno);
            if (close(fd) < 0) die(op, errno);
            lat[k++] = now_ns() - t0;
        }
    }
}

/* full getdents sweep per subdir; fills lat[0..19] */
static void ws_readdir_pass(const char *ws, uint64_t *lat, const char *op) {
    char dpath[4112];
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        uint64_t t0 = now_ns();
        DIR *dp = opendir(dpath);
        if (!dp) die(op, errno);
        errno = 0;
        while (readdir(dp) != NULL) { }
        if (errno != 0) die(op, errno);
        if (closedir(dp) < 0) die(op, errno);
        lat[d] = now_ns() - t0;
    }
}

/* 4 KiB pread at offset 0 over the set (open/close untimed) */
static void ws_read_pass(const char *ws, uint64_t *lat, long per_dir,
                         unsigned char *rbuf, const char *op) {
    char dpath[4112], path[4160];
    size_t k = 0;
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        for (long i = 0; i < per_dir; i++) {
            snprintf(path, sizeof path, "%s/f%05ld.txt", dpath, i);
            int fd = open(path, O_RDONLY);
            if (fd < 0) die(op, errno);
            uint64_t t0 = now_ns();
            ssize_t r = pread(fd, rbuf, 4096, 0);
            if (r < 0) die(op, errno);
            lat[k++] = now_ns() - t0;
            if (close(fd) < 0) die(op, errno);
        }
    }
}

/* --- ro: comparison mode over the pre-existing baked corpus ----------------- */
static int run_ro(const char *corpusdir) {
    const long per_dir = 100;    /* the baked corpus is fixed: 20 x 100 */
    const size_t total = 20 * (size_t)per_dir;
    uint64_t *lat = malloc(total * sizeof(uint64_t));
    unsigned char *rbuf = malloc(MIB);
    if (!lat || !rbuf) { fprintf(stderr, "vfsbench_error,malloc,12\n"); return 2; }

    char ws[4096], path[4160];
    snprintf(ws, sizeof ws, "%s/ws", corpusdir);

    ws_stat_pass(ws, lat, per_dir, "lookup");   /* first pass: cold */
    report_lat("lookup", lat, total);
    ws_stat_pass(ws, lat, per_dir, "stat");     /* second pass: warm */
    report_lat("stat", lat, total);
    ws_open_pass(ws, lat, per_dir, "open");
    report_lat("open", lat, total);
    ws_readdir_pass(ws, lat, "readdir");
    report_lat("readdir", lat, 20);
    ws_read_pass(ws, lat, per_dir, rbuf, "read");
    report_lat("read", lat, total);

    /* read throughput + large_read on tput.bin (fixed 256 MiB) */
    uint64_t tsize = 256ULL * (uint64_t)MIB;
    snprintf(path, sizeof path, "%s/tput.bin", corpusdir);
    int tfd = open(path, O_RDONLY);
    if (tfd < 0) die("seq_read_4k", errno);

    struct trow sr4k = { "seq_read_4k", 4096, tsize, 0 };
    sr4k.ns = seq_pass(tfd, tsize, 4096, NULL, rbuf, 0, "seq_read_4k");

    struct trow sr1m = { "seq_read_1m", MIB, tsize, 0 };
    sr1m.ns = seq_pass(tfd, tsize, MIB, NULL, rbuf, 0, "seq_read_1m");

    struct trow rr4k = { "rand_read_4k", 4096, tsize, 0 };
    rr4k.ns = rand_pass(tfd, tsize, 4096, NULL, rbuf, 0, "rand_read_4k");

    struct trow rr1m = { "rand_read_1m", MIB, tsize, 0 };
    rr1m.ns = rand_pass(tfd, tsize, MIB, NULL, rbuf, 0, "rand_read_1m");

    struct trow lr = { "large_read", MIB, tsize, 0 };
    lr.ns = seq_pass(tfd, tsize, MIB, NULL, rbuf, 0, "large_read");

    if (close(tfd) < 0) die("large_read", errno);

    report_tput(&sr4k); report_tput(&sr1m); report_tput(&rr4k); report_tput(&rr1m);
    report_tput(&lr);

    free(lat); free(rbuf);
    return 0;
}

/* --- rw: write-path mode over a fresh working set --------------------------- */
static int run_rw(const char *testdir, long nfiles, long tput_mib, long large_mib) {
    long per_dir = nfiles / 20;
    if (per_dir < 1 || tput_mib < 1 || large_mib < 1) {
        usage();
        return 2;
    }
    size_t total = (size_t)(20 * per_dir);
    uint64_t *lat = malloc(total * sizeof(uint64_t));
    unsigned char *wbuf = malloc(MIB), *rbuf = malloc(MIB);
    if (!lat || !wbuf || !rbuf) { fprintf(stderr, "vfsbench_error,malloc,12\n"); return 2; }
    for (int i = 0; i < MIB; i++) wbuf[i] = (unsigned char)(i * 31 + 7);

    /* leaf buffers sized so the snprintf chains below are provably
     * truncation-free (gcc -Wall -Wformat-truncation) */
    char ws[4096], tputd[4096], larged[4096];
    char dpath[4112], path[4160], path2[4160];
    snprintf(ws, sizeof ws, "%s/ws", testdir);
    snprintf(tputd, sizeof tputd, "%s/tput", testdir);
    snprintf(larged, sizeof larged, "%s/large", testdir);
    xmkdir(testdir, "setup");
    xmkdir(ws, "setup"); xmkdir(tputd, "setup"); xmkdir(larged, "setup");

    /* --- create: 20 subdirs x per_dir small deterministic text files --- */
    size_t k = 0;
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        xmkdir(dpath, "create");
        for (long i = 0; i < per_dir; i++) {
            snprintf(path, sizeof path, "%s/f%05ld.txt", dpath, i);
            char content[128];
            int clen = snprintf(content, sizeof content,
                "vfsbench working-set file %ld in dir %d\nline two of %ld\n", i, d, i);
            uint64_t t0 = now_ns();
            int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
            if (fd < 0) die("create", errno);
            xpwrite(fd, content, (size_t)clen, 0, "create");
            if (close(fd) < 0) die("create", errno);
            lat[k++] = now_ns() - t0;
        }
    }
    report_lat("create", lat, total);

    /* --- lookup: first-pass stat over the fresh set (cold) --- */
    ws_stat_pass(ws, lat, per_dir, "lookup");
    report_lat("lookup", lat, total);

    /* --- stat: second-pass stat over the same set (warm) --- */
    ws_stat_pass(ws, lat, per_dir, "stat");
    report_lat("stat", lat, total);

    /* --- open: open(O_RDONLY)+close over the set --- */
    ws_open_pass(ws, lat, per_dir, "open");
    report_lat("open", lat, total);

    /* --- readdir: full getdents sweep per subdir (n=20) --- */
    ws_readdir_pass(ws, lat, "readdir");
    report_lat("readdir", lat, 20);

    /* --- read: 4 KiB pread at offset 0 over the set --- */
    ws_read_pass(ws, lat, per_dir, rbuf, "read");
    report_lat("read", lat, total);

    /* --- write: 4 KiB pwrite at offset 0 over the set (no fsync) --- */
    k = 0;
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        for (long i = 0; i < per_dir; i++) {
            snprintf(path, sizeof path, "%s/f%05ld.txt", dpath, i);
            int fd = open(path, O_WRONLY);
            if (fd < 0) die("write", errno);
            uint64_t t0 = now_ns();
            xpwrite(fd, wbuf, 4096, 0, "write");
            lat[k++] = now_ns() - t0;
            if (close(fd) < 0) die("write", errno);
        }
    }
    report_lat("write", lat, total);

    /* --- rename: each file to a new name in the same dir --- */
    k = 0;
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        for (long i = 0; i < per_dir; i++) {
            snprintf(path, sizeof path, "%s/f%05ld.txt", dpath, i);
            snprintf(path2, sizeof path2, "%s/f%05ld.ren", dpath, i);
            uint64_t t0 = now_ns();
            if (rename(path, path2) < 0) die("rename", errno);
            lat[k++] = now_ns() - t0;
        }
    }
    report_lat("rename", lat, total);

    /* --- unlink: the renamed files --- */
    k = 0;
    for (int d = 0; d < 20; d++) {
        snprintf(dpath, sizeof dpath, "%s/d%02d", ws, d);
        for (long i = 0; i < per_dir; i++) {
            snprintf(path2, sizeof path2, "%s/f%05ld.ren", dpath, i);
            uint64_t t0 = now_ns();
            if (unlink(path2) < 0) die("unlink", errno);
            lat[k++] = now_ns() - t0;
        }
    }
    report_lat("unlink", lat, total);

    /* --- throughput: seq/rand x 4k/1m on one throughputMiB file --- */
    uint64_t tsize = (uint64_t)tput_mib * (uint64_t)MIB;
    snprintf(path, sizeof path, "%s/file", tputd);
    int tfd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (tfd < 0) die("seq_write_4k", errno);

    struct trow sw4k = { "seq_write_4k", 4096, tsize, 0 };
    sw4k.ns = seq_pass(tfd, tsize, 4096, wbuf, rbuf, 1, "seq_write_4k");
    if (fsync(tfd) < 0) die("seq_write_4k", errno);

    struct trow sr4k = { "seq_read_4k", 4096, tsize, 0 };
    sr4k.ns = seq_pass(tfd, tsize, 4096, wbuf, rbuf, 0, "seq_read_4k");

    struct trow sw1m = { "seq_write_1m", MIB, tsize, 0 };
    sw1m.ns = seq_pass(tfd, tsize, MIB, wbuf, rbuf, 1, "seq_write_1m");
    if (fsync(tfd) < 0) die("seq_write_1m", errno);

    struct trow sr1m = { "seq_read_1m", MIB, tsize, 0 };
    sr1m.ns = seq_pass(tfd, tsize, MIB, wbuf, rbuf, 0, "seq_read_1m");

    struct trow rw4k = { "rand_write_4k", 4096, tsize, 0 };
    rw4k.ns = rand_pass(tfd, tsize, 4096, wbuf, rbuf, 1, "rand_write_4k");
    if (fsync(tfd) < 0) die("rand_write_4k", errno);

    struct trow rr4k = { "rand_read_4k", 4096, tsize, 0 };
    rr4k.ns = rand_pass(tfd, tsize, 4096, wbuf, rbuf, 0, "rand_read_4k");

    struct trow rw1m = { "rand_write_1m", MIB, tsize, 0 };
    rw1m.ns = rand_pass(tfd, tsize, MIB, wbuf, rbuf, 1, "rand_write_1m");
    if (fsync(tfd) < 0) die("rand_write_1m", errno);

    struct trow rr1m = { "rand_read_1m", MIB, tsize, 0 };
    rr1m.ns = rand_pass(tfd, tsize, MIB, wbuf, rbuf, 0, "rand_read_1m");

    if (close(tfd) < 0) die("tput", errno);

    report_tput(&sr4k); report_tput(&sr1m); report_tput(&sw4k); report_tput(&sw1m);
    report_tput(&rr4k); report_tput(&rr1m); report_tput(&rw4k); report_tput(&rw1m);

    /* --- large: sequential 1 MiB-block write then read of largeMiB --- */
    uint64_t lsize = (uint64_t)large_mib * (uint64_t)MIB;
    snprintf(path, sizeof path, "%s/file", larged);
    int lfd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (lfd < 0) die("large_write", errno);

    struct trow lw = { "large_write", MIB, lsize, 0 };
    lw.ns = seq_pass(lfd, lsize, MIB, wbuf, rbuf, 1, "large_write");
    if (fsync(lfd) < 0) die("large_write", errno);

    struct trow lr = { "large_read", MIB, lsize, 0 };
    lr.ns = seq_pass(lfd, lsize, MIB, wbuf, rbuf, 0, "large_read");

    if (close(lfd) < 0) die("large_read", errno);

    report_tput(&lw); report_tput(&lr);

    free(lat); free(wbuf); free(rbuf);
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && strcmp(argv[1], "ro") == 0) {
        if (argc != 3) { usage(); return 2; }
        return run_ro(argv[2]);
    }
    if (argc >= 2 && strcmp(argv[1], "rw") == 0) {
        long nfiles = 2000, tput_mib = 256, large_mib = 512;
        if (argc < 3 || argc > 6) { usage(); return 2; }
        if (argc > 3) nfiles = atol(argv[3]);
        if (argc > 4) tput_mib = atol(argv[4]);
        if (argc > 5) large_mib = atol(argv[5]);
        return run_rw(argv[2], nfiles, tput_mib, large_mib);
    }
    usage();
    return 2;
}
C
# Rebuild when the heredoc changes (phase 7 revises this tool): the .c above
# is rewritten every run; recompile when its sha256 differs from the marker
# the existing binary was built from. (The other probes keep their
# absence-only guards.)
vfs_bench_sha=$(sha256sum "$WORK/src/vfs_bench.c" | cut -d' ' -f1)
if [[ ! -x $WORK/bin/vfs_bench || ! -f $WORK/bin/.vfs_bench.src.sha256 ]] \
  || [[ $(cat "$WORK/bin/.vfs_bench.src.sha256") != "$vfs_bench_sha" ]]; then
  log "building vfs_bench (phase 7 metadata+I/O microbenchmark prober)"
  gcc -static -O2 -Wall -o "$WORK/bin/vfs_bench" "$WORK/src/vfs_bench.c"
  printf '%s\n' "$vfs_bench_sha" > "$WORK/bin/.vfs_bench.src.sha256"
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
install_probe "$WORK/bin/vfs_bench"    usr/local/bin/vfs_bench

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

# --- 6. baked vfsbench read-only corpus (phase 7, all arms) -------------------
# vfs_bench ro measures an identical pre-existing corpus on every arm, so it
# is baked into the image: ws/ = 20 subdirs x 100 small files (deterministic
# content), tput.bin = 256 MiB from /dev/urandom (incompressible — not zeros).
# Must land in the tree BEFORE the RAFS pack below (hence need_rafs=1 on
# rebuild); the 10x variant and the ext4 image both inherit it from rootfs.
# Rebuilt only when absent or incomplete — 256 MiB of urandom is one-time.
vfsbench_dir=$OUT/rootfs/usr/local/share/vfsbench
vfsbench_ws=0
if [[ -d $vfsbench_dir/ws ]]; then   # find(1) on a missing dir trips pipefail
  vfsbench_ws=$(find "$vfsbench_dir/ws" -type f | wc -l)
fi
if [[ ! -f $vfsbench_dir/tput.bin || $vfsbench_ws != 2000 ]]; then
  log "building baked vfsbench corpus (2,000-file ws + 256 MiB tput.bin)"
  rm -rf "$vfsbench_dir"   # incomplete tree from an interrupted run
  mkdir -p "$vfsbench_dir/ws"
  for d in $(seq 0 19); do
    wd=$(printf '%s/d%02d' "$vfsbench_dir/ws" "$d")
    mkdir -p "$wd"
    for i in $(seq 0 99); do
      printf 'vfsbench file %d\n' "$i" > "$wd/$(printf 'f%05d.txt' "$i")"
    done
  done
  head -c 268435456 /dev/urandom > "$vfsbench_dir/tput.bin"
  need_rafs=1
fi

# --- 7. RAFS image -------------------------------------------------------------
# Resolve nydus-image from the same target root cargo builds into (CARGO_TARGET_DIR
# when set, else the nydus submodule's default target dir). Explicit binary
# overrides skip the build; the default path is unchanged when unset.
TARGET_ROOT=${CARGO_TARGET_DIR:-$ROOT/thirdparty/nydus/target}
nydus_image=${NYDUS_IMAGE_BIN:-${NYDUS_IMAGE:-$TARGET_ROOT/debug/nydus-image}}
if [[ -z ${NYDUS_IMAGE_BIN:-} && -z ${NYDUS_IMAGE:-} && ! -x $nydus_image ]]; then
  log "building nydus-image (fixture tool)"
  cargo build --bin nydus-image --target-dir "$TARGET_ROOT" \
    --manifest-path "$ROOT/thirdparty/nydus/Cargo.toml"
fi
[[ -x $nydus_image ]] || { echo "missing executable nydus-image binary $nydus_image" >&2; exit 1; }
if [[ $need_rafs = 1 || ! -f $OUT/boot-workbench.rafs ]]; then
  log "packing workbench RAFS image (dir-rafs)"
  mkdir -p "$OUT/blobs"
  "$nydus_image" create -t dir-rafs -B "$OUT/boot-workbench.rafs" -D "$OUT/blobs" "$OUT/rootfs"
  # Same tree as gate2's fixture now: refresh boot.rafs too so a gate2 rerun
  # keeps matching its host-side listing.
  cp "$OUT/boot-workbench.rafs" "$OUT/boot.rafs"
fi

# --- 8. 10x bulk-padded rootfs variant (phase 7 arm E) -------------------------
# Arm E measures fork cost at two rootfs sizes; this is the 10x size: the same
# tree shape (baked vfsbench corpus included) plus 8 x 100 MiB incompressible
# bulk files.
# One-time build, guarded on the image's absence only: nydus-image create on
# ~1.1 GB takes a few minutes.
if [[ ! -f $OUT/boot-workbench-10x.rafs ]]; then
  log "building 10x bulk-padded rootfs variant (phase 7 arm E)"
  rm -rf "$OUT/rootfs-10x"   # stale partial copy from an interrupted run
  cp -a "$OUT/rootfs" "$OUT/rootfs-10x"
  mkdir -p "$OUT/rootfs-10x/bulk"
  for i in $(seq 1 8); do
    head -c 104857600 /dev/urandom > "$OUT/rootfs-10x/bulk/f$i"
  done
  mkdir -p "$OUT/blobs-10x"
  "$nydus_image" create -t dir-rafs -B "$OUT/boot-workbench-10x.rafs" -D "$OUT/blobs-10x" "$OUT/rootfs-10x"
fi

# --- 9. ext4 image (phase 7 arm D) ----------------------------------------------
# Arm D's reference point: native ext4 + virtio-blk, pre-populated with the 1x
# rootfs (mke2fs -d copies a directory tree into the fresh filesystem).
if [[ ! -f $OUT/rootfs.ext4 ]]; then
  log "building 512 MiB ext4 image (phase 7 arm D)"
  dd if=/dev/zero of="$OUT/rootfs.ext4" bs=1M count=512
  mke2fs -q -t ext4 -F -d "$OUT/rootfs" "$OUT/rootfs.ext4"
fi

# --- 10. version record ----------------------------------------------------------
{
  echo "sqlite3: $("$WORK/bin/sqlite3" --version)"
  echo "gcc: $(gcc --version | head -1)"
  echo "amalgamation: $SQLITE_URL"
  for b in exec_probe_v1 exec_probe_v2 mini_build wfile vfs_bench; do
    echo "$b: sha256=$(sha256sum "$WORK/bin/$b" | cut -d' ' -f1)"
  done
  echo "bench_files: $BENCH_FILES"
  date -u "+built_utc: %Y-%m-%dT%H:%M:%SZ"
} > "$WORK/VERSIONS"

log "workbench fixture ready (need_rafs=$need_rafs)"
cat "$WORK/VERSIONS" >&2

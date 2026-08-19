// p42probe — in-guest probes for the BLOCK-ARM guest-side DRAIN spike
// (Phase 42; spec docs/superpowers/specs/2026-08-19-agentvfs-phase42-block-drain-design.md).
// p40probe.c re-pointed at the block arm's drained in-place rollback: three
// live ticker shapes ride THROUGH TWO rollbacks while the guest init stops
// (SIGSTOP sweep), freezes (FIFREEZE via the freeze-hold helper below), and
// — post-verb — thaws and runs the spike drain-apply (rbdrain-apply), which
// gives every rewound file a FRESH inode (rename) so kept-open fds and
// MAP_SHARED mappings are orphaned onto the old inode instead of
// resurrecting over the rewound tree.
//
//   fpos-ticker     one kept-open fd, plain write(2) at f_pos per tick —
//                   the kept-open-fd resurrection vector. Drain ON: the fd
//                   is orphaned by the replace-apply; its post-CONT writes
//                   die on the orphan inode; the visible log stays
//                   byte-exactly the rewound seed. Drain OFF (in-place
//                   O_TRUNC apply, freeze-first, no stop): f_pos outlives
//                   the rewind → the NUL hole, reproduced.
//   mmap-ticker     MAP_SHARED fixed 4 KiB window over a ≥4 KiB seed file,
//                   rewriting a 64-byte counter record at offset 0 per tick
//                   — the strongest resurrection demonstrator (the fs arm's
//                   recorded MAP_SHARED leak shape). Drain ON: the mapping
//                   is orphaned (no SIGBUS — the orphan keeps its full
//                   size); the visible ring stays byte-exactly the seed.
//                   Drain OFF: the next post-apply fault re-reads the
//                   rewound page and the ticker rewrites its CURRENT record
//                   — the rewound record bytes are defeated (stale-content
//                   class), or SIGBUS in the O_TRUNC window (recorded).
//   bash-ticker     the dig's own `echo $i >> log` per tick, from the guest
//                   init (per-tick open(O_APPEND) + write + close) — the
//                   production log-append shape. Both modes: rewound and
//                   still growing, NUL-free.
//   mmap-seed       create the 4 KiB seed ring (record "P42MMAP i=0" at
//                   offset 0, 'M' fill) — committed at R1, rewound to by
//                   both rollbacks.
//   poke            a LEGITIMATE post-rollback write through a FRESH fd
//                   (pwrite at an offset) — keeps the visible file dirty
//                   between the two rollbacks so the SECOND rollback also
//                   has a delta op to drain.
//   nul-scan        post-stop byte audit: size, NUL count, first NUL
//                   offset, line count — the hole oracle.
//   byte-audit      full compare against the expected (R1) image kept in
//                   the ctl tmpfs: size + first differing offset — the
//                   byte-exactness oracle.
//   freeze-hold     FIFREEZE the upper sb and HOLD it (a flag-file pair on
//                   tmpfs: create the frozen flag, poll for the thaw flag
//                   at 50 ms, FITHAW, report held_ms). Spawned by the init
//                   AFTER the stop sweep (the spawned-after-sweep rule), so
//                   it is never itself stopped. Self-thaws LOUDLY at a
//                   120 s budget — a forgotten freeze wedges the guest.
//   thaw            best-effort FITHAW for the dead-man watchdog.
//
// Console discipline as in p32probe/p40probe: per-tick raw-write debug
// lines with every syscall's rc; a death witness prints on fatal signals.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>
#include <linux/fs.h>

#ifndef FIFREEZE
#define FIFREEZE _IOWR('X', 119, int)   /* 0xC0045877 */
#define FITHAW   _IOWR('X', 120, int)   /* 0xC0045878 */
#endif

#define MMAP_WINDOW 4096
#define REC_LEN 64

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static void on_death(int sig, siginfo_t *si, void *ctx) {
    (void)ctx;
    char b[96];
    int n = snprintf(b, sizeof b, "P42_TICK_DIED sig=%d addr=%p\n", sig, si->si_addr);
    if (write(1, b, n) < 0) { /* dying anyway */ }
    _exit(128 + sig);
}

static void arm_death_witness(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_death;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGBUS, &sa, NULL);
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGPIPE, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);
}

static int stop_seen(const char *ctldir) {
    char p[512];
    snprintf(p, sizeof p, "%s/stop", ctldir);
    return access(p, F_OK) == 0;
}

static void make_record(char rec[REC_LEN], unsigned long i) {
    // space-padded (no NULs): the nul-scan stays a hole oracle on the ring
    memset(rec, ' ', REC_LEN);
    char tmp[32];
    int n = snprintf(tmp, sizeof tmp, "P42MMAP i=%lu", i);
    if (n > REC_LEN) n = REC_LEN;
    memcpy(rec, tmp, (size_t)n);
}

// ---------------------------------------------------------- fpos-ticker
// ONE kept-open fd; every tick is a plain write(2) at the kernel's f_pos —
// guest state no rollback verb can reach (p40probe's residual class,
// verbatim semantics).
static int cmd_fpos_ticker(const char *logfile, const char *hbfile, const char *ctldir) {
    unsigned long i = 0, fails = 0;
    arm_death_witness();
    int hb = open(hbfile, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    int fd = open(logfile, O_WRONLY | O_CREAT, 0644);
    if (fd < 0) { perror("fpos open"); return 1; }
    if (lseek(fd, 0, SEEK_END) < 0) { perror("fpos initial lseek"); return 1; }
    while (!stop_seen(ctldir)) {
        long t0 = now_ms();
        long off = lseek(fd, 0, SEEK_CUR);   // witness only — the write rides f_pos
        char b[32];
        int n = snprintf(b, sizeof b, "%lu\n", i);
        int wrc = write(fd, b, n);
        if (wrc != n) fails++;
        long ms = now_ms() - t0;
        if (hb >= 0) {
            char hb2[64];
            int hn = snprintf(hb2, sizeof hb2, "i=%lu op_ms=%ld\n", i, ms);
            if (write(hb, hb2, hn) < 0) { /* hb is diagnostics only */ }
        }
        {
            char ob[192];
            int on = snprintf(ob, sizeof ob,
                "P42_FPOSDBG i=%lu off=%ld wrc=%d ms=%ld\n", i, off, wrc, ms);
            if (write(1, ob, on) < 0) { /* console hiccup — keep ticking */ }
        }
        i++;
        usleep(300000);
    }
    close(fd);
    if (hb >= 0) close(hb);
    printf("P42_FPOS_REPORT ticks=%lu fails=%lu\n", i, fails);
    fflush(stdout);
    return fails ? 45 : 0;
}

// ---------------------------------------------------------- mmap-ticker
// The strongest resurrection demonstrator: a MAP_SHARED fixed 4 KiB window
// over the seed ring; every tick rewrites the 64-byte counter record at
// offset 0 in place (no msync — kernel writeback / the freeze's sync owns
// the flush, exactly the dirty-page class the drain must capture). The fd
// is closed after the mmap so the ONLY reference is the mapping (the maps
// sweep path), distinct from the fpos shape's fd path.
static int cmd_mmap_ticker(const char *logfile, const char *hbfile, const char *ctldir) {
    unsigned long i = 0, fails = 0;
    arm_death_witness();
    int hb = open(hbfile, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    int fd = open(logfile, O_RDWR);
    if (fd < 0) { perror("mmap-ticker open"); return 1; }
    char *map = mmap(NULL, MMAP_WINDOW, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) { perror("mmap-ticker mmap"); return 1; }
    close(fd);   // the mapping keeps the file reference — the maps-only holder
    while (!stop_seen(ctldir)) {
        long t0 = now_ms();
        char rec[REC_LEN];
        make_record(rec, i);
        memcpy(map, rec, REC_LEN);
        long ms = now_ms() - t0;
        if (hb >= 0) {
            char hb2[64];
            int hn = snprintf(hb2, sizeof hb2, "i=%lu op_ms=%ld\n", i, ms);
            if (write(hb, hb2, hn) < 0) { /* hb is diagnostics only */ }
        }
        {
            char ob[192];
            int on = snprintf(ob, sizeof ob, "P42_MMAPDBG i=%lu ms=%ld\n", i, ms);
            if (write(1, ob, on) < 0) { /* console hiccup — keep ticking */ }
        }
        i++;
        usleep(300000);
    }
    munmap(map, MMAP_WINDOW);
    if (hb >= 0) close(hb);
    printf("P42_MMAP_REPORT ticks=%lu fails=%lu\n", i, fails);
    fflush(stdout);
    return fails ? 45 : 0;
}

// ------------------------------------------------------------ mmap-seed
// The 4 KiB ring: the i=0 record at offset 0, 'M' fill — committed at R1,
// so every rollback rewinds to exactly these bytes.
static int cmd_mmap_seed(const char *file) {
    int fd = open(file, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) { perror("mmap-seed open"); return 1; }
    unsigned char buf[MMAP_WINDOW];
    memset(buf, 'M', sizeof buf);
    make_record((char *)buf, 0);
    if (write(fd, buf, sizeof buf) != (ssize_t)sizeof buf) {
        perror("mmap-seed write");
        return 1;
    }
    if (fsync(fd)) { perror("mmap-seed fsync"); return 1; }
    close(fd);
    return 0;
}

// ----------------------------------------------------------------- poke
// A legitimate post-rollback write through a FRESH fd (pwrite at <off>) —
// dirties the visible file between the two rollbacks so rollback #2 also
// carries a delta op for it (the kept-open holders ride the orphans; the
// VISIBLE tree must still change).
static int cmd_poke(const char *file, long off, const char *text) {
    int fd = open(file, O_WRONLY);
    if (fd < 0) { perror("poke open"); return 1; }
    ssize_t w = pwrite(fd, text, strlen(text), off);
    int rc = (w == (ssize_t)strlen(text)) ? 0 : 1;
    if (rc) perror("poke pwrite");
    if (fsync(fd)) { perror("poke fsync"); rc = 1; }
    close(fd);
    printf("P42_POKE %s off=%ld len=%zu rc=%d\n", file, off, strlen(text), rc);
    fflush(stdout);
    return rc;
}

// ------------------------------------------------------------- nul-scan
static int cmd_nul_scan(const char *file, const char *tag) {
    int fd = open(file, O_RDONLY);
    if (fd < 0) { perror("nul-scan open"); return 1; }
    unsigned char buf[65536];
    long size = 0, nul = 0, first_nul_off = -1, lines = 0;
    for (;;) {
        ssize_t r = read(fd, buf, sizeof buf);
        if (r < 0) { perror("nul-scan read"); return 1; }
        if (r == 0) break;
        for (ssize_t k = 0; k < r; k++) {
            if (buf[k] == 0) {
                nul++;
                if (first_nul_off < 0) first_nul_off = size + k;
            } else if (buf[k] == '\n') {
                lines++;
            }
        }
        size += r;
    }
    close(fd);
    printf("P42_SCAN %s size=%ld nul=%ld first_nul_off=%ld lines=%ld\n",
           tag, size, nul, first_nul_off, lines);
    fflush(stdout);
    return 0;
}

// ----------------------------------------------------------- byte-audit
// Full compare of <file> against the expected (R1) image kept on the ctl
// tmpfs: prints size + the first differing offset (-1 = common prefix
// identical). Byte-exact ⟺ firstdiff=-1 ∧ size == expected.
static int cmd_byte_audit(const char *file, const char *expected, const char *tag) {
    int a = open(file, O_RDONLY);
    if (a < 0) { perror("byte-audit open file"); return 1; }
    int b = open(expected, O_RDONLY);
    if (b < 0) { perror("byte-audit open expected"); return 1; }
    unsigned char ba[65536], bb[65536];
    long size = 0, expsize = 0, firstdiff = -1;
    for (;;) {
        ssize_t ra = read(a, ba, sizeof ba);
        if (ra < 0) { perror("byte-audit read file"); return 1; }
        ssize_t rb = read(b, bb, sizeof bb);
        if (rb < 0) { perror("byte-audit read expected"); return 1; }
        long n = ra < rb ? ra : rb;
        if (firstdiff < 0)
            for (long k = 0; k < n; k++)
                if (ba[k] != bb[k]) { firstdiff = size + k; break; }
        size += ra;
        expsize += rb;
        if (ra == 0 && rb == 0) break;
    }
    close(a);
    close(b);
    printf("P42_AUDIT %s size=%ld expected=%ld firstdiff=%ld\n",
           tag, size, expsize, firstdiff);
    fflush(stdout);
    return 0;
}

// ---------------------------------------------------------- freeze-hold
// FIFREEZE the upper sb and hold it across the host verb window: create
// <frozenflag> (tmpfs — writable under the freeze), poll <thawflag> every
// 50 ms, then FITHAW and report. The guest init spawns this AFTER the stop
// sweep and waits for the frozen flag before posting ATVERB. Self-thaw at
// a 120 s guest-live budget, LOUD — a forgotten freeze wedges the guest on
// its next write (the replay_driver _thaw_upper finally lesson). A FITHAW
// error at the normal exit is tolerated (the watchdog may have thawed).
static int cmd_freeze_hold(const char *mountp, const char *frozenflag,
                           const char *thawflag, const char *tag) {
    int fd = open(mountp, O_RDONLY | O_DIRECTORY);
    if (fd < 0) { perror("freeze-hold open"); return 1; }
    if (ioctl(fd, FIFREEZE, 0) < 0) {
        perror("freeze-hold FIFREEZE");
        printf("P42_FREEZE_FAIL %s\n", tag);
        fflush(stdout);
        close(fd);
        return 1;
    }
    long t0 = now_ms();
    int ff = open(frozenflag, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (ff >= 0) close(ff);
    printf("P42_FROZEN %s\n", tag);
    fflush(stdout);
    int rc = 0;
    for (;;) {
        if (access(thawflag, F_OK) == 0) break;
        if (now_ms() - t0 > 120000) {
            printf("P42_FREEZEHOLD_TIMEOUT %s held_ms=%ld\n", tag, now_ms() - t0);
            fflush(stdout);
            rc = 2;
            break;
        }
        usleep(50000);
    }
    if (ioctl(fd, FITHAW, 0) < 0 && errno != EINVAL) {
        perror("freeze-hold FITHAW");
        rc = rc ? rc : 3;
    }
    close(fd);
    printf("P42_THAWED %s held_ms=%ld\n", tag, now_ms() - t0);
    fflush(stdout);
    return rc;
}

// ----------------------------------------------------------------- thaw
// Best-effort FITHAW for the dead-man watchdog (a misfire must be
// harmless: FITHAW on an unfrozen sb errors and is ignored).
static int cmd_thaw(const char *mountp) {
    int fd = open(mountp, O_RDONLY | O_DIRECTORY);
    if (fd < 0) {
        printf("P42_THAW_FORCE rc=1 errno=%d\n", errno);
        fflush(stdout);
        return 1;
    }
    int rc = ioctl(fd, FITHAW, 0);
    int e = errno;
    close(fd);
    printf("P42_THAW_FORCE rc=%d errno=%d\n", rc ? 1 : 0, rc ? e : 0);
    fflush(stdout);
    return rc ? 1 : 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "fpos-ticker") && argc == 5)
        return cmd_fpos_ticker(argv[2], argv[3], argv[4]);
    if (argc >= 2 && !strcmp(argv[1], "mmap-ticker") && argc == 5)
        return cmd_mmap_ticker(argv[2], argv[3], argv[4]);
    if (argc >= 2 && !strcmp(argv[1], "mmap-seed") && argc == 3)
        return cmd_mmap_seed(argv[2]);
    if (argc >= 2 && !strcmp(argv[1], "poke") && argc == 5)
        return cmd_poke(argv[2], atol(argv[3]), argv[4]);
    if (argc >= 2 && !strcmp(argv[1], "nul-scan") && argc == 4)
        return cmd_nul_scan(argv[2], argv[3]);
    if (argc >= 2 && !strcmp(argv[1], "byte-audit") && argc == 5)
        return cmd_byte_audit(argv[2], argv[3], argv[4]);
    if (argc >= 2 && !strcmp(argv[1], "freeze-hold") && argc == 6)
        return cmd_freeze_hold(argv[2], argv[3], argv[4], argv[5]);
    if (argc >= 2 && !strcmp(argv[1], "thaw") && argc == 3)
        return cmd_thaw(argv[2]);
    fprintf(stderr,
            "usage: p42probe fpos-ticker|mmap-ticker|mmap-seed|poke|nul-scan"
            "|byte-audit|freeze-hold|thaw ...\n");
    return 64;
}

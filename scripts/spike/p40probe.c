// p40probe — in-guest probes for the fs-arm in-place rollback REWOUND-LOG
// NUL-HOLE class (Phase 39; recorded 2026-08-18, docs/explore.md "What
// Remains Open"). After an in-place rollback rewinds an appended file, a
// guest writer whose write offset derives from pre-rollback state (cached
// i_size, or a kept-open fd's f_pos) lands its next write PAST the rewound
// EOF; the daemon's stage_write zero-extends the gap — a NUL hole. The
// O_APPEND collapse (vfs.rs write handler) already covers bash-style
// `>>` appends; these probes exercise the two NON-append classes:
//
//   seekopen-ticker  per tick: fresh open(O_WRONLY) + lseek(SEEK_END) +
//                    write + close — the FIXABLE class: the position comes
//                    from cached i_size, which a post-window path-walk
//                    LOOKUP eventually revalidates (entry_timeout + the
//                    Phase-38 generation bump); the Phase-39 shrink-window
//                    collapse bridges the gap until then.
//   fpos-ticker      one kept-open fd, plain write(2) at its own f_pos —
//                    the RESIDUAL class: f_pos is pure guest memory, never
//                    revalidated, so the hole reappears at the first
//                    post-window tick. Reported as the boundary evidence,
//                    never gated clean.
//   nul-scan         post-stop byte audit: size, NUL count, first NUL
//                    offset, line count — the hole oracle.
//
// Console discipline as in p32probe: per-tick raw-write debug lines with
// every syscall's rc; a death witness prints on fatal signals.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static void on_death(int sig, siginfo_t *si, void *ctx) {
    (void)ctx;
    char b[96];
    int n = snprintf(b, sizeof b, "P40_TICK_DIED sig=%d addr=%p\n", sig, si->si_addr);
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

// ------------------------------------------------------------------ fill
static int cmd_fill(const char *file, long size, int byteval) {
    int fd = open(file, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) { perror("fill open"); return 1; }
    unsigned char buf[65536];
    memset(buf, byteval, sizeof buf);
    for (long off = 0; off < size; ) {
        size_t n = (size - off > (long)sizeof buf) ? sizeof buf : (size_t)(size - off);
        if (write(fd, buf, n) != (ssize_t)n) { perror("fill write"); return 1; }
        off += n;
    }
    if (fsync(fd)) { perror("fill fsync"); return 1; }
    close(fd);
    return 0;
}

// ------------------------------------------------------ seekopen-ticker
// The recorded hole shape minus O_APPEND: every tick re-opens the log
// (fresh path walk), positions with lseek(SEEK_END) — resolved by the
// guest kernel from its CACHED i_size, no revalidation on the llseek path
// — writes one counter line, closes (FLUSH lands the stage tree-side).
static int cmd_seekopen_ticker(const char *logfile, const char *hbfile, const char *ctldir) {
    unsigned long i = 0, fails = 0;
    arm_death_witness();
    int hb = open(hbfile, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    while (!stop_seen(ctldir)) {
        long t0 = now_ms();
        int fd = open(logfile, O_WRONLY | O_CREAT, 0644);
        int oerrno = errno;
        long off = -999;
        int wrc = -999, crc = -999;
        if (fd < 0) {
            fails++;
        } else {
            off = lseek(fd, 0, SEEK_END);
            if (off < 0) fails++;
            char b[32];
            int n = snprintf(b, sizeof b, "%lu\n", i);
            wrc = write(fd, b, n);
            if (wrc != n) fails++;
            crc = close(fd);
            if (crc) fails++;
        }
        long ms = now_ms() - t0;
        if (hb >= 0) {
            char b[64];
            int n = snprintf(b, sizeof b, "i=%lu op_ms=%ld\n", i, ms);
            if (write(hb, b, n) < 0) { /* hb is diagnostics only */ }
        }
        {
            char ob[192];
            int on = snprintf(ob, sizeof ob,
                "P40_SEEKDBG i=%lu fd=%d(%d) off=%ld wrc=%d crc=%d ms=%ld\n",
                i, fd, fd < 0 ? oerrno : 0, off, wrc, crc, ms);
            if (write(1, ob, on) < 0) { /* console hiccup — keep ticking */ }
        }
        i++;
        usleep(300000);
    }
    if (hb >= 0) close(hb);
    printf("P40_SEEK_REPORT ticks=%lu fails=%lu\n", i, fails);
    fflush(stdout);
    return fails ? 45 : 0;
}

// ---------------------------------------------------------- fpos-ticker
// The residual class: ONE kept-open fd; every tick is a plain write(2) at
// the kernel's f_pos — guest memory that no daemon mechanism can reach
// (virtio-fs has no notify channel in this stack).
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
                "P40_FPOSDBG i=%lu off=%ld wrc=%d ms=%ld\n", i, off, wrc, ms);
            if (write(1, ob, on) < 0) { /* console hiccup — keep ticking */ }
        }
        i++;
        usleep(300000);
    }
    close(fd);
    if (hb >= 0) close(hb);
    printf("P40_FPOS_REPORT ticks=%lu fails=%lu\n", i, fails);
    fflush(stdout);
    return fails ? 45 : 0;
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
    printf("P40_SCAN %s size=%ld nul=%ld first_nul_off=%ld lines=%ld\n",
           tag, size, nul, first_nul_off, lines);
    fflush(stdout);
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "fill") && argc == 5)
        return cmd_fill(argv[2], atol(argv[3]), atoi(argv[4]));
    if (argc >= 2 && !strcmp(argv[1], "seekopen-ticker") && argc == 5)
        return cmd_seekopen_ticker(argv[2], argv[3], argv[4]);
    if (argc >= 2 && !strcmp(argv[1], "fpos-ticker") && argc == 5)
        return cmd_fpos_ticker(argv[2], argv[3], argv[4]);
    if (argc >= 2 && !strcmp(argv[1], "nul-scan") && argc == 4)
        return cmd_nul_scan(argv[2], argv[3]);
    fprintf(stderr, "usage: p40probe fill|seekopen-ticker|fpos-ticker|nul-scan ...\n");
    return 64;
}

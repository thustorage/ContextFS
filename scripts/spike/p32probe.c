// p32probe — in-guest continuity probes for the fs-arm in-place rollback
// (Phase 38). The probes ride THROUGH the daemon's root swap as live
// processes: mmap page faults, getcwd walks, exec storms, log appends —
// the exact syscall classes the Phase-37 fs-arm dig saw die (ticker
// processes gone post-swap, one pytest exec SIGBUS, getcwd ENOENT).
//
// subcommands:
//   fill <file> <size> <byteval>        deterministic content generator
//   mmap-keep <file> <tag> <ctldir>     mmap + continuous fault stream; on
//                                       <ctldir>/stop: full sweep + report
//   cwd-sit <dir> <ctldir>              getcwd loop; ENOENT counted
//   exec-loop <ctldir>                  /bin/true at 10/s + conda python at
//                                       ~1.4/s (the dig's victim class)
//
// SIGBUS discipline: a sigaction + sigsetjmp around every mapped touch;
// the faulting PAGE INDEX is recorded (the money data) and the probe
// continues — a SIGBUS pattern across pages says "the daemon errored the
// read", a clean sweep says continuity.
#include <errno.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static sigjmp_buf jb;
static volatile sig_atomic_t fault_page;      // set by the SIGBUS handler
static volatile sig_atomic_t fault_addr;      // (truncated) fault address

static void on_sigbus(int sig, siginfo_t *si, void *ctx) {
    (void)sig; (void)ctx;
    fault_addr = (sig_atomic_t)(uintptr_t)si->si_addr;
    siglongjmp(jb, 1);
}

static void arm_sigbus(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sigbus;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGBUS, &sa, NULL);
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

// ------------------------------------------------------------- mmap-keep
// The probe maps the file PRIVATE/READ (the exec/lib mapping shape), faults
// page 0, then streams one fresh page per ~5 ms at a 256 KB stride until
// stopped; the final sweep faults EVERY page and classifies: ok / sigbus /
// byte==v1 / byte==v2 (the stale-page oracle for the rewound target).
static int cmd_mmap_keep(const char *file, const char *tag, const char *ctldir) {
    int fd = open(file, O_RDONLY);
    if (fd < 0) { fprintf(stderr, "P32_SIGBUS %s open errno=%d\n", tag, errno); return 42; }
    struct stat st;
    if (fstat(fd, &st)) { perror("mmap-keep fstat"); return 1; }
    size_t size = st.st_size;
    size_t pages = (size + 4095) / 4096;
    volatile unsigned char *m = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) { perror("mmap-keep mmap"); return 1; }
    arm_sigbus();
    if (sigsetjmp(jb, 1) == 0) { (void)m[0]; }
    else { printf("P32_SIGBUS %s page=0 phase=arm\n", tag); }
    printf("P32_ARMED %s size=%zu pages=%zu\n", tag, size, pages);
    fflush(stdout);
    // continuous fault stream: stride 63 pages is coprime with the 256-page
    // targets, so the stream touches every page across the windows
    size_t stride = 63;  // pages
    volatile size_t p = 0;
    while (!stop_seen(ctldir)) {
        p = (p + stride) % pages;
        if (sigsetjmp(jb, 1) == 0) { (void)m[p * 4096]; }
        else {
            // the discriminator: pread the same page through the same fd —
            // daemon-side error (pread fails too) vs kernel mapping state
            // (pread fine, the fault SIGBUS is structural)
            char rb[4096];
            errno = 0;
            ssize_t rr = pread(fd, rb, 4096, (off_t)(p * 4096));
            printf("P32_SIGBUS %s page=%zu phase=run pread_rc=%zd pread_errno=%d\n",
                   tag, p, rr, rr < 0 ? errno : 0);
            fflush(stdout);
        }
        usleep(5000);
    }
    // volatile: siglongjmp rolls non-volatile locals back to their
    // sigsetjmp-time values — the counters would silently lose increments
    // exactly when a fault fires (and k would re-fault the same page)
    volatile size_t ok = 0, sigbus = 0, v1 = 0, v2 = 0, other = 0;
    volatile size_t k = 0;
    for (; k < pages; k++) {
        unsigned char b;
        if (sigsetjmp(jb, 1) == 0) { b = m[k * 4096]; }
        else {
            sigbus++;
            if (sigbus <= 5) {
                char rb[4096];
                errno = 0;
                ssize_t rr = pread(fd, rb, 4096, (off_t)(k * 4096));
                printf("P32_SIGBUS_SWEEP %s page=%zu pread_rc=%zd pread_errno=%d\n",
                       tag, k, rr, rr < 0 ? errno : 0);
                fflush(stdout);
            }
            continue;
        }
        ok++;
        if (b == 0x11 || b == 0x33) v1++;
        else if (b == 0x22 || b == 0x44) v2++;
        else other++;
    }
    printf("P32_MMAP_REPORT %s pages=%zu ok=%zu sigbus=%zu byte_v1=%zu byte_v2=%zu byte_other=%zu\n",
           tag, pages, ok, sigbus, v1, v2, other);
    fflush(stdout);
    munmap((void *)m, size);
    close(fd);
    return sigbus ? 42 : 0;
}

// -------------------------------------------------------------- cwd-sit
static int cmd_cwd_sit(const char *dir, const char *ctldir) {
    if (chdir(dir)) { perror("cwd-sit chdir"); return 1; }
    printf("P32_CWD_ARMED %s\n", dir);
    fflush(stdout);
    unsigned long checks = 0, fails = 0;
    char buf[4096];
    while (!stop_seen(ctldir)) {
        checks++;
        if (!getcwd(buf, sizeof buf)) {
            fails++;
            if (fails <= 3)
                printf("P32_CWD_FAIL %s errno=%d\n", dir, errno);
        }
        usleep(20000);
    }
    printf("P32_CWD_REPORT %s checks=%lu fails=%lu\n", dir, checks, fails);
    fflush(stdout);
    return fails ? 43 : 0;
}

// ------------------------------------------------------------ exec-loop
// Fresh-process exec faults across the swap, chroot'd into the served root
// (the dig's shape: every exec's interpreter + libs resolve served-side):
// /bin/true (small base binary) at 20/s, conda python (15 MB libpython
// fault storm — the dig's SIGBUS victim class) every 5th run. A child
// killed by a signal records the sig.
static int cmd_exec_loop(const char *ctldir) {
    static const char *PY = "/opt/miniconda3/envs/testbed/bin/python";
    unsigned long runs = 0, failed = 0, signaled = 0, sigbus = 0, other_sig = 0;
    printf("P32_EXEC_ARMED\n");
    fflush(stdout);
    while (!stop_seen(ctldir)) {
        runs++;
        int use_py = (runs % 5) == 0;
        pid_t pid = fork();
        if (pid == 0) {
            if (chroot("/newroot") || chdir("/"))
                _exit(126);
            int null = open("/dev/null", O_WRONLY);
            if (null >= 0) { dup2(null, 1); dup2(null, 2); }
            if (use_py) execl(PY, "python", "-c", "pass", (char *)NULL);
            else        execl("/bin/true", "true", (char *)NULL);
            _exit(127);
        }
        if (pid < 0) { failed++; usleep(50000); continue; }
        int status;
        waitpid(pid, &status, 0);
        if (WIFSIGNALED(status)) {
            signaled++;
            if (WTERMSIG(status) == SIGBUS) sigbus++; else other_sig++;
            if (signaled <= 5)
                printf("P32_EXEC_SIGNALED run=%lu py=%d sig=%d\n",
                       runs, use_py, WTERMSIG(status));
        } else if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            failed++;
            if (failed <= 5)
                printf("P32_EXEC_FAIL run=%lu py=%d rc=%d\n",
                       runs, use_py, WIFEXITED(status) ? WEXITSTATUS(status) : -1);
        }
        usleep(50000);
    }
    printf("P32_EXEC_REPORT runs=%lu failed=%lu signaled=%lu sigbus=%lu other_sig=%lu\n",
           runs, failed, signaled, sigbus, other_sig);
    fflush(stdout);
    return (sigbus || failed) ? 44 : 0;
}

// --------------------------------------------------------------- ticker
// The dig's casualty, minus the shell: a served-binary process appending a
// counter line every 0.5 s to a served log the rollbacks keep rewinding.
// The probe binary itself lives on the served tree (committed at R1), so
// its own text pages ride the swap too.
static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static void on_death(int sig, siginfo_t *si, void *ctx) {
    (void)ctx;
    // async-signal-safe: raw write to the console + the hb fd
    char b[96];
    int n = snprintf(b, sizeof b, "P32_TICK_DIED sig=%d addr=%p\n", sig, si->si_addr);
    if (write(1, b, n) < 0) { /* dying anyway */ }
    _exit(128 + sig);
}

static int cmd_ticker(const char *logfile, const char *hbfile, const char *ctldir) {
    unsigned long i = 0, fails = 0;
    // death witness: the "vanishing ticker" question answered by signal —
    // a marker prints iff a fatal signal lands (SIGBUS on a served text
    // fault would look exactly like the silent vanish otherwise)
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_death;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGBUS, &sa, NULL);
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGPIPE, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);
    // heartbeats go to a tmpfs file — the console is OUT of the loop (a
    // serial-transmit stall must not masquerade as an fs pathology). The
    // per-tick debug line rides the console by RAW write(2) (no stdio) with
    // every syscall's rc — the guest-side wedge hides in one of them.
    int hb = open(hbfile, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    while (!stop_seen(ctldir)) {
        long t0 = now_ms();
        int fd = open(logfile, O_WRONLY | O_CREAT | O_APPEND, 0644);
        int wrc = -999, crc = -999, oerrno = errno;
        if (fd < 0) {
            fails++;
        } else {
            char b[32];
            int n = snprintf(b, sizeof b, "%lu\n", i);
            wrc = write(fd, b, n);
            if (wrc != n) fails++;
            crc = close(fd);
        }
        long ms = now_ms() - t0;
        int hbrc = -999;
        if (hb >= 0) {
            char b[64];
            int n = snprintf(b, sizeof b, "i=%lu op_ms=%ld\n", i, ms);
            hbrc = write(hb, b, n);
        }
        {
            // the sleep's measured duration rides the line: the first
            // ≥0.5 s sleep after the second FC pause/resume over-sleeps
            // ~10 s (2026-08-19, 4 runs — self-reviving, not death)
            long s0 = now_ms();
            usleep(500000);
            long slp = now_ms() - s0;
            char ob[180];
            int on = snprintf(ob, sizeof ob,
                "P32_TICKDBG i=%lu fd=%d(%d) wrc=%d crc=%d hbrc=%d ms=%ld slp=%ld\n",
                i, fd, fd < 0 ? oerrno : 0, wrc, crc, hbrc, ms, slp);
            if (write(1, ob, on) < 0) { /* console hiccup — keep ticking */ }
        }
        i++;
    }
    if (hb >= 0) close(hb);
    // The report rides the ctl tmpfs FIRST (fsync'd); the console printf
    // below stays best-effort. The ticker's post-stop sleep can over-sleep
    // ~10 s past the fixed wait (2026-08-19: an FC pause/resume
    // timekeeping anomaly, self-reviving — not death, not the fs), so
    // init polls for THIS file and its own `cat` lands it in the log
    // every run.
    {
        char rp[512], rb[96];
        snprintf(rp, sizeof rp, "%s/tick.report", ctldir);
        int n = snprintf(rb, sizeof rb, "P32_TICK_REPORT ticks=%lu fails=%lu\n", i, fails);
        int rfd = open(rp, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (rfd >= 0) {
            if (write(rfd, rb, n) != n) { /* ctl tmpfs hiccup */ }
            fsync(rfd);
            close(rfd);
        }
    }
    printf("P32_TICK_REPORT ticks=%lu fails=%lu\n", i, fails);
    fflush(stdout);
    return fails ? 45 : 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "fill") && argc == 5)
        return cmd_fill(argv[2], atol(argv[3]), atoi(argv[4]));
    if (argc >= 2 && !strcmp(argv[1], "mmap-keep") && argc == 5)
        return cmd_mmap_keep(argv[2], argv[3], argv[4]);
    if (argc >= 2 && !strcmp(argv[1], "cwd-sit") && argc == 4)
        return cmd_cwd_sit(argv[2], argv[3]);
    if (argc >= 2 && !strcmp(argv[1], "exec-loop") && argc == 3)
        return cmd_exec_loop(argv[2]);
    if (argc >= 2 && !strcmp(argv[1], "ticker") && argc == 5)
        return cmd_ticker(argv[2], argv[3], argv[4]);
    fprintf(stderr, "usage: p32probe fill|mmap-keep|cwd-sit|exec-loop|ticker ...\n");
    return 64;
}

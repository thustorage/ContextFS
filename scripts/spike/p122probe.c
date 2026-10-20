// p122probe — in-guest prober for the p122 drained in-place rollback
// resurrection spike (spec: docs/superpowers/specs/2026-10-18-agentvfs-
// p122-fs-drained-inplace-rollback-design.md §4.2). One command:
//
//   p122probe dirty <file> <fill|orig> <npasses>
//
// Dirty the file through a MAP_SHARED writable mapping — one marker
// byte (0xB2) per page, round-robin — then hold still until SIGUSR1:
//   npasses > 0: dirty exactly npasses passes over the file, print
//                P122_PARKED, park (holding the mapping and its dirty
//                pages, writing NOTHING further) until SIGUSR1.
//                Deterministic-resurrection mode: every dirty byte is
//                pre-swap dirt; nothing post-swap is a continuation.
//   npasses == 0: loop until SIGUSR1 (the DAX arm: DMA keeps racing the
//                re-materialize window on the unquiesced control cell).
//
// On SIGUSR1: fsync (land every surviving dirty page — the control
// cell's resurrection rides exactly this flush; a drained cell has
// nothing left, the driver's pre-swap sync already landed it in the
// OLD tree and the swap discarded that tree) → sync() → drop_caches
// (stale clean pages must not serve the verify — the spike's refetch
// discipline, side-stepping push/TTL timing, which is p118's evidence,
// not this spike's) → whole-file verify against the expected content:
//
//   P122_REPORT file=<f> mode=<m> size=<n> mismatched=<k> rc=<0|1>
//
//   fill: expected = every byte 0xA1 (the initrd pre-fills the file).
//   orig: expected = the file's content loaded to RAM before the first
//         write (the DAX arm's target is a pre-existing base file whose
//         bytes are whatever they are; the checkpoint captures them).
//
// rc semantics: 0 = content identical to the checkpoint (the rollback
// took); 1 = resurrection observed. Console discipline as in p32probe/
// p40probe: progress lines on stdout, a death witness on fatal signals.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

#define DIRTY_BYTE 0xB2
#define FILL_BYTE 0xA1

static volatile sig_atomic_t stop = 0;
static void on_usr1(int sig) {
    (void)sig;
    stop = 1;
}

static void on_death(int sig, siginfo_t *si, void *ctx) {
    (void)ctx;
    char b[128];
    int n = snprintf(b, sizeof b, "P122_PROBE_DIED sig=%d addr=%p errno=%d\n",
                     sig, si->si_addr, errno);
    if (write(1, b, n) < 0) { /* dying anyway */ }
    _exit(128 + sig);
}

static void arm_signals(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, NULL);
    sa.sa_sigaction = on_death;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGBUS, &sa, NULL);
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGPIPE, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
}

static int cmd_dirty(const char *file, const char *mode, long npasses) {
    int orig = strcmp(mode, "orig") == 0;
    int fd = open(file, O_RDWR);
    if (fd < 0) {
        fprintf(stderr, "P122_REPORT file=%s mode=%s open-errno=%d rc=1\n",
                file, mode, errno);
        return 1;
    }
    struct stat st;
    if (fstat(fd, &st) < 0 || st.st_size == 0) {
        fprintf(stderr, "P122_REPORT file=%s mode=%s stat-errno=%d rc=1\n",
                file, mode, errno);
        return 1;
    }
    long size = st.st_size;
    long pages = (size + 4095) / 4096;

    unsigned char *expected = malloc(size);
    if (!expected) {
        fprintf(stderr, "P122_REPORT file=%s mode=%s oom rc=1\n", file, mode);
        return 1;
    }
    if (orig) {
        int rfd = open(file, O_RDONLY);
        if (rfd < 0 || read(rfd, expected, size) != size) {
            fprintf(stderr, "P122_REPORT file=%s mode=%s preload-errno=%d rc=1\n",
                    file, mode, errno);
            return 1;
        }
        close(rfd);
    } else {
        memset(expected, FILL_BYTE, size);
    }

    unsigned char *map = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        fprintf(stderr, "P122_REPORT file=%s mode=%s mmap-errno=%d rc=1\n",
                file, mode, errno);
        return 1;
    }
    printf("P122_DIRTY_ARMED file=%s pages=%ld npasses=%ld\n", file, pages, npasses);
    fflush(stdout);

    if (npasses > 0) {
        for (long p = 0; p < npasses && !stop; p++)
            for (long i = 0; i < pages && !stop; i++)
                map[i * 4096] = DIRTY_BYTE;
        printf("P122_PARKED file=%s\n", file);
        fflush(stdout);
    }
    // Park (post-npasses) or loop (npasses==0) until SIGUSR1.
    long loop_passes = 0;
    while (!stop) {
        if (npasses == 0) {
            for (long i = 0; i < pages && !stop; i++)
                map[i * 4096] = DIRTY_BYTE;
            loop_passes++;
        } else {
            struct timespec ts = {0, 50 * 1000 * 1000};
            nanosleep(&ts, NULL);
        }
    }

    fsync(fd);
    munmap(map, size);
    sync();
    int dfd = open("/proc/sys/vm/drop_caches", O_WRONLY);
    if (dfd >= 0) {
        (void)!write(dfd, "1\n", 2);
        close(dfd);
    }

    long mismatched = 0;
    long first_off[8];
    int first_got[8], first_want[8];
    unsigned char *actual = malloc(size);
    if (!actual) {
        fprintf(stderr, "P122_REPORT file=%s mode=%s oom2 rc=1\n", file, mode);
        return 1;
    }
    int vfd = open(file, O_RDONLY);
    if (vfd < 0) {
        fprintf(stderr, "P122_REPORT file=%s mode=%s verify-open-errno=%d rc=1\n",
                file, mode, errno);
        return 1;
    }
    long got = 0;
    while (got < size) {
        long r = read(vfd, actual + got, size - got);
        if (r <= 0)
            break;
        got += r;
    }
    close(vfd);
    for (long i = 0; i < got; i++)
        if (actual[i] != expected[i]) {
            if (mismatched < 8) {
                first_off[mismatched] = i;
                first_got[mismatched] = actual[i];
                first_want[mismatched] = expected[i];
            }
            mismatched++;
        }
    if (got < size)
        mismatched += size - got;
    printf("P122_REPORT file=%s mode=%s size=%ld read=%ld mismatched=%ld rc=%d\n",
           file, mode, size, got, mismatched, mismatched ? 1 : 0);
    for (long i = 0; i < mismatched && i < 8; i++)
        printf("P122_MISMATCH file=%s off=%ld got=0x%02x want=0x%02x\n",
               file, first_off[i], first_got[i], first_want[i]);
    fflush(stdout);
    return mismatched ? 1 : 0;
}

int main(int argc, char **argv) {
    arm_signals();
    if (argc == 5 && strcmp(argv[1], "dirty") == 0)
        return cmd_dirty(argv[2], argv[3], atol(argv[4]));
    fprintf(stderr, "usage: p122probe dirty <file> <fill|orig> <npasses>\n");
    return 2;
}

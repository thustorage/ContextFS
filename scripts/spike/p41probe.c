// p41probe — minimal sleeper for the FC pause/resume over-sleep repro
// (2026-08-19). Zero agentvfs involvement by design: no virtiofs, no
// nydusd, no served pages — the question is whether a plain guest's
// CLOCK_REALTIME nanosleep over-sleeps after Firecracker Pause/Resume
// cycles, as the p32 spike's ticker did (4/7 runs: ~10-11 s for a 500 ms
// request, State S hrtimer_nanosleep, no pending signals, either vCPU,
// self-reviving).
//
//   p41probe slp <tag> <req-ms> <count>
//
// Each iteration sleeps req-ms via clock_nanosleep(CLOCK_REALTIME,
// relative) and prints one raw-write line with BOTH clocks' elapsed:
//   P41_SLP <tag> i=<n> req=<ms> mono=<ms> real=<ms>
// mono = physical elapsed (CLOCK_MONOTONIC): the over-sleep itself.
// real = CLOCK_REALTIME elapsed: divergence from mono names a REALTIME
// jump underneath the sleep (mechanism discriminator).
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static long clk_ms(clockid_t c) {
    struct timespec ts;
    clock_gettime(c, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

int main(int argc, char **argv) {
    if (argc != 5 || strcmp(argv[1], "slp"))
        return 64;
    const char *tag = argv[2];
    long req = atol(argv[3]);
    long count = atol(argv[4]);
    struct timespec rq = { req / 1000, (req % 1000) * 1000000L };
    printf("P41_ARMED %s req=%ld count=%ld\n", tag, req, count);
    fflush(stdout);
    for (long i = 0; i < count; i++) {
        long m0 = clk_ms(CLOCK_MONOTONIC), r0 = clk_ms(CLOCK_REALTIME);
        int rc;
        do { rc = clock_nanosleep(CLOCK_REALTIME, 0, &rq, &rq); } while (rc);
        long m1 = clk_ms(CLOCK_MONOTONIC), r1 = clk_ms(CLOCK_REALTIME);
        char b[180];
        int n = snprintf(b, sizeof b, "P41_SLP %s i=%ld req=%ld mono=%ld real=%ld at=%ld\n",
                         tag, i, req, m1 - m0, r1 - r0, m1);
        if (write(1, b, n) < 0) { /* keep sleeping */ }
    }
    printf("P41_DONE %s\n", tag);
    fflush(stdout);
    return 0;
}

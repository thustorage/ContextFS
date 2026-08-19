// p39probe — negative-entry-cache envelope probe (Phase 39 spike).
//
// Three subcommands, one per phase of the p39 sequence. All output is
// line-buffered-to-unbuffered: the host times events by polling the
// serial console for the markers, so a marker must appear the moment it
// is printed.
//
//   setup <path> <size>
//     Create <path> with the deterministic pattern (i & 0xff), fsync,
//     re-read and verify. Marker: P39_F_SETUP.
//
//   probe-miss <path> <total_ms> <interval_us>
//     stat() <path> every <interval_us>. The caller rm's <path> first, so
//     the first stat should already fail; the window starts at the FIRST
//     observed ENOENT and runs <total_ms>. Counts probes / ENOENTs / odd
//     successes — with the daemon knob ON, only the install probe and the
//     ~1 s TTL refreshes reach the daemon (kernel-cached negative); with
//     the knob OFF every probe is a fresh FUSE lookup. The census
//     lookup.enoent_miss delta over the same window is the daemon-side
//     witness. Markers: P39_MISSPROBE_STARTED, P39_MISSPROBE.
//
//   await-visible <path> <interval_ms> <timeout_ms>
//     Print P39_AWAIT_STARTED, then stat() <path> every <interval_ms>
//     until it succeeds (the host triggers the in-place rollback while
//     this loop is running — the guest freezes mid-loop and resumes with
//     the served root swapped). On success verify the full content
//     pattern. Markers: P39_VISIBLE (ttv from loop start, guest clock —
//     includes the paused interval, secondary evidence) or
//     P39_VISIBLE_TIMEOUT.

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static uint64_t now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ull + (uint64_t)ts.tv_nsec / 1000ull;
}

static void sleep_us(uint64_t us) {
    struct timespec ts = { (time_t)(us / 1000000),
                           (long)((us % 1000000) * 1000ull) };
    nanosleep(&ts, NULL);
}

static int byte_at(size_t i) { return (int)(i & 0xff); }

static int cmd_setup(const char *path, size_t size) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        printf("P39_F_SETUP open_err=%d errno=%d\n", fd, errno);
        return 1;
    }
    unsigned char *buf = malloc(size);
    for (size_t i = 0; i < size; i++) buf[i] = (unsigned char)byte_at(i);
    ssize_t w = write(fd, buf, size);
    int werrno = errno;
    fsync(fd);
    close(fd);
    if (w != (ssize_t)size) {
        printf("P39_F_SETUP write_err=%zd errno=%d\n", w, werrno);
        return 1;
    }
    // verify by re-reading through the served fs
    fd = open(path, O_RDONLY);
    if (fd < 0) {
        printf("P39_F_SETUP reopen_err errno=%d\n", errno);
        return 1;
    }
    int bad = 0;
    for (size_t i = 0; i < size; i++) {
        unsigned char c;
        if (read(fd, &c, 1) != 1 || c != (unsigned char)byte_at(i)) { bad++; break; }
    }
    close(fd);
    printf("P39_F_SETUP size=%zu verify=%d\n", size, bad == 0);
    return bad == 0 ? 0 : 1;
}

static int cmd_probe_miss(const char *path, long total_ms, long interval_us) {
    printf("P39_MISSPROBE_STARTED\n");
    uint64_t t0 = now_us(), t_first_enoent = 0;
    long probes = 0, enoents = 0, oks = 0, other = 0, last_errno = 0;
    struct stat st;
    while (1) {
        probes++;
        if (stat(path, &st) == 0) {
            oks++;
        } else if (errno == ENOENT) {
            enoents++;
            if (!t_first_enoent) t_first_enoent = now_us();
        } else {
            other++; last_errno = errno;
        }
        if (t_first_enoent && now_us() - t_first_enoent >= (uint64_t)total_ms * 1000ull)
            break;
        if (!t_first_enoent && now_us() - t0 > 3000000ull) break; // no ENOENT in 3 s
        sleep_us((uint64_t)interval_us);
    }
    uint64_t win_us = t_first_enoent ? now_us() - t_first_enoent : 0;
    printf("P39_MISSPROBE probes=%ld enoents=%ld oks=%ld other=%ld "
           "win_ms=%llu last_errno=%ld\n",
           probes, enoents, oks, other,
           (unsigned long long)(win_us / 1000ull), last_errno);
    return (oks == 0 && other == 0 && t_first_enoent != 0) ? 0 : 1;
}

static int cmd_await_visible(const char *path, long interval_ms, long timeout_ms) {
    printf("P39_AWAIT_STARTED\n");
    uint64_t t0 = now_us(), t_seen = 0;
    long iters = 0, last_errno = 0;
    struct stat st;
    while (1) {
        iters++;
        if (stat(path, &st) == 0) { t_seen = now_us(); break; }
        last_errno = errno;
        if (now_us() - t0 > (uint64_t)timeout_ms * 1000ull) break;
        sleep_us((uint64_t)interval_ms * 1000ull);
    }
    if (!t_seen) {
        printf("P39_VISIBLE_TIMEOUT iters=%ld last_errno=%ld\n", iters, last_errno);
        return 1;
    }
    // content correctness: full pattern re-read
    int fd = open(path, O_RDONLY);
    int content_ok = 0;
    long size = (long)st.st_size;
    if (fd >= 0) {
        content_ok = 1;
        for (long i = 0; i < size; i++) {
            unsigned char c;
            if (read(fd, &c, 1) != 1 || c != (unsigned char)byte_at((size_t)i)) {
                content_ok = 0; break;
            }
        }
        close(fd);
    }
    printf("P39_VISIBLE ttv_us=%llu iters=%ld size=%ld content_ok=%d "
           "last_errno=%ld\n",
           (unsigned long long)(t_seen - t0), iters, size, content_ok, last_errno);
    return content_ok ? 0 : 1;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc < 2) { fprintf(stderr, "usage: p39probe <setup|probe-miss|await-visible> ...\n"); return 2; }
    if (!strcmp(argv[1], "setup") && argc == 4)
        return cmd_setup(argv[2], (size_t)strtoul(argv[3], NULL, 10));
    if (!strcmp(argv[1], "probe-miss") && argc == 5)
        return cmd_probe_miss(argv[2], strtol(argv[3], NULL, 10), strtol(argv[4], NULL, 10));
    if (!strcmp(argv[1], "await-visible") && argc == 5)
        return cmd_await_visible(argv[2], strtol(argv[3], NULL, 10), strtol(argv[4], NULL, 10));
    fprintf(stderr, "p39probe: bad args\n");
    return 2;
}

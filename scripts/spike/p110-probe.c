// p110 probe (guest /init, statically linked): the shared-memory fork
// spike's in-guest workload.
//
//   parent: fill a 128 MiB anonymous region with a deterministic pattern,
//           print P110_READY <hash>, block on one console byte. The host
//           pauses the VM there and snapshots it.
//   child:  (resumes from the blocked read) read the child-index byte the
//           host pushed, re-hash the shared region (restore-content proof),
//           write a child-keyed pattern over a 16 MiB private region,
//           sleep 2 s (let any wrongly-SHARED sibling write land), re-hash
//           the shared region (COW proof) and the private region, print
//           P110_DONE <idx> <s1> <s2> <priv>.
//
// Host-side verification: s1 == s2 == the parent's printed hash, and priv
// equals this program's `--expect <idx>` output (same pattern function).
//
// Also runnable on the host as: p110-probe --expect <idx>  (prints the
// expected private-region hash for child idx) and --shared-hash (prints the
// parent's shared-region hash) — so the spike script needs no second
// implementation of the patterns.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/mman.h>

#define SHARED_MIB 128
#define PRIVATE_MIB 16

static uint64_t mix64(uint64_t x)
{
    x ^= x >> 33;
    x *= 0xff51afd7ed558ccdULL;
    x ^= x >> 33;
    x *= 0xc4ceb9fe1a85ec53ULL;
    x ^= x >> 33;
    return x;
}

static void fill_shared(uint8_t *s, size_t len)
{
    for (size_t off = 0; off < len; off += 8)
        memcpy(s + off, &(uint64_t){ mix64(off / 4096 + 1) }, 8);
}

static void fill_private(uint8_t *p, size_t len, int idx)
{
    for (size_t off = 0; off < len; off += 8)
        memcpy(p + off, &(uint64_t){ mix64((uint64_t)(idx + 1) * 0x1000000 + off / 4096) }, 8);
}

static uint64_t hash_region(const uint8_t *p, size_t len)
{
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t off = 0; off < len; off += 8) {
        uint64_t v;
        memcpy(&v, p + off, 8);
        h = (h ^ v) * 0x100000001b3ULL;
    }
    return h;
}

int main(int argc, char **argv)
{
    static uint8_t *s, *p;
    size_t slen = (size_t)SHARED_MIB << 20, plen = (size_t)PRIVATE_MIB << 20;

    if (argc == 2 && !strcmp(argv[1], "--shared-hash")) {
        s = malloc(slen);
        fill_shared(s, slen);
        printf("%016lx\n", hash_region(s, slen));
        return 0;
    }
    if (argc == 3 && !strcmp(argv[1], "--expect")) {
        int idx = atoi(argv[2]);
        p = malloc(plen);
        fill_private(p, plen, idx);
        printf("%016lx\n", hash_region(p, plen));
        return 0;
    }

    setvbuf(stdout, NULL, _IONBF, 0);
    s = mmap(NULL, slen, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    p = mmap(NULL, plen, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (s == MAP_FAILED || p == MAP_FAILED) {
        printf("P110_FAIL mmap\n");
        for (;;)
            pause();
    }
    fill_shared(s, slen);
    printf("P110_READY %016lx\n", hash_region(s, slen));

    /* The parent is paused+snapshotted here; every child resumes into this
     * read and gets its index byte from the host over the serial console.
     * NOTE: the guest console tty is in canonical mode — the host's byte
     * must be followed by a newline or this read never returns. */
    char c = 0;
    if (read(0, &c, 1) != 1) {
        printf("P110_FAIL console read\n");
        for (;;)
            pause();
    }
    int idx = c;
    printf("P110_RESUMED %d\n", idx);

    uint64_t s1 = hash_region(s, slen);
    fill_private(p, plen, idx);
    sleep(2);
    uint64_t s2 = hash_region(s, slen);
    uint64_t pv = hash_region(p, plen);
    printf("P110_DONE %d %016lx %016lx %016lx\n", idx, s1, s2, pv);
    for (;;)
        pause();
}

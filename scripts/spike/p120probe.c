// p120probe — p120 notify phase 2 guest probe.
//
//   dirstorm <dir> <rounds>
//
// The revalidation-storm generator + the correctness surface that is
// actually LIVE under the suppression: per round, create a child, stat
// the child (must exist), stat the dir, unlink the child, stat the child
// (must be ENOENT), stat the dir. Under the stock kernel every post-
// mutation stat(dir) revalidates (fuse_dir_changed dropped the cache) —
// ~2 getattrs per round; under the armed notify2 kernel the suppression
// keeps the cache and the ATTR_UPDATE push re-arms it — zero getattrs.
// (The daemon's dir attrs are constant across child-list mutations — the
// pinned p120 premise — so a mtime-movement probe measures nothing; the
// storm's op count is the whole signal, and the child's own visibility
// is the correctness surface.)
//
// Bars: every child visibility check exact (exists after create, ENOENT
// after unlink), every dir stat clean. Report: P120_DIRSTORM.
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int cmd_dirstorm(const char *dir, int rounds) {
    char path[512];
    struct stat st;
    int child_fails = 0, dir_fails = 0;

    for (int i = 0; i < rounds; i++) {
        snprintf(path, sizeof path, "%s/child-%d", dir, i % 4);
        int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (fd < 0) { perror("create open"); return 1; }
        if (write(fd, "p120", 4) != 4) { perror("create write"); return 1; }
        close(fd);
        if (stat(path, &st)) {           // created → must exist
            child_fails++;
            printf("P120_DIRSTORM_CHILD_FAIL i=%d after-create errno=%d\n", i, errno);
        }
        if (stat(dir, &st)) {            // the storm generator
            dir_fails++;
            printf("P120_DIRSTORM_DIR_FAIL i=%d post-create errno=%d\n", i, errno);
        }
        if (unlink(path)) { perror("unlink"); return 1; }
        errno = 0;
        if (stat(path, &st) == 0 || errno != ENOENT) {  // unlinked → ENOENT
            child_fails++;
            printf("P120_DIRSTORM_CHILD_FAIL i=%d after-unlink errno=%d\n", i, errno);
        }
        if (stat(dir, &st)) {
            dir_fails++;
            printf("P120_DIRSTORM_DIR_FAIL i=%d post-unlink errno=%d\n", i, errno);
        }
        if (i % 100 == 0)
            printf("P120_DIRSTORMDBG i=%d\n", i);
    }
    printf("P120_DIRSTORM rounds=%d child_fails=%d dir_fails=%d\n",
           rounds, child_fails, dir_fails);
    return child_fails || dir_fails;
}

int main(int argc, char **argv) {
    if (argc >= 3 && !strcmp(argv[1], "dirstorm"))
        return cmd_dirstorm(argv[2], argc >= 4 ? atoi(argv[3]) : 400);
    fprintf(stderr, "usage: p120probe dirstorm <dir> [rounds]\n");
    return 2;
}

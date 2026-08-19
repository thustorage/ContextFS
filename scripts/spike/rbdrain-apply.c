// rbdrain-apply — the Phase 42 SPIKE prototype of rbapply's --drain mode
// (Phase 43's production target; spec
// docs/superpowers/specs/2026-08-19-agentvfs-phase42-block-drain-design.md).
// The block arm's guest-side drain-apply, replacing rbapply's in-place
// O_TRUNC semantics for File ops with INODE REPLACEMENT so kept-open fds
// and MAP_SHARED mappings on rewound files are orphaned onto the old inode
// instead of resurrecting over the rewound tree.
//
// Sequencing (the guest init/driver owns the stop/freeze/thaw/CONT): every
// userspace writer is SIGSTOPped and the upper sb frozen BEFORE the host's
// rollback verb; this helper runs post-thaw with every holder still
// stopped, so the holder set is stable across the apply.
//
//   1. HOLDER SWEEP: /proc/<pid>/fd readlinks + /proc/<pid>/maps matched
//      against the delta op path set, recording (pid, fd|map, path) — the
//      guest-side witness. Entries already suffixed " (deleted)" are
//      flagged pre-orphaned (an earlier rollback already replaced that
//      inode). Self is excluded.
//   2. REPLACE-APPLY per File op: mkstemp in the same directory → write
//      the pack content → fchmod/fchown/futimens + the lossless xattr
//      stamp on the temp → rename(2) over the path. Atomic per file; the
//      rewound file gets a fresh inode and fresh page-cache identity;
//      every recorded holder now points at an orphaned inode whose dirty
//      pages flush to nowhere visible. nlink > 1 files fall back to the
//      in-place O_TRUNC apply (rbapply semantics) with a `shared` count —
//      hardlink groups can't be re-identified through one path (recorded
//      residual). Symlink ops already replace; Mkdir/Delete unchanged.
//   3. POST-APPLY VERIFICATION: every recorded holder is re-walked — an fd
//      must now readlink to " (deleted)" (orphaned) or ENOENT (closed,
//      e.g. OOM-killed mid-window); a maps entry must show " (deleted)" or
//      be gone. Anything still resolving to a live delta path is a
//      VIOLATION.
//   4. Report: "RBDRAIN ops=N stop_ms=… held=H orphaned=O closed=C
//      inplace=I shared=S viol=V apply_ms=… mode=replace|inplace" then the
//      usual "RBAPPLIED ops=N pack=1" endpoint line. Any failure exits
//      nonzero — a half-applied rollback is a wrong-state bug, never
//      silent.
//
// --inplace is the A/B arm (the spike's P42_DRAIN=0): rbapply's exact
// pre-drain semantics (no sweep, no replacement, no verification) so the
// pre-drain residual reproduces under the same harness.
//
// Wire format: the v2 rollback pack ("RBPK") at
// $RBDRAIN_ROOT/mnt/agentvfs/.agentvfs-rbpack — read in one streamed read
// like rbapply (the pack IS the manifest: u32 version, u32 n_ops,
// u8 kind + u16 len + path per op, then u32 count + content entries; see
// rbapply.c's header). RBDRAIN_ROOT prefixes every op path (the spike
// boots no switch_root, so the overlay root is /newroot; production's
// switched root is the default ""). RBDRAIN_PACK overrides the pack path
// outright (host-side testing only).
//
// argv: rbdrain-apply <stop_ms> [--inplace]
//   stop_ms — the driver's stop-sweep wall (0 in --inplace mode), carried
//   into the RBDRAIN line so the timing split rides one record.
//
// Static-linked; baked into the spike initrd. The pack reader and the
// non-File op helpers mirror benchmarks/agent-state/rbapply.c VERBATIM so
// the spike measures exactly the production apply plus the drain delta.

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <ftw.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

static const char *root_prefix(void)
{
    const char *p = getenv("RBDRAIN_ROOT");
    return p ? p : "";
}

static const char *pack_path(void)
{
    const char *p = getenv("RBDRAIN_PACK");
    static char buf[4096];
    if (p)
        return p;
    snprintf(buf, sizeof buf, "%s/mnt/agentvfs/.agentvfs-rbpack", root_prefix());
    return buf;
}

static void die(const char *what, const char *path)
{
    fprintf(stderr, "rbdrain-apply: %s %s: %s\n", what, path ? path : "",
            strerror(errno));
    exit(1);
}

static void *xmalloc(size_t n)
{
    void *p = malloc(n ? n : 1);
    if (!p) {
        fprintf(stderr, "rbdrain-apply: out of memory (%zu)\n", n);
        exit(1);
    }
    return p;
}

static char *xstrndup(const char *s, size_t n)
{
    char *p = xmalloc(n + 1);
    memcpy(p, s, n);
    p[n] = 0;
    return p;
}

// ---------------------------------------------------------------------------
// xattr pairs + the lossless stamp (verbatim rbapply.c semantics)
// ---------------------------------------------------------------------------
struct xpair {
    char *name;
    uint8_t *val;
    size_t vlen;
};

static void xattr_sync(const char *path, struct xpair *pairs, int n, int follow)
{
    for (int i = 0; i < n; i++) {
        int rc = follow
            ? setxattr(path, pairs[i].name, pairs[i].val, pairs[i].vlen, 0)
            : lsetxattr(path, pairs[i].name, pairs[i].val, pairs[i].vlen, 0);
        if (rc)
            die("setxattr", path);
    }
    char names[65536];
    ssize_t nn = follow ? listxattr(path, names, sizeof names)
                        : llistxattr(path, names, sizeof names);
    if (nn < 0)
        die("listxattr", path);
    for (ssize_t off = 0; off < nn;) {
        const char *nm = names + off;
        size_t l = strlen(nm);
        off += l + 1;
        if (strncmp(nm, "user.", 5))
            continue;
        int keep = 0;
        for (int i = 0; i < n; i++)
            if (!strcmp(nm, pairs[i].name)) {
                keep = 1;
                break;
            }
        if (!keep) {
            int rc = follow ? removexattr(path, nm) : lremovexattr(path, nm);
            if (rc)
                die("removexattr", path);
        }
    }
}

// ---------------------------------------------------------------------------
// the rollback pack (the reader mirrors rbapply.c)
// ---------------------------------------------------------------------------
struct pent {
    char *path;          // relative (no leading '/')
    uint8_t kind;        // 0 file / 1 symlink / 2 mkdir
    uint32_t mode, uid, gid;
    int64_t msec;
    uint32_t mnsec;
    struct xpair *xa;
    int nxa;
    uint8_t *content;
    uint64_t clen;
};

struct pack {
    struct pent *ents;
    uint32_t n;
    int version;
    uint8_t *opk;
    char **op_path;
    uint32_t n_ops;
};

struct cursor {
    uint8_t *buf;
    size_t len, off;
};

static void *ptake(struct cursor *c, size_t n, const char *what)
{
    if (c->off + n > c->len) {
        fprintf(stderr, "rbdrain-apply: pack truncated at %zu+%zu of %zu (%s)\n",
                c->off, n, c->len, what);
        exit(1);
    }
    void *p = c->buf + c->off;
    c->off += n;
    return p;
}

static uint16_t p_u16(struct cursor *c)
{
    uint16_t v;
    memcpy(&v, ptake(c, 2, "u16"), 2);
    return v; // little-endian host (x86_64 guest)
}

static uint32_t p_u32(struct cursor *c)
{
    uint32_t v;
    memcpy(&v, ptake(c, 4, "u32"), 4);
    return v;
}

static uint64_t p_u64(struct cursor *c)
{
    uint64_t v;
    memcpy(&v, ptake(c, 8, "u64"), 8);
    return v;
}

// Read the pack fully; dies on absence — the drained rollback always has a
// v2 pack (an empty delta would be a spike-design error: the tickers and
// the pokes guarantee non-empty deltas).
static void pack_read(struct pack *pk)
{
    int fd = open(pack_path(), O_RDONLY);
    if (fd < 0)
        die("open pack", pack_path());
    size_t cap = 1 << 20, len = 0;
    uint8_t *buf = xmalloc(cap);
    for (;;) {
        if (len == cap) {
            cap *= 2;
            buf = realloc(buf, cap);
            if (!buf) {
                fprintf(stderr, "rbdrain-apply: out of memory (pack read)\n");
                exit(1);
            }
        }
        ssize_t r = read(fd, buf + len, cap - len);
        if (r < 0)
            die("read pack", pack_path());
        if (r == 0)
            break;
        len += r;
    }
    close(fd);

    struct cursor c = { buf, len, 0 };
    pk->version = 1;
    pk->opk = NULL;
    pk->op_path = NULL;
    pk->n_ops = 0;
    if (c.len >= 4 && !memcmp(c.buf, "RBPK", 4)) {
        ptake(&c, 4, "magic");
        pk->version = (int)p_u32(&c);
        if (pk->version != 2) {
            fprintf(stderr, "rbdrain-apply: unknown pack version %d\n", pk->version);
            exit(1);
        }
        pk->n_ops = p_u32(&c);
        pk->opk = xmalloc((pk->n_ops ? pk->n_ops : 1) * sizeof(uint8_t));
        pk->op_path = xmalloc((pk->n_ops ? pk->n_ops : 1) * sizeof(char *));
        for (uint32_t i = 0; i < pk->n_ops; i++) {
            pk->opk[i] = *(uint8_t *)ptake(&c, 1, "op kind");
            if (pk->opk[i] > 3) {
                fprintf(stderr, "rbdrain-apply: bad op kind %d\n", pk->opk[i]);
                exit(1);
            }
            uint16_t plen = p_u16(&c);
            pk->op_path[i] = xstrndup(ptake(&c, plen, "op path"), plen);
        }
    } else {
        fprintf(stderr, "rbdrain-apply: no RBPK magic — the drain needs the v2 pack\n");
        exit(1);
    }
    uint32_t count = p_u32(&c);
    pk->ents = xmalloc((count ? count : 1) * sizeof(struct pent));
    pk->n = count;
    for (uint32_t i = 0; i < count; i++) {
        struct pent *e = &pk->ents[i];
        e->kind = *(uint8_t *)ptake(&c, 1, "kind");
        uint16_t plen = p_u16(&c);
        e->path = xstrndup(ptake(&c, plen, "path"), plen);
        e->mode = p_u32(&c);
        e->uid = p_u32(&c);
        e->gid = p_u32(&c);
        e->msec = (int64_t)p_u64(&c);
        e->mnsec = p_u32(&c);
        uint16_t nxa = p_u16(&c);
        e->xa = xmalloc((nxa ? nxa : 1) * sizeof(struct xpair));
        e->nxa = nxa;
        for (uint16_t k = 0; k < nxa; k++) {
            uint16_t nl = p_u16(&c);
            e->xa[k].name = xstrndup(ptake(&c, nl, "xattr name"), nl);
            uint32_t vl = p_u32(&c);
            e->xa[k].val = xmalloc(vl ? vl : 1);
            memcpy(e->xa[k].val, ptake(&c, vl, "xattr value"), vl);
            e->xa[k].vlen = vl;
        }
        e->clen = p_u64(&c);
        e->content = ptake(&c, e->clen, "content");
    }
    if (c.off != c.len) {
        fprintf(stderr, "rbdrain-apply: pack has %zu trailing bytes\n", c.len - c.off);
        exit(1);
    }
}

static struct pent *pack_find(struct pack *pk, const char *rel)
{
    for (uint32_t i = 0; i < pk->n; i++)
        if (!strcmp(pk->ents[i].path, rel))
            return &pk->ents[i];
    return NULL;
}

// ---------------------------------------------------------------------------
// apply helpers (the non-File ops mirror rbapply.c exactly)
// ---------------------------------------------------------------------------
static int rm_cb(const char *fpath, const struct stat *sb, int typeflag,
                 struct FTW *ftwbuf)
{
    (void)sb; (void)typeflag; (void)ftwbuf;
    if (remove(fpath))
        die("remove", fpath);
    return 0;
}

static void op_delete(const char *path)
{
    struct stat st;
    if (lstat(path, &st)) {
        if (errno == ENOENT)
            return;
        die("lstat", path);
    }
    if (S_ISDIR(st.st_mode)) {
        if (nftw(path, rm_cb, 64, FTW_DEPTH | FTW_PHYS))
            die("rmtree", path);
    } else {
        if (unlink(path))
            die("unlink", path);
    }
}

static void mkdir_parents(const char *path)
{
    char *copy = strdup(path);
    if (!copy) {
        fprintf(stderr, "rbdrain-apply: out of memory (mkdir_parents)\n");
        exit(1);
    }
    for (char *p = copy + 1; *p; p++) {
        if (*p == '/') {
            *p = 0;
            if (mkdir(copy, 0777) && errno != EEXIST)
                die("mkdir -p", copy);
            *p = '/';
        }
    }
    free(copy);
}

static void utime_ns(const char *path, int64_t sec, uint32_t nsec, int follow)
{
    struct timespec ts[2] = {
        { .tv_sec = sec, .tv_nsec = nsec },
        { .tv_sec = sec, .tv_nsec = nsec },
    };
    if (utimensat(AT_FDCWD, path, ts, follow ? 0 : AT_SYMLINK_NOFOLLOW))
        die("utimensat", path);
}

static void op_mkdir(const char *path, struct pent *e)
{
    mkdir_parents(path);
    if (mkdir(path, 0777) && errno != EEXIST)
        die("mkdir", path);
    if (chmod(path, e->mode))
        die("chmod", path);
    if (chown(path, e->uid, e->gid))
        die("chown", path);
    utime_ns(path, e->msec, e->mnsec, 1);
    xattr_sync(path, e->xa, e->nxa, 1);
}

static void write_all(int fd, const uint8_t *buf, size_t n, const char *path)
{
    while (n) {
        ssize_t w = write(fd, buf, n);
        if (w < 0)
            die("write", path);
        buf += w;
        n -= w;
    }
}

// rbapply's pre-drain File semantics: in-place O_TRUNC (same inode, same
// page-cache identity — the kept-open fd / MAP_SHARED resurrection class).
static void op_file_inplace(const char *path, struct pent *e)
{
    mkdir_parents(path);
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    if (fd < 0)
        die("open", path);
    write_all(fd, e->content, e->clen, path);
    if (close(fd))
        die("close", path);
    if (chmod(path, e->mode))
        die("chmod", path);
    if (chown(path, e->uid, e->gid))
        die("chown", path);
    utime_ns(path, e->msec, e->mnsec, 1);
    xattr_sync(path, e->xa, e->nxa, 1);
}

// The drain's File semantics: INODE REPLACEMENT — a full metadata-stamped
// temp renamed over the path; atomic; the rewound file gets a fresh inode
// and fresh page-cache identity, so every kept-open fd and every
// MAP_SHARED mapping now points at an ORPHANED inode whose dirty pages
// flush to nowhere visible (and the orphan keeps its full size — no
// SIGBUS). nlink > 1 falls back to the in-place apply with a `shared`
// count (hardlink groups can't be re-identified through one path —
// recorded residual).
static int g_inplace, g_shared;

// A failed replace must not leak its temp into the applied tree.
static void die_tmp(const char *what, const char *tmp)
{
    int e = errno;
    unlink(tmp);
    errno = e;
    die(what, tmp);
}

static void op_file_replace(const char *path, struct pent *e)
{
    struct stat st;
    if (lstat(path, &st) == 0 && !S_ISLNK(st.st_mode) && st.st_nlink > 1) {
        op_file_inplace(path, e);
        g_inplace++;
        g_shared++;
        return;
    }
    mkdir_parents(path);
    // same-dir mkstemp: the rename must stay on one filesystem (the
    // overlay's upper — an intra-dir rename is a plain upper rename).
    char tmp[4096];
    const char *slash = strrchr(path, '/');
    if (!slash || slash == path + strlen(path) - 1 ||
        snprintf(tmp, sizeof tmp, "%.*s/.rbdrain-tmp-XXXXXX",
                 (int)(slash - path), path) >= (int)sizeof tmp) {
        fprintf(stderr, "rbdrain-apply: path too long: %s\n", path);
        exit(1);
    }
    int fd = mkstemp(tmp);
    if (fd < 0)
        die("mkstemp", tmp);
    {
        const uint8_t *buf = e->content;
        size_t left = e->clen;
        while (left) {
            ssize_t w = write(fd, buf, left);
            if (w < 0)
                die_tmp("write", tmp);
            buf += w;
            left -= w;
        }
    }
    if (fchmod(fd, e->mode))
        die_tmp("fchmod", tmp);
    if (fchown(fd, e->uid, e->gid))
        die_tmp("fchown", tmp);
    {
        struct timespec ts[2] = {
            { .tv_sec = e->msec, .tv_nsec = (long)e->mnsec },
            { .tv_sec = e->msec, .tv_nsec = (long)e->mnsec },
        };
        if (futimens(fd, ts))
            die_tmp("futimens", tmp);
    }
    if (close(fd))
        die_tmp("close", tmp);
    xattr_sync(tmp, e->xa, e->nxa, 1);
    if (rename(tmp, path))
        die_tmp("rename", tmp);
}

static void op_symlink(const char *path, struct pent *e)
{
    struct stat st;
    if (lstat(path, &st) == 0 || errno != ENOENT) {
        if (unlink(path))
            die("unlink", path);
    }
    char *t = xstrndup((const char *)e->content, e->clen);
    if (symlink(t, path))
        die("symlink", path);
    free(t);
    if (lchown(path, e->uid, e->gid))
        die("lchown", path);
    utime_ns(path, e->msec, e->mnsec, 0);
    xattr_sync(path, e->xa, e->nxa, 0);
}

// ---------------------------------------------------------------------------
// the holder sweep + post-apply verification (the drain's guest-side witness)
// ---------------------------------------------------------------------------
struct holder {
    pid_t pid;
    int fd;      // -1 => a maps entry
    char *path;  // the absolute delta op path it matched
    int pre;     // readlink/maps already said " (deleted)" at the sweep
};

static struct holder *g_holders;
static size_t g_nholders, g_capholders;

static void holder_add(pid_t pid, int fd, const char *path, int pre)
{
    for (size_t i = 0; i < g_nholders; i++)
        if (g_holders[i].pid == pid && g_holders[i].fd == fd &&
            !strcmp(g_holders[i].path, path))
            return; // one record per (pid, fd|map, path)
    if (g_nholders == g_capholders) {
        g_capholders = g_capholders ? g_capholders * 2 : 16;
        g_holders = realloc(g_holders, g_capholders * sizeof(*g_holders));
        if (!g_holders) {
            fprintf(stderr, "rbdrain-apply: out of memory (holders)\n");
            exit(1);
        }
    }
    g_holders[g_nholders].pid = pid;
    g_holders[g_nholders].fd = fd;
    g_holders[g_nholders].path = strdup(path);
    g_holders[g_nholders].pre = pre;
    g_nholders++;
}

// Match a readlink target / maps pathname against the op path set.
// Returns the matched op path (static storage) or NULL; *pre set when the
// target is already " (deleted)".
static const char *opath_match(char **opaths, uint32_t nops, const char *target,
                               int *pre)
{
    size_t tl = strlen(target);
    for (uint32_t i = 0; i < nops; i++) {
        size_t pl = strlen(opaths[i]);
        if (tl == pl && !strcmp(target, opaths[i])) {
            *pre = 0;
            return opaths[i];
        }
        if (tl == pl + 10 && !strncmp(target, opaths[i], pl) &&
            !strcmp(target + pl, " (deleted)")) {
            *pre = 1;
            return opaths[i];
        }
    }
    return NULL;
}

static void sweep_pid(char **opaths, uint32_t nops, pid_t pid)
{
    char p[64];
    // /proc/<pid>/fd readlinks
    snprintf(p, sizeof p, "/proc/%d/fd", pid);
    DIR *d = opendir(p);
    if (d) {
        struct dirent *de;
        char link[4096];
        while ((de = readdir(d))) {
            if (de->d_name[0] == '.')
                continue;
            char *end = NULL;
            long fdn = strtol(de->d_name, &end, 10);
            if (!end || *end)
                continue;
            char fp[96];
            snprintf(fp, sizeof fp, "/proc/%d/fd/%ld", pid, fdn);
            ssize_t n = readlink(fp, link, sizeof link - 1);
            if (n < 0)
                continue;
            link[n] = 0;
            int pre = 0;
            const char *m = opath_match(opaths, nops, link, &pre);
            if (m)
                holder_add(pid, (int)fdn, m, pre);
        }
        closedir(d);
    }
    // /proc/<pid>/maps pathnames
    snprintf(p, sizeof p, "/proc/%d/maps", pid);
    FILE *m = fopen(p, "r");
    if (m) {
        char line[4608];
        while (fgets(line, sizeof line, m)) {
            // fields: address perms offset dev inode pathname
            char *s = line;
            for (int f = 0; f < 5 && s; f++) {
                s = strchr(s, ' ');
                if (s)
                    while (*s == ' ')
                        s++;
            }
            if (!s || *s != '/')
                continue;
            char *nl = strchr(s, '\n');
            if (nl)
                *nl = 0;
            int pre = 0;
            const char *mm = opath_match(opaths, nops, s, &pre);
            if (mm)
                holder_add(pid, -1, mm, pre);
        }
        fclose(m);
    }
}

static void holder_sweep(char **opaths, uint32_t nops)
{
    DIR *d = opendir("/proc");
    if (!d)
        die("opendir", "/proc");
    pid_t self = getpid();
    struct dirent *de;
    while ((de = readdir(d))) {
        if (de->d_name[0] < '0' || de->d_name[0] > '9')
            continue;
        char *end = NULL;
        long pid = strtol(de->d_name, &end, 10);
        if (!end || *end || pid == self)
            continue;
        sweep_pid(opaths, nops, (pid_t)pid);
    }
    closedir(d);
}

// Post-apply: every recorded holder must resolve to " (deleted)" (the
// replace-apply orphaned it) or be gone (closed mid-window — SIGKILL wakes
// stopped tasks to die; tolerated, counted). A live-path resolution is a
// violation: the replacement failed to orphan a recorded handle.
static void holder_verify(long *orphaned, long *closed, long *viol)
{
    for (size_t i = 0; i < g_nholders; i++) {
        struct holder *h = &g_holders[i];
        size_t pl = strlen(h->path);
        if (h->fd >= 0) {
            char fp[96], link[4096];
            snprintf(fp, sizeof fp, "/proc/%d/fd/%d", h->pid, h->fd);
            ssize_t n = readlink(fp, link, sizeof link - 1);
            if (n < 0) {
                (*closed)++; // pid or fd gone
                continue;
            }
            link[n] = 0;
            size_t tl = strlen(link);
            if (tl == pl + 10 && !strncmp(link, h->path, pl) &&
                !strcmp(link + pl, " (deleted)"))
                (*orphaned)++;
            else
                (*viol)++;
        } else {
            char mp[64];
            snprintf(mp, sizeof mp, "/proc/%d/maps", h->pid);
            FILE *m = fopen(mp, "r");
            if (!m) {
                (*closed)++; // pid gone
                continue;
            }
            int live = 0, del = 0;
            char line[4608];
            while (fgets(line, sizeof line, m)) {
                char *s = line;
                for (int f = 0; f < 5 && s; f++) {
                    s = strchr(s, ' ');
                    if (s)
                        while (*s == ' ')
                            s++;
                }
                if (!s || *s != '/')
                    continue;
                char *nl = strchr(s, '\n');
                if (nl)
                    *nl = 0;
                size_t tl = strlen(s);
                if (tl == pl && !strcmp(s, h->path))
                    live = 1;
                else if (tl == pl + 10 && !strncmp(s, h->path, pl) &&
                         !strcmp(s + pl, " (deleted)"))
                    del = 1;
            }
            fclose(m);
            if (live)
                (*viol)++;
            else if (del)
                (*orphaned)++;
            else
                (*closed)++; // unmapped mid-window
        }
    }
}

// ---------------------------------------------------------------------------
int main(int argc, char **argv)
{
    struct timespec t0_mono;
    clock_gettime(CLOCK_MONOTONIC, &t0_mono);
    int64_t t_start = t0_mono.tv_sec * 1000 + t0_mono.tv_nsec / 1000000;

    const char *stop_ms = "0";
    int inplace = 0;
    if (argc >= 2)
        stop_ms = argv[1];
    if (argc >= 3 && !strcmp(argv[2], "--inplace"))
        inplace = 1;

    struct pack pk;
    pack_read(&pk);

    // The absolute op path set (the sweep's match set + the apply targets).
    char **opaths = xmalloc((pk.n_ops ? pk.n_ops : 1) * sizeof(char *));
    for (uint32_t i = 0; i < pk.n_ops; i++) {
        size_t n = strlen(root_prefix()) + 1 + strlen(pk.op_path[i]) + 1;
        opaths[i] = xmalloc(n);
        snprintf(opaths[i], n, "%s/%s", root_prefix(), pk.op_path[i]);
    }

    if (!inplace)
        holder_sweep(opaths, pk.n_ops);

    uint64_t n = 0;
    for (uint32_t i = 0; i < pk.n_ops; i++) {
        uint8_t kind = pk.opk[i];
        const char *abs = opaths[i];
        if (kind == 3) {
            op_delete(abs);
        } else {
            struct pent *e = pack_find(&pk, pk.op_path[i]);
            if (!e) {
                fprintf(stderr, "rbdrain-apply: op %d %s has no pack entry\n",
                        kind, pk.op_path[i]);
                exit(1);
            }
            if (kind == 0) {
                if (inplace) {
                    op_file_inplace(abs, e);
                    g_inplace++;
                } else {
                    op_file_replace(abs, e);
                }
            } else if (kind == 1) {
                op_symlink(abs, e);
            } else {
                op_mkdir(abs, e);
            }
        }
        n++;
    }

    long held = (long)g_nholders, orphaned = 0, closed = 0, viol = 0;
    if (!inplace)
        holder_verify(&orphaned, &closed, &viol);

    sync();
    int64_t t_end;
    {
        struct timespec te;
        clock_gettime(CLOCK_MONOTONIC, &te);
        t_end = te.tv_sec * 1000 + te.tv_nsec / 1000000;
    }
    printf("RBDRAIN ops=%" PRIu64 " stop_ms=%s held=%ld orphaned=%ld closed=%ld"
           " inplace=%d shared=%d viol=%ld apply_ms=%lld mode=%s\n",
           n, stop_ms, held, orphaned, closed, g_inplace, g_shared, viol,
           (long long)(t_end - t_start), inplace ? "inplace" : "replace");
    fflush(stdout);
    printf("RBAPPLIED ops=%" PRIu64 " pack=1\n", n);
    fflush(stdout);
    if (viol) {
        fprintf(stderr, "rbdrain-apply: %ld holder(s) still live post-apply\n",
                viol);
        return 2;
    }
    return 0;
}

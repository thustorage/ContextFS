// rbapply — the block arm's compiled in-place rollback apply helper
// (Phase 34 follow-on of Phase 33's batched-fetch rollback pack).
//
// Replaces the replay driver's per-op python apply: reads the rollback
// manifest (the RB-TSV wire form) on stdin, the daemon's synthetic rollback
// pack at /mnt/agentvfs/.agentvfs-rbpack when present (one streamed read —
// content + restore metadata), and applies every op through the live
// overlay with plain syscalls (kernel-coherent — no host-side ext4
// surgery). Semantics mirror replay_driver.py's _rb_apply_packed /
// _rb_apply_percp EXACTLY (op order, delete/mkdir/file/symlink shapes,
// lossless xattr sync = set the given set + remove user.* leftovers).
//
// Wire formats (vfs.rs assemble_rb_pack / adapters_fc.py _rb_tsv):
//   manifest (stdin): RB\tdelete\t<path> |
//                     RB\tmkdir\t<path>\t<mode octal>\t<uid>\t<gid>\t<xcsv> |
//                     RB\tfile\t<path>\t<xcsv> |
//                     RB\tsymlink\t<path>\t<uid>\t<gid>\t<xcsv>
//     (<xcsv> = name=hex,name=hex — hex xattr values; empty = none)
//   pack: u32 count; per entry: u8 kind (0 file / 1 symlink / 2 mkdir),
//     u16 path len + path (relative, no leading '/'), u32 mode, u32 uid,
//     u32 gid, i64 mtime sec, u32 mtime nsec, u16 xattr count
//     (u16 name len + name, u32 value len + value)*, u64 content len +
//     content (symlink: the target bytes; mkdir: empty).
//
// Output: one line "RBAPPLIED ops=N pack=0|1" on stdout (the host's
// timing endpoint). Any failure exits nonzero with a perror line on
// stderr — a half-applied rollback is a wrong-state bug, never silent.
//
// Static-linked; baked into the fixture rootfs at /opt/agentstate/rbapply
// by fc_fixture.sh (the driver falls back to its python apply when the
// binary is absent — older fixtures and the fs arm unchanged).
//
// --drain [stop_ms] (Phase 43; spec
// docs/superpowers/specs/2026-08-19-agentvfs-phase42-block-drain-design.md):
// the block arm's guest-side DRAIN mode, closing the Phase 39 recorded
// residual (kept-open-fd / MAP_SHARED resurrection) on the block arm.
// The driver stops every userspace writer (SIGSTOP sweep) BEFORE freezing
// the upper; this mode then runs post-thaw with every holder still
// stopped, and changes File-op semantics from in-place O_TRUNC to INODE
// REPLACEMENT so a kept-open fd or MAP_SHARED mapping on a rewound file is
// orphaned onto the old inode instead of resurrecting over the rewound
// tree:
//   1. HOLDER SWEEP: /proc/<pid>/fd readlinks + /proc/<pid>/maps matched
//      against the delta op path set, recording (pid, fd|map, path) — the
//      guest-side witness; entries already suffixed " (deleted)" are
//      flagged pre-orphaned. Self is excluded.
//   2. REPLACE-APPLY per File op: same-dir mkstemp → write the pack
//      content → fchmod/fchown/futimens + the lossless xattr stamp on the
//      temp → rename(2). Atomic per file; the rewound file gets a fresh
//      inode and fresh page-cache identity. nlink > 1 files fall back to
//      the in-place apply with a `shared` count (hardlink groups can't be
//      re-identified through one path — recorded residual). Symlink ops
//      already replace; Mkdir/Delete unchanged.
//   3. POST-APPLY VERIFICATION: every recorded holder must now resolve to
//      " (deleted)" (orphaned) or ENOENT (closed mid-window, e.g.
//      OOM-killed — SIGKILL wakes stopped tasks to die; tolerated). A
//      live-path resolution is a violation, exit 2.
//   4. Report: "RBDRAIN ops=N stop_ms=… held=H orphaned=O closed=C
//      inplace=I shared=S viol=V apply_ms=…" ahead of the usual RBAPPLIED
//      line. stop_ms is the driver's sweep wall (argv); apply_ms is the
//      helper's own sweep+apply+verify wall (pre-sync — the sync tail
//      rides RBAPPLY_SPLIT as before). Drain mode needs the v2 pack (the
//      op section) whenever there are ops — it is the only pack the daemon
//      assembles; an empty delta applies zero ops and reports zeros.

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

// The fixed guest paths; env overrides exist ONLY for host-side testing
// (the driver never sets them).
static const char *pack_path(void)
{
    const char *p = getenv("RBAPPLY_PACK");
    return p ? p : "/mnt/agentvfs/.agentvfs-rbpack";
}

static const char *cp_prefix(void)
{
    const char *p = getenv("RBAPPLY_CP");
    return p ? p : "/mnt/agentvfs";
}

// The holder sweep's /proc root (Phase 43): overridable ONLY for the
// host-side synthetic-/proc tests (rbapply_test.py); the driver never
// sets it.
static const char *proc_root(void)
{
    const char *p = getenv("RBAPPLY_PROC");
    return p ? p : "/proc";
}

static void die(const char *what, const char *path)
{
    fprintf(stderr, "rbapply: %s %s: %s\n", what, path ? path : "",
            strerror(errno));
    exit(1);
}

static void *xmalloc(size_t n)
{
    void *p = malloc(n ? n : 1);
    if (!p) {
        fprintf(stderr, "rbapply: out of memory (%zu)\n", n);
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
// xattr pairs (manifest: hex text; pack: raw bytes — normalized to raw here)
// ---------------------------------------------------------------------------
struct xpair {
    char *name;
    uint8_t *val;
    size_t vlen;
};

static int hexval(int c)
{
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

// Parse one name=hex token.
static struct xpair xpair_from_hex(const char *tok, size_t len)
{
    const char *eq = memchr(tok, '=', len);
    if (!eq) {
        fprintf(stderr, "rbapply: bad xattr pair token\n");
        exit(1);
    }
    struct xpair xp;
    xp.name = xstrndup(tok, eq - tok);
    const char *hex = eq + 1;
    size_t hlen = len - (eq - tok) - 1;
    if (hlen % 2) {
        fprintf(stderr, "rbapply: odd xattr hex for %s\n", xp.name);
        exit(1);
    }
    xp.vlen = hlen / 2;
    xp.val = xmalloc(xp.vlen);
    for (size_t i = 0; i < xp.vlen; i++) {
        int h = hexval((uint8_t)hex[2 * i]), l = hexval((uint8_t)hex[2 * i + 1]);
        if (h < 0 || l < 0) {
            fprintf(stderr, "rbapply: bad xattr hex for %s\n", xp.name);
            exit(1);
        }
        xp.val[i] = (uint8_t)((h << 4) | l);
    }
    return xp;
}

// Parse the manifest's xcsv field ("" = no pairs).
static struct xpair *xcsv_parse(const char *s, int *n)
{
    if (!s || !*s) {
        *n = 0;
        return NULL;
    }
    char *copy = strdup(s);
    if (!copy) {
        fprintf(stderr, "rbapply: out of memory (xcsv)\n");
        exit(1);
    }
    int cap = 8, cnt = 0;
    struct xpair *out = xmalloc(cap * sizeof(*out));
    char *save = NULL;
    for (char *tok = strtok_r(copy, ",", &save); tok;
         tok = strtok_r(NULL, ",", &save)) {
        if (cnt == cap) {
            cap *= 2;
            out = realloc(out, cap * sizeof(*out));
            if (!out) {
                fprintf(stderr, "rbapply: out of memory (xcsv grow)\n");
                exit(1);
            }
        }
        out[cnt++] = xpair_from_hex(tok, strlen(tok));
    }
    free(copy);
    *n = cnt;
    return out;
}

// The lossless stamp: set exactly the given set, then remove user.*
// leftovers (mirror of the driver's _rb_xsync/_rb_xsync_pairs).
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
// the rollback pack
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
    // v2 (the "RBPK" magic): the ordered op section — the pack IS the
    // manifest (kind per op: 0 file / 1 symlink / 2 mkdir / 3 delete).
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
        fprintf(stderr, "rbapply: pack truncated at %zu+%zu of %zu (%s)\n",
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

// Read the pack fully; returns 1 when present, 0 when absent (ENOENT).
static int pack_read(struct pack *pk)
{
    int fd = open(pack_path(), O_RDONLY);
    if (fd < 0) {
        if (errno == ENOENT)
            return 0;
        die("open pack", pack_path());
    }
    size_t cap = 1 << 20, len = 0;
    uint8_t *buf = xmalloc(cap);
    for (;;) {
        if (len == cap) {
            cap *= 2;
            buf = realloc(buf, cap);
            if (!buf) {
                fprintf(stderr, "rbapply: out of memory (pack read)\n");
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
            fprintf(stderr, "rbapply: unknown pack version %d\n", pk->version);
            exit(1);
        }
        pk->n_ops = p_u32(&c);
        pk->opk = xmalloc((pk->n_ops ? pk->n_ops : 1) * sizeof(uint8_t));
        pk->op_path = xmalloc((pk->n_ops ? pk->n_ops : 1) * sizeof(char *));
        for (uint32_t i = 0; i < pk->n_ops; i++) {
            pk->opk[i] = *(uint8_t *)ptake(&c, 1, "op kind");
            if (pk->opk[i] > 3) {
                fprintf(stderr, "rbapply: bad op kind %d\n", pk->opk[i]);
                exit(1);
            }
            uint16_t plen = p_u16(&c);
            pk->op_path[i] = xstrndup(ptake(&c, plen, "op path"), plen);
        }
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
        fprintf(stderr, "rbapply: pack has %zu trailing bytes\n", c.len - c.off);
        exit(1);
    }
    return 1;
}

static struct pent *pack_find(struct pack *pk, const char *abspath)
{
    const char *rel = abspath;
    if (rel[0] == '/')
        rel++;
    for (uint32_t i = 0; i < pk->n; i++)
        if (!strcmp(pk->ents[i].path, rel))
            return &pk->ents[i];
    return NULL;
}

// ---------------------------------------------------------------------------
// apply helpers (mirror the driver's python paths exactly)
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
            return; // nothing to delete (the driver's no-op shape)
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

// mkdir -p for every missing ancestor of path (default perms, like the
// driver's dst.parent.mkdir(parents=True, exist_ok=True)).
static void mkdir_parents(const char *path)
{
    char *copy = strdup(path);
    if (!copy) {
        fprintf(stderr, "rbapply: out of memory (mkdir_parents)\n");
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

static void op_mkdir(const char *path, uint32_t mode, uint32_t uid,
                     uint32_t gid, int64_t msec, uint32_t mnsec,
                     int have_mtime, struct xpair *xa, int nxa)
{
    mkdir_parents(path);
    if (mkdir(path, 0777) && errno != EEXIST)
        die("mkdir", path);
    if (chmod(path, mode))
        die("chmod", path);
    if (chown(path, uid, gid))
        die("chown", path);
    if (have_mtime) // pack mode; the per-cp mkdir carries no mtime (driver shape)
        utime_ns(path, msec, mnsec, 1);
    xattr_sync(path, xa, nxa, 1);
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

static void op_file_pack(const char *path, struct pent *e)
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

// The per-cp file op mirrors shutil.copy2 + the manifest's xattr sync:
// content + mode + times from the control-plane source (no chown).
static void op_file_percp(const char *path, struct xpair *xa, int nxa)
{
    char src[4096];
    if (snprintf(src, sizeof src, "%s%s", cp_prefix(), path) >= (int)sizeof src) {
        fprintf(stderr, "rbapply: path too long: %s\n", path);
        exit(1);
    }
    struct stat st;
    if (stat(src, &st))
        die("stat cp", src);
    mkdir_parents(path);
    int in = open(src, O_RDONLY);
    if (in < 0)
        die("open cp", src);
    int out = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    if (out < 0)
        die("open", path);
    uint8_t buf[131072];
    for (;;) {
        ssize_t r = read(in, buf, sizeof buf);
        if (r < 0)
            die("read cp", src);
        if (r == 0)
            break;
        write_all(out, buf, r, path);
    }
    close(in);
    if (close(out))
        die("close", path);
    if (chmod(path, st.st_mode & 07777))
        die("chmod", path);
    utime_ns(path, st.st_mtim.tv_sec, st.st_mtim.tv_nsec, 1);
    xattr_sync(path, xa, nxa, 1);
}

// ---------------------------------------------------------------------------
// Phase 43 drain mode: the holder sweep, the replace-apply, and the
// post-apply orphan verification (ported from the p42 spike's
// rbdrain-apply.c — scripts/spike/rbdrain-apply.c).
// ---------------------------------------------------------------------------
static int g_drain;             // --drain on argv
static const char *g_stop_ms = "0";
static int g_inplace, g_shared; // in-place fallbacks (shared: nlink > 1)

// A failed replace must not leak its temp into the applied tree.
static void die_tmp(const char *what, const char *tmp)
{
    int e = errno;
    unlink(tmp);
    errno = e;
    die(what, tmp);
}

// The drain's File semantics: INODE REPLACEMENT — a full metadata-stamped
// temp renamed over the path; atomic; the rewound file gets a fresh inode
// and fresh page-cache identity, so every kept-open fd and every
// MAP_SHARED mapping now points at an ORPHANED inode whose dirty pages
// flush to nowhere visible (and the orphan keeps its full size — no
// SIGBUS). nlink > 1 falls back to the in-place apply with a `shared`
// count (hardlink groups can't be re-identified through one path — a
// kept-open fd on a hardlinked file can still hole that one file:
// recorded residual, reported openly).
static void op_file_pack_drained(const char *path, struct pent *e)
{
    struct stat st;
    if (lstat(path, &st) == 0 && !S_ISLNK(st.st_mode) && st.st_nlink > 1) {
        op_file_pack(path, e);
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
        snprintf(tmp, sizeof tmp, "%.*s/.rbapply-tmp-XXXXXX",
                 (int)(slash - path), path) >= (int)sizeof tmp) {
        fprintf(stderr, "rbapply: path too long: %s\n", path);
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
            fprintf(stderr, "rbapply: out of memory (holders)\n");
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
// Returns the matched op path or NULL; *pre set when the target is
// already " (deleted)".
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
    char p[4096];
    // /proc/<pid>/fd readlinks
    snprintf(p, sizeof p, "%s/%d/fd", proc_root(), pid);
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
            char fp[4096];
            snprintf(fp, sizeof fp, "%s/%d/fd/%ld", proc_root(), pid, fdn);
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
    snprintf(p, sizeof p, "%s/%d/maps", proc_root(), pid);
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

// The pre-apply holder sweep: every holder of a delta op path, while every
// writer is stopped (the set is stable across the apply). Self excluded.
static void holder_sweep(char **opaths, uint32_t nops)
{
    char pr[4096];
    snprintf(pr, sizeof pr, "%s", proc_root());
    DIR *d = opendir(pr);
    if (!d)
        die("opendir", pr);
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
            char fp[4096], link[4096];
            snprintf(fp, sizeof fp, "%s/%d/fd/%d", proc_root(), h->pid, h->fd);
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
            char mp[4096];
            snprintf(mp, sizeof mp, "%s/%d/maps", proc_root(), h->pid);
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

// The RBDRAIN report: verification, then the line (apply_ms is the
// helper's own sweep+apply+verify wall, pre-sync). A violation exits 2 —
// a replacement that failed to orphan a recorded handle is a wrong-state
// bug, never silent.
static int drain_report(uint64_t n, int64_t t_start)
{
    long held = (long)g_nholders, orphaned = 0, closed = 0, viol = 0;
    holder_verify(&orphaned, &closed, &viol);
    struct timespec te;
    clock_gettime(CLOCK_MONOTONIC, &te);
    int64_t ams = (te.tv_sec * 1000 + te.tv_nsec / 1000000) - t_start;
    printf("RBDRAIN ops=%" PRIu64 " stop_ms=%s held=%ld orphaned=%ld closed=%ld"
           " inplace=%d shared=%d viol=%ld apply_ms=%lld\n",
           n, g_stop_ms, held, orphaned, closed, g_inplace, g_shared, viol,
           (long long)ams);
    fflush(stdout);
    if (viol) {
        fprintf(stderr, "rbapply: %ld holder(s) still live post-apply\n", viol);
        return 2;
    }
    return 0;
}

static void op_symlink(const char *path, const uint8_t *target, size_t tlen,
                       uint32_t uid, uint32_t gid, int64_t msec,
                       uint32_t mnsec, int have_mtime, struct xpair *xa,
                       int nxa)
{
    struct stat st;
    if (lstat(path, &st) == 0 || errno != ENOENT) {
        if (unlink(path))
            die("unlink", path);
    }
    char *t = xstrndup((const char *)target, tlen);
    if (symlink(t, path))
        die("symlink", path);
    free(t);
    if (lchown(path, uid, gid))
        die("lchown", path);
    if (have_mtime) // pack mode only (the per-cp symlink carries no mtime)
        utime_ns(path, msec, mnsec, 0);
    xattr_sync(path, xa, nxa, 0);
}

// ---------------------------------------------------------------------------
// v2: apply one op purely from the pack (the op section IS the manifest —
// the serial RBCHUNK channel is not involved).
static void apply_pack_op(struct pack *pk, uint8_t kind, const char *rel)
{
    char path[4096];
    if (snprintf(path, sizeof path, "/%s", rel) >= (int)sizeof path) {
        fprintf(stderr, "rbapply: op path too long: %s\n", rel);
        exit(1);
    }
    if (kind == 3) { // delete rides no content entry
        op_delete(path);
        return;
    }
    struct pent *e = pack_find(pk, path);
    if (!e) {
        fprintf(stderr, "rbapply: op %d %s has no pack entry\n", kind, rel);
        exit(1);
    }
    if (kind == 0) {
        if (g_drain)
            op_file_pack_drained(path, e);
        else
            op_file_pack(path, e);
    } else if (kind == 1)
        op_symlink(path, e->content, e->clen, e->uid, e->gid,
                   e->msec, e->mnsec, 1, e->xa, e->nxa);
    else
        op_mkdir(path, e->mode, e->uid, e->gid, e->msec, e->mnsec, 1,
                 e->xa, e->nxa);
}

// ---------------------------------------------------------------------------
int main(int argc, char **argv)
{
    struct timespec t0_mono;
    clock_gettime(CLOCK_MONOTONIC, &t0_mono);
    int64_t t_start = t0_mono.tv_sec * 1000 + t0_mono.tv_nsec / 1000000;

    // argv: [--drain [stop_ms]] — the driver's drained-rollback mode
    // (stop_ms is its sweep wall, carried into the RBDRAIN report).
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--drain")) {
            g_drain = 1;
            if (i + 1 < argc && argv[i + 1][0] != '-')
                g_stop_ms = argv[++i];
        } else {
            fprintf(stderr, "rbapply: unknown argument %s\n", argv[i]);
            return 64;
        }
    }

    // Manifest first (stdin), then the pack (if any).
    char *man = NULL;
    size_t man_cap = 0, man_len = 0;
    uint8_t buf[65536];
    for (;;) {
        ssize_t r = read(STDIN_FILENO, buf, sizeof buf);
        if (r < 0)
            die("read manifest", "stdin");
        if (r == 0)
            break;
        if (man_len + r + 1 > man_cap) {
            man_cap = (man_len + r + 1) * 2;
            man = realloc(man, man_cap);
            if (!man) {
                fprintf(stderr, "rbapply: out of memory (manifest)\n");
                exit(1);
            }
        }
        memcpy(man + man_len, buf, r);
        man_len += r;
    }
    if (!man)
        man = xmalloc(1);
    man[man_len] = 0;

    struct pack pk;
    int have_pack = pack_read(&pk);

    if (have_pack && pk.version == 2) {
        // v2: the pack's op section drives (stdin is empty — the adapter
        // sends no serial manifest when the pack self-describes).
        if (g_drain) {
            // the holder sweep, BEFORE any op applies, with every writer
            // still stopped: /proc fd readlinks + maps matched against
            // the absolute op path set.
            char **opaths = xmalloc((pk.n_ops ? pk.n_ops : 1) * sizeof(char *));
            for (uint32_t i = 0; i < pk.n_ops; i++) {
                size_t len = strlen(pk.op_path[i]) + 2;
                opaths[i] = xmalloc(len);
                snprintf(opaths[i], len, "/%s", pk.op_path[i]);
            }
            holder_sweep(opaths, pk.n_ops);
        }
        uint64_t n = 0;
        for (uint32_t i = 0; i < pk.n_ops; i++) {
            apply_pack_op(&pk, pk.opk[i], pk.op_path[i]);
            n++;
        }
        int drc = 0;
        if (g_drain)
            drc = drain_report(n, t_start); // verification BEFORE the sync
        {
            struct timespec a, b;
            clock_gettime(CLOCK_MONOTONIC, &a);
            sync();
            clock_gettime(CLOCK_MONOTONIC, &b);
            int64_t ams = (a.tv_sec * 1000 + a.tv_nsec / 1000000);
            int64_t bms = (b.tv_sec * 1000 + b.tv_nsec / 1000000);
            fprintf(stderr, "RBAPPLY_SPLIT apply_ms=%lld sync_ms=%lld\n",
                    (long long)(ams - t_start), (long long)(bms - ams));
        }
        printf("RBAPPLIED ops=%" PRIu64 " pack=1\n", n);
        fflush(stdout);
        return drc;
    }

    // The manifest path (empty delta or a no-v2 fallback): the drain
    // needs the v2 op section whenever there is work — an empty delta is
    // the only drained zero-op apply.
    if (g_drain) {
        uint64_t ops = 0;
        for (char *p = man; p && *p;) {
            if (!strncmp(p, "RB\t", 3))
                ops++;
            char *nl = strchr(p, '\n');
            p = nl ? nl + 1 : NULL;
        }
        if (ops) {
            fprintf(stderr,
                    "rbapply: --drain needs the v2 pack (the op section)\n");
            return 1;
        }
    }

    uint64_t n = 0;
    for (char *line = man; line && *line;) {
        char *eol = strchr(line, '\n');
        if (eol)
            *eol = 0;
        char *next = eol ? eol + 1 : NULL;
        // split the RB line into tab-separated fields WITHOUT collapsing
        // empties (a trailing empty xcsv field is meaningful)
        char *f[8];
        int nf = 0;
        char *p = line;
        while (nf < 8) {
            f[nf++] = p;
            char *t = strchr(p, '\t');
            if (!t)
                break;
            *t = 0;
            p = t + 1;
        }
        if (nf >= 3 && !strcmp(f[0], "RB")) {
            const char *op = f[1], *path = f[2];
            // per-op field views (NULL/absent = none)
            const char *f3 = nf > 3 ? f[3] : NULL;
            const char *f4 = nf > 4 ? f[4] : NULL;
            const char *f5 = nf > 5 ? f[5] : NULL;
            const char *f6 = nf > 6 ? f[6] : NULL;
            if (!strcmp(op, "delete")) {
                op_delete(path);
            } else if (!strcmp(op, "mkdir")) {
                // RB mkdir <path> <mode octal> <uid> <gid> <xcsv>
                if (!f3 || !f4 || !f5) {
                    fprintf(stderr, "rbapply: malformed mkdir op for %s\n", path);
                    exit(1);
                }
                struct xpair *xa = NULL;
                int nxa = 0;
                uint32_t mode = (uint32_t)strtoul(f3, NULL, 8);
                uint32_t uid = (uint32_t)strtoul(f4, NULL, 10);
                uint32_t gid = (uint32_t)strtoul(f5, NULL, 10);
                int64_t msec = 0;
                uint32_t mnsec = 0;
                int have_mtime = 0;
                if (have_pack) {
                    struct pent *e = pack_find(&pk, path);
                    if (!e) {
                        fprintf(stderr, "rbapply: mkdir %s has no pack entry\n", path);
                        exit(1);
                    }
                    mode = e->mode;
                    uid = e->uid;
                    gid = e->gid;
                    msec = e->msec;
                    mnsec = e->mnsec;
                    have_mtime = 1;
                    xa = e->xa;
                    nxa = e->nxa;
                } else {
                    xa = xcsv_parse(f6, &nxa);
                }
                op_mkdir(path, mode, uid, gid, msec, mnsec, have_mtime, xa, nxa);
            } else if (!strcmp(op, "file")) {
                if (have_pack) {
                    struct pent *e = pack_find(&pk, path);
                    if (!e) {
                        fprintf(stderr, "rbapply: file %s has no pack entry\n", path);
                        exit(1);
                    }
                    op_file_pack(path, e);
                } else {
                    int nxa = 0;
                    struct xpair *xa = xcsv_parse(f3, &nxa);
                    op_file_percp(path, xa, nxa);
                }
            } else if (!strcmp(op, "symlink")) {
                // RB symlink <path> <uid> <gid> <xcsv>
                if (have_pack) {
                    struct pent *e = pack_find(&pk, path);
                    if (!e) {
                        fprintf(stderr, "rbapply: symlink %s has no pack entry\n", path);
                        exit(1);
                    }
                    op_symlink(path, e->content, e->clen, e->uid, e->gid,
                               e->msec, e->mnsec, 1, e->xa, e->nxa);
                } else {
                    if (!f3 || !f4) {
                        fprintf(stderr, "rbapply: malformed symlink op for %s\n", path);
                        exit(1);
                    }
                    char src[4096];
                    if (snprintf(src, sizeof src, "%s%s", cp_prefix(), path) >=
                        (int)sizeof src) {
                        fprintf(stderr, "rbapply: path too long: %s\n", path);
                        exit(1);
                    }
                    char tbuf[4097];
                    ssize_t tl = readlink(src, tbuf, sizeof tbuf - 1);
                    if (tl < 0)
                        die("readlink cp", src);
                    uint32_t uid = (uint32_t)strtoul(f3, NULL, 10);
                    uint32_t gid = (uint32_t)strtoul(f4, NULL, 10);
                    int nxa = 0;
                    struct xpair *xa = xcsv_parse(f5, &nxa);
                    op_symlink(path, (uint8_t *)tbuf, tl, uid, gid, 0, 0, 0, xa, nxa);
                }
            } else {
                fprintf(stderr, "rbapply: unknown op %s\n", op);
                exit(1);
            }
            n++;
        }
        line = next;
    }
    int drc = 0;
    if (g_drain)
        drc = drain_report(n, t_start); // the zero-op drained apply reports zeros
    {
        // The guest-side split that decides the apply's next lever: op
        // apply vs the trailing sync (the upper's writeback over
        // virtio-blk). stderr keeps stdout's RBAPPLIED contract clean.
        struct timespec a, b;
        clock_gettime(CLOCK_MONOTONIC, &a);
        sync();
        clock_gettime(CLOCK_MONOTONIC, &b);
        int64_t ams = (a.tv_sec * 1000 + a.tv_nsec / 1000000);
        int64_t bms = (b.tv_sec * 1000 + b.tv_nsec / 1000000);
        fprintf(stderr, "RBAPPLY_SPLIT apply_ms=%lld sync_ms=%lld\n",
                (long long)(ams - t_start), (long long)(bms - ams));
    }
    printf("RBAPPLIED ops=%" PRIu64 " pack=%d\n", n, have_pack);
    fflush(stdout);
    return drc;
}
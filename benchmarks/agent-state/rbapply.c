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

#define _GNU_SOURCE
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
    if (kind == 0)
        op_file_pack(path, e);
    else if (kind == 1)
        op_symlink(path, e->content, e->clen, e->uid, e->gid,
                   e->msec, e->mnsec, 1, e->xa, e->nxa);
    else
        op_mkdir(path, e->mode, e->uid, e->gid, e->msec, e->mnsec, 1,
                 e->xa, e->nxa);
}

// ---------------------------------------------------------------------------
int main(void)
{
    struct timespec t0_mono;
    clock_gettime(CLOCK_MONOTONIC, &t0_mono);
    int64_t t_start = t0_mono.tv_sec * 1000 + t0_mono.tv_nsec / 1000000;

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
        uint64_t n = 0;
        for (uint32_t i = 0; i < pk.n_ops; i++) {
            apply_pack_op(&pk, pk.opk[i], pk.op_path[i]);
            n++;
        }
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
        return 0;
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
    return 0;
}
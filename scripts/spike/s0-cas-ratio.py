#!/usr/bin/env python3
# 20-S0 spike: CAS seekable-compression ratio + CPU on real content.
# Spec: docs/superpowers/specs/2026-08-15-agentvfs-phase20-cas-compression-design.md
#
#   fs <root>   fs half: every regular file's payload, unit-split exactly as
#               the store would (1 MiB chunks; 128 KiB / 64 KiB units).
#   mem         mem half: this process's own non-zero anonymous pages after a
#               stdlib-heavy working set, as 4 KiB single units (memsnap shape).
#
# Simplifications (recorded): no dedup — ratio is invariant under
# content-identical dedup; throughput = wall around the codec calls only.
import os, sys, stat, time, lz4.block, zstandard

CHUNK = 1 << 20

def units(payload, ushift):
    u = 1 << ushift
    return [payload[i:i + u] for i in range(0, len(payload), u)] or [b""]

def measure(samples, label):
    # samples: list of plaintext units
    plain = sum(len(s) for s in samples)
    for name, comp, decomp in [
        ("lz4", lambda b: lz4.block.compress(b, store_size=False),
         lambda b, n: lz4.block.decompress(b, uncompressed_size=n)),
        ("zstd3", zstandard.ZstdCompressor(level=3).compress, None),
    ]:
        zctx = zstandard.ZstdDecompressor() if name == "zstd3" else None
        cbytes = t_c = t_d = fallback = 0
        for s in samples:
            t0 = time.perf_counter_ns()
            c = comp(s)
            t1 = time.perf_counter_ns()
            if name == "lz4":
                d = decomp(c, len(s))
            else:
                d = zctx.decompress(c, max_output_size=max(len(s), 1))
            t2 = time.perf_counter_ns()
            assert d == s
            t_c += t1 - t0; t_d += t2 - t1
            if len(c) >= len(s):
                fallback += 1; cbytes += len(s)   # plain-tag fallback
            else:
                cbytes += len(c)
        red = 100 * (1 - cbytes / plain) if plain else 0.0
        mbs_c = plain / (t_c / 1e9) / 1e6
        mbs_d = plain / (t_d / 1e9) / 1e6
        print(f"{label:22s} {name:6s} plain {plain/1e6:9.1f} MB -> "
              f"{cbytes/1e6:9.1f} MB  ({red:5.1f}% smaller)  "
              f"fallback {100*fallback/len(samples):5.1f}% of units  "
              f"comp {mbs_c:7.1f} MB/s  decomp {mbs_d:7.1f} MB/s")

def fs_mode(root):
    for ushift in (17, 16):
        samples = []
        nfiles = 0
        for dirpath, _dirs, files in os.walk(root):
            for fn in files:
                p = os.path.join(dirpath, fn)
                try:
                    st = os.lstat(p)
                    if not stat.S_ISREG(st.st_mode) or st.st_size == 0:
                        continue
                    with open(p, "rb") as f:
                        data = f.read()
                except OSError:
                    continue
                nfiles += 1
                for ci in range(0, len(data), CHUNK):   # store chunking
                    samples.extend(units(data[ci:ci + CHUNK], ushift))
        print(f"# {nfiles} files, {len(samples)} units of {1 << ushift} B")
        measure(samples, f"fs unit={1 << (ushift - 10)}KiB")

def mem_mode():
    # realistic-ish interpreter working set, then self-dump anonymous pages
    import json, sqlite3, urllib.request, email, http.server  # noqa
    objs = [{str(i): list(range(50))} for i in range(200000)]
    blob = [bytes(range(256)) * 64] * 2000
    _ = json.dumps(objs[:100])
    pages = []
    zero = 0
    with open("/proc/self/maps") as m, open("/proc/self/mem", "rb", 0) as mem:
        for line in m:
            parts = line.split()
            if len(parts) != 5 or parts[1] != "rw-p":   # no pathname = anonymous
                continue
            lo, hi = (int(x, 16) for x in parts[0].split("-"))
            mem.seek(lo)
            data = mem.read(hi - lo)
            for off in range(0, len(data), 4096):
                pg = data[off:off + 4096]
                if len(pg) < 4096:
                    continue
                if pg == b"\0" * 4096:
                    zero += 1
                else:
                    pages.append(pg)
    total = len(pages) + zero
    print(f"# anon pages: {total} ({zero} zero = {100*zero/max(total,1):.1f}% "
          f"deduped to the zero record)")
    measure(pages, "mem unit=4KiB")

if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "fs":
        fs_mode(sys.argv[2])
    elif len(sys.argv) == 2 and sys.argv[1] == "mem":
        mem_mode()
    else:
        sys.exit("usage: s0-cas-ratio.py fs <root> | mem")

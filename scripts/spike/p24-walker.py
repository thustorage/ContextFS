#!/usr/bin/env python3
"""p24 walker: canonical recursive-listing hash of a tree (merged-view oracle).

Usage: p24-walker.py <ROOT> [out-file]

Line format (one per entry, sorted):
  relpath|type|mode|uid|gid|size|sha256(content)|link-target|hlink|xattr-pairs|mtime-ns
  type: f=regular d=dir l=symlink; hlink: g<N> group for st_nlink>1 regulars
  (first-occurrence index — the RELATION is compared, never raw inode values);
  xattr-pairs: sorted name=hexlist, comma-joined; dir lines carry no mtime
  (created-dir mtimes are clock-bound per side; dir-mtime fidelity is checked
  in the harvest manifest instead).
Compare strips uid/gid (fields 4-5) — guest runs as root, host reference as
the caller.

Excludes /proc /sys /dev /run and the output file itself.
"""
import hashlib
import os
import stat
import sys

# /opt/agentstate is harness-injected: fc_fixture.sh refreshes guest-init.sh /
# replay_driver.py into the source tree on every run, so those mtimes drift
# ahead of the pre-built base image — a fixture-refresh artifact, not a
# harvest-fidelity question. Excluded on both sides.
# /tmp/mergelist.txt: exists only in the guest (post-walk) and the harvested
# reconstruction (it rides the upper), never in the logical reference.
EXCLUDE = {'/proc', '/sys', '/dev', '/run', '/opt/agentstate', '/tmp/mergelist.txt'}


def main():
    root = sys.argv[1]
    out = sys.argv[2] if len(sys.argv) > 2 else ''
    lines = []
    groups = {}  # st_ino -> group index, st_nlink>1 regular files only
    # the merged overlayfs view loses sub-ms mtime precision (measured
    # 2026-08-17: a 0.123456789s pin reads back 0.123456s through the guest's
    # overlay while the host copy keeps full ns) — record ms-rounded mtimes
    # on every side so the streams are comparable
    def ms(ns):
        return (ns // 1_000_000) * 1_000_000
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        filenames.sort()
        rel = os.path.relpath(dirpath, root)
        rel = '' if rel == '.' else '/' + rel
        if rel in EXCLUDE:
            dirnames[:] = []
            continue
        for name in sorted(dirnames + filenames):
            path = os.path.join(dirpath, name)
            rp = rel + '/' + name
            if rp in EXCLUDE:
                continue
            if out and os.path.abspath(path) == os.path.abspath(out):
                continue
            try:
                st = os.lstat(path)
            except FileNotFoundError:
                continue
            mode = format(stat.S_IMODE(st.st_mode), '04o')
            try:
                xas = ','.join('%s=%s' % (k, os.getxattr(path, k, follow_symlinks=False).hex())
                               for k in sorted(os.listxattr(path, follow_symlinks=False)))
            except OSError:
                xas = '-'
            if stat.S_ISLNK(st.st_mode):
                lines.append('%s|l|%s|%d|%d|0||%s|-|%s|%d'
                             % (rp, mode, st.st_uid, st.st_gid, os.readlink(path),
                                xas, ms(st.st_mtime_ns)))
            elif stat.S_ISDIR(st.st_mode):
                lines.append('%s|d|%s|%d|%d|0||-|-|%s|0'
                             % (rp, mode, st.st_uid, st.st_gid, xas))
            elif stat.S_ISREG(st.st_mode):
                h = hashlib.sha256()
                with open(path, 'rb') as f:
                    for chunk in iter(lambda: f.read(1 << 20), b''):
                        h.update(chunk)
                hl = '-'
                if st.st_nlink > 1:
                    if st.st_ino not in groups:
                        groups[st.st_ino] = 'g%d' % len(groups)
                    hl = groups[st.st_ino]
                lines.append('%s|f|%s|%d|%d|%d|%s|-|%s|%s|%d'
                             % (rp, mode, st.st_uid, st.st_gid, st.st_size,
                                h.hexdigest(), hl, xas, ms(st.st_mtime_ns)))
    stream = '\n'.join(lines) + '\n'
    # uid/gid-normalized twin: the guest runs as root, the host reference as
    # the caller — cross-side equality is judged on NG; full-stream uid/gid
    # fidelity is checked separately against the harvest manifest.
    ng = ['|'.join(l.split('|')[:3] + ['N', 'N'] + l.split('|')[5:]) for l in lines]
    stream_ng = '\n'.join(ng) + '\n'
    if out:
        with open(out, 'w') as f:
            f.write(stream)
    print('WALK_SHA=%s WALK_SHA_NG=%s entries=%d'
          % (hashlib.sha256(stream.encode()).hexdigest(),
             hashlib.sha256(stream_ng.encode()).hexdigest(), len(lines)))


main()

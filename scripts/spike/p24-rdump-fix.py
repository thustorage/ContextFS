#!/usr/bin/env python3
"""p24-rdump-fix: unprivileged image->tree materialization with exact
symlink mtimes AND hardlink groups. debugfs `rdump` recreates content,
modes, and file mtimes faithfully but stamps SYMLINKS with the current
time and breaks HARDLINKS into independent files (both measured
2026-08-17). This wrapper rdumps, then re-applies both relations from one
batched `debugfs -f` stat pass over the image.

Usage: p24-rdump-fix.py <image> <dest-dir>   (dest must exist)
"""
import os
import re
import subprocess
import sys

MTIME_RE = re.compile(r'^ mtime: 0x([0-9a-f]+):([0-9a-f]+)', re.M)


def main():
    img, dest = sys.argv[1], sys.argv[2]
    r = subprocess.run(['debugfs', '-R', 'rdump / %s' % dest, img],
                       capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit('rdump failed: %s%s' % (r.stdout, r.stderr))
    # rdump's chown attempts fail unprivileged (cosmetic only — uid/gid are
    # out of the comparison streams); any other stderr line is loud
    for line in (r.stdout + r.stderr).splitlines():
        if line and 'changing ownership' not in line and 'debugfs 1.' not in line:
            print('rdump note: %s' % line, file=sys.stderr)

    links = []
    regulars = []
    for dirpath, dirnames, filenames in os.walk(dest):
        dirnames.sort()
        filenames.sort()
        for name in sorted(dirnames + filenames):
            p = os.path.join(dirpath, name)
            if os.path.islink(p):
                links.append('/' + os.path.relpath(p, dest))
            elif os.path.isfile(p):
                regulars.append('/' + os.path.relpath(p, dest))
    todo = links + regulars
    if not todo:
        print('RDUMP_FIX_OK symlinks=0 hardlinks=0')
        return
    cmds = os.path.join(dest, '.rdump-fix.cmds')
    with open(cmds, 'w') as f:
        for p in todo:
            f.write('stat "%s"\n' % p)  # quoted: paths can contain spaces
    r = subprocess.run(['debugfs', '-f', cmds, img], capture_output=True, text=True)
    os.remove(cmds)
    if r.returncode != 0:
        sys.exit('stat batch failed: %s%s' % (r.stdout, r.stderr))

    # blocks are anchored by the command echo: `debugfs: stat <path>`
    blocks = re.split(r'^debugfs: stat ', r.stdout, flags=re.M)[1:]
    if len(blocks) != len(todo):
        sys.exit('stat batch returned %d blocks for %d paths'
                 % (len(blocks), len(todo)))
    ino_re = re.compile(r'^Inode: (\d+)', re.M)
    links_re = re.compile(r'^Links: (\d+)', re.M)
    by_ino = {}
    linkset = set(links)
    for path, block in zip(todo, blocks):
        echoed = block.split('\n', 1)[0].strip().strip('"')
        if echoed != path:
            sys.exit('block order mismatch: %r vs %r' % (echoed, path))
        mt = MTIME_RE.search(block)
        ino = int(ino_re.search(block).group(1))
        nlink = int(links_re.search(block).group(1))
        if path in linkset:  # symlink: restore the recorded mtime
            if not mt:
                sys.exit('no mtime in stat block for %s' % path)
            extra = int(mt.group(2), 16)
            ns = int(mt.group(1), 16) * 10**9 + (extra >> 2)
            os.utime(os.path.join(dest, path.lstrip('/')), ns=(ns, ns),
                     follow_symlinks=False)
        elif nlink > 1:  # regular: candidate for a hardlink group
            by_ino.setdefault(ino, []).append(path)
    relinked = 0
    for ino, paths in by_ino.items():
        paths.sort()
        canon = paths[0]
        for other in paths[1:]:
            os.remove(os.path.join(dest, other.lstrip('/')))
            os.link(os.path.join(dest, canon.lstrip('/')),
                    os.path.join(dest, other.lstrip('/')))
            relinked += 1
    print('RDUMP_FIX_OK symlinks=%d hardlinks=%d' % (len(links), relinked))


main()

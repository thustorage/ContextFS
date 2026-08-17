#!/usr/bin/env python3
"""p24 harvest: state-merge extraction of an overlayfs UPPER ext4 image,
host-side, unprivileged, via debugfs.

Usage: p24-harvest.py <upper.img> --upper-dir <name> --apply-to <dir>
                      --work <dir> --manifest <json> [--check-against <walk>]

The overlayfs end-state is a pure function of the upper's contents:
  merged = lower MINUS whiteouts MINUS opaque-shadowed subtrees PLUS upper.
Whiteouts are char 0:0 devices (the only char devices an upper can hold —
the base rootfs carries flattened regular files, v5 lesson); opacity is
trusted.overlay.opaque=y. So the harvest is a state merge, not an op replay:
renames/copy-ups need no detection.

Mechanics: `debugfs -R 'ls -p -l <dir>'` walks (parseable: /ino/mode/uid/gid/
name/size/), `stat` per entry (type/mode/uid/gid/links/mtime ns/xattrs/fast
link dest), `dump` per regular file for content. Spike grade: one debugfs
invocation per command (the spike upper holds tens of entries; Phase 25
batches via -f cmdfile and addresses by <inode> for space-named paths).

Apply order: whiteout deletes -> opaque wipes -> upserts (dirs, then files,
then symlinks, then hardlink seconds). uid/gid never chown'd (unprivileged)
— recorded in the manifest; fidelity vs the guest's own walk is the
--check-against step. Every unparsable entry is a loud failure, never a
skip.
"""
import argparse
import json
import os
import re
import shutil
import stat as statmod
import subprocess
import sys

DEBUGFS = 'debugfs'


def dbg(img, cmd):
    r = subprocess.run([DEBUGFS, '-R', cmd, img], capture_output=True, text=True)
    out = r.stdout
    # debugfs prints its banner on stderr; real errors land on stdout too —
    # the callers' parsers treat anything unparsable as loud failure.
    if r.returncode != 0:
        raise RuntimeError('debugfs %s rc=%d: %s%s' % (cmd, r.returncode, out, r.stderr))
    return out


def ls_dir(img, dpath):
    entries = []
    out = dbg(img, 'ls -p -l "%s"' % dpath)  # quoted: names can hold spaces
    for line in out.splitlines():
        line = line.strip()
        if not line.startswith('/'):
            continue
        parts = [p for p in line.split('/') if p != '']
        if len(parts) < 5:
            raise RuntimeError('unparsable ls line: %r' % line)
        ino, mode, uid, gid = int(parts[0]), int(parts[1], 8), int(parts[2]), int(parts[3])
        name, size = parts[4], int(parts[5]) if len(parts) > 5 and parts[5] else 0
        if name in ('.', '..') or ino == 0:
            continue  # ino 0 = empty directory slot (debugfs prints them)
        entries.append({'ino': ino, 'mode': mode, 'uid': uid, 'gid': gid,
                        'name': name, 'size': size})
    return entries


MTIME_RE = re.compile(r'^ mtime: 0x([0-9a-f]+):([0-9a-f]+)', re.M)
XATTR_RE = re.compile(r'^  (\S+) \(\d+\) = "(.*)"$', re.M)


def stat_entry(img, ppath):
    out = dbg(img, 'stat "%s"' % ppath)
    m = re.search(r'Inode: (\d+)\s+Type: (.+?)\s{2,}Mode:\s+([0-7]+)', out)
    if not m:
        raise RuntimeError('unparsable stat for %s:\n%s' % (ppath, out))
    typ = m.group(2).strip()
    typ = {'character special': 'character', 'block special': 'block'}.get(typ, typ)
    if typ == 'character':
        dm = re.search(r'Device major/minor number: (\d+):(\d+)', out)
        if not dm or (int(dm.group(1)), int(dm.group(2))) != (0, 0):
            raise RuntimeError('non-whiteout char device at %s:\n%s' % (ppath, out))
    uid = int(re.search(r'^User:\s+(\d+)\s+Group:\s+(\d+)', out, re.M).group(1))
    gid = int(re.search(r'^User:\s+(\d+)\s+Group:\s+(\d+)', out, re.M).group(2))
    size = int(re.search(r'Size: (\d+)', out).group(1))
    links = int(re.search(r'Links: (\d+)', out).group(1))
    mt = MTIME_RE.search(out)
    if not mt:
        raise RuntimeError('no mtime in stat for %s' % ppath)
    # debugfs's second hex field is ext4's i_mtime_extra: ns << 2 | epoch
    # (observed: a 123456789 ns pin reads back 493827156 = 123456789 << 2)
    extra = int(mt.group(2), 16)
    if extra & 3:
        raise RuntimeError('mtime epoch bits set (>2038 date?) at %s' % ppath)
    mtime_ns = int(mt.group(1), 16) * 10**9 + (extra >> 2)
    xattrs = {k: v for k, v in XATTR_RE.findall(out)}
    linkdest = None
    fl = re.search(r'Fast link dest: "(.*)"', out)
    if fl:
        linkdest = fl.group(1)
    return {'ino': int(m.group(1)), 'type': typ,
            'mode': int(m.group(3), 8), 'uid': uid, 'gid': gid, 'size': size,
            'nlink': links, 'mtime_ns': mtime_ns, 'xattrs': xattrs,
            'linkdest': linkdest, 'raw': out}


def walk(img, dpath, rel, out):
    for e in ls_dir(img, dpath):
        child_rel = rel + '/' + e['name']
        st = stat_entry(img, dpath + '/' + e['name'])
        st['path'] = child_rel
        out.append(st)
        if st['type'] == 'directory':
            walk(img, dpath + '/' + e['name'], child_rel, out)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('image')
    ap.add_argument('--upper-dir', default='/upper')
    ap.add_argument('--apply-to', required=True)
    ap.add_argument('--work', required=True)
    ap.add_argument('--manifest', required=True)
    ap.add_argument('--check-against')
    args = ap.parse_args()

    img = args.image
    udir = args.upper_dir.rstrip('/')
    os.makedirs(args.work, exist_ok=True)
    cdir = os.path.join(args.work, 'content')
    os.makedirs(cdir, exist_ok=True)

    entries = []
    walk(img, udir, '', entries)
    # the overlayfs workdir is internal scratch — on a killed guest it holds
    # whiteout-staging residue (observed: /work/work/#5 shares its inode with
    # the committed /testbed whiteout). Excluded from the harvest; recorded.
    work_entries = []
    walk(img, '/work', '', work_entries)

    whiteouts, opaque, ups = [], [], []
    for st in entries:
        rel = st['path']  # relative to the upper dir = the merged path
        if st['type'] == 'character':
            # whiteout: the only char device an upper can hold
            whiteouts.append(rel)
            continue
        if st['type'] == 'block':
            raise RuntimeError('unexpected block device in upper: %s' % rel)
        if st['xattrs'].get('trusted.overlay.opaque') == 'y':
            opaque.append(rel)
        ups.append(st)

    # content extraction
    for st in ups:
        if st['type'] == 'regular':
            out = os.path.join(cdir, str(st['ino']))
            dbg(img, 'dump "%s" %s' % (udir + st['path'], out))
            st['content_file'] = out
        elif st['type'] == 'symlink' and st['linkdest'] is None:
            out = os.path.join(cdir, 'link-%d' % st['ino'])
            dbg(img, 'dump "%s" %s' % (udir + st['path'], out))
            with open(out, 'rb') as f:
                st['linkdest'] = f.read().decode()

    root = args.apply_to
    # 1. whiteout deletes
    for rel in whiteouts:
        t = os.path.join(root, rel.lstrip('/'))
        if os.path.isdir(t) and not os.path.islink(t):
            shutil.rmtree(t)
        elif os.path.lexists(t):
            os.remove(t)
    # 2. opaque wipes (the upper dir shadows the lower completely)
    for rel in opaque:
        t = os.path.join(root, rel.lstrip('/'))
        if os.path.isdir(t):
            for name in os.listdir(t):
                c = os.path.join(t, name)
                if os.path.isdir(c) and not os.path.islink(c):
                    shutil.rmtree(c)
                else:
                    os.remove(c)
    # 3. upserts: dirs by depth, then files, then symlinks, then link seconds
    def depth(st):
        return st['path'].count('/')
    seen_ino = {}
    dirs = sorted([s for s in ups if s['type'] == 'directory'], key=depth)
    rest = sorted([s for s in ups if s['type'] != 'directory'], key=depth)
    for st in dirs + rest:
        t = os.path.join(root, st['path'].lstrip('/'))
        if st['type'] == 'directory':
            os.makedirs(t, exist_ok=True)
            os.chmod(t, st['mode'])
        elif st['type'] == 'regular':
            if st['nlink'] > 1 and st['ino'] in seen_ino:
                if os.path.lexists(t):
                    os.remove(t)
                os.link(seen_ino[st['ino']], t)
            else:
                shutil.copyfile(st['content_file'], t)
                os.chmod(t, st['mode'])
                if st['nlink'] > 1:
                    seen_ino[st['ino']] = t
            os.utime(t, ns=(st['mtime_ns'], st['mtime_ns']))
        elif st['type'] == 'symlink':
            if os.path.lexists(t):
                os.remove(t)
            os.symlink(st['linkdest'], t)
            os.utime(t, ns=(st['mtime_ns'], st['mtime_ns']), follow_symlinks=False)
        else:
            raise RuntimeError('unhandled entry type %s at %s' % (st['type'], st['path']))
        for k, v in st['xattrs'].items():
            if k.startswith('trusted.'):
                continue  # overlay-internal; recorded in the manifest
            os.setxattr(t, k, v.encode(), follow_symlinks=False)

    manifest = {
        'image': img, 'upper_dir': udir,
        'counts': {'entries': len(entries), 'whiteouts': len(whiteouts),
                   'opaque': len(opaque), 'upserts': len(ups)},
        'whiteouts': whiteouts, 'opaque': opaque,
        'workdir_residue': [{'path': s['path'], 'type': s['type'], 'ino': s['ino']}
                            for s in work_entries],
        'entries': [{'path': s['path'], 'type': s['type'], 'mode': format(s['mode'], '04o'),
                     'uid': s['uid'], 'gid': s['gid'], 'size': s['size'],
                     'nlink': s['nlink'], 'mtime_ns': s['mtime_ns'],
                     'xattrs': s['xattrs'], 'linkdest': s['linkdest'], 'ino': s['ino']}
                    for s in ups],
    }
    with open(args.manifest, 'w') as f:
        json.dump(manifest, f, indent=1)
    with open(os.path.join(args.work, 'stat-raw.log'), 'w') as f:
        for s in ups:
            f.write('=== %s\n%s\n' % (s['path'], s['raw']))

    if args.check_against:
        glines = {}
        with open(args.check_against) as f:
            for line in f:
                parts = line.rstrip('\n').split('|')
                if len(parts) >= 11:
                    glines[parts[0]] = parts
        bad = []
        for s in manifest['entries']:
            if s['path'] == '/tmp/mergelist.txt':
                continue  # the guest walk's own carrier file — excluded there
            g = glines.get(s['path'])
            if not g:
                bad.append((s['path'], 'absent from guest walk'))
                continue
            want = {'f': 'regular', 'd': 'directory', 'l': 'symlink'}[g[1]]
            # manifest mode is 0-padded text like the walker's; dirs carry
            # mtime=0 in the walk (created-dir mtimes are clock-bound per
            # side); file/symlink mtimes compare at the walker's ms record
            # granularity (the merged overlayfs view's precision)
            if s['type'] != want or s['mode'] != g[2] \
                    or [s['uid'], s['gid']] != [int(g[3]), int(g[4])] \
                    or (g[1] != 'd'
                        and (s['mtime_ns'] // 1_000_000) * 1_000_000 != int(g[10])):
                bad.append((s['path'], {'harvest': s, 'guest': g}))
        manifest['metadata_check'] = {'mismatches': len(bad)}
        with open(args.manifest, 'w') as f:
            json.dump(manifest, f, indent=1)
        if bad:
            print('METADATA_MISMATCHES:')
            for pth, d in bad[:20]:
                print(' ', pth, d)
            sys.exit(1)
        print('METADATA_CHECK_OK (%d harvested entries vs guest walk)' % len(manifest['entries']))

    print('HARVEST_OK entries=%d whiteouts=%d opaque=%d upserts=%d'
          % (len(entries), len(whiteouts), len(opaque), len(ups)))


main()

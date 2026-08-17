#!/usr/bin/env python3
"""p24 battery: the deterministic op set for the harvest-fidelity spike.

Runs identically in the guest (ROOT='/', writes land in the overlay upper)
and on the host reference copy (ROOT=<refdir>). Every mutation gets a fixed
mtime so the guest and host results are byte-comparable. uid/gid: the guest
(root) chowns probe/chowned.txt to 1234:5678; the host reference skips that
(PermissionError) — the three-way stream strips uid/gid and the harvest
manifest covers the chown case separately.

Usage: p24-battery.py <ROOT>
"""
import os
import shutil
import sys

ROOT = sys.argv[1]
FIXED_NS = 1577836800123456789  # 2020-01-01T00:00:00.123456789Z


def p(*a):
    return os.path.join(ROOT, *a)


def fix(path):
    os.utime(path, ns=(FIXED_NS, FIXED_NS), follow_symlinks=False)


def main():
    # pin the injected helpers' mtimes — the guest /init cp's them at boot
    # (guest clock), the reference cp's them at run time (host clock)
    for helper in ('tmp/battery.py', 'tmp/walker.py'):
        try:
            os.utime(p(helper), ns=(FIXED_NS, FIXED_NS))
        except FileNotFoundError:
            pass

    # 1. upper-only tree
    os.makedirs(p('probe/newdir/sub'), exist_ok=True)
    with open(p('probe/newdir/sub/fresh.txt'), 'w') as f:
        f.write('fresh content\n')
    fix(p('probe/newdir/sub/fresh.txt'))
    os.chmod(p('probe/newdir/sub/fresh.txt'), 0o640)

    # 2. copy-up by append to a lower file
    with open(p('testbed/README.rst'), 'a') as f:
        f.write('appended-by-battery\n')
    fix(p('testbed/README.rst'))

    # 3. whiteout: delete a lower file
    os.remove(p('testbed/OPENCOLLECTIVE.rst'))

    # 4. whiteout + opaque: delete a lower dir subtree, recreate with new
    #    content (the upper dir must shadow the lower completely)
    shutil.rmtree(p('testbed/doc'))
    os.makedirs(p('testbed/doc/fresh'))
    with open(p('testbed/doc/fresh/only.txt'), 'w') as f:
        f.write('the lower doc/ is gone\n')
    fix(p('testbed/doc/fresh/only.txt'))

    # 5. rename of a lower file (copy-up + whiteout)
    os.rename(p('testbed/LICENSE'), p('testbed/LICENSE.moved'))
    fix(p('testbed/LICENSE.moved'))

    # 6. lower-dir copy-up + delete-original — the end-state shape of a dir
    #    rename on a REDIRECT_DIR-less kernel (plain rename of a lower dir is
    #    EXDEV here: measured on the 6.17.0-35 fixture kernel, 2026-08-17 —
    #    a recorded block-hybrid semantic gap, loud not silent)
    shutil.copytree(p('testbed/changelog'), p('testbed/changelog.moved'), symlinks=True)
    shutil.rmtree(p('testbed/changelog'))

    # 7. truncate-rewrite a lower file
    with open(p('testbed/setup.cfg'), 'w') as f:
        f.write('[battery]\nrewrite = true\n')
    fix(p('testbed/setup.cfg'))

    # 8. hardlink to a lower file (copy-up; upper holds two names, one inode)
    os.link(p('testbed/HOWTORELEASE.rst'), p('probe/howto-hard.txt'))

    # 9. symlink (absolute target string is data, never resolved)
    os.symlink('/testbed/README.rst', p('probe/link'))
    fix(p('probe/link'))

    # 10. xattr on an upper file
    os.setxattr(p('probe/newdir/sub/fresh.txt'), 'user.probe', b'harvest-me')

    # 11. pure-upper rename
    os.rename(p('probe/newdir/sub/fresh.txt'), p('probe/newdir/sub/renamed.txt'))

    # 12. chown probe (guest-only; host reference skips)
    with open(p('probe/chowned.txt'), 'w') as f:
        f.write('ownership fidelity\n')
    fix(p('probe/chowned.txt'))
    try:
        os.chown(p('probe/chowned.txt'), 1234, 5678)
    except PermissionError:
        pass

    # 13. delete an upper-only file (never reaches the harvest — the upper
    #     simply lacks it; guards against harvest inventing entries)
    with open(p('probe/ephemeral.txt'), 'w') as f:
        f.write('gone before the walk\n')
    os.remove(p('probe/ephemeral.txt'))

    print('BATTERY_OK')


main()

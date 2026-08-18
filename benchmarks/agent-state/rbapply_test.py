#!/usr/bin/env python3
"""rbapply host-side bring-up: run the C helper on synthetic manifest+pack
inputs and assert the exact final tree state (content, mode, mtime, xattrs,
symlink targets), plus the loud-failure cases. The in-guest gate is the
reset dig's oracles; this script needs no VM and runs as the host user
(all test uids/gids are the caller's own — chown to self is unprivileged).
"""
import os
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

RBAPPLY = os.environ.get("RBAPPLY", "/tmp/rbapply")
UID, GID = os.getuid(), os.getgid()
NOW = int(time.time())


def build_pack(entries):
    """entries: [(kind, relpath, mode, uid, gid, msec, mnsec, xattrs, content)]
    kind: 0 file / 1 symlink / 2 mkdir — the vfs.rs RB_PACK v1 wire format."""
    out = len(entries).to_bytes(4, "little")
    for (kind, rel, mode, uid, gid, msec, mnsec, xa, content) in entries:
        rb = rel.encode()
        out += bytes([kind])
        out += len(rb).to_bytes(2, "little") + rb
        out += mode.to_bytes(4, "little") + uid.to_bytes(4, "little") + gid.to_bytes(4, "little")
        out += msec.to_bytes(8, "little", signed=True) + mnsec.to_bytes(4, "little")
        out += len(xa).to_bytes(2, "little")
        for name, val in xa:
            nb = name.encode()
            out += len(nb).to_bytes(2, "little") + nb + len(val).to_bytes(4, "little") + val
        out += len(content).to_bytes(8, "little") + content
    return out


def build_pack_v2(ops, entries):
    """v2 (Phase 34): the ordered op section (kind: 0 file / 1 symlink /
    2 mkdir / 3 delete) + the content entries (same layout as v1).
    ops: [(kind, relpath)] in apply order; entries as in build_pack."""
    out = b"RBPK" + (2).to_bytes(4, "little")
    out += len(ops).to_bytes(4, "little")
    for kind, rel in ops:
        rb = rel.encode()
        out += bytes([kind]) + len(rb).to_bytes(2, "little") + rb
    out += len(entries).to_bytes(4, "little")
    for (kind, rel, mode, uid, gid, msec, mnsec, xa, content) in entries:
        rb = rel.encode()
        out += bytes([kind])
        out += len(rb).to_bytes(2, "little") + rb
        out += mode.to_bytes(4, "little") + uid.to_bytes(4, "little") + gid.to_bytes(4, "little")
        out += msec.to_bytes(8, "little", signed=True) + mnsec.to_bytes(4, "little")
        out += len(xa).to_bytes(2, "little")
        for name, val in xa:
            nb = name.encode()
            out += len(nb).to_bytes(2, "little") + nb + len(val).to_bytes(4, "little") + val
        out += len(content).to_bytes(8, "little") + content
    return out


def mkbefore(root: Path):
    (root / "keep.txt").write_text("keep-original")
    os.setxattr(root / "keep.txt", "user.stale", b"x")
    (root / "d").mkdir()
    (root / "d" / "old.txt").write_text("old-old")
    os.setxattr(root / "d" / "old.txt", "user.leftover", b"gone")
    (root / "d" / "sub").mkdir()
    (root / "d" / "sub" / "x.txt").write_text("x")
    (root / "del-dir").mkdir()
    (root / "del-dir" / "gone.txt").write_text("gone")
    (root / "del-file.txt").write_text("gone too")
    (root / "target-link").symlink_to("/nowhere")


def run_helper(root: Path, tsv: str, pack: bytes | None, cp: Path | None = None,
               expect_rc=0):
    base = root.parent
    env = dict(os.environ)
    if pack is not None:
        pp = base / "pack.bin"
        pp.write_bytes(pack)
        env["RBAPPLY_PACK"] = str(pp)
    else:
        env["RBAPPLY_PACK"] = str(base / "no-such-pack")
    if cp is not None:
        env["RBAPPLY_CP"] = str(cp)
    proc = subprocess.run([RBAPPLY], input=tsv.encode(), capture_output=True, env=env)
    if expect_rc == 0 and proc.returncode != 0:
        raise AssertionError(f"helper rc={proc.returncode}: {proc.stderr.decode()}")
    if expect_rc != 0 and proc.returncode == 0:
        raise AssertionError("helper succeeded where failure was required")
    return proc


def mtime_of(p: Path):
    return os.lstat(p).st_mtime_ns


def main():
    # ---- Case 1: pack mode, all four op classes ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t1-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)

    def rel(p):  # pack keys are the absolute path minus the leading slash
        return str(p).lstrip("/")

    entries = [
        (2, rel(root / "newdir"), 0o750, UID, GID, NOW - 100, 12345, [], b""),
        (0, rel(root / "keep.txt"), 0o640, UID, GID, NOW - 50, 999,
         [("user.fresh", b"yes")], b"restored content\n"),
        (0, rel(root / "d" / "old.txt"), 0o600, UID, GID, NOW - 4000, 0, [], b"new-old\n"),
        (0, rel(root / "newdir" / "blob.bin"), 0o644, UID, GID, NOW - 9, 55, [],
         bytes(range(256)) * 40),
        (1, rel(root / "target-link"), 0, UID, GID, NOW - 3, 77, [], b"/etc/motd"),
    ]
    tsv = (
        f"RB\tdelete\t{root}/del-dir\n"
        f"RB\tdelete\t{root}/del-file.txt\n"
        f"RB\tmkdir\t{root}/newdir\t750\t{UID}\t{GID}\t\n"
        f"RB\tfile\t{root}/keep.txt\tuser.fresh=796573\n"
        f"RB\tfile\t{root}/d/old.txt\t\n"
        f"RB\tfile\t{root}/newdir/blob.bin\t\n"
        f"RB\tsymlink\t{root}/target-link\t{UID}\t{GID}\t\n"
    )
    proc = run_helper(root, tsv, build_pack(entries))
    out = proc.stdout.decode()
    assert out.strip() == "RBAPPLIED ops=7 pack=1", out
    # deletes
    assert not (root / "del-dir").exists() and not (root / "del-file.txt").exists()
    # mkdir: mode/uid (mtime assertion omitted: a later file op inside the
    # new dir bumps its mtime — the python reference behaves identically)
    st = os.lstat(root / "newdir")
    assert stat.S_ISDIR(st.st_mode) and stat.S_IMODE(st.st_mode) == 0o750
    # file restore: content, mode, mtime, xattr set EXACTLY (stale removed)
    assert (root / "keep.txt").read_bytes() == b"restored content\n"
    st = os.lstat(root / "keep.txt")
    assert stat.S_IMODE(st.st_mode) == 0o640
    assert st.st_mtime_ns == (NOW - 50) * 10**9 + 999
    assert os.getxattr(root / "keep.txt", "user.fresh") == b"yes"
    assert "user.stale" not in os.listxattr(root / "keep.txt")
    # overwrite with xattr removal
    assert (root / "d" / "old.txt").read_bytes() == b"new-old\n"
    assert stat.S_IMODE(os.lstat(root / "d" / "old.txt").st_mode) == 0o600
    assert "user.leftover" not in os.listxattr(root / "d" / "old.txt", follow_symlinks=False)
    # binary content round-trips byte-exact
    assert (root / "newdir" / "blob.bin").read_bytes() == bytes(range(256)) * 40
    # symlink replaced: target, lchown, lutimes
    assert os.readlink(root / "target-link") == "/etc/motd"
    assert mtime_of(root / "target-link") == (NOW - 3) * 10**9 + 77
    # untouched paths keep their state
    assert (root / "d" / "sub" / "x.txt").read_text() == "x"
    print("case 1 (pack, all op classes): OK")

    # ---- Case 2: per-cp mode (no pack) — content from the control plane ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t2-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)
    cp = base / "cp"
    cp.mkdir()
    # the control plane mirrors absolute paths: <cp>/<manifest path>
    cpf = cp / str(root / "cp-file.txt").lstrip("/")
    cpf.parent.mkdir(parents=True)
    cpf.write_text("cp content\n")
    os.chmod(cpf, 0o640)
    os.utime(cpf, ns=((NOW - 7000) * 10**9, (NOW - 7000) * 10**9))
    cpl = cp / str(root / "made" / "ln").lstrip("/")
    cpl.parent.mkdir(parents=True)
    cpl.symlink_to("/tmp/target")
    tsv = (
        f"RB\tdelete\t{root}/del-dir\n"
        f"RB\tmkdir\t{root}/made\t755\t{UID}\t{GID}\tuser.m=bfeedd42\n"
        f"RB\tfile\t{root}/cp-file.txt\t\n"
        f"RB\tsymlink\t{root}/made/ln\t{UID}\t{GID}\t\n"
    )
    proc = run_helper(root, tsv, None, cp=cp)
    assert "ops=4 pack=0" in proc.stdout.decode(), proc.stdout
    assert not (root / "del-dir").exists()
    assert (root / "cp-file.txt").read_bytes() == b"cp content\n"
    st = os.lstat(root / "cp-file.txt")
    assert stat.S_IMODE(st.st_mode) == 0o640  # copy2 semantics: mode+times
    assert st.st_mtime_ns == (NOW - 7000) * 10**9
    assert os.getxattr(root / "made", "user.m") == b"\xbf\xee\xdd\x42"
    assert os.readlink(root / "made" / "ln") == "/tmp/target"
    print("case 2 (per-cp fallback): OK")

    # ---- Case 3: delete-only manifest (the daemon serves no pack) ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t3-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)
    tsv = f"RB\tdelete\t{root}/del-dir\nRB\tdelete\t{root}/del-file.txt\n"
    proc = run_helper(root, tsv, None)
    assert "ops=2 pack=0" in proc.stdout.decode()
    assert not (root / "del-dir").exists() and not (root / "del-file.txt").exists()
    print("case 3 (delete-only): OK")

    # ---- Case 4: truncated pack fails loudly ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t4-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)
    run_helper(root, f"RB\tfile\t{root}/keep.txt\t\n",
               build_pack(entries)[:37], expect_rc=1)
    print("case 4 (truncated pack → loud failure): OK")

    # ---- Case 5: manifest op with no pack entry fails loudly ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t5-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)
    run_helper(root, f"RB\tfile\t{root}/keep.txt\t\n",
               build_pack(entries[:1]), expect_rc=1)
    print("case 5 (missing pack entry → loud failure): OK")

    # ---- Case 6: v2 — the op section IS the manifest (empty stdin) ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t6-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)
    ops = [
        (3, rel(root / "del-dir")),                     # delete
        (2, rel(root / "newdir")),                      # mkdir
        (0, rel(root / "keep.txt")),                    # file
        (0, rel(root / "newdir" / "blob.bin")),         # file (into the new dir)
        (1, rel(root / "target-link")),                 # symlink
    ]
    entries2 = [
        (2, rel(root / "newdir"), 0o750, UID, GID, NOW - 100, 12345, [], b""),
        (0, rel(root / "keep.txt"), 0o640, UID, GID, NOW - 50, 999,
         [("user.fresh", b"yes")], b"restored content\n"),
        (0, rel(root / "newdir" / "blob.bin"), 0o644, UID, GID, NOW - 9, 55, [],
         bytes(range(256)) * 40),
        (1, rel(root / "target-link"), 0, UID, GID, NOW - 3, 77, [], b"/etc/motd"),
    ]
    proc = run_helper(root, "", build_pack_v2(ops, entries2))  # empty manifest
    out = proc.stdout.decode()
    assert out.strip() == "RBAPPLIED ops=5 pack=1", out
    assert not (root / "del-dir").exists()
    assert (root / "newdir" / "blob.bin").read_bytes() == bytes(range(256)) * 40
    assert (root / "keep.txt").read_bytes() == b"restored content\n"
    assert os.getxattr(root / "keep.txt", "user.fresh") == b"yes"
    assert "user.stale" not in os.listxattr(root / "keep.txt")
    assert os.readlink(root / "target-link") == "/etc/motd"
    assert stat.S_IMODE(os.lstat(root / "newdir").st_mode) == 0o750
    print("case 6 (v2: op section drives, empty stdin): OK")

    # ---- Case 7: v2 delete-only (op section alone, zero content entries) ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t7-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)
    ops = [(3, rel(root / "del-dir")), (3, rel(root / "del-file.txt"))]
    proc = run_helper(root, "", build_pack_v2(ops, []))
    assert "ops=2 pack=1" in proc.stdout.decode()
    assert not (root / "del-dir").exists() and not (root / "del-file.txt").exists()
    print("case 7 (v2 delete-only): OK")

    # ---- Case 8: v2 with an unknown version fails loudly ----
    base = Path(tempfile.mkdtemp(prefix="rbapply-t8-"))
    root = base / "root"
    root.mkdir()
    mkbefore(root)
    bad = bytearray(build_pack_v2([(3, rel(root / "del-file.txt"))], []))
    bad[4:8] = (99).to_bytes(4, "little")
    run_helper(root, "", bytes(bad), expect_rc=1)
    print("case 8 (unknown v2 version → loud failure): OK")

    print("ALL RBAPPLY CASES PASS")


if __name__ == "__main__":
    main()

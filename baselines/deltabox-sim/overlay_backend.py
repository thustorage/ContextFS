# SPDX-License-Identifier: Apache-2.0
"""DeltaFS-sim: overlay-snapshot filesystem backend for deltabox-sim.

Simulates DeltaBox's DeltaFS (runtime hot layer switching over XFS reflink)
with a stock kernel: checkpoint/rollback reconfigure the overlay layer stack
via rename + fresh mount + umount -l + mount --move. All operations are
metadata-only; no file data is copied on the state path.

Layout under `root`:
    base/            read-only lower (canonical instance rootfs)
    upper/           active writable upper
    layers/<label>/  frozen uppers, one per checkpoint label
    work/<seq>/      per-mount overlayfs workdirs
    ws               the live workspace mountpoint
    stage            staging mountpoint for a freshly assembled stack
    forks/<child>/   per-child workspaces for the fanout shape
    manifests/<label>.json   freeze-time manifest (D2 deviation detector)
    index.json       snapshot index: label -> {lowers, parent, seq}

Deviation D1 (vs the paper): the layer switch is a remount+move (a few ms,
grows with lower-chain depth), not the 1.66 ms kernel ioctl. Deviation D2:
a pre-checkpoint open fd keeps writing into the detached old upper instead
of re-resolving into the new one; freeze manifests detect and count it.
"""

import json
import os
import shutil
import subprocess
import time

MOUNT = "/bin/mount"
UMOUNT = "/bin/umount"


def _run(argv):
    p = subprocess.run(argv, capture_output=True, text=True)
    if p.returncode != 0:
        raise RuntimeError(f"{argv[0]} failed ({p.returncode}): {p.stderr.strip()}")


def _sanitize(label):
    safe = "".join(c if (c.isalnum() or c in "-_.") else "_" for c in label)
    if not safe or safe in (".", ".."):
        raise ValueError(f"bad label: {label!r}")
    return safe


class OverlayBackend:
    def __init__(self, root, base_src=None):
        """Create or open a backend rooted at `root`.

        On first creation, `base_src` (a host directory) is bind-copied
        (cp -a) into root/base unless root/base already exists.
        """
        self.root = os.path.abspath(root)
        self.base = os.path.join(self.root, "base")
        self.upper = os.path.join(self.root, "upper")
        self.layers = os.path.join(self.root, "layers")
        self.work = os.path.join(self.root, "work")
        self.ws = os.path.join(self.root, "ws")
        self.stage = os.path.join(self.root, "stage")
        self.forks = os.path.join(self.root, "forks")
        self.manifests = os.path.join(self.root, "manifests")
        self._index_path = os.path.join(self.root, "index.json")
        self._seq = 0

        fresh = not os.path.exists(self._index_path)
        for d in (self.base, self.layers, self.work, self.ws, self.stage,
                  self.forks, self.manifests):
            os.makedirs(d, exist_ok=True)
        if fresh:
            if base_src:
                _run(["/bin/cp", "-a", base_src + "/.", self.base])
            os.makedirs(self.upper, exist_ok=True)
            self._index = {"snapshots": {}, "head_stack": [self.base]}
            self._save_index()
            self._mount(self._current_stack(), self.upper, self.ws)
        else:
            self._index = json.load(open(self._index_path))
            # derive the mount seq from durable state, not just the index:
            # harness adapters drive this module from short-lived
            # per-call processes, and two mounts sharing a workdir corrupt
            # each other's copy-ups (overlayfs workdirs are per-mount)
            seqs = [s["seq"] for s in self._index["snapshots"].values()]
            seqs += [int(d) for d in os.listdir(self.work) if d.isdigit()]
            self._seq = max(seqs, default=0)
            if not self._is_mounted(self.ws):
                os.makedirs(self.upper, exist_ok=True)
                self._mount(self._current_stack(), self.upper, self.ws)

    # ------------------------------------------------------------- mounts

    def _is_mounted(self, path):
        with open("/proc/self/mounts") as fh:
            return any(line.split()[1] == path for line in fh)

    def _mount(self, lowers, upper, target):
        """Assemble an overlay mount (lowers top-most first) at target."""
        self._seq += 1
        workdir = os.path.join(self.work, str(self._seq))
        os.makedirs(workdir, exist_ok=True)
        opts = "lowerdir=%s,upperdir=%s,workdir=%s" % (
            ":".join(lowers), upper, workdir)
        _run([MOUNT, "-t", "overlay", "overlay", "-o", opts, target])

    def _switch(self, lowers, upper):
        """Atomically move a freshly assembled stack onto the workspace.

        Stage-mount, lazily detach the old mount, then move. Open fds keep
        the old (detached) mount alive — that is deviation D2, watched by
        the freeze manifests.
        """
        self._mount(lowers, upper, self.stage)
        _run([UMOUNT, "-l", self.ws])
        _run([MOUNT, "--move", self.stage, self.ws])
        self._index["head_stack"] = list(lowers)
        self._save_index()

    def _current_stack(self):
        return list(self._index["head_stack"])

    def _save_index(self):
        tmp = self._index_path + ".tmp"
        with open(tmp, "w") as fh:
            json.dump(self._index, fh, indent=1)
        os.replace(tmp, self._index_path)

    # ---------------------------------------------------------- snapshots

    def checkpoint(self, label):
        """Freeze the active upper as a read-only lower; install a fresh one.

        Returns the switch latency in microseconds (measured, D1-raw).
        """
        label = _sanitize(label)
        if label in self._index["snapshots"]:
            raise ValueError(f"snapshot exists: {label}")
        frozen = os.path.join(self.layers, label)
        t0 = time.monotonic_ns()
        os.rename(self.upper, frozen)
        os.makedirs(self.upper)
        stack = [frozen] + self._current_stack()
        self._switch(stack, self.upper)
        lat_us = (time.monotonic_ns() - t0) // 1000
        self._index["snapshots"][label] = {
            "lowers": stack,
            "parent": None,  # filled by orchestrator's search-tree view
            "seq": self._seq,
        }
        self._save_index()
        self._write_manifest(label, frozen)
        return lat_us

    def rollback(self, label):
        """Switch the workspace back to snapshot `label`'s exact stack.

        The active upper (everything written since) is discarded. Returns
        the switch latency in microseconds (measured, D1-raw).
        """
        label = _sanitize(label)
        snap = self._index["snapshots"].get(label)
        if snap is None:
            raise ValueError(f"unknown snapshot: {label}")
        t0 = time.monotonic_ns()
        trash = os.path.join(self.root, "trash")
        os.makedirs(trash, exist_ok=True)
        os.rename(self.upper, os.path.join(trash, f"upper-{self._seq}"))
        os.makedirs(self.upper)
        self._switch(list(snap["lowers"]), self.upper)
        lat_us = (time.monotonic_ns() - t0) // 1000
        return lat_us

    # -------------------------------------------------------------- forks

    def fork_attach(self, label, child_id):
        """Per-child workspace: private fresh upper over the shared frozen
        stack of snapshot `label` (the paper's Topology A — lowers and page
        cache are shared across children, uppers are private)."""
        label = _sanitize(label)
        snap = self._index["snapshots"].get(label)
        if snap is None:
            raise ValueError(f"unknown snapshot: {label}")
        cdir = os.path.join(self.forks, _sanitize(child_id))
        os.makedirs(cdir, exist_ok=True)
        upper = os.path.join(cdir, "upper")
        ws = os.path.join(cdir, "ws")
        os.makedirs(upper, exist_ok=True)
        os.makedirs(ws, exist_ok=True)
        self._mount(list(snap["lowers"]), upper, ws)
        return ws

    def fork_detach(self, child_id, keep=False):
        cdir = os.path.join(self.forks, _sanitize(child_id))
        ws = os.path.join(cdir, "ws")
        if self._is_mounted(ws):
            _run([UMOUNT, "-l", ws])
        if not keep:
            shutil.rmtree(cdir, ignore_errors=True)

    # ------------------------------------------------------ D2 manifests

    def _write_manifest(self, label, frozen):
        man = {}
        for dirpath, _dirnames, filenames in os.walk(frozen):
            for fn in filenames:
                p = os.path.join(dirpath, fn)
                try:
                    st = os.lstat(p)
                except FileNotFoundError:
                    continue
                man[os.path.relpath(p, frozen)] = [st.st_size, st.st_mtime_ns]
        with open(os.path.join(self.manifests, label + ".json"), "w") as fh:
            json.dump(man, fh)

    def check_frozen(self, label):
        """D2 detector: diff the frozen layer against its freeze manifest.
        Returns a list of post-freeze mutations (empty means clean)."""
        label = _sanitize(label)
        frozen = os.path.join(self.layers, label)
        with open(os.path.join(self.manifests, label + ".json")) as fh:
            man = json.load(fh)
        bad = []
        for dirpath, _dirnames, filenames in os.walk(frozen):
            for fn in filenames:
                p = os.path.join(dirpath, fn)
                rel = os.path.relpath(p, frozen)
                try:
                    st = os.lstat(p)
                except FileNotFoundError:
                    bad.append(("vanished", rel))
                    continue
                if rel not in man:
                    bad.append(("new-file-in-frozen-layer", rel))
                elif man[rel] != [st.st_size, st.st_mtime_ns]:
                    bad.append(("mutated-after-freeze", rel))
        return bad

    # ------------------------------------------------------------- misc

    def storage_bytes(self):
        """Physical bytes of the mutable store (excludes base/).
        -x: never descend into the mounted views (forks/<cid>/ws is a
        live overlay mount; walking it would count the shared base tree
        once per child — measured on the agent-state harness fanout arm)."""
        total = 0
        for sub in ("upper", "layers", "forks"):
            p = subprocess.run(["/usr/bin/du", "-sbx", os.path.join(self.root, sub)],
                               capture_output=True, text=True)
            if p.returncode == 0:
                total += int(p.stdout.split()[0])
        return total

    def snapshot_labels(self):
        return list(self._index["snapshots"].keys())

    def unregister(self, label):
        """Drop a snapshot from the index (keeps the layer, which may be
        part of the live stack). Used by the checkpoint-abort path."""
        self._index["snapshots"].pop(_sanitize(label), None)
        self._save_index()

    def close(self):
        for cid in os.listdir(self.forks):
            self.fork_detach(cid)
        if self._is_mounted(self.ws):
            _run([UMOUNT, "-l", self.ws])

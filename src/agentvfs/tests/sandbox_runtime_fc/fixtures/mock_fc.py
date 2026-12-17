#!/usr/bin/env python3
"""Minimal serial-protocol stand-in for a Firecracker guest in mock tests.

Reads host commands from stdin (the serial FIFO), writes guest markers to
stdout (captured into guest.log). HTTP API behavior lives in the Rust mock
server bound at fc.sock; this process only keeps the FC PID alive and speaks
the guest drain/GO protocol.
"""
import os
import select
import signal
import sys
import time

running = True
buffer = b""


def _stop(*_args):
    global running
    running = False


signal.signal(signal.SIGTERM, _stop)
signal.signal(signal.SIGINT, _stop)


def out(line):
    os.write(1, (line + "\n").encode())


def read_line(timeout):
    global buffer
    deadline = time.monotonic() + timeout
    while running:
        if b"\n" in buffer:
            line, buffer = buffer.split(b"\n", 1)
            return line.decode(errors="replace").strip()
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return None
        ready, _, _ = select.select([0], [], [], min(remaining, 0.05))
        if not ready:
            continue
        try:
            chunk = os.read(0, 4096)
        except BlockingIOError:
            continue
        if not chunk:
            time.sleep(0.005)
            continue
        buffer += chunk
    return None


def read_mode():
    try:
        with open("mock-fc-mode", "r", encoding="utf-8") as handle:
            return handle.read().strip()
    except OSError:
        return "normal"


def main():
    files = {}
    counter = 0
    out("FC1_GUEST_READY")
    while running:
        line = read_line(0.2)
        if line is None:
            continue
        parts = line.split()
        if not parts:
            continue
        cmd = parts[0]
        if cmd == "PING":
            out("GUEST_PONG")
        elif cmd == "WRITE":
            path = parts[1] if len(parts) > 1 else ""
            value = " ".join(parts[2:])
            files[path] = value
            out(f"WRITE_ACK {path}")
        elif cmd == "READ":
            path = parts[1] if len(parts) > 1 else ""
            out(f"READ_ACK {path} {files.get(path, '<missing>')}")
        elif cmd == "DRAIN":
            seq = parts[1] if len(parts) > 1 else ""
            mode = read_mode()
            if mode == "drain-no-ack":
                continue
            counter += 1
            out(f"RBDRAIN_SYNCED seq={seq} n={counter}")
            goline = read_line(5.0)
            if goline is None:
                if not running:
                    break
                out(f"RBDRAIN_WATCHDOG fired=1 seq={seq}")
                continue
            gparts = goline.split()
            mode = read_mode()
            if len(gparts) >= 2 and gparts[0] == "GO" and gparts[1] == seq:
                if mode == "go-watchdog":
                    out(f"RBDRAIN_WATCHDOG fired=1 seq={seq}")
                elif mode == "go-bad":
                    out(f"GO_BAD seq={seq} line={goline}")
                else:
                    out(f"GO_ACK seq={seq} lin={gparts[3] if len(gparts) > 3 else ''}")
            else:
                out(f"GO_BAD seq={seq} line={goline}")
        elif cmd == "EXIT":
            out("GUEST_EXIT")
            break


if __name__ == "__main__":
    main()
    sys.exit(0)

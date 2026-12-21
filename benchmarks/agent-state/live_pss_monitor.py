#!/usr/bin/env python3
"""Phase 0 live full-process-tree PSS monitor.

Samples /proc every 50 ms by default and accounts the canonical sandbox
roles: firecracker, nydusd, memsnap (memserve), server (control_server),
uvm-ublk-daemon and agentvfs-repo (authority). Every sample carries the
PID/PPID/role/comm detail, with each PID counted once, plus aggregated
per-role and total PSS/RSS. The summary records the peak sample of each
role independently, the total peak sample, and the peak process list.

Usage:
  python3 live_pss_monitor.py --match /mnt/disk/sandboxes --out live.jsonl \
      --interval 0.05 --stop-file stop
"""
import argparse
import datetime
import json
import os
import signal
import time
from pathlib import Path

SAMPLE_SCHEMA_VERSION = "phase0-pss-sample-v1"
SUMMARY_SCHEMA_VERSION = "phase0-pss-summary-v1"

CANONICAL_ROLES = (
    "firecracker",
    "nydusd",
    "memsnap",
    "server",
    "uvm-ublk-daemon",
    "agentvfs-repo",
)

ROLE_ALIASES = {
    "firecracker": "firecracker",
    "nydusd": "nydusd",
    "memsnap": "memsnap",
    "memserve": "memsnap",
    "server": "server",
    "control_server": "server",
    "agentvfs-sandbox": "server",
    "agentvfs-sandbo": "server",
    "uvm-ublk-daemon": "uvm-ublk-daemon",
    "uvm-ublk-daemo": "uvm-ublk-daemon",
    "ublk": "uvm-ublk-daemon",
    "agentvfs-repo": "agentvfs-repo",
    "agentvfs": "agentvfs-repo",
    "authority": "agentvfs-repo",
}

_SMAPS_KEYS = {"Pss", "Rss", "Private_Clean", "Private_Dirty"}


def _utc_now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(
        timespec="milliseconds").replace("+00:00", "Z")


def _read_bytes(path, limit=None):
    try:
        with open(path, "rb") as handle:
            return handle.read(limit) if limit is not None else handle.read()
    except OSError:
        return None


def _read_text(path, limit=None):
    data = _read_bytes(path, limit)
    if data is None:
        return None
    return data.decode("utf-8", "replace")


def _readlink(path):
    try:
        return os.readlink(path)
    except OSError:
        return ""


def _strip_deleted(name):
    if name.endswith(" (deleted)"):
        return name[:-10]
    return name


def _basename(value):
    if value is None:
        return ""
    if isinstance(value, (bytes, bytearray)):
        text = os.fsdecode(value)
    else:
        text = str(value)
    text = _strip_deleted(text).strip()
    if not text:
        return ""
    return text.rsplit("/", 1)[-1]


def role_for_name(name):
    """Map a comm/exe/argv0 basename to a canonical role (or None)."""
    if not name:
        return None
    key = name.strip().lower()
    if key in ROLE_ALIASES:
        return ROLE_ALIASES[key]
    if key.startswith("uvm-ublk"):
        return "uvm-ublk-daemon"
    if key.startswith("agentvfs-repo"):
        return "agentvfs-repo"
    if key.startswith("firecracker"):
        return "firecracker"
    if key.startswith("nydusd"):
        return "nydusd"
    if key.startswith("memsnap") or key.startswith("memserve"):
        return "memsnap"
    if key.startswith("control_server"):
        return "server"
    return None


def resolve_role(comm, exe=None, argv0=None):
    for candidate in (comm, _basename(exe), _basename(argv0)):
        role = role_for_name(candidate)
        if role:
            return role
    return None


def _read_ppid(stat_path):
    text = _read_text(stat_path, 4096)
    if not text:
        return None
    end = text.rfind(")")
    if end < 0:
        return None
    parts = text[end + 1:].split()
    if len(parts) < 2:
        return None
    try:
        return int(parts[1])
    except ValueError:
        return None


def _parse_smaps(text):
    values = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, rest = line.split(":", 1)
        key = key.strip()
        if key not in _SMAPS_KEYS:
            continue
        fields = rest.split()
        if not fields:
            continue
        try:
            kb = int(fields[0])
        except ValueError:
            continue
        values[key] = kb * 1024
    if "Pss" not in values and "Rss" not in values:
        return None
    return {
        "pss_bytes": int(values.get("Pss", 0)),
        "rss_bytes": int(values.get("Rss", 0)),
        "private_bytes": int(values.get("Private_Clean", 0)
                             + values.get("Private_Dirty", 0)),
    }


def _resolve_matches(matches):
    result = []
    for value in matches or []:
        if value is None:
            continue
        text = str(value)
        if text:
            result.append(text)
    return result


def _scope_matches(cmdline, cwd, exe, matches):
    if not matches:
        return True
    blob = cmdline if isinstance(cmdline, bytes) else (cmdline or "").encode()
    blob = (blob + b"\0"
            + (cwd or "").encode("utf-8", "replace")
            + b"\0"
            + (exe or "").encode("utf-8", "replace"))
    return any(match.encode("utf-8", "replace") in blob for match in matches)


def dedupe_processes(processes):
    seen = set()
    unique = []
    for process in processes:
        pid = process.get("pid")
        if pid in seen:
            continue
        seen.add(pid)
        unique.append(process)
    return sorted(unique, key=lambda item: (
        item.get("pid") is None,
        item.get("pid") if isinstance(item.get("pid"), int) else 0))


def sample_processes(proc_root="/proc", matches=None):
    """Return deduped process detail for one /proc sample."""
    matches = _resolve_matches(matches)
    proc = Path(proc_root)
    try:
        entries = [entry for entry in proc.iterdir() if entry.name.isdigit()]
    except OSError:
        return []
    entries.sort(key=lambda entry: int(entry.name))
    processes = []
    for entry in entries:
        pid = int(entry.name)
        comm = (_read_text(entry / "comm", 256) or "").strip()
        cmdline = _read_bytes(entry / "cmdline", 1 << 20) or b""
        tokens = cmdline.split(b"\0")
        argv0 = tokens[0] if tokens and tokens[0] else None
        exe = _readlink(entry / "exe")
        cwd = _readlink(entry / "cwd")
        role = resolve_role(comm, exe, argv0)
        if role is None:
            continue
        if not _scope_matches(cmdline, cwd, exe, matches):
            continue
        smaps_text = _read_text(entry / "smaps_rollup", 4 << 20)
        if smaps_text is None:
            continue
        values = _parse_smaps(smaps_text)
        if values is None:
            continue
        processes.append({
            "pid": pid,
            "ppid": _read_ppid(entry / "stat"),
            "comm": comm,
            "role": role,
            "pss_bytes": values["pss_bytes"],
            "rss_bytes": values["rss_bytes"],
            "private_bytes": values["private_bytes"],
        })
    return dedupe_processes(processes)


def group_processes(processes):
    roles = {}
    total = {"count": 0, "pss_bytes": 0, "rss_bytes": 0}
    for process in dedupe_processes(processes):
        role = process.get("role") or "unknown"
        entry = roles.setdefault(
            role, {"count": 0, "pss_bytes": 0, "rss_bytes": 0})
        pss = int(process.get("pss_bytes", 0))
        rss = int(process.get("rss_bytes", 0))
        entry["count"] += 1
        entry["pss_bytes"] += pss
        entry["rss_bytes"] += rss
        total["count"] += 1
        total["pss_bytes"] += pss
        total["rss_bytes"] += rss
    return roles, total


def _round_ms(value):
    rounded = round(float(value), 3)
    if rounded == int(rounded):
        return int(rounded)
    return rounded


def build_sample_row(processes, sample_seq, elapsed_ms, ts_unix_ms,
                     interval_ms):
    processes = dedupe_processes(processes)
    roles, total = group_processes(processes)
    groups = {role: dict(values) for role, values in roles.items()}
    groups["total"] = dict(total)
    return {
        "schema_version": SAMPLE_SCHEMA_VERSION,
        "sample_seq": int(sample_seq),
        "elapsed_ms": _round_ms(elapsed_ms),
        "ts_mono_ms": _round_ms(elapsed_ms),
        "ts_unix_ms": int(ts_unix_ms),
        "interval_ms": interval_ms,
        "processes": processes,
        "roles": {role: dict(values) for role, values in roles.items()},
        "total": dict(total),
        "groups": groups,
    }


def _new_role_peak():
    return {
        "pss_bytes": 0,
        "rss_bytes": 0,
        "count": 0,
        "elapsed_ms": None,
        "sample_seq": None,
        "pids": [],
    }


def new_tracker():
    return {
        "sample_count": 0,
        "nonempty_samples": 0,
        "peak": None,
        "total_peak": _new_role_peak(),
        "role_peaks": {role: _new_role_peak() for role in CANONICAL_ROLES},
        "max_firecracker_count": 0,
    }


def _row_roles_total(row):
    roles = row.get("roles")
    total = row.get("total")
    if not isinstance(roles, dict) or not isinstance(total, dict):
        groups = row.get("groups") if isinstance(row.get("groups"), dict) else {}
        if not isinstance(roles, dict):
            roles = {key: value for key, value in groups.items()
                     if key != "total" and isinstance(value, dict)}
        if not isinstance(total, dict):
            total = groups.get("total")
        if not isinstance(total, dict):
            total = {
                "count": sum(int(v.get("count", 0)) for v in roles.values()),
                "pss_bytes": sum(int(v.get("pss_bytes", 0))
                                 for v in roles.values()),
                "rss_bytes": sum(int(v.get("rss_bytes", 0))
                                 for v in roles.values()),
            }
    return roles, total


def normalize_sample_row(row):
    if not isinstance(row, dict):
        return None
    normalized = dict(row)
    roles, total = _row_roles_total(row)
    normalized["roles"] = {key: dict(value) for key, value in roles.items()}
    normalized["total"] = dict(total)
    groups = {key: dict(value) for key, value in roles.items()}
    groups["total"] = dict(total)
    normalized["groups"] = groups
    if not isinstance(normalized.get("processes"), list):
        normalized["processes"] = []
    if "elapsed_ms" in normalized and "ts_mono_ms" not in normalized:
        normalized["ts_mono_ms"] = normalized["elapsed_ms"]
    return normalized


def observe_row(tracker, row):
    if not isinstance(row, dict):
        return
    if not isinstance(row.get("roles"), dict) or not isinstance(
            row.get("total"), dict):
        row = normalize_sample_row(row)
        if row is None:
            return
    tracker["sample_count"] += 1
    roles = row["roles"]
    total = row["total"]
    processes = row.get("processes") or []
    firecracker_count = int((roles.get("firecracker") or {}).get("count", 0))
    if firecracker_count > tracker["max_firecracker_count"]:
        tracker["max_firecracker_count"] = firecracker_count
    total_count = int(total.get("count", 0))
    total_pss = int(total.get("pss_bytes", 0))
    if total_count <= 0:
        return
    tracker["nonempty_samples"] += 1
    elapsed_ms = row.get("elapsed_ms", row.get("ts_mono_ms"))
    sample_seq = row.get("sample_seq")
    if (tracker["peak"] is None
            or total_pss > int((tracker["peak"].get("total") or {}).get(
                "pss_bytes", 0))):
        tracker["peak"] = row
    total_peak = tracker["total_peak"]
    if total_peak["sample_seq"] is None or total_pss > total_peak["pss_bytes"]:
        tracker["total_peak"] = {
            "pss_bytes": total_pss,
            "rss_bytes": int(total.get("rss_bytes", 0)),
            "count": total_count,
            "elapsed_ms": elapsed_ms,
            "sample_seq": sample_seq,
            "pids": sorted(int(process["pid"]) for process in processes
                           if isinstance(process.get("pid"), int)),
        }
    for role in sorted(set(CANONICAL_ROLES) | set(roles)):
        entry = roles.get(role)
        if not entry or int(entry.get("count", 0)) <= 0:
            continue
        pss = int(entry.get("pss_bytes", 0))
        peak = tracker["role_peaks"].get(role)
        if peak is None:
            peak = tracker["role_peaks"][role] = _new_role_peak()
        if peak["sample_seq"] is None or pss > peak["pss_bytes"]:
            pids = sorted(int(process["pid"]) for process in processes
                          if process.get("role") == role
                          and isinstance(process.get("pid"), int))
            tracker["role_peaks"][role] = {
                "pss_bytes": pss,
                "rss_bytes": int(entry.get("rss_bytes", 0)),
                "count": int(entry.get("count", 0)),
                "elapsed_ms": elapsed_ms,
                "sample_seq": sample_seq,
                "pids": pids,
            }


def _summary_from_tracker(tracker, matches, interval_ms, *, scope=None,
                          stop_reason=None, started_at=None, ended_at=None,
                          elapsed_ms=None):
    role_peaks = {}
    for role in CANONICAL_ROLES:
        role_peaks[role] = dict(tracker["role_peaks"].get(role)
                                or _new_role_peak())
    for role in sorted(tracker["role_peaks"]):
        if role not in role_peaks:
            role_peaks[role] = dict(tracker["role_peaks"][role])
    has_peak = tracker["peak"] is not None
    return {
        "schema_version": SUMMARY_SCHEMA_VERSION,
        "generated_at": _utc_now(),
        "started_at": started_at,
        "ended_at": ended_at,
        "elapsed_ms": _round_ms(elapsed_ms) if elapsed_ms is not None else None,
        "stop_reason": stop_reason,
        "scope": scope,
        "matches": _resolve_matches(matches),
        "interval_ms": interval_ms,
        "sample_count": tracker["sample_count"],
        "nonempty_samples": tracker["nonempty_samples"],
        "peak": tracker["peak"],
        "total_peak": dict(tracker["total_peak"]) if has_peak else None,
        "role_peaks": role_peaks,
        "max_firecracker_count": tracker["max_firecracker_count"],
    }


def summarize_rows(rows, matches=None, interval=None, *, scope=None,
                   stop_reason=None, started_at=None, ended_at=None,
                   elapsed_ms=None):
    """Compute the stable summary shape from an iterable of sample rows."""
    tracker = new_tracker()
    for index, row in enumerate(rows):
        if isinstance(row, dict) and "sample_seq" not in row:
            row = dict(row)
            row["sample_seq"] = index
        observe_row(tracker, row)
    interval_ms = _round_ms(interval * 1000.0) if interval is not None else None
    return _summary_from_tracker(
        tracker, matches or [], interval_ms, scope=scope,
        stop_reason=stop_reason, started_at=started_at, ended_at=ended_at,
        elapsed_ms=elapsed_ms)


def default_summary_path(out_path):
    return Path(out_path).with_suffix(".summary.json")


def run_monitor(proc_root="/proc", matches=None, out_path=None,
                summary_path=None, seconds=600.0, interval=0.05,
                stop_file=None, idle_stop_seconds=5.0, max_samples=0,
                scope=None, clock=time.monotonic, wall_clock=time.time,
                sleep_fn=time.sleep, sample_fn=None, stop_requested=None):
    matches = _resolve_matches(matches)
    out_path = Path(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    summary_path = (Path(summary_path) if summary_path is not None
                    else default_summary_path(out_path))
    summary_path.parent.mkdir(parents=True, exist_ok=True)
    if sample_fn is None:
        sample_fn = lambda: sample_processes(proc_root, matches)
    if stop_requested is None:
        stop_requested = {"requested": False}
    interval = float(interval)
    if interval <= 0:
        interval = 0.05
    interval_ms = _round_ms(interval * 1000.0)
    stop_file = Path(stop_file) if stop_file is not None else None
    started_at = _utc_now()
    started = clock()
    seen = False
    last_seen = started
    sample_seq = 0
    tracker = new_tracker()
    stop_reason = None
    with out_path.open("w") as output:
        while True:
            if stop_requested.get("requested"):
                stop_reason = "signal"
                break
            if stop_file is not None and stop_file.exists():
                stop_reason = "stop_file"
                break
            elapsed_pre = clock() - started
            if seconds and seconds > 0 and elapsed_pre >= seconds:
                stop_reason = "seconds"
                break
            processes = sample_fn()
            now = clock()
            elapsed_ms = _round_ms(max(0.0, (now - started) * 1000.0))
            row = build_sample_row(
                processes, sample_seq, elapsed_ms,
                int(wall_clock() * 1000.0), interval_ms)
            if row["total"]["count"] > 0:
                seen = True
                last_seen = now
            observe_row(tracker, row)
            output.write(json.dumps(row, separators=(",", ":")) + "\n")
            output.flush()
            sample_seq += 1
            if (idle_stop_seconds and idle_stop_seconds > 0 and seen
                    and (now - last_seen) > idle_stop_seconds):
                stop_reason = "idle"
                break
            if max_samples and sample_seq >= max_samples:
                stop_reason = "max_samples"
                break
            sleep_fn(interval)
    ended_at = _utc_now()
    total_elapsed_ms = max(0.0, (clock() - started) * 1000.0)
    summary = _summary_from_tracker(
        tracker, matches, interval_ms, scope=scope, stop_reason=stop_reason,
        started_at=started_at, ended_at=ended_at, elapsed_ms=total_elapsed_ms)
    summary_path.write_text(json.dumps(summary, indent=2) + "\n")
    return summary


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Phase 0 live full-process-tree PSS monitor")
    parser.add_argument("--match", action="append", default=[],
                        help="substring matched against cmdline/cwd/exe "
                             "(repeatable; omit to match all known roles)")
    parser.add_argument("--out", required=True, type=Path,
                        help="JSONL sample output path")
    parser.add_argument("--summary-out", type=Path,
                        help="summary JSON path (default <out>.summary.json)")
    parser.add_argument("--seconds", type=float, default=600.0,
                        help="wall budget; <=0 means run until stop-file/signal")
    parser.add_argument("--interval", type=float, default=0.05)
    parser.add_argument("--stop-file", type=Path)
    parser.add_argument("--idle-stop-seconds", type=float, default=5.0,
                        help="stop after this long with no matching processes "
                             "once any were seen (0 disables)")
    parser.add_argument("--max-samples", type=int, default=0)
    parser.add_argument("--proc-root", type=Path, default=Path("/proc"))
    parser.add_argument("--scope")
    parser.add_argument("--quiet", action="store_true")
    args = parser.parse_args(argv)
    stop_flag = {"requested": False}

    def _on_signal(_signum, _frame):
        stop_flag["requested"] = True

    previous = {}
    for signum in (signal.SIGTERM, signal.SIGINT):
        try:
            previous[signum] = signal.signal(signum, _on_signal)
        except (ValueError, OSError):
            pass
    try:
        summary = run_monitor(
            proc_root=args.proc_root, matches=args.match, out_path=args.out,
            summary_path=args.summary_out, seconds=args.seconds,
            interval=args.interval, stop_file=args.stop_file,
            idle_stop_seconds=args.idle_stop_seconds,
            max_samples=args.max_samples, scope=args.scope,
            stop_requested=stop_flag)
    finally:
        for signum, handler in previous.items():
            try:
                signal.signal(signum, handler)
            except (ValueError, OSError):
                pass
    if not args.quiet:
        print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

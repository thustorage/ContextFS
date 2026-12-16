#!/usr/bin/env python3
"""Phase 0 measurement driver / evidence aggregator.

Thin wrapper around harness.py plus a deterministic aggregator that folds the
raw Phase 0 artifacts into a stable phase0-evidence.json:

  - phase0-events.jsonl   (timing0 adapter spans/point events; optional here)
  - phase0-watch.jsonl    (timing0 watcher dispatch events)
  - prepare.json / prepare-baseline.json / summary.json
  - verbs-detail.jsonl   (or perop.csv fallback)
  - split-legs.log       (AGENTVFS_SPLIT_TIMING_LOG)
  - stderr logs          ("memstore open: X ms ..." lines)
  - live PSS samples + summary (live_pss_monitor.py)

The legacy_baseline and runtime_path evidence classes are kept strictly
separate; the output records measurements only and never claims a
performance improvement. Run `--help` for the CLI.

Usage:
  python3 phase0_measure.py --cell-dir OUT/CELL [--evidence-out FILE]
  python3 phase0_measure.py --adapter agentvfs-fc --instance ID --shape linear \
      --out-dir /mnt/disk/... --kind legacy_baseline
"""
import argparse
import ast
import csv
import datetime
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
DEFAULT_HARNESS = HERE / "harness.py"
DEFAULT_MONITOR = HERE / "live_pss_monitor.py"
DEFAULT_OUT_DIR = Path("/mnt/disk/pando-sandbox-runtime-phase0")
ADAPTER_FC_SOURCE = HERE / "adapters_fc.py"

ENV_PROVENANCE_ALLOWLIST = frozenset({
    "AENV_DEPS_PATH", "AENV_HOME_PATH",
    "AS_CUMULATIVE", "AS_CUMULATIVE_STORE",
    "AGENTVFS_AGENTVFS_REPO_BIN", "AGENTVFS_CENSUS_DIR",
    "AGENTVFS_FC_ASYNC_HARVEST", "AGENTVFS_FC_ASYNC_LAND",
    "AGENTVFS_FC_BIN", "AGENTVFS_FC_BLOCK",
    "AGENTVFS_FC_BLOCK_UPPER_MB", "AGENTVFS_FC_BUILD_DEBOUNCE_MS",
    "AGENTVFS_FC_BUILD_PACER", "AGENTVFS_FC_CAPTURE_DIR",
    "AGENTVFS_FC_CENSUS", "AGENTVFS_FC_CKPT",
    "AGENTVFS_FC_DAX", "AGENTVFS_FC_DAX_EXCLUDES",
    "AGENTVFS_FC_DAX_PREFIXES", "AGENTVFS_FC_DAX_SHARED_CACHE",
    "AGENTVFS_FC_DAX_WINDOW", "AGENTVFS_FC_FAMILY_SERVE",
    "AGENTVFS_FC_FIXTURE", "AGENTVFS_FC_FORK_PSS",
    "AGENTVFS_FC_FULL_EVERY", "AGENTVFS_FC_FUSE_TIMEOUT",
    "AGENTVFS_FC_HUGEPAGES", "AGENTVFS_FC_INITRD",
    "AGENTVFS_FC_KEEP", "AGENTVFS_FC_KERNEL",
    "AGENTVFS_FC_LAZY_BUILD", "AGENTVFS_FC_LAND_AT_RESUME",
    "AGENTVFS_FC_LIVE", "AGENTVFS_FC_LIVE_FADV",
    "AGENTVFS_FC_LIVE_PREFAULT", "AGENTVFS_FC_LIVE_REWARM",
    "AGENTVFS_FC_POOL", "AGENTVFS_FC_PREFETCH",
    "AGENTVFS_FC_PREFAULT", "AGENTVFS_FC_PROBE",
    "AGENTVFS_FC_PROBE_DRIVE", "AGENTVFS_FC_PROBE_RW",
    "AGENTVFS_FC_RBAPPLY", "AGENTVFS_FC_RBDRAIN",
    "AGENTVFS_FC_REQUEST_QUEUES", "AGENTVFS_FC_RESTORE",
    "AGENTVFS_FC_ROLLBACK", "AGENTVFS_FC_SANDBOX_BASE",
    "AGENTVFS_FC_SERVE_HINTS", "AGENTVFS_FC_SERVE_PREFAULT",
    "AGENTVFS_FC_SETTLED_BASELINE", "AGENTVFS_FC_SIBLING_ECHO",
    "AGENTVFS_FC_STORE_BASE", "AGENTVFS_FC_TRACK",
    "AGENTVFS_MEM_OPEN_TIMING", "AGENTVFS_MEM_SPARSE",
    "AGENTVFS_MEMSNAP_BIN", "AGENTVFS_NYDUSD_BIN",
    "AGENTVFS_PHASE0_EVENTS", "AGENTVFS_PHASE0_METRICS",
    "AGENTVFS_PHASE0_WATCH", "AGENTVFS_REPO_BIN",
    "AGENTVFS_SANDBOX_RUNTIME", "AGENTVFS_SPLIT_TIMING_LOG",
    "AGENTVFS_STORE_DUMP_BIN", "AGENTVFS_STORE_VERSION",
    "AGENTVFS_STORE_ZSTD", "AGENTVFS_UPSTREAM_NYDUSD",
    "AGENTVFS_CENSUS", "AGENTVFS_CENSUS_DIR",
    "AGENTVFS_LIVE_REWARM", "AGENTVFS_FC_P0_OUT_DIR",
})
SENSITIVE_ENV_SUBSTRINGS = (
    "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "AUTH", "KEY",
)
ADAPTER_BINARY_ASSIGNMENTS = (
    ("FC", "firecracker", "AGENTVFS_FC_BIN"),
    ("NYDUSD", "nydusd", "AGENTVFS_NYDUSD_BIN"),
    ("MEMSNAP", "memsnap", "AGENTVFS_MEMSNAP_BIN"),
    ("STORE_DUMP", "store_dump", "AGENTVFS_STORE_DUMP_BIN"),
)
ADAPTER_FIXTURE_ASSIGNMENT = ("FIX", "AGENTVFS_FC_FIXTURE")
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))
import live_pss_monitor as pss_monitor  # noqa: E402

SCHEMA_VERSION = "phase0-evidence-v1"
EVIDENCE_KINDS = ("legacy_baseline", "runtime_path")
PSS_CANONICAL_ROLES = pss_monitor.CANONICAL_ROLES

MAX_HASH_BYTES = 256 << 20
MAX_LINE_COUNT_BYTES = 32 << 20

KNOWN_STAGE_NAMES = {
    # prepare
    "prepare", "fixture_check", "uffd_check", "sandbox_setup", "cfg_write",
    "nydusd_start", "block_prepare", "fc_start", "fc_config", "boot_wait",
    "pool_spawn", "settled_wait", "baseline", "baseline_pause_patch",
    "baseline_snapshot_create", "baseline_resume_patch",
    "baseline_store_dump", "baseline_split", "baseline_store_du",
    # checkpoint
    "checkpoint", "pause_patch", "block_capture", "block_checkpoint",
    "snapshot_create", "runtime_prepare", "dirty_fetch", "live_memfd",
    "prefault", "capture_split", "file_split", "present_census",
    "resume_patch", "runtime_publish", "store_du", "fs_checkpoint",
    "resume_fence",
    # rollback
    "rollback", "fs_rollback_api", "kill_active", "pool_claim",
    "serve_claim", "pin_rollback_api", "block_rebind", "snapshot_load",
    "go_write", "mem_depth_promote", "drain_wait", "block_land",
    "inplace_rollback_api", "rb_chunks", "apply_wait",
    # fork
    "fork", "setup", "family_serve", "child_spawn", "child_load",
    "spawn_join", "go", "children_wait", "child_done", "family_serve_wait",
    # point events
    "pause_window",
}

STANDARD_EVENT_KEYS = {
    "ts", "phase", "event", "label", "duration_us", "labels", "mode",
    "idx", "done_us", "done", "wedged", "breakdown",
    "full_pause_window_us", "paused_interval_us", "seq", "verb",
}

PAUSE_BREAKDOWN_KEYS = (
    "pause_patch", "snapshot_create", "runtime_prepare", "dirty_fetch",
    "prefault", "capture_split", "file_split", "present_census",
    "resume_patch", "fs_checkpoint",
)

SPLIT_TAG_ORDER = (
    "map_guest_mem", "parent_head", "present_set", "meta", "hash_walk",
    "walk_misses", "assemble_hashes", "assemble_recs", "commit",
)

WATCH_EVENT_NAMES = (
    "event_yield", "handler_start", "handler_end", "respond_start",
    "respond_end", "post_verb_start", "post_verb_end", "next_loop",
)

STORE_VERSION_MODES = {
    "2": {"compress": False, "identity_v4": False, "compacted": False},
    "3": {"compress": True, "identity_v4": False, "compacted": False},
    "4": {"compress": False, "identity_v4": True, "compacted": False},
    "5": {"compress": True, "identity_v4": True, "compacted": False},
    "6": {"compress": False, "identity_v4": False, "compacted": True},
    "7": {"compress": True, "identity_v4": False, "compacted": True},
    "8": {"compress": False, "identity_v4": True, "compacted": True},
    "9": {"compress": True, "identity_v4": True, "compacted": True},
}

ENV_BINARY_MAP = (
    ("firecracker", ("AGENTVFS_FC_BIN",)),
    ("nydusd", ("AGENTVFS_NYDUSD_BIN",)),
    ("memsnap", ("AGENTVFS_MEMSNAP_BIN",)),
    ("store_dump", ("AGENTVFS_STORE_DUMP_BIN",)),
    ("agentvfs-repo", ("AGENTVFS_AGENTVFS_REPO_BIN", "AGENTVFS_REPO_BIN")),
)
EXTRA_ENV_BINARY_MAP = (
    ("upstream_nydusd", ("AGENTVFS_UPSTREAM_NYDUSD",)),
)
FC_FIXTURE_RULES = {
    "agentvfs-fc": ("instance", ""),
    "osworld-agentvfs-fc": ("fixed", "osworld-desktop"),
    "tb-agentvfs-fc": ("prefix", "tb-"),
    "ta-agentvfs-fc": ("prefix", "ta-"),
    "cg-agentvfs-fc": ("prefix", "cg-"),
    "ab-agentvfs-fc": ("prefix", "ab-"),
}

EXPECTED_EVIDENCE_ROLES = (
    "perop", "verbs_detail", "cell_summary", "prepare", "prepare_baseline",
    "phase0_events", "phase0_watch", "split_legs", "pss_samples",
    "pss_summary",
)


def _utc_now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(
        timespec="milliseconds").replace("+00:00", "Z")


def _normalize_key(value):
    text = re.sub(r"[^a-z0-9]+", "_", str(value).lower()).strip("_")
    return text


def _round_num(value, digits=3):
    if value is None:
        return None
    if isinstance(value, bool):
        return value
    try:
        number = round(float(value), digits)
    except (TypeError, ValueError):
        return value
    if number == int(number):
        return int(number)
    return number


def _is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _sha256_file(path, chunk_size=4 << 20):
    digest = hashlib.sha256()
    size = 0
    with open(path, "rb") as handle:
        while True:
            chunk = handle.read(chunk_size)
            if not chunk:
                break
            size += len(chunk)
            digest.update(chunk)
    return digest.hexdigest(), size


def _hash_path(path):
    p = Path(path)
    base = {"path": str(p), "exists": p.exists()}
    if not p.exists():
        base.update({"type": None, "sha256": None, "size_bytes": None,
                     "error": "not found"})
        return base
    if p.is_symlink() and not p.is_file():
        try:
            target = os.readlink(p)
        except OSError as error:
            base.update({"type": "symlink", "sha256": None,
                         "size_bytes": None, "error": str(error)})
            return base
        digest = hashlib.sha256(
            ("symlink:" + target).encode("utf-8")).hexdigest()
        base.update({"type": "symlink", "sha256": digest,
                     "size_bytes": len(target)})
        return base
    if p.is_file():
        try:
            digest, size = _sha256_file(p)
        except OSError as error:
            base.update({"type": "file", "sha256": None, "size_bytes": None,
                         "error": str(error)})
            return base
        base.update({"type": "file", "sha256": digest, "size_bytes": size})
        return base
    if p.is_dir():
        manifest_entries = []
        file_count = 0
        total_size = 0
        errors = []
        for root, dirs, names in os.walk(p):
            dirs.sort()
            names.sort()
            root_path = Path(root)
            for name in names:
                file_path = root_path / name
                rel = file_path.relative_to(p).as_posix()
                try:
                    if file_path.is_symlink():
                        target = os.readlink(file_path)
                        digest = hashlib.sha256(
                            ("symlink:" + target).encode("utf-8")).hexdigest()
                        size = len(target)
                        kind = "symlink"
                    elif file_path.is_file():
                        digest, size = _sha256_file(file_path)
                        kind = "file"
                    else:
                        continue
                except OSError as error:
                    errors.append(f"{rel}: {error}")
                    continue
                file_count += 1
                total_size += size
                manifest_entries.append(
                    (rel, f"{kind}\0{rel}\0{size}\0{digest}"))
        manifest_entries.sort(key=lambda item: item[0])
        lines = [entry for _, entry in manifest_entries]
        manifest = hashlib.sha256(
            ("\n".join(lines) + ("\n" if lines else "")).encode("utf-8")
        ).hexdigest()
        base.update({
            "type": "dir",
            "sha256": manifest,
            "hash_mode": "sorted-file-manifest-sha256",
            "file_count": file_count,
            "size_bytes": total_size,
        })
        if errors:
            base["errors"] = errors[:20]
            base["error_count"] = len(errors)
        return base
    base.update({"type": "other", "sha256": None, "size_bytes": None})
    return base


def _parse_named_path(spec):
    text = str(spec)
    if "=" in text:
        name, path = text.split("=", 1)
        if name and "/" not in name and "\\" not in name:
            return _normalize_key(name), path
    p = Path(text)
    name = _normalize_key(p.name) or "input"
    return name, text


def _collect_named_hashes(items):
    result = {}
    for name in sorted(items):
        result[name] = _hash_path(items[name])
    return result


def _load_adapter_fc_defaults():
    defaults = {}
    errors = []
    try:
        source = ADAPTER_FC_SOURCE.read_text()
    except OSError as error:
        return defaults, [f"adapter source {ADAPTER_FC_SOURCE}: {error}"]
    try:
        tree = ast.parse(source)
    except SyntaxError as error:
        return defaults, [f"adapter source parse error: {error}"]
    nodes = {}
    for statement in tree.body:
        if isinstance(statement, ast.Assign):
            for target in statement.targets:
                if isinstance(target, ast.Name):
                    nodes[target.id] = statement.value
    assignments = [name for name, _, _ in ADAPTER_BINARY_ASSIGNMENTS]
    assignments.append(ADAPTER_FIXTURE_ASSIGNMENT[0])
    for name in assignments:
        node = nodes.get(name)
        if node is None:
            errors.append(
                f"adapters_fc.py missing default assignment {name}")
            continue
        inner = node
        if (isinstance(inner, ast.Call) and isinstance(inner.func, ast.Name)
                and inner.func.id == "Path" and inner.args):
            inner = inner.args[0]
        env_key = None
        default = None
        if (isinstance(inner, ast.Call)
                and isinstance(inner.func, ast.Attribute)
                and inner.func.attr == "get" and len(inner.args) >= 2):
            try:
                env_key = ast.literal_eval(inner.args[0])
                default = ast.literal_eval(inner.args[1])
            except (ValueError, SyntaxError) as error:
                errors.append(
                    f"adapters_fc.py {name} default unsupported: {error}")
                continue
        if not isinstance(env_key, str) or not isinstance(default, str):
            errors.append(
                f"adapters_fc.py {name} default is not an os.environ.get"
                " string literal")
            continue
        defaults[name] = {"env_key": env_key, "default": default}
    return defaults, errors


def resolve_adapter_default_inputs(adapter, instance, env):
    info = {
        "applicable": _uses_fc_adapter_defaults(adapter),
        "source": str(ADAPTER_FC_SOURCE),
        "binaries": {},
        "fixtures": {},
        "errors": [],
    }
    if not info["applicable"]:
        return info
    parsed, errors = _load_adapter_fc_defaults()
    info["errors"].extend(errors)
    for assign_name, role, _fallback_env in ADAPTER_BINARY_ASSIGNMENTS:
        entry = parsed.get(assign_name)
        if entry is None:
            info["binaries"][role] = None
            info["errors"].append(
                f"unresolved adapter default for binary {role}"
                f" ({assign_name})")
            continue
        value = env.get(entry["env_key"])
        info["binaries"][role] = value if value else entry["default"]
    assign_name = ADAPTER_FIXTURE_ASSIGNMENT[0]
    entry = parsed.get(assign_name)
    fixture_rule = FC_FIXTURE_RULES.get(str(adapter)) if adapter else None
    if fixture_rule is None:
        message = (
            f"unsupported derived FC adapter fixture rule for {adapter}; "
            "cannot resolve default fixture")
        info["fixtures"]["root"] = None
        info["fixture_error"] = message
        info["errors"].append(message)
    elif entry is None:
        info["fixtures"]["root"] = None
        info["fixture_error"] = (
            f"unresolved adapter default for fixture ({assign_name})")
        info["errors"].append(info["fixture_error"])
    else:
        base = env.get(entry["env_key"]) or entry["default"]
        rule_kind, rule_value = fixture_rule
        if rule_kind == "fixed":
            info["fixtures"]["root"] = str(Path(base) / rule_value)
        else:
            if instance:
                name = (str(instance) if rule_kind == "instance"
                        else f"{rule_value}{instance}")
                info["fixtures"]["root"] = str(Path(base) / name)
            else:
                message = (
                    f"adapter fixture default {base} is per-instance; "
                    "provide instance or --fixture")
                info["fixtures"]["root"] = None
                info["fixture_base"] = base
                info["fixture_error"] = message
                info["errors"].append(message)
    return info


def _unresolved_input():
    return {
        "path": None, "exists": False, "type": None, "sha256": None,
        "size_bytes": None,
        "error": "adapter default unresolved (see provenance.default_inputs)",
    }


def collect_provenance_inputs(env, binary_specs=None, fixture_specs=None,
                              adapter=None, instance=None):
    resolved = resolve_adapter_default_inputs(adapter, instance, env)
    binary_items = {}
    if resolved["applicable"]:
        for role, path in sorted(resolved["binaries"].items()):
            binary_items[role] = path
    for role, keys in ENV_BINARY_MAP:
        if role in binary_items:
            continue
        for key in keys:
            value = env.get(key)
            if value:
                binary_items[role] = value
                break
    for role, keys in EXTRA_ENV_BINARY_MAP:
        for key in keys:
            value = env.get(key)
            if value:
                binary_items[role] = value
                break
    for spec in binary_specs or []:
        name, path = _parse_named_path(spec)
        binary_items[name] = path
    binaries = {}
    for name in sorted(binary_items):
        path = binary_items[name]
        binaries[name] = _unresolved_input() if path is None else _hash_path(path)
    fixture_items = {}
    fixture_base = resolved.get("fixture_base")
    unresolved_fixture_names = {
        name for name, path in resolved["fixtures"].items() if path is None}
    if resolved["applicable"]:
        for name, path in sorted(resolved["fixtures"].items()):
            fixture_items[name] = path
    elif env.get("AGENTVFS_FC_FIXTURE"):
        fixture_items["root"] = env["AGENTVFS_FC_FIXTURE"]
    if env.get("AGENTVFS_FC_KERNEL"):
        fixture_items["kernel"] = env["AGENTVFS_FC_KERNEL"]
    if env.get("AGENTVFS_FC_INITRD"):
        fixture_items["initrd"] = env["AGENTVFS_FC_INITRD"]
    for spec in fixture_specs or []:
        name, path = _parse_named_path(spec)
        fixture_items[name] = path
    fixtures = {}
    fixture_error = resolved.get("fixture_error")
    for name in sorted(fixture_items):
        path = fixture_items[name]
        if path is None:
            entry = _unresolved_input()
            if fixture_error:
                entry["error"] = fixture_error
            if fixture_base and name in unresolved_fixture_names:
                entry["path"] = fixture_base
                entry["exists"] = Path(fixture_base).exists()
            fixtures[name] = entry
        else:
            fixtures[name] = _hash_path(path)
    missing_inputs = []
    for kind, mapping in (("binary", binaries), ("fixture", fixtures)):
        for name in sorted(mapping):
            entry = mapping[name]
            if not entry.get("exists"):
                missing_inputs.append({
                    "kind": kind,
                    "name": name,
                    "path": entry.get("path"),
                    "error": entry.get("error"),
                })
    default_inputs = {
        "adapter": adapter,
        "applicable": resolved["applicable"],
        "source": resolved["source"],
        "errors": resolved["errors"],
    }
    return binaries, fixtures, default_inputs, missing_inputs


def collect_binaries(env, specs=None):
    binaries, _, _, _ = collect_provenance_inputs(
        env, binary_specs=specs)
    return binaries


def collect_fixtures(env, specs=None):
    _, fixtures, _, _ = collect_provenance_inputs(
        env, fixture_specs=specs)
    return fixtures


def _collect_host_info():
    uname = os.uname()
    info = {
        "system": uname.sysname,
        "kernel": uname.release,
        "machine": uname.machine,
        "cpus": os.cpu_count(),
    }
    for name, path in (("kvm", "/dev/kvm"),
                       ("userfaultfd", "/dev/userfaultfd")):
        try:
            st = os.stat(path)
            info[name] = {
                "present": True,
                "mode": oct(stat.S_IMODE(st.st_mode)),
                "readable": os.access(path, os.R_OK),
                "writable": os.access(path, os.W_OK),
                "rdev": st.st_rdev,
            }
        except OSError as error:
            info[name] = {
                "present": False,
                "mode": None,
                "readable": False,
                "writable": False,
                "error": str(error),
            }
    try:
        value = Path(
            "/proc/sys/vm/unprivileged_userfaultfd").read_text().strip()
        info["unprivileged_userfaultfd"] = value
    except OSError:
        info["unprivileged_userfaultfd"] = None
    meminfo = {}
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            if ":" not in line:
                continue
            key, rest = line.split(":", 1)
            if key in ("MemTotal", "MemAvailable", "SwapTotal", "SwapFree"):
                fields = rest.split()
                if fields and fields[0].isdigit():
                    meminfo[key] = int(fields[0])
    except OSError:
        pass
    info["meminfo_kb"] = meminfo
    return info


def _run_git(repo_root, args):
    try:
        return subprocess.run(
            ["git", "-C", str(repo_root)] + list(args),
            capture_output=True, text=True, timeout=20)
    except (OSError, subprocess.SubprocessError) as error:
        return error


def collect_git_provenance(repo_root):
    result = {
        "repo_root": str(repo_root) if repo_root is not None else None,
        "available": False,
        "rev": None,
        "branch": None,
        "worktree_clean": None,
        "dirty_files": [],
        "error": None,
    }
    if repo_root is None:
        result["error"] = "repo_root not provided"
        return result
    rev = _run_git(repo_root, ["rev-parse", "HEAD"])
    if isinstance(rev, Exception) or rev.returncode != 0:
        if isinstance(rev, Exception):
            result["error"] = str(rev)
        else:
            result["error"] = (rev.stderr or rev.stdout or "").strip() or "git failed"
        return result
    result["available"] = True
    result["rev"] = rev.stdout.strip() or None
    branch = _run_git(repo_root, ["rev-parse", "--abbrev-ref", "HEAD"])
    if not isinstance(branch, Exception) and branch.returncode == 0:
        result["branch"] = branch.stdout.strip() or None
    status = _run_git(repo_root, ["status", "--porcelain"])
    if not isinstance(status, Exception) and status.returncode == 0:
        dirty = [line for line in status.stdout.splitlines() if line.strip()]
        result["dirty_files"] = dirty
        result["worktree_clean"] = len(dirty) == 0
    else:
        result["worktree_clean"] = None
        if isinstance(status, Exception):
            result["error"] = str(status)
        elif status.stderr.strip():
            result["error"] = status.stderr.strip()
    return result


def _is_sensitive_env_key(key):
    upper = str(key).upper()
    return any(token in upper for token in SENSITIVE_ENV_SUBSTRINGS)


def _env_subset(env):
    """Measurement-only env allowlist; auth/secret values are never emitted."""
    result = {}
    for key in sorted(env):
        if key not in ENV_PROVENANCE_ALLOWLIST:
            continue
        if _is_sensitive_env_key(key):
            continue
        result[key] = env[key]
    return result


def _uses_fc_adapter_defaults(adapter):
    if not adapter:
        return False
    text = str(adapter)
    return text == "agentvfs-fc" or text.endswith("-agentvfs-fc")


def _env_bool(env, key, default=False):
    if key not in env or env.get(key) == "":
        return default
    return str(env[key]).strip().lower() not in ("0", "false", "off", "no")


def _coerce_bool(value):
    if isinstance(value, bool):
        return value
    if isinstance(value, (int, float)):
        return bool(value)
    if isinstance(value, str):
        return value.strip().lower() not in ("0", "false", "off", "no", "")
    return bool(value)


def _read_json_file(path, errors, role="json"):
    if path is None:
        return None
    try:
        return json.loads(Path(path).read_text())
    except (OSError, json.JSONDecodeError) as error:
        errors.append(f"{role}: {path}: {error}")
        return None


def _read_jsonl(path, errors, role="jsonl"):
    if path is None:
        return []
    rows = []
    try:
        text = Path(path).read_text()
    except OSError as error:
        errors.append(f"{role}: {path}: {error}")
        return []
    for line_no, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError as error:
            errors.append(f"{role}: {path}:{line_no}: {error}")
            continue
        if isinstance(value, dict):
            rows.append(value)
        else:
            errors.append(
                f"{role}: {path}:{line_no}: expected JSON object")
    return rows


def _artifact_path_display(path, cell_dir):
    if path is None:
        return None
    p = Path(path)
    try:
        return p.resolve().relative_to(Path(cell_dir).resolve()).as_posix()
    except (OSError, ValueError):
        return str(p)


def resolve_artifacts(cell_dir, env, split_timing_log=None, pss_file=None,
                      pss_summary=None, mem_open_logs=None,
                      discover_pss=True):
    cell = Path(cell_dir)
    run = cell / "run"

    def find(names, extra=None):
        if extra:
            candidate = Path(extra)
            if candidate.is_file():
                return candidate
        for base in (run, cell):
            for name in names:
                candidate = base / name
                if candidate.is_file():
                    return candidate
        return None

    arts = {
        "perop": find(["perop.csv"]),
        "verbs_detail": find(["verbs-detail.jsonl"]),
        "summary": find(["summary.json"]),
        "prepare_baseline": find(["prepare-baseline.json"]),
        "prepare": find(["prepare.json"]),
        "cfg": find(["cfg.json"]),
        "phase0_events": find(
            ["phase0-events.jsonl"],
            env.get("AGENTVFS_PHASE0_EVENTS")),
        "phase0_watch": find(
            ["phase0-watch.jsonl"],
            env.get("AGENTVFS_PHASE0_WATCH")),
        "split_legs": find(
            ["split-legs.log", "split-legs.txt"],
            split_timing_log or env.get("AGENTVFS_SPLIT_TIMING_LOG")),
    }
    pss = None
    if pss_file:
        candidate = Path(pss_file)
        if candidate.is_file():
            pss = candidate
    summary = None
    if pss_summary:
        candidate = Path(pss_summary)
        if candidate.is_file():
            summary = candidate
    if discover_pss:
        if pss is None:
            pss_names = ("live-pss.jsonl", "pss.jsonl", "live.jsonl")
            search = [(cell, pss_names), (run, pss_names)]
            parent = cell.parent
            scoped = (f"{cell.name}.live-pss.jsonl", f"{cell.name}.pss.jsonl")
            if parent and parent != cell:
                search.append((parent, scoped))
                search.append(
                    (parent, ("live-pss.jsonl", "pss.jsonl", "live.jsonl")))
            for base, names in search:
                for name in names:
                    candidate = base / name
                    if candidate.is_file():
                        pss = candidate
                        break
                if pss is not None:
                    break
        if summary is None and pss is not None:
            for candidate in (
                pss.with_suffix(".summary.json"),
                pss.parent / f"{pss.stem}.summary.json",
            ):
                if candidate.is_file():
                    summary = candidate
                    break
        if summary is None:
            parent = cell.parent
            candidates = [
                cell / "live-pss.summary.json",
                run / "live-pss.summary.json",
                cell / "pss.summary.json",
                cell / "live.summary.json",
                run / "live.summary.json",
            ]
            if parent and parent != cell:
                candidates += [
                    parent / f"{cell.name}.live-pss.summary.json",
                    parent / f"{cell.name}.pss.summary.json",
                    parent / "live-pss.summary.json",
                    parent / "pss.summary.json",
                    parent / "live.summary.json",
                ]
            for candidate in candidates:
                if candidate.is_file():
                    summary = candidate
                    break
    arts["pss_samples"] = pss
    arts["pss_summary"] = summary
    extra_logs = []
    for value in mem_open_logs or []:
        candidate = Path(value)
        if candidate.is_file():
            extra_logs.append(candidate)
    arts["mem_open_logs"] = extra_logs
    return arts


def load_verbs(arts, errors):
    rows = _read_jsonl(arts.get("verbs_detail"), errors, "verbs_detail")
    if rows:
        return rows
    perop = arts.get("perop")
    if perop is None:
        return []
    try:
        with open(perop, newline="") as handle:
            reader = csv.DictReader(handle)
            for row in reader:
                raw = {
                    "verb": row.get("verb"),
                    "seq": int(row["seq"]) if (row.get("seq") or "").strip().lstrip("-").isdigit() else row.get("seq"),
                    "latency_us": int(row["latency_us"]) if (row.get("latency_us") or "").strip().lstrip("-").isdigit() else row.get("latency_us"),
                    "store_bytes_delta": int(row["store_bytes_delta"]) if (row.get("store_bytes_delta") or "").strip().lstrip("-").isdigit() else row.get("store_bytes_delta"),
                    "rss_bytes_delta": int(row["rss_bytes_delta"]) if (row.get("rss_bytes_delta") or "").strip().lstrip("-").isdigit() else row.get("rss_bytes_delta"),
                    "status": row.get("status"),
                    "source": "perop.csv",
                }
                rows.append(raw)
    except OSError as error:
        errors.append(f"perop: {perop}: {error}")
    return rows


def _time_value_to_us(value, key):
    if not _is_number(value):
        return None
    number = float(value)
    lower = key.lower()
    if lower.endswith("_ns"):
        return number / 1000.0
    if lower.endswith("_us"):
        return number
    if lower.endswith("_ms"):
        return number * 1000.0
    if lower.endswith("_s") or lower.endswith("_sec") or lower.endswith("_secs"):
        return number * 1_000_000.0
    return number * 1_000_000.0


def _extract_timestamp_us(raw):
    for key in (
        "ts_mono_us", "ts_us", "ts_mono_ms", "ts_ms", "ts_mono_ns",
        "ts_ns", "ts_mono_s", "ts_mono", "monotonic_ts", "monotonic",
        "ts", "t", "time", "timestamp",
    ):
        if key in raw and _is_number(raw[key]):
            return _time_value_to_us(raw[key], key), key
    for key in sorted(raw):
        lower = key.lower()
        if ("mono" in lower or "timestamp" in lower) and _is_number(raw[key]):
            return _time_value_to_us(raw[key], key), key
    return None, None


def _extract_duration_us(raw):
    for key in (
        "duration_us", "dur_us", "elapsed_us", "duration_ms", "dur_ms",
        "elapsed_ms", "duration_ns", "dur_ns", "elapsed_ns", "duration_s",
        "dur_s", "elapsed_s",
    ):
        if key in raw and _is_number(raw[key]):
            number = float(raw[key])
            lower = key.lower()
            if lower.endswith("_ns"):
                number /= 1000.0
            elif lower.endswith("_ms"):
                number *= 1000.0
            elif lower.endswith("_s"):
                number *= 1_000_000.0
            return number, key
    return None, None


POINT_EVENT_NAMES = {"pause_window", "resume_fence", "child_done"}
STAGE_CANONICAL_NAMES = {"nydusd": "nydusd_start", "fc": "fc_start"}


def _event_action(event_key):
    if not event_key:
        return "", "point"
    if event_key in POINT_EVENT_NAMES:
        return event_key, "point"
    if event_key in ("start", "begin", "enter", "phase_start", "phase_begin"):
        return "", "start"
    if event_key in ("end", "finish", "complete", "exit", "done",
                     "phase_end", "phase_complete"):
        return "", "end"
    for suffix, action in (
        ("_start", "start"), ("_begin", "start"), ("_end", "end"),
        ("_finish", "end"), ("_complete", "end"), ("_done", "end"),
    ):
        if event_key.endswith(suffix) and len(event_key) > len(suffix):
            return event_key[:-len(suffix)], action
    return event_key, "point"


def _phase_family(phase):
    if not phase:
        return "other"
    if "prepare" in phase:
        return "prepare"
    if "checkpoint" in phase or phase in ("ckpt", "verb", "capture", "live"):
        return "checkpoint"
    if "rollback" in phase or "restore" in phase:
        return "rollback"
    if "fork" in phase:
        return "fork"
    if "watch" in phase:
        return "watch"
    return "other"


def normalize_event(raw, line_no):
    phase_raw = raw.get("phase") or raw.get("group") or ""
    phase = _normalize_key(phase_raw) if phase_raw else ""
    event_raw = raw.get("event") or raw.get("name") or raw.get("kind") or ""
    event = _normalize_key(event_raw)
    label_raw = raw.get("label")
    if label_raw is None:
        label_raw = raw.get("sublabel")
    label = _normalize_key(label_raw) if label_raw is not None else None
    seq = raw.get("seq")
    if seq is None:
        seq = raw.get("verb_seq")
    verb = raw.get("verb")
    ts_us, _ = _extract_timestamp_us(raw)
    duration_us, _ = _extract_duration_us(raw)
    base, action = _event_action(event)
    return {
        "line": line_no,
        "phase": phase,
        "event": event,
        "label": label,
        "raw_label": str(label_raw) if label_raw is not None else None,
        "seq": seq,
        "verb": _normalize_key(verb) if verb is not None else None,
        "base": base,
        "action": action,
        "ts_us": ts_us,
        "duration_us": duration_us,
        "raw": raw,
    }


def parse_event_file(path, errors):
    rows = _read_jsonl(path, errors, "phase0_events")
    return [normalize_event(row, idx) for idx, row in enumerate(rows, 1)]


def _new_scope_state():
    return {
        "timings": {},
        "starts": {},
        "markers": {},
        "pause_window": None,
        "resume_fence": None,
        "modes": {},
        "child_events": [],
        "children_timings": {},
        "anomalies": [],
    }


def _build_verb_lookups(verbs):
    by_seq = {}
    by_label = {}
    for idx, raw in enumerate(verbs):
        seq = raw.get("seq")
        if seq is not None:
            by_seq.setdefault(str(seq), idx)
        label = raw.get("label")
        if label is not None:
            by_label.setdefault(_normalize_key(label), []).append(idx)
    return by_seq, by_label


def _verb_type(raw):
    return _normalize_key(raw.get("verb") or "")


def _event_stage(ev):
    base = ev["base"]
    action = ev["action"]
    label = ev["label"]
    if action in ("start", "end"):
        if base:
            if base in ("phase", "stage", "step"):
                stage = label or base
            else:
                stage = base
        else:
            stage = label or ev["phase"] or "phase"
    elif base and base not in (
            "phase", "stage", "step", "event", "point", "mark", "marker"):
        stage = base
    elif label:
        stage = label
    else:
        stage = ev["phase"] or "event"
    return STAGE_CANONICAL_NAMES.get(stage, stage)


def _accumulate_scope(state, stage, action, ts_us, duration_us, idx=None):
    target_timings = state["timings"]
    if idx is not None:
        key = str(idx)
        target_timings = state["children_timings"].setdefault(key, {})
    if duration_us is not None:
        if action == "start" and ts_us is not None:
            state["starts"].setdefault(stage, []).append(ts_us)
        elif action == "end":
            stack = state["starts"].get(stage)
            if stack:
                stack.pop()
        target_timings[stage] = target_timings.get(stage, 0.0) + duration_us
        return
    if action == "start" and ts_us is not None:
        state["starts"].setdefault(stage, []).append(ts_us)
        return
    if action == "end" and ts_us is not None:
        stack = state["starts"].get(stage)
        if stack:
            start = stack.pop()
            duration = ts_us - start
            if duration >= 0:
                target_timings[stage] = target_timings.get(stage, 0.0) + duration
            else:
                state["anomalies"].append(
                    f"negative span {stage}: {duration:.3f}us")
        else:
            state["anomalies"].append(f"unmatched end {stage}")
        return
    if action == "point" and ts_us is not None:
        state["markers"].setdefault(stage, ts_us)
        return


def _extract_extra_fields(raw):
    return {key: value for key, value in raw.items()
            if key not in STANDARD_EVENT_KEYS}


def _extract_pause_window(raw):
    breakdown = {}
    raw_breakdown = raw.get("breakdown")
    if isinstance(raw_breakdown, dict):
        for key, value in raw_breakdown.items():
            if not _is_number(value):
                continue
            norm = _normalize_key(key)
            if norm.endswith("_us"):
                norm = norm[:-3]
            breakdown[norm] = _round_num(value)
    return {
        "full_pause_window_us": _round_num(raw.get("full_pause_window_us"))
        if _is_number(raw.get("full_pause_window_us")) else None,
        "paused_interval_us": _round_num(raw.get("paused_interval_us"))
        if _is_number(raw.get("paused_interval_us")) else None,
        "breakdown_us": breakdown,
    }


def process_event_stream(events, verbs):
    by_seq, by_label = _build_verb_lookups(verbs)
    prepare_state = _new_scope_state()
    verb_states = [_new_scope_state() for _ in verbs]
    unattributed = {}
    observed_labels = {}
    observed_modes = {"checkpoint": set(), "rollback": set(), "fork": set()}
    counts_by_phase = {}
    prepare_event_count = 0
    family_candidates = {}
    active_label_verb = {}

    def family_verb_candidates(family):
        if family not in family_candidates:
            target = {"checkpoint": "checkpoint", "rollback": "rollback",
                      "fork": "fork"}.get(family)
            if target is None:
                family_candidates[family] = []
            else:
                family_candidates[family] = [
                    idx for idx, raw in enumerate(verbs)
                    if _verb_type(raw) == target
                    or (target == "checkpoint"
                        and _verb_type(raw) == "checkpoint_fs_only")]
        return family_candidates[family]

    def resolve_verb(ev, family):
        seq = ev.get("seq")
        if seq is not None and str(seq) in by_seq:
            idx = by_seq[str(seq)]
            label = ev.get("label")
            if label:
                active_label_verb[(family, label)] = idx
            return idx
        candidates = family_verb_candidates(family)
        label = ev.get("label")
        if label:
            label_candidates = [
                idx for idx in candidates
                if str(verbs[idx].get("label")) is not None
                and _normalize_key(verbs[idx].get("label")) == label]
            if label_candidates:
                key = (family, label)
                outer_start = (
                    ev["action"] == "start"
                    and ev["base"] in (family, "checkpoint", "rollback",
                                       "fork"))
                if outer_start:
                    if key not in active_label_verb:
                        idx = label_candidates[0]
                    elif len(label_candidates) == 1:
                        idx = label_candidates[0]
                    else:
                        current = active_label_verb[key]
                        try:
                            position = label_candidates.index(current)
                        except ValueError:
                            position = -1
                        next_position = position + 1
                        if next_position < len(label_candidates):
                            idx = label_candidates[next_position]
                        else:
                            idx = label_candidates[-1]
                    active_label_verb[key] = idx
                    return idx
                idx = active_label_verb.get(key)
                if idx is not None and idx in label_candidates:
                    return idx
                active_label_verb[key] = label_candidates[0]
                return label_candidates[0]
        if label and label in by_label:
            label_candidates = [
                idx for idx in by_label[label] if idx in candidates]
            if label_candidates:
                return label_candidates[0]
        if len(candidates) == 1:
            return candidates[0]
        return None

    for ev in events:
        phase = ev["phase"]
        counts_by_phase[phase] = counts_by_phase.get(phase, 0) + 1
        raw = ev["raw"]
        if isinstance(raw.get("labels"), dict):
            for key, value in raw["labels"].items():
                observed_labels[_normalize_key(key)] = value
        family = _phase_family(phase)
        if family == "watch":
            continue
        mode_value = raw.get("mode")
        if mode_value is not None and family in observed_modes:
            observed_modes[family].add(str(mode_value))
        if family == "prepare":
            state = prepare_state
            prepare_event_count += 1
        else:
            idx = resolve_verb(ev, family)
            if idx is not None:
                state = verb_states[idx]
            else:
                state = unattributed.setdefault(family, _new_scope_state())
        if mode_value is not None and family in observed_modes:
            state["modes"].setdefault(family, str(mode_value))
        event = ev["event"]
        if event == "pause_window" and family == "checkpoint":
            state["pause_window"] = _extract_pause_window(raw)
            continue
        if event == "resume_fence":
            state["resume_fence"] = {
                "ts_us": _round_num(ev["ts_us"])
                if ev["ts_us"] is not None else None,
                "fields": _extract_extra_fields(raw),
            }
            continue
        if event == "child_done" and family == "fork":
            state["child_events"].append({
                "idx": raw.get("idx"),
                "done_us": _round_num(raw.get("done_us"))
                if _is_number(raw.get("done_us")) else None,
                "done": raw.get("done"),
                "wedged": raw.get("wedged"),
                "ts_us": _round_num(ev["ts_us"])
                if ev["ts_us"] is not None else None,
                "label": ev["raw_label"],
                "fields": _extract_extra_fields(raw),
            })
            continue
        stage = _event_stage(ev)
        if ev["base"] == "resume_fence" and family == "checkpoint":
            fence = state.get("resume_fence")
            if not isinstance(fence, dict):
                fence = state["resume_fence"] = {}
            if fence.get("ts_us") is None and ev["ts_us"] is not None:
                fence["ts_us"] = _round_num(ev["ts_us"])
            fields = fence.setdefault("fields", {})
            fields.update(_extract_extra_fields(raw))
        idx_value = raw.get("idx") if family == "fork" else None
        _accumulate_scope(
            state, stage, ev["action"], ev["ts_us"], ev["duration_us"],
            idx=idx_value)
    return {
        "prepare_state": prepare_state,
        "verb_states": verb_states,
        "unattributed": unattributed,
        "observed_labels": observed_labels,
        "observed_modes": observed_modes,
        "counts_by_phase": counts_by_phase,
        "prepare_event_count": prepare_event_count,
    }


def _rounded_timings(timings):
    return {key: _round_num(timings[key]) for key in sorted(timings)}


def _unattributed_timings(unattributed):
    result = {}
    for family in sorted(unattributed):
        state = unattributed[family]
        result[family] = _rounded_timings(state["timings"])
    return result


def _build_pause(state, timings):
    pause_window = state.get("pause_window")
    breakdown = {}
    for key in PAUSE_BREAKDOWN_KEYS:
        value = None
        if isinstance(pause_window, dict):
            value = (pause_window.get("breakdown_us") or {}).get(key)
        if value is None and key in timings:
            value = timings[key]
        breakdown[key] = _round_num(value)
    full = None
    paused = None
    if isinstance(pause_window, dict):
        full = pause_window.get("full_pause_window_us")
        paused = pause_window.get("paused_interval_us")
    if full is None:
        full = timings.get("full_pause_window")
    if paused is None:
        paused = timings.get("paused_interval")
    observed = (full is not None or paused is not None
                or any(value is not None for value in breakdown.values()))
    if not observed:
        return None
    return {
        "observed": True,
        "full_pause_window_us": _round_num(full),
        "paused_interval_us": _round_num(paused),
        "breakdown_us": breakdown,
    }


def _infer_rollback_mode(raw, restore_mode):
    if raw.get("mode"):
        return str(raw["mode"])
    if raw.get("rollback_mode"):
        return str(raw["rollback_mode"])
    if raw.get("inplace"):
        if raw.get("tail_us") is not None:
            return "inplace_block"
        return "inplace_fs"
    if any(key in raw for key in (
            "serve_us", "serve_pooled", "rollback_resp")):
        return "restore_uffd"
    if "respawn_us" in raw:
        return "restore_file" if restore_mode == "file" else "restore_uffd"
    return None


def _build_rollback(raw, state, timings, labels):
    mode = (state.get("modes") or {}).get("rollback")
    if not mode:
        mode = _infer_rollback_mode(raw, labels.get("restore_mode"))
    return {
        "mode": mode,
        "inplace": raw.get("inplace"),
        "drain": raw.get("drain"),
        "drain_us": _round_num(raw.get("drain_us")),
        "fs_us": _round_num(raw.get("fs_us")),
        "respawn_us": _round_num(raw.get("respawn_us")),
        "serve_us": _round_num(raw.get("serve_us")),
        "load_us": _round_num(raw.get("load_us")),
        "tail_us": _round_num(raw.get("tail_us")),
        "verb_us": _round_num(raw.get("verb_us")),
        "apply_us": _round_num(raw.get("apply_us")),
        "timings_us": timings,
    }


def _build_fork(raw, state, timings):
    children_timings = {}
    for idx, stages in state.get("children_timings", {}).items():
        children_timings[str(idx)] = _rounded_timings(stages)
    ordered_children = {}
    for key in sorted(
            children_timings,
            key=lambda item: (0, int(item)) if item.isdigit() else (1, item)):
        ordered_children[key] = children_timings[key]
    child_events = sorted(
        state.get("child_events", []),
        key=lambda item: (
            item.get("idx") if isinstance(item.get("idx"), int) else -1,
            item.get("ts_us") if _is_number(item.get("ts_us")) else -1))
    return {
        "mode": (state.get("modes") or {}).get("fork"),
        "n": raw.get("n"),
        "resume_step": raw.get("resume_step"),
        "children": raw.get("children")
        if isinstance(raw.get("children"), list) else [],
        "children_timings_us": ordered_children,
        "child_done_events": child_events,
        "setup_us": _round_num(timings.get("setup")),
        "family_serve_us": _round_num(timings.get("family_serve")),
        "spawn_join_us": _round_num(timings.get("spawn_join")),
        "go_us": _round_num(timings.get("go")),
        "children_done_us": _round_num(
            timings.get("children_wait", timings.get("children_done"))),
        "family_serve_wait_us": _round_num(
            timings.get("family_serve_wait")),
        "timings_us": timings,
    }


def _raw_number(raw, key):
    value = raw.get(key)
    if _is_number(value):
        return float(value)
    return None


def _watch_record_from_events(events):
    by_name = {}
    for ev in events:
        by_name[ev["event"]] = ev

    def first_raw(key):
        for ev in events:
            value = ev["raw"].get(key)
            if value is not None:
                return value
        return None

    def ts(ev):
        return ev["ts_us"] if ev is not None else None

    def diff_us(start_event, end_event):
        if start_event is None or end_event is None:
            return None
        if ts(start_event) is None or ts(end_event) is None:
            return None
        return ts(end_event) - ts(start_event)

    yield_ev = by_name.get("event_yield")
    handler_start = by_name.get("handler_start")
    handler_end = by_name.get("handler_end")
    respond_start = by_name.get("respond_start")
    respond_end = by_name.get("respond_end")
    post_start = by_name.get("post_verb_start")
    post_end = by_name.get("post_verb_end")
    next_loop = by_name.get("next_loop")

    dispatch = (_raw_number(handler_start["raw"], "dispatch_us")
                if handler_start else None)
    if dispatch is None:
        dispatch = diff_us(yield_ev, handler_start)
    handler = (_raw_number(handler_end["raw"], "duration_us")
               if handler_end else None)
    if handler is None:
        handler = diff_us(handler_start, handler_end)
    respond = (_raw_number(respond_end["raw"], "duration_us")
               if respond_end else None)
    if respond is None:
        respond = diff_us(respond_start, respond_end)
    if respond is None and respond_start is not None:
        respond = _raw_number(respond_start["raw"], "duration_us")
    post_verb = (_raw_number(post_end["raw"], "duration_us")
                 if post_end else None)
    if post_verb is None:
        post_verb = diff_us(post_start, post_end)
    if post_verb is None and post_start is not None:
        post_verb = _raw_number(post_start["raw"], "duration_us")
    loop = (_raw_number(next_loop["raw"], "loop_us")
            if next_loop else None)
    if loop is None:
        loop = diff_us(yield_ev, next_loop)
    wait = (_raw_number(yield_ev["raw"], "wait_us")
            if yield_ev else None)
    body = (_raw_number(next_loop["raw"], "body_us")
            if next_loop else None)
    sleep_us = (_raw_number(next_loop["raw"], "sleep_us")
                if next_loop else None)
    queue_depth = None
    for candidate in (yield_ev, next_loop):
        if candidate is not None and candidate["raw"].get("queue_depth") is not None:
            queue_depth = candidate["raw"].get("queue_depth")
            break
    channel = None
    for candidate in (yield_ev, next_loop):
        if candidate is not None and candidate["raw"].get("channel") is not None:
            channel = candidate["raw"].get("channel")
            break
    hook = None
    for candidate in (post_start, post_end):
        if candidate is not None and candidate["raw"].get("hook") is not None:
            hook = candidate["raw"].get("hook")
            break
    ok = None
    status = None
    if handler_end is not None:
        if "ok" in handler_end["raw"]:
            ok = bool(handler_end["raw"]["ok"])
        status = handler_end["raw"].get("status")
    markers = {}
    for name in WATCH_EVENT_NAMES:
        ev = by_name.get(name)
        if ev is not None and ev["ts_us"] is not None:
            markers[name] = _round_num(ev["ts_us"])
    return {
        "seq": first_raw("seq"),
        "verb": _normalize_key(first_raw("verb"))
        if first_raw("verb") is not None else None,
        "label": _normalize_key(first_raw("label"))
        if first_raw("label") is not None else None,
        "channel": channel,
        "ok": ok,
        "status": status,
        "hook": hook,
        "queue_depth": queue_depth,
        "wait_us": _round_num(wait),
        "dispatch_us": _round_num(dispatch),
        "handler_us": _round_num(handler),
        "respond_us": _round_num(respond),
        "post_verb_us": _round_num(post_verb),
        "body_us": _round_num(body),
        "sleep_us": _round_num(sleep_us),
        "loop_us": _round_num(loop),
        "markers_us": markers,
    }


def _parse_watch_events(path, errors):
    rows = _read_jsonl(path, errors, "phase0_watch")
    events = []
    for idx, row in enumerate(rows, 1):
        event = _normalize_key(row.get("event") or row.get("name") or "")
        if not event:
            continue
        ts_us, _ = _extract_timestamp_us(row)
        label = row.get("label")
        events.append({
            "line": idx,
            "event": event,
            "label": _normalize_key(label) if label is not None else None,
            "ts_us": ts_us,
            "raw": row,
        })
    return events, len(rows)


def _group_watch_events(events):
    records = []
    current = None

    def flush():
        nonlocal current
        if current is not None:
            records.append(_watch_record_from_events(current["events"]))
            current = None

    for ev in events:
        name = ev["event"]
        if name not in WATCH_EVENT_NAMES:
            continue
        raw = ev["raw"]
        seq = raw.get("seq")
        verb = raw.get("verb")
        conflict = False
        if current is not None:
            cseq = current["ids"]["seq"]
            cverb = current["ids"]["verb"]
            if name == "event_yield":
                conflict = True
            if seq is not None and cseq is not None and str(seq) != str(cseq):
                conflict = True
            if (verb is not None and cverb is not None
                    and _normalize_key(verb) != cverb):
                conflict = True
            if name in current["seen"]:
                conflict = True
        if current is None or conflict:
            flush()
            current = {
                "events": [],
                "seen": set(),
                "ids": {"seq": None, "verb": None, "label": None},
            }
        current["events"].append(ev)
        current["seen"].add(name)
        if seq is not None and current["ids"]["seq"] is None:
            current["ids"]["seq"] = seq
        if verb is not None and current["ids"]["verb"] is None:
            current["ids"]["verb"] = _normalize_key(verb)
        if ev["label"] is not None and current["ids"]["label"] is None:
            current["ids"]["label"] = ev["label"]
        if name == "next_loop":
            flush()
    flush()
    for index, record in enumerate(records):
        record["index"] = index
    return records


def associate_watch_records(records, verbs):
    by_seq, by_label = _build_verb_lookups(verbs)
    type_indices = {}
    for idx, raw in enumerate(verbs):
        type_indices.setdefault(_verb_type(raw), []).append(idx)
    assigned = [None] * len(verbs)
    used = set()
    cursors = {}
    for record in records:
        idx = None
        seq = record.get("seq")
        if seq is not None and str(seq) in by_seq:
            candidate = by_seq[str(seq)]
            if candidate not in used:
                idx = candidate
        if idx is None and record.get("label"):
            candidates = [c for c in by_label.get(record["label"], [])
                          if c not in used]
            if record.get("verb"):
                preferred = [
                    c for c in candidates
                    if _verb_type(verbs[c]) == record["verb"]]
                if preferred:
                    candidates = preferred
            if candidates:
                idx = candidates[0]
        if idx is None and record.get("verb"):
            candidates = type_indices.get(record["verb"], [])
            cursor = cursors.get(record["verb"], 0)
            for position in range(cursor, len(candidates)):
                candidate = candidates[position]
                if candidate not in used:
                    idx = candidate
                    cursors[record["verb"]] = position + 1
                    break
        if idx is not None:
            assigned[idx] = record
            used.add(idx)
    return assigned


def _describe_numbers(values):
    numbers = sorted(
        float(value) for value in values if _is_number(value))
    if not numbers:
        return {"count": 0, "min_us": None, "median_us": None,
                "mean_us": None, "max_us": None}
    middle = len(numbers) // 2
    if len(numbers) % 2:
        median = numbers[middle]
    else:
        median = (numbers[middle - 1] + numbers[middle]) / 2.0
    return {
        "count": len(numbers),
        "min_us": _round_num(numbers[0]),
        "median_us": _round_num(median),
        "mean_us": _round_num(sum(numbers) / len(numbers)),
        "max_us": _round_num(numbers[-1]),
    }


def process_watch(arts, verbs, cell_dir, errors):
    path = arts.get("phase0_watch")
    empty = {
        "file": _artifact_path_display(path, cell_dir),
        "available": False,
        "event_count": 0,
        "record_count": 0,
        "channels": [],
        "hooks": [],
        "queue_depth": {"count": 0, "max": None, "mean": None},
        "dispatch_us": _describe_numbers([]),
        "handler_us": _describe_numbers([]),
        "respond_us": _describe_numbers([]),
        "post_verb_us": _describe_numbers([]),
        "loop_us": _describe_numbers([]),
        "wait_us": _describe_numbers([]),
        "body_us": _describe_numbers([]),
        "sleep_us": _describe_numbers([]),
        "records": [],
    }
    if path is None:
        return empty, [None] * len(verbs)
    events, line_count = _parse_watch_events(path, errors)
    records = _group_watch_events(events)
    assigned = associate_watch_records(records, verbs)
    channels = sorted({str(r["channel"]) for r in records
                       if r.get("channel") is not None})
    hooks = sorted({str(r["hook"]) for r in records
                    if r.get("hook") is not None})
    queue_depths = [r["queue_depth"] for r in records
                    if _is_number(r.get("queue_depth"))]
    summary = {
        "file": _artifact_path_display(path, cell_dir),
        "available": True,
        "event_count": line_count,
        "record_count": len(records),
        "channels": channels,
        "hooks": hooks,
        "queue_depth": {
            "count": len(queue_depths),
            "max": max(queue_depths) if queue_depths else None,
            "mean": _round_num(sum(queue_depths) / len(queue_depths))
            if queue_depths else None,
        },
        "dispatch_us": _describe_numbers(
            [r.get("dispatch_us") for r in records]),
        "handler_us": _describe_numbers(
            [r.get("handler_us") for r in records]),
        "respond_us": _describe_numbers(
            [r.get("respond_us") for r in records]),
        "post_verb_us": _describe_numbers(
            [r.get("post_verb_us") for r in records]),
        "loop_us": _describe_numbers(
            [r.get("loop_us") for r in records]),
        "wait_us": _describe_numbers(
            [r.get("wait_us") for r in records]),
        "body_us": _describe_numbers(
            [r.get("body_us") for r in records]),
        "sleep_us": _describe_numbers(
            [r.get("sleep_us") for r in records]),
        "records": records,
    }
    return summary, assigned


_MEMSTORE_OPEN_RE = re.compile(
    r"memstore open:\s*([0-9]+(?:\.[0-9]+)?)\s*ms"
    r"(?:\s*\(base\s+(\d+)\s+entries,\s*delta\s+(\d+)\s+entries\))?")
_MEMSTORE_KV_RE = re.compile(
    r"\b(pid|base_entries|delta_entries|base|delta)\s*=\s*([^\s,)]+)")
_MEMSTORE_ROLE_RE = re.compile(r"\brole=([A-Za-z0-9_.-]+)")
_MEMSTORE_ROOT_RE = re.compile(r"\broot=(\S+)")
_MEMSTORE_LABEL_RE = re.compile(r"\blabel=([A-Za-z0-9_.-]+)")


def _role_for_log_name(path):
    name = Path(path).name.lower()
    if name.startswith("nydusd"):
        return "nydusd"
    if name.startswith(("serve", "memsnap", "split-", "prefault-plan-",
                        "manifest-head-")):
        return "memsnap"
    if name.startswith(("agentvfs-repo", "authority")):
        return "agentvfs-repo"
    return None


def _parse_memstore_open_line(line, path, line_no):
    stripped = line.strip()
    if not stripped:
        return None
    record = None
    if stripped.startswith("{"):
        try:
            obj = json.loads(stripped)
        except json.JSONDecodeError:
            obj = None
        if isinstance(obj, dict):
            text = stripped.lower()
            event = str(obj.get("event") or "").lower()
            message = str(obj.get("msg") or obj.get("message") or "").lower()
            if ("memstore" in text or "memstore" in event
                    or "memstore open" in message):
                ms = obj.get("ms")
                if ms is None:
                    ms = obj.get("duration_ms", obj.get("open_ms"))
                if _is_number(ms):
                    base = obj.get("base_entries", obj.get("base"))
                    delta = obj.get("delta_entries", obj.get("delta"))
                    record = {
                        "ms": _round_num(float(ms)),
                        "base_entries": int(base)
                        if _is_number(base) else None,
                        "delta_entries": int(delta)
                        if _is_number(delta) else None,
                        "pid": int(obj["pid"]) if _is_number(obj.get("pid"))
                        else None,
                        "role": obj.get("role"),
                        "root": obj.get("root"),
                        "label": obj.get("label") or obj.get("site"),
                        "raw": stripped,
                    }
    if record is None:
        if "memstore open" not in stripped:
            return None
        match = _MEMSTORE_OPEN_RE.search(stripped)
        if not match:
            return None
        extra = stripped[match.end():]
        kv = {}
        for key, value in _MEMSTORE_KV_RE.findall(extra):
            kv[key] = value
        pid = int(kv["pid"]) if kv.get("pid", "").isdigit() else None
        base = match.group(2)
        delta = match.group(3)
        if base is None and kv.get("base_entries", kv.get("base", "")).isdigit():
            base = kv.get("base_entries", kv.get("base"))
        if delta is None and kv.get("delta_entries", kv.get("delta", "")).isdigit():
            delta = kv.get("delta_entries", kv.get("delta"))
        role_match = _MEMSTORE_ROLE_RE.search(extra)
        root_match = _MEMSTORE_ROOT_RE.search(extra)
        label_match = _MEMSTORE_LABEL_RE.search(extra)
        record = {
            "ms": _round_num(float(match.group(1))),
            "base_entries": int(base) if base is not None else None,
            "delta_entries": int(delta) if delta is not None else None,
            "pid": pid,
            "role": role_match.group(1) if role_match else None,
            "root": root_match.group(1) if root_match else None,
            "label": label_match.group(1) if label_match else None,
            "raw": stripped,
        }
    if not record.get("role"):
        record["role"] = _role_for_log_name(path)
    record["source"] = str(path)
    record["line"] = line_no
    return record


def find_mem_open_logs(cell_dir, extra_paths=None):
    cell = Path(cell_dir)
    found = []
    for base in (cell, cell / "run"):
        if not base.is_dir():
            continue
        try:
            entries = sorted(base.iterdir())
        except OSError:
            continue
        for path in entries:
            if not path.is_file():
                continue
            name = path.name.lower()
            if not (name.endswith(".log") or ".stderr" in name):
                continue
            if name.startswith((
                    "nydusd", "serve", "split-", "prefault-plan-",
                    "manifest-head-", "memsnap", "agentvfs-repo",
                    "authority")):
                found.append(path)
    for extra in extra_paths or []:
        path = Path(extra)
        if path.is_file():
            found.append(path)
    unique = {}
    for path in found:
        try:
            key = str(path.resolve())
        except OSError:
            key = str(path)
        unique.setdefault(key, path)
    return [unique[key] for key in sorted(unique)]


def parse_mem_store_opens(paths, cell_dir):
    opens = []
    for path in paths:
        try:
            text = Path(path).read_text(errors="replace")
        except OSError:
            continue
        display = _artifact_path_display(path, cell_dir)
        for line_no, line in enumerate(text.splitlines(), 1):
            record = _parse_memstore_open_line(line, path, line_no)
            if record is None:
                continue
            record["source"] = display
            opens.append(record)
    return opens


def summarize_store_opens(opens):
    ms_values = [float(open_rec["ms"]) for open_rec in opens
                 if _is_number(open_rec.get("ms"))]
    by_role = {}
    for open_rec in opens:
        role = open_rec.get("role") or "unknown"
        entry = by_role.setdefault(
            role, {"count": 0, "total_ms": 0.0, "max_ms": None})
        entry["count"] += 1
        entry["total_ms"] += float(open_rec.get("ms") or 0.0)
        current_max = entry["max_ms"]
        value = float(open_rec.get("ms") or 0.0)
        entry["max_ms"] = value if current_max is None else max(current_max, value)
    by_role_out = {}
    for role in sorted(by_role):
        entry = by_role[role]
        by_role_out[role] = {
            "count": entry["count"],
            "total_ms": _round_num(entry["total_ms"]),
            "max_ms": _round_num(entry["max_ms"]),
        }
    return {
        "count": len(opens),
        "total_ms": _round_num(sum(ms_values)) if ms_values else 0,
        "max_ms": _round_num(max(ms_values)) if ms_values else None,
        "min_ms": _round_num(min(ms_values)) if ms_values else None,
        "mean_ms": _round_num(sum(ms_values) / len(ms_values))
        if ms_values else None,
        "by_role": by_role_out,
        "opens": opens,
    }


def parse_split_legs(path, errors):
    if path is None:
        return []
    try:
        text = Path(path).read_text(errors="replace")
    except OSError as error:
        errors.append(f"split_legs: {path}: {error}")
        return []
    entries = []
    for line_no, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split()
        if len(parts) < 2:
            errors.append(f"split_legs: {path}:{line_no}: malformed line")
            continue
        try:
            ms = float(parts[-1])
        except ValueError:
            errors.append(f"split_legs: {path}:{line_no}: bad ms value")
            continue
        first = parts[0]
        if first.startswith("walk_misses="):
            tag = "walk_misses"
        elif first == "meta":
            tag = "meta"
        else:
            tag = first
        entries.append({"line": line_no, "tag": tag, "ms": ms})
    episodes = []
    current = None

    def finish():
        nonlocal current
        if current is None:
            return
        ordered = {}
        for tag in SPLIT_TAG_ORDER:
            if tag in current["legs"]:
                ordered[tag] = _round_num(current["legs"][tag])
        for tag in sorted(current["legs"]):
            if tag not in ordered:
                ordered[tag] = _round_num(current["legs"][tag])
        episodes.append({
            "index": len(episodes),
            "legs_ms": ordered,
            "leg_count": len(current["legs_list"]),
            "line_start": current["line_start"],
            "line_end": current["line_end"],
        })
        current = None

    for entry in entries:
        tag = entry["tag"]
        start_new = False
        if current is not None:
            if tag == "map_guest_mem" and current["legs"]:
                start_new = True
            elif tag == "parent_head" and current["seen_parent_head"]:
                start_new = True
            elif (tag == "parent_head" and current["legs"]
                  and not current["seen_parent_head"]
                  and any(key not in ("map_guest_mem",)
                          for key in current["legs"])):
                start_new = True
        if current is None or start_new:
            finish()
            current = {"legs": {}, "legs_list": [], "seen_parent_head": False,
                       "line_start": entry["line"], "line_end": entry["line"]}
        current["legs"][tag] = current["legs"].get(tag, 0.0) + entry["ms"]
        current["legs_list"].append({"tag": tag, "ms": entry["ms"]})
        if tag == "parent_head":
            current["seen_parent_head"] = True
        current["line_end"] = entry["line"]
    finish()
    return episodes


def _split_summary(arts, episodes, verbs, cell_dir):
    totals = {}
    for episode in episodes:
        for tag, ms in episode["legs_ms"].items():
            totals[tag] = totals.get(tag, 0.0) + ms
    ordered_totals = {}
    for tag in SPLIT_TAG_ORDER:
        if tag in totals:
            ordered_totals[tag] = _round_num(totals[tag])
    for tag in sorted(totals):
        if tag not in ordered_totals:
            ordered_totals[tag] = _round_num(totals[tag])
    path = arts.get("split_legs")
    summary = {
        "file": _artifact_path_display(path, cell_dir),
        "available": path is not None,
        "episode_count": len(episodes),
        "episodes": episodes,
        "totals_ms": ordered_totals,
        "assignment": None,
        "assigned": [],
    }
    if not episodes or not verbs:
        return summary, []
    live_candidates = [
        idx for idx, raw in enumerate(verbs)
        if _verb_type(raw) == "checkpoint" and raw.get("live") is True]
    checkpoint_candidates = [
        idx for idx, raw in enumerate(verbs)
        if _verb_type(raw) in ("checkpoint", "checkpoint_fs_only")]
    if len(live_candidates) >= len(episodes):
        candidates = live_candidates
    else:
        candidates = checkpoint_candidates
    assignments = [None] * len(verbs)
    if candidates:
        summary["assignment"] = "sequential_checkpoint_order"
    for episode_index, verb_index in enumerate(candidates[:len(episodes)]):
        episode = episodes[episode_index]
        assignments[verb_index] = dict(episode["legs_ms"])
        raw = verbs[verb_index]
        summary["assigned"].append({
            "episode": episode_index,
            "seq": raw.get("seq"),
            "label": raw.get("label"),
        })
    return summary, assignments


def build_pss_evidence(pss_file, pss_summary_file, errors, cell_dir):
    pss_file = Path(pss_file) if pss_file is not None else None
    pss_summary_file = (Path(pss_summary_file)
                        if pss_summary_file is not None else None)
    summary_doc = _read_json_file(pss_summary_file, errors, "pss_summary")
    if not isinstance(summary_doc, dict):
        summary_doc = None
    computed = False
    source_schema = None
    summary = None
    if summary_doc is not None:
        source_schema = summary_doc.get("schema_version")
        if ("role_peaks" in summary_doc and "peak" in summary_doc
                and "total_peak" in summary_doc):
            summary = summary_doc
        elif pss_file is not None:
            rows = _read_jsonl(pss_file, errors, "pss_samples")
            interval_ms = summary_doc.get("interval_ms")
            if interval_ms is None and _is_number(
                    summary_doc.get("interval_s")):
                interval_ms = summary_doc["interval_s"] * 1000.0
            interval_s = (float(interval_ms) / 1000.0
                          if _is_number(interval_ms) else None)
            summary = pss_monitor.summarize_rows(
                rows, matches=summary_doc.get("matches"),
                interval=interval_s, scope=summary_doc.get("scope"),
                stop_reason=summary_doc.get("stop_reason"),
                started_at=summary_doc.get("started_at"),
                ended_at=summary_doc.get("ended_at"),
                elapsed_ms=summary_doc.get("elapsed_ms"))
            summary["sample_count"] = summary_doc.get(
                "sample_count", summary["sample_count"])
            summary["nonempty_samples"] = summary_doc.get(
                "nonempty_samples", summary["nonempty_samples"])
            computed = True
        else:
            summary = summary_doc
    elif pss_file is not None:
        rows = _read_jsonl(pss_file, errors, "pss_samples")
        summary = pss_monitor.summarize_rows(rows)
        computed = True
    if summary is None:
        return {
            "available": False,
            "sample_file": _artifact_path_display(pss_file, cell_dir),
            "summary_file": _artifact_path_display(
                pss_summary_file, cell_dir),
            "schema_version": source_schema,
            "computed_from_samples": False,
            "source_summary_schema": source_schema,
            "interval_ms": None,
            "sample_count": None,
            "nonempty_samples": None,
            "scope": None,
            "matches": [],
            "max_firecracker_count": None,
            "peak": None,
            "total_peak": None,
            "role_peaks": {},
            "stop_reason": None,
            "elapsed_ms": None,
        }
    peak = summary.get("peak")
    total_peak = summary.get("total_peak")
    if total_peak is None and isinstance(peak, dict):
        total = peak.get("total")
        if not isinstance(total, dict) and isinstance(peak.get("groups"), dict):
            total = peak["groups"].get("total")
        if isinstance(total, dict):
            total_peak = {
                "pss_bytes": total.get("pss_bytes"),
                "rss_bytes": total.get("rss_bytes"),
                "count": total.get("count"),
                "elapsed_ms": peak.get("elapsed_ms"),
                "sample_seq": peak.get("sample_seq"),
                "pids": sorted(
                    int(process["pid"])
                    for process in peak.get("processes", [])
                    if isinstance(process, dict)
                    and isinstance(process.get("pid"), int)),
            }
    return {
        "available": True,
        "sample_file": _artifact_path_display(pss_file, cell_dir),
        "summary_file": _artifact_path_display(pss_summary_file, cell_dir),
        "schema_version": summary.get("schema_version") or source_schema,
        "computed_from_samples": computed,
        "source_summary_schema": source_schema,
        "interval_ms": summary.get("interval_ms"),
        "sample_count": summary.get("sample_count"),
        "nonempty_samples": summary.get("nonempty_samples"),
        "scope": summary.get("scope"),
        "matches": summary.get("matches") or [],
        "max_firecracker_count": summary.get("max_firecracker_count"),
        "peak": peak,
        "total_peak": total_peak,
        "role_peaks": summary.get("role_peaks") or {},
        "stop_reason": summary.get("stop_reason"),
        "elapsed_ms": summary.get("elapsed_ms"),
    }


def _is_pss_artifact_name(name):
    lower = Path(name).name.lower()
    if lower.endswith(".summary.json"):
        if "pss" in lower:
            return True
        return lower == "live.summary.json" or lower.endswith(
            ".live.summary.json")
    if lower.endswith(".jsonl"):
        if lower in ("live-pss.jsonl", "pss.jsonl", "live.jsonl"):
            return True
        return lower.endswith(
            (".live-pss.jsonl", ".pss.jsonl", ".live.jsonl"))
    return False


def _infer_raw_role(path):
    name = Path(path).name
    if name == "perop.csv":
        return "perop"
    if name == "verbs-detail.jsonl":
        return "verbs_detail"
    if name == "summary.json":
        return "cell_summary"
    if name == "prepare.json":
        return "prepare"
    if name == "prepare-baseline.json":
        return "prepare_baseline"
    if name == "phase0-events.jsonl":
        return "phase0_events"
    if name == "phase0-watch.jsonl":
        return "phase0_watch"
    if name == "split-legs.log":
        return "split_legs"
    if name == "cfg.json":
        return "cfg"
    if name.endswith(".summary.json"):
        return "pss_summary"
    if name in ("live-pss.jsonl", "pss.jsonl", "live.jsonl"):
        return "pss_samples"
    if name.endswith((".stderr.log", ".stderr")):
        return "stderr_log"
    if name.endswith(".log"):
        return "raw_log"
    if name.endswith((".jsonl", ".csv", ".json")):
        return "raw_evidence"
    return "other"


def _is_textish(name):
    return name.endswith((
        ".jsonl", ".json", ".csv", ".log", ".txt", ".stderr"))


def build_raw_evidence(cell_dir, arts, errors,
                       disabled_roles=None):
    cell = Path(cell_dir)
    selected_pss = set()
    for key in ("pss_samples", "pss_summary"):
        path = arts.get(key)
        if path is None:
            continue
        try:
            selected_pss.add(str(Path(path).resolve()))
        except OSError:
            selected_pss.add(str(path))
    role_by_path = {}
    for key, path in arts.items():
        if key in ("mem_open_logs",) or path is None:
            continue
        if isinstance(path, (list, tuple)):
            continue
        role = {
            "perop": "perop",
            "verbs_detail": "verbs_detail",
            "summary": "cell_summary",
            "prepare_baseline": "prepare_baseline",
            "prepare": "prepare",
            "phase0_events": "phase0_events",
            "phase0_watch": "phase0_watch",
            "split_legs": "split_legs",
            "cfg": "cfg",
            "pss_samples": "pss_samples",
            "pss_summary": "pss_summary",
        }.get(key)
        try:
            resolved = str(Path(path).resolve())
        except OSError:
            resolved = str(path)
        role_by_path[resolved] = role or _infer_raw_role(path)
    def _pss_selected(path):
        if not _is_pss_artifact_name(path.name):
            return True
        try:
            return str(path.resolve()) in selected_pss
        except OSError:
            return str(path) in selected_pss

    paths = []
    if cell.is_dir():
        for root, dirs, names in os.walk(cell):
            dirs.sort()
            names.sort()
            for name in names:
                if name == "phase0-evidence.json":
                    continue
                candidate = Path(root) / name
                if not _pss_selected(candidate):
                    continue
                paths.append(candidate)
    for path in arts.values():
        if isinstance(path, (list, tuple)):
            candidates = path
        else:
            candidates = [path]
        for candidate in candidates:
            if candidate is None:
                continue
            candidate = Path(candidate)
            if candidate.is_file() and _pss_selected(candidate):
                paths.append(candidate)
    entries = []
    seen = set()
    for path in paths:
        try:
            resolved = str(path.resolve())
        except OSError:
            resolved = str(path)
        if resolved in seen:
            continue
        seen.add(resolved)
        if not path.is_file():
            continue
        entry = {
            "path": _artifact_path_display(path, cell),
            "role": role_by_path.get(resolved) or _infer_raw_role(path),
            "exists": True,
        }
        try:
            st = path.stat()
            entry["size_bytes"] = int(st.st_size)
            if st.st_size <= MAX_HASH_BYTES:
                try:
                    digest, _ = _sha256_file(path)
                    entry["sha256"] = digest
                except OSError as error:
                    entry["sha256"] = None
                    entry["error"] = str(error)
            else:
                entry["sha256"] = None
                entry["note"] = "too_large_to_hash"
            if _is_textish(path.name) and st.st_size <= MAX_LINE_COUNT_BYTES:
                try:
                    data = path.read_bytes()
                    entry["line_count"] = data.count(b"\n")
                except OSError:
                    pass
        except OSError as error:
            entry["exists"] = False
            entry["error"] = str(error)
        entries.append(entry)
    entries.sort(key=lambda item: (item.get("path") or "", item.get("role") or ""))
    found_roles = {entry.get("role") for entry in entries}
    missing = sorted(role for role in EXPECTED_EVIDENCE_ROLES
                     if role not in found_roles)
    return {
        "cell_dir": str(cell),
        "files": entries,
        "missing": missing,
        "disabled_roles": sorted(set(disabled_roles or [])),
        "file_count": len(entries),
    }


def _derive_env_labels(env, adapter):
    looks_fc = bool(adapter) and "fc" in str(adapter).lower()
    labels = {
        "restore_mode": env.get("AGENTVFS_FC_RESTORE") if env.get(
            "AGENTVFS_FC_RESTORE") else ("uffd" if looks_fc else None),
    }
    block = _env_bool(env, "AGENTVFS_FC_BLOCK", False)
    live = _env_bool(env, "AGENTVFS_FC_LIVE", True)
    fs_only = env.get("AGENTVFS_FC_CKPT") == "fs"
    async_land = _env_bool(env, "AGENTVFS_FC_ASYNC_LAND", not block)
    if block:
        ckpt_mode = "file" if not live else ("live_defer" if async_land
                                             else "live_sync")
    elif fs_only:
        ckpt_mode = "fs_only"
    elif not live:
        ckpt_mode = "file"
    elif async_land:
        ckpt_mode = "live_defer"
    else:
        ckpt_mode = "live_sync"
    restore_mode = labels["restore_mode"]
    if block:
        rollback_mode = "inplace_block"
    elif restore_mode == "file":
        rollback_mode = "restore_file"
    elif env.get("AGENTVFS_FC_ROLLBACK") == "restore":
        rollback_mode = "restore_uffd"
    else:
        rollback_mode = "inplace_fs" if looks_fc else None
    try:
        pool_size = int(env.get("AGENTVFS_FC_POOL", "1"))
    except ValueError:
        pool_size = None
    if looks_fc and restore_mode == "file":
        pool_size = 0
    try:
        dax_window = int(env.get("AGENTVFS_FC_DAX_WINDOW", "4096"))
    except ValueError:
        dax_window = None
    prefault = env.get("AGENTVFS_FC_PREFAULT")
    prefault_policy = (
        "opt_out" if prefault is not None and str(prefault).strip().lower()
        in ("0", "false", "off", "no") else "required")
    labels.update({
        "ckpt_mode": ckpt_mode if looks_fc else None,
        "checkpoint_mode": ckpt_mode if looks_fc else None,
        "rollback_mode": rollback_mode if looks_fc else None,
        "block": block if looks_fc else None,
        "dax": (_env_bool(env, "AGENTVFS_FC_DAX", True)
                if looks_fc else None),
        "live": live if looks_fc else None,
        "track_dirty": (_env_bool(env, "AGENTVFS_FC_TRACK", not block)
                        if looks_fc else None),
        "live_prefault": (_env_bool(env, "AGENTVFS_FC_LIVE_PREFAULT", True)
                          if looks_fc else None),
        "async_land": async_land if looks_fc else None,
        "sparse": (_env_bool(env, "AGENTVFS_MEM_SPARSE", True)
                   if looks_fc else None),
        "pool_size": pool_size if looks_fc else None,
        "prefault_policy": prefault_policy,
        "rb_drain": (_env_bool(env, "AGENTVFS_FC_RBDRAIN", True)
                     if looks_fc else None),
        "dax_window_mib": dax_window if looks_fc else None,
    })
    return labels


def _store_labels(env, explicit, cfg_data, store_dir, errors):
    agentvfs_cfg = {}
    if isinstance(cfg_data, dict) and isinstance(cfg_data.get("agentvfs"), dict):
        agentvfs_cfg = cfg_data["agentvfs"]
    store_base = env.get("AGENTVFS_FC_STORE_BASE")
    store_path = None
    if agentvfs_cfg.get("store"):
        store_path = str(agentvfs_cfg["store"])
    if store_dir is not None:
        store_path = str(store_dir)
    version_file = None
    version_text = None
    version_source = None
    if store_path:
        candidate = Path(store_path) / "version"
        if candidate.is_file():
            try:
                version_text = candidate.read_text().strip()
                version_file = str(candidate)
                version_source = "version-file"
            except OSError as error:
                errors.append(f"store version: {candidate}: {error}")
    store = {
        "base": store_base,
        "path": store_path or store_base,
        "branch": agentvfs_cfg.get("branch"),
        "version": None,
        "version_source": None,
        "version_file": version_file,
        "compression": None,
        "compression_source": None,
        "compression_env": env.get("AGENTVFS_STORE_ZSTD"),
        "identity_v4": None,
        "compacted": None,
    }
    mode = None
    if version_text is not None:
        mode = STORE_VERSION_MODES.get(version_text)
        store["version"] = version_text
        store["version_source"] = version_source
        if mode is not None:
            store["compression"] = "zstd" if mode["compress"] else "none"
            store["compression_source"] = "version-file"
            store["identity_v4"] = mode["identity_v4"]
            store["compacted"] = mode["compacted"]
    if store["version"] is None:
        label_version = explicit.get("store_version") or env.get(
            "AGENTVFS_STORE_VERSION")
        if label_version is not None:
            store["version"] = str(label_version)
            store["version_source"] = "label"
            mode = STORE_VERSION_MODES.get(str(label_version))
            if mode is not None:
                store["identity_v4"] = mode["identity_v4"]
                store["compacted"] = mode["compacted"]
                if store["compression"] is None:
                    store["compression"] = (
                        "zstd" if mode["compress"] else "none")
                    store["compression_source"] = "label-version"
    if store["compression"] is None:
        label_compression = explicit.get("compression")
        if label_compression is not None:
            store["compression"] = str(label_compression)
            store["compression_source"] = "label"
        else:
            raw = env.get("AGENTVFS_STORE_ZSTD")
            if raw is None or str(raw).strip() == "":
                store["compression"] = "zstd"
                store["compression_source"] = "default_on"
            elif str(raw).strip().lower() in ("0", "false", "off", "no"):
                store["compression"] = "none"
                store["compression_source"] = "env"
            else:
                store["compression"] = "zstd"
                store["compression_source"] = "env"
    if explicit.get("compression") is not None:
        store["compression"] = str(explicit["compression"])
        store["compression_source"] = "label"
    if explicit.get("store_version") is not None:
        store["version"] = str(explicit["store_version"])
        store["version_source"] = "label"
    if explicit.get("store_base") is not None:
        store["base"] = explicit["store_base"]
    if explicit.get("store_path") is not None:
        store["path"] = explicit["store_path"]
    return store


def build_labels(kind, kind_source, explicit, summary, env, cfg_data,
                 observed_labels, observed_modes, verbs, store_dir, errors):
    explicit = {_normalize_key(k): v for k, v in (explicit or {}).items()}
    adapter = explicit.get("adapter") or (
        summary.get("adapter") if isinstance(summary, dict) else None)
    instance = explicit.get("instance") or (
        summary.get("instance") if isinstance(summary, dict) else None)
    shape = explicit.get("shape") or (
        summary.get("shape") if isinstance(summary, dict) else None)
    labels = _derive_env_labels(env, adapter)
    labels.update({
        "kind": kind,
        "evidence_class": kind,
        "runtime_path": kind == "runtime_path",
        "kind_source": kind_source,
        "adapter": adapter,
        "instance": instance,
        "shape": shape,
        "arm": explicit.get("arm") or adapter,
        "abba_arm": explicit.get("abba_arm"),
        "run_index": explicit.get("run_index"),
        "order": explicit.get("order"),
    })
    bool_keys = {"block", "dax", "live", "track_dirty", "live_prefault",
                 "async_land", "sparse", "rb_drain"}
    int_keys = {"pool_size", "dax_window_mib"}
    for key, value in observed_labels.items():
        norm = _normalize_key(key)
        if norm in bool_keys:
            value = _coerce_bool(value)
        elif norm in int_keys:
            try:
                value = int(value)
            except (TypeError, ValueError):
                pass
        labels[norm] = value
    if "ckpt_mode" in observed_labels and "checkpoint_mode" not in observed_labels:
        labels["checkpoint_mode"] = labels["ckpt_mode"]
    elif ("checkpoint_mode" in observed_labels
          and "ckpt_mode" not in observed_labels):
        labels["ckpt_mode"] = labels["checkpoint_mode"]
    # cfg.json supplements dax/branch when the event labels are absent.
    agentvfs_cfg = (cfg_data.get("agentvfs")
                    if isinstance(cfg_data, dict)
                    and isinstance(cfg_data.get("agentvfs"), dict) else {})
    if ("dax" not in observed_labels and "dax" not in explicit
            and agentvfs_cfg.get("dax") is not None):
        labels["dax"] = bool(agentvfs_cfg["dax"])
    rollback_modes = set(observed_modes.get("rollback") or set())
    for raw in verbs:
        if _verb_type(raw) == "rollback":
            inferred = _infer_rollback_mode(raw, labels.get("restore_mode"))
            if inferred:
                rollback_modes.add(inferred)
    ckpt_modes = set(observed_modes.get("checkpoint") or set())
    fork_modes = set(observed_modes.get("fork") or set())
    snap_types = sorted({str(raw.get("snap_type"))
                         for raw in verbs if raw.get("snap_type") is not None})
    for key, value in explicit.items():
        if key == "checkpoint_mode":
            labels["ckpt_mode"] = value
            labels["checkpoint_mode"] = value
        elif key == "ckpt_mode":
            labels["ckpt_mode"] = value
            labels["checkpoint_mode"] = value
        elif key in bool_keys:
            labels[key] = _coerce_bool(value)
        elif key in int_keys:
            try:
                labels[key] = int(value)
            except (TypeError, ValueError):
                labels[key] = value
        else:
            labels[key] = value
    if "ckpt_mode" not in observed_labels and len(ckpt_modes) == 1:
        labels["ckpt_mode"] = next(iter(ckpt_modes))
    if "rollback_mode" not in observed_labels and len(rollback_modes) == 1:
        labels["rollback_mode"] = next(iter(rollback_modes))
    if "checkpoint_mode" not in labels or labels.get("checkpoint_mode") is None:
        labels["checkpoint_mode"] = labels.get("ckpt_mode")
    if explicit.get("checkpoint_mode") is not None:
        labels["ckpt_mode"] = explicit["checkpoint_mode"]
    if explicit.get("ckpt_mode") is not None:
        labels["checkpoint_mode"] = explicit["ckpt_mode"]
    store = _store_labels(env, explicit, cfg_data, store_dir, errors)
    labels["store"] = store
    labels["store_base"] = store.get("base")
    labels["store_path"] = store.get("path")
    labels["store_version"] = store.get("version")
    labels["compression"] = store.get("compression")
    labels["rollback_modes_observed"] = sorted(rollback_modes)
    labels["ckpt_modes_observed"] = sorted(ckpt_modes)
    labels["fork_modes_observed"] = sorted(fork_modes)
    labels["snap_types_observed"] = snap_types
    if labels.get("fork_modes_observed"):
        labels["fork_mode"] = (labels["fork_modes_observed"][0]
                               if len(labels["fork_modes_observed"]) == 1
                               else labels["fork_modes_observed"])
    else:
        labels.setdefault("fork_mode", None)
    labels["kind"] = kind
    labels["evidence_class"] = kind
    labels["runtime_path"] = kind == "runtime_path"
    labels["scenario_id"] = explicit.get("scenario_id")
    return labels


def _prepare_section(prepare_json, baseline_raw, prepare_state,
                     prepare_events_count, store_opens_summary):
    phases = _rounded_timings(prepare_state.get("timings", {}))
    prepare_s = None
    total_us = None
    if isinstance(prepare_json, dict) and _is_number(
            prepare_json.get("prepare_s")):
        prepare_s = float(prepare_json["prepare_s"])
        total_us = _round_num(prepare_s * 1_000_000.0)
    elif "prepare" in phases:
        total_us = phases["prepare"]
    if prepare_s is None and _is_number(total_us):
        prepare_s = round(float(total_us) / 1_000_000.0, 6)
    baseline = {
        "available": isinstance(baseline_raw, dict),
        "snap_us": _round_num(baseline_raw.get("snap_us"))
        if isinstance(baseline_raw, dict) else None,
        "split_us": _round_num(baseline_raw.get("split_us"))
        if isinstance(baseline_raw, dict) else None,
        "manifest": baseline_raw.get("manifest")
        if isinstance(baseline_raw, dict) else None,
        "fs_root": baseline_raw.get("fs_root")
        if isinstance(baseline_raw, dict) else None,
        "store_bytes": baseline_raw.get("store_bytes")
        if isinstance(baseline_raw, dict) else None,
        "phases_us": {key: phases[key] for key in sorted(phases)
                      if key.startswith("baseline")},
        "raw": baseline_raw if isinstance(baseline_raw, dict) else None,
    }
    available = bool(prepare_json or phases or baseline_raw
                     or prepare_events_count)
    return {
        "available": available,
        "prepare_s": prepare_s,
        "total_us": _round_num(total_us),
        "phases_us": phases,
        "baseline": baseline,
        "store_opens": {
            key: store_opens_summary.get(key)
            for key in ("count", "total_ms", "max_ms", "min_ms", "mean_ms",
                        "by_role")
        },
        "event_count": prepare_events_count,
    }


def _attribute_store_opens(opens, verbs):
    by_label = {}
    for idx, raw in enumerate(verbs):
        label = raw.get("label")
        if label is not None:
            by_label.setdefault(_normalize_key(label), []).append(idx)
    buckets = {}
    for open_rec in opens:
        label = open_rec.get("label")
        if not label:
            continue
        candidates = by_label.get(_normalize_key(label), [])
        if len(candidates) == 1:
            buckets.setdefault(candidates[0], []).append(open_rec)
    result = {}
    for idx, records in buckets.items():
        summary = summarize_store_opens(records)
        result[idx] = summary
    return result


def build_evidence(cell_dir, *, kind=None, scenario_id=None, labels=None,
                   binary_specs=None, fixture_specs=None,
                   split_timing_log=None, pss_file=None, pss_summary=None,
                   store_dir=None, repo_root=None, env=None, command=None,
                   driver=None, mem_open_logs=None, errors=None,
                   discover_pss=True, disabled_evidence_roles=None):
    cell = Path(cell_dir)
    env = dict(os.environ if env is None else env)
    errors = list(errors or [])
    explicit = {_normalize_key(k): v for k, v in (labels or {}).items()}
    arts = resolve_artifacts(
        cell, env, split_timing_log=split_timing_log, pss_file=pss_file,
        pss_summary=pss_summary, mem_open_logs=mem_open_logs,
        discover_pss=discover_pss)
    cell_summary = _read_json_file(arts.get("summary"), errors, "cell_summary")
    if not isinstance(cell_summary, dict):
        cell_summary = None
    verbs = load_verbs(arts, errors)
    events = parse_event_file(arts.get("phase0_events"), errors)
    processed = process_event_stream(events, verbs)
    if explicit.get("kind") is not None \
            and explicit["kind"] not in EVIDENCE_KINDS:
        raise ValueError(
            f"unknown evidence kind label: {explicit['kind']}")
    if kind is None:
        if explicit.get("kind") in EVIDENCE_KINDS:
            kind = explicit["kind"]
            kind_source = "label"
        elif isinstance(cell_summary, dict) and cell_summary.get(
                "kind") in EVIDENCE_KINDS:
            kind = cell_summary["kind"]
            kind_source = "cell_summary"
        else:
            kind = "legacy_baseline"
            kind_source = "default"
    else:
        kind_source = "cli"
    if kind not in EVIDENCE_KINDS:
        raise ValueError(f"unknown evidence kind: {kind}")
    cfg_data = _read_json_file(arts.get("cfg"), errors, "cfg")
    if not isinstance(cfg_data, dict):
        cfg_data = None
    final_labels = build_labels(
        kind, kind_source, explicit, cell_summary, env, cfg_data,
        processed["observed_labels"], processed["observed_modes"], verbs,
        store_dir, errors)
    if scenario_id is None:
        scenario_id = explicit.get("scenario_id")
    if scenario_id is None:
        if (final_labels.get("instance") and final_labels.get("adapter")
                and final_labels.get("shape")):
            scenario_id = "{}.{}.{}".format(
                final_labels["instance"], final_labels["adapter"],
                final_labels["shape"])
        else:
            scenario_id = cell.name
    final_labels["scenario_id"] = scenario_id
    store_open_paths = find_mem_open_logs(cell, arts.get("mem_open_logs"))
    opens = parse_mem_store_opens(store_open_paths, cell)
    arts["mem_open_logs"] = store_open_paths
    store_opens_summary = summarize_store_opens(opens)
    prepare_json = _read_json_file(arts.get("prepare"), errors, "prepare")
    if not isinstance(prepare_json, dict):
        prepare_json = None
    baseline_raw = _read_json_file(
        arts.get("prepare_baseline"), errors, "prepare_baseline")
    if not isinstance(baseline_raw, dict):
        baseline_raw = None
    prepare = _prepare_section(
        prepare_json, baseline_raw, processed["prepare_state"],
        processed["prepare_event_count"], store_opens_summary)
    episodes = parse_split_legs(arts.get("split_legs"), errors)
    split_summary, split_assignments = _split_summary(
        arts, episodes, verbs, cell)
    watch_summary, watch_assignments = process_watch(
        arts, verbs, cell, errors)
    pss_evidence = build_pss_evidence(
        arts.get("pss_samples"), arts.get("pss_summary"), errors, cell)
    attributed_opens = _attribute_store_opens(opens, verbs)
    verb_entries = []
    for idx, raw in enumerate(verbs):
        state = processed["verb_states"][idx]
        timings = _rounded_timings(state.get("timings", {}))
        verb_name = _verb_type(raw)
        pause = _build_pause(state, timings)
        rollback = (_build_rollback(raw, state, timings, final_labels)
                    if verb_name == "rollback" else None)
        fork = (_build_fork(raw, state, timings)
                if verb_name == "fork" else None)
        resume_fence = state.get("resume_fence")
        if "resume_fence" in timings:
            if not isinstance(resume_fence, dict):
                resume_fence = {}
            resume_fence = dict(resume_fence)
            fence_timings = dict(resume_fence.get("timings_us") or {})
            fence_timings["resume_fence"] = timings["resume_fence"]
            resume_fence["timings_us"] = fence_timings
        verb_entries.append({
            "seq": raw.get("seq"),
            "verb": raw.get("verb"),
            "label": raw.get("label"),
            "status": raw.get("status"),
            "latency_us": raw.get("latency_us"),
            "store_bytes_delta": raw.get("store_bytes_delta"),
            "rss_bytes_delta": raw.get("rss_bytes_delta"),
            "snap_type": raw.get("snap_type"),
            "live": raw.get("live"),
            "original_fields": raw,
            "timings_us": timings,
            "pause": pause,
            "rollback": rollback,
            "fork": fork,
            "resume_fence": resume_fence,
            "split_legs_ms": split_assignments[idx]
            if idx < len(split_assignments) else None,
            "watch": watch_assignments[idx]
            if idx < len(watch_assignments) else None,
            "store_opens": attributed_opens.get(idx),
        })
    raw_evidence = build_raw_evidence(
        cell, arts, errors, disabled_roles=disabled_evidence_roles)
    binaries, fixtures, default_inputs, missing_inputs = \
        collect_provenance_inputs(
            env, binary_specs=binary_specs, fixture_specs=fixture_specs,
            adapter=final_labels.get("adapter"),
            instance=final_labels.get("instance"))
    provenance = {
        "generator": "benchmarks/agent-state/phase0_measure.py",
        "command": list(command) if command is not None else [],
        "git": collect_git_provenance(repo_root),
        "host": _collect_host_info(),
        "binaries": binaries,
        "fixtures": fixtures,
        "missing_inputs": missing_inputs,
        "default_inputs": default_inputs,
        "env": _env_subset(env),
    }
    notes = [
        "phase0 evidence records measurements only; no performance "
        "improvement is claimed",
    ]
    if kind == "legacy_baseline":
        notes.append(
            "legacy_baseline is legacy compatibility/regression evidence, "
            "not runtime_path evidence")
    else:
        notes.append(
            "runtime_path evidence is labelled separately from "
            "legacy_baseline runs")
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at": _utc_now(),
        "scenario_id": scenario_id,
        "kind": kind,
        "runtime_path_evidence": kind == "runtime_path",
        "performance_claim": "none",
        "improvement_claimed": False,
        "provenance": provenance,
        "labels": final_labels,
        "prepare": prepare,
        "verbs": verb_entries,
        "store_opens": store_opens_summary,
        "split_legs": split_summary,
        "watcher": watch_summary,
        "pss": pss_evidence,
        "phase0_events": {
            "file": _artifact_path_display(arts.get("phase0_events"), cell),
            "event_count": len(events),
            "counts_by_phase": {
                key: processed["counts_by_phase"][key]
                for key in sorted(processed["counts_by_phase"])
            },
            "unattributed_timings_us": _unattributed_timings(
                processed["unattributed"]),
        },
        "raw_evidence": raw_evidence,
        "cell_summary": cell_summary,
        "driver": driver if driver is not None else {"mode": "aggregate"},
        "parse_errors": errors,
        "notes": notes,
    }


def write_evidence(evidence, path):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.tmp-{os.getpid()}")
    temporary.write_text(json.dumps(evidence, indent=2) + "\n")
    os.replace(temporary, path)
    return path


def _parse_labels(parser, specs):
    labels = {}
    for spec in specs or []:
        if "=" not in spec:
            parser.error(f"--label expects KEY=VALUE, got: {spec}")
        key, value = spec.split("=", 1)
        if not key:
            parser.error(f"--label expects KEY=VALUE, got: {spec}")
        labels[_normalize_key(key)] = value
    return labels


def _resolve_cell_dir_arg(cell_dir):
    cell = Path(cell_dir)
    if cell.name == "run" and not (cell / "perop.csv").is_file() and (
            (cell.parent / "perop.csv").is_file()
            or (cell.parent / "verbs-detail.jsonl").is_file()
            or (cell.parent / "summary.json").is_file()):
        cell = cell.parent
    return cell


FRESHNESS_TOLERANCE_NS = 50_000_000


def _unlink_if_exists(path, removed):
    try:
        p = Path(path)
        if p.exists() or p.is_symlink():
            p.unlink()
            removed.append(str(p))
    except OSError as error:
        return f"could not clear stale output {path}: {error}"
    return None


def _file_freshness(path, started_ns):
    p = Path(path)
    try:
        st = p.stat()
    except OSError:
        return {
            "path": str(p), "exists": False, "mtime_ns": None,
            "size_bytes": None, "fresh": False,
        }
    return {
        "path": str(p),
        "exists": True,
        "mtime_ns": int(st.st_mtime_ns),
        "size_bytes": int(st.st_size),
        "fresh": st.st_mtime_ns >= started_ns - FRESHNESS_TOLERANCE_NS,
    }


def _compute_pss_freshness(sample_path, summary_path, started_ns):
    sample = _file_freshness(sample_path, started_ns)
    summary = _file_freshness(summary_path, started_ns)
    fresh = bool(
        sample["exists"] and sample["fresh"]
        and summary["exists"] and summary["fresh"]
        and (summary["size_bytes"] or 0) > 0)
    return {
        "started_wall_ns": int(started_ns),
        "tolerance_ns": FRESHNESS_TOLERANCE_NS,
        "sample": sample,
        "summary": summary,
        "fresh": fresh,
    }


def _validate_pss_outputs(sample_path, summary_path):
    errors = []
    try:
        summary = json.loads(Path(summary_path).read_text())
        if not isinstance(summary, dict):
            errors.append("pss summary is not a JSON object")
    except (OSError, json.JSONDecodeError) as error:
        errors.append(f"pss summary invalid: {error}")
    try:
        text = Path(sample_path).read_text()
    except OSError as error:
        errors.append(f"pss samples unreadable: {error}")
        return errors
    for line_no, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError as error:
            errors.append(f"pss sample line {line_no} invalid JSON: {error}")
            break
        if not isinstance(value, dict):
            errors.append(f"pss sample line {line_no} is not an object")
            break
    return errors


def _pss_monitor_status(monitor_rc, forced_stop, freshness, validation_errors):
    if forced_stop or (monitor_rc is not None and monitor_rc != 0):
        return "failed"
    if not freshness["fresh"]:
        stale = any(
            item["exists"] and not item["fresh"]
            for item in (freshness["sample"], freshness["summary"]))
        return "stale" if stale else "missing"
    if validation_errors:
        return "failed"
    return "ok"


def _run_mode(args, explicit_labels):
    out_dir = Path(args.out_dir) if args.out_dir else DEFAULT_OUT_DIR
    out_dir.mkdir(parents=True, exist_ok=True)
    adapter = args.adapter or "agentvfs-fc"
    shape = args.shape or "linear"
    cell_dir = out_dir / f"{args.instance}.{adapter}.{shape}"
    env = os.environ.copy()
    env["AGENTVFS_PHASE0_METRICS"] = "1"
    env["AGENTVFS_MEM_OPEN_TIMING"] = "1"
    split_log = (Path(args.split_timing_log) if args.split_timing_log
                 else cell_dir / "run" / "split-legs.log")
    env["AGENTVFS_SPLIT_TIMING_LOG"] = str(split_log)
    driver_errors = []
    monitor_proc = None
    monitor_log_handle = None
    monitor_cmd = None
    monitor_rc = None
    monitor_forced_stop = False
    monitor_started_ns = None
    monitor_status = "disabled"
    pss_freshness = None
    pss_ok = False
    pss_run_dir = None
    pss_out = None
    pss_summary_out = None
    pss_stop = None
    pss_log = None
    if not args.no_pss:
        pss_root = out_dir / "pss"
        pss_root.mkdir(parents=True, exist_ok=True)
        run_id = "{}-{}".format(
            time.strftime("%Y%m%dT%H%M%S", time.gmtime()), os.getpid())
        pss_run_dir = Path(tempfile.mkdtemp(
            prefix=f"{cell_dir.name}-{run_id}-", dir=str(pss_root)))
        pss_out = (Path(args.pss_out) if args.pss_out
                   else pss_run_dir / "live-pss.jsonl")
        pss_summary_out = (
            Path(args.pss_summary_out) if args.pss_summary_out
            else pss_out.with_suffix(".summary.json"))
        pss_stop = pss_run_dir / "stop"
        pss_log = pss_run_dir / "monitor.log"
        for managed in (pss_out, pss_summary_out, pss_stop, pss_log):
            managed.parent.mkdir(parents=True, exist_ok=True)
        removed = []
        for managed in (pss_out, pss_summary_out, pss_stop, pss_log):
            error = _unlink_if_exists(managed, removed)
            if error:
                driver_errors.append(error)
        matches = []
        for value in args.pss_match or []:
            if value and value not in matches:
                matches.append(value)
        if not matches:
            for key in ("AGENTVFS_FC_SANDBOX_BASE", "AGENTVFS_FC_STORE_BASE",
                        "AENV_HOME_PATH", "AENV_DEPS_PATH"):
                value = env.get(key)
                if value and value not in matches:
                    matches.append(value)
            for value in (str(cell_dir),):
                if value not in matches:
                    matches.append(value)
            if "fc" in adapter.lower():
                default_sandbox = env.get("AGENTVFS_FC_SANDBOX_BASE",
                                          "/mnt/disk/asfc")
                if default_sandbox and default_sandbox not in matches:
                    matches.append(default_sandbox)
        monitor_cmd = [
            sys.executable, str(args.monitor),
            "--out", str(pss_out),
            "--summary-out", str(pss_summary_out),
            "--interval", str(args.pss_interval),
            "--seconds", "0",
            "--idle-stop-seconds", "0",
            "--stop-file", str(pss_stop),
            "--scope", args.scenario_id or cell_dir.name,
            "--quiet",
        ]
        for match in matches:
            monitor_cmd += ["--match", match]
        monitor_started_ns = time.time_ns()
        try:
            monitor_log_handle = open(pss_log, "w")
            monitor_proc = subprocess.Popen(
                monitor_cmd, env=env, stdout=monitor_log_handle,
                stderr=subprocess.STDOUT)
        except OSError as error:
            driver_errors.append(f"pss monitor launch failed: {error}")
            monitor_status = "failed"
            if monitor_log_handle is not None:
                monitor_log_handle.close()
                monitor_log_handle = None
    harness_cmd = [
        sys.executable, str(args.harness),
        "--adapter", adapter,
        "--instance", args.instance,
        "--shape", shape,
        "--out-dir", str(out_dir),
    ]
    if args.frozen:
        harness_cmd += ["--frozen", args.frozen]
    if args.think_cap is not None:
        harness_cmd += ["--think-cap", str(args.think_cap)]
    if args.cumulative:
        harness_cmd += ["--cumulative"]
    harness_rc = 1
    try:
        try:
            harness_result = subprocess.run(harness_cmd, env=env)
            harness_rc = harness_result.returncode
        except OSError as error:
            harness_rc = 127
            driver_errors.append(f"harness launch failed: {error}")
    finally:
        if monitor_proc is not None:
            try:
                pss_stop.write_text("stop\n")
            except OSError as error:
                driver_errors.append(f"pss stop-file write failed: {error}")
            try:
                monitor_rc = monitor_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                monitor_forced_stop = True
                monitor_proc.terminate()
                try:
                    monitor_rc = monitor_proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    monitor_proc.kill()
                    monitor_rc = monitor_proc.wait(timeout=5)
        if monitor_log_handle is not None:
            monitor_log_handle.close()
        try:
            if pss_stop is not None and pss_stop.exists():
                pss_stop.unlink()
        except OSError:
            pass
    if not args.no_pss and pss_out is not None and pss_summary_out is not None:
        if monitor_proc is not None and monitor_started_ns is not None:
            pss_freshness = _compute_pss_freshness(
                pss_out, pss_summary_out, monitor_started_ns)
            validation_errors = (
                _validate_pss_outputs(pss_out, pss_summary_out)
                if pss_freshness["fresh"] else [])
            monitor_status = _pss_monitor_status(
                monitor_rc, monitor_forced_stop, pss_freshness,
                validation_errors)
            if monitor_forced_stop:
                driver_errors.append(
                    "pss monitor ignored stop-file and was forcibly terminated")
            if monitor_rc != 0:
                driver_errors.append(
                    f"pss monitor exited with returncode {monitor_rc}")
            if not pss_freshness["fresh"]:
                driver_errors.append(
                    "pss monitor output missing or stale: "
                    f"sample_exists={pss_freshness['sample']['exists']} "
                    f"sample_fresh={pss_freshness['sample']['fresh']} "
                    f"summary_exists={pss_freshness['summary']['exists']} "
                    f"summary_fresh={pss_freshness['summary']['fresh']}")
            for error in validation_errors:
                driver_errors.append(f"pss monitor output invalid: {error}")
            pss_ok = (monitor_rc == 0 and not monitor_forced_stop
                      and pss_freshness["fresh"] and not validation_errors)
        else:
            monitor_status = monitor_status or "failed"
            pss_ok = False
    labels = dict(explicit_labels)
    labels.update({
        "adapter": adapter,
        "instance": args.instance,
        "shape": shape,
        "scenario_id": args.scenario_id or cell_dir.name,
    })
    driver_status = (
        "ok" if harness_rc == 0 and not driver_errors else "failed")
    monitor_fresh = (
        bool(pss_freshness["fresh"]) if pss_freshness is not None else None)
    monitor_info = {
        "returncode": monitor_rc,
        "status": monitor_status,
        "fresh": monitor_fresh,
        "freshness": pss_freshness,
    }
    evidence = build_evidence(
        cell_dir, kind=args.kind, scenario_id=args.scenario_id,
        labels=labels, binary_specs=args.binary, fixture_specs=args.fixture,
        split_timing_log=split_log if split_log.is_file() else None,
        pss_file=pss_out if pss_ok else None,
        pss_summary=pss_summary_out if pss_ok else None,
        discover_pss=False,
        disabled_evidence_roles=(
            ["pss_samples", "pss_summary"] if args.no_pss else []),
        store_dir=args.store_dir, repo_root=args.repo_root, env=env,
        command=args._command,
        driver={
            "mode": "run",
            "status": driver_status,
            "out_dir": str(out_dir),
            "harness_command": harness_cmd,
            "harness_returncode": harness_rc,
            "pss_enabled": not args.no_pss,
            "pss_command": monitor_cmd,
            "pss_run_dir": str(pss_run_dir) if pss_run_dir else None,
            "pss_sample_file": str(pss_out) if pss_out else None,
            "pss_summary_file": (
                str(pss_summary_out) if pss_summary_out else None),
            "pss_monitor_log": str(pss_log) if pss_log else None,
            "monitor_returncode": monitor_rc,
            "monitor_status": monitor_status,
            "monitor_fresh": monitor_fresh,
            "pss_freshness": pss_freshness,
            "monitor_freshness": pss_freshness,
            "monitor": monitor_info,
            "split_timing_log": str(split_log),
            "errors": list(driver_errors),
        },
        mem_open_logs=args.mem_open_log,
        errors=list(args._parse_errors) + list(driver_errors),
    )
    evidence_out = (Path(args.evidence_out) if args.evidence_out
                    else cell_dir / "phase0-evidence.json")
    write_evidence(evidence, evidence_out)
    if not args.quiet:
        print(f"wrote {evidence_out}")
    if harness_rc != 0:
        return harness_rc
    if driver_errors:
        if monitor_rc is not None and monitor_rc > 0:
            return monitor_rc
        return 1
    return 0

def build_parser():
    parser = argparse.ArgumentParser(
        description="Phase 0 measurement driver / evidence aggregator")
    parser.add_argument(
        "--cell-dir", type=Path,
        help="aggregate an existing cell directory instead of running harness")
    parser.add_argument(
        "--out-dir", type=Path,
        help="harness --out-dir (run mode; default "
             f"{DEFAULT_OUT_DIR})")
    parser.add_argument("--adapter", default=None)
    parser.add_argument("--instance")
    parser.add_argument("--shape", choices=["linear", "fanout", "reset"],
                        default=None)
    parser.add_argument("--frozen")
    parser.add_argument("--think-cap", type=float)
    parser.add_argument("--cumulative", action="store_true")
    parser.add_argument("--evidence-out", type=Path)
    parser.add_argument("--scenario-id")
    parser.add_argument("--kind", choices=list(EVIDENCE_KINDS))
    parser.add_argument("--label", action="append", default=[],
                        metavar="KEY=VALUE")
    parser.add_argument("--binary", action="append", default=[],
                        metavar="[NAME=]PATH")
    parser.add_argument("--fixture", action="append", default=[],
                        metavar="[NAME=]PATH")
    parser.add_argument("--store-dir", type=Path)
    parser.add_argument("--split-timing-log", type=Path)
    parser.add_argument("--pss-file", type=Path)
    parser.add_argument("--pss-summary", type=Path)
    parser.add_argument("--no-pss", action="store_true")
    parser.add_argument("--pss", action="store_true",
                        help="enable live PSS monitoring in run mode "
                             "(default; kept for CLI compatibility)")
    parser.add_argument("--mem-open", action="store_true",
                        help="enable AGENTVFS_MEM_OPEN_TIMING in run mode "
                             "(default; kept for CLI compatibility)")
    parser.add_argument("--pss-interval", type=float, default=0.05)
    parser.add_argument("--pss-match", action="append", default=[])
    parser.add_argument("--pss-out", type=Path)
    parser.add_argument("--pss-summary-out", type=Path)
    parser.add_argument("--mem-open-log", action="append", default=[],
                        type=Path)
    parser.add_argument("--repo-root", type=Path, default=REPO_ROOT)
    parser.add_argument("--harness", type=Path, default=DEFAULT_HARNESS)
    parser.add_argument("--monitor", type=Path, default=DEFAULT_MONITOR)
    parser.add_argument("--quiet", action="store_true")
    return parser


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    parser = build_parser()
    args = parser.parse_args(argv)
    args._command = [sys.executable, str(Path(__file__).resolve())] + argv
    args._parse_errors = []
    explicit_labels = _parse_labels(parser, args.label)
    if args.cell_dir is not None:
        if args.out_dir is not None:
            parser.error("--cell-dir and --out-dir are mutually exclusive")
        cell_dir = _resolve_cell_dir_arg(args.cell_dir)
        for name in ("adapter", "instance", "shape"):
            value = getattr(args, name)
            if value is not None:
                explicit_labels[name] = value
        if args.scenario_id is not None:
            explicit_labels["scenario_id"] = args.scenario_id
        evidence = build_evidence(
            cell_dir, kind=args.kind, scenario_id=args.scenario_id,
            labels=explicit_labels, binary_specs=args.binary,
            fixture_specs=args.fixture,
            split_timing_log=args.split_timing_log,
            pss_file=args.pss_file, pss_summary=args.pss_summary,
            store_dir=args.store_dir, repo_root=args.repo_root,
            env=os.environ, command=args._command,
            mem_open_logs=args.mem_open_log, errors=args._parse_errors)
        evidence_out = (Path(args.evidence_out) if args.evidence_out
                        else cell_dir / "phase0-evidence.json")
        write_evidence(evidence, evidence_out)
        if not args.quiet:
            print(f"wrote {evidence_out}")
        return 0
    if not args.instance:
        parser.error("run mode requires --instance (or pass --cell-dir)")
    return _run_mode(args, explicit_labels)


if __name__ == "__main__":
    raise SystemExit(main())

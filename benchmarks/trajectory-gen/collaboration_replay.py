#!/usr/bin/env python3
"""Replay frozen real-LLM edits through agentvfs-repo and evaluate collaboration.

The source episodes are single-agent trajectories. Fan-out branches are derived
from recorded write/edit effects and are always labeled as such in the report;
no live model calls or synthetic conflict contents are used.
"""
from __future__ import annotations

import argparse
import base64
import collections
import difflib
import hashlib
import json
import os
import shlex
import shutil
import stat
import subprocess
import sys
import time
from pathlib import Path
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(REPO / "benchmarks/agent-state"))
sys.path.insert(0, str(REPO / "sdk/python"))

from agentvfs import RepoClient  # noqa: E402
from pi_session_to_replay import MUTATING_TOOLS, convert, load_branch  # noqa: E402
from replay_driver import Driver  # noqa: E402

DEFAULT_INSTANCE = "django__django-14404"
EXECUTABLE_KINDS = {"exec", "write", "edit", "toolcall"}
GENERATED_PARTS = {".git", ".agentvfs", "__pycache__", ".pytest_cache", ".mypy_cache"}


def load_jsonl(path):
    return [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]


def write_json(path, value):
    path = Path(path)
    temporary = path.with_name(f".{path.name}.tmp-{os.getpid()}")
    temporary.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    os.replace(temporary, path)


def write_jsonl(path, steps):
    Path(path).write_text(
        "".join(json.dumps(step, ensure_ascii=False) + "\n" for step in steps)
    )


def step_bytes(step):
    if "content" in step:
        return step["content"].encode()
    if "content_b64" in step:
        return base64.b64decode(step["content_b64"])
    raise ValueError(f"step {step.get('orig')} has no inline content")


def step_digest(step):
    return hashlib.sha256(step_bytes(step)).hexdigest()


def session_step_matches(frozen, converted):
    keys = (
        "kind", "command", "path", "content", "content_b64", "edits",
        "unified_diff", "count", "seconds", "offset", "limit",
    )
    return all(frozen.get(key) == converted.get(key) for key in keys if key in converted)


def checkpoint_for(step, boundary, remaining):
    turn = step["turn"]
    if boundary == "tool":
        return step["tool"] in MUTATING_TOOLS
    if turn not in {
        item["turn"] for item in remaining if item.get("tool") in MUTATING_TOOLS
    }:
        return False
    later_tools = [item for item in remaining[1:] if item["kind"] != "think"]
    return not later_tools or later_tools[0]["turn"] != turn


def make_checkpoint(step, instance, sequence, source_orig):
    return {
        "kind": "verb",
        "verb": "checkpoint",
        "label": f"gate39:{instance}:turn-{step['turn']}:{step['tool']}",
        "turn": step["turn"],
        "tool_call": step["tool_call"],
        "tool": step["tool"],
        "checkpoint_sequence": sequence,
        "source_orig": source_orig,
    }


def annotate_trajectory(instance, frozen_dir, generation_dir, out_dir):
    frozen_dir = Path(frozen_dir)
    meta = json.loads((frozen_dir / f"{instance}.meta.json").read_text())
    manifest_path = frozen_dir / "FREEZE.json"
    if manifest_path.exists():
        registered = json.loads(manifest_path.read_text())["instances"][instance]
        for key in ("provider", "model", "base_commit", "image", "image_digest", "replay_class"):
            if key not in meta and key in registered:
                meta[key] = registered[key]
    if meta["replay_class"] != "clean":
        raise ValueError(f"{instance}: replay_class={meta['replay_class']}, need clean")
    session = Path(generation_dir) / instance / "sessions" / meta["session_file"]
    header, branch = load_branch(str(session))
    schedule, _ = convert(branch, with_provenance=True)
    frozen = load_jsonl(frozen_dir / f"{instance}.steps.jsonl")
    annotated = []
    schedule_index = 0
    frozen_index = 0
    checkpoints = 0
    while frozen_index < len(frozen):
        step = dict(frozen[frozen_index])
        step["orig"] = frozen_index
        if step["kind"] == "marker" or step.get("source") == "trace":
            annotated.append(step)
            frozen_index += 1
            continue
        if schedule_index >= len(schedule):
            raise ValueError(f"{instance}: extra frozen session step {frozen_index}")
        converted_step = schedule[schedule_index]
        if not session_step_matches(step, converted_step):
            raise ValueError(
                f"{instance}: frozen/session mismatch at step {frozen_index}: "
                f"{step} != {converted_step}"
            )
        for key in ("turn", "tool_call", "tool"):
            if key in converted_step:
                step[key] = converted_step[key]
        if step["kind"] == "edit" and step.get("source") != "trace":
            annotated.append({
                "kind": "capture",
                "name": "edit-preimage",
                "path": step["path"],
                "orig": frozen_index,
            })
        annotated.append(step)
        trace = []
        next_index = frozen_index + 1
        while next_index < len(frozen) and frozen[next_index].get("source") == "trace":
            traced = dict(frozen[next_index])
            traced["orig"] = next_index
            for key in ("turn", "tool_call", "tool"):
                if key in converted_step:
                    traced[key] = converted_step[key]
            trace.append(traced)
            next_index += 1
        annotated.extend(trace)
        if "tool_call" in converted_step and checkpoint_for(
            converted_step, "tool", schedule[schedule_index:]
        ):
            checkpoints += 1
            annotated.append(make_checkpoint(converted_step, instance, checkpoints, frozen_index))
        frozen_index = next_index
        schedule_index += 1
    if schedule_index != len(schedule):
        raise ValueError(
            f"{instance}: matched {schedule_index}/{len(schedule)} converted steps"
        )
    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    write_jsonl(out_dir / "annotated.jsonl", annotated)
    tool_results = {
        entry["message"].get("toolCallId"): bool(entry["message"].get("isError"))
        for entry in branch
        if entry.get("type") == "message" and entry["message"].get("role") == "toolResult"
    }
    image_digests = meta.get("image_digest", [])
    if isinstance(image_digests, str):
        image_digests = json.loads(image_digests)
    info = {
        "instance": instance,
        "session_id": header.get("id"),
        "provider": meta["provider"],
        "model": meta["model"],
        "base_commit": meta["base_commit"],
        "image": meta["image"],
        "image_digests": image_digests,
        "tool_result_is_error": tool_results,
        "replay_class": meta["replay_class"],
        "frozen_steps": len(frozen),
        "annotated_steps": len(annotated),
        "checkpoints": checkpoints,
        "live_llm_calls": 0,
        "topology": "real-llm-single-agent-trace; derived collaboration branches",
    }
    write_json(out_dir / "trajectory.json", info)
    return annotated, info


def usable_project_path(path):
    if not path.startswith("/testbed/"):
        return False
    parts = Path(path).parts
    return not any(part in GENERATED_PARTS for part in parts)


def effect_steps(annotated):
    result = []
    for step in annotated:
        if step["kind"] not in ("write", "edit") or not usable_project_path(step.get("path", "")):
            continue
        if step["kind"] == "write" and not ("content" in step or "content_b64" in step):
            continue
        if step["kind"] == "edit" and not ("edits" in step or "unified_diff" in step):
            continue
        if "turn" not in step or "tool_call" not in step:
            continue
        result.append(step)
    return result


def select_derived_effects(annotated):
    effects = effect_steps(annotated)
    versions = {}
    for step in effects:
        if step["kind"] == "write":
            versions.setdefault(step["path"], {}).setdefault(step_digest(step), step)
    repeated = [(path, list(by_digest.values())) for path, by_digest in versions.items() if len(by_digest) > 1]
    repeated.sort(key=lambda item: (len(item[1]), item[0]))
    for conflict_path, pair in repeated:
        others = [step for step in effects if step["path"] != conflict_path]
        clean = next((step for step in others if step["kind"] == "write"), None)
        main = next(
            (step for step in others if step["kind"] == "edit" and step is not clean),
            None,
        )
        if main is None:
            main = next(
                (step for step in others if step["kind"] == "write" and step is not clean),
                None,
            )
        if clean is not None and main is not None:
            return {"main": main, "a": pair[0], "b": pair[1], "c": clean}
    raise ValueError("no real same-path write versions plus two independent real effects")


def host_effect_path(root, step):
    raw = Path(step["path"])
    relative = raw.relative_to("/testbed") if raw.is_absolute() else raw
    if not relative.parts or any(part in ("", ".", "..", ".agentvfs") for part in relative.parts):
        raise ValueError(f"unsafe effect path: {raw}")
    root = Path(root).resolve()
    target = root.joinpath(relative)
    parent = target.parent.resolve()
    try:
        parent.relative_to(root)
    except ValueError as error:
        raise ValueError(f"effect parent escapes workspace: {raw}") from error
    if target.is_symlink():
        raise ValueError(f"effect target is a symlink: {raw}")
    return relative, target


def apply_real_effect(root, step):
    relative, target = host_effect_path(root, step)
    local = dict(step)
    local["path"] = str(relative)
    driver = SimpleNamespace(workspace=str(root))
    if step["kind"] == "write":
        rc = Driver.step_write(driver, local)
    elif step["kind"] == "edit":
        rc = Driver.step_edit(driver, local)
    else:
        raise ValueError(f"unsupported derived effect: {step['kind']}")
    if rc != 0:
        raise RuntimeError(f"real effect orig={step['orig']} failed rc={rc} on {target}")
    return hashlib.sha256(target.read_bytes()).hexdigest()


def commit_provenance(info, step, role):
    return {
        "agent": f"pi:{info['model']}",
        "task": info["instance"],
        "turn": step["turn"],
        "tool_call": step["tool_call"],
    }


class Authority:
    def __init__(self, directory, repo_bin):
        self.directory = Path(directory)
        self.directory.mkdir(parents=True, exist_ok=True)
        self.repo_bin = str(repo_bin)
        self.store = self.directory / "store"
        self.socket = Path(f"/tmp/agentvfs-g39-{os.getpid()}.sock")
        self.process = None
        self.log = None

    def start(self):
        try:
            self.socket.unlink()
        except FileNotFoundError:
            pass
        self.log = open(self.directory / "authority.log", "ab")
        self.process = subprocess.Popen(
            [self.repo_bin, "serve", "--store", str(self.store), "--socket", str(self.socket)],
            stdout=self.log,
            stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError("agentvfs-repo exited during startup")
            try:
                RepoClient(str(self.socket), timeout=2).ping()
                return RepoClient(str(self.socket), timeout=300)
            except Exception:
                time.sleep(0.05)
        raise TimeoutError("agentvfs-repo did not become ready")

    def kill9(self):
        if self.process is not None and self.process.poll() is None:
            self.process.kill()
        if self.process is not None:
            self.process.wait(timeout=30)
        if self.log is not None:
            self.log.close()
            self.log = None

    def stop(self):
        if self.process is not None and self.process.poll() is None:
            try:
                RepoClient(str(self.socket), timeout=10).shutdown()
            except Exception:
                self.process.kill()
        if self.process is not None:
            self.process.wait(timeout=30)
        if self.log is not None:
            self.log.close()
            self.log = None
        try:
            self.socket.unlink()
        except FileNotFoundError:
            pass


def ensure_image(image, expected_digests):
    if subprocess.run(["docker", "image", "inspect", image], capture_output=True).returncode != 0:
        subprocess.run(["docker", "pull", image], check=True)
    actual = json.loads(subprocess.check_output(
        ["docker", "image", "inspect", image, "--format", "{{json .RepoDigests}}"],
        text=True,
    ))
    if expected_digests and not any(digest in actual for digest in expected_digests):
        raise ValueError(f"image digest mismatch: expected {expected_digests}, got {actual}")


def verify_seeded_commit(root, expected):
    actual = subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
    ).strip()
    ancestor = subprocess.run(
        ["git", "-C", str(root), "merge-base", "--is-ancestor", expected, actual],
        capture_output=True,
    )
    if ancestor.returncode != 0:
        raise ValueError(f"frozen base {expected} is not an ancestor of seeded HEAD {actual}")
    setup_commits = int(subprocess.check_output(
        ["git", "-C", str(root), "rev-list", "--count", f"{expected}..{actual}"],
        text=True,
    ).strip())
    return {"seeded_head": actual, "seeded_setup_commits": setup_commits}


def seed_testbed(image, root):
    root = Path(root)
    if root.exists() and any(root.iterdir()):
        raise ValueError(f"seed root is not empty: {root}")
    root.mkdir(parents=True, exist_ok=True)
    process = subprocess.Popen(
        ["docker", "run", "--rm", "--network", "none", "--entrypoint", "tar",
         image, "-C", "/testbed", "-cf", "-", "."],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    extracted = subprocess.run(["tar", "-xf", "-", "-C", str(root)], stdin=process.stdout, capture_output=True)
    process.stdout.close()
    docker_error = process.stderr.read().decode(errors="replace")
    docker_rc = process.wait()
    if docker_rc or extracted.returncode:
        raise RuntimeError(f"failed to seed /testbed: docker={docker_rc} {docker_error}; tar={extracted.stderr.decode(errors='replace')}")
    exclude = root / ".git/info/exclude"
    if exclude.exists() and ".agentvfs/" not in exclude.read_text().splitlines():
        with exclude.open("a") as handle:
            handle.write("\n.agentvfs/\n")


def operation_fallback(reason):
    return [], {"status": "fallback", "reason": reason, "operations": 0, "replacement_bytes": 0}


def pi_edit_operations(preimage, postimage, step):
    edits = step.get("edits")
    if not edits:
        return operation_fallback("not-a-pi-text-edit")
    replacements = []
    for edit in edits:
        old = edit["oldText"].encode("utf-8", "surrogateescape")
        new = edit["newText"].encode("utf-8", "surrogateescape")
        if not old or preimage.count(old) != 1:
            return operation_fallback("oldText is empty or not unique in the pre-image")
        if len(new) > 256 * 1024:
            return operation_fallback("replacement exceeds the AVC3 per-operation cap")
        start = preimage.index(old)
        replacements.append((start, start + len(old), new))
    replacements.sort(key=lambda item: (item[0], item[1]))
    if len(replacements) > 64 or sum(len(new) for _, _, new in replacements) > 512 * 1024:
        return operation_fallback("operation count or total replacement bytes exceeds AVC3 caps")
    output = bytearray()
    cursor = 0
    for start, end, new in replacements:
        if start < cursor or end > len(preimage):
            return operation_fallback("operations overlap in original-file coordinates")
        output.extend(preimage[cursor:start])
        output.extend(new)
        cursor = end
    output.extend(preimage[cursor:])
    if bytes(output) != postimage:
        return operation_fallback("operations do not reproduce the checkpoint post-image")
    raw_path = step["path"]
    if not raw_path.startswith("/testbed/"):
        return operation_fallback("edit path is outside /testbed")
    vpath = raw_path.removeprefix("/testbed").encode()
    operations = [
        {
            "path_hex": vpath.hex(),
            "start": start,
            "end": end,
            "replacement_hex": new.hex(),
        }
        for start, end, new in replacements
    ]
    return operations, {
        "status": "captured",
        "operations": len(operations),
        "replacement_bytes": sum(len(new) for _, _, new in replacements),
    }


def capture_checkpoint_operations(run_dir, root, request, annotated):
    source_orig = request.get("source_orig")
    source = next(
        (
            step for step in annotated
            if step["kind"] == "edit" and step.get("orig") == source_orig
            and step.get("source") != "trace"
        ),
        None,
    )
    if source is None:
        return operation_fallback(f"missing Pi edit source for orig {source_orig}")
    preimage_path = Path(run_dir) / "run/edit-preimages" / f"orig-{source_orig}.bin"
    try:
        preimage = preimage_path.read_bytes()
    except OSError as error:
        return operation_fallback(f"pre-image unavailable: {error}")
    _, postimage_path = host_effect_path(root, source)
    try:
        postimage = postimage_path.read_bytes()
    except OSError as error:
        return operation_fallback(f"post-image unavailable: {error}")
    return pi_edit_operations(preimage, postimage, source)


def docker_replay(client, info, annotated_path, root, run_dir, repo_root):
    """Replay as root for system-path fidelity, normalizing only /testbed ownership
    at each quiescent checkpoint so the host authority can harvest it. Git's
    safe.directory exception is scoped to this known workspace through the
    driver's environment, never a global config mutation.
    """
    annotated = load_jsonl(annotated_path)
    root = Path(root)
    run_dir = Path(run_dir)
    (run_dir / "run").mkdir(parents=True, exist_ok=True)
    shutil.copy2(repo_root / "benchmarks/agent-state/replay_driver.py", run_dir / "replay_driver.py")
    name = f"agentvfs-g39-{os.getpid()}"
    mirror = repo_root / "benchmarks/agent-state/mirror"
    command = [
        "docker", "run", "-d", "--name", name, "--network", "none",
        "-e", "HOME=/root", "-v", f"{run_dir}:/work", "-v", f"{root}:/testbed",
    ]
    if mirror.exists():
        command += ["-v", f"{mirror}:/mirror:ro"]
    command += [info["image"], "sleep", "infinity"]
    subprocess.run(command, check=True, capture_output=True)
    metrics = []
    driver_log = open(run_dir / "run/driver.log", "wb")
    process = None
    try:
        process = subprocess.Popen(
            ["docker", "exec", "-e", "AGENTSTATE_MIRROR=/mirror",
             "-e", "GIT_CONFIG_COUNT=1",
             "-e", "GIT_CONFIG_KEY_0=safe.directory",
             "-e", "GIT_CONFIG_VALUE_0=/testbed", name,
             "python3", "/work/replay_driver.py", "/work/annotated.jsonl",
             "--workspace", "/testbed", "--run-dir", "/work/run", "--think-cap", "0"],
            stdout=driver_log,
            stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 3600
        mailbox = run_dir / "run"
        while process.poll() is None or list(mailbox.glob("atverb-*.json")):
            if time.monotonic() > deadline:
                process.kill()
                raise TimeoutError("real trajectory replay exceeded one hour")
            for request_path in sorted(mailbox.glob("atverb-*.json")):
                try:
                    request = json.loads(request_path.read_text())
                    request_path.unlink()
                except (json.JSONDecodeError, FileNotFoundError):
                    continue
                started = time.perf_counter()
                edit_ops = []
                operation_capture = {"status": "not_applicable", "operations": 0, "replacement_bytes": 0}
                try:
                    if request["verb"] != "checkpoint":
                        raise ValueError(f"unsupported Gate39 verb: {request['verb']}")
                    subprocess.run(
                        ["docker", "exec", name, "chown", "-R",
                         f"{os.getuid()}:{os.getgid()}", "/testbed"],
                        check=True,
                        capture_output=True,
                    )
                    if request["tool"] == "edit":
                        edit_ops, operation_capture = capture_checkpoint_operations(
                            run_dir, root, request, annotated
                        )
                    result = client.commit(
                        "trajectory",
                        agent=f"pi:{info['model']}",
                        task=info["instance"],
                        turn=request["turn"],
                        tool_call=request["tool_call"],
                        edit_ops=edit_ops,
                    )
                    if operation_capture["status"] == "captured":
                        persisted = client.show(result["commit"])["commit"]["commit"]["edit_ops"]
                        if persisted != edit_ops:
                            raise AssertionError(
                                f"edit operations changed during persistence: {persisted} != {edit_ops}"
                            )
                    error = None
                    ok = True
                except Exception as caught:
                    result = None
                    error = f"{type(caught).__name__}: {caught}"
                    ok = False
                metrics.append({
                    "seq": request["seq"],
                    "pc": request.get("pc"),
                    "source_orig": request.get("source_orig"),
                    "turn": request["turn"],
                    "tool_call": request["tool_call"],
                    "tool": request["tool"],
                    "operation_capture": operation_capture,
                    "commit": result.get("commit") if result else None,
                    "latency_ms": (time.perf_counter() - started) * 1000,
                    "ok": ok,
                    "error": error,
                })
                write_json(mailbox / f"go-{request['seq']}.json", {"ok": ok})
            time.sleep(0.02)
        rc = process.wait()
        driver_log.close()
        validation = validate_replay(run_dir, metrics, rc, info["tool_result_is_error"])
    finally:
        if process is not None and process.poll() is None:
            process.kill()
        if not driver_log.closed:
            driver_log.close()
        subprocess.run(["docker", "rm", "-f", name], check=False, capture_output=True)
    write_json(run_dir / "replay-commits.json", metrics)
    return metrics, validation


def validate_replay(run_dir, metrics, driver_rc, tool_results):
    run_dir = Path(run_dir)
    if driver_rc != 0:
        raise RuntimeError(f"replay driver exited {driver_rc}; see {run_dir / 'run/driver.log'}")
    failures = [metric for metric in metrics if not metric["ok"]]
    if failures:
        raise RuntimeError(f"repository commits failed: {failures}")
    annotated = load_jsonl(run_dir / "annotated.jsonl")
    expected = {
        step["orig"] for step in annotated
        if step["kind"] in EXECUTABLE_KINDS and "orig" in step
    }
    executed = set()
    actual_rc = {}
    verb_failures = []
    for line in (run_dir / "run/driver.log").read_text(errors="replace").splitlines():
        if "STEP {" not in line:
            continue
        record = json.loads(line.split("STEP ", 1)[1])
        if record.get("kind") in EXECUTABLE_KINDS and record.get("orig") is not None:
            executed.add(record["orig"])
        if record.get("orig") is not None and record.get("kind") != "capture":
            actual_rc.setdefault(record["orig"], record["rc"])
        if record.get("kind") == "verb" and record.get("rc") != 0:
            verb_failures.append(record)
    missing = sorted(expected - executed)
    rc_mismatches = []
    compared = 0
    for step in annotated:
        if step["kind"] not in ("exec", "write", "edit", "read"):
            continue
        if step.get("source") == "trace" or "tool_call" not in step:
            continue
        orig = step["orig"]
        call = step["tool_call"]
        if call not in tool_results or orig not in actual_rc:
            rc_mismatches.append({"orig": orig, "tool_call": call, "error": "missing generation or replay result"})
            continue
        compared += 1
        expected_error = tool_results[call]
        replay_error = actual_rc[orig] != 0
        if replay_error != expected_error:
            rc_mismatches.append({
                "orig": orig,
                "tool_call": call,
                "generation_is_error": expected_error,
                "replay_rc": actual_rc[orig],
            })
    if missing or verb_failures or rc_mismatches or not (run_dir / "run/steps-log.csv").exists():
        raise RuntimeError(
            f"replay validation failed: missing={missing[:20]} "
            f"verb_failures={verb_failures} rc_mismatches={rc_mismatches}"
        )
    return {
        "expected_steps": len(expected),
        "executed_steps": len(executed),
        "missing_steps": 0,
        "generation_rc_pairs": compared,
        "generation_rc_mismatches": 0,
    }


def operation_capture_summary(metrics):
    captures = [
        metric.get(
            "operation_capture",
            {"status": "not_applicable", "operations": 0, "replacement_bytes": 0},
        )
        for metric in metrics
    ]
    fallbacks = [
        {"source_orig": metric.get("source_orig"), **capture}
        for metric, capture in zip(metrics, captures)
        if capture["status"] == "fallback"
    ]
    return {
        "captured_commits": sum(
            capture["status"] == "captured" for capture in captures
        ),
        "operations": sum(capture["operations"] for capture in captures),
        "replacement_bytes": sum(capture["replacement_bytes"] for capture in captures),
        "fallbacks": fallbacks,
    }


def materialized_digest(root, step):
    _, target = host_effect_path(root, step)
    return hashlib.sha256(target.read_bytes()).hexdigest()


def verify_provenance(client, commit, info, step, role):
    recorded = client.show(commit)["commit"]["commit"]
    expected = commit_provenance(info, step, role)
    actual = {
        "agent": recorded["agent_id"],
        "task": recorded["task_id"],
        "turn": recorded["turn_id"],
        "tool_call": recorded["tool_call_id"],
    }
    wanted = {key: expected[key] for key in actual}
    if actual != wanted:
        raise AssertionError(f"commit provenance mismatch: {actual} != {wanted}")


def derived_branch(client, info, role, base, root, step):
    client.workspace_create(role, f"agents/{role}/main", from_head=base, root=str(root))
    digest = apply_real_effect(root, step)
    result = client.commit(role, **commit_provenance(info, step, role))
    verify_provenance(client, result["commit"], info, step, role)
    return {"workspace": role, "branch": f"agents/{role}/main", "head": result["commit"], "root": root, "digest": digest}


def line_edits(base_lines, side_lines):
    matcher = difflib.SequenceMatcher(a=base_lines, b=side_lines, autojunk=False)
    return [
        (start, end, side_lines[new_start:new_end])
        for tag, start, end, new_start, new_end in matcher.get_opcodes()
        if tag != "equal"
    ]


def independent_text_merge(base, ours, theirs):
    base_lines = base.decode("utf-8").splitlines(keepends=True)
    ours_lines = ours.decode("utf-8").splitlines(keepends=True)
    theirs_lines = theirs.decode("utf-8").splitlines(keepends=True)
    edits = line_edits(base_lines, ours_lines) + line_edits(base_lines, theirs_lines)
    unique = []
    for edit in edits:
        if edit not in unique:
            unique.append(edit)
    ordered = sorted(unique, key=lambda edit: (edit[0], edit[1]))
    for index, (start, end, _) in enumerate(ordered):
        for other_start, other_end, _ in ordered[index + 1:]:
            if start == other_start and end == other_end:
                raise ValueError("independent oracle found different edits at one base range")
            if start == end or other_start == other_end:
                if start == other_start:
                    raise ValueError("independent oracle found different insertions at one base point")
                continue
            if max(start, other_start) < min(end, other_end):
                raise ValueError("independent oracle found overlapping base ranges")
    merged = list(base_lines)
    for start, end, replacement in reversed(ordered):
        merged[start:end] = replacement
    return "".join(merged).encode("utf-8")


def conflict_plan(report):
    conflicts = []
    for index, step in enumerate(report["steps"]):
        status = step["status"]
        if isinstance(status, dict) and "Conflicted" in status:
            conflicts.append((index, status["Conflicted"]["plan"]))
    if len(conflicts) != 1:
        raise AssertionError(f"expected exactly one conflict, got {report}")
    return conflicts[0]


def run_derived_collaboration(authority, client, info, annotated, base, run_dir):
    selected = select_derived_effects(annotated)
    derived_dir = Path(run_dir) / "derived"
    derived_dir.mkdir()
    sources = {
        role: derived_branch(client, info, role, base, derived_dir / role, selected[role])
        for role in ("a", "b", "c")
    }
    integration_root = derived_dir / "integration"
    client.workspace_create("integration", "integration/main", from_head=base, root=str(integration_root))
    main_digest = apply_real_effect(integration_root, selected["main"])
    parent = client.commit("integration", **commit_provenance(info, selected["main"], "main"))["commit"]
    verify_provenance(client, parent, info, selected["main"], "main")
    operation = f"gate39-{info['instance']}-{os.getpid()}"
    fan_request = {
        "operation_id": operation,
        "sources": [sources[role]["branch"] for role in ("a", "b", "c")],
        "continue_on_conflict": True,
        "agent": "gate39-coordinator",
        "task": info["instance"],
        "turn": max(step["turn"] for step in selected.values()),
        "tool_call": "derived-fan-in",
    }
    initial = client.fan_in("integration", **fan_request)
    merge_a = initial["steps"][0]["status"]["Integrated"]["commit"]
    detailed_plan = None
    if initial["status"] == "Complete":
        merge_b = initial["steps"][1]["status"]["Integrated"]["commit"]
        merge_c = initial["steps"][2]["status"]["Integrated"]["commit"]
        final = initial
    elif initial["status"] == "CompletedWithIssues":
        conflict_index, plan = conflict_plan(initial)
        if conflict_index != 1:
            raise AssertionError(f"expected B to be the conflicted source: {initial}")
        if initial["steps"][2]["status"].get("Integrated") is None:
            raise AssertionError(f"C did not integrate after B conflict: {initial}")
        merge_c = initial["steps"][2]["status"]["Integrated"]["commit"]
        detailed_plan = client.merge_status(plan["id"])
        for conflict in detailed_plan["conflicts"]:
            client.merge_resolve(plan["id"], path_hex=conflict["path_hex"], resolution="theirs")
        ready = client.merge_status(plan["id"])
        if ready["status"] != "ready":
            raise AssertionError(f"real B resolution did not make plan ready: {ready}")
    else:
        raise AssertionError(f"unexpected fan-in result: {initial}")
    client.checkpoint()
    authority.kill9()
    client = authority.start()
    client.workspace_attach("integration", branch="integration/main")
    recovered = client.fan_in_status(operation)
    if recovered["operation_id"] != operation:
        raise AssertionError("fan-in report did not recover")
    if detailed_plan is None:
        if recovered != initial:
            raise AssertionError("clean fan-in report changed across authority restart")
        final = client.fan_in("integration", **fan_request)
        if final != initial:
            raise AssertionError("clean fan-in replay is not idempotent")
    else:
        final = client.fan_in_continue("integration", operation)
    if final["status"] != "Complete":
        raise AssertionError(f"fan-in did not complete: {final}")
    merge_b = final["steps"][1]["status"]["Integrated"]["commit"]
    final_head = final["final_head"]
    expected_final_head = merge_c if detailed_plan is None else merge_b
    if final_head != expected_final_head:
        raise AssertionError("final integration head does not match the merge sequence")
    commits = {entry["id"]: entry["commit"] for entry in client.log("integration", limit=50)}
    if commits[merge_a]["parents"] != [parent, sources["a"]["head"]]:
        raise AssertionError("A merge ancestry mismatch")
    if detailed_plan is None:
        if commits[merge_b]["parents"] != [merge_a, sources["b"]["head"]]:
            raise AssertionError("automatic B merge ancestry mismatch")
        if commits[merge_c]["parents"] != [merge_b, sources["c"]["head"]]:
            raise AssertionError("automatic C merge ancestry mismatch")
    else:
        if commits[merge_c]["parents"] != [merge_a, sources["c"]["head"]]:
            raise AssertionError("C merge ancestry mismatch")
        if commits[merge_b]["parents"] != [merge_c, sources["b"]["head"]]:
            raise AssertionError("B replanned merge ancestry mismatch")
    client.checkpoint()
    client.gc()
    authority.kill9()
    client = authority.start()
    if client.fan_in_status(operation)["final_head"] != final_head:
        raise AssertionError("final fan-in head changed across GC/restart")
    verify_root = derived_dir / "verify"
    client.workspace_create("verify", "verify/final", from_head=final_head, root=str(verify_root))
    final_b_digest = materialized_digest(verify_root, selected["b"])
    if detailed_plan is not None:
        if final_b_digest != sources["b"]["digest"]:
            raise AssertionError("final conflict content is not the real B version")
        merge_oracle = "recorded B version selected by durable theirs resolution"
    elif final_b_digest == sources["b"]["digest"]:
        merge_oracle = "automatic merge equals the complete recorded B version"
    else:
        _, base_path = host_effect_path(integration_root, selected["a"])
        _, a_path = host_effect_path(sources["a"]["root"], selected["a"])
        _, b_path = host_effect_path(sources["b"]["root"], selected["b"])
        expected_bytes = independent_text_merge(
            base_path.read_bytes(), a_path.read_bytes(), b_path.read_bytes()
        )
        if final_b_digest != hashlib.sha256(expected_bytes).hexdigest():
            raise AssertionError("automatic merged content differs from the independent text oracle")
        merge_oracle = "independent non-overlapping text three-way merge"
    if materialized_digest(verify_root, selected["c"]) != sources["c"]["digest"]:
        raise AssertionError("final clean-source content mismatch")
    if materialized_digest(verify_root, selected["main"]) != main_digest:
        raise AssertionError("final integration-parent content mismatch")
    return client, {
        "operation_id": operation,
        "topology": "real LLM effects; derived A/B/C branch topology",
        "natural_multi_agent_trace": False,
        "selected_effects": {
            role: {"orig": step["orig"], "kind": step["kind"], "path": step["path"],
                   "turn": step["turn"], "tool_call": step["tool_call"],
                   "sha256_after_replay": main_digest if role == "main" else sources[role]["digest"]}
            for role, step in selected.items()
        },
        "base": base,
        "integration_parent": parent,
        "source_heads": {role: source["head"] for role, source in sources.items()},
        "initial_status": initial["status"],
        "conflicts": 0 if detailed_plan is None else len(detailed_plan["conflicts"]),
        "automatic_integrated_sources": 3 if detailed_plan is None else 2,
        "resolver_interventions": 0 if detailed_plan is None else 1,
        "resolved_bytes": 0 if detailed_plan is None else len(step_bytes(selected["b"])),
        "merge_commits": {"a": merge_a, "b": merge_b, "c": merge_c},
        "final_head": final_head,
        "final_merge_content_oracle": merge_oracle,
        "recovery": (
            "authority SIGKILL after durable resolution; fan-in continue; GC; second restart"
            if detailed_plan is not None
            else "authority SIGKILL; idempotent clean replay; GC; second restart"
        ),
        "final_content_verified": True,
        "ancestry_verified": True,
    }


def corpus_census(frozen_dir):
    frozen_dir = Path(frozen_dir)
    instances = json.loads((frozen_dir / "FREEZE.json").read_text())["instances"]
    clean = [instance for instance, meta in instances.items() if meta["replay_class"] == "clean"]
    totals = collections.Counter()
    models = collections.Counter()
    candidate_instances = []
    for instance in clean:
        meta = instances[instance]
        models[meta["model"]] += 1
        versions = {}
        session_effects = collections.Counter()
        derived_paths = set()
        for line in (frozen_dir / f"{instance}.steps.jsonl").open():
            step = json.loads(line)
            kind = step["kind"]
            if kind in ("exec", "write", "edit"):
                totals[kind] += 1
            if kind == "exec":
                try:
                    tokens = shlex.split(step["command"])
                except ValueError:
                    tokens = []
                if "mv" in tokens:
                    totals["exec_mv_token_candidates"] += 1
            path = step.get("path", "")
            if kind not in ("write", "edit") or not usable_project_path(path):
                continue
            derived_paths.add(path)
            if step.get("source") != "trace":
                session_effects[path] += 1
            if kind == "write" and ("content" in step or "content_b64" in step):
                versions.setdefault(path, set()).add(step_digest(step))
        totals["project_effect_paths"] += len(derived_paths)
        totals["multi_session_effect_paths"] += sum(
            1 for count in session_effects.values() if count > 1
        )
        repeated = sum(1 for path_versions in versions.values() if len(path_versions) > 1)
        totals["same_path_write_version_paths"] += repeated
        if repeated:
            totals["episodes_with_same_path_write_versions"] += 1
        if repeated and len(derived_paths) >= 3:
            candidate_instances.append(instance)
        if len(session_effects) > 1:
            totals["episodes_with_multiple_session_effect_paths"] += 1
    result = {
        "episodes": len(clean),
        "models": dict(sorted(models.items())),
        "steps": dict(sorted(totals.items())),
        "derived_collaboration_candidates": len(candidate_instances),
        "candidate_instances": candidate_instances,
        "rename_observation": "fanotify trace omits rename events; exec_mv_token_candidates is only a shell-token count, not a filesystem rename rate",
        "scope": "clean frozen real-LLM single-agent episodes; no branch topology inferred",
    }
    return result


def directory_manifest(root):
    root = Path(root)
    manifest = {}
    for directory, dirnames, filenames in os.walk(root):
        relative_dir = Path(directory).relative_to(root)
        if relative_dir.parts and relative_dir.parts[0] == ".agentvfs":
            dirnames[:] = []
            continue
        dirnames[:] = sorted(name for name in dirnames if name != ".agentvfs")
        for name in sorted(dirnames + filenames):
            path = Path(directory) / name
            relative = str(path.relative_to(root))
            info = path.lstat()
            if path.is_symlink():
                manifest[relative] = ("symlink", os.readlink(path))
            elif path.is_dir():
                manifest[relative] = ("dir", stat.S_IMODE(info.st_mode))
            else:
                manifest[relative] = (
                    "file",
                    stat.S_IMODE(info.st_mode),
                    hashlib.sha256(path.read_bytes()).hexdigest(),
                )
    return manifest


def verify_replay_materialization(client, head, source_root, run_dir):
    status = client.status("trajectory", harvest=True)
    if status["tree"]["dirty"] or client.diff("trajectory", harvest=True):
        raise AssertionError("trajectory is dirty after its last tool-boundary commit")
    verify_root = Path(run_dir) / "replay-verify"
    client.workspace_create("replay-verify", "verify/replay", from_head=head, root=str(verify_root))
    expected = directory_manifest(source_root)
    actual = directory_manifest(verify_root)
    if actual != expected:
        keys = sorted(set(actual) | set(expected))
        differences = [key for key in keys if actual.get(key) != expected.get(key)]
        raise AssertionError(f"fresh replay materialization differs at {differences[:20]}")
    return {"fresh_materialization_verified": True, "verified_paths": len(expected)}


def attach_seeded_workspace(client, workspace, branch, root):
    root = Path(root)
    metadata_dir = root / ".agentvfs"
    metadata_dir.mkdir()
    if metadata_dir.is_symlink():
        raise ValueError(f"metadata directory must not be a symlink: {metadata_dir}")
    metadata = {
        "format": 1,
        "branch": branch,
        "materialized_head": None,
        "committed_head": None,
    }
    temporary = metadata_dir / f".workspace-{os.getpid()}.tmp"
    target = metadata_dir / "workspace.json"
    try:
        with temporary.open("x") as handle:
            json.dump(metadata, handle, indent=2)
        os.link(temporary, target)
    finally:
        temporary.unlink(missing_ok=True)
    return client.workspace_attach(workspace, root=str(root))


def run_gate39(args):
    frozen_dir = Path(args.frozen).resolve()
    generation_dir = Path(args.generation).resolve()
    out_parent = Path(args.out_dir).resolve()
    out_parent.mkdir(parents=True, exist_ok=True)
    run_dir = out_parent / f"{args.instance}-{int(time.time())}-{os.getpid()}"
    run_dir.mkdir()
    census = corpus_census(frozen_dir) if args.census else None
    if census is not None:
        write_json(run_dir / "corpus-census.json", census)
    annotated, info = annotate_trajectory(args.instance, frozen_dir, generation_dir, run_dir)
    ensure_image(info["image"], info["image_digests"])
    trajectory_root = run_dir / "trajectory-root"
    seed_testbed(info["image"], trajectory_root)
    info.update(verify_seeded_commit(trajectory_root, info["base_commit"]))
    authority = Authority(run_dir / "authority", args.repo_bin)
    client = None
    replay_metrics = []
    replay_validation = {
        "expected_steps": 0,
        "executed_steps": 0,
        "missing_steps": 0,
        "generation_rc_pairs": 0,
        "generation_rc_mismatches": 0,
        "fresh_materialization_verified": False,
        "verified_paths": 0,
    }
    try:
        client = authority.start()
        attach_seeded_workspace(client, "trajectory", "agents/trajectory/main", trajectory_root)
        base = client.commit(
            "trajectory", agent="gate39-bootstrap", task=args.instance,
            turn=0, tool_call="seed-testbed",
        )["commit"]
        if not args.skip_full_replay:
            replay_metrics, replay_validation = docker_replay(
                client, info, run_dir / "annotated.jsonl", trajectory_root, run_dir, REPO
            )
            checkpoints = {
                step["checkpoint_sequence"]: step for step in annotated
                if step["kind"] == "verb"
            }
            seen = {base}
            for metric in replay_metrics:
                if metric["commit"] in seen:
                    continue
                seen.add(metric["commit"])
                verify_provenance(
                    client, metric["commit"], info, checkpoints[metric["seq"]], "replay"
                )
        final_replay_head = client.status("trajectory")["head"]
        if not args.skip_full_replay:
            replay_validation.update(
                verify_replay_materialization(client, final_replay_head, trajectory_root, run_dir)
            )
        client, collaboration = run_derived_collaboration(
            authority, client, info, annotated, base, run_dir
        )
        report = {
            "schema": "gate39-real-workload-v1",
            **info,
            "corpus_census": census,
            "base": base,
            "final_replay_head": final_replay_head,
            "replay": {
                "executed": not args.skip_full_replay,
                "container_execution": "root; /testbed ownership normalized to the host uid at each quiescent checkpoint",
                **replay_validation,
                "commits": len(replay_metrics),
                "operation_capture": operation_capture_summary(replay_metrics),
                "distinct_commit_heads": len({m["commit"] for m in replay_metrics}),
                "commit_latency_ms_total": sum(m["latency_ms"] for m in replay_metrics),
                "all_repository_commits_succeeded": all(m["ok"] for m in replay_metrics),
            },
            "collaboration": collaboration,
            "checks": {
                "real_session_provenance": True,
                "no_live_llm_calls": True,
                "real_effects_only": True,
                "derived_topology_explicit": True,
                "tls_or_branch_acl_used": False,
            },
        }
        write_json(run_dir / "gate39-report.json", report)
        write_json(out_parent / "latest-run.json", {"run_dir": str(run_dir), "report": str(run_dir / "gate39-report.json")})
        print(json.dumps({"gate39": "PASS", "report": report}, indent=2, sort_keys=True))
        return report
    finally:
        authority.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instance", default=DEFAULT_INSTANCE)
    parser.add_argument("--frozen", default=str(HERE / "frozen500"))
    parser.add_argument("--generation", default=str(HERE / "out/qwen500-full-io"))
    parser.add_argument("--out-dir", default=str(REPO / "out/gate39-real-workload"))
    parser.add_argument("--repo-bin", default=os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo")))
    parser.add_argument("--skip-full-replay", action="store_true")
    parser.add_argument("--census", action="store_true")
    args = parser.parse_args()
    run_gate39(args)


if __name__ == "__main__":
    main()

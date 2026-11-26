#!/usr/bin/env python3
"""AgentVFS reference semantic merge plugin: Python stdlib `ast` merger.

Protocol (agentvfs merge_plugins.rs): invoked with

    <this script> --request REQ.json --response RESP.json --output OUT.bin

The request names base/ours/theirs input files (UTF-8 Python sources). The
plugin computes, for each side, an edit script against the BASE text:

    edits[side] = [{"start": N, "end": N, "replacement": "..."}, ...]

It merges DISTINCT top-level def/class changes and DISJOINT statement edits
inside matched blocks; when both sides modify the same leaf node with
different text the plugin refuses with ok:false (the core would also reject
the overlapping edits — belt and braces). The plugin re-assembles the
output from its own edits, validates it with ast.parse, and answers

    {"ok": true, "edits": {"ours": [...], "theirs": [...]},
     "output_sha256": "..."}

The core never trusts this response: it replays base->ours/base->theirs
byte-exactly, recombines the edits, and re-derives the output itself.

Alignment rules (deterministic):
* statements are keyed by (type, name) when named (def/class), else by
  position among the unnamed statements of that body;
* matched pairs whose ast.dump differs recurse into block bodies
  (Module/FunctionDef/AsyncFunctionDef/ClassDef) up to MAX_DEPTH, so
  disjoint edits inside one def merge while the same leaf changed on both
  sides conflicts;
* insertions anchor after the nearest preceding matched statement in the
  side's order, or before the body's first base statement; a body with no
  anchor fails closed;
* deletions emit empty replacements over the base segment (the leftover
  blank line keeps the output syntactically valid).
"""

import ast
import hashlib
import json
import sys

MAX_DEPTH = 8
BLOCK_TYPES = (ast.Module, ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)


def fail(response_path, reason):
    with open(response_path, "w", encoding="utf-8") as handle:
        json.dump({"ok": False, "reason": reason}, handle)
    sys.exit(0)


def line_offsets(source):
    offsets = [0]
    for index, byte in enumerate(source):
        if byte == 0x0A:
            offsets.append(index + 1)
    return offsets


def span(node, offsets):
    return (
        offsets[node.lineno - 1] + node.col_offset,
        offsets[node.end_lineno - 1] + node.end_col_offset,
    )


def statement_key(node):
    name = getattr(node, "name", None)
    if isinstance(name, str):
        return "{}:{}".format(type(node).__name__, name)
    return None


def keyed_list(statements):
    """Named statements by key (insertion-ordered) plus the unnamed run."""
    named = {}
    unnamed = []
    for node in statements:
        key = statement_key(node)
        if key is None:
            unnamed.append(node)
        else:
            named[key] = node
    return named, unnamed


def main():
    args = sys.argv[1:]
    options = {}
    for index, value in enumerate(args):
        if value == "--request":
            options["request"] = args[index + 1]
        elif value == "--response":
            options["response"] = args[index + 1]
        elif value == "--output":
            options["output"] = args[index + 1]
    if not all(key in options for key in ("request", "response", "output")):
        print("agentvfs-ast-merge: missing protocol paths", file=sys.stderr)
        sys.exit(2)
    with open(options["request"], "r", encoding="utf-8") as handle:
        request = json.load(handle)
    if request.get("protocol") != 1:
        fail(options["response"], "unsupported protocol version")
    inputs = request.get("inputs", {})
    for required in ("base", "ours", "theirs"):
        if required not in inputs:
            fail(options["response"], "request missing {} input".format(required))

    if request.get("verify_only"):
        with open(options["output"], "rb") as handle:
            output = handle.read()
        try:
            ast.parse(output.decode("utf-8"))
        except (SyntaxError, UnicodeDecodeError) as error:
            fail(options["response"], "merged output does not parse: {}".format(error))
        with open(options["response"], "w", encoding="utf-8") as handle:
            json.dump({"protocol": 1, "ok": True}, handle)
        sys.exit(0)

    sources = {}
    trees = {}
    offsets = {}
    for name in ("base", "ours", "theirs"):
        with open(inputs[name]["path"], "rb") as handle:
            raw = handle.read()
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            fail(options["response"], "{} input is not UTF-8".format(name))
        try:
            trees[name] = ast.parse(text)
        except SyntaxError as error:
            fail(options["response"], "{} input does not parse: {}".format(name, error))
        sources[name] = raw
        offsets[name] = line_offsets(raw)

    def side_text(side_name, node):
        start, end = span(node, offsets[side_name])
        return sources[side_name][start:end].decode("utf-8")

    edits = {"ours": [], "theirs": []}
    conflict = [None]

    def insertion_edit(
        side_name,
        side_statements,
        side_node,
        base_named,
        base_unnamed,
        side_unnamed,
        anchor_start,
    ):
        """Byte-exact insertion: anchor at the nearest preceding MATCHED
        statement (named by key, unnamed by positional zip) and carry the
        side's exact inter-statement bytes so the core's replay check
        reproduces the side byte-for-byte. No matched predecessor → anchor
        at the body's first base statement with the side's leading bytes
        (the core's replay check still guards exactness)."""
        index = side_statements.index(side_node)
        node_start, _ = span(side_node, offsets[side_name])
        node_text = side_text(side_name, side_node)
        shared_unnamed = min(len(base_unnamed), len(side_unnamed))
        # Position of each unnamed side statement within the side's unnamed
        # run — its zip counterpart is base_unnamed[position].
        unnamed_positions = {}
        unnamed_counter = 0
        for candidate in side_statements:
            if statement_key(candidate) is None:
                unnamed_positions[id(candidate)] = unnamed_counter
                unnamed_counter += 1
        for predecessor in reversed(side_statements[:index]):
            key = statement_key(predecessor)
            if key is not None:
                if key in base_named:
                    side_end = span(predecessor, offsets[side_name])[1]
                    base_end = span(base_named[key], offsets["base"])[1]
                    gap = sources[side_name][side_end:node_start].decode("utf-8")
                    return base_end, base_end, (gap + node_text)
            else:
                position = unnamed_positions.get(id(predecessor))
                if position is not None and position < shared_unnamed:
                    side_end = span(predecessor, offsets[side_name])[1]
                    base_end = span(base_unnamed[position], offsets["base"])[1]
                    gap = sources[side_name][side_end:node_start].decode("utf-8")
                    return base_end, base_end, (gap + node_text)
        if base_statements:
            first = min(span(node, offsets["base"])[0] for node in base_statements)
            return first, first, sources[side_name][:node_start].decode("utf-8") + node_text
        if anchor_start is not None:
            return anchor_start, anchor_start, node_text
        return None

    def walk_pair(side_name, base_node, side_node, depth):
        if type(base_node) is not type(side_node):
            if ast.dump(base_node) != ast.dump(side_node):
                start, end = span(base_node, offsets["base"])
                edits[side_name].append(
                    {
                        "start": start,
                        "end": end,
                        "replacement": side_text(side_name, side_node),
                    }
                )
            return
        if (
            depth < MAX_DEPTH
            and isinstance(base_node, BLOCK_TYPES)
            and isinstance(side_node, BLOCK_TYPES)
        ):
            start, _ = span(base_node, offsets["base"])
            merge_bodies(side_name, base_node.body, side_node.body, depth + 1, start)
            return
        if ast.dump(base_node) != ast.dump(side_node):
            start, end = span(base_node, offsets["base"])
            edits[side_name].append(
                {"start": start, "end": end, "replacement": side_text(side_name, side_node)}
            )

    def merge_bodies(side_name, base_statements, side_statements, depth, anchor_start):
        base_named, base_unnamed = keyed_list(base_statements)
        side_named, side_unnamed = keyed_list(side_statements)
        shared_unnamed = min(len(base_unnamed), len(side_unnamed))
        keys = list(base_named.keys())
        for key in side_named:
            if key not in keys:
                keys.append(key)
        for key in keys:
            in_base = key in base_named
            in_side = key in side_named
            if in_base and in_side:
                walk_pair(side_name, base_named[key], side_named[key], depth)
            elif in_side:
                point = insertion_edit(
                    side_name,
                    side_statements,
                    side_named[key],
                    base_named,
                    base_unnamed,
                    side_unnamed,
                    anchor_start,
                )
                if point is None:
                    if conflict[0] is None:
                        conflict[0] = (
                            "cannot place insertion of {} on {} side (no base anchor)".format(
                                key, side_name
                            )
                        )
                    return
                start, end, text = point
                edits[side_name].append({"start": start, "end": end, "replacement": text})
            else:
                start, end = span(base_named[key], offsets["base"])
                edits[side_name].append({"start": start, "end": end, "replacement": ""})

        for index in range(shared_unnamed):
            walk_pair(side_name, base_unnamed[index], side_unnamed[index], depth)
        for index in range(shared_unnamed, len(base_unnamed)):
            start, end = span(base_unnamed[index], offsets["base"])
            edits[side_name].append({"start": start, "end": end, "replacement": ""})
        for index in range(shared_unnamed, len(side_unnamed)):
            point = insertion_edit(
                side_name,
                side_statements,
                side_unnamed[index],
                base_named,
                base_unnamed,
                side_unnamed,
                anchor_start,
            )
            if point is None:
                if conflict[0] is None:
                    conflict[0] = "cannot place insertion into an empty body"
                return
            start, end, text = point
            edits[side_name].append({"start": start, "end": end, "replacement": text})

    for side_name in ("ours", "theirs"):
        merge_bodies(side_name, trees["base"].body, trees[side_name].body, 0, None)
        if conflict[0] is not None:
            fail(options["response"], conflict[0])

    # Cross-side conflict pre-check with a deterministic reason (the core
    # re-verifies everything independently).
    ranges = {}
    for edit in edits["ours"]:
        ranges.setdefault((edit["start"], edit["end"]), []).append(edit["replacement"])
    for edit in edits["theirs"]:
        for existing in ranges.get((edit["start"], edit["end"]), []):
            if existing != edit["replacement"]:
                fail(
                    options["response"],
                    "both sides modified the node at base byte offset {}".format(
                        edit["start"]
                    ),
                )

    # Self-check: apply the combined edits and require a parseable output.
    combined = []
    seen = set()
    for edit in sorted(
        edits["ours"] + edits["theirs"], key=lambda edit: (edit["start"], edit["end"])
    ):
        marker = (
            edit["start"],
            edit["end"],
            edit["replacement"],
        )
        if marker in seen:
            continue  # identical change on both sides
        seen.add(marker)
        combined.append(edit)
    output = bytearray()
    cursor = 0
    for edit in combined:
        if edit["start"] < cursor:
            fail(options["response"], "plugin produced overlapping edits")
        output.extend(sources["base"][cursor:edit["start"]])
        output.extend(edit["replacement"].encode("utf-8"))
        cursor = edit["end"]
    output.extend(sources["base"][cursor:])
    try:
        ast.parse(bytes(output).decode("utf-8"))
    except (SyntaxError, UnicodeDecodeError) as error:
        fail(options["response"], "merged output does not parse: {}".format(error))

    with open(options["output"], "wb") as handle:
        handle.write(output)
    with open(options["response"], "w", encoding="utf-8") as handle:
        json.dump(
            {
                "protocol": 1,
                "ok": True,
                "edits": edits,
                "plugin_identity": request["identity_hash"],
                "input_hashes": {
                    name: inputs[name]["blake3"] for name in ("base", "ours", "theirs")
                },
                "output_sha256": hashlib.sha256(bytes(output)).hexdigest(),
            },
            handle,
        )
    sys.exit(0)


if __name__ == "__main__":
    main()

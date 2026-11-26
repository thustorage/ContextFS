#!/usr/bin/env python3
"""AgentVFS reference binary merge plugin: disjoint ZIP entry merge.

Protocol (agentvfs merge_plugins.rs): invoked with

    <this script> --request REQ.json --response RESP.json --output OUT.bin

The request names base/ours/theirs ZIP inputs. The plugin performs an
entry-wise three-way merge over the union of archive names (sorted):

* present in all three: ours==theirs -> keep; ours==base -> take theirs;
  theirs==base -> take ours; otherwise ok:false (both sides modified);
* present in base and exactly one side: unchanged there -> dropped, else
  the changed side's entry survives;
* added by both sides: identical -> keep once, otherwise conflict;
* added by one side only: kept.

Entries compare by payload bytes plus date_time and external_attr, so a
metadata-only touch counts as a change. The output archive is written in
sorted-name order reusing the winning ZipInfo (timestamps, compression
method and permissions preserved), which makes the bytes deterministic.
The core validates the output structurally (EOCD/central directory/local
headers/CRC for stored entries) before accepting it.
"""

import hashlib
import json
import sys
import zipfile


def fail(response_path, reason):
    with open(response_path, "w", encoding="utf-8") as handle:
        json.dump({"ok": False, "reason": reason}, handle)
    sys.exit(0)


def read_archive(path):
    archive = zipfile.ZipFile(path, "r")
    entries = {}
    for info in archive.infolist():
        if info.is_dir():
            continue
        entries[info.filename] = (info, archive.read(info))
    return entries


def same(a, b):
    (info_a, data_a), (info_b, data_b) = a, b
    return (
        data_a == data_b
        and info_a.date_time == info_b.date_time
        and info_a.external_attr == info_b.external_attr
        and info_a.compress_type == info_b.compress_type
    )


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
        print("agentvfs-zip-merge: missing protocol paths", file=sys.stderr)
        sys.exit(2)
    with open(options["request"], "r", encoding="utf-8") as handle:
        request = json.load(handle)
    if request.get("protocol") != 1:
        fail(options["response"], "unsupported protocol version")
    inputs = request.get("inputs", {})
    for required in ("base", "ours", "theirs"):
        if required not in inputs:
            fail(options["response"], "request missing {} input".format(required))

    try:
        base = read_archive(inputs["base"]["path"])
        ours = read_archive(inputs["ours"]["path"])
        theirs = read_archive(inputs["theirs"]["path"])
    except (zipfile.BadZipFile, OSError) as error:
        fail(options["response"], "input is not a readable zip: {}".format(error))

    names = sorted(set(base) | set(ours) | set(theirs))
    merged = {}
    for name in names:
        in_base, in_ours, in_theirs = (
            name in base,
            name in ours,
            name in theirs,
        )
        if in_base and in_ours and in_theirs:
            if same(ours[name], theirs[name]):
                merged[name] = ours[name]
            elif same(ours[name], base[name]):
                merged[name] = theirs[name]
            elif same(theirs[name], base[name]):
                merged[name] = ours[name]
            else:
                fail(options["response"], "zip entry {!r} modified on both sides".format(name))
        elif in_base and in_ours:
            if not same(ours[name], base[name]):
                merged[name] = ours[name]
        elif in_base and in_theirs:
            if not same(theirs[name], base[name]):
                merged[name] = theirs[name]
        elif in_ours and in_theirs:
            if same(ours[name], theirs[name]):
                merged[name] = ours[name]
            else:
                fail(
                    options["response"],
                    "zip entry {!r} added differently on both sides".format(name),
                )
        elif in_ours:
            merged[name] = ours[name]
        elif in_theirs:
            merged[name] = theirs[name]

    with zipfile.ZipFile(options["output"], "w") as output:
        for name in sorted(merged):
            info, data = merged[name]
            output.writestr(info, data)

    with open(options["response"], "w", encoding="utf-8") as handle:
        json.dump(
            {
                "protocol": 1,
                "ok": True,
                "entries": len(merged),
                "plugin_identity": request["identity_hash"],
                "input_hashes": {
                    name: inputs[name]["blake3"] for name in ("base", "ours", "theirs")
                },
                "output_sha256": hashlib.sha256(
                    open(options["output"], "rb").read()
                ).hexdigest(),
            },
            handle,
        )
    sys.exit(0)


if __name__ == "__main__":
    main()

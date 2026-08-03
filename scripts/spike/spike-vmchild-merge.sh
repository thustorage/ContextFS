#!/usr/bin/env bash
# Spike (Phase 10 pre-work): when a forked VM child writes into its LAYERED
# nydusd store (own pack store + read-only parent_store), what mechanism
# merges the child's filesystem delta back into the main/parent line?
#
# Proven here with real daemons (host FUSE mounts of the same AgentVfs
# backend the virtio-fs gates use — src/vendor/nydus/nydusd/src/main.rs
# :493-506 selects FsBackendType::AgentVfs for fuse and virtiofs alike).
# The two VMs of Phase 10 are represented by two nydusd daemons; the store
# semantics are identical, only the frontend differs.
#
#   A. parent store + base files + boundary checkpoint R0
#   B. child c1 (parent_store=store-parent) seeded from R0 (host twin of the
#      VM fork's device-state LOAD), writes files through its mount, C1
#   C. NEGATIVE: no cross-store merge verb — nydusd API has exactly 5
#      agentvfs routes (merge POST -> 404 NoRoute); agentvfs-ctl (the C++
#      line-protocol client whose `branch merge` speculative-chess uses
#      today) cannot speak to a nydusd API socket, and its daemon only opens
#      the directory-layout store (objects/ + refs/, `version "1\n"`), not
#      the pack layout (`version "2\n"`)
#   D. parent store byte-identical after all child activity (read-only lower
#      layer; refs strictly child-local)
#   E. NEGATIVE: store chains do NOT compose — a layered child's pack holds
#      only its OWN new objects (dedup against the merged view); its refs
#      resolve only WITH the parent layer attached (store_dump on the child
#      alone fails). nydusd's config builds exactly ONE parent_store level
#      (src/agentvfs/src/vfs.rs:849-858), so a generation-2 child layered on
#      c1 cannot see the grandparent's objects: seed select fails.
#   F. M2 (offline graft + fast-forward ref): all daemons stopped; byte-copy
#      c1's pack records into store-parent + re-issued Index envelopes + one
#      Head envelope main->C1 (ff-guard: aborts unless parent main is still
#      R0). Restarted parent mounts the merged tree; byte-verified.
#   G. M3 (live file-apply — the composition that matches today's
#      `branch merge` semantics): ply 2 child c2 layers on the grafted
#      parent, writes delta2 (modify + add + delete), C2. The delta is
#      applied to the RUNNING parent's mount (diff-driven cp/rm), parent
#      checkpoints -> R2, c2 discarded, generation-3 child c3 forks from R2
#      and reads the full merged state. Byte-verified.
#
# Safety: fixtures under /tmp/p0 are only READ (boot.rafs is copied; the
# localfs blob dir is referenced read-only — nydusd never writes it; cache
# work dirs live under $OUT). Everything writable lives under $OUT.
# Idempotent: recreates $OUT per run, kills its own daemons on entry/exit.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/spike10}
P0=${P0:-/tmp/p0}

NYDUSD=$ROOT/target/debug/nydusd
STORE_DUMP=$ROOT/target/debug/store_dump
CTL=$ROOT/build/agentvfs-ctl

log()  { echo "[spike10 $(date +%H:%M:%S)] $*"; }
ok()   { echo "  OK   $*"; }
bad()  { echo "  FAIL $*"; exit 1; }

# --- lifecycle ---------------------------------------------------------------
kill_daemons() { # SIGTERM (nydusd shutdown-checkpoints) -> wait -> SIGKILL
    local p n i
    for p in $(pgrep -x nydusd 2>/dev/null || true); do
        grep -qaz "$OUT" "/proc/$p/cmdline" 2>/dev/null && kill -TERM "$p" 2>/dev/null || true
    done
    for i in $(seq 50); do
        n=0
        for p in $(pgrep -x nydusd 2>/dev/null || true); do
            grep -qaz "$OUT" "/proc/$p/cmdline" 2>/dev/null && n=$((n+1)) || true
        done
        [[ $n = 0 ]] && return 0
        sleep 0.2
    done
    for p in $(pgrep -x nydusd 2>/dev/null || true); do
        grep -qaz "$OUT" "/proc/$p/cmdline" 2>/dev/null && kill -9 "$p" 2>/dev/null || true
    done
}
unmount_all() {
    local m
    for m in $(mount | grep -o "$OUT/mnt[^ ]*" 2>/dev/null || true); do
        fusermount3 -u "$m" >/dev/null 2>&1 || fusermount3 -uz "$m" >/dev/null 2>&1 || true
    done
}
cleanup() { kill_daemons; unmount_all; }
trap cleanup EXIT

# --- daemon helpers ----------------------------------------------------------
# write_cfg <dest> <store> <cache> [parent_store]  (gate6/gate9e shape)
write_cfg() {
    local dest=$1 store=$2 cache=$3 parent=${4:-} extra=""
    [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
    cat > "$dest" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$P0/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
}

# start_daemon <tag> <store> [parent_store]; FUSE-mounts at $OUT/mnt-<tag>.
# PATH carries the fusermount3 shim: fuse-backend-rs hardcodes allow_other
# and this host has no user_allow_other in /etc/fuse.conf; the shim drops
# that one option and forwards to the real helper (same-user mount).
start_daemon() {
    local tag=$1 store=$2 parent=${3:-}
    write_cfg "$OUT/nydusd-$tag.json" "$store" "$OUT/cache-$tag" "$parent"
    mkdir -p "$OUT/mnt-$tag"
    rm -f "$OUT/api-$tag.sock"
    : > "$OUT/nydusd-$tag.log"
    setsid nohup env PATH="$OUT/bin:/usr/bin:/bin" "$NYDUSD" fuse \
        --mountpoint "$OUT/mnt-$tag" --writable \
        --apisock "$OUT/api-$tag.sock" --log-file "$OUT/nydusd-$tag.log" \
        --rlimit-nofile 0 \
        --config "$OUT/nydusd-$tag.json" --bootstrap "$OUT/boot.rafs" \
        < /dev/null > /dev/null 2> "$OUT/stderr-$tag.log" &
    disown
    local i
    for i in $(seq 100); do [[ -S $OUT/api-$tag.sock ]] && break; sleep 0.1; done
    [[ -S $OUT/api-$tag.sock ]] || { tail -20 "$OUT/stderr-$tag.log" >&2 || true
        bad "nydusd-$tag never created its api socket; see $OUT/nydusd-$tag.log"; }
    for i in $(seq 100); do mount | grep -q "$OUT/mnt-$tag" && break; sleep 0.1; done
    mount | grep -q "$OUT/mnt-$tag" || bad "nydusd-$tag never mounted $OUT/mnt-$tag"
}

api() { # api <tag> <METHOD> <path> [body] -> response body on stdout
    local tag=$1 method=$2 path=$3 body=${4:-}
    local args=(-s --unix-socket "$OUT/api-$tag.sock" -X "$method")
    [[ -n $body ]] && args+=(-H 'Content-Type: application/json' -d "$body")
    curl "${args[@]}" "http://localhost$path"
}
api_code() { # api_code <tag> <METHOD> <path> [body] -> http code on stdout
    local tag=$1 method=$2 path=$3 body=${4:-}
    local args=(-s -o /dev/null -w '%{http_code}' --unix-socket "$OUT/api-$tag.sock" -X "$method")
    [[ -n $body ]] && args+=(-H 'Content-Type: application/json' -d "$body")
    curl "${args[@]}" "http://localhost$path"
}
json_field() { sed -n 's/.*"'"$1"'":"\([0-9a-f]*\)".*/\1/p'; }

checkpoint() { # checkpoint <tag> -> root hash; asserts HTTP 200 + hash shape
    local tag=$1 resp root
    resp=$(curl -s -w '\n%{http_code}' --unix-socket "$OUT/api-$tag.sock" \
        -X POST "http://localhost/api/v2/agentvfs/checkpoint")
    [[ $(tail -1 <<< "$resp") = 200 ]] || bad "checkpoint($tag): $(head -1 <<< "$resp")"
    root=$(head -1 <<< "$resp" | json_field root)
    [[ ${#root} = 64 ]] || bad "checkpoint($tag): malformed root '$root'"
    echo "$root"
}
seed_from() { # seed_from <tag> <root>: host twin of the VM fork's
    # device-state LOAD (restore_state writes the child-local ref naming
    # objects that resolve through the parent layer): create local ref
    # main -> root, then swap the mounted tree to it.
    local tag=$1 root=$2 resp
    resp=$(api "$tag" POST /api/v2/agentvfs/branch/create "{\"name\":\"main\",\"from\":\"$root\"}")
    [[ $(json_field head <<< "$resp") = "$root" ]] || bad "seed create($tag): $resp"
    resp=$(api "$tag" POST /api/v2/agentvfs/branch/select '{"name":"main"}')
    [[ $(json_field head <<< "$resp") = "$root" ]] || bad "seed select($tag): $resp"
}
head_of() { api "$1" GET /api/v2/agentvfs/status | json_field head; }

# --- setup -------------------------------------------------------------------
[[ -x $NYDUSD && -x $STORE_DUMP && -x $CTL ]] || {
    log "building nydusd + store_dump"
    ( cd "$ROOT" && cargo build -p nydusd -p agentvfs --bin store_dump ) >&2
}
[[ -x $NYDUSD && -x $STORE_DUMP && -x $CTL ]] || bad "missing binaries ($NYDUSD / $STORE_DUMP / $CTL)"
[[ -r $P0/boot.rafs && -d $P0/blobs ]] || bad "missing fixtures under $P0"

cleanup                       # kill leftovers from a previous run
rm -rf "$OUT"
mkdir -p "$OUT/bin"
cp "$P0/boot.rafs" "$OUT/boot.rafs"

cat > "$OUT/bin/fusermount3" <<'SHIM'
#!/bin/bash
# spike shim: drop allow_other from the -o list (host lacks user_allow_other),
# forward everything else to the real helper. Only on the spike daemons' PATH.
args=()
while (($#)); do
    case "$1" in
        -o) shift; o="${1//,allow_other/}"; o="${o//allow_other,/}"
            o="${o/#allow_other/}"; o="${o%,}"; args+=(-o "$o");;
        *) args+=("$1");;
    esac
    shift
done
exec /usr/bin/fusermount3 "${args[@]}"
SHIM
chmod +x "$OUT/bin/fusermount3"

# blake3 helper for the graft (pack record checksums are blake3(bytes)[..8];
# this python's hashlib has no blake3). Vendored sources, portable-only build.
cat > "$OUT/b3sum.c" <<'EOF'
#include "blake3.h"
#include <stdio.h>
int main(void) {
    blake3_hasher h; blake3_hasher_init(&h);
    unsigned char buf[65536]; size_t n;
    while ((n = fread(buf, 1, sizeof buf, stdin)) > 0) blake3_hasher_update(&h, buf, n);
    unsigned char out[BLAKE3_OUT_LEN];
    blake3_hasher_finalize(&h, out, BLAKE3_OUT_LEN);
    for (int i = 0; i < BLAKE3_OUT_LEN; i++) printf("%02x", out[i]);
    printf("\n");
    return 0;
}
EOF
cc -O2 -DBLAKE3_NO_AVX2 -DBLAKE3_NO_AVX512 -DBLAKE3_NO_SSE2 -DBLAKE3_NO_SSE41 -DBLAKE3_NO_NEON \
   -I "$ROOT/include/blake3" "$OUT/b3sum.c" \
   "$ROOT/include/blake3/blake3.c" "$ROOT/include/blake3/blake3_dispatch.c" \
   "$ROOT/include/blake3/blake3_portable.c" -o "$OUT/b3sum"
[[ $(echo -n abc | "$OUT/b3sum") = 6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85 ]] \
    || bad "blake3 helper failed its known-answer test"

# --- A: parent + boundary checkpoint -----------------------------------------
log "A: parent daemon; base files; boundary checkpoint R0"
start_daemon parent "$OUT/store-parent"
mkdir -p "$OUT/mnt-parent/work/notes"
GAME_V1='{"fen":"startpos","moves":[]}'
KEEP='sentinel: main-line file the child never touches'
printf '%s\n' "$GAME_V1" > "$OUT/mnt-parent/work/game.json"
printf '%s\n' "$KEEP"     > "$OUT/mnt-parent/work/notes/keep.txt"
sync
R0=$(checkpoint parent)
sha256sum "$OUT/store-parent/data.pack" "$OUT/store-parent/meta.log" > "$OUT/parent-sums.txt"
"$STORE_DUMP" "$OUT/store-parent" --list > "$OUT/dump-parent-r0.txt"
ok "boundary R0=$R0"

# --- B: layered child writes + checkpoint ------------------------------------
log "B: child c1 (parent_store=store-parent); seed from R0; write delta1; C1"
start_daemon c1 "$OUT/store-c1" "$OUT/store-parent"
[[ $(head_of c1) = "" ]] && ok "child refs strictly local: head=null despite parent_store" \
    || bad "child unexpectedly inherited a ref"
seed_from c1 "$R0"
ok "child seeded from R0 (host twin of the VM device-state LOAD)"
[[ $(cat "$OUT/mnt-c1/work/game.json") = "$GAME_V1" ]] \
    && ok "child reads parent base through the layer" || bad "child base read wrong"
GAME_V2='{"fen":"r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R b KQkq - 2 3","moves":["e2e4","e7e5","g1f3"]}'
PREP='{"schema":1,"predicted_move":"g1f3","prepared_move":"b8c6"}'
printf '%s\n' "$GAME_V2" > "$OUT/mnt-c1/work/game.json"
printf '%s\n' "$PREP"    > "$OUT/mnt-c1/work/prepared_response.json"
sync
C1=$(checkpoint c1)
ok "child committed C1=$C1"

# --- C: negative evidence — no cross-store merge verb ------------------------
log "C: no cross-store merge verb exists"
code=$(api_code c1 POST /api/v2/agentvfs/branch/merge '{"source":"c1","into":"main"}')
[[ $code = 404 ]] && ok "nydusd POST /agentvfs/branch/merge -> 404 NoRoute (the API has exactly 5 agentvfs routes; merge is not one)" \
    || bad "unexpected merge-route code $code"
code=$(api_code parent POST /api/v2/agentvfs/merge)
[[ $code = 404 ]] && ok "nydusd POST /agentvfs/merge -> 404 NoRoute" \
    || bad "unexpected merge-route code $code"
ctl_rc=0
ctl_out=$(timeout 5 "$CTL" --sock "$OUT/api-c1.sock" branch merge c1 --into main 2>&1) || ctl_rc=$?
[[ $ctl_rc -ne 0 ]] \
    && ok "agentvfs-ctl 'branch merge' vs nydusd apisock: rc=$ctl_rc, server said '${ctl_out:-<no reply>}' (different control plane: C++ line protocol over the dir-layout store vs HTTP over pack)" \
    || bad "agentvfs-ctl branch merge unexpectedly succeeded against a nydusd apisock"

# --- D: parent untouched (store level) ---------------------------------------
log "D: parent store byte-identity after all child activity"
sha256sum -c "$OUT/parent-sums.txt" >/dev/null \
    && ok "store-parent data.pack+meta.log byte-identical (read-only lower layer)" \
    || bad "parent store was mutated by the child"
[[ $(cat "$OUT/mnt-parent/work/game.json") = "$GAME_V1" ]] \
    && ok "parent mount still serves game.json v1" || bad "parent tree changed"
[[ ! -e "$OUT/mnt-parent/work/prepared_response.json" ]] \
    && ok "parent tree has no prepared_response.json" || bad "child file leaked into parent"

# --- E: negative evidence — chains do not compose ----------------------------
log "E: store chains do NOT compose (child store is not self-contained)"
start_daemon g1 "$OUT/store-g1" "$OUT/store-c1"
resp=$(api g1 POST /api/v2/agentvfs/branch/create "{\"name\":\"main\",\"from\":\"$C1\"}")
[[ $(json_field head <<< "$resp") = "$C1" ]] || bad "g1 branch/create failed unexpectedly: $resp"
sel=$(api g1 POST /api/v2/agentvfs/branch/select '{"name":"main"}')
if grep -q 'No such file or directory' <<< "$sel"; then
    ok "g1-on-c1 seed select fails: $(head -c 110 <<< "$sel")…"
    ok "  cause: c1's pack holds only its OWN objects (dedup); unchanged R0 objects live only in store-parent, and nydusd builds exactly ONE parent_store level (vfs.rs:849-858) — the grandparent is unreachable"
else
    bad "g1-on-c1 unexpectedly succeeded (chains compose? re-check)"
fi
if dump_err=$("$STORE_DUMP" "$OUT/store-c1" --list 2>&1); then
    bad "store_dump on the child store alone unexpectedly rebuilt the tree"
else
    ok "store_dump(store-c1) alone fails: $(tail -1 <<< "$dump_err" | head -c 100)… (child refs resolve only WITH the parent layer attached)"
fi

# --- F: M2 offline graft + fast-forward ref ----------------------------------
log "F: M2 — daemons down; graft store-c1 into store-parent; ff main R0 -> C1"
kill_daemons; unmount_all
"$STORE_DUMP" "$OUT/store-c1" --list > "$OUT/dump-c1.txt" 2>"$OUT/dump-c1.err" || true
cat > "$OUT/graft.py" <<'PY'
#!/usr/bin/env python3
"""Spike grafter: fast-forward a parent AgentVFS pack store to a child store's
head. Byte-copy the child's data.pack records (self-framing, per-record
blake3 checksums — position-independent), re-issue Index envelopes with the
recomputed offsets, append one Head envelope for the target ref. Format:
src/agentvfs/src/pack_store.rs (data.pack "avpdata1"/"AVD1" records;
meta.log "avpmeta1" envelopes: kind 1=Index(hash|offset|len), 2=Head,
3=IndexMem — IndexMem records are refused: grafting a store that also holds
memory snapshots needs mem.pack handling, out of spike scope).
All daemons over both stores MUST be stopped (single-writer rule).
usage: graft.py <b3sum> <child_store> <parent_store> <ref> <expect_parent_head_hex> <grafted_hashes_out>
"""
import subprocess, sys, os

B3, CHILD, PARENT, REF, EXPECT, HASHES_OUT = sys.argv[1:7]

def b3(data: bytes) -> bytes:
    r = subprocess.run([B3], input=data, capture_output=True, check=True)
    return bytes.fromhex(r.stdout.decode().strip())

def envelope(kind: int, payload: bytes) -> bytes:
    rec = bytes([kind]) + len(payload).to_bytes(4, "little") + payload
    return rec + b3(rec)[:8]

def parse_meta(path):
    b = open(path, "rb").read()
    assert b[:8] == b"avpmeta1", path
    pos, index, heads, maxseq, n_mem = 8, {}, {}, 0, 0
    while pos + 5 <= len(b):
        kind, plen = b[pos], int.from_bytes(b[pos+1:pos+5], "little")
        if kind not in (1, 2, 3) or plen > 4096: break
        end = pos + 13 + plen
        if end > len(b): break
        payload, cks = b[pos+5:pos+5+plen], b[pos+5+plen:end]
        assert b3(b[pos:pos+5+plen])[:8] == cks, f"meta checksum @{pos}"
        if kind in (1, 3):
            off = int.from_bytes(payload[32:40], "little")
            rlen = int.from_bytes(payload[40:48], "little")
            if kind == 1: index[payload[:32].hex()] = (off, rlen)
            else: n_mem += 1
        else:
            nl = int.from_bytes(payload[:2], "little")
            name = payload[2:2+nl].decode()
            base = 2 + nl
            heads[name] = (payload[base:base+32].hex(),
                           int.from_bytes(payload[base+32:base+40], "little"))
            maxseq = max(maxseq, heads[name][1])
        pos = end
    return index, heads, maxseq, n_mem

c_index, c_heads, _, c_nmem = parse_meta(os.path.join(CHILD, "meta.log"))
p_index, p_heads, p_maxseq, _ = parse_meta(os.path.join(PARENT, "meta.log"))
assert c_nmem == 0, "child store holds IndexMem (mem.pack) records — not graftable by this spike"
child_head = c_heads.get(REF, (None,))[0]
parent_head = p_heads.get(REF, (None,))[0]
assert child_head, f"child has no ref {REF}"
assert parent_head == EXPECT, (
    f"NOT a fast-forward: parent {REF}={parent_head} != expected {EXPECT} — "
    "a true 3-way merge does not exist for pack stores; only the ff graft is spiked")

c_data = open(os.path.join(CHILD, "data.pack"), "rb").read()
p_data = open(os.path.join(PARENT, "data.pack"), "r+b")
p_data.seek(0, os.SEEK_END)
data_off = p_data.tell()

grafted = 0
grafted_hashes = []
with open(os.path.join(PARENT, "meta.log"), "ab") as p_meta:
    for h, (coff, rlen) in sorted(c_index.items()):
        if h in p_index:
            continue  # dedup: layered children never re-append parent content
        rec = c_data[coff:coff+rlen]
        assert rec[:4] == b"AVD1", f"bad record magic for {h}"
        plen = int.from_bytes(rec[4:8], "little")
        assert 16 + plen == rlen, f"record_len mismatch for {h}"
        assert b3(rec[:8+plen])[:8] == rec[8+plen:16+plen], f"data checksum for {h}"
        p_data.seek(data_off); p_data.write(rec)
        p_meta.write(envelope(1, bytes.fromhex(h) + data_off.to_bytes(8, "little")
                              + len(rec).to_bytes(8, "little")))
        data_off += len(rec); grafted += 1
        grafted_hashes.append(h)
    p_data.flush(); os.fsync(p_data.fileno())  # data.pack BEFORE meta.log
    name = REF.encode()
    p_meta.write(envelope(2, len(name).to_bytes(2, "little") + name
                          + bytes.fromhex(child_head)
                          + (p_maxseq + 1).to_bytes(8, "little")
                          + data_off.to_bytes(8, "little")))
    p_meta.flush(); os.fsync(p_meta.fileno())
with open(HASHES_OUT, "w") as fh:
    fh.write("\n".join(grafted_hashes) + "\n")
print(f"grafted_objects={grafted} ff {REF}: {parent_head[:12]}.. -> {child_head[:12]}.. "
      f"new_data_len={data_off} seqno={p_maxseq + 1}")
PY
: > "$OUT/grafted-hashes.txt"
out=$(python3 "$OUT/graft.py" "$OUT/b3sum" "$OUT/store-c1" "$OUT/store-parent" main "$R0" "$OUT/grafted-hashes.txt")
ok "graft: $out"

start_daemon parent "$OUT/store-parent"   # restart on the grafted store
[[ $(head_of parent) = "$C1" ]] && ok "grafted parent mounts main == C1" \
    || bad "grafted parent head=$(head_of parent) != C1"
[[ $(cat "$OUT/mnt-parent/work/game.json") = "$GAME_V2" ]] \
    && ok "merged: parent mount serves winner's game.json v2" || bad "merged game.json wrong"
[[ $(cat "$OUT/mnt-parent/work/prepared_response.json") = "$PREP" ]] \
    && ok "merged: parent mount serves prepared_response.json" || bad "merged prepared wrong"
[[ $(cat "$OUT/mnt-parent/work/notes/keep.txt") = "$KEEP" ]] \
    && ok "merged: main-line sentinel keep.txt untouched" || bad "keep.txt changed"
[[ $(sha256sum "$OUT/mnt-parent/work/game.json" | awk '{print $1}') = $(printf '%s\n' "$GAME_V2" | sha256sum | awk '{print $1}') \
   && $(sha256sum "$OUT/mnt-parent/work/prepared_response.json" | awk '{print $1}') = $(printf '%s\n' "$PREP" | sha256sum | awk '{print $1}') ]] \
    && ok "byte-verify: sha256 of merged files == child's bytes exactly" || bad "sha mismatch"
"$STORE_DUMP" "$OUT/store-parent" --list > "$OUT/dump-parent-grafted.txt"
grep -q "path=/work/prepared_response.json" "$OUT/dump-parent-grafted.txt" \
    && ok "store_dump(grafted parent): union tree ($(tail -1 "$OUT/dump-parent-grafted.txt"))" \
    || bad "grafted tree incomplete"
gh_p=$(grep 'path=/work/game.json' "$OUT/dump-parent-grafted.txt" | grep -o 'hash=[0-9a-f]*' | cut -d= -f2 || true)
[[ -n $gh_p ]] && grep -q "^$gh_p$" "$OUT/grafted-hashes.txt" \
    && ok "object identity: parent's game.json blob (${gh_p:0:16}…) is one of the verbatim-grafted child records" \
    || bad "game.json blob not among grafted objects"
kh_r0=$(grep 'path=/work/notes/keep.txt' "$OUT/dump-parent-r0.txt" | grep -o 'hash=[0-9a-f]*' | cut -d= -f2 || true)
kh_g=$(grep 'path=/work/notes/keep.txt' "$OUT/dump-parent-grafted.txt" | grep -o 'hash=[0-9a-f]*' | cut -d= -f2 || true)
[[ -n $kh_r0 && $kh_r0 = "$kh_g" ]] && ! grep -q "^$kh_g$" "$OUT/grafted-hashes.txt" \
    && ok "object identity: keep.txt blob (${kh_r0:0:16}…) unchanged and never copied (dedup skip)" \
    || bad "keep.txt hash changed or was re-grafted"

# --- G: M3 live file-apply (today's branch-merge semantics, VM edition) ------
log "G: M3 — ply 2 on the merged main: c2 writes delta2; apply delta to the LIVE parent; checkpoint R2; re-fork"
start_daemon c2 "$OUT/store-c2" "$OUT/store-parent"
seed_from c2 "$C1"
GAME_V3='{"fen":"r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R b KQkq - 2 3","moves":["e2e4","e7e5","g1f3","b8c6"]}'
PREP2='{"schema":1,"predicted_move":"b8c6","prepared_move":"f1b5"}'
printf '%s\n' "$GAME_V3" > "$OUT/mnt-c2/work/game.json"          # modify
printf '%s\n' "$PREP2"   > "$OUT/mnt-c2/work/prepared2.json"      # add
rm "$OUT/mnt-c2/work/prepared_response.json"                      # delete (tombstone over the parent layer)
sync
C2=$(checkpoint c2)
ok "ply-2 child committed C2=$C2"
# Delta application, diff-driven between the two mounts (the composition
# layer's contract usually knows the paths; the walk proves the general
# case, incl. deletions). Scoped to the workload subtree (work/).
applied=""
while IFS= read -r rel; do
    if [[ ! -e $OUT/mnt-c2/$rel ]]; then
        rm -f "$OUT/mnt-parent/$rel"; applied="$applied del:$rel"
    fi
done < <(cd "$OUT/mnt-parent" && find work -type f | sort)
while IFS= read -r rel; do
    if [[ ! -e $OUT/mnt-parent/$rel ]]; then
        mkdir -p "$OUT/mnt-parent/$(dirname "$rel")"
        cp --preserve=mode "$OUT/mnt-c2/$rel" "$OUT/mnt-parent/$rel"; applied="$applied add:$rel"
    elif ! cmp -s "$OUT/mnt-c2/$rel" "$OUT/mnt-parent/$rel"; then
        cp --preserve=mode "$OUT/mnt-c2/$rel" "$OUT/mnt-parent/$rel"; applied="$applied mod:$rel"
    fi
done < <(cd "$OUT/mnt-c2" && find work -type f | sort)
sync
R2=$(checkpoint parent)
ok "delta applied to the LIVE parent ($applied ); checkpoint R2=$R2"
[[ $(cat "$OUT/mnt-parent/work/game.json") = "$GAME_V3" ]] \
    && ok "parent serves game.json v3 (sha: $(sha256sum "$OUT/mnt-parent/work/game.json" | awk '{print substr($1,1,16)}')…)" \
    || bad "applied game.json wrong"
[[ $(cat "$OUT/mnt-parent/work/prepared2.json") = "$PREP2" ]] \
    && ok "parent serves added prepared2.json" || bad "applied prepared2 wrong"
[[ ! -e "$OUT/mnt-parent/work/prepared_response.json" ]] \
    && ok "parent no longer serves deleted prepared_response.json (deletion propagated)" \
    || bad "deletion not propagated"
[[ $(cat "$OUT/mnt-parent/work/notes/keep.txt") = "$KEEP" ]] \
    && ok "main-line sentinel keep.txt untouched" || bad "keep.txt changed"
# discard the loser/winner child exactly like today's cleanup: kill daemon, drop store
for p in $(pgrep -x nydusd 2>/dev/null || true); do
    grep -qaz 'store-c2' "/proc/$p/cmdline" 2>/dev/null && kill -TERM "$p" 2>/dev/null || true
done
sleep 1
fusermount3 -u "$OUT/mnt-c2" >/dev/null 2>&1 || true
rm -rf "$OUT/store-c2" && ok "c2 discarded (daemon down, store deleted) — the loser-cleanup shape"
# generation-3 child forks from R2: full merged state, one layering level
start_daemon c3 "$OUT/store-c3" "$OUT/store-parent"
seed_from c3 "$R2"
[[ $(cat "$OUT/mnt-c3/work/game.json") = "$GAME_V3"
   && $(cat "$OUT/mnt-c3/work/prepared2.json") = "$PREP2"
   && ! -e "$OUT/mnt-c3/work/prepared_response.json"
   && $(cat "$OUT/mnt-c3/work/notes/keep.txt") = "$KEEP" ]] \
    && ok "gen-3 child on R2 reads the full merged state (1-level layer, self-consistent)" \
    || bad "gen-3 child read wrong"

log "RESULTS: all checks passed"
echo
echo "=== VERDICT (evidence above; artifacts in $OUT) =========================="
echo "1. No cross-store merge exists. nydusd API: checkpoint/rollback/"
echo "   branch.create/branch.select/status only. agentvfs-ctl 'branch merge' is"
echo "   intra-store, on the C++ daemon's DIRECTORY-layout store, and cannot"
echo "   speak to nydusd. Pack refs name tree roots directly (no commit DAG)."
echo "2. Store chains do not compose: a layered child is not self-contained and"
echo "   nydusd builds exactly one parent_store level."
echo "3. Working compositions proven byte-exact above: M2 offline graft + ff ref"
echo "   (daemons down), M3 live file-apply + checkpoint (daemons up)."
echo "=========================================================================="

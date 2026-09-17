#!/usr/bin/env bash
# Generate terminal-bench-4.0 trajectories with pi via harbor.
# Reads gen-config.json (same dir), exports the provider API key, execs harbor.
#
# Trajectories land in <jobs_dir>/<job_name>/<task>__<attempt>/agent/pi/sessions/
# (raw pi session JSONL — the same artifact benchmarks/trajectory-gen converts
# with pi_session_to_replay.py).
set -euo pipefail
cd "$(dirname "$0")"

cfg="${GEN_CONFIG:-gen-config.json}"
if [[ ! -f $cfg ]]; then
  echo "missing $cfg —: cp gen-config.example.json gen-config.json and fill api_key" >&2
  exit 1
fi

eval "$(python3 - <<EOF
import json, shlex
c = json.load(open("$cfg"))
def emit(k, v): print(f"{k}={shlex.quote(str(v))}")
emit("PROVIDER", c.get("provider", "deepseek"))
emit("MODEL", c["model"])
emit("API_KEY", c.get("api_key", ""))
emit("THINKING", c.get("thinking", "high"))
emit("AGENT", c.get("agent", "pi"))
emit("AGENT_VERSION", c.get("agent_version", ""))
emit("DATASET", c.get("dataset", "terminal-bench/terminal-bench@4.0.0"))
emit("DATASET_PATH", c.get("dataset_path", ""))
emit("ENV", c.get("env", "docker"))
emit("N_ATTEMPTS", c.get("n_attempts", 1))
emit("N_CONCURRENT", c.get("n_concurrent", 4))
emit("ATM", c.get("agent_timeout_multiplier", 1.0))
emit("ASTM", c.get("agent_setup_timeout_multiplier", 1.0))
emit("N_TASKS", c.get("n_tasks", 0))
emit("DISABLE_VERIFICATION", str(c.get("disable_verification", False)).lower())
emit("JOBS_DIR", c.get("jobs_dir", "/mnt/disk/tmp/tbgen/jobs"))
emit("JOB_NAME", c.get("job_name", ""))
emit("TMP_ROOT", c.get("tmp_root", "/mnt/disk/tmp/tbgen"))
emit("HOST_NETWORK", str(c.get("host_network", True)).lower())
print("INCLUDE_TASKS=(" + " ".join(shlex.quote(t) for t in c.get("include_tasks", [])) + ")")
print("EXCLUDE_TASKS=(" + " ".join(shlex.quote(t) for t in c.get("exclude_tasks", [])) + ")")
EOF
)"

if [[ -z "$API_KEY" || "$API_KEY" == "REPLACE_WITH_API_KEY" ]]; then
  echo "insert your API key into gen-config.json (api_key field), then re-run" >&2
  exit 1
fi

KEY_ENV="$(echo "$PROVIDER" | tr 'a-z-' 'A-Z_')_API_KEY"  # deepseek -> DEEPSEEK_API_KEY
export "$KEY_ENV=$API_KEY"

# Disk rule: nothing touches /tmp — all temp/output under tmp_root (/mnt/disk).
mkdir -p "$TMP_ROOT" "$JOBS_DIR"
export TMPDIR="$TMP_ROOT"

cmd=(harbor run
  -a "$AGENT"
  -m "$PROVIDER/$MODEL"
  --ak "thinking=$THINKING"
  -k "$N_ATTEMPTS"
  -n "$N_CONCURRENT"
  --agent-timeout-multiplier "$ATM"
  --agent-setup-timeout-multiplier "$ASTM"
  -e "$ENV"
  -o "$JOBS_DIR"
  -y
)
# local dataset clone bypasses the harbor registry (supabase/hub DNS-blocked
# on this host since 2026-09-17); task names are the bare dir names then
if [[ -n "$DATASET_PATH" ]]; then cmd+=(-p "$DATASET_PATH"); else cmd+=(-d "$DATASET"); fi
[[ -n "$AGENT_VERSION" ]] && cmd+=(--ak "version=$AGENT_VERSION")
[[ -n "$JOB_NAME" ]] && cmd+=(--job-name "$JOB_NAME")
[[ "$N_TASKS" -gt 0 ]] && cmd+=(-l "$N_TASKS")
[[ "$DISABLE_VERIFICATION" == "true" ]] && cmd+=(--disable-verification)
[[ "$HOST_NETWORK" == "true" ]] && cmd+=(--extra-docker-compose "$(pwd)/host-network.yaml")
for t in ${INCLUDE_TASKS[@]+"${INCLUDE_TASKS[@]}"}; do cmd+=(-i "$t"); done
for t in ${EXCLUDE_TASKS[@]+"${EXCLUDE_TASKS[@]}"}; do cmd+=(-x "$t"); done

printf '%q ' "${cmd[@]}"; echo
exec "${cmd[@]}"

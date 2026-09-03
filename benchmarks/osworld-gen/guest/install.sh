#!/bin/bash
# Install osw_trace inside the OSWorld guest. Run as root (or via sudo).
# Usage: install.sh [--include PATH]... [--shadow-max-bytes N]
set -euo pipefail

SRC="$(cd "$(dirname "$0")" && pwd)"
install -m 0755 "$SRC/osw_trace.py" /usr/local/sbin/osw_trace.py
mkdir -p /var/log/oswtrace/shadow
# world-writable: the bash hook and `osw_trace.py mark` run as the desktop
# user while the daemon runs as root
chmod 0777 /var/log/oswtrace /var/log/oswtrace/shadow

# daemon args persist here so systemd unit stays generic
{
  echo -n "OSW_TRACE_ARGS=run"
  for a in "$@"; do echo -n " $(printf '%q' "$a")"; done
  echo
} > /etc/osw-trace.env

# bash hook: covers interactive shells (the terminal-typed commands that make
# up most OSWorld agent exec activity). auditd covers the rest when present.
# /etc/profile.d alone only reaches LOGIN shells; gnome-terminal spawns
# non-login interactive bash, so source it from /etc/bash.bashrc too.
cat > /etc/profile.d/osw-trace.sh <<'HOOK'
osw_trace_hook() {
  local c b cb d
  d="${OSW_TRACE_DIR:-/var/log/oswtrace}"
  c=$(HISTTIMEFORMAT= history 1 | sed 's/^ *[0-9]* *//')
  if [ -n "$c" ] && [ "$c" != "${OSW_TRACE_LAST_CMD:-}" ]; then
    OSW_TRACE_LAST_CMD="$c"
    b=$(printf '%s' "$c" | base64 -w0)
    cb=$(printf '%s' "$PWD" | base64 -w0)
    printf '{"ts": %s, "kind": "exec", "source": "bash", "pid": %s, "comm": "bash", "command_b64": "%s", "cwd_b64": "%s"}\n' \
      "$(date +%s.%N)" "$$" "$b" "$cb" >> "$d/events.jsonl" 2>/dev/null || true
  fi
}
PROMPT_COMMAND="osw_trace_hook${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
HOOK
chmod 0644 /etc/profile.d/osw-trace.sh
if ! grep -q "osw-trace.sh" /etc/bash.bashrc 2>/dev/null; then
  echo '[ -f /etc/profile.d/osw-trace.sh ] && . /etc/profile.d/osw-trace.sh' >> /etc/bash.bashrc
fi

if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
  cat > /etc/systemd/system/osw-trace.service <<'UNIT'
[Unit]
Description=osw_trace FS/exec tracer
After=local-fs.target

[Service]
Type=simple
EnvironmentFile=/etc/osw-trace.env
ExecStart=/usr/bin/python3 /usr/local/sbin/osw_trace.py $OSW_TRACE_ARGS
ExecStopPost=/bin/rm -f /run/osw-trace.pid
PIDFile=/run/osw-trace.pid
Restart=no

[Install]
WantedBy=multi-user.target
UNIT
  systemctl daemon-reload
  systemctl enable --now osw-trace.service || systemctl start osw-trace.service
else
  # no systemd (should not happen in the qemu image; fallback anyway)
  nohup /usr/bin/python3 /usr/local/sbin/osw_trace.py run >/var/log/oswtrace/daemon.log 2>&1 &
fi
echo "osw_trace installed; events at /var/log/oswtrace/events.jsonl"

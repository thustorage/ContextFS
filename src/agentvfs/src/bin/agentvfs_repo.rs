//! agentvfs-repo: the Pando repository-authority sidecar CLI.
//!
//! Two modes, per the M1 contract:
//!   agentvfs-repo serve --store S --socket X     (resident authority)
//!   agentvfs-repo --socket X <op> [flags...]     (one-shot client)
//!
//! stdout is JSON ONLY — the server's response line verbatim, or a
//! synthesized `{"ok":false,"error":{...}}` line for client-side failures.
//! Human text (usage, serve startup notes) goes to stderr, so nothing a gate
//! parses is ever prose. Exit codes: 0 success; 1 the authority answered
//! `ok:false`; 2 usage or transport failure.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use agentvfs::authority::{self, ServeConfig};
use serde_json::{json, Map, Value};

const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(600);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

struct Spec {
    op: &'static str,
    /// Flags taking exactly one value.
    values: &'static [&'static str],
    /// Repeatable flags (accumulate in request order).
    multi: &'static [&'static str],
    /// Boolean flags.
    switches: &'static [&'static str],
}

const PROVENANCE: &[&str] = &["agent", "task", "turn", "tool-call", "label"];

const OPS: &[Spec] = &[
    Spec {
        op: "ping",
        values: &[],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "shutdown",
        values: &[],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-list",
        values: &[],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-detach",
        values: &["workspace"],
        multi: &[],
        switches: &["discard"],
    },
    Spec {
        op: "checkpoint",
        values: &[],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "gc",
        values: &[],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-create",
        values: &["workspace", "branch", "from", "root"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-attach",
        values: &["workspace", "root", "branch"],
        multi: &[],
        switches: &["allow-stale"],
    },
    Spec {
        op: "refresh",
        values: &["workspace"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "status",
        values: &["workspace"],
        multi: &[],
        switches: &["harvest"],
    },
    Spec {
        op: "watch",
        values: &["workspace", "known-head", "timeout-ms"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "commit",
        values: &["workspace"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-prepare",
        values: &["workspace"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-publish",
        values: &["workspace", "intent"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-adopt",
        values: &["workspace", "intent"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-recover",
        values: &["workspace"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "workspace-abort",
        values: &["workspace", "intent"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "diff",
        values: &["workspace"],
        multi: &[],
        switches: &["harvest"],
    },
    Spec {
        op: "log",
        values: &["workspace", "limit"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "show",
        values: &["target"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "restore",
        values: &["workspace", "source"],
        multi: &["path", "path-hex"],
        switches: &[],
    },
    Spec {
        op: "fetch",
        values: &["source-store", "source-ref", "remote-ref", "expected-old"],
        multi: &["source-parent"],
        switches: &["bundle"],
    },
    Spec {
        op: "fetch-remote",
        values: &[
            "url",
            "source-ref",
            "remote-ref",
            "expected-old",
            "proxy",
            "min-run-bytes",
            "scheduling-policy",
        ],
        multi: &[],
        switches: &["bundle"],
    },
    Spec {
        op: "clone",
        values: &[
            "url",
            "source-ref",
            "remote-ref",
            "expected-old",
            "proxy",
            "min-run-bytes",
            "scheduling-policy",
        ],
        multi: &[],
        switches: &["bundle"],
    },
    Spec {
        op: "push",
        values: &[
            "url",
            "source-ref",
            "target-ref",
            "expected-old",
            "operation-id",
        ],
        multi: &[],
        switches: &["bundle"],
    },
    Spec {
        op: "pull",
        values: &[
            "workspace",
            "url",
            "source-ref",
            "remote-ref",
            "expected-old",
            "proxy",
            "min-run-bytes",
            "scheduling-policy",
        ],
        multi: &[],
        switches: &["bundle"],
    },
    Spec {
        op: "fan-in",
        values: &["workspace", "operation-id"],
        multi: &["source"],
        switches: &["continue-on-conflict"],
    },
    Spec {
        op: "fan-in-status",
        values: &["operation-id"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "fan-in-continue",
        values: &["workspace", "operation-id"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "fan-in-list",
        values: &[],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "fan-in-abort",
        values: &["operation-id"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "fan-in-forget",
        values: &["operation-id"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "remote-list",
        values: &["prefix"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "remote-prune",
        values: &["remote-ref", "expected-old"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "remote-forget",
        values: &["remote-ref", "head"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "merge-plan",
        values: &["workspace", "source"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "merge-status",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "merge-replan",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "merge-report",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "merge-resolve",
        values: &["plan", "path", "path-hex", "resolution", "workspace"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "merge-abort",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "merge-commit",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "rebase-start",
        values: &["workspace", "onto", "expected-head"],
        multi: &[],
        switches: &["allow-rewrite"],
    },
    Spec {
        op: "rebase-status",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "rebase-continue",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "rebase-abort",
        values: &["plan"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "reset",
        values: &["workspace", "target"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "revert",
        values: &["workspace", "target"],
        multi: &[],
        switches: &[],
    },
    Spec {
        op: "prune",
        values: &["branch"],
        multi: &[],
        switches: &[],
    },
];

// Commit/merge-commit/revert all accept provenance flags.
fn provenance_values(op: &str) -> &'static [&'static str] {
    match op {
        "commit" | "workspace-prepare" | "merge-commit" | "revert" | "fan-in" | "pull" => PROVENANCE,
        _ => &[],
    }
}

#[derive(Default)]
struct Parsed {
    values: BTreeMap<&'static str, String>,
    multi: BTreeMap<&'static str, Vec<String>>,
    switches: Vec<&'static str>,
}

/// The spec lists are `&'static`, so a matched flag can be stored as its
/// static spelling rather than a slice of the argument vector.
fn lookup_static(list: &[&'static str], flag: &str) -> Option<&'static str> {
    list.iter().find(|candidate| **candidate == flag).copied()
}

fn parse_args(spec: &Spec, args: &[String]) -> Result<Parsed, String> {
    let mut out = Parsed::default();
    let value_flag = |flag: &str| -> Option<&'static str> {
        lookup_static(spec.values, flag).or_else(|| lookup_static(provenance_values(spec.op), flag))
    };
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let flag = arg.strip_prefix("--").ok_or_else(|| {
            format!(
                "op '{}' takes only --flags, got unexpected argument '{arg}'",
                spec.op
            )
        })?;
        index += 1;
        if let Some(flag) = lookup_static(spec.switches, flag) {
            out.switches.push(flag);
        } else if let Some(flag) = value_flag(flag) {
            let value = args
                .get(index)
                .ok_or_else(|| format!("flag --{flag} needs a value"))?;
            out.values.insert(flag, value.clone());
            index += 1;
        } else if let Some(flag) = lookup_static(spec.multi, flag) {
            let value = args
                .get(index)
                .ok_or_else(|| format!("flag --{flag} needs a value"))?;
            out.multi.entry(flag).or_default().push(value.clone());
            index += 1;
        } else {
            return Err(format!("unknown flag --{flag} for op '{}'", spec.op));
        }
    }
    Ok(out)
}

fn require(
    map: &Parsed,
    spec: &Spec,
    flag: &str,
    wire: &str,
    request: &mut Map<String, Value>,
) -> Result<(), String> {
    match map.values.get(flag) {
        Some(value) => {
            request.insert(wire.to_string(), json!(value));
            Ok(())
        }
        None => Err(format!("op '{}' requires --{flag}", spec.op)),
    }
}

fn optional(map: &Parsed, flag: &str, wire: &str, request: &mut Map<String, Value>) {
    if let Some(value) = map.values.get(flag) {
        request.insert(wire.to_string(), json!(value));
    }
}

fn optional_u64(
    map: &Parsed,
    flag: &str,
    wire: &str,
    request: &mut Map<String, Value>,
) -> Result<(), String> {
    match map.values.get(flag) {
        Some(value) => {
            let parsed = value
                .parse::<u64>()
                .map_err(|_| format!("--{flag} must be a non-negative integer, got '{value}'"))?;
            request.insert(wire.to_string(), json!(parsed));
            Ok(())
        }
        None => Ok(()),
    }
}

fn optional_hex(
    map: &Parsed,
    flag: &str,
    wire: &str,
    request: &mut Map<String, Value>,
) -> Result<(), String> {
    match map.values.get(flag) {
        Some(value) => {
            if value.len() != 64
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(format!(
                    "--{flag} must be 64 lowercase hex digits, got '{value}'"
                ));
            }
            request.insert(wire.to_string(), json!(value));
            Ok(())
        }
        None => Ok(()),
    }
}

fn insert_provenance(map: &Parsed, request: &mut Map<String, Value>) -> Result<(), String> {
    optional(map, "agent", "agent", request);
    optional(map, "task", "task", request);
    optional_u64(map, "turn", "turn", request)?;
    optional(map, "tool-call", "tool_call", request);
    optional(map, "label", "label", request);
    Ok(())
}

fn build_request(spec: &Spec, map: &Parsed) -> Result<Value, String> {
    let mut request = Map::new();
    request.insert("op".into(), json!(spec.op));
    match spec.op {
        "ping" | "shutdown" | "workspace-list" | "fan-in-list" | "checkpoint" | "gc" => {}
        "workspace-detach" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            request.insert("discard".into(), json!(map.switches.contains(&"discard")));
        }
        "workspace-create" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "branch", "branch", &mut request)?;
            optional_hex(map, "from", "from", &mut request)?;
            optional(map, "root", "root", &mut request);
        }
        "workspace-attach" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            optional(map, "root", "root", &mut request);
            optional(map, "branch", "branch", &mut request);
            request.insert(
                "allow_stale".into(),
                json!(map.switches.contains(&"allow-stale")),
            );
        }
        "refresh" | "workspace-recover" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
        }
        "workspace-publish" | "workspace-adopt" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            optional_hex(map, "intent", "intent", &mut request)?;
        }
        "workspace-abort" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "intent", "intent", &mut request)?;
            optional_hex(map, "intent", "intent", &mut request)?;
        }
        "status" | "diff" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            request.insert("harvest".into(), json!(map.switches.contains(&"harvest")));
        }
        "watch" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            optional_hex(map, "known-head", "known_head", &mut request)?;
            optional_u64(map, "timeout-ms", "timeout_ms", &mut request)?;
        }
        "commit" | "workspace-prepare" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            insert_provenance(map, &mut request)?;
        }
        "log" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            optional_u64(map, "limit", "limit", &mut request)?;
        }
        "show" => {
            require(map, spec, "target", "target", &mut request)?;
        }
        "restore" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "source", "source", &mut request)?;
            let paths = map.multi.get("path").cloned().unwrap_or_default();
            let paths_hex = map.multi.get("path-hex").cloned().unwrap_or_default();
            if paths.is_empty() && paths_hex.is_empty() {
                return Err(String::from(
                    "op 'restore' requires at least one --path or --path-hex",
                ));
            }
            if !paths.is_empty() {
                request.insert("paths".into(), json!(paths));
            }
            if !paths_hex.is_empty() {
                request.insert("paths_hex".into(), json!(paths_hex));
            }
        }
        "fetch" => {
            require(map, spec, "source-store", "source_store", &mut request)?;
            require(map, spec, "source-ref", "source_ref", &mut request)?;
            require(map, spec, "remote-ref", "remote_ref", &mut request)?;
            if let Some(parents) = map.multi.get("source-parent") {
                request.insert("source_parents".into(), json!(parents));
            }
            optional_hex(map, "expected-old", "expected_old", &mut request)?;
            if map.switches.contains(&"bundle") {
                request.insert("bundle".into(), json!(true));
            }
        }
        "fetch-remote" | "clone" | "pull" => {
            require(map, spec, "url", "url", &mut request)?;
            require(map, spec, "source-ref", "source_ref", &mut request)?;
            let source_ref = map.values.get("source-ref").expect("required source ref");
            request.insert(
                "remote_ref".into(),
                json!(map
                    .values
                    .get("remote-ref")
                    .cloned()
                    .unwrap_or_else(|| format!("remotes/origin/{source_ref}"))),
            );
            optional_hex(map, "expected-old", "expected_old", &mut request)?;
            optional(map, "proxy", "proxy", &mut request);
            optional_u64(map, "min-run-bytes", "min_run_bytes", &mut request)?;
            optional(map, "scheduling-policy", "scheduling_policy", &mut request);
            if map.switches.contains(&"bundle") {
                request.insert("bundle".into(), json!(true));
            }
            if spec.op == "clone" {
                request.insert("op".into(), json!("fetch-remote"));
            }
            if spec.op == "pull" {
                require(map, spec, "workspace", "workspace", &mut request)?;
                insert_provenance(map, &mut request)?;
            }
        }
        "push" => {
            require(map, spec, "url", "url", &mut request)?;
            require(map, spec, "source-ref", "source_ref", &mut request)?;
            require(map, spec, "target-ref", "target_ref", &mut request)?;
            require(map, spec, "operation-id", "operation_id", &mut request)?;
            optional_hex(map, "expected-old", "expected_old", &mut request)?;
            if map.switches.contains(&"bundle") {
                request.insert("bundle".into(), json!(true));
            }
        }
        "fan-in" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "operation-id", "operation_id", &mut request)?;
            let sources = map.multi.get("source").cloned().unwrap_or_default();
            if sources.is_empty() {
                return Err(String::from("op 'fan-in' requires at least one --source"));
            }
            request.insert("sources".into(), json!(sources));
            request.insert(
                "continue_on_conflict".into(),
                json!(map.switches.contains(&"continue-on-conflict")),
            );
            insert_provenance(map, &mut request)?;
        }
        "fan-in-continue" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "operation-id", "operation_id", &mut request)?;
        }
        "fan-in-status" | "fan-in-abort" | "fan-in-forget" => {
            require(map, spec, "operation-id", "operation_id", &mut request)?;
        }
        "remote-list" => {
            optional(map, "prefix", "prefix", &mut request);
        }
        "remote-prune" => {
            require(map, spec, "remote-ref", "remote_ref", &mut request)?;
            require(map, spec, "expected-old", "expected_old", &mut request)?;
            optional_hex(map, "expected-old", "expected_old", &mut request)?;
        }
        "remote-forget" => {
            require(map, spec, "remote-ref", "remote_ref", &mut request)?;
            require(map, spec, "head", "head", &mut request)?;
            optional_hex(map, "head", "head", &mut request)?;
        }
        "merge-plan" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "source", "source", &mut request)?;
        }
        "merge-status" | "merge-replan" | "merge-report" => {
            require(map, spec, "plan", "plan", &mut request)?;
        }
        "merge-resolve" => {
            require(map, spec, "plan", "plan", &mut request)?;
            require(map, spec, "resolution", "resolution", &mut request)?;
            let has_path = map.values.contains_key("path");
            let has_hex = map.values.contains_key("path-hex");
            if has_path == has_hex {
                return Err(String::from(
                    "op 'merge-resolve' requires exactly one of --path or --path-hex",
                ));
            }
            // --workspace pairs only with --resolution workspace.
            let wants_workspace = map
                .values
                .get("resolution")
                .is_some_and(|r| r == "workspace");
            let has_workspace = map.values.contains_key("workspace");
            if wants_workspace && !has_workspace {
                return Err(String::from(
                    "op 'merge-resolve' --resolution workspace requires --workspace",
                ));
            }
            if has_workspace && !wants_workspace {
                return Err(String::from(
                    "op 'merge-resolve' --workspace requires --resolution workspace",
                ));
            }
            optional(map, "path", "path", &mut request);
            optional(map, "path-hex", "path_hex", &mut request);
            optional(map, "workspace", "workspace", &mut request);
        }
        "merge-abort" => {
            require(map, spec, "plan", "plan", &mut request)?;
        }
        "merge-commit" => {
            require(map, spec, "plan", "plan", &mut request)?;
            insert_provenance(map, &mut request)?;
        }
        "rebase-start" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "onto", "onto", &mut request)?;
            require(map, spec, "expected-head", "expected_head", &mut request)?;
            optional_hex(map, "expected-head", "expected_head", &mut request)?;
        }
        "rebase-status" | "rebase-continue" | "rebase-abort" => {
            require(map, spec, "plan", "plan", &mut request)?;
        }
        "reset" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "target", "target", &mut request)?;
        }
        "revert" => {
            require(map, spec, "workspace", "workspace", &mut request)?;
            require(map, spec, "target", "target", &mut request)?;
            insert_provenance(map, &mut request)?;
        }
        "prune" => {
            require(map, spec, "branch", "branch", &mut request)?;
        }
        other => unreachable!("unregistered op {other} reached build_request"),
    }
    Ok(Value::Object(request))
}

fn emit(value: &str) {
    println!("{value}");
}

fn emit_error(kind: &str, message: &str) {
    emit(&json!({"ok": false, "error": {"kind": kind, "message": message}}).to_string());
}

/// One connection, one request: send the line, read the single response line
/// through EOF, and report it verbatim.
fn send_request(socket: &str, request: &Value) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("cannot connect to authority socket {socket}: {e}"))?;
    let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let mut line = serde_json::to_string(request).map_err(|e| e.to_string())?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("failed to send request to {socket}: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("failed to flush request to {socket}: {e}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| format!("failed to read response from {socket}: {e}"))?;
    let text = String::from_utf8(response)
        .map_err(|_| format!("authority at {socket} sent non-UTF-8 bytes"))?;
    let trimmed = text.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        return Err(format!("authority at {socket} closed without a response"));
    }
    Ok(trimmed.to_string())
}

fn client_main(socket: &str, args: &[String]) -> ExitCode {
    let Some(op_name) = args.first() else {
        emit_error("invalid_input", "missing op after --socket PATH");
        return usage_exit();
    };
    let Some(spec) = OPS.iter().find(|spec| spec.op == op_name) else {
        emit_error(
            "invalid_input",
            &format!("unknown op '{op_name}'; see --help"),
        );
        return usage_exit();
    };
    let parsed = match parse_args(spec, &args[1..]) {
        Ok(parsed) => parsed,
        Err(message) => {
            emit_error("invalid_input", &message);
            return usage_exit();
        }
    };
    let request = match build_request(spec, &parsed) {
        Ok(request) => request,
        Err(message) => {
            emit_error("invalid_input", &message);
            return usage_exit();
        }
    };
    match send_request(socket, &request) {
        Ok(response) => {
            let parsed = serde_json::from_str::<Value>(&response)
                .is_ok_and(|v| v.get("ok").and_then(Value::as_bool) == Some(true));
            emit(&response);
            if parsed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(message) => {
            emit_error("io", &message);
            ExitCode::from(2)
        }
    }
}

fn serve_main(args: &[String]) -> ExitCode {
    let mut store = None;
    let mut socket = None;
    let mut http_listen = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--store" => {
                store = args.get(index + 1).map(PathBuf::from);
                index += 2;
            }
            "--socket" => {
                socket = args.get(index + 1).map(PathBuf::from);
                index += 2;
            }
            "--listen" => {
                http_listen = args.get(index + 1).and_then(|value| value.parse().ok());
                if http_listen.is_none() {
                    emit_error("invalid_input", "--listen requires an IP:PORT address");
                    return usage_exit();
                }
                index += 2;
            }
            other => {
                emit_error(
                    "invalid_input",
                    &format!("serve takes only --store, --socket, and --listen, got '{other}'"),
                );
                return usage_exit();
            }
        }
        // A trailing --store/--socket with no value: index overshoots and the
        // unwrap below reports the missing value as a usage error.
        if args.len() < index {
            break;
        }
    }
    let Some(store) = store else {
        emit_error("invalid_input", "serve requires --store DIR");
        return usage_exit();
    };
    let Some(socket) = socket else {
        emit_error("invalid_input", "serve requires --socket PATH");
        return usage_exit();
    };
    eprintln!(
        "agentvfs-repo: serving store {} on socket {}",
        store.display(),
        socket.display()
    );
    let remote_token =
        http_listen.map(|_| std::env::var("AGENTVFS_REMOTE_TOKEN").unwrap_or_default());
    match authority::serve(ServeConfig {
        store_root: store,
        socket_path: socket,
        http_listen,
        remote_token,
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!(
                "{}",
                json!({"ok": false, "error": {"kind": authority::error_kind(&e), "message": e.to_string()}})
            );
            ExitCode::FAILURE
        }
    }
}

fn usage_exit() -> ExitCode {
    eprintln!(
        "usage: agentvfs-repo serve --store DIR --socket PATH [--listen IP:PORT]\n       agentvfs-repo --socket PATH <op> [flags...]\nops: {}",
        OPS.iter()
            .map(|spec| spec.op)
            .collect::<Vec<_>>()
            .join(", ")
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first() {
        Some(op) if op == "serve" => serve_main(&args[1..]),
        Some(flag) if flag == "--socket" => match args.get(1) {
            Some(socket) => client_main(socket, &args[2..]),
            None => {
                emit_error("invalid_input", "--socket needs a path");
                usage_exit()
            }
        },
        Some(op) => {
            emit_error(
                "invalid_input",
                &format!("expected 'serve' or '--socket PATH <op>', got '{op}'"),
            );
            usage_exit()
        }
        None => usage_exit(),
    }
}

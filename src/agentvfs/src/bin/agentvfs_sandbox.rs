//! `agentvfs-sandbox`: UDS Runtime service binary (Phase 1 `fs_only`, Phase
//! 2 live-deferred checkpoint/land/restore/rollback, Phase 3 fork, and
//! Phase 5 Runtime-owned guest dispatch).
//!
//! `serve` runs the synchronous line-JSON runtime control server on a `0600`
//! Unix socket; the remaining forms are a one-shot newline-JSON client
//! (including `land`/`force-land`, `restore`/`rollback --mode restore`
//! generation receipts, and typed `fork` receipts).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use agentvfs::sandbox_runtime::sandbox_runtime_fc::FirecrackerBackend;
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    default_worker_count, one_shot_line, MockBackend, RuntimeServer, RuntimeServerConfig,
    RuntimeService, RuntimeServiceConfig, SandboxBackend, MAX_SERVER_WORKERS,
};
use agentvfs::sandbox_runtime::RUNTIME_PROTOCOL_VERSION;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_signal: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn usage() -> String {
    [
        "usage: agentvfs-sandbox serve --socket PATH --state-dir DIR [--workers N] [--backend mock|fc]",
        "       agentvfs-sandbox --socket PATH raw <JSON_LINE>",
        "       agentvfs-sandbox --socket PATH create --sandbox-id ID --generation N --config FILE [--op-id ID]",
        "       agentvfs-sandbox --socket PATH <status|start|checkpoint|stop|kill|recover> --sandbox-id ID --generation N [--op-id ID]",
        "       agentvfs-sandbox --socket PATH guest-run --sandbox-id ID --generation N [--done-timeout-ms N] [--fork-timeout-ms N] [--max-events N] [--fork-lengths JSON] [--measure-store-bytes BOOL] [--op-id ID]",
        "       agentvfs-sandbox --socket PATH rollback --sandbox-id ID --generation N --target-commit HEX --target-generation N [--target-manifest HEX] [--mode inplace|restore] [--op-id ID]",
        "       agentvfs-sandbox --socket PATH restore --sandbox-id ID --generation N --target-commit HEX --target-generation N --target-manifest HEX [--op-id ID]",
        "       agentvfs-sandbox --socket PATH fork --sandbox-id ID --generation N --parent-commit HEX --parent-generation N --parent-manifest HEX --children ID:GEN[,ID:GEN...] [--op-id ID]",
        "       agentvfs-sandbox --socket PATH (land|force-land) --sandbox-id ID --generation N --op-id ID --manifest HEX --depth N [--force]",
    ]
    .join("\n")
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("agentvfs-sandbox: {message}");
    eprintln!("{}", usage());
    ExitCode::from(2)
}

fn emit_startup_error(error: &impl serde::Serialize) {
    let envelope = json!({"status": "error", "error": error});
    eprintln!("{envelope}");
}

fn default_op_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("cli-{}-{nanos}", std::process::id())
}

fn parse_flags(args: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut flags = BTreeMap::new();
    let mut index = 0usize;
    while index < args.len() {
        let key = &args[index];
        if !key.starts_with("--") {
            return Err(format!("unexpected argument '{key}'"));
        }
        if key == "--force" {
            let value = match args.get(index + 1).map(String::as_str) {
                Some("true") => {
                    index += 2;
                    "true".to_string()
                }
                Some("false") => {
                    index += 2;
                    "false".to_string()
                }
                Some(next) if !next.starts_with("--") => {
                    return Err(format!("flag '--force' does not take value '{next}'"));
                }
                _ => {
                    index += 1;
                    "true".to_string()
                }
            };
            flags.insert(key.clone(), value);
            continue;
        }
        let Some(value) = args.get(index + 1) else {
            return Err(format!("flag '{key}' requires a value"));
        };
        flags.insert(key.clone(), value.clone());
        index += 2;
    }
    Ok(flags)
}

fn require_flag(flags: &BTreeMap<String, String>, key: &str) -> Result<String, String> {
    flags
        .get(key)
        .cloned()
        .ok_or_else(|| format!("missing required flag {key}"))
}

fn reject_unknown_flags(flags: &BTreeMap<String, String>, allowed: &[&str]) -> Result<(), String> {
    for key in flags.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown flag {key}"));
        }
    }
    Ok(())
}

fn parse_u64_flag(flags: &BTreeMap<String, String>, key: &str) -> Result<u64, String> {
    require_flag(flags, key)?
        .parse::<u64>()
        .map_err(|error| format!("{key} must be an unsigned integer: {error}"))
}

fn build_request(op_id: &str, sandbox_id: &str, generation: u64, body: Value) -> Value {
    json!({
        "protocol_version": RUNTIME_PROTOCOL_VERSION,
        "op_id": op_id,
        "sandbox": {
            "sandbox_id": sandbox_id,
            "generation": generation,
        },
        "body": body,
    })
}

fn serve_main(args: &[String]) -> ExitCode {
    let flags = match parse_flags(args) {
        Ok(flags) => flags,
        Err(message) => return usage_error(&message),
    };
    let allowed = ["--socket", "--state-dir", "--workers", "--backend"];
    if let Err(message) = reject_unknown_flags(&flags, &allowed) {
        return usage_error(&message);
    }
    let socket = match require_flag(&flags, "--socket") {
        Ok(value) => PathBuf::from(value),
        Err(message) => return usage_error(&message),
    };
    let state_dir = match require_flag(&flags, "--state-dir") {
        Ok(value) => PathBuf::from(value),
        Err(message) => return usage_error(&message),
    };
    let workers = match flags.get("--workers") {
        None => default_worker_count(),
        Some(value) => match value.parse::<usize>() {
            Ok(count) if (1..=MAX_SERVER_WORKERS).contains(&count) => count,
            _ => return usage_error(&format!("--workers must be in 1..={MAX_SERVER_WORKERS}")),
        },
    };
    let backend_name = flags.get("--backend").map(String::as_str).unwrap_or("mock");
    let backend: Arc<dyn SandboxBackend> = match backend_name {
        "mock" => Arc::new(MockBackend::new()),
        "fc" | "firecracker" => Arc::new(FirecrackerBackend::new()),
        other => return usage_error(&format!("unknown backend '{other}' (available: mock, fc)")),
    };
    let service = match RuntimeService::open(RuntimeServiceConfig { state_dir, backend }) {
        Ok(service) => Arc::new(service),
        Err(error) => {
            emit_startup_error(&error);
            return ExitCode::FAILURE;
        }
    };
    let server = match RuntimeServer::bind(RuntimeServerConfig::new(&socket, workers), service) {
        Ok(server) => server,
        Err(error) => {
            emit_startup_error(&error);
            return ExitCode::FAILURE;
        }
    };
    eprintln!(
        "agentvfs-sandbox: serving {} (workers {workers}, backend {backend_name})",
        socket.display()
    );
    // SAFETY: installing simple atomic-latch handlers for graceful shutdown.
    unsafe {
        let handler = handle_stop_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
    let flag = server.shutdown_flag();
    let watcher_flag = flag.clone();
    let watcher = thread::spawn(move || {
        while !STOP_REQUESTED.load(Ordering::SeqCst) && !watcher_flag.is_signaled() {
            thread::sleep(Duration::from_millis(20));
        }
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            watcher_flag.signal();
        }
    });
    let result = server.serve();
    flag.signal();
    let _ = watcher.join();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            emit_startup_error(&error);
            ExitCode::FAILURE
        }
    }
}

fn client_line(op: &str, args: &[String]) -> Result<String, String> {
    if op == "raw" {
        let json_line = match args {
            [only] => only.clone(),
            [flag, value] if flag == "--json" => value.clone(),
            _ => return Err("raw takes a single JSON line argument".into()),
        };
        return Ok(json_line);
    }
    let flags = parse_flags(args)?;
    let sandbox_id = require_flag(&flags, "--sandbox-id")?;
    let generation = parse_u64_flag(&flags, "--generation")?;
    let op_id = flags.get("--op-id").cloned().unwrap_or_else(default_op_id);
    let request = match op {
        "create" => {
            reject_unknown_flags(
                &flags,
                &["--sandbox-id", "--generation", "--op-id", "--config"],
            )?;
            let config_path = require_flag(&flags, "--config")?;
            let config_text = std::fs::read_to_string(Path::new(&config_path))
                .map_err(|error| format!("read config {config_path}: {error}"))?;
            let config: Value = serde_json::from_str(&config_text)
                .map_err(|error| format!("parse config JSON: {error}"))?;
            build_request(
                &op_id,
                &sandbox_id,
                generation,
                json!({"kind": "create", "config": config}),
            )
        }
        "status" | "start" | "checkpoint" | "stop" | "kill" | "recover" => {
            reject_unknown_flags(&flags, &["--sandbox-id", "--generation", "--op-id"])?;
            build_request(&op_id, &sandbox_id, generation, json!({"kind": op}))
        }
        "guest-run" => {
            reject_unknown_flags(
                &flags,
                &[
                    "--sandbox-id",
                    "--generation",
                    "--op-id",
                    "--done-timeout-ms",
                    "--fork-timeout-ms",
                    "--max-events",
                    "--fork-lengths",
                    "--measure-store-bytes",
                ],
            )?;
            let mut options = json!({});
            for (flag, field) in [
                ("--done-timeout-ms", "done_timeout_ms"),
                ("--fork-timeout-ms", "fork_timeout_ms"),
                ("--max-events", "max_events"),
            ] {
                if let Some(value) = flags.get(flag) {
                    options[field] = json!(value.parse::<u64>().map_err(|error| {
                        format!("{flag} must be an unsigned integer: {error}")
                    })?);
                }
            }
            if let Some(value) = flags.get("--fork-lengths") {
                options["fork_lengths"] = serde_json::from_str(value)
                    .map_err(|error| format!("parse --fork-lengths JSON: {error}"))?;
            }
            if let Some(value) = flags.get("--measure-store-bytes") {
                options["measure_store_bytes"] = json!(value.parse::<bool>().map_err(|error| {
                    format!("--measure-store-bytes must be true or false: {error}")
                })?);
            }
            build_request(
                &op_id,
                &sandbox_id,
                generation,
                json!({"kind": "guest_run", "options": options}),
            )
        }
        "rollback" => {
            reject_unknown_flags(
                &flags,
                &[
                    "--sandbox-id",
                    "--generation",
                    "--op-id",
                    "--target-commit",
                    "--target-generation",
                    "--target-manifest",
                    "--mode",
                ],
            )?;
            let target_commit = require_flag(&flags, "--target-commit")?;
            let target_generation = parse_u64_flag(&flags, "--target-generation")?;
            let target_manifest = flags
                .get("--target-manifest")
                .map(|value| json!(value))
                .unwrap_or(Value::Null);
            let mode = flags
                .get("--mode")
                .cloned()
                .unwrap_or_else(|| "inplace".to_string());
            if mode != "inplace" && mode != "restore" {
                return Err("--mode must be inplace or restore".into());
            }
            build_request(
                &op_id,
                &sandbox_id,
                generation,
                json!({
                    "kind": "rollback",
                    "target": {
                        "commit": target_commit,
                        "manifest": target_manifest,
                        "generation": target_generation,
                    },
                    "mode": mode,
                }),
            )
        }
        "restore" => {
            reject_unknown_flags(
                &flags,
                &[
                    "--sandbox-id",
                    "--generation",
                    "--op-id",
                    "--target-commit",
                    "--target-generation",
                    "--target-manifest",
                ],
            )?;
            let target_commit = require_flag(&flags, "--target-commit")?;
            let target_generation = parse_u64_flag(&flags, "--target-generation")?;
            let target_manifest = require_flag(&flags, "--target-manifest")?;
            build_request(
                &op_id,
                &sandbox_id,
                generation,
                json!({
                    "kind": "restore",
                    "target": {
                        "commit": target_commit,
                        "manifest": target_manifest,
                        "generation": target_generation,
                    },
                }),
            )
        }
        "fork" => {
            reject_unknown_flags(
                &flags,
                &[
                    "--sandbox-id",
                    "--generation",
                    "--op-id",
                    "--parent-commit",
                    "--parent-generation",
                    "--parent-manifest",
                    "--children",
                ],
            )?;
            let parent_commit = require_flag(&flags, "--parent-commit")?;
            let parent_generation = parse_u64_flag(&flags, "--parent-generation")?;
            let parent_manifest = require_flag(&flags, "--parent-manifest")?;
            let children_flag = require_flag(&flags, "--children")?;
            let mut children = Vec::new();
            for token in children_flag.split(',').filter(|part| !part.is_empty()) {
                let Some((id, generation)) = token.rsplit_once(':') else {
                    return Err(format!(
                        "--children entry {token:?} must be ID:GEN"
                    ));
                };
                if id.is_empty() {
                    return Err(format!("--children entry {token:?} has an empty id"));
                }
                let generation = generation.parse::<u64>().map_err(|error| {
                    format!("--children generation in {token:?} must be an unsigned integer: {error}")
                })?;
                children.push(json!({"sandbox_id": id, "generation": generation}));
            }
            if children.is_empty() {
                return Err("--children must name at least one ID:GEN".into());
            }
            build_request(
                &op_id,
                &sandbox_id,
                generation,
                json!({
                    "kind": "fork",
                    "parent": {
                        "commit": parent_commit,
                        "manifest": parent_manifest,
                        "generation": parent_generation,
                    },
                    "children": children,
                }),
            )
        }
        "land" | "force-land" => {
            reject_unknown_flags(
                &flags,
                &[
                    "--sandbox-id",
                    "--generation",
                    "--op-id",
                    "--manifest",
                    "--depth",
                    "--force",
                ],
            )?;
            let manifest = require_flag(&flags, "--manifest")?;
            let depth = parse_u64_flag(&flags, "--depth")?;
            if depth > u32::MAX as u64 {
                return Err("--depth must fit in u32".into());
            }
            let force = if op == "force-land" {
                true
            } else {
                matches!(flags.get("--force").map(String::as_str), Some("true"))
            };
            let kind = if force { "force_land" } else { "land" };
            build_request(
                &op_id,
                &sandbox_id,
                generation,
                json!({
                    "kind": kind,
                    "artifact": {
                        "operation_id": op_id,
                        "manifest": manifest,
                        "manifest_depth": depth as u32,
                    },
                }),
            )
        }
        other => return Err(format!("unknown op '{other}'")),
    };
    serde_json::to_string(&request).map_err(|error| error.to_string())
}

fn client_main(socket: &Path, args: &[String]) -> ExitCode {
    let Some(op) = args.first() else {
        return usage_error("missing operation after --socket PATH");
    };
    let line = match client_line(op, &args[1..]) {
        Ok(line) => line,
        Err(message) => return usage_error(&message),
    };
    match one_shot_line(socket, &line) {
        Ok(response) => {
            println!("{response}");
            let ok = serde_json::from_str::<Value>(&response)
                .ok()
                .and_then(|value| {
                    value
                        .get("status")
                        .and_then(Value::as_str)
                        .map(|s| s == "ok")
                })
                .unwrap_or(false);
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("agentvfs-sandbox: request failed: {error}");
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => serve_main(&args[1..]),
        Some("--help") | Some("-h") | Some("help") => {
            println!("{}", usage());
            ExitCode::SUCCESS
        }
        Some("--socket") => match args.get(1) {
            Some(socket) => client_main(Path::new(socket), &args[2..]),
            None => usage_error("--socket needs a path"),
        },
        Some(other) => usage_error(&format!(
            "expected 'serve' or '--socket PATH <op>', got '{other}'"
        )),
        None => usage_error("missing command"),
    }
}

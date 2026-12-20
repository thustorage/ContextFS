use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use agentvfs::sandbox_runtime_process::{probe_unix_socket, SocketProbe};
use serde_json::{json, Value};

use crate::common::{fs_only_config, live_deferred_config, serial_guard, wait_until, TestDir};

const BIN: &str = env!("CARGO_BIN_EXE_agentvfs-sandbox");

fn client(socket: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--socket")
        .arg(socket)
        .args(args)
        .output()
        .expect("run one-shot client")
}

fn client_json(socket: &Path, args: &[&str]) -> (i32, Value) {
    let output = client(socket, args);
    let code = output.status.code().expect("client exit code");
    let stdout = String::from_utf8(output.stdout).expect("client stdout UTF-8");
    let value: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("client stdout is not JSON: {stdout:?} ({error})"));
    (code, value)
}

fn wait_child_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn serve_binary_and_one_shot_client_lifecycle() {
    let _guard = serial_guard();
    let dir = TestDir::new("bin");
    let config = fs_only_config(&dir);
    let config_path = dir.join("config.json");
    std::fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
    let socket = dir.join("c.sock");
    let state_dir = dir.join("state");
    let mut child = Command::new(BIN)
        .arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["--workers", "2", "--backend", "mock"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn agentvfs-sandbox serve");
    assert!(
        wait_until(Duration::from_secs(5), || {
            probe_unix_socket(&socket).ok() == Some(SocketProbe::Live)
        }),
        "serve did not bind {}",
        socket.display()
    );
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let config_str = config_path.to_string_lossy().to_string();
    let (code, created) = client_json(
        &socket,
        &[
            "create",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-create",
            "--config",
            &config_str,
        ],
    );
    assert_eq!(code, 0, "create response: {created}");
    assert_eq!(created["status"], json!("ok"));
    assert_eq!(created["receipt"]["kind"], json!("lifecycle"));
    assert_eq!(created["receipt"]["operation"], json!("create"));
    assert_eq!(created["receipt"]["state"], json!("preparing"));

    let (code, started) = client_json(
        &socket,
        &[
            "start",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-start",
        ],
    );
    assert_eq!(code, 0, "start response: {started}");
    assert_eq!(started["receipt"]["state"], json!("running"));

    let (code, checkpoint) = client_json(
        &socket,
        &[
            "checkpoint",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-checkpoint",
        ],
    );
    assert_eq!(code, 0, "checkpoint response: {checkpoint}");
    assert_eq!(checkpoint["receipt"]["kind"], json!("checkpoint"));
    assert_eq!(checkpoint["receipt"]["watermark"], json!("published"));
    let commit = checkpoint["receipt"]["commit"]
        .as_str()
        .expect("checkpoint commit hex")
        .to_string();
    assert_eq!(commit.len(), 64);

    let (code, status) = client_json(
        &socket,
        &[
            "status",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-status",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(status["receipt"]["state"], json!("running"));
    assert_eq!(status["receipt"]["last_published"]["commit"], json!(commit));

    let (code, rollback) = client_json(
        &socket,
        &[
            "rollback",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-rollback",
            "--target-commit",
            &commit,
            "--target-generation",
            "1",
            "--mode",
            "inplace",
        ],
    );
    assert_eq!(code, 0, "rollback response: {rollback}");
    assert_eq!(rollback["receipt"]["kind"], json!("rollback"));
    assert_eq!(rollback["receipt"]["mode"], json!("inplace"));
    assert_eq!(rollback["receipt"]["target_commit"], json!(commit));

    let (code, stopped) = client_json(
        &socket,
        &[
            "stop",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-stop",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(stopped["receipt"]["state"], json!("stopped"));
    let (code, replayed_stop) = client_json(
        &socket,
        &[
            "stop",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-stop",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(replayed_stop, stopped);

    let (code, recovered) = client_json(
        &socket,
        &[
            "recover",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-recover",
        ],
    );
    assert_eq!(code, 0, "recover response: {recovered}");
    assert_eq!(recovered["receipt"]["kind"], json!("recovery"));
    assert_eq!(recovered["receipt"]["head"], json!(commit));
    assert_eq!(recovered["receipt"]["committed_truth"], json!("cas"));

    let (code, malformed) = client_json(&socket, &["raw", "{"]);
    assert_eq!(code, 1);
    assert_eq!(malformed["status"], json!("error"));
    assert_eq!(malformed["error"]["kind"], json!("invalid_request"));

    // Graceful SIGTERM shutdown removes the control socket and exits 0.
    // SAFETY: ordinary signal to the child process we spawned.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let status = wait_child_exit(&mut child, Duration::from_secs(5)).unwrap_or_else(|| {
        let _ = child.kill();
        panic!("serve child did not exit after SIGTERM")
    });
    assert!(status.success(), "serve exit status: {status:?}");
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Absent);

    // One-shot client reports a connection failure with exit code 2.
    let output = client(
        &socket,
        &[
            "status",
            "--sandbox-id",
            "sb-bin",
            "--generation",
            "1",
            "--op-id",
            "bin-after-exit",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn serve_binary_rejects_unknown_backend_and_missing_arguments() {
    let _guard = serial_guard();
    let dir = TestDir::new("bnow");
    let socket = dir.join("c.sock");
    let output = Command::new(BIN)
        .arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--state-dir")
        .arg(dir.join("state"))
        .args(["--backend", "nope"])
        .output()
        .expect("run serve");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown backend 'nope'"), "{stderr}");
    assert!(stderr.contains("mock, fc"), "{stderr}");
    let output = Command::new(BIN)
        .arg("--help")
        .output()
        .expect("run --help");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("agentvfs-sandbox serve"));
    assert!(stdout.contains("--backend mock|fc"), "{stdout}");
}


#[test]
fn serve_binary_live_restore_rollback_generation_and_land_wire_shapes() {
    let _guard = serial_guard();
    let dir = TestDir::new("blive");
    let config = live_deferred_config(&dir);
    let config_path = dir.join("live.json");
    std::fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
    let socket = dir.join("c.sock");
    let state_dir = dir.join("state");
    let mut child = Command::new(BIN)
        .arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["--workers", "2", "--backend", "mock"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn agentvfs-sandbox serve");
    assert!(wait_until(Duration::from_secs(5), || {
        probe_unix_socket(&socket).ok() == Some(SocketProbe::Live)
    }));
    let config_str = config_path.to_string_lossy().to_string();
    let (code, created) = client_json(
        &socket,
        &[
            "create",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-create",
            "--config",
            &config_str,
        ],
    );
    assert_eq!(code, 0, "{created}");
    let (code, started) = client_json(
        &socket,
        &[
            "start",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-start",
        ],
    );
    assert_eq!(code, 0, "{started}");
    let (code, checkpoint) = client_json(
        &socket,
        &[
            "checkpoint",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-ckpt-a",
        ],
    );
    assert_eq!(code, 0, "{checkpoint}");
    assert_eq!(checkpoint["receipt"]["kind"], json!("checkpoint"));
    assert_eq!(checkpoint["receipt"]["state"], json!("captured_landed"));
    let commit_a = checkpoint["receipt"]["commit"].as_str().unwrap().to_string();
    let manifest_a = checkpoint["receipt"]["manifest"]
        .as_str()
        .unwrap()
        .to_string();
    let (code, checkpoint_b) = client_json(
        &socket,
        &[
            "checkpoint",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-ckpt-b",
        ],
    );
    assert_eq!(code, 0, "{checkpoint_b}");
    let commit_b = checkpoint_b["receipt"]["commit"].as_str().unwrap().to_string();
    let manifest_b = checkpoint_b["receipt"]["manifest"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(commit_a, commit_b);
    assert_eq!(checkpoint_b["receipt"]["manifest_depth"], json!(1));

    let (code, restored) = client_json(
        &socket,
        &[
            "restore",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-restore-a",
            "--target-commit",
            &commit_a,
            "--target-generation",
            "1",
            "--target-manifest",
            &manifest_a,
        ],
    );
    assert_eq!(code, 0, "{restored}");
    assert_eq!(restored["receipt"]["kind"], json!("restore"));
    assert_eq!(restored["receipt"]["mode"], json!("restore"));
    assert_eq!(restored["receipt"]["target_commit"], json!(commit_a));
    assert_eq!(restored["receipt"]["target_manifest"], json!(manifest_a));
    assert_eq!(restored["receipt"]["generation"], json!(1));
    assert!(!restored["receipt"]["resume_token"]
        .as_str()
        .unwrap()
        .is_empty());

    let (code, rb_restore) = client_json(
        &socket,
        &[
            "rollback",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-rb-restore-b",
            "--target-commit",
            &commit_b,
            "--target-generation",
            "1",
            "--target-manifest",
            &manifest_b,
            "--mode",
            "restore",
        ],
    );
    assert_eq!(code, 0, "{rb_restore}");
    assert_eq!(rb_restore["receipt"]["kind"], json!("rollback"));
    assert_eq!(rb_restore["receipt"]["mode"], json!("restore"));
    assert_eq!(rb_restore["receipt"]["target_commit"], json!(commit_b));
    assert_eq!(rb_restore["receipt"]["target_manifest"], json!(manifest_b));
    assert_eq!(rb_restore["receipt"]["generation"], json!(1));

    // The land CLI wires the pending artifact shape (rejected in state
    // Running with structured invalid_state, not a usage error).
    let (code, land) = client_json(
        &socket,
        &[
            "land",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-land",
            "--manifest",
            &manifest_a,
            "--depth",
            "0",
        ],
    );
    assert_eq!(code, 1, "{land}");
    assert_eq!(land["status"], json!("error"));
    assert_eq!(land["error"]["kind"], json!("invalid_state"));
    let (code, force_land) = client_json(
        &socket,
        &[
            "force-land",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-force-land",
            "--manifest",
            &manifest_a,
            "--depth",
            "0",
        ],
    );
    assert_eq!(code, 1, "{force_land}");
    assert_eq!(force_land["error"]["kind"], json!("invalid_state"));

    let (code, stopped) = client_json(
        &socket,
        &[
            "stop",
            "--sandbox-id",
            "sb-bin-live",
            "--generation",
            "1",
            "--op-id",
            "bl-stop",
        ],
    );
    assert_eq!(code, 0, "{stopped}");
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = wait_child_exit(&mut child, Duration::from_secs(5));
}

#[test]
fn fork_cli_emits_typed_request_and_prints_receipt() {
    let _guard = serial_guard();
    let dir = TestDir::new("bfork");
    let socket = dir.join("c.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind mock fork socket");
    let server = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let (stream, _) = listener.accept().expect("accept fork client");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read fork request line");
        let response = json!({
            "status": "ok",
            "op_id": "cli-fork-op",
            "receipt": {
                "kind": "fork",
                "op_id": "cli-fork-op",
                "sandbox": {"sandbox_id": "sb-parent", "generation": 1},
                "state": "running",
                "parent_checkpoint": {
                    "commit": "11".repeat(32),
                    "manifest": "22".repeat(32),
                    "generation": 1
                },
                "children": [{
                    "handle": {"sandbox_id": "child-a", "generation": 2},
                    "outcome": {"status": "loaded", "resume_token": "resume-tok"},
                    "load_us": 12
                }],
                "family_serve": {"serve_id": "family-abc", "manifest": "22".repeat(32)},
                "timings_us": 34
            }
        });
        let mut stream = stream;
        stream
            .write_all(format!("{}\n", response).as_bytes())
            .expect("write fork response");
        stream.flush().ok();
        line
    });
    let output = client(
        &socket,
        &[
            "fork",
            "--sandbox-id",
            "sb-parent",
            "--generation",
            "1",
            "--op-id",
            "cli-fork-op",
            "--parent-commit",
            &"11".repeat(32),
            "--parent-generation",
            "1",
            "--parent-manifest",
            &"22".repeat(32),
            "--children",
            "child-a:2,child-b:3",
        ],
    );
    let line = server.join().expect("mock fork server joins");
    let request: Value = serde_json::from_str(line.trim()).expect("fork request line JSON");
    assert_eq!(request["protocol_version"], json!(1));
    assert_eq!(request["op_id"], json!("cli-fork-op"));
    assert_eq!(
        request["sandbox"],
        json!({"sandbox_id": "sb-parent", "generation": 1})
    );
    assert_eq!(
        request["body"],
        json!({
            "kind": "fork",
            "parent": {
                "commit": "11".repeat(32),
                "manifest": "22".repeat(32),
                "generation": 1
            },
            "children": [
                {"sandbox_id": "child-a", "generation": 2},
                {"sandbox_id": "child-b", "generation": 3}
            ]
        })
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "client stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout UTF-8");
    let value: Value = serde_json::from_str(stdout.trim()).expect("fork receipt JSON");
    assert_eq!(value["status"], json!("ok"));
    assert_eq!(value["receipt"]["kind"], json!("fork"));
    assert_eq!(value["receipt"]["children"][0]["outcome"]["status"], json!("loaded"));
    assert_eq!(value["receipt"]["family_serve"]["serve_id"], json!("family-abc"));
}


#[test]
fn guest_run_one_shot_cli_returns_receipt_and_writes_go() {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let _guard = serial_guard();
    let dir = TestDir::new("guest-cli");
    let config = fs_only_config(&dir);
    let config_path = dir.join("config.json");
    std::fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
    let socket = dir.join("guest.sock");
    let mut child = Command::new(BIN)
        .arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--state-dir")
        .arg(dir.join("state"))
        .args(["--workers", "2", "--backend", "mock"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn runtime server");
    assert!(wait_until(Duration::from_secs(5), || {
        probe_unix_socket(&socket).ok() == Some(SocketProbe::Live)
    }));
    let config_arg = config_path.to_string_lossy().to_string();
    let (_, created) = client_json(
        &socket,
        &[
            "create", "--sandbox-id", "sb-guest-cli", "--generation", "1", "--op-id",
            "guest-cli-create", "--config", &config_arg,
        ],
    );
    assert_eq!(created["status"], json!("ok"));
    let (_, started) = client_json(
        &socket,
        &[
            "start", "--sandbox-id", "sb-guest-cli", "--generation", "1", "--op-id",
            "guest-cli-start",
        ],
    );
    assert_eq!(started["status"], json!("ok"));
    std::fs::create_dir_all(&config.sandbox_dir).unwrap();
    std::fs::write(
        config.sandbox_dir.join("guest.log"),
        concat!(
            "ATVERB 1 checkpoint {\"seq\":1,\"verb\":\"checkpoint\",\"label\":\"c1\"}\n",
            "ASRUN_DONE rc=0\n"
        ),
    )
    .unwrap();
    let fifo = config.sandbox_dir.join("fifo");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let mut fifo_reader = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    let (code, response) = client_json(
        &socket,
        &[
            "guest-run",
            "--sandbox-id",
            "sb-guest-cli",
            "--generation",
            "1",
            "--op-id",
            "guest-cli-run",
            "--done-timeout-ms",
            "2000",
            "--max-events",
            "8",
            "--fork-lengths",
            "{\"f1\":4}",
            "--measure-store-bytes",
            "true",
        ],
    );
    assert_eq!(code, 0, "guest-run response: {response}");
    assert_eq!(response["receipt"]["kind"], json!("guest_run"));
    assert_eq!(response["receipt"]["done"], json!(true));
    assert_eq!(response["receipt"]["events"][0]["responded"], json!(true));
    assert_eq!(
        response["receipt"]["events"][0]["store_bytes_total"],
        json!(0)
    );
    let mut go = [0u8; 32];
    let count = fifo_reader.read(&mut go).expect("read guest GO");
    assert_eq!(&go[..count], b"GO 1 -\n");
    let (code, _) = client_json(
        &socket,
        &[
            "stop", "--sandbox-id", "sb-guest-cli", "--generation", "1", "--op-id",
            "guest-cli-stop",
        ],
    );
    assert_eq!(code, 0);
    child.kill().expect("kill runtime server");
    child.wait().expect("reap runtime server");
}

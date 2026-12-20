use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use agentvfs::sandbox_runtime::sandbox_runtime_guest::GuestRunOptions;
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    RuntimeServer, RuntimeServerConfig, RuntimeService, RuntimeServiceConfig,
};
use agentvfs::sandbox_runtime::{OperationBody, Receipt, RuntimeError, SandboxState};

use crate::common::{
    create_request, expect_error, expect_ok, expect_status, fs_only_config, handle, request,
    serial_guard, TestBackend, TestDir,
};

#[test]
fn guest_run_dispatches_checkpoint_without_blocking_status() {
    let _guard = serial_guard();
    let dir = TestDir::new("guest-run");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = Arc::new(
        RuntimeService::open(RuntimeServiceConfig {
            state_dir: dir.join("state"),
            backend,
        })
        .expect("open runtime service"),
    );
    let sb = handle("sb-guest", 1);
    expect_ok(service.handle_request(create_request("guest-create", &sb, &config)));
    expect_ok(service.handle_request(request("guest-start", &sb, OperationBody::Start)));

    fs::create_dir_all(&config.sandbox_dir).expect("create sandbox dir");
    let guest_log = config.sandbox_dir.join("guest.log");
    fs::write(&guest_log, "").expect("create guest log");
    let fifo = config.sandbox_dir.join("fifo");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let mut fifo_reader = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .expect("open guest fifo");

    let options = GuestRunOptions {
        done_timeout_ms: 2_000,
        max_events: 8,
        ..GuestRunOptions::default()
    };
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(request(
            "guest-run",
            &worker_sb,
            OperationBody::GuestRun {
                options: Box::new(options),
            },
        ))
    });
    thread::sleep(Duration::from_millis(50));
    expect_status(expect_ok(service.handle_request(request(
        "guest-status",
        &sb,
        OperationBody::Status,
    ))));
    let busy = expect_error(service.handle_request(request(
        "guest-run-duplicate",
        &sb,
        OperationBody::GuestRun {
            options: Box::new(GuestRunOptions::default()),
        },
    )));
    assert!(matches!(busy, RuntimeError::Busy { .. }));

    fs::write(
        &guest_log,
        concat!(
            "ATVERB 1 checkpoint {\"seq\":1,\"verb\":\"checkpoint\",\"label\":\"c1\"}\n",
            "ASRUN_DONE rc=0\n"
        ),
    )
    .expect("write guest events");
    let receipt = expect_ok(worker.join().expect("guest worker joins"));
    let Receipt::GuestRun(receipt) = receipt else {
        panic!("expected guest_run receipt")
    };
    assert!(receipt.done);
    assert_eq!(receipt.events.len(), 1);
    assert!(receipt.events[0].responded);
    assert!(matches!(
        receipt.events[0].receipt.as_deref(),
        Some(Receipt::Checkpoint(_))
    ));
    let mut response = [0u8; 64];
    let count = fifo_reader.read(&mut response).expect("read guest GO");
    assert_eq!(&response[..count], b"GO 1 -\n");
    let finished = expect_error(service.handle_request(request(
        "guest-run-finished",
        &sb,
        OperationBody::GuestRun {
            options: Box::new(GuestRunOptions::default()),
        },
    )));
    assert!(matches!(finished, RuntimeError::InvalidState { .. }));
}

fn waiting_service(
    dir: &TestDir,
) -> (
    Arc<RuntimeService>,
    agentvfs::sandbox_runtime::RuntimeConfigV1,
) {
    let config = fs_only_config(dir);
    let service = Arc::new(
        RuntimeService::open(RuntimeServiceConfig {
            state_dir: dir.join("state"),
            backend: Arc::new(TestBackend::new()),
        })
        .expect("open runtime service"),
    );
    let sb = handle("sb-guest-wait", 1);
    expect_ok(service.handle_request(create_request("wait-create", &sb, &config)));
    expect_ok(service.handle_request(request("wait-start", &sb, OperationBody::Start)));
    fs::create_dir_all(&config.sandbox_dir).expect("create sandbox dir");
    fs::write(config.sandbox_dir.join("guest.log"), "").expect("create empty guest log");
    (service, config)
}

#[test]
fn stop_cancels_guest_wait() {
    let _guard = serial_guard();
    let dir = TestDir::new("guest-stop");
    let (service, _config) = waiting_service(&dir);
    let sb = handle("sb-guest-wait", 1);
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(request(
            "wait-guest-run",
            &worker_sb,
            OperationBody::GuestRun {
                options: Box::new(GuestRunOptions {
                    done_timeout_ms: 60_000,
                    ..GuestRunOptions::default()
                }),
            },
        ))
    });
    thread::sleep(Duration::from_millis(50));
    expect_ok(service.handle_request(request("wait-stop", &sb, OperationBody::Stop)));
    let receipt = expect_ok(worker.join().expect("cancelled guest joins"));
    let Receipt::GuestRun(receipt) = receipt else {
        panic!("expected guest_run receipt")
    };
    assert!(!receipt.done);
    assert_eq!(receipt.state, SandboxState::Stopped);
}

#[test]
fn worker_pool_shutdown_cancels_guest_wait() {
    let _guard = serial_guard();
    let dir = TestDir::new("guest-shutdown");
    let (service, _config) = waiting_service(&dir);
    let server = RuntimeServer::bind(
        RuntimeServerConfig::new(dir.join("runtime.sock"), 1),
        Arc::clone(&service),
    )
    .expect("bind runtime server");
    let shutdown = server.shutdown_flag();
    let server_thread = thread::spawn(move || server.serve());
    let sb = handle("sb-guest-wait", 1);
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(request(
            "shutdown-guest-run",
            &worker_sb,
            OperationBody::GuestRun {
                options: Box::new(GuestRunOptions {
                    done_timeout_ms: 60_000,
                    ..GuestRunOptions::default()
                }),
            },
        ))
    });
    thread::sleep(Duration::from_millis(50));
    shutdown.signal();
    server_thread
        .join()
        .expect("server thread joins")
        .expect("server shutdown succeeds");
    let receipt = expect_ok(worker.join().expect("cancelled guest joins"));
    let Receipt::GuestRun(receipt) = receipt else {
        panic!("expected guest_run receipt")
    };
    assert!(!receipt.done);
    assert_eq!(receipt.state, SandboxState::Stopped);
}

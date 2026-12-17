use std::time::Duration;

use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    unix_http_checked, unix_http_checked_json, unix_http_request, HttpError,
};
use serde_json::json;

use crate::common::{MockHttpServer, MockReply, TestDir};

#[test]
fn http_roundtrip_get_json_put_and_bodyless_post() {
    let dir = TestDir::new("hm1");
    let socket = dir.join("api.sock");
    let server = MockHttpServer::start(&socket, |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v2/agentvfs/status") => MockReply::ok_json(json!({
                "branch": "main",
                "head": null,
                "commit": null,
            })),
            ("PUT", "/machine-config") => MockReply::empty_ok(),
            ("POST", "/api/v2/agentvfs/checkpoint") => MockReply::ok_json(json!({
                "root": "aa",
                "commit": "bb",
                "objects": 2,
            })),
            ("PATCH", "/vm") => MockReply::empty_ok(),
            _ => MockReply::status(404, "{\"error\":\"no route\"}"),
        }
    })
    .expect("start mock server");

    let status = unix_http_checked_json(&socket, "GET", "/api/v2/agentvfs/status", None, 2_000)
        .expect("status request");
    assert_eq!(status["branch"], json!("main"));
    assert!(status["head"].is_null());

    let body = unix_http_checked(&socket, "PUT", "/machine-config", None, 2_000)
        .expect("empty 204 response");
    assert!(body.is_empty());

    let put_body = json!({"vcpu_count": 1, "mem_size_mib": 512}).to_string();
    let response = unix_http_request(&socket, "PUT", "/machine-config", Some(&put_body), 2_000)
        .expect("PUT response");
    assert_eq!(response.status, 204);
    assert!(response.body.is_empty());

    // The nydusd checkpoint verb requires a body-less POST: no
    // Content-Length and no Content-Type may be sent.
    let checkpoint =
        unix_http_checked_json(&socket, "POST", "/api/v2/agentvfs/checkpoint", None, 2_000)
            .expect("body-less POST");
    assert_eq!(checkpoint["root"], json!("aa"));
    assert_eq!(checkpoint["commit"], json!("bb"));
    assert_eq!(checkpoint["objects"], json!(2));

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/api/v2/agentvfs/status");
    assert!(requests[0].body.is_none());
    assert!(requests[0].header("content-length").is_none());

    assert_eq!(requests[1].method, "PUT");
    assert!(requests[1].body.is_none());
    assert!(requests[1].header("content-length").is_none());

    assert_eq!(requests[2].method, "PUT");
    assert_eq!(requests[2].body.as_deref(), Some(put_body.as_str()));
    assert_eq!(
        requests[2].json_body(),
        json!({"vcpu_count": 1, "mem_size_mib": 512})
    );

    assert_eq!(requests[3].method, "POST");
    assert!(requests[3].body.is_none());
    assert!(requests[3].header("content-length").is_none());
    assert!(requests[3].header("content-type").is_none());
}

#[test]
fn http_non_2xx_status_is_structured_error() {
    let dir = TestDir::new("hm2");
    let socket = dir.join("api.sock");
    let _server = MockHttpServer::start(&socket, |request| match request.path.as_str() {
        "/fail" => MockReply::status(500, "{\"fault_message\":\"boom\"}"),
        "/not-found" => MockReply::status(404, "{\"code\":\"UNDEFINED\"}"),
        "/huge" => MockReply::status(503, "z".repeat(3000)),
        _ => MockReply::status(400, "{}"),
    })
    .expect("start mock server");

    let response = unix_http_request(&socket, "GET", "/fail", None, 2_000).unwrap();
    assert_eq!(response.status, 500);
    assert!(response.body.contains("boom"));

    let error = unix_http_checked(&socket, "GET", "/fail", None, 2_000).unwrap_err();
    match error {
        HttpError::Status {
            status,
            body,
            socket: error_socket,
        } => {
            assert_eq!(status, 500);
            assert!(body.contains("boom"));
            assert_eq!(error_socket, socket.to_string_lossy());
        }
        other => panic!("expected Status error, got {other:?}"),
    }

    let error =
        unix_http_checked_json(&socket, "POST", "/not-found", Some("{}"), 2_000).unwrap_err();
    assert!(matches!(error, HttpError::Status { status: 404, .. }));

    let error = unix_http_checked(&socket, "GET", "/huge", None, 2_000).unwrap_err();
    match error {
        HttpError::Status { status, body, .. } => {
            assert_eq!(status, 503);
            assert_eq!(body.len(), 2048);
        }
        other => panic!("expected truncated Status error, got {other:?}"),
    }
}

#[test]
fn http_malformed_truncated_and_eof_responses() {
    let dir = TestDir::new("hm3");
    let socket = dir.join("api.sock");
    let _server = MockHttpServer::start(&socket, |request| match request.path.as_str() {
        "/bad-status" => MockReply::Raw(b"NOTHTTP 200 OK\r\n\r\n".to_vec()),
        "/bad-code" => MockReply::Raw(b"HTTP/1.1 abc OK\r\n\r\n".to_vec()),
        "/bad-length" => {
            MockReply::Raw(b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n".to_vec())
        }
        "/empty-close" => MockReply::Close,
        "/truncated" => MockReply::Raw(
            b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\nshort".to_vec(),
        ),
        "/eof-delimited" => {
            MockReply::Raw(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nhello-eof".to_vec())
        }
        "/empty-json" => MockReply::Response {
            status: 200,
            body: String::new(),
        },
        "/bad-json" => MockReply::Response {
            status: 200,
            body: "{not json".to_string(),
        },
        _ => MockReply::status(404, "{}"),
    })
    .expect("start mock server");

    for path in ["/bad-status", "/bad-code", "/bad-length"] {
        let error = unix_http_request(&socket, "GET", path, None, 2_000).unwrap_err();
        assert!(
            matches!(error, HttpError::Protocol { .. }),
            "{path} -> {error:?}"
        );
    }
    let error = unix_http_request(&socket, "GET", "/empty-close", None, 2_000).unwrap_err();
    assert!(matches!(error, HttpError::Protocol { .. }), "{error:?}");
    let error = unix_http_request(&socket, "GET", "/truncated", None, 2_000).unwrap_err();
    match error {
        HttpError::Protocol { reason, .. } => assert!(reason.contains("truncated")),
        other => panic!("expected truncated Protocol error, got {other:?}"),
    }
    let response = unix_http_request(&socket, "GET", "/eof-delimited", None, 2_000)
        .expect("EOF-delimited response");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, "hello-eof");

    let error = unix_http_checked_json(&socket, "GET", "/empty-json", None, 2_000).unwrap_err();
    assert!(matches!(error, HttpError::Json { .. }), "{error:?}");
    let error = unix_http_checked_json(&socket, "GET", "/bad-json", None, 2_000).unwrap_err();
    assert!(matches!(error, HttpError::Json { .. }), "{error:?}");
}

#[test]
fn http_timeout_and_connect_refused() {
    let dir = TestDir::new("hm4");
    let socket = dir.join("api.sock");
    let _server = MockHttpServer::start(&socket, |request| match request.path.as_str() {
        "/slow" => MockReply::DelayResponse {
            delay_ms: 400,
            status: 200,
            body: "{\"late\":true}".to_string(),
        },
        _ => MockReply::empty_ok(),
    })
    .expect("start mock server");

    let started = std::time::Instant::now();
    let error = unix_http_request(&socket, "GET", "/slow", None, 80).unwrap_err();
    match error {
        HttpError::Timeout {
            timeout_ms,
            socket: error_socket,
        } => {
            assert_eq!(timeout_ms, 80);
            assert_eq!(error_socket, socket.to_string_lossy());
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "timeout waited too long: {:?}",
        started.elapsed()
    );

    let missing = dir.join("no-such.sock");
    let error = unix_http_request(&missing, "GET", "/", None, 500).unwrap_err();
    assert!(matches!(error, HttpError::Connect { .. }), "{error:?}");
    let error = unix_http_checked_json(&missing, "POST", "/x", Some("{}"), 500).unwrap_err();
    assert!(matches!(error, HttpError::Connect { .. }), "{error:?}");
}

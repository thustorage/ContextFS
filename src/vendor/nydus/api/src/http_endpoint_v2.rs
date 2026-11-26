// Copyright 2022 Alibaba Cloud. All rights reserved.
// Copyright 2020 Ant Group. All rights reserved.
// Copyright © 2019 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0

//! Nydus API v2.

use crate::BlobCacheEntry;
use dbs_uhttp::{Method, Request, Response};

use crate::http::{
    ApiError, ApiRequest, ApiResponse, ApiResponsePayload, BlobCacheObjectId, HttpError,
};
use crate::http_handler::{
    error_response, extract_query_part, parse_body, success_response, translate_status_code,
    EndpointHandler, HttpResult,
};

/// HTTP URI prefix for API v2.
pub const HTTP_ROOT_V2: &str = "/api/v2";

// Convert an ApiResponse to a HTTP response.
//
// API server has successfully processed the request, but can't fulfill that. Therefore,
// a `error_response` is generated whose status code is 4XX or 5XX. With error response,
// it still returns Ok(error_response) to http request handling framework, which means
// nydusd api server receives the request and try handle it, even the request can't be fulfilled.
fn convert_to_response<O: FnOnce(ApiError) -> HttpError>(api_resp: ApiResponse, op: O) -> Response {
    match api_resp {
        Ok(r) => {
            use ApiResponsePayload::*;
            match r {
                Empty => success_response(None),
                DaemonInfo(d) => success_response(Some(d)),
                BlobObjectList(d) => success_response(Some(d)),
                // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs control verbs (Phase 5) ===
                AgentVfsInfo(d) => success_response(Some(d)),
                // === AGENTVFS LOCAL CHANGE END ===
                _ => panic!("Unexpected response message from API service"),
            }
        }
        Err(e) => {
            let status_code = translate_status_code(&e);
            error_response(op(e), status_code)
        }
    }
}

/// Get daemon information and set daemon configuration.
pub struct InfoV2Handler {}
impl EndpointHandler for InfoV2Handler {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Get, None) => {
                let r = kicker(ApiRequest::GetDaemonInfoV2);
                Ok(convert_to_response(r, HttpError::DaemonInfo))
            }
            (Method::Put, Some(body)) => {
                let conf = parse_body(body)?;
                let r = kicker(ApiRequest::ConfigureDaemon(conf));
                Ok(convert_to_response(r, HttpError::Configure))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// List blob objects managed by the blob cache manager.
pub struct BlobObjectListHandlerV2 {}
impl EndpointHandler for BlobObjectListHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Get, None) => {
                if let Some(domain_id) = extract_query_part(req, "domain_id") {
                    let blob_id = extract_query_part(req, "blob_id").unwrap_or_default();
                    let param = BlobCacheObjectId { domain_id, blob_id };
                    let r = kicker(ApiRequest::GetBlobObject(param));
                    return Ok(convert_to_response(r, HttpError::GetBlobObjects));
                }
                Err(HttpError::BadRequest)
            }
            (Method::Put, Some(body)) => {
                let mut conf: Box<BlobCacheEntry> = parse_body(body)?;
                if !conf.prepare_configuration_info() {
                    return Err(HttpError::BadRequest);
                }
                let r = kicker(ApiRequest::CreateBlobObject(conf));
                Ok(convert_to_response(r, HttpError::CreateBlobObject))
            }
            (Method::Delete, None) => {
                if let Some(domain_id) = extract_query_part(req, "domain_id") {
                    let blob_id = extract_query_part(req, "blob_id").unwrap_or_default();
                    let param = BlobCacheObjectId { domain_id, blob_id };
                    let r = kicker(ApiRequest::DeleteBlobObject(param));
                    return Ok(convert_to_response(r, HttpError::DeleteBlobObject));
                }
                if let Some(blob_id) = extract_query_part(req, "blob_id") {
                    let r = kicker(ApiRequest::DeleteBlobFile(blob_id));
                    return Ok(convert_to_response(r, HttpError::DeleteBlobFile));
                }
                Err(HttpError::BadRequest)
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

// === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs control verbs (Phase 5) ===
/// Request body of `POST /agentvfs/rollback`.
#[derive(Deserialize)]
struct AgentVfsRollbackCmd {
    root: String,
    /// Also return the tree_delta replay ops (pre-swap tree → target) —
    /// the block arm's in-place live rollback manifest.
    #[serde(default)]
    include_delta: bool,
    /// Assemble the rb-pack side-channel for the delta rollback (default
    /// on — old clients keep the packed behavior). Meaningless without
    /// `include_delta` (the no-delta rollback never packs). A caller with
    /// no pack consumer (the fs harness) passes false: the pack is not
    /// assembled, `pack_manifest` reports false, and any stale pack is
    /// still withdrawn.
    #[serde(default = "agentvfs_default_true")]
    include_rb_pack: bool,
}

/// `serde(default = ...)` helper: `true` for opt-out flags.
fn agentvfs_default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct AgentVfsMergeBackCmd {
    source_store: String,
    source_commit: String,
    expected_old: String,
    remote_ref: String,
    #[serde(default)]
    source_parents: Vec<String>,
}

/// Request body of `POST /agentvfs/branch/create`.
#[derive(Deserialize)]
struct AgentVfsBranchCreateCmd {
    name: String,
    from: Option<String>,
}

/// Request body of `POST /agentvfs/branch/select`.
#[derive(Deserialize)]
struct AgentVfsBranchSelectCmd {
    name: String,
}

/// Request body of `POST /agentvfs/branch/delete` (p112).
#[derive(Deserialize)]
struct AgentVfsBranchDeleteCmd {
    name: String,
}

/// Request body of `POST /agentvfs/gc` (p112c/d).
#[derive(Deserialize)]
struct AgentVfsGcCmd {
    #[serde(default)]
    reclaim_mem: bool,
}

/// Checkpoint the mounted AgentVfs layer (Phase 5 control verb).
pub struct AgentVfsCheckpointHandlerV2 {}
impl EndpointHandler for AgentVfsCheckpointHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, None) => {
                let r = kicker(ApiRequest::AgentVfsCheckpoint);
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

#[derive(Deserialize)]
struct AgentVfsRuntimePublishCmd {
    tree: String,
    expected_old: Option<String>,
    manifest: String,
    vmm: String,
    vmm_version: String,
    mem_bytes: u64,
    vcpus: u32,
    machine: String,
}

/// Serialize a runtime checkpoint's filesystem tree without publishing it.
pub struct AgentVfsRuntimePrepareHandlerV2 {}
impl EndpointHandler for AgentVfsRuntimePrepareHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, None) => {
                let r = kicker(ApiRequest::AgentVfsRuntimePrepare);
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Publish a runtime checkpoint after its memory manifest has landed.
pub struct AgentVfsRuntimePublishHandlerV2 {}
impl EndpointHandler for AgentVfsRuntimePublishHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsRuntimePublishCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsRuntimePublish(
                    cmd.tree,
                    cmd.expected_old,
                    cmd.manifest,
                    cmd.vmm,
                    cmd.vmm_version,
                    cmd.mem_bytes,
                    cmd.vcpus,
                    cmd.machine,
                ));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Phase 57 block mode: the async-harvest capture half — the freeze-point
/// sparse copy of the paused upper (the CAPTURED watermark).
pub struct AgentVfsBlockCaptureHandlerV2 {}
impl EndpointHandler for AgentVfsBlockCaptureHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, None) => {
                let r = kicker(ApiRequest::AgentVfsBlockCapture);
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Phase 57 block mode: the async-harvest land half — complete the pending
/// capture into CAS (the LANDED watermark; the root exists only now).
pub struct AgentVfsBlockLandHandlerV2 {}
impl EndpointHandler for AgentVfsBlockLandHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, None) => {
                let r = kicker(ApiRequest::AgentVfsBlockLand);
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Roll back the mounted AgentVfs layer to a committed root hash.
pub struct AgentVfsRollbackHandlerV2 {}
impl EndpointHandler for AgentVfsRollbackHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsRollbackCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsRollback(
                    cmd.root,
                    cmd.include_delta,
                    cmd.include_rb_pack,
                ));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Fetch and apply an exact integration commit without rebooting the guest.
pub struct AgentVfsMergeBackHandlerV2 {}
impl EndpointHandler for AgentVfsMergeBackHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsMergeBackCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsMergeBack(
                    cmd.source_store,
                    cmd.source_commit,
                    cmd.expected_old,
                    cmd.remote_ref,
                    cmd.source_parents,
                ));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Create an AgentVfs branch pointing at `from` (default: current head).
pub struct AgentVfsBranchCreateHandlerV2 {}
impl EndpointHandler for AgentVfsBranchCreateHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsBranchCreateCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsBranchCreate(cmd.name, cmd.from));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Select the mounted AgentVfs branch.
pub struct AgentVfsBranchSelectHandlerV2 {}
impl EndpointHandler for AgentVfsBranchSelectHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsBranchSelectCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsBranchSelect(cmd.name));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Delete an AgentVfs branch ref (p112; never the mounted branch).
pub struct AgentVfsBranchDeleteHandlerV2 {}
impl EndpointHandler for AgentVfsBranchDeleteHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsBranchDeleteCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsBranchDelete(cmd.name));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// GC-sweep the mounted AgentVfs store (p112c/d).
pub struct AgentVfsGcHandlerV2 {}
impl EndpointHandler for AgentVfsGcHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsGcCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsGc(cmd.reclaim_mem));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            // An empty body is the default sweep (no mem reclaim).
            (Method::Post, None) => {
                let r = kicker(ApiRequest::AgentVfsGc(false));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Get the mounted AgentVfs layer's status.
pub struct AgentVfsStatusHandlerV2 {}
impl EndpointHandler for AgentVfsStatusHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Get, None) => {
                let r = kicker(ApiRequest::AgentVfsStatus);
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Request body of `POST /agentvfs/block/ensure_image` (Phase 25).
#[derive(Deserialize)]
struct AgentVfsBlockEnsureImageCmd {
    root: String,
    #[serde(default)]
    fresh_upper: bool,
}

/// Phase 25 block mode: build-or-reuse the base image for a committed root.
pub struct AgentVfsBlockEnsureImageHandlerV2 {}
impl EndpointHandler for AgentVfsBlockEnsureImageHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsBlockEnsureImageCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsBlockEnsureImage(
                    cmd.root,
                    cmd.fresh_upper,
                ));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Request body of `POST /agentvfs/block/restore_path`.
#[derive(Deserialize)]
struct AgentVfsBlockRestorePathCmd {
    root: String,
    path: String,
    upper: String,
}

/// Block mode: restore `path` as committed at `root` into the OFFLINE
/// upper image `upper` (the adapter's single-file restore at a generation
/// boundary — no full rollback).
pub struct AgentVfsBlockRestorePathHandlerV2 {}
impl EndpointHandler for AgentVfsBlockRestorePathHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsBlockRestorePathCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsBlockRestorePath(
                    cmd.root,
                    cmd.path,
                    cmd.upper,
                ));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}

/// Request body of `POST /agentvfs/block/gc_images`.
#[derive(Deserialize)]
struct AgentVfsBlockGcImagesCmd {
    #[serde(default)]
    keep: Vec<String>,
}

/// Block mode: sweep dead content-keyed images (rebuildable from CAS on
/// demand); `keep` pins extra roots (the lineage birth image) beyond the
/// live ref heads.
pub struct AgentVfsBlockGcImagesHandlerV2 {}
impl EndpointHandler for AgentVfsBlockGcImagesHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsBlockGcImagesCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsBlockGcImages(cmd.keep));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}
// === AGENTVFS LOCAL CHANGE END ===

// === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs tree-delta verb ===
/// Request body of `POST /agentvfs/tree_delta`.
#[derive(Deserialize)]
struct AgentVfsTreeDeltaCmd {
    from: String,
    to: String,
}

/// The committed-tree delta (from → to): the replay ops bringing one
/// effective tree to the other — the in-place rollback's guest-apply
/// manifest on the block arm.
pub struct AgentVfsTreeDeltaHandlerV2 {}
impl EndpointHandler for AgentVfsTreeDeltaHandlerV2 {
    fn handle_request(
        &self,
        req: &Request,
        kicker: &dyn Fn(ApiRequest) -> ApiResponse,
    ) -> HttpResult {
        match (req.method(), req.body.as_ref()) {
            (Method::Post, Some(body)) => {
                let cmd: AgentVfsTreeDeltaCmd = parse_body(body)?;
                let r = kicker(ApiRequest::AgentVfsTreeDelta(cmd.from, cmd.to));
                Ok(convert_to_response(r, HttpError::AgentVfsControl))
            }
            _ => Err(HttpError::BadRequest),
        }
    }
}
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: the vendored manifest trims dev-deps — gate the stock tests module ===
#[cfg(test)]
// === AGENTVFS LOCAL CHANGE END ===
mod tests {
    use super::*;
    use crate::http::{ApiError, ApiResponse, ApiResponsePayload, HttpError};
    use dbs_uhttp::Request;

    fn get_req(url: &str) -> Request {
        let raw = format!("GET {} HTTP/1.0\r\n\r\n", url);
        Request::try_from(raw.as_bytes(), None).unwrap()
    }

    fn put_req_body(url: &str, body: &str) -> Request {
        let raw = format!(
            "PUT {} HTTP/1.0\r\nContent-Length: {}\r\n\r\n{}",
            url,
            body.len(),
            body
        );
        Request::try_from(raw.as_bytes(), None).unwrap()
    }

    fn delete_req(url: &str) -> Request {
        let raw = format!("DELETE {} HTTP/1.0\r\n\r\n", url);
        Request::try_from(raw.as_bytes(), None).unwrap()
    }

    fn ok_empty() -> ApiResponse {
        Ok(ApiResponsePayload::Empty)
    }

    #[test]
    fn test_info_v2_handler_get() {
        let handler = InfoV2Handler {};
        let req = get_req("http://localhost/api/v2/daemon");
        let result = handler.handle_request(&req, &|_| {
            Ok(ApiResponsePayload::DaemonInfo("{}".to_string()))
        });
        assert!(result.is_ok());
    }

    #[test]
    fn test_info_v2_handler_put() {
        let handler = InfoV2Handler {};
        let body = r#"{"log_level":"info"}"#;
        let req = put_req_body("http://localhost/api/v2/daemon", body);
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(result.is_ok());
    }

    #[test]
    fn test_info_v2_handler_bad_method() {
        let handler = InfoV2Handler {};
        let raw = b"DELETE http://localhost/api/v2/daemon HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_blob_list_handler_get_with_domain_id() {
        let handler = BlobObjectListHandlerV2 {};
        let req = get_req("http://localhost/api/v2/blobs?domain_id=test_domain");
        let result = handler.handle_request(&req, &|_| {
            Ok(ApiResponsePayload::BlobObjectList("[]".to_string()))
        });
        assert!(result.is_ok());
    }

    #[test]
    fn test_blob_list_handler_get_without_domain_id() {
        let handler = BlobObjectListHandlerV2 {};
        let req = get_req("http://localhost/api/v2/blobs");
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_blob_list_handler_put_invalid_config() {
        // Valid JSON body for BlobCacheEntry but no config → prepare_configuration_info returns false
        let handler = BlobObjectListHandlerV2 {};
        let body = r#"{"type":"bootstrap","id":"test-blob"}"#;
        let req = put_req_body("http://localhost/api/v2/blobs", body);
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_blob_list_handler_delete_with_domain_id() {
        let handler = BlobObjectListHandlerV2 {};
        let req = delete_req("http://localhost/api/v2/blobs?domain_id=test_domain");
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(result.is_ok());
    }

    #[test]
    fn test_blob_list_handler_delete_with_blob_id_only() {
        let handler = BlobObjectListHandlerV2 {};
        let req = delete_req("http://localhost/api/v2/blobs?blob_id=test_blob");
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(result.is_ok());
    }

    #[test]
    fn test_blob_list_handler_delete_without_params() {
        let handler = BlobObjectListHandlerV2 {};
        let req = delete_req("http://localhost/api/v2/blobs");
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_blob_list_handler_bad_method() {
        let handler = BlobObjectListHandlerV2 {};
        let raw = b"POST http://localhost/api/v2/blobs HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let result = handler.handle_request(&req, &|_| ok_empty());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_info_v2_handler_api_error_response() {
        let handler = InfoV2Handler {};
        let req = get_req("http://localhost/api/v2/daemon");
        // kicker returns error → handler still returns Ok(error_response)
        let result = handler.handle_request(&req, &|_| Err(ApiError::ResponsePayloadType));
        assert!(result.is_ok());
    }
}
// === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs control verbs (Phase 5) ===

#[cfg(test)]
mod agentvfs_tests {
    use super::*;
    use crate::http::DaemonErrorKind;
    use dbs_uhttp::StatusCode;
    use std::cell::RefCell;

    const ROOT_HEX: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn get_req(url: &str) -> Request {
        let raw = format!("GET {} HTTP/1.0\r\n\r\n", url);
        Request::try_from(raw.as_bytes(), None).unwrap()
    }

    fn put_req(url: &str) -> Request {
        let raw = format!("PUT {} HTTP/1.0\r\n\r\n", url);
        Request::try_from(raw.as_bytes(), None).unwrap()
    }

    fn post_req_body(url: &str, body: &str) -> Request {
        let raw = format!(
            "POST {} HTTP/1.0\r\nContent-Length: {}\r\n\r\n{}",
            url,
            body.len(),
            body
        );
        Request::try_from(raw.as_bytes(), None).unwrap()
    }

    fn ok_info() -> ApiResponse {
        Ok(ApiResponsePayload::AgentVfsInfo("{}".to_string()))
    }

    // Kick `handler` with `req`, capturing the ApiRequest it produces.
    fn kick_capturing(
        handler: &dyn EndpointHandler,
        req: &Request,
    ) -> (HttpResult, Option<ApiRequest>) {
        let captured: RefCell<Option<ApiRequest>> = RefCell::new(None);
        let result = handler.handle_request(req, &|r| {
            *captured.borrow_mut() = Some(r);
            ok_info()
        });
        (result, captured.into_inner())
    }

    #[test]
    fn test_agentvfs_checkpoint_handler_post() {
        let raw = b"POST http://localhost/api/v2/agentvfs/checkpoint HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let (result, captured) = kick_capturing(&AgentVfsCheckpointHandlerV2 {}, &req);
        assert!(matches!(captured, Some(ApiRequest::AgentVfsCheckpoint)));
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_runtime_handlers() {
        let raw = b"POST http://localhost/api/v2/agentvfs/runtime/prepare HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let (result, captured) = kick_capturing(&AgentVfsRuntimePrepareHandlerV2 {}, &req);
        assert!(matches!(captured, Some(ApiRequest::AgentVfsRuntimePrepare)));
        assert_eq!(result.unwrap().status(), StatusCode::OK);

        let body = format!(
            r#"{{"tree":"{root}","expected_old":"{root}","manifest":"{root}","vmm":"firecracker","vmm_version":"1.8.0","mem_bytes":4096,"vcpus":1,"machine":"test"}}"#,
            root = ROOT_HEX
        );
        let req = post_req_body("http://localhost/api/v2/agentvfs/runtime/publish", &body);
        let (result, captured) = kick_capturing(&AgentVfsRuntimePublishHandlerV2 {}, &req);
        match captured {
            Some(ApiRequest::AgentVfsRuntimePublish(
                tree,
                expected_old,
                manifest,
                vmm,
                vmm_version,
                mem_bytes,
                vcpus,
                machine,
            )) => {
                assert_eq!(tree, ROOT_HEX);
                assert_eq!(expected_old.as_deref(), Some(ROOT_HEX));
                assert_eq!(manifest, ROOT_HEX);
                assert_eq!(vmm, "firecracker");
                assert_eq!(vmm_version, "1.8.0");
                assert_eq!(mem_bytes, 4096);
                assert_eq!(vcpus, 1);
                assert_eq!(machine, "test");
            }
            other => panic!("unexpected request: {other:?}"),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_block_capture_handler_post() {
        let raw = b"POST http://localhost/api/v2/agentvfs/block/capture HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let (result, captured) = kick_capturing(&AgentVfsBlockCaptureHandlerV2 {}, &req);
        assert!(matches!(captured, Some(ApiRequest::AgentVfsBlockCapture)));
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_block_capture_handler_bad_method() {
        let handler = AgentVfsBlockCaptureHandlerV2 {};
        let req = get_req("http://localhost/api/v2/agentvfs/block/capture");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_agentvfs_block_land_handler_post() {
        let raw = b"POST http://localhost/api/v2/agentvfs/block/land HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let (result, captured) = kick_capturing(&AgentVfsBlockLandHandlerV2 {}, &req);
        assert!(matches!(captured, Some(ApiRequest::AgentVfsBlockLand)));
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_block_land_handler_bad_method() {
        let handler = AgentVfsBlockLandHandlerV2 {};
        let req = put_req("http://localhost/api/v2/agentvfs/block/land");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_agentvfs_checkpoint_handler_bad_method() {
        let handler = AgentVfsCheckpointHandlerV2 {};
        let req = get_req("http://localhost/api/v2/agentvfs/checkpoint");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_agentvfs_rollback_handler_post() {
        let handler = AgentVfsRollbackHandlerV2 {};
        let body = format!(r#"{{"root":"{}"}}"#, ROOT_HEX);
        let req = post_req_body("http://localhost/api/v2/agentvfs/rollback", &body);
        let (result, captured) = kick_capturing(&handler, &req);
        match captured {
            // Both flags default: no delta ops requested, the pack still
            // assembles (the pre-include_rb_pack wire behavior — old
            // clients are byte-identical).
            Some(ApiRequest::AgentVfsRollback(root, include_delta, include_rb_pack)) => {
                assert_eq!(root, ROOT_HEX);
                assert!(!include_delta);
                assert!(include_rb_pack);
            }
            other => panic!("unexpected request: {:?}", other),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_rollback_handler_include_delta_defaults_pack_on() {
        let handler = AgentVfsRollbackHandlerV2 {};
        let body = format!(r#"{{"root":"{}","include_delta":true}}"#, ROOT_HEX);
        let req = post_req_body("http://localhost/api/v2/agentvfs/rollback", &body);
        let (result, captured) = kick_capturing(&handler, &req);
        match captured {
            // include_delta=true without the new field: the pack rides as
            // before (serde default on).
            Some(ApiRequest::AgentVfsRollback(root, include_delta, include_rb_pack)) => {
                assert_eq!(root, ROOT_HEX);
                assert!(include_delta);
                assert!(include_rb_pack);
            }
            other => panic!("unexpected request: {:?}", other),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_rollback_handler_include_rb_pack_explicit_false() {
        let handler = AgentVfsRollbackHandlerV2 {};
        let body = format!(
            r#"{{"root":"{}","include_delta":true,"include_rb_pack":false}}"#,
            ROOT_HEX
        );
        let req = post_req_body("http://localhost/api/v2/agentvfs/rollback", &body);
        let (result, captured) = kick_capturing(&handler, &req);
        match captured {
            // The no-consumer fast path: delta ops without the pack.
            Some(ApiRequest::AgentVfsRollback(root, include_delta, include_rb_pack)) => {
                assert_eq!(root, ROOT_HEX);
                assert!(include_delta);
                assert!(!include_rb_pack);
            }
            other => panic!("unexpected request: {:?}", other),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_rollback_handler_malformed_body() {
        let handler = AgentVfsRollbackHandlerV2 {};
        // Not JSON.
        let req = post_req_body("http://localhost/api/v2/agentvfs/rollback", "not json");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::ParseBody(_))));
        // Missing the required `root` field.
        let req = post_req_body("http://localhost/api/v2/agentvfs/rollback", "{}");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::ParseBody(_))));
    }

    #[test]
    fn test_agentvfs_rollback_handler_bad_method() {
        let handler = AgentVfsRollbackHandlerV2 {};
        // GET carries no body.
        let req = get_req("http://localhost/api/v2/agentvfs/rollback");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
        // POST without a body.
        let raw = b"POST http://localhost/api/v2/agentvfs/rollback HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_agentvfs_merge_back_handler_post() {
        let handler = AgentVfsMergeBackHandlerV2 {};
        let body = format!(
            r#"{{"source_store":"/integration/store","source_commit":"{}","expected_old":"{}","remote_ref":"remotes/integration/main","source_parents":["/base/store"]}}"#,
            ROOT_HEX, ROOT_HEX
        );
        let req = post_req_body("http://localhost/api/v2/agentvfs/merge-back", &body);
        let (result, captured) = kick_capturing(&handler, &req);
        match captured {
            Some(ApiRequest::AgentVfsMergeBack(
                source_store,
                source_commit,
                expected_old,
                remote_ref,
                source_parents,
            )) => {
                assert_eq!(source_store, "/integration/store");
                assert_eq!(source_commit, ROOT_HEX);
                assert_eq!(expected_old, ROOT_HEX);
                assert_eq!(remote_ref, "remotes/integration/main");
                assert_eq!(source_parents, vec!["/base/store"]);
            }
            other => panic!("unexpected request: {:?}", other),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);

        let req = post_req_body("http://localhost/api/v2/agentvfs/merge-back", "{}");
        assert!(matches!(
            handler.handle_request(&req, &|_| ok_info()),
            Err(HttpError::ParseBody(_))
        ));
        let req = get_req("http://localhost/api/v2/agentvfs/merge-back");
        assert!(matches!(
            handler.handle_request(&req, &|_| ok_info()),
            Err(HttpError::BadRequest)
        ));
    }

    #[test]
    fn test_agentvfs_branch_create_handler_post_default_from() {
        let handler = AgentVfsBranchCreateHandlerV2 {};
        let req = post_req_body(
            "http://localhost/api/v2/agentvfs/branch/create",
            r#"{"name":"exp-1"}"#,
        );
        let (result, captured) = kick_capturing(&handler, &req);
        match captured {
            Some(ApiRequest::AgentVfsBranchCreate(name, from)) => {
                assert_eq!(name, "exp-1");
                assert!(from.is_none());
            }
            other => panic!("unexpected request: {:?}", other),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_branch_create_handler_post_explicit_from() {
        let handler = AgentVfsBranchCreateHandlerV2 {};
        let body = format!(r#"{{"name":"exp-1","from":"{}"}}"#, ROOT_HEX);
        let req = post_req_body("http://localhost/api/v2/agentvfs/branch/create", &body);
        let (result, captured) = kick_capturing(&handler, &req);
        match captured {
            Some(ApiRequest::AgentVfsBranchCreate(name, from)) => {
                assert_eq!(name, "exp-1");
                assert_eq!(from.as_deref(), Some(ROOT_HEX));
            }
            other => panic!("unexpected request: {:?}", other),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_branch_create_handler_malformed_body() {
        let handler = AgentVfsBranchCreateHandlerV2 {};
        // Missing the required `name` field.
        let req = post_req_body(
            "http://localhost/api/v2/agentvfs/branch/create",
            r#"{"from":"ab"}"#,
        );
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::ParseBody(_))));
    }

    #[test]
    fn test_agentvfs_branch_create_handler_bad_method() {
        let handler = AgentVfsBranchCreateHandlerV2 {};
        let req = get_req("http://localhost/api/v2/agentvfs/branch/create");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_agentvfs_branch_select_handler_post() {
        let handler = AgentVfsBranchSelectHandlerV2 {};
        let req = post_req_body(
            "http://localhost/api/v2/agentvfs/branch/select",
            r#"{"name":"exp-1"}"#,
        );
        let (result, captured) = kick_capturing(&handler, &req);
        match captured {
            Some(ApiRequest::AgentVfsBranchSelect(name)) => assert_eq!(name, "exp-1"),
            other => panic!("unexpected request: {:?}", other),
        }
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_branch_select_handler_malformed_body() {
        let handler = AgentVfsBranchSelectHandlerV2 {};
        let req = post_req_body("http://localhost/api/v2/agentvfs/branch/select", "{}");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::ParseBody(_))));
    }

    #[test]
    fn test_agentvfs_branch_select_handler_bad_method() {
        let handler = AgentVfsBranchSelectHandlerV2 {};
        let req = put_req("http://localhost/api/v2/agentvfs/branch/select");
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_agentvfs_status_handler_get() {
        let handler = AgentVfsStatusHandlerV2 {};
        let req = get_req("http://localhost/api/v2/agentvfs/status");
        let (result, captured) = kick_capturing(&handler, &req);
        assert!(matches!(captured, Some(ApiRequest::AgentVfsStatus)));
        assert_eq!(result.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn test_agentvfs_status_handler_bad_method() {
        let handler = AgentVfsStatusHandlerV2 {};
        let raw = b"POST http://localhost/api/v2/agentvfs/status HTTP/1.0\r\n\r\n";
        let req = Request::try_from(raw.as_slice(), None).unwrap();
        let result = handler.handle_request(&req, &|_| ok_info());
        assert!(matches!(result, Err(HttpError::BadRequest)));
    }

    #[test]
    fn test_agentvfs_handler_api_error_status_mapping() {
        let handler = AgentVfsStatusHandlerV2 {};
        let req = get_req("http://localhost/api/v2/agentvfs/status");

        // Backend is not AgentVfs → 501.
        let result = handler.handle_request(&req, &|_| {
            Err(ApiError::DaemonAbnormal(DaemonErrorKind::Unsupported))
        });
        assert_eq!(result.unwrap().status(), StatusCode::NotImplemented);

        // Bad/unknown root or branch → 400.
        let result = handler.handle_request(&req, &|_| {
            Err(ApiError::DaemonAbnormal(DaemonErrorKind::UnexpectedEvent(
                "unknown root".to_string(),
            )))
        });
        assert_eq!(result.unwrap().status(), StatusCode::BadRequest);

        // Other io errors → 500.
        let result = handler.handle_request(&req, &|_| {
            Err(ApiError::DaemonAbnormal(DaemonErrorKind::Other(
                "boom".to_string(),
            )))
        });
        assert_eq!(result.unwrap().status(), StatusCode::InternalServerError);
    }
}
// === AGENTVFS LOCAL CHANGE END ===

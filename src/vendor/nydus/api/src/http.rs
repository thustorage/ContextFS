// Copyright 2022 Alibaba Cloud. All rights reserved.
// Copyright 2020 Ant Group. All rights reserved.
// Copyright © 2019 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::sync::mpsc::{RecvError, SendError};

use serde::Deserialize;
use serde_json::Error as SerdeError;
use thiserror::Error;

use crate::BlobCacheEntry;

/// Errors related to Metrics.
#[derive(Error, Debug)]
pub enum MetricsError {
    #[error("no counter found for the metric")]
    NoCounter,
    #[error("failed to serialize metric: {0:?}")]
    Serialize(#[source] SerdeError),
}

/// Mount a filesystem.
#[derive(Clone, Deserialize, Debug)]
pub struct ApiMountCmd {
    /// Path to source of the filesystem.
    pub source: String,
    /// Type of filesystem.
    #[serde(default)]
    pub fs_type: String,
    /// Configuration for the filesystem.
    pub config: String,
    /// List of files to prefetch.
    #[serde(default)]
    pub prefetch_files: Option<Vec<String>>,
}

/// Umount a mounted filesystem.
#[derive(Clone, Deserialize, Debug)]
pub struct ApiUmountCmd {
    /// Path of mountpoint.
    pub mountpoint: String,
}

/// Set/update daemon configuration.
#[derive(Clone, Deserialize, Debug)]
pub struct DaemonConf {
    /// Logging level: Off, Error, Warn, Info, Debug, Trace.
    pub log_level: String,
}

// Set/update global configuration.
pub type Config = std::collections::HashMap<String, String>;

/// Identifier for cached blob objects.
///
/// Domains are used to control the blob sharing scope. All blobs associated with the same domain
/// will be shared/reused, but blobs associated with different domains are isolated.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct BlobCacheObjectId {
    /// Domain identifier for the object.
    #[serde(default)]
    pub domain_id: String,
    /// Blob identifier for the object.
    #[serde(default)]
    pub blob_id: String,
}

#[derive(Debug)]
pub enum ApiRequest {
    /// Set daemon configuration.
    ConfigureDaemon(DaemonConf),
    /// Get daemon information.
    GetDaemonInfo,
    /// Get daemon global events.
    GetEvents,
    /// Stop the daemon.
    Exit,
    /// Start the daemon.
    Start,
    /// Send fuse fd to new daemon.
    SendFuseFd,
    /// Take over fuse fd from old daemon instance.
    TakeoverFuseFd,

    // Filesystem Related
    /// Mount a filesystem.
    Mount(String, ApiMountCmd),
    /// Remount a filesystem.
    Remount(String, ApiMountCmd),
    /// Unmount a filesystem.
    Umount(String),

    /// Get storage backend metrics.
    ExportBackendMetrics(Option<String>),
    /// Get blob cache metrics.
    ExportBlobcacheMetrics(Option<String>),

    // Nydus API v1 requests
    /// Get filesystem global metrics.
    ExportFsGlobalMetrics(Option<String>),
    /// Get filesystem access pattern log.
    ExportFsAccessPatterns(Option<String>),
    /// Get filesystem backend information.
    ExportFsBackendInfo(String),
    /// Get filesystem file metrics.
    ExportFsFilesMetrics(Option<String>, bool),
    /// Get information about filesystem inflight requests.
    ExportFsInflightMetrics,
    /// Get global configuration.
    GetConfig(Option<String>),
    /// Update global configuration.
    UpdateConfig(Option<String>, Config),

    // Nydus API v2
    /// Get daemon information excluding filesystem backends.
    GetDaemonInfoV2,
    /// Create a blob cache entry
    CreateBlobObject(Box<BlobCacheEntry>),
    /// Get information about blob cache entries
    GetBlobObject(BlobCacheObjectId),
    /// Delete a blob cache entry
    DeleteBlobObject(BlobCacheObjectId),
    /// Delete a blob cache file
    DeleteBlobFile(String),
    // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs control verbs (Phase 5) ===

    /// Checkpoint the mounted AgentVfs layer (Phase 5 control verb).
    AgentVfsCheckpoint,
    /// Serialize a runtime checkpoint's filesystem tree without publishing.
    AgentVfsRuntimePrepare,
    /// Publish `(tree, expected_old, manifest, vmm, version, mem_bytes, vcpus, machine)`.
    AgentVfsRuntimePublish(String, Option<String>, String, String, String, u64, u32, String),
    /// Phase 57 block mode: the async-harvest CAPTURE half — the
    /// freeze-point sparse copy of the paused upper, nothing else (the
    /// CAPTURED watermark; `/block/land` completes it).
    AgentVfsBlockCapture,
    /// Phase 57 block mode: the async-harvest LAND half — parse/apply/
    /// serialize/write_ref/finish for the pending capture (the LANDED
    /// watermark; the checkpoint's root exists only now).
    AgentVfsBlockLand,
    /// Roll back the mounted AgentVfs layer to a committed root hash (hex);
    /// the first bool asks for the tree_delta replay ops in the response,
    /// the second (default on) whether the delta rollback assembles the
    /// rb-pack side-channel (false = skip; meaningless without the first).
    AgentVfsRollback(String, bool, bool),
    /// Fetch an exact commit and cleanly advance the mounted branch:
    /// `(source_store, source_commit, expected_old, remote_ref, source_parents)`.
    AgentVfsMergeBack(String, String, String, String, Vec<String>),
    /// Create an AgentVfs branch `(name, optional from-root hex)`.
    AgentVfsBranchCreate(String, Option<String>),
    /// Select the mounted AgentVfs branch by name.
    AgentVfsBranchSelect(String),
    /// p112: Delete an AgentVfs branch ref by name (never the mounted one).
    AgentVfsBranchDelete(String),
    /// p112c/d: GC sweep the mounted store (bool = reclaim_mem).
    AgentVfsGc(bool),
    /// Get the mounted AgentVfs layer's status.
    AgentVfsStatus,
    /// Phase 25 block mode: synchronously build-or-reuse the base image for
    /// a committed root hash (hex); optionally mint a fresh upper image.
    AgentVfsBlockEnsureImage(String, bool),
    /// Block mode: restore `(path)` as committed at a root hash (hex) into
    /// an OFFLINE upper image path — a single-file restore at a generation
    /// boundary, no full rollback.
    AgentVfsBlockRestorePath(String, String, String),
    /// Block mode: sweep dead content-keyed images (base-<hex>.img,
    /// uppers/upper-<hex>.img) whose root is not a live ref head and not in
    /// the keep list (hex roots, e.g. the lineage birth image). CAS is the
    /// truth; a swept image rebuilds on demand. Periodic adapter call.
    AgentVfsBlockGcImages(Vec<String>),
    /// Committed-tree delta `(from-root hex, to-root hex)`: the replay ops
    /// bringing one effective tree to the other (the in-place rollback's
    /// guest-apply manifest).
    AgentVfsTreeDelta(String, String),
    // === AGENTVFS LOCAL CHANGE END ===
}

/// Kinds for daemon related error messages.
#[derive(Debug)]
pub enum DaemonErrorKind {
    /// Service not ready yet.
    NotReady,
    /// Generic errors.
    Other(String),
    /// Message serialization/deserialization related errors.
    Serde(SerdeError),
    /// Unexpected event type.
    UnexpectedEvent(String),
    /// Can't upgrade the daemon.
    UpgradeManager(String),
    /// Unsupported requests.
    Unsupported,
}

/// Kinds for metrics related error messages.
#[derive(Debug)]
pub enum MetricsErrorKind {
    /// Generic daemon related errors.
    Daemon(DaemonErrorKind),
    /// Errors related to metrics implementation.
    Stats(MetricsError),
}

#[derive(Error, Debug)]
pub enum ApiError {
    #[error("daemon internal error: {0:?}")]
    DaemonAbnormal(DaemonErrorKind),
    #[error("daemon events error: {0}")]
    Events(String),
    #[error("metrics error: {0:?}")]
    Metrics(MetricsErrorKind),
    #[error("failed to mount filesystem: {0:?}")]
    MountFilesystem(DaemonErrorKind),
    #[error("failed to send request to the API service: {0:?}")]
    RequestSend(Box<SendError<Option<ApiRequest>>>),
    #[error("failed to parse response payload type")]
    ResponsePayloadType,
    #[error("failed to receive response from the API service: {0:?}")]
    ResponseRecv(#[from] RecvError),
    #[error("failed to wake up the daemon: {0:?}")]
    Wakeup(#[source] io::Error),
}

/// Specialized `std::result::Result` for API replies.
pub type ApiResult<T> = std::result::Result<T, ApiError>;

#[derive(Serialize)]
pub enum ApiResponsePayload {
    /// Filesystem backend metrics.
    BackendMetrics(String),
    /// Blobcache metrics.
    BlobcacheMetrics(String),
    /// Daemon version, configuration and status information in json.
    DaemonInfo(String),
    /// No data is sent on the channel.
    Empty,
    /// Global error events.
    Events(String),

    /// Filesystem global metrics, v1.
    FsGlobalMetrics(String),
    /// Filesystem per-file metrics, v1.
    FsFilesMetrics(String),
    /// Filesystem access pattern trace log, v1.
    FsFilesPatterns(String),
    // Filesystem Backend Information, v1.
    FsBackendInfo(String),
    // Filesystem Inflight Requests, v1.
    FsInflightMetrics(String),
    // Global configuration, v1.
    Config(Config),

    /// List of blob objects, v2
    BlobObjectList(String),
    // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs control verbs (Phase 5) ===

    /// AgentVfs control-verb response body (JSON), v2.
    AgentVfsInfo(String),
    // === AGENTVFS LOCAL CHANGE END ===
}

/// Specialized version of [`std::result::Result`] for value returned by backend services.
pub type ApiResponse = std::result::Result<ApiResponsePayload, ApiError>;

/// HTTP error messages sent back to the clients.
///
/// The `HttpError` object will be sent back to client with `format!("{:?}", http_error)`.
/// So unfortunately it implicitly becomes parts of the API, please keep it stable.
#[derive(Debug)]
pub enum HttpError {
    // Daemon common related errors
    /// Invalid HTTP request
    BadRequest,
    /// Failed to configure the daemon.
    Configure(ApiError),
    /// Failed to query information about daemon.
    DaemonInfo(ApiError),
    /// Failed to query global events.
    Events(ApiError),
    /// No handler registered for HTTP request URI
    NoRoute,
    /// Failed to parse HTTP request message body
    ParseBody(SerdeError),
    /// Query parameter is missed from the HTTP request.
    QueryString(String),

    /// Failed to mount filesystem.
    Mount(ApiError),
    /// Failed to remount filesystem.
    Upgrade(ApiError),

    // Metrics related errors
    /// Failed to get backend metrics.
    BackendMetrics(ApiError),
    /// Failed to get blobcache metrics.
    BlobcacheMetrics(ApiError),

    // Filesystem related errors (v1)
    /// Failed to get filesystem backend information
    FsBackendInfo(ApiError),
    /// Failed to get filesystem per-file metrics.
    FsFilesMetrics(ApiError),
    /// Failed to get global metrics.
    GlobalMetrics(ApiError),
    /// Failed to get information about inflight request
    InflightMetrics(ApiError),
    /// Failed to get filesystem file access trace.
    Pattern(ApiError),

    // Blob cache management related errors (v2)
    /// Failed to create blob object
    CreateBlobObject(ApiError),
    /// Failed to delete blob object
    DeleteBlobObject(ApiError),
    /// Failed to delete blob file
    DeleteBlobFile(ApiError),
    /// Failed to list existing blob objects
    GetBlobObjects(ApiError),
    // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs control verbs (Phase 5) ===

    /// Failed to execute an AgentVfs control operation.
    AgentVfsControl(ApiError),
    // === AGENTVFS LOCAL CHANGE END ===
}

#[derive(Serialize, Debug)]
pub(crate) struct ErrorMessage {
    pub code: String,
    pub message: String,
}

impl From<ErrorMessage> for Vec<u8> {
    fn from(msg: ErrorMessage) -> Self {
        // Safe to unwrap since `ErrorMessage` must succeed in serialization
        serde_json::to_vec(&msg).unwrap()
    }
}

//! Phase 0 executable contract for the Rust Sandbox Runtime v1.
//!
//! This module freezes the v1 parser/state-machine/transaction contract from
//! `docs/explore.md` §18.4–§18.6 as pure, testable Rust types. It does not
//! introduce a Runtime process, an async runtime, a new storage format, or
//! new Repository/memsnap behavior: existing lifecycle behavior is untouched.
//!
//! The contract is deliberately strict about three boundaries:
//! - Runtime v1 is Firecracker-only with `capture = fs_only | live_deferred`.
//!   Legacy file capture, QEMU/QMP, synchronous land, and the block arm are
//!   expressible only by the named [`LegacyCompatConfig`] and are rejected by
//!   the v1 parser.
//! - A fresh FC live root needs pre-capture and post-capture swap-clean proofs
//!   (floor 0, same paused FC pid/starttime/pause epoch) bracketing the
//!   capture window. A failed post-proof discards the capture and permits no
//!   root manifest/land/publish.
//! - Once the KVM∪`LOG_SHMFD` dirty fetch-and-clear is issued, the dirty set
//!   is consumed. Post-fetch failures permit only retrying the same operation
//!   id/captured manifest through land/publish, or stopping that generation
//!   and restoring the last published checkpoint or a new swap-safe root.
//!   Invalidate-and-continue is never permitted. CAS refs/commits/manifests
//!   remain the only committed truth.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commit::RuntimeCompat;
use crate::hash::Hash;
use crate::memsnap_prefault::{parse_guest_smaps_swap, parse_swap_evidence};

#[path = "sandbox_runtime_guest.rs"]
pub mod sandbox_runtime_guest;
#[path = "sandbox_runtime_service.rs"]
pub mod sandbox_runtime_service;

#[path = "sandbox_runtime_fc.rs"]
pub mod sandbox_runtime_fc;

/// Runtime control protocol version (bumped on incompatible request shapes).
pub const RUNTIME_PROTOCOL_VERSION: u32 = 1;

/// Largest `sun_path` that fits a NUL-terminated Linux `sockaddr_un`
/// (`sizeof(sockaddr_un) - offsetof(sun_path) - 1`). Runtime v1 requires
/// `socket_dir` and `agentvfs.fc_api_sock` to stay within this bound.
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = std::mem::size_of::<libc::sockaddr_un>()
    - std::mem::offset_of!(libc::sockaddr_un, sun_path)
    - 1;

/// Bounds for validated protocol identifiers.
pub const MAX_OPERATION_ID_BYTES: usize = 128;
pub const MAX_SANDBOX_ID_BYTES: usize = 128;
pub const MAX_RESUME_TOKEN_BYTES: usize = 256;

/// The Rust memory-manifest resolver's parent-chain depth cap.
pub const MAX_PARENT_CHAIN_DEPTH: u32 = 64;

/// Default dense flatten cadence from the legacy adapter (0 disables).
pub const DEFAULT_FLATTEN_EVERY: u32 = 16;

/// Phase 0 freezes the root swap-clean proof source/validity rules:
/// exact global `/proc/meminfo` swap-used or per-VM guest_mem smaps `Swap:`
/// clean with floor 0, observed inside one paused FC pause epoch. Freshness is
/// bounded to avoid reusing an old clean proof across unrelated activity.
pub const ROOT_SWAP_PROOF_MAX_AGE_NS: u64 = 5_000_000_000;
pub const ROOT_SWAP_PROOF_FLOOR_KIB: u64 = 0;

/// Canonical one-line grammar frozen for swap-clean proofs.
pub const SWAP_CLEAN_PROOF_GRAMMAR_VERSION: &str = "swap-clean-proof/v1";

/// Derived socket leaf names under `RuntimeConfigV1::socket_dir` for the
/// Firecracker `fs_only` runtime.
pub const NYDUSD_VHOST_SOCKET_NAME: &str = "vhost.sock";
pub const NYDUSD_API_SOCKET_NAME: &str = "api.sock";
pub const FIRECRACKER_API_SOCKET_NAME: &str = "fc.sock";

/// Default Firecracker boot command line for an `fs_only` sandbox when
/// `FirecrackerSettings::boot_args` is omitted.
pub const DEFAULT_FC_BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off";

const MAX_BRANCH_BYTES: usize = 256;
const LEGACY_COMPAT_CONFIG_KIND: &str = "legacy_compat";

// ---------------------------------------------------------------------------
// Validated protocol identifiers
// ---------------------------------------------------------------------------

fn validate_identifier(value: &str, max_bytes: usize, field: &str) -> Result<(), RuntimeError> {
    if value.is_empty() {
        return Err(RuntimeError::InvalidRequest {
            reason: format!("{field} must not be empty"),
        });
    }
    if value.len() > max_bytes {
        return Err(RuntimeError::InvalidRequest {
            reason: format!(
                "{field} is {} bytes, over the {max_bytes}-byte bound",
                value.len()
            ),
        });
    }
    if !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(RuntimeError::InvalidRequest {
            reason: format!("{field} must be non-empty ASCII graphic characters"),
        });
    }
    Ok(())
}

macro_rules! validated_string {
    ($name:ident, $max_bytes:expr, $label:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, RuntimeError> {
                let value = value.into();
                validate_identifier(&value, $max_bytes, $label)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl TryFrom<String> for $name {
            type Error = RuntimeError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

validated_string!(OperationId, MAX_OPERATION_ID_BYTES, "operation id");
validated_string!(SandboxId, MAX_SANDBOX_ID_BYTES, "sandbox id");
validated_string!(ResumeToken, MAX_RESUME_TOKEN_BYTES, "resume token");

// ---------------------------------------------------------------------------
// Runtime v1 typed configuration
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmmV1 {
    Firecracker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    FsOnly,
    LiveDeferred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandModeV1 {
    Deferred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirtyMode {
    Union,
    Mincore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefaultMode {
    Required,
    OptOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootGuard {
    SwapClean,
}

fn default_request_queues() -> u16 {
    1
}

fn default_timeout_ms() -> u64 {
    1_000
}

fn default_true() -> bool {
    true
}

fn default_vcpu_count() -> u8 {
    1
}

fn default_mem_size_mib() -> u64 {
    512
}

/// Minimal Firecracker boot/VMM settings for a sandbox (fs_only and
/// live_deferred). Optional at the contract level so Phase 0 golden configs
/// stay byte-identical; the Firecracker backend requires these before
/// spawning a VMM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirecrackerSettings {
    pub binary: PathBuf,
    pub kernel_image: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd: Option<PathBuf>,
    #[serde(default = "default_vcpu_count")]
    pub vcpu_count: u8,
    #[serde(default = "default_mem_size_mib")]
    pub mem_size_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_args: Option<String>,
}

impl FirecrackerSettings {
    pub fn boot_args_or_default(&self) -> &str {
        self.boot_args.as_deref().unwrap_or(DEFAULT_FC_BOOT_ARGS)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NydusdSettings {
    pub binary: PathBuf,
    #[serde(default = "default_request_queues")]
    pub request_queues: u16,
    #[serde(default = "default_timeout_ms")]
    pub entry_timeout_ms: u64,
    #[serde(default = "default_timeout_ms")]
    pub attr_timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blobs_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryBackendV1 {
    #[default]
    Uffd,
    CowAdaptive,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemPolicyV1 {
    pub capture: CaptureMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<MemoryBackendV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<LandModeV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<DirtyMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefault: Option<PrefaultMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_guard: Option<RootGuard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sparse: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flatten_every: Option<u32>,
}

impl MemPolicyV1 {
    pub fn is_live_deferred(&self) -> bool {
        self.capture == CaptureMode::LiveDeferred
    }

    pub fn backend(&self) -> MemoryBackendV1 {
        self.backend.unwrap_or_default()
    }

    pub fn is_cow(&self) -> bool {
        self.backend() == MemoryBackendV1::CowAdaptive
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AgentvfsSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fc_api_sock: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dax_window_mib: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PoolSettings {
    pub fc_warm: u32,
}

/// Typed selector for the fork memory-serve topology. `Family` (the default)
/// uses one `memsnap serve` family process over all child socket pairs;
/// `PerChild` spawns one serve per child owned by that child runtime.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkServeMode {
    #[default]
    Family,
    PerChild,
}

fn fork_serve_is_default(mode: &ForkServeMode) -> bool {
    *mode == ForkServeMode::Family
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TimeoutSettings {
    pub ready_ms: u64,
    pub quiesce_ms: u64,
    pub land_ms: u64,
    pub operation_ms: u64,
}

impl Default for TimeoutSettings {
    fn default() -> Self {
        Self {
            ready_ms: 30_000,
            quiesce_ms: 45_000,
            land_ms: 120_000,
            operation_ms: 600_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct KillEscalation {
    pub term_grace_ms: u64,
    pub kill_grace_ms: u64,
}

impl Default for KillEscalation {
    fn default() -> Self {
        Self {
            term_grace_ms: 10_000,
            kill_grace_ms: 5_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfigV1 {
    pub sandbox_dir: PathBuf,
    pub store: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_store: Option<PathBuf>,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rafs: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap: Option<PathBuf>,
    pub nydusd: NydusdSettings,
    pub vmm: VmmV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firecracker: Option<FirecrackerSettings>,
    pub mem: MemPolicyV1,
    pub socket_dir: PathBuf,
    #[serde(default)]
    pub agentvfs: AgentvfsSettings,
    #[serde(default)]
    pub pool: PoolSettings,
    #[serde(default, skip_serializing_if = "fork_serve_is_default")]
    pub fork_serve: ForkServeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_seed: Option<CheckpointRef>,
    #[serde(default)]
    pub timeouts: TimeoutSettings,
    #[serde(default)]
    pub kill_escalation: KillEscalation,
}

/// Derived per-sandbox Unix socket paths. For `fs_only` configs every derived
/// leaf must fit the `sockaddr_un` bound; `firecracker_api` honours an
/// explicit `agentvfs.fc_api_sock` override and otherwise uses `fc.sock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedSockets {
    pub vhost: PathBuf,
    pub nydusd_api: PathBuf,
    pub firecracker_api: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigError {
    InvalidJson { reason: String },
    InvalidDocument { reason: String },
    LegacyCompatDocument,
    UnsupportedInV1 { field: String, value: String },
    MissingField { field: String },
    FieldForbidden { field: String, capture: CaptureMode },
    InvalidField { field: String, reason: String },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::InvalidJson { reason } => write!(f, "invalid config JSON: {reason}"),
            ConfigError::InvalidDocument { reason } => {
                write!(f, "invalid v1 config document: {reason}")
            }
            ConfigError::LegacyCompatDocument => {
                f.write_str("legacy_compat config is not a Runtime v1 config")
            }
            ConfigError::UnsupportedInV1 { field, value } => {
                write!(f, "Runtime v1 rejects {field}={value:?}")
            }
            ConfigError::MissingField { field } => write!(f, "missing required field {field}"),
            ConfigError::FieldForbidden { field, capture } => {
                write!(f, "field {field} is forbidden for capture={capture:?}")
            }
            ConfigError::InvalidField { field, reason } => write!(f, "invalid {field}: {reason}"),
        }
    }
}

impl std::error::Error for ConfigError {}

fn validate_absolute_path(field: &str, path: &Path) -> Result<(), ConfigError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        return Err(ConfigError::InvalidField {
            field: field.to_string(),
            reason: "path must not be empty".into(),
        });
    }
    if bytes.contains(&0) {
        return Err(ConfigError::InvalidField {
            field: field.to_string(),
            reason: "path must not contain NUL".into(),
        });
    }
    if !path.is_absolute() {
        return Err(ConfigError::InvalidField {
            field: field.to_string(),
            reason: "path must be absolute".into(),
        });
    }
    Ok(())
}

fn validate_socket_path(field: &str, path: &Path) -> Result<(), ConfigError> {
    validate_absolute_path(field, path)?;
    let len = path.as_os_str().as_bytes().len();
    if len > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(ConfigError::InvalidField {
            field: field.to_string(),
            reason: format!(
                "socket path is {len} bytes, over the SUN_LEN-safe bound {MAX_UNIX_SOCKET_PATH_BYTES}"
            ),
        });
    }
    Ok(())
}

fn validate_branch(branch: &str) -> Result<(), ConfigError> {
    if branch.is_empty()
        || branch.len() > MAX_BRANCH_BYTES
        || !branch.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(ConfigError::InvalidField {
            field: "branch".into(),
            reason: format!("branch must be 1..={MAX_BRANCH_BYTES} ASCII graphic bytes"),
        });
    }
    Ok(())
}

fn validate_positive(field: &str, value: u64) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(ConfigError::InvalidField {
            field: field.to_string(),
            reason: "must be non-zero".into(),
        });
    }
    Ok(())
}

impl RuntimeConfigV1 {
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_absolute_path("sandbox_dir", &self.sandbox_dir)?;
        validate_absolute_path("store", &self.store)?;
        if let Some(parent) = &self.parent_store {
            validate_absolute_path("parent_store", parent)?;
        }
        validate_branch(&self.branch)?;
        if self.rafs.is_none() && self.bootstrap.is_none() {
            return Err(ConfigError::MissingField {
                field: "rafs or bootstrap".into(),
            });
        }
        if let Some(rafs) = &self.rafs {
            validate_absolute_path("rafs", rafs)?;
        }
        if let Some(bootstrap) = &self.bootstrap {
            validate_absolute_path("bootstrap", bootstrap)?;
        }
        validate_absolute_path("nydusd.binary", &self.nydusd.binary)?;
        if self.nydusd.request_queues == 0 {
            return Err(ConfigError::InvalidField {
                field: "nydusd.request_queues".into(),
                reason: "must be non-zero".into(),
            });
        }
        validate_positive("nydusd.entry_timeout_ms", self.nydusd.entry_timeout_ms)?;
        validate_positive("nydusd.attr_timeout_ms", self.nydusd.attr_timeout_ms)?;
        if let Some(blobs_dir) = &self.nydusd.blobs_dir {
            validate_absolute_path("nydusd.blobs_dir", blobs_dir)?;
        }
        if let Some(cache_dir) = &self.nydusd.cache_dir {
            validate_absolute_path("nydusd.cache_dir", cache_dir)?;
        }
        if let Some(firecracker) = &self.firecracker {
            validate_absolute_path("firecracker.binary", &firecracker.binary)?;
            validate_absolute_path("firecracker.kernel_image", &firecracker.kernel_image)?;
            if let Some(initrd) = &firecracker.initrd {
                validate_absolute_path("firecracker.initrd", initrd)?;
            }
            if firecracker.vcpu_count == 0 {
                return Err(ConfigError::InvalidField {
                    field: "firecracker.vcpu_count".into(),
                    reason: "must be non-zero".into(),
                });
            }
            validate_positive("firecracker.mem_size_mib", firecracker.mem_size_mib)?;
            if let Some(boot_args) = &firecracker.boot_args {
                if boot_args.is_empty() || boot_args.as_bytes().contains(&0) {
                    return Err(ConfigError::InvalidField {
                        field: "firecracker.boot_args".into(),
                        reason: "must be non-empty and must not contain NUL".into(),
                    });
                }
            }
        }
        validate_socket_path("socket_dir", &self.socket_dir)?;
        if let Some(fc_api_sock) = &self.agentvfs.fc_api_sock {
            validate_socket_path("agentvfs.fc_api_sock", fc_api_sock)?;
        }
        if self.mem.capture == CaptureMode::FsOnly {
            self.derived_sockets()?;
        }
        if let Some(dax_window_mib) = self.agentvfs.dax_window_mib {
            if dax_window_mib < 2 || !dax_window_mib.is_multiple_of(2) {
                return Err(ConfigError::InvalidField {
                    field: "agentvfs.dax_window_mib".into(),
                    reason: "must be at least 2 and a multiple of 2 MiB".into(),
                });
            }
        }
        validate_positive("timeouts.ready_ms", self.timeouts.ready_ms)?;
        validate_positive("timeouts.quiesce_ms", self.timeouts.quiesce_ms)?;
        validate_positive("timeouts.land_ms", self.timeouts.land_ms)?;
        validate_positive("timeouts.operation_ms", self.timeouts.operation_ms)?;
        validate_positive(
            "kill_escalation.term_grace_ms",
            self.kill_escalation.term_grace_ms,
        )?;
        validate_positive(
            "kill_escalation.kill_grace_ms",
            self.kill_escalation.kill_grace_ms,
        )?;
        if self.pool.fc_warm as usize > crate::sandbox_runtime_pool::MAX_WARM_POOL_CAPACITY {
            return Err(ConfigError::InvalidField {
                field: "pool.fc_warm".into(),
                reason: format!(
                    "must be in 0..={}",
                    crate::sandbox_runtime_pool::MAX_WARM_POOL_CAPACITY
                ),
            });
        }
        self.validate_mem_policy()?;
        if let Some(target) = &self.execution_seed {
            target
                .validate()
                .map_err(|error| ConfigError::InvalidField {
                field: "execution_seed".into(),
                reason: error.to_string(),
            })?;
            if self.parent_store.is_none() || !self.mem.is_live_deferred() {
                return Err(ConfigError::InvalidField {
                    field: "execution_seed".into(),
                    reason: "requires a parent store and live_deferred memory".into(),
                });
            }
            if target.manifest.is_none() {
                return Err(ConfigError::MissingField {
                    field: "execution_seed.manifest".into(),
                });
            }
        }
        match self.vmm {
            VmmV1::Firecracker => Ok(()),
        }
    }

    /// Derive and validate the per-sandbox Unix socket paths under
    /// `socket_dir`. `vhost.sock`, `api.sock`, and `fc.sock` must all fit the
    /// `SUN_LEN`-safe bound so a valid `socket_dir` cannot produce an
    /// unbindable daemon/VM socket.
    pub fn derived_sockets(&self) -> Result<DerivedSockets, ConfigError> {
        validate_socket_path("socket_dir", &self.socket_dir)?;
        let vhost = self.socket_dir.join(NYDUSD_VHOST_SOCKET_NAME);
        validate_socket_path("socket_dir/vhost.sock", &vhost)?;
        let nydusd_api = self.socket_dir.join(NYDUSD_API_SOCKET_NAME);
        validate_socket_path("socket_dir/api.sock", &nydusd_api)?;
        let fc_derived = self.socket_dir.join(FIRECRACKER_API_SOCKET_NAME);
        validate_socket_path("socket_dir/fc.sock", &fc_derived)?;
        if let Some(fc_api) = &self.agentvfs.fc_api_sock {
            validate_socket_path("agentvfs.fc_api_sock", fc_api)?;
        }
        let firecracker_api = self.agentvfs.fc_api_sock.clone().unwrap_or(fc_derived);
        Ok(DerivedSockets {
            vhost,
            nydusd_api,
            firecracker_api,
        })
    }

    fn validate_mem_policy(&self) -> Result<(), ConfigError> {
        let mem = &self.mem;
        match mem.capture {
            CaptureMode::FsOnly => {
                for (field, present) in [
                    ("mem.backend", mem.backend.is_some()),
                    ("mem.land", mem.land.is_some()),
                    ("mem.dirty", mem.dirty.is_some()),
                    ("mem.prefault", mem.prefault.is_some()),
                    ("mem.root_guard", mem.root_guard.is_some()),
                    ("mem.sparse", mem.sparse.is_some()),
                    ("mem.flatten_every", mem.flatten_every.is_some()),
                ] {
                    if present {
                        return Err(ConfigError::FieldForbidden {
                            field: field.to_string(),
                            capture: mem.capture,
                        });
                    }
                }
                Ok(())
            }
            CaptureMode::LiveDeferred => {
                if mem.land.is_none() {
                    return Err(ConfigError::MissingField {
                        field: "mem.land".into(),
                    });
                }
                if mem.dirty.is_none() {
                    return Err(ConfigError::MissingField {
                        field: "mem.dirty".into(),
                    });
                }
                if mem.prefault.is_none() {
                    return Err(ConfigError::MissingField {
                        field: "mem.prefault".into(),
                    });
                }
                match mem.root_guard {
                    Some(RootGuard::SwapClean) => {}
                    None => {
                        return Err(ConfigError::MissingField {
                            field: "mem.root_guard".into(),
                        });
                    }
                }
                if let Some(flatten) = mem.flatten_every {
                    if flatten > MAX_PARENT_CHAIN_DEPTH {
                        return Err(ConfigError::InvalidField {
                            field: "mem.flatten_every".into(),
                            reason: format!(
                                "flatten cadence {flatten} exceeds the manifest parent-chain cap {MAX_PARENT_CHAIN_DEPTH}"
                            ),
                        });
                    }
                }
                if mem.is_cow() {
                    if mem.dirty != Some(DirtyMode::Union) {
                        return Err(ConfigError::InvalidField {
                            field: "mem.dirty".into(),
                            reason: "cow_adaptive requires dirty=union for the upper bitmap".into(),
                        });
                    }
                    if mem.prefault != Some(PrefaultMode::OptOut) {
                        return Err(ConfigError::InvalidField {
                            field: "mem.prefault".into(),
                            reason: "cow_adaptive requires prefault=opt_out".into(),
                        });
                    }
                    if self.pool.fc_warm != 0 {
                        return Err(ConfigError::InvalidField {
                            field: "pool.fc_warm".into(),
                            reason: "cow_adaptive requires a cold Firecracker per child".into(),
                        });
                    }
                }
                Ok(())
            }
        }
    }
}

fn check_v1_policy_string(
    map: &serde_json::Map<String, Value>,
    key: &str,
    field: &str,
    allowed: &[&str],
    legacy_unsupported: &[&str],
) -> Result<(), ConfigError> {
    let Some(value) = map.get(key) else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    let Some(text) = value.as_str() else {
        return Err(ConfigError::InvalidField {
            field: field.to_string(),
            reason: format!("{key} must be a string"),
        });
    };
    if allowed.contains(&text) {
        return Ok(());
    }
    if legacy_unsupported.contains(&text) {
        return Err(ConfigError::UnsupportedInV1 {
            field: field.to_string(),
            value: text.to_string(),
        });
    }
    Err(ConfigError::InvalidField {
        field: field.to_string(),
        reason: format!("unsupported {field} value {text:?}"),
    })
}

fn reject_v1_legacy_fields(map: &serde_json::Map<String, Value>) -> Result<(), ConfigError> {
    if let Some(kind) = map.get("config_kind") {
        if kind.as_str() == Some(LEGACY_COMPAT_CONFIG_KIND) {
            return Err(ConfigError::LegacyCompatDocument);
        }
        return Err(ConfigError::InvalidField {
            field: "config_kind".into(),
            reason: format!("unknown config_kind {kind:?}"),
        });
    }
    if map.contains_key("block") {
        return Err(ConfigError::UnsupportedInV1 {
            field: "block".into(),
            value: "block".into(),
        });
    }
    for field in ["mem_file", "mem_source"] {
        if map.contains_key(field) {
            return Err(ConfigError::UnsupportedInV1 {
                field: field.into(),
                value: "file".into(),
            });
        }
    }
    if let Some(vmm) = map.get("vmm") {
        let text = match vmm {
            Value::String(text) => Some(text.as_str()),
            Value::Object(object) => object
                .get("kind")
                .or_else(|| object.get("type"))
                .and_then(Value::as_str),
            _ => None,
        };
        if let Some(text) = text {
            if text == "qemu" || text == "qmp" || text == "qemu-qmp" {
                return Err(ConfigError::UnsupportedInV1 {
                    field: "vmm".into(),
                    value: text.to_string(),
                });
            }
        }
    }
    if let Some(Value::Object(agentvfs)) = map.get("agentvfs") {
        if agentvfs.contains_key("block") {
            return Err(ConfigError::UnsupportedInV1 {
                field: "agentvfs.block".into(),
                value: "block".into(),
            });
        }
    }
    if let Some(Value::Object(mem)) = map.get("mem") {
        check_v1_policy_string(
            mem,
            "capture",
            "mem.capture",
            &["fs_only", "live_deferred"],
            &["file", "eager_file", "mem_file"],
        )?;
        check_v1_policy_string(mem, "land", "mem.land", &["deferred"], &["sync"])?;
        check_v1_policy_string(mem, "dirty", "mem.dirty", &["union", "mincore"], &[])?;
        check_v1_policy_string(
            mem,
            "prefault",
            "mem.prefault",
            &["required", "opt_out"],
            &[],
        )?;
        check_v1_policy_string(
            mem,
            "root_guard",
            "mem.root_guard",
            &["swap_clean"],
            &["none", "off", "disabled"],
        )?;
        for key in ["source", "file", "mem_file"] {
            if let Some(value) = mem.get(key) {
                let text = value.as_str().unwrap_or("file");
                return Err(ConfigError::UnsupportedInV1 {
                    field: format!("mem.{key}"),
                    value: text.to_string(),
                });
            }
        }
        if mem.contains_key("block") {
            return Err(ConfigError::UnsupportedInV1 {
                field: "mem.block".into(),
                value: "block".into(),
            });
        }
    }
    Ok(())
}

pub fn parse_v1_config_value(value: Value) -> Result<RuntimeConfigV1, ConfigError> {
    let Value::Object(ref map) = value else {
        return Err(ConfigError::InvalidDocument {
            reason: "Runtime v1 config must be a JSON object".into(),
        });
    };
    reject_v1_legacy_fields(map)?;
    let config: RuntimeConfigV1 =
        serde_json::from_value(value).map_err(|error| ConfigError::InvalidDocument {
            reason: error.to_string(),
        })?;
    config.validate()?;
    Ok(config)
}

pub fn parse_v1_config_str(text: &str) -> Result<RuntimeConfigV1, ConfigError> {
    let value: Value = serde_json::from_str(text).map_err(|error| ConfigError::InvalidJson {
        reason: error.to_string(),
    })?;
    parse_v1_config_value(value)
}

// ---------------------------------------------------------------------------
// Named legacy compatibility configuration (outside Runtime v1)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyVmm {
    Firecracker,
    Qemu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyCapture {
    File,
    Live,
    FsOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyLand {
    Sync,
    Deferred,
}

/// Legacy compatibility configs are regression/shadow inputs only, never
/// Runtime-path evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyEvidenceLabel {
    LegacyRegressionOnly,
}

/// The one named config kind allowed to express file capture, synchronous
/// land, QEMU/QMP, and the block arm. It is structurally separate from
/// [`RuntimeConfigV1`]; no conversion into v1 exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyCompatConfig {
    pub config_kind: String,
    pub sandbox_dir: PathBuf,
    pub store: PathBuf,
    pub branch: String,
    pub socket_dir: PathBuf,
    pub vmm: LegacyVmm,
    pub capture: LegacyCapture,
    pub land: LegacyLand,
    pub block: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_file: Option<PathBuf>,
    pub evidence_label: LegacyEvidenceLabel,
}

impl LegacyCompatConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.config_kind != LEGACY_COMPAT_CONFIG_KIND {
            return Err(ConfigError::InvalidField {
                field: "config_kind".into(),
                reason: format!("must be {LEGACY_COMPAT_CONFIG_KIND:?}"),
            });
        }
        validate_absolute_path("sandbox_dir", &self.sandbox_dir)?;
        validate_absolute_path("store", &self.store)?;
        validate_branch(&self.branch)?;
        validate_socket_path("socket_dir", &self.socket_dir)?;
        match self.capture {
            LegacyCapture::File => {
                let Some(mem_file) = &self.mem_file else {
                    return Err(ConfigError::MissingField {
                        field: "mem_file".into(),
                    });
                };
                validate_absolute_path("mem_file", mem_file)?;
            }
            LegacyCapture::Live | LegacyCapture::FsOnly => {
                if self.mem_file.is_some() {
                    return Err(ConfigError::InvalidField {
                        field: "mem_file".into(),
                        reason: "mem_file is only valid with legacy capture=file".into(),
                    });
                }
            }
        }
        let _ = self.evidence_label;
        Ok(())
    }
}

pub fn parse_legacy_compat_value(value: Value) -> Result<LegacyCompatConfig, ConfigError> {
    let Some(object) = value.as_object() else {
        return Err(ConfigError::InvalidDocument {
            reason: "legacy compatibility config must be a JSON object".into(),
        });
    };
    match object.get("config_kind").and_then(Value::as_str) {
        Some(LEGACY_COMPAT_CONFIG_KIND) => {}
        _ => {
            return Err(ConfigError::InvalidField {
                field: "config_kind".into(),
                reason: format!(
                    "legacy compatibility config must declare {LEGACY_COMPAT_CONFIG_KIND:?}"
                ),
            });
        }
    }
    let config: LegacyCompatConfig =
        serde_json::from_value(value).map_err(|error| ConfigError::InvalidDocument {
            reason: error.to_string(),
        })?;
    config.validate()?;
    Ok(config)
}

pub fn parse_legacy_compat_str(text: &str) -> Result<LegacyCompatConfig, ConfigError> {
    let value: Value = serde_json::from_str(text).map_err(|error| ConfigError::InvalidJson {
        reason: error.to_string(),
    })?;
    parse_legacy_compat_value(value)
}

// ---------------------------------------------------------------------------
// Firecracker process identity, swap-clean proofs, and root guard interval
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FcProcessIdentity {
    pub pid: u32,
    pub start_time_ticks: u64,
}

impl FcProcessIdentity {
    pub fn is_valid(&self) -> bool {
        self.pid != 0 && self.start_time_ticks != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapProofSource {
    /// Exact global `/proc/meminfo`: `SwapTotal - SwapFree == 0` (floor 0).
    GlobalMeminfo,
    /// Exact `/proc/<pid>/smaps` sum of `Swap:` over guest_mem VMAs == 0
    /// (floor 0), with guest VA tiling validated by the existing parser.
    GuestSmaps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootProofPhase {
    PreCapture,
    PostCapture,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SwapProofFailure {
    InvalidIdentity,
    InvalidProof {
        reason: String,
    },
    MalformedGrammar {
        reason: String,
    },
    MalformedEvidence {
        source: SwapProofSource,
        reason: String,
    },
    NotClean {
        source: SwapProofSource,
        used_kib: u64,
    },
    GuestPidMismatch {
        expected_pid: u32,
        actual_pid: u32,
    },
    MissingProof {
        phase: RootProofPhase,
    },
    SourceMismatch {
        pre: SwapProofSource,
        post: SwapProofSource,
    },
    PidMismatch {
        phase: RootProofPhase,
        expected: u32,
        actual: u32,
    },
    StartTimeMismatch {
        phase: RootProofPhase,
        expected: u64,
        actual: u64,
    },
    PauseSeqMismatch {
        phase: RootProofPhase,
        expected: u64,
        actual: u64,
    },
    ResumedBeforeVerification,
    ProofBeforePause {
        phase: RootProofPhase,
        observed_at_ns: u64,
        paused_at_ns: u64,
    },
    ProofNotBeforeCapture {
        observed_at_ns: u64,
        capture_started_ns: u64,
    },
    ProofNotAfterCapture {
        observed_at_ns: u64,
        capture_finished_ns: u64,
    },
    StaleProof {
        phase: RootProofPhase,
        age_ns: u64,
        max_age_ns: u64,
    },
    InvalidCaptureWindow {
        started_ns: u64,
        finished_ns: u64,
    },
}

impl fmt::Display for SwapProofFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for SwapProofFailure {}

fn validate_fc_identity(identity: &FcProcessIdentity) -> Result<(), SwapProofFailure> {
    if identity.is_valid() {
        Ok(())
    } else {
        Err(SwapProofFailure::InvalidIdentity)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwapCleanProof {
    pub source: SwapProofSource,
    pub identity: FcProcessIdentity,
    pub pause_seq: u64,
    pub observed_at_ns: u64,
    pub used_kib: u64,
    pub vmas: Option<u64>,
}

fn malformed_grammar(reason: impl Into<String>) -> SwapProofFailure {
    SwapProofFailure::MalformedGrammar {
        reason: reason.into(),
    }
}

fn parse_grammar_field<'a>(token: &'a str, key: &str) -> Result<&'a str, SwapProofFailure> {
    let Some((found, value)) = token.split_once('=') else {
        return Err(malformed_grammar(format!(
            "token {token:?} is not key=value"
        )));
    };
    if found != key {
        return Err(malformed_grammar(format!(
            "expected key {key:?}, got {found:?}"
        )));
    }
    Ok(value)
}

fn parse_grammar_u64(value: &str, key: &str) -> Result<u64, SwapProofFailure> {
    value
        .parse::<u64>()
        .map_err(|_| malformed_grammar(format!("{key} value {value:?} is not a u64")))
}

impl SwapCleanProof {
    pub fn observe_global_meminfo(
        meminfo_text: &str,
        identity: FcProcessIdentity,
        pause_seq: u64,
        observed_at_ns: u64,
    ) -> Result<Self, SwapProofFailure> {
        validate_fc_identity(&identity)?;
        if pause_seq == 0 {
            return Err(SwapProofFailure::InvalidProof {
                reason: "pause_seq must be non-zero".into(),
            });
        }
        let evidence = parse_swap_evidence(meminfo_text).map_err(|error| {
            SwapProofFailure::MalformedEvidence {
                source: SwapProofSource::GlobalMeminfo,
                reason: error.to_string(),
            }
        })?;
        let proof = Self {
            source: SwapProofSource::GlobalMeminfo,
            identity,
            pause_seq,
            observed_at_ns,
            used_kib: evidence.used_kib(),
            vmas: None,
        };
        proof.validate()?;
        Ok(proof)
    }

    pub fn observe_guest_smaps(
        pid: u32,
        smaps_text: &str,
        mem_size: u64,
        identity: FcProcessIdentity,
        pause_seq: u64,
        observed_at_ns: u64,
    ) -> Result<Self, SwapProofFailure> {
        validate_fc_identity(&identity)?;
        if pause_seq == 0 {
            return Err(SwapProofFailure::InvalidProof {
                reason: "pause_seq must be non-zero".into(),
            });
        }
        if pid != identity.pid {
            return Err(SwapProofFailure::GuestPidMismatch {
                expected_pid: identity.pid,
                actual_pid: pid,
            });
        }
        let evidence = parse_guest_smaps_swap(smaps_text, mem_size).map_err(|error| {
            SwapProofFailure::MalformedEvidence {
                source: SwapProofSource::GuestSmaps,
                reason: error.to_string(),
            }
        })?;
        let vmas = u64::try_from(evidence.vmas).map_err(|_| SwapProofFailure::InvalidProof {
            reason: "guest_mem VMA count overflows u64".into(),
        })?;
        let proof = Self {
            source: SwapProofSource::GuestSmaps,
            identity,
            pause_seq,
            observed_at_ns,
            used_kib: evidence.swap_kib,
            vmas: Some(vmas),
        };
        proof.validate()?;
        Ok(proof)
    }

    pub fn validate(&self) -> Result<(), SwapProofFailure> {
        validate_fc_identity(&self.identity)?;
        if self.pause_seq == 0 {
            return Err(SwapProofFailure::InvalidProof {
                reason: "pause_seq must be non-zero".into(),
            });
        }
        if self.used_kib != ROOT_SWAP_PROOF_FLOOR_KIB {
            return Err(SwapProofFailure::NotClean {
                source: self.source,
                used_kib: self.used_kib,
            });
        }
        match (self.source, self.vmas) {
            (SwapProofSource::GlobalMeminfo, None) => Ok(()),
            (SwapProofSource::GlobalMeminfo, Some(_)) => Err(SwapProofFailure::InvalidProof {
                reason: "global_meminfo proof must not carry vmas".into(),
            }),
            (SwapProofSource::GuestSmaps, Some(vmas)) if vmas > 0 => Ok(()),
            (SwapProofSource::GuestSmaps, Some(_)) => Err(SwapProofFailure::InvalidProof {
                reason: "guest_smaps proof vmas must be non-zero".into(),
            }),
            (SwapProofSource::GuestSmaps, None) => Err(SwapProofFailure::InvalidProof {
                reason: "guest_smaps proof requires vmas".into(),
            }),
        }
    }

    pub fn is_valid_clean(&self) -> bool {
        self.validate().is_ok()
    }

    pub fn to_grammar_line(&self) -> String {
        let source = match self.source {
            SwapProofSource::GlobalMeminfo => "global_meminfo",
            SwapProofSource::GuestSmaps => "guest_smaps",
        };
        let vmas = self
            .vmas
            .map_or_else(|| "none".to_string(), |value| value.to_string());
        format!(
            "{SWAP_CLEAN_PROOF_GRAMMAR_VERSION} source={source} pid={} start_time_ticks={} pause_seq={} observed_at_ns={} used_kib={} vmas={vmas}",
            self.identity.pid,
            self.identity.start_time_ticks,
            self.pause_seq,
            self.observed_at_ns,
            self.used_kib
        )
    }

    pub fn parse_grammar_line(input: &str) -> Result<Self, SwapProofFailure> {
        let line = input.strip_suffix('\n').unwrap_or(input);
        if line.is_empty() {
            return Err(malformed_grammar("empty line"));
        }
        if line.contains(['\r', '\n'])
            || line.contains("  ")
            || line.contains('\t')
            || line.trim() != line
        {
            return Err(malformed_grammar(
                "grammar line must be one space-separated line without extra whitespace",
            ));
        }
        let tokens: Vec<&str> = line.split(' ').collect();
        if tokens.len() != 8 {
            return Err(malformed_grammar(format!(
                "expected 8 tokens, got {}",
                tokens.len()
            )));
        }
        if tokens[0] != SWAP_CLEAN_PROOF_GRAMMAR_VERSION {
            return Err(malformed_grammar(format!(
                "unsupported grammar version {:?}",
                tokens[0]
            )));
        }
        let source = match parse_grammar_field(tokens[1], "source")? {
            "global_meminfo" => SwapProofSource::GlobalMeminfo,
            "guest_smaps" => SwapProofSource::GuestSmaps,
            other => {
                return Err(malformed_grammar(format!("unknown source {other:?}")));
            }
        };
        let pid_u64 = parse_grammar_u64(parse_grammar_field(tokens[2], "pid")?, "pid")?;
        let pid =
            u32::try_from(pid_u64).map_err(|_| malformed_grammar("pid value does not fit u32"))?;
        let start_time_ticks = parse_grammar_u64(
            parse_grammar_field(tokens[3], "start_time_ticks")?,
            "start_time_ticks",
        )?;
        let pause_seq =
            parse_grammar_u64(parse_grammar_field(tokens[4], "pause_seq")?, "pause_seq")?;
        let observed_at_ns = parse_grammar_u64(
            parse_grammar_field(tokens[5], "observed_at_ns")?,
            "observed_at_ns",
        )?;
        let used_kib = parse_grammar_u64(parse_grammar_field(tokens[6], "used_kib")?, "used_kib")?;
        let vmas = match parse_grammar_field(tokens[7], "vmas")? {
            "none" => None,
            value => Some(parse_grammar_u64(value, "vmas")?),
        };
        let proof = Self {
            source,
            identity: FcProcessIdentity {
                pid,
                start_time_ticks,
            },
            pause_seq,
            observed_at_ns,
            used_kib,
            vmas,
        };
        proof.validate()?;
        Ok(proof)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PauseContext {
    pub identity: FcProcessIdentity,
    pub pause_seq: u64,
    pub paused_at_ns: u64,
    pub resumed_at_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureWindow {
    pub started_ns: u64,
    pub finished_ns: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootProofInterval {
    pub source: SwapProofSource,
    pub identity: FcProcessIdentity,
    pub pause_seq: u64,
    pub started_ns: u64,
    pub finished_ns: u64,
    pub capture_started_ns: u64,
    pub capture_finished_ns: u64,
}

impl RootProofInterval {
    pub fn brackets_capture(&self) -> bool {
        self.started_ns <= self.capture_started_ns && self.capture_finished_ns <= self.finished_ns
    }

    /// Absent-slot zeroing is sound only for capture instants inside the
    /// verified pre+post proof interval.
    pub fn permits_absent_zero_at(&self, at_ns: u64) -> bool {
        self.brackets_capture()
            && self.capture_started_ns <= at_ns
            && at_ns <= self.capture_finished_ns
    }
}

fn validate_pause(pause: &PauseContext) -> Result<(), SwapProofFailure> {
    validate_fc_identity(&pause.identity)?;
    if pause.pause_seq == 0 {
        return Err(SwapProofFailure::InvalidProof {
            reason: "pause_seq must be non-zero".into(),
        });
    }
    if let Some(resumed_at_ns) = pause.resumed_at_ns {
        if resumed_at_ns < pause.paused_at_ns {
            return Err(SwapProofFailure::InvalidProof {
                reason: "resumed_at_ns precedes paused_at_ns".into(),
            });
        }
    }
    Ok(())
}

fn check_proof_identity(
    proof: &SwapCleanProof,
    pause: &PauseContext,
    phase: RootProofPhase,
) -> Result<(), SwapProofFailure> {
    if proof.identity.pid != pause.identity.pid {
        return Err(SwapProofFailure::PidMismatch {
            phase,
            expected: pause.identity.pid,
            actual: proof.identity.pid,
        });
    }
    if proof.identity.start_time_ticks != pause.identity.start_time_ticks {
        return Err(SwapProofFailure::StartTimeMismatch {
            phase,
            expected: pause.identity.start_time_ticks,
            actual: proof.identity.start_time_ticks,
        });
    }
    if proof.pause_seq != pause.pause_seq {
        return Err(SwapProofFailure::PauseSeqMismatch {
            phase,
            expected: pause.pause_seq,
            actual: proof.pause_seq,
        });
    }
    Ok(())
}

/// Verify a pre-capture and post-capture swap-clean proof in one paused FC
/// identity/pause epoch, bracketing the capture window.
pub fn verify_root_swap_proofs(
    pre: &SwapCleanProof,
    post: &SwapCleanProof,
    capture: CaptureWindow,
    pause: &PauseContext,
) -> Result<RootProofInterval, SwapProofFailure> {
    if capture.started_ns > capture.finished_ns {
        return Err(SwapProofFailure::InvalidCaptureWindow {
            started_ns: capture.started_ns,
            finished_ns: capture.finished_ns,
        });
    }
    validate_pause(pause)?;
    pre.validate()?;
    post.validate()?;
    if pause.resumed_at_ns.is_some() {
        return Err(SwapProofFailure::ResumedBeforeVerification);
    }
    if pre.source != post.source {
        return Err(SwapProofFailure::SourceMismatch {
            pre: pre.source,
            post: post.source,
        });
    }
    check_proof_identity(pre, pause, RootProofPhase::PreCapture)?;
    check_proof_identity(post, pause, RootProofPhase::PostCapture)?;
    for (phase, proof) in [
        (RootProofPhase::PreCapture, pre),
        (RootProofPhase::PostCapture, post),
    ] {
        if proof.observed_at_ns < pause.paused_at_ns {
            return Err(SwapProofFailure::ProofBeforePause {
                phase,
                observed_at_ns: proof.observed_at_ns,
                paused_at_ns: pause.paused_at_ns,
            });
        }
    }
    if pre.observed_at_ns > capture.started_ns {
        return Err(SwapProofFailure::ProofNotBeforeCapture {
            observed_at_ns: pre.observed_at_ns,
            capture_started_ns: capture.started_ns,
        });
    }
    if post.observed_at_ns < capture.finished_ns {
        return Err(SwapProofFailure::ProofNotAfterCapture {
            observed_at_ns: post.observed_at_ns,
            capture_finished_ns: capture.finished_ns,
        });
    }
    let pre_age = capture.started_ns - pre.observed_at_ns;
    if pre_age > ROOT_SWAP_PROOF_MAX_AGE_NS {
        return Err(SwapProofFailure::StaleProof {
            phase: RootProofPhase::PreCapture,
            age_ns: pre_age,
            max_age_ns: ROOT_SWAP_PROOF_MAX_AGE_NS,
        });
    }
    let post_age = post.observed_at_ns - capture.finished_ns;
    if post_age > ROOT_SWAP_PROOF_MAX_AGE_NS {
        return Err(SwapProofFailure::StaleProof {
            phase: RootProofPhase::PostCapture,
            age_ns: post_age,
            max_age_ns: ROOT_SWAP_PROOF_MAX_AGE_NS,
        });
    }
    Ok(RootProofInterval {
        source: pre.source,
        identity: pause.identity,
        pause_seq: pause.pause_seq,
        started_ns: pre.observed_at_ns,
        finished_ns: post.observed_at_ns,
        capture_started_ns: capture.started_ns,
        capture_finished_ns: capture.finished_ns,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeFence {
    NotNeeded,
    BestEffort,
    RetainSameCaptureBlocked,
    StopRestoreRequired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RootGuardVerdict {
    Verified {
        interval: RootProofInterval,
        dirty_baseline_settle_allowed: bool,
        resume_allowed: bool,
        land_allowed: bool,
        publish_allowed: bool,
    },
    Rejected {
        failure: SwapProofFailure,
        capture_discarded: bool,
        root_manifest_allowed: bool,
        land_allowed: bool,
        publish_allowed: bool,
        resume_fence: ResumeFence,
        resume_allowed: bool,
        root_retry_required: bool,
    },
}

/// Pure root guard decision over optional pre/post proofs. Any rejection
/// discards the capture, forbids root manifest/land/publish, and requires a
/// root retry; before the dirty fetch is issued a best-effort resume fence
/// applies, while a dirty fetch already issued forces stop/restore.
pub fn evaluate_root_guard(
    pre: Option<&SwapCleanProof>,
    post: Option<&SwapCleanProof>,
    capture: CaptureWindow,
    pause: &PauseContext,
    dirty_fetch_issued: bool,
) -> RootGuardVerdict {
    let failure = match (pre, post) {
        (None, _) => SwapProofFailure::MissingProof {
            phase: RootProofPhase::PreCapture,
        },
        (Some(_), None) => SwapProofFailure::MissingProof {
            phase: RootProofPhase::PostCapture,
        },
        (Some(pre), Some(post)) => match verify_root_swap_proofs(pre, post, capture, pause) {
            Ok(interval) => {
                return RootGuardVerdict::Verified {
                    interval,
                    dirty_baseline_settle_allowed: true,
                    resume_allowed: true,
                    land_allowed: true,
                    publish_allowed: true,
                };
            }
            Err(failure) => failure,
        },
    };
    let (resume_fence, resume_allowed) = if dirty_fetch_issued {
        (ResumeFence::StopRestoreRequired, false)
    } else {
        (ResumeFence::BestEffort, true)
    };
    RootGuardVerdict::Rejected {
        failure,
        capture_discarded: true,
        root_manifest_allowed: false,
        land_allowed: false,
        publish_allowed: false,
        resume_fence,
        resume_allowed,
        root_retry_required: true,
    }
}

// ---------------------------------------------------------------------------
// Operations, state, receipts, and structured errors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Create,
    Start,
    Status,
    Checkpoint,
    Land,
    Rollback,
    Restore,
    Fork,
    Stop,
    Kill,
    Recover,
    GuestRun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxState {
    Created,
    Preparing,
    Running,
    Checkpointing,
    CapturedPending,
    CapturedLanded,
    Restoring,
    Forking,
    Stopping,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeMode {
    Inplace,
    Restore,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxHandle {
    pub sandbox_id: SandboxId,
    pub generation: u64,
}

impl SandboxHandle {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.generation == 0 {
            return Err(RuntimeError::InvalidRequest {
                reason: "sandbox generation must be non-zero".into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRef {
    pub commit: Hash,
    pub manifest: Option<Hash>,
    pub generation: u64,
}

impl CheckpointRef {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.commit.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "checkpoint commit must be non-zero".into(),
            });
        }
        if self.manifest == Some(Hash([0; 32])) {
            return Err(RuntimeError::InvalidRequest {
                reason: "checkpoint manifest must be non-zero when present".into(),
            });
        }
        if self.generation == 0 {
            return Err(RuntimeError::InvalidRequest {
                reason: "checkpoint generation must be non-zero".into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedArtifactRef {
    pub operation_id: OperationId,
    pub manifest: Hash,
    pub manifest_depth: u32,
}

impl CapturedArtifactRef {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.manifest.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "captured manifest hash must be non-zero".into(),
            });
        }
        if self.manifest_depth > MAX_PARENT_CHAIN_DEPTH {
            return Err(RuntimeError::InvalidRequest {
                reason: format!(
                    "captured manifest depth {} exceeds {MAX_PARENT_CHAIN_DEPTH}",
                    self.manifest_depth
                ),
            });
        }
        Ok(())
    }
}

/// Manifest shape of a persisted pending capture (the contract-level mirror
/// of the capture module's manifest shape so retries can rebuild the
/// validation expectation without the in-memory capture child).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingManifestShape {
    RootDense,
    DiffDenseFlatten,
    DiffSparse { parent: Hash },
}

/// Guest quiesce protocol used when the pending capture was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingQuiesceKind {
    Drain,
    ParkedGo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingQuiesce {
    pub kind: PendingQuiesceKind,
    pub seq: u64,
}

/// Rebuildable persisted record of an in-flight/partially-completed live
/// deferred checkpoint. It caches the operation id, prepared tree,
/// expected-old head, captured artifact, manifest expectation inputs and VM
/// pause/resume/release state atomically so a retry or runtime restart can
/// reconcile against CAS truth without fabricating a publication. CAS
/// refs/commits and the landed manifest remain the committed truth.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingCheckpointRecord {
    pub operation_id: OperationId,
    pub is_root: bool,
    pub tree: Hash,
    pub expected_old: Option<Hash>,
    pub manifest: Hash,
    pub manifest_depth: u32,
    pub shape: PendingManifestShape,
    pub mem_size: u64,
    pub tail_hash: Hash,
    pub vmstate: PathBuf,
    pub store: PathBuf,
    pub dirty_parent: Option<Hash>,
    pub dirty_fetch: FetchState,
    pub state: PendingState,
    /// Conservative generation release fence: true while the VM has not
    /// completed the required checked resume + bounded guest release
    /// (DRAIN GO/GO_ACK when the capture used a drained guest). Cleared only
    /// after that complete fence.
    pub vm_paused: bool,
    pub resumed_at_ns: Option<u64>,
    /// True when a retained-capture resume gate blocked subsequent
    /// checkpoint boundaries for this generation.
    pub blocked_subsequent_boundaries: bool,
    /// True while the owning runtime still holds the deferred capture child
    /// (process-local; false after a restart).
    pub capture_retained: bool,
    /// Quiesce protocol/sequence that parked or drained the guest when the
    /// capture was taken; needed by same-id land retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiesce: Option<PendingQuiesce>,
    /// True after the checked VM resume completed (persisted separately from
    /// guest release so a resumed VM with an unacknowledged GO is visible).
    #[serde(default)]
    pub vm_resumed: bool,
    /// True once the Runtime has no remaining guest-release duty: a DRAIN
    /// guest acknowledged GO, or a parked ATVERB guest needs no Runtime GO.
    #[serde(default)]
    pub guest_released: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl PendingCheckpointRecord {
    pub fn artifact_ref(&self) -> CapturedArtifactRef {
        CapturedArtifactRef {
            operation_id: self.operation_id.clone(),
            manifest: self.manifest,
            manifest_depth: self.manifest_depth,
        }
    }

    pub fn to_pending_capture(&self) -> PendingCapture {
        PendingCapture {
            operation_id: self.operation_id.clone(),
            state: self.state,
            dirty_fetch: self.dirty_fetch,
            captured: Some(self.artifact_ref()),
            dirty_parent: self.dirty_parent,
        }
    }

    pub fn validate(&self) -> Result<(), RuntimeError> {
        self.artifact_ref().validate()?;
        if self.tree.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "pending checkpoint tree must be non-zero".into(),
            });
        }
        if self.expected_old == Some(Hash([0; 32])) {
            return Err(RuntimeError::InvalidRequest {
                reason: "pending checkpoint expected_old must be non-zero when present".into(),
            });
        }
        if self.mem_size == 0 || !self.mem_size.is_multiple_of(4096) {
            return Err(RuntimeError::InvalidRequest {
                reason: format!(
                    "pending checkpoint mem_size {} is not a non-zero page multiple",
                    self.mem_size
                ),
            });
        }
        if self.tail_hash.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "pending checkpoint tail hash must be non-zero".into(),
            });
        }
        if self.vmstate.as_os_str().is_empty() || self.store.as_os_str().is_empty() {
            return Err(RuntimeError::InvalidRequest {
                reason: "pending checkpoint vmstate and store paths must be non-empty".into(),
            });
        }
        if let Some(quiesce) = &self.quiesce {
            if quiesce.seq == 0 {
                return Err(RuntimeError::InvalidRequest {
                    reason: "pending checkpoint quiesce seq must be non-zero".into(),
                });
            }
        }
        match &self.shape {
            PendingManifestShape::RootDense | PendingManifestShape::DiffDenseFlatten => {
                if self.manifest_depth != 0 {
                    return Err(RuntimeError::InvalidRequest {
                        reason: "dense pending manifest requires depth 0".into(),
                    });
                }
            }
            PendingManifestShape::DiffSparse { parent } => {
                if parent.is_zero() {
                    return Err(RuntimeError::InvalidRequest {
                        reason: "sparse pending manifest parent must be non-zero".into(),
                    });
                }
                if self.manifest_depth == 0 || self.manifest_depth > MAX_PARENT_CHAIN_DEPTH {
                    return Err(RuntimeError::InvalidRequest {
                        reason: format!(
                            "sparse pending manifest depth {} is outside 1..={MAX_PARENT_CHAIN_DEPTH}",
                            self.manifest_depth
                        ),
                    });
                }
            }
        }
        if self.is_root && !matches!(self.shape, PendingManifestShape::RootDense) {
            return Err(RuntimeError::InvalidRequest {
                reason: "root pending capture requires the dense root shape".into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OperationBody {
    Create {
        config: Box<RuntimeConfigV1>,
    },
    Start,
    Status,
    Checkpoint,
    Land {
        artifact: CapturedArtifactRef,
    },
    /// Explicit boundary force-land of the same pending captured artifact.
    ForceLand {
        artifact: CapturedArtifactRef,
    },
    Rollback {
        target: CheckpointRef,
        mode: ResumeMode,
    },
    GuestRollback {
        target: CheckpointRef,
        seq: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_step: Option<u64>,
    },
    Restore {
        target: CheckpointRef,
    },
    Fork {
        parent: CheckpointRef,
        children: Vec<SandboxHandle>,
    },
    Stop,
    Kill,
    Recover,
    GuestRun {
        options: Box<sandbox_runtime_guest::GuestRunOptions>,
    },
}

impl OperationBody {
    pub fn kind(&self) -> OperationKind {
        match self {
            OperationBody::Create { .. } => OperationKind::Create,
            OperationBody::Start => OperationKind::Start,
            OperationBody::Status => OperationKind::Status,
            OperationBody::Checkpoint => OperationKind::Checkpoint,
            OperationBody::Land { .. } | OperationBody::ForceLand { .. } => OperationKind::Land,
            OperationBody::Rollback { .. } | OperationBody::GuestRollback { .. } => {
                OperationKind::Rollback
            }
            OperationBody::Restore { .. } => OperationKind::Restore,
            OperationBody::Fork { .. } => OperationKind::Fork,
            OperationBody::Stop => OperationKind::Stop,
            OperationBody::Kill => OperationKind::Kill,
            OperationBody::Recover => OperationKind::Recover,
            OperationBody::GuestRun { .. } => OperationKind::GuestRun,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRequest {
    pub protocol_version: u32,
    pub op_id: OperationId,
    pub sandbox: SandboxHandle,
    pub body: OperationBody,
}

fn validate_checkpoint_ref(target: &CheckpointRef) -> Result<(), RuntimeError> {
    target.validate()
}

fn validate_operation_body(body: &OperationBody) -> Result<(), RuntimeError> {
    match body {
        OperationBody::Create { config } => {
            config
                .validate()
                .map_err(|error| RuntimeError::InvalidRequest {
                    reason: error.to_string(),
                })
        }
        OperationBody::Land { artifact } | OperationBody::ForceLand { artifact } => {
            artifact.validate()
        }
        OperationBody::Rollback { target, .. } | OperationBody::Restore { target } => {
            validate_checkpoint_ref(target)
        }
        OperationBody::GuestRollback { target, seq, .. } => {
            validate_checkpoint_ref(target)?;
            if *seq == 0 {
                return Err(RuntimeError::InvalidRequest {
                    reason: "guest rollback seq must be non-zero".into(),
                });
            }
            Ok(())
        }
        OperationBody::GuestRun { options } => options.validate(),
        OperationBody::Fork { parent, children } => {
            validate_checkpoint_ref(parent)?;
            if children.is_empty() {
                return Err(RuntimeError::InvalidRequest {
                    reason: "fork requires at least one child handle".into(),
                });
            }
            for child in children {
                child.validate()?;
            }
            Ok(())
        }
        OperationBody::Start
        | OperationBody::Status
        | OperationBody::Checkpoint
        | OperationBody::Stop
        | OperationBody::Kill
        | OperationBody::Recover => Ok(()),
    }
}

impl RuntimeRequest {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.protocol_version != RUNTIME_PROTOCOL_VERSION {
            return Err(RuntimeError::InvalidRequest {
                reason: format!(
                    "unsupported protocol_version {}, expected {RUNTIME_PROTOCOL_VERSION}",
                    self.protocol_version
                ),
            });
        }
        self.sandbox.validate()?;
        validate_operation_body(&self.body)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingState {
    Captured,
    Landed,
    Invalidated,
    Lost,
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchState {
    NotIssued,
    Issued,
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingCapture {
    pub operation_id: OperationId,
    pub state: PendingState,
    pub dirty_fetch: FetchState,
    pub captured: Option<CapturedArtifactRef>,
    pub dirty_parent: Option<Hash>,
}

impl PendingCapture {
    pub fn artifact_retryable(&self) -> bool {
        let Some(artifact) = &self.captured else {
            return false;
        };
        if !matches!(
            self.state,
            PendingState::Captured | PendingState::Landed | PendingState::Uncertain
        ) {
            return false;
        }
        if artifact.operation_id != self.operation_id {
            return false;
        }
        artifact.manifest_depth <= MAX_PARENT_CHAIN_DEPTH
    }

    pub fn retained_capture(&self) -> Option<&CapturedArtifactRef> {
        if self.artifact_retryable() {
            self.captured.as_ref()
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PendingAction {
    RetrySameArtifact {
        operation_id: OperationId,
        artifact: CapturedArtifactRef,
    },
    StopRestoreLastPublished {
        target: CheckpointRef,
    },
    StopNewSwapSafeRoot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingResolution {
    pub allowed_actions: Vec<PendingAction>,
    pub invalidate_and_continue_allowed: bool,
    pub resume_from_old_parent_allowed: bool,
}

pub fn pending_resolution(
    pending: &PendingCapture,
    last_published: Option<&CheckpointRef>,
) -> PendingResolution {
    let mut allowed_actions = Vec::new();
    if let Some(artifact) = pending.retained_capture() {
        allowed_actions.push(PendingAction::RetrySameArtifact {
            operation_id: pending.operation_id.clone(),
            artifact: artifact.clone(),
        });
    }
    if let Some(target) = last_published {
        allowed_actions.push(PendingAction::StopRestoreLastPublished {
            target: target.clone(),
        });
    }
    allowed_actions.push(PendingAction::StopNewSwapSafeRoot);
    PendingResolution {
        allowed_actions,
        invalidate_and_continue_allowed: false,
        resume_from_old_parent_allowed: false,
    }
}

/// Recorded receipt for a completed mutating request. Multiple entries may
/// share an operation id across staged continuation (pending `Checkpoint` ->
/// same-id `Land` -> publish), while unrelated reused ids remain conflicts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedOperation {
    pub request: RuntimeRequest,
    pub receipt: Receipt,
}

pub struct OperationContext<'a> {
    pub state: SandboxState,
    pub capture_mode: CaptureMode,
    pub pending: Option<&'a PendingCapture>,
    pub committed_checkpoints: &'a [CheckpointRef],
    pub recorded_operations: &'a [RecordedOperation],
    pub busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateTransition {
    pub kind: OperationKind,
    pub from: SandboxState,
    pub to: SandboxState,
    pub mutates: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum OperationPlan {
    Apply(StateTransition),
    Replay {
        op_id: OperationId,
        receipt: Box<Receipt>,
    },
}

fn invalid_state(state: SandboxState, operation: OperationKind, reason: &str) -> RuntimeError {
    RuntimeError::InvalidState {
        state,
        operation,
        reason: reason.to_string(),
    }
}

fn require_committed(
    ctx: &OperationContext<'_>,
    target: &CheckpointRef,
    kind: OperationKind,
) -> Result<(), RuntimeError> {
    target.validate()?;
    if !ctx
        .committed_checkpoints
        .iter()
        .any(|candidate| candidate.commit == target.commit && candidate.manifest == target.manifest)
    {
        return Err(invalid_state(
            ctx.state,
            kind,
            "target checkpoint is not committed in CAS",
        ));
    }
    Ok(())
}

fn recorded_land_continuation_matches(
    recorded: &RecordedOperation,
    request: &RuntimeRequest,
    artifact: &CapturedArtifactRef,
) -> bool {
    if recorded.request.op_id != request.op_id
        || recorded.request.sandbox != request.sandbox
        || recorded.request.protocol_version != request.protocol_version
        || artifact.operation_id != request.op_id
    {
        return false;
    }
    match (&recorded.request.body, &recorded.receipt) {
        (OperationBody::Checkpoint, Receipt::Checkpoint(receipt)) => {
            receipt.op_id == request.op_id
                && receipt.sandbox == request.sandbox
                && receipt.state == SandboxState::CapturedPending
                && receipt.commit.is_none()
                && !receipt.lineage_advanced
                && receipt.watermark != CheckpointWatermark::Published
                && receipt.manifest == Some(artifact.manifest)
                && receipt.manifest_depth == Some(artifact.manifest_depth)
        }
        (
            OperationBody::Land {
                artifact: recorded_artifact,
            }
            | OperationBody::ForceLand {
                artifact: recorded_artifact,
            },
            Receipt::Land(receipt),
        ) => {
            recorded_artifact == artifact
                && receipt.op_id == request.op_id
                && receipt.sandbox == request.sandbox
                && receipt.state == SandboxState::CapturedPending
                && receipt.captured_manifest == artifact.manifest
                && receipt.landed_manifest == artifact.manifest
                && receipt.manifest_depth == artifact.manifest_depth
                && receipt.watermark == CheckpointWatermark::Landed
        }
        _ => false,
    }
}

fn recorded_publish_entry_matches(
    recorded: &RecordedOperation,
    artifact: &CapturedArtifactRef,
    sandbox: &SandboxHandle,
    protocol_version: u32,
) -> bool {
    if recorded.request.op_id != artifact.operation_id
        || recorded.request.sandbox != *sandbox
        || recorded.request.protocol_version != protocol_version
    {
        return false;
    }
    match (&recorded.request.body, &recorded.receipt) {
        (OperationBody::Checkpoint, Receipt::Checkpoint(receipt)) => {
            receipt.op_id == artifact.operation_id
                && receipt.sandbox == *sandbox
                && receipt.manifest == Some(artifact.manifest)
                && receipt.manifest_depth == Some(artifact.manifest_depth)
                && match receipt.commit {
                    Some(_) => {
                        receipt.state == SandboxState::CapturedLanded
                            && receipt.watermark == CheckpointWatermark::Published
                    }
                    None => {
                        receipt.state == SandboxState::CapturedPending
                            && !receipt.lineage_advanced
                            && receipt.watermark != CheckpointWatermark::Published
                    }
                }
        }
        (
            OperationBody::Land {
                artifact: recorded_artifact,
            }
            | OperationBody::ForceLand {
                artifact: recorded_artifact,
            },
            Receipt::Land(receipt),
        ) if recorded_artifact == artifact => {
            receipt.op_id == artifact.operation_id
                && receipt.sandbox == *sandbox
                && receipt.state == SandboxState::CapturedPending
                && receipt.captured_manifest == artifact.manifest
                && receipt.landed_manifest == artifact.manifest
                && receipt.manifest_depth == artifact.manifest_depth
                && receipt.watermark == CheckpointWatermark::Landed
        }
        _ => false,
    }
}

fn recorded_publish_history_matches(
    ctx: &OperationContext<'_>,
    artifact: &CapturedArtifactRef,
) -> bool {
    let mut same_id = ctx
        .recorded_operations
        .iter()
        .filter(|recorded| recorded.request.op_id == artifact.operation_id);
    let Some(first) = same_id.next() else {
        return true;
    };
    let sandbox = &first.request.sandbox;
    let protocol_version = first.request.protocol_version;
    recorded_publish_entry_matches(first, artifact, sandbox, protocol_version)
        && same_id.all(|recorded| {
            recorded_publish_entry_matches(recorded, artifact, sandbox, protocol_version)
        })
}

/// Pure operation/state constraint check. Mutating retries with the same
/// operation id and identical request replay the recorded receipt without
/// side effects; reusing an operation id with a different request is a
/// structured conflict, except for a fully consistent same-id staged `Land`
/// continuation of a recorded pending `Checkpoint`. Cross-state operations
/// are rejected; concurrent mutations return `Busy(state)`; `CapturedPending`
/// gates rollback/fork/next checkpoint and (when retryable) stop; an
/// invalidation/loss never permits continuing the same generation.
pub fn plan_operation(
    ctx: &OperationContext<'_>,
    request: &RuntimeRequest,
) -> Result<OperationPlan, RuntimeError> {
    request.validate()?;
    let kind = request.body.kind();
    if let Some(recorded) = ctx
        .recorded_operations
        .iter()
        .find(|recorded| recorded.request == *request)
    {
        return Ok(OperationPlan::Replay {
            op_id: request.op_id.clone(),
            receipt: Box::new(recorded.receipt.clone()),
        });
    }
    let same_id_records: Vec<&RecordedOperation> = ctx
        .recorded_operations
        .iter()
        .filter(|recorded| recorded.request.op_id == request.op_id)
        .collect();
    if !same_id_records.is_empty() {
        let staged_land_continuation = match &request.body {
            OperationBody::Land { artifact } | OperationBody::ForceLand { artifact } => {
                artifact.operation_id == request.op_id
                    && same_id_records.iter().all(|recorded| {
                        recorded_land_continuation_matches(recorded, request, artifact)
                    })
            }
            _ => false,
        };
        if !staged_land_continuation {
            return Err(RuntimeError::OperationIdConflict {
                op_id: request.op_id.clone(),
                reason: "operation id is already recorded for a different request body, sandbox, or protocol version".into(),
            });
        }
    }
    if kind == OperationKind::Status {
        return Ok(OperationPlan::Apply(StateTransition {
            kind,
            from: ctx.state,
            to: ctx.state,
            mutates: false,
        }));
    }
    if ctx.busy {
        return Err(RuntimeError::Busy { state: ctx.state });
    }
    if let Some(pending) = ctx.pending {
        match kind {
            OperationKind::Checkpoint | OperationKind::Fork => {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "CapturedPending must resolve by retrying the same captured manifest before rollback, fork, or the next checkpoint; invalidate-and-continue is forbidden",
                ));
            }
            OperationKind::Rollback
                if matches!(
                    &request.body,
                    OperationBody::Rollback {
                        mode: ResumeMode::Inplace,
                        ..
                    }
                ) =>
            {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "CapturedPending must resolve by retrying the same captured manifest before rollback, fork, or the next checkpoint; invalidate-and-continue is forbidden",
                ));
            }
            OperationKind::Stop if pending.artifact_retryable() => {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "CapturedPending must resolve by committing the same captured manifest before stop",
                ));
            }
            _ => {}
        }
    }
    let to = match (&request.body, ctx.state) {
        (OperationBody::Create { config }, SandboxState::Created) => {
            config
                .validate()
                .map_err(|error| RuntimeError::InvalidRequest {
                    reason: error.to_string(),
                })?;
            SandboxState::Preparing
        }
        (OperationBody::Start, SandboxState::Preparing) => SandboxState::Running,
        (OperationBody::Checkpoint, SandboxState::Running) => SandboxState::Checkpointing,
        (
            OperationBody::Land { artifact } | OperationBody::ForceLand { artifact },
            SandboxState::CapturedPending | SandboxState::Failed | SandboxState::Stopped,
        ) => {
            if ctx.capture_mode == CaptureMode::FsOnly {
                return Err(RuntimeError::NotImplemented {
                    feature: "memory land in fs_only v1 mode (live_deferred only)".into(),
                });
            }
            let Some(pending) = ctx.pending else {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "land requires a captured pending artifact",
                ));
            };
            if request.op_id != pending.operation_id {
                return Err(RuntimeError::OperationIdMismatch {
                    expected: pending.operation_id.clone(),
                    actual: request.op_id.clone(),
                });
            }
            if artifact.operation_id != request.op_id {
                return Err(RuntimeError::OperationIdMismatch {
                    expected: request.op_id.clone(),
                    actual: artifact.operation_id.clone(),
                });
            }
            let Some(retained) = pending.retained_capture() else {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "captured artifact is invalidated, lost, or missing; stop and restore last published checkpoint or new swap-safe root",
                ));
            };
            if retained != artifact {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "land must retry the same operation id and captured manifest",
                ));
            }
            // Landed-but-unpublished remains CapturedPending (or keeps
            // Stopped after a restart/Recover); only a CAS publish success
            // may enter CapturedLanded.
            if ctx.state == SandboxState::Stopped {
                SandboxState::Stopped
            } else {
                SandboxState::CapturedPending
            }
        }
        (OperationBody::GuestRollback { target, .. }, SandboxState::Running) => {
            require_committed(ctx, target, kind)?;
            SandboxState::Restoring
        }
        (OperationBody::Rollback { target, mode }, SandboxState::Running) => {
            if ctx.capture_mode == CaptureMode::FsOnly && *mode == ResumeMode::Restore {
                return Err(RuntimeError::NotImplemented {
                    feature: "rollback mode=restore in fs_only v1 mode (live_deferred only)".into(),
                });
            }
            require_committed(ctx, target, kind)?;
            if *mode == ResumeMode::Restore && target.manifest.is_none() {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "rollback mode=restore requires a landed memory manifest",
                ));
            }
            SandboxState::Restoring
        }
        (OperationBody::Rollback { .. } | OperationBody::GuestRollback { .. }, state) => {
            return Err(invalid_state(
                state,
                kind,
                "rollback requires Running state",
            ));
        }
        (
            OperationBody::Restore { target },
            SandboxState::Running
            | SandboxState::Stopped
            | SandboxState::Failed
            | SandboxState::CapturedPending,
        ) => {
            if ctx.capture_mode == CaptureMode::FsOnly {
                return Err(RuntimeError::NotImplemented {
                    feature: "restore in fs_only v1 mode (live_deferred only)".into(),
                });
            }
            require_committed(ctx, target, kind)?;
            if target.manifest.is_none() {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "restore target checkpoint has no landed memory manifest",
                ));
            }
            SandboxState::Restoring
        }
        (OperationBody::Restore { .. }, state) => {
            return Err(invalid_state(
                state,
                kind,
                "restore requires Running, Stopped, Failed, or CapturedPending state",
            ));
        }
        (OperationBody::Fork { parent, children }, SandboxState::Running) => {
            if ctx.capture_mode == CaptureMode::FsOnly {
                return Err(RuntimeError::NotImplemented {
                    feature: "fork in fs_only v1 mode (live_deferred only)".into(),
                });
            }
            require_committed(ctx, parent, kind)?;
            if parent.manifest.is_none() {
                return Err(invalid_state(
                    ctx.state,
                    kind,
                    "fork parent checkpoint has no landed memory manifest",
                ));
            }
            if children.is_empty() {
                return Err(RuntimeError::InvalidRequest {
                    reason: "fork requires at least one child handle".into(),
                });
            }
            for child in children {
                child.validate()?;
            }
            SandboxState::Forking
        }
        (OperationBody::Fork { .. }, state) => {
            return Err(invalid_state(state, kind, "fork requires Running state"));
        }
        (
            OperationBody::Stop,
            SandboxState::Preparing
            | SandboxState::Running
            | SandboxState::CapturedPending
            | SandboxState::CapturedLanded
            | SandboxState::Restoring
            | SandboxState::Forking
            | SandboxState::Failed,
        ) => SandboxState::Stopping,
        (OperationBody::Stop, state) => {
            return Err(invalid_state(
                state,
                kind,
                "stop is not valid in this state",
            ));
        }
        (
            OperationBody::Kill,
            SandboxState::Preparing
            | SandboxState::Running
            | SandboxState::Checkpointing
            | SandboxState::CapturedPending
            | SandboxState::CapturedLanded
            | SandboxState::Restoring
            | SandboxState::Forking
            | SandboxState::Failed
            | SandboxState::Stopping,
        ) => SandboxState::Stopping,
        (OperationBody::Kill, state) => {
            return Err(invalid_state(
                state,
                kind,
                "kill is not valid in this state",
            ));
        }
        (OperationBody::Recover, SandboxState::Failed | SandboxState::Stopped) => {
            SandboxState::Stopped
        }
        (OperationBody::Recover, state) => {
            return Err(invalid_state(
                state,
                kind,
                "recover requires Failed or Stopped state",
            ));
        }
        (OperationBody::Status | OperationBody::GuestRun { .. }, state) => state,
        (OperationBody::Create { .. }, state) => {
            return Err(invalid_state(state, kind, "create requires Created state"));
        }
        (OperationBody::Start, state) => {
            return Err(invalid_state(state, kind, "start requires Preparing state"));
        }
        (OperationBody::Checkpoint, state) => {
            return Err(invalid_state(
                state,
                kind,
                "checkpoint requires Running state",
            ));
        }
        (OperationBody::Land { .. } | OperationBody::ForceLand { .. }, state) => {
            return Err(invalid_state(
                state,
                kind,
                "land requires CapturedPending, Failed, or Stopped retaining a retryable pending capture",
            ));
        }
    };
    Ok(OperationPlan::Apply(StateTransition {
        kind,
        from: ctx.state,
        to,
        mutates: true,
    }))
}

/// Complete a landed-unpublished live capture only after CAS publication
/// succeeds on the exact captured artifact. Land alone never enters the
/// committed `CapturedLanded` state.
pub fn complete_publish(
    ctx: &OperationContext<'_>,
    pending: &PendingCapture,
    published: &PublishedCheckpoint,
) -> Result<StateTransition, RuntimeError> {
    if ctx.capture_mode == CaptureMode::FsOnly {
        return Err(RuntimeError::NotImplemented {
            feature: "memory publish in fs_only v1 mode (live_deferred only)".into(),
        });
    }
    if ctx.busy {
        return Err(RuntimeError::Busy { state: ctx.state });
    }
    if ctx.state != SandboxState::CapturedPending {
        return Err(invalid_state(
            ctx.state,
            OperationKind::Checkpoint,
            "publish requires CapturedPending state",
        ));
    }
    if pending.state != PendingState::Landed {
        return Err(invalid_state(
            ctx.state,
            OperationKind::Checkpoint,
            "publish requires the captured artifact to be landed first",
        ));
    }
    let Some(artifact) = pending.retained_capture() else {
        return Err(invalid_state(
            ctx.state,
            OperationKind::Checkpoint,
            "publish requires a retained landed capture artifact",
        ));
    };
    if !recorded_publish_history_matches(ctx, artifact) {
        return Err(RuntimeError::OperationIdConflict {
            op_id: pending.operation_id.clone(),
            reason: "recorded operation history for this operation id is not a matching Checkpoint/Land predecessor of the retained artifact".into(),
        });
    }
    if published.commit.is_zero() || published.tree.is_zero() {
        return Err(RuntimeError::InvalidRequest {
            reason: "published checkpoint commit and tree must be non-zero".into(),
        });
    }
    if published.manifest != Some(artifact.manifest)
        || published.runtime_snapshot_ref != Some(artifact.manifest)
    {
        return Err(RuntimeError::PublishConflict {
            expected_old: Some(artifact.manifest),
            current: published.runtime_snapshot_ref,
        });
    }
    if published.manifest_depth != Some(artifact.manifest_depth) {
        return Err(invalid_state(
            ctx.state,
            OperationKind::Checkpoint,
            "published CAS manifest depth does not match the landed capture depth",
        ));
    }
    if published.runtime_compat.is_none() {
        return Err(invalid_state(
            ctx.state,
            OperationKind::Checkpoint,
            "published live_deferred checkpoint requires runtime compat",
        ));
    }
    Ok(StateTransition {
        kind: OperationKind::Checkpoint,
        from: ctx.state,
        to: SandboxState::CapturedLanded,
        mutates: true,
    })
}

// ------------------------------ receipts -----------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointWatermark {
    Captured,
    Landed,
    Published,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CheckpointTimings {
    pub quiesce_us: u64,
    pub pause_us: u64,
    pub prepare_fs_us: u64,
    pub dirty_fetch_us: u64,
    pub prefault_us: u64,
    pub capture_us: u64,
    pub post_proof_us: u64,
    pub resume_us: u64,
    pub land_us: u64,
    pub publish_us: u64,
    pub fork_seed_us: u64,
    pub total_us: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RecoveryTimings {
    pub drain_us: u64,
    pub fs_us: u64,
    pub stop_us: u64,
    pub serve_us: u64,
    pub load_us: u64,
    pub resume_us: u64,
    pub fork_seed_us: u64,
    pub total_us: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LifecycleTimings {
    pub setup_us: u64,
    pub nydusd_spawn_us: u64,
    pub nydusd_ready_us: u64,
    pub pool_us: u64,
    pub fc_spawn_us: u64,
    pub fc_api_ready_us: u64,
    pub machine_config_us: u64,
    pub boot_source_us: u64,
    pub fs_attach_us: u64,
    pub instance_start_us: u64,
    pub guest_ready_us: u64,
    pub total_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleReceipt {
    pub op_id: OperationId,
    pub sandbox: SandboxHandle,
    pub operation: OperationKind,
    pub state: SandboxState,
    #[serde(default)]
    pub timings: LifecycleTimings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusReceipt {
    pub sandbox: SandboxHandle,
    pub state: SandboxState,
    pub capture_mode: CaptureMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_published: Option<CheckpointRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingCapture>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointReceipt {
    pub op_id: OperationId,
    pub sandbox: SandboxHandle,
    pub state: SandboxState,
    pub commit: Option<Hash>,
    pub tree_root: Hash,
    pub manifest: Option<Hash>,
    pub manifest_depth: Option<u32>,
    pub runtime_snapshot_ref: Option<Hash>,
    pub runtime_compat: Option<RuntimeCompat>,
    pub watermark: CheckpointWatermark,
    pub timings: CheckpointTimings,
    pub lineage_advanced: bool,
}

impl CheckpointReceipt {
    pub fn validate(&self, capture: CaptureMode) -> Result<(), RuntimeError> {
        self.sandbox.validate()?;
        if self.lineage_advanced && self.commit.is_none() {
            return Err(RuntimeError::InvalidRequest {
                reason: "lineage_advanced requires a published commit".into(),
            });
        }
        if self.commit.is_some() != (self.watermark == CheckpointWatermark::Published) {
            return Err(RuntimeError::InvalidRequest {
                reason: "watermark=published and commit presence must agree".into(),
            });
        }
        match self.state {
            SandboxState::CapturedPending => {
                if self.commit.is_some() || self.watermark == CheckpointWatermark::Published {
                    return Err(RuntimeError::InvalidRequest {
                        reason: "CapturedPending receipt is landed-unpublished and must not carry a published commit".into(),
                    });
                }
            }
            SandboxState::CapturedLanded => {
                if self.commit.is_none() || self.watermark != CheckpointWatermark::Published {
                    return Err(RuntimeError::InvalidRequest {
                        reason:
                            "CapturedLanded requires a published commit and watermark=published"
                                .into(),
                    });
                }
            }
            _ => {}
        }
        if let Some(depth) = self.manifest_depth {
            if depth > MAX_PARENT_CHAIN_DEPTH {
                return Err(RuntimeError::InvalidRequest {
                    reason: format!("manifest depth {depth} exceeds {MAX_PARENT_CHAIN_DEPTH}"),
                });
            }
        }
        if self.manifest_depth.is_some() != self.manifest.is_some() {
            return Err(RuntimeError::InvalidRequest {
                reason: "manifest and manifest_depth must be present together".into(),
            });
        }
        if let Some(snapshot_ref) = self.runtime_snapshot_ref {
            if self.manifest != Some(snapshot_ref) {
                return Err(RuntimeError::InvalidRequest {
                    reason: "runtime_snapshot_ref must equal the captured manifest".into(),
                });
            }
        }
        match capture {
            CaptureMode::FsOnly => {
                if self.manifest.is_some()
                    || self.manifest_depth.is_some()
                    || self.runtime_snapshot_ref.is_some()
                    || self.runtime_compat.is_some()
                {
                    return Err(RuntimeError::InvalidRequest {
                        reason: "fs_only receipts must not carry memory capture fields".into(),
                    });
                }
                if self.watermark != CheckpointWatermark::Published || self.commit.is_none() {
                    return Err(RuntimeError::InvalidRequest {
                        reason: "fs_only checkpoint receipts commit synchronously".into(),
                    });
                }
            }
            CaptureMode::LiveDeferred => {
                if self.manifest.is_none() || self.manifest_depth.is_none() {
                    return Err(RuntimeError::InvalidRequest {
                        reason: "live_deferred receipts require manifest and depth".into(),
                    });
                }
                if self.commit.is_some()
                    && (self.runtime_snapshot_ref.is_none() || self.runtime_compat.is_none())
                {
                    return Err(RuntimeError::InvalidRequest {
                        reason: "published live_deferred receipts require runtime snapshot ref and compat".into(),
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandReceipt {
    pub op_id: OperationId,
    pub sandbox: SandboxHandle,
    pub state: SandboxState,
    pub captured_manifest: Hash,
    pub landed_manifest: Hash,
    pub manifest_depth: u32,
    pub watermark: CheckpointWatermark,
}

impl LandReceipt {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        self.sandbox.validate()?;
        if self.captured_manifest != self.landed_manifest {
            return Err(RuntimeError::InvalidRequest {
                reason: "landed manifest must equal the captured manifest".into(),
            });
        }
        if self.manifest_depth > MAX_PARENT_CHAIN_DEPTH {
            return Err(RuntimeError::InvalidRequest {
                reason: format!(
                    "manifest depth {} exceeds {MAX_PARENT_CHAIN_DEPTH}",
                    self.manifest_depth
                ),
            });
        }
        if self.watermark != CheckpointWatermark::Landed {
            return Err(RuntimeError::InvalidRequest {
                reason: "land receipt watermark must be landed".into(),
            });
        }
        if self.state != SandboxState::CapturedPending {
            return Err(RuntimeError::InvalidRequest {
                reason:
                    "land receipt state must remain CapturedPending until CAS publication commits"
                        .into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackReceipt {
    pub op_id: OperationId,
    pub sandbox: SandboxHandle,
    pub state: SandboxState,
    pub target_commit: Hash,
    pub target_manifest: Option<Hash>,
    pub mode: ResumeMode,
    pub generation: u64,
    pub resume_token: ResumeToken,
    pub timings: RecoveryTimings,
}

impl RollbackReceipt {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        self.sandbox.validate()?;
        if self.target_commit.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "rollback target commit must be non-zero".into(),
            });
        }
        if self.generation == 0 {
            return Err(RuntimeError::InvalidRequest {
                reason: "rollback generation must be non-zero".into(),
            });
        }
        if self.target_manifest == Some(Hash([0; 32])) {
            return Err(RuntimeError::InvalidRequest {
                reason: "rollback target manifest must be non-zero".into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreReceipt {
    pub op_id: OperationId,
    pub sandbox: SandboxHandle,
    pub state: SandboxState,
    pub target_commit: Hash,
    pub target_manifest: Option<Hash>,
    pub mode: ResumeMode,
    pub generation: u64,
    pub resume_token: ResumeToken,
    pub timings: RecoveryTimings,
}

impl RestoreReceipt {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        self.sandbox.validate()?;
        if self.mode != ResumeMode::Restore {
            return Err(RuntimeError::InvalidRequest {
                reason: "restore receipt mode must be restore".into(),
            });
        }
        if self.target_commit.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "restore target commit must be non-zero".into(),
            });
        }
        if self.target_manifest.is_none() || self.target_manifest == Some(Hash([0; 32])) {
            return Err(RuntimeError::InvalidRequest {
                reason: "restore requires a non-zero target memory manifest".into(),
            });
        }
        if self.generation == 0 {
            return Err(RuntimeError::InvalidRequest {
                reason: "restore generation must be non-zero".into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChildForkOutcome {
    Loaded { resume_token: ResumeToken },
    Failed { error: Box<RuntimeError> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ForkChildTimings {
    pub vmstate_us: u64,
    pub fc_prepare_us: u64,
    pub config_us: u64,
    pub serve_us: u64,
    pub nydusd_us: u64,
    pub snapshot_load_us: u64,
    pub repin_us: u64,
    pub resume_us: u64,
    pub total_us: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ForkTimings {
    pub validate_us: u64,
    pub pins_us: u64,
    pub family_us: u64,
    pub stop_precreated_us: u64,
    pub load_us: u64,
    pub seed_wait_us: u64,
    pub seed_build_us: u64,
    pub total_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildForkResult {
    pub handle: SandboxHandle,
    pub outcome: ChildForkOutcome,
    pub load_us: u64,
    #[serde(default)]
    pub timings: ForkChildTimings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FamilyServeIdentity {
    pub serve_id: String,
    pub manifest: Hash,
}

impl FamilyServeIdentity {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.serve_id.is_empty() || self.manifest.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "family serve identity requires non-empty id and non-zero manifest".into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkReceipt {
    pub op_id: OperationId,
    pub sandbox: SandboxHandle,
    pub state: SandboxState,
    pub parent_checkpoint: CheckpointRef,
    pub children: Vec<ChildForkResult>,
    pub family_serve: Option<FamilyServeIdentity>,
    pub timings_us: u64,
    #[serde(default)]
    pub timings: ForkTimings,
}

impl ForkReceipt {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        self.sandbox.validate()?;
        self.parent_checkpoint.validate()?;
        if self.parent_checkpoint.manifest.is_none() {
            return Err(RuntimeError::InvalidRequest {
                reason: "fork parent checkpoint requires a landed memory manifest".into(),
            });
        }
        if self.children.is_empty() {
            return Err(RuntimeError::InvalidRequest {
                reason: "fork receipt requires at least one child result".into(),
            });
        }
        for child in &self.children {
            child.handle.validate()?;
        }
        if let Some(family) = &self.family_serve {
            family.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Receipt {
    Lifecycle(LifecycleReceipt),
    Status(StatusReceipt),
    Checkpoint(CheckpointReceipt),
    Land(LandReceipt),
    Rollback(RollbackReceipt),
    Restore(RestoreReceipt),
    Fork(ForkReceipt),
    Recovery(RecoveryReport),
    GuestRun(Box<sandbox_runtime_guest::GuestRunReceipt>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RuntimeResponse {
    Ok {
        op_id: OperationId,
        receipt: Box<Receipt>,
    },
    Error {
        op_id: OperationId,
        error: RuntimeError,
    },
}

// ------------------------------ errors -------------------------------------

/// Boolean wrapper that serializes as `true` and refuses `false`: the
/// `LandFailed { store_consistent: true }` contract shape is structural.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreConsistent;

impl Serialize for StoreConsistent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for StoreConsistent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = bool::deserialize(deserializer)?;
        if value {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(
                "land_failed store_consistent must be true",
            ))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupPolicy {
    NoStateChange,
    ConfirmLeaseRelease,
    BestEffortResumeFence,
    DiscardRootCaptureResumeFence,
    RetainPendingSameArtifactOrStopRestore,
    StopRestoreOrNewSwapSafeRoot,
    AbortRestoreKeepPublished,
    IsolateAndReapChild,
    FenceAndReport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupContext {
    pub dirty_fetch: FetchState,
    pub capture_retained: bool,
}

impl CleanupContext {
    pub fn pre_fetch() -> Self {
        Self {
            dirty_fetch: FetchState::NotIssued,
            capture_retained: false,
        }
    }

    pub fn post_fetch(capture_retained: bool) -> Self {
        Self {
            dirty_fetch: FetchState::Issued,
            capture_retained,
        }
    }

    pub fn post_fetch_uncertain(capture_retained: bool) -> Self {
        Self {
            dirty_fetch: FetchState::Uncertain,
            capture_retained,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuntimeError {
    Busy {
        state: SandboxState,
    },
    InvalidState {
        state: SandboxState,
        operation: OperationKind,
        reason: String,
    },
    WriterLeaseHeld {
        detail: String,
    },
    GuestQuiesceFailed {
        detail: String,
    },
    DirtyTrackingUnavailable {
        detail: String,
    },
    PrefaultUnsafe {
        detail: String,
    },
    SwapProofUnavailable {
        phase: RootProofPhase,
        failure: SwapProofFailure,
    },
    PostFetchUncertain {
        detail: String,
    },
    LandFailed {
        store_consistent: StoreConsistent,
    },
    PublishConflict {
        expected_old: Option<Hash>,
        current: Option<Hash>,
    },
    UffdRegistrationFailed {
        detail: String,
    },
    ChildExited {
        child: u64,
        status: i32,
    },
    Timeout {
        phase: String,
        timeout_ms: u64,
    },
    NotImplemented {
        feature: String,
    },
    InvalidRequest {
        reason: String,
    },
    OperationIdConflict {
        op_id: OperationId,
        reason: String,
    },
    OperationIdMismatch {
        expected: OperationId,
        actual: OperationId,
    },
}

impl RuntimeError {
    /// Errors never report partial publication as committed.
    pub fn committed(&self) -> bool {
        false
    }

    pub fn lineage_advanced(&self) -> bool {
        false
    }

    /// Cleanup policy depends on whether the dirty fetch-and-clear was
    /// issued and whether the same captured artifact is still retained.
    /// Before the fetch a best-effort resume fence is allowed; once issued,
    /// only retained-same-capture retry/blocked-resume or stop/restore/new
    /// swap-safe root are permitted.
    pub fn cleanup(&self, context: &CleanupContext) -> CleanupPolicy {
        fn post_fetch(context: &CleanupContext) -> CleanupPolicy {
            if context.capture_retained {
                CleanupPolicy::RetainPendingSameArtifactOrStopRestore
            } else {
                CleanupPolicy::StopRestoreOrNewSwapSafeRoot
            }
        }
        match self {
            RuntimeError::Busy { .. }
            | RuntimeError::InvalidState { .. }
            | RuntimeError::NotImplemented { .. }
            | RuntimeError::InvalidRequest { .. }
            | RuntimeError::OperationIdConflict { .. }
            | RuntimeError::OperationIdMismatch { .. } => CleanupPolicy::NoStateChange,
            RuntimeError::WriterLeaseHeld { .. } => CleanupPolicy::ConfirmLeaseRelease,
            RuntimeError::GuestQuiesceFailed { .. }
            | RuntimeError::DirtyTrackingUnavailable { .. }
            | RuntimeError::PrefaultUnsafe { .. } => {
                if context.dirty_fetch == FetchState::NotIssued {
                    CleanupPolicy::BestEffortResumeFence
                } else {
                    post_fetch(context)
                }
            }
            RuntimeError::SwapProofUnavailable { phase, .. } => match phase {
                RootProofPhase::PreCapture => {
                    if context.dirty_fetch == FetchState::NotIssued {
                        CleanupPolicy::BestEffortResumeFence
                    } else {
                        post_fetch(context)
                    }
                }
                RootProofPhase::PostCapture => {
                    if context.dirty_fetch == FetchState::NotIssued {
                        CleanupPolicy::DiscardRootCaptureResumeFence
                    } else {
                        CleanupPolicy::StopRestoreOrNewSwapSafeRoot
                    }
                }
            },
            RuntimeError::PostFetchUncertain { .. }
            | RuntimeError::LandFailed { .. }
            | RuntimeError::PublishConflict { .. } => post_fetch(context),
            RuntimeError::UffdRegistrationFailed { .. } => CleanupPolicy::AbortRestoreKeepPublished,
            RuntimeError::ChildExited { .. } => CleanupPolicy::IsolateAndReapChild,
            RuntimeError::Timeout { .. } => CleanupPolicy::FenceAndReport,
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for RuntimeError {}

// ---------------------------------------------------------------------------
// Post-fetch dirty failure matrix (pure, golden-fixture driven)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Quiesce,
    Pause,
    DeviceCapture,
    PrepareFilesystem,
    RootPreProof,
    DirtyFetch,
    Prefault,
    Capture,
    RootPostProof,
    Land,
    Publish,
    CrashUncertain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureScenario {
    pub name: String,
    pub capture: CaptureMode,
    pub is_root: bool,
    pub stage: FailureStage,
    pub dirty_fetch: FetchState,
    pub vm_paused: bool,
    pub captured_artifact: Option<CapturedArtifactRef>,
    #[serde(default)]
    pub capture_invalidated: bool,
    #[serde(default)]
    pub capture_lost: bool,
    #[serde(default = "default_true")]
    pub artifact_matches_operation: bool,
    pub last_published: Option<CheckpointRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    PreFetchResumable,
    RootGuardRejected,
    PostFetchPending,
    PostFetchUncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TruthAuthority {
    Cas,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureVerdict {
    pub class: FailureClass,
    pub dirty_update_consumed: bool,
    pub resume_fence: ResumeFence,
    pub resume_same_generation_allowed: bool,
    pub same_capture_retained: bool,
    pub subsequent_boundaries_blocked: bool,
    pub same_artifact_retry_allowed: bool,
    pub stop_restore_last_published_allowed: bool,
    pub stop_new_safe_root_allowed: bool,
    pub stop_or_restore_required: bool,
    pub root_retry_required: bool,
    pub root_manifest_emitted: bool,
    pub capture_discarded: bool,
    pub invalidate_and_continue_allowed: bool,
    pub next_parented_diff_from_old_parent_allowed: bool,
    pub lineage_advanced: bool,
    pub committed_truth: TruthAuthority,
}

impl FailureVerdict {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.invalidate_and_continue_allowed {
            return Err(RuntimeError::InvalidRequest {
                reason: "post-fetch contract must never permit invalidate-and-continue".into(),
            });
        }
        if self.committed_truth != TruthAuthority::Cas
            || self.lineage_advanced
            || self.root_manifest_emitted
        {
            return Err(RuntimeError::InvalidRequest {
                reason:
                    "failed checkpoint operations never advance CAS lineage or emit a root manifest"
                        .into(),
            });
        }
        if self.dirty_update_consumed {
            if self.next_parented_diff_from_old_parent_allowed {
                return Err(RuntimeError::InvalidRequest {
                    reason: "consumed dirty set forbids an N+1 parented Diff from the old parent"
                        .into(),
                });
            }
            if !self.subsequent_boundaries_blocked {
                return Err(RuntimeError::InvalidRequest {
                    reason: "post-fetch failures must block subsequent boundaries".into(),
                });
            }
            if self.same_artifact_retry_allowed && !self.same_capture_retained {
                return Err(RuntimeError::InvalidRequest {
                    reason: "same-artifact retry requires the retained same capture".into(),
                });
            }
        }
        if self.resume_same_generation_allowed
            && self.resume_fence == ResumeFence::StopRestoreRequired
        {
            return Err(RuntimeError::InvalidRequest {
                reason: "stop/restore fence cannot allow same-generation resume".into(),
            });
        }
        Ok(())
    }
}

/// Evaluate one cell of the Phase 0 post-fetch failure matrix.
pub fn evaluate_failure(scenario: &FailureScenario) -> FailureVerdict {
    let dirty_update_consumed =
        scenario.dirty_fetch != FetchState::NotIssued || scenario.stage == FailureStage::DirtyFetch;
    let root_guard_failure = matches!(
        scenario.stage,
        FailureStage::RootPreProof | FailureStage::RootPostProof
    );
    let root_post_proof_rejected = scenario.stage == FailureStage::RootPostProof;
    let artifact_usable = scenario.captured_artifact.is_some()
        && !scenario.capture_invalidated
        && !scenario.capture_lost
        && !root_post_proof_rejected
        && scenario.artifact_matches_operation;
    let same_capture_retained = dirty_update_consumed && artifact_usable;
    let same_artifact_retry_allowed = same_capture_retained;
    let capture_discarded =
        root_post_proof_rejected || scenario.capture_invalidated || scenario.capture_lost;
    let resume_same_generation_allowed = if dirty_update_consumed {
        scenario.vm_paused && same_capture_retained
    } else {
        scenario.vm_paused
    };
    let resume_fence = if dirty_update_consumed {
        if scenario.vm_paused {
            if same_capture_retained {
                ResumeFence::RetainSameCaptureBlocked
            } else {
                ResumeFence::StopRestoreRequired
            }
        } else if same_capture_retained {
            ResumeFence::NotNeeded
        } else {
            ResumeFence::StopRestoreRequired
        }
    } else if scenario.vm_paused {
        ResumeFence::BestEffort
    } else {
        ResumeFence::NotNeeded
    };
    let class = if root_guard_failure {
        FailureClass::RootGuardRejected
    } else if !dirty_update_consumed {
        FailureClass::PreFetchResumable
    } else if scenario.stage == FailureStage::CrashUncertain
        || scenario.dirty_fetch == FetchState::Uncertain
    {
        FailureClass::PostFetchUncertain
    } else {
        FailureClass::PostFetchPending
    };
    let verdict = FailureVerdict {
        class,
        dirty_update_consumed,
        resume_fence,
        resume_same_generation_allowed,
        same_capture_retained,
        subsequent_boundaries_blocked: dirty_update_consumed,
        same_artifact_retry_allowed,
        stop_restore_last_published_allowed: scenario.last_published.is_some(),
        stop_new_safe_root_allowed: true,
        stop_or_restore_required: dirty_update_consumed && !same_artifact_retry_allowed,
        root_retry_required: scenario.is_root && !dirty_update_consumed,
        root_manifest_emitted: false,
        capture_discarded,
        invalidate_and_continue_allowed: false,
        next_parented_diff_from_old_parent_allowed: !dirty_update_consumed && !scenario.is_root,
        lineage_advanced: false,
        committed_truth: TruthAuthority::Cas,
    };
    debug_assert!(verdict.validate().is_ok());
    verdict
}

// ---------------------------------------------------------------------------
// CAS truth recovery reconciliation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedCheckpoint {
    pub commit: Hash,
    pub tree: Hash,
    pub manifest: Option<Hash>,
    pub manifest_depth: Option<u32>,
    pub runtime_snapshot_ref: Option<Hash>,
    pub runtime_compat: Option<RuntimeCompat>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CasTruth {
    pub branch: String,
    pub head: Option<Hash>,
    pub published: Vec<PublishedCheckpoint>,
    pub durable_manifests: Vec<Hash>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCacheState {
    pub sandbox: SandboxHandle,
    pub cached_head: Option<Hash>,
    pub cached_checkpoints: Vec<PublishedCheckpoint>,
    pub cached_receipt: Option<CheckpointReceipt>,
    pub pending: Option<PendingCapture>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingLossReason {
    Invalidated,
    Lost,
    MissingArtifact,
    OperationMismatch,
}

/// Backend-truth classification of a pending capture artifact during
/// recovery. Recoverability is never inferred from cached metadata alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingArtifactState {
    /// The backend still holds a live runtime with the matching retained
    /// capture and its processes running.
    LiveRetainedCapture,
    /// The captured manifest is present in the store and validates exactly
    /// against the persisted expectation.
    ValidatedLandedManifest,
    /// The captured manifest/artifact is absent from the store.
    MissingArtifact,
    /// The captured artifact exists but is corrupt, invalidated, or marked
    /// lost.
    Lost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingRecoveryOutcome {
    None,
    Committed {
        commit: Hash,
        manifest: Hash,
    },
    Retryable {
        operation_id: OperationId,
        artifact: CapturedArtifactRef,
    },
    StopRestoreOrNewSafeRoot {
        reason: PendingLossReason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryReport {
    pub sandbox: SandboxHandle,
    pub branch: String,
    pub head: Option<Hash>,
    pub checkpoints: Vec<PublishedCheckpoint>,
    pub cache_rebuilt: bool,
    pub cache_head_was: Option<Hash>,
    pub orphaned_commits: Vec<Hash>,
    pub pending: PendingRecoveryOutcome,
    pub committed_truth: TruthAuthority,
    pub lineage_advanced: bool,
    pub fabricated_publication: bool,
}

fn find_committed_artifact<'a>(
    cas: &'a CasTruth,
    artifact: &CapturedArtifactRef,
) -> Option<&'a PublishedCheckpoint> {
    cas.published.iter().find(|checkpoint| {
        checkpoint.manifest == Some(artifact.manifest)
            || checkpoint.runtime_snapshot_ref == Some(artifact.manifest)
    })
}

fn pending_recovery_outcome(
    cas: &CasTruth,
    pending: &PendingCapture,
    pending_artifact: Option<PendingArtifactState>,
) -> PendingRecoveryOutcome {
    if let Some(artifact) = &pending.captured {
        if let Some(committed) = find_committed_artifact(cas, artifact) {
            return PendingRecoveryOutcome::Committed {
                commit: committed.commit,
                manifest: artifact.manifest,
            };
        }
    }
    if let Some(artifact) = pending.retained_capture() {
        return match pending_artifact {
            Some(PendingArtifactState::LiveRetainedCapture)
            | Some(PendingArtifactState::ValidatedLandedManifest) => {
                PendingRecoveryOutcome::Retryable {
                    operation_id: pending.operation_id.clone(),
                    artifact: artifact.clone(),
                }
            }
            Some(PendingArtifactState::Lost) => PendingRecoveryOutcome::StopRestoreOrNewSafeRoot {
                reason: PendingLossReason::Lost,
            },
            Some(PendingArtifactState::MissingArtifact) | None => {
                PendingRecoveryOutcome::StopRestoreOrNewSafeRoot {
                    reason: PendingLossReason::MissingArtifact,
                }
            }
        };
    }
    let reason = match pending.state {
        PendingState::Invalidated => PendingLossReason::Invalidated,
        PendingState::Lost => PendingLossReason::Lost,
        PendingState::Captured | PendingState::Landed | PendingState::Uncertain => {
            match &pending.captured {
                None => PendingLossReason::MissingArtifact,
                Some(artifact) if artifact.operation_id != pending.operation_id => {
                    PendingLossReason::OperationMismatch
                }
                Some(_) => PendingLossReason::Lost,
            }
        }
    };
    PendingRecoveryOutcome::StopRestoreOrNewSafeRoot { reason }
}

fn published_record_map(
    records: &[PublishedCheckpoint],
) -> Option<BTreeMap<Hash, &PublishedCheckpoint>> {
    let mut map = BTreeMap::new();
    for record in records {
        if map.insert(record.commit, record).is_some() {
            return None;
        }
    }
    Some(map)
}

fn cached_receipt_matches_published(
    receipt: &CheckpointReceipt,
    published: &PublishedCheckpoint,
) -> bool {
    receipt.commit == Some(published.commit)
        && receipt.tree_root == published.tree
        && receipt.manifest == published.manifest
        && receipt.manifest_depth == published.manifest_depth
        && receipt.runtime_snapshot_ref == published.runtime_snapshot_ref
        && receipt.runtime_compat == published.runtime_compat
        && receipt.watermark == CheckpointWatermark::Published
        && matches!(
            receipt.state,
            SandboxState::CapturedLanded | SandboxState::Running
        )
}

fn cached_receipt_mismatches(cache: &RuntimeCacheState, cas: &CasTruth) -> bool {
    let Some(receipt) = &cache.cached_receipt else {
        return false;
    };
    match receipt.commit {
        Some(commit) => match cas
            .published
            .iter()
            .find(|checkpoint| checkpoint.commit == commit)
        {
            Some(published) => !cached_receipt_matches_published(receipt, published),
            None => true,
        },
        None => {
            if receipt.watermark == CheckpointWatermark::Published {
                return true;
            }
            match &cache.pending {
                None => true,
                Some(pending) => match &pending.captured {
                    Some(artifact) => {
                        receipt.manifest != Some(artifact.manifest)
                            || receipt.manifest_depth != Some(artifact.manifest_depth)
                    }
                    None => receipt.manifest.is_some(),
                },
            }
        }
    }
}

/// Reconcile rebuildable Runtime cache state against CAS truth. CAS wins on
/// every mismatch; recovery never fabricates publication or advances lineage.
/// Full published records (tree/manifest/depth/snapshot ref/compat) and cached
/// receipt metadata are compared, not just head/commit hashes.
pub fn reconcile_recovery(
    cas: &CasTruth,
    cache: &RuntimeCacheState,
    pending_artifact: Option<PendingArtifactState>,
) -> RecoveryReport {
    let cas_commits: BTreeSet<Hash> = cas.published.iter().map(|c| c.commit).collect();
    let mut cache_commits: BTreeSet<Hash> =
        cache.cached_checkpoints.iter().map(|c| c.commit).collect();
    if let Some(commit) = cache
        .cached_receipt
        .as_ref()
        .and_then(|receipt| receipt.commit)
    {
        cache_commits.insert(commit);
    }
    let orphaned_commits: Vec<Hash> = cache_commits.difference(&cas_commits).copied().collect();
    let records_match = match (
        published_record_map(&cas.published),
        published_record_map(&cache.cached_checkpoints),
    ) {
        (Some(cas_records), Some(cache_records)) => cas_records == cache_records,
        _ => false,
    };
    let receipt_mismatch = cached_receipt_mismatches(cache, cas);
    let cache_rebuilt = cache.cached_head != cas.head || !records_match || receipt_mismatch;
    let pending = match &cache.pending {
        Some(pending) => pending_recovery_outcome(cas, pending, pending_artifact),
        None => PendingRecoveryOutcome::None,
    };
    RecoveryReport {
        sandbox: cache.sandbox.clone(),
        branch: cas.branch.clone(),
        head: cas.head,
        checkpoints: cas.published.clone(),
        cache_rebuilt: cache_rebuilt || !matches!(pending, PendingRecoveryOutcome::None),
        cache_head_was: cache.cached_head,
        orphaned_commits,
        pending,
        committed_truth: TruthAuthority::Cas,
        lineage_advanced: false,
        fabricated_publication: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> FcProcessIdentity {
        FcProcessIdentity {
            pid: 4242,
            start_time_ticks: 9001,
        }
    }

    fn global_proof(observed_at_ns: u64) -> SwapCleanProof {
        SwapCleanProof {
            source: SwapProofSource::GlobalMeminfo,
            identity: identity(),
            pause_seq: 7,
            observed_at_ns,
            used_kib: 0,
            vmas: None,
        }
    }

    #[test]
    fn land_failed_store_consistent_is_structurally_true() {
        let ok: RuntimeError =
            serde_json::from_str(r#"{"kind":"land_failed","store_consistent":true}"#).unwrap();
        assert_eq!(
            ok,
            RuntimeError::LandFailed {
                store_consistent: StoreConsistent
            }
        );
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            serde_json::json!({"kind": "land_failed", "store_consistent": true})
        );
        let bad = serde_json::from_str::<RuntimeError>(
            r#"{"kind":"land_failed","store_consistent":false}"#,
        );
        assert!(bad.is_err());
    }

    #[test]
    fn root_proof_staleness_boundary_is_inclusive() {
        let pause = PauseContext {
            identity: identity(),
            pause_seq: 7,
            paused_at_ns: 1_000,
            resumed_at_ns: None,
        };
        let pre = global_proof(1_100);
        let capture = CaptureWindow {
            started_ns: 1_100 + ROOT_SWAP_PROOF_MAX_AGE_NS,
            finished_ns: 1_100 + ROOT_SWAP_PROOF_MAX_AGE_NS + 10,
        };
        let post =
            global_proof(1_100 + ROOT_SWAP_PROOF_MAX_AGE_NS + 10 + ROOT_SWAP_PROOF_MAX_AGE_NS);
        assert!(verify_root_swap_proofs(&pre, &post, capture, &pause).is_ok());

        let stale_capture = CaptureWindow {
            started_ns: 1_101 + ROOT_SWAP_PROOF_MAX_AGE_NS,
            finished_ns: 1_101 + ROOT_SWAP_PROOF_MAX_AGE_NS + 10,
        };
        let stale_post =
            global_proof(1_101 + ROOT_SWAP_PROOF_MAX_AGE_NS + 10 + ROOT_SWAP_PROOF_MAX_AGE_NS + 1);
        let err = verify_root_swap_proofs(&pre, &stale_post, stale_capture, &pause).unwrap_err();
        assert!(matches!(
            err,
            SwapProofFailure::StaleProof {
                phase: RootProofPhase::PreCapture,
                ..
            }
        ));
    }

    #[test]
    fn proof_grammar_roundtrips() {
        let proof = SwapCleanProof {
            source: SwapProofSource::GuestSmaps,
            identity: identity(),
            pause_seq: 9,
            observed_at_ns: 500,
            used_kib: 0,
            vmas: Some(2),
        };
        let line = proof.to_grammar_line();
        assert_eq!(SwapCleanProof::parse_grammar_line(&line).unwrap(), proof);
    }

    #[test]
    fn pending_resolution_never_allows_invalidate_and_continue() {
        let artifact = CapturedArtifactRef {
            operation_id: OperationId::new("op-1").unwrap(),
            manifest: Hash([2; 32]),
            manifest_depth: 1,
        };
        let pending = PendingCapture {
            operation_id: OperationId::new("op-1").unwrap(),
            state: PendingState::Captured,
            dirty_fetch: FetchState::Issued,
            captured: Some(artifact),
            dirty_parent: Some(Hash([1; 32])),
        };
        let resolution = pending_resolution(&pending, None);
        assert!(!resolution.invalidate_and_continue_allowed);
        assert!(!resolution.resume_from_old_parent_allowed);
        assert_eq!(resolution.allowed_actions.len(), 2);
    }

    #[test]
    fn v1_rejects_legacy_values_before_serde() {
        let mut config = serde_json::json!({
            "sandbox_dir": "/mnt/disk/s",
            "store": "/mnt/disk/st",
            "branch": "main",
            "bootstrap": "/mnt/disk/b",
            "nydusd": {"binary": "/usr/bin/nydusd"},
            "vmm": "firecracker",
            "mem": {"capture": "fs_only"},
            "socket_dir": "/mnt/disk/sock"
        });
        config["mem"]["capture"] = serde_json::json!("file");
        assert_eq!(
            parse_v1_config_value(config).unwrap_err(),
            ConfigError::UnsupportedInV1 {
                field: "mem.capture".into(),
                value: "file".into(),
            }
        );
    }
}

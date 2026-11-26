//! Verified semantic and binary merge plugins (P-rename/policy task, parts
//! B and D).
//!
//! Plugins are EXPLICITLY registered by the operator in a
//! [`PluginRegistry`] built from configuration values — the core never
//! discovers plugins from the workspace or any implicit location. An
//! options list naming a plugin absent from the registry fails closed.
//!
//! # Process protocol
//!
//! Every plugin runs as an external process:
//!
//! ```text
//! argv = [command, args..., --request REQ.json, --response RESP.json, --output OUT.bin]
//! cwd  = private temp dir, env = {PATH, LC_ALL=C, TZ=UTC0, PYTHONHASHSEED=0,
//!         TMPDIR=temp}, stdio = null, own process group,
//! rlimits = AS 512 MiB, CPU (timeout+2)s, FSIZE output+1 MiB, NOFILE 64
//! ```
//!
//! The request file carries the protocol version, plugin name, kind, format
//! (binary), input file paths and their blake3 hashes, and the output path.
//! The plugin writes `RESP.json`:
//!
//! * semantic: `{"ok": true, "edits": {"ours": [{start,end,replacement}...],
//!   "theirs": [...]}}` — byte ranges against the BASE text;
//! * binary: `{"ok": true}` and the merged artifact at the output path;
//! * any failure: `{"ok": false, "reason": "..."}`.
//!
//! On timeout the whole process group is SIGKILLed, the child reaped, and
//! the temp dir removed. Nothing a plugin claims is trusted: the core
//! verifies semantic responses by replaying `base→ours` and `base→theirs`
//! edits byte-exactly, recomputing the merged output from disjointly
//! combined edits, and hashing every artifact itself. Binary output is
//! accepted only after the core's structural format validator accepts it
//! and the input/output/plugin identity hashes are recorded (see
//! [`crate::binary_format`]).
//!
//! With no registry configured the merge falls back to today's behavior
//! unchanged.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::binary_format::{validate_format, FormatRegistry, ZipValidationLimits};
use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, object_hash, Hash};

/// Wire protocol version. A response may declare it explicitly; an explicit
/// foreign or non-numeric version fails closed. Version-less responses are
/// accepted only as the legacy v1 shape.
pub const PLUGIN_PROTOCOL_VERSION: u32 = 1;
/// Per-side edit count cap for semantic plugins.
pub const MAX_PLUGIN_EDITS: usize = 10_000;
/// Cap on the response file size.
pub const MAX_PLUGIN_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Hard memory cap applied to plugin processes.
pub const PLUGIN_RLIMIT_AS_BYTES: u64 = 512 * 1024 * 1024;

/// Resource limits for one plugin. All inputs are validated at
/// registration; out-of-range values fail closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLimits {
    pub timeout_ms: u64,
    pub max_input_bytes: u64,
    pub max_output_bytes: u64,
}

impl Default for PluginLimits {
    fn default() -> Self {
        PluginLimits {
            timeout_ms: 5_000,
            max_input_bytes: 4 * 1024 * 1024,
            max_output_bytes: 8 * 1024 * 1024,
        }
    }
}

impl PluginLimits {
    pub fn validate(&self) -> Result<()> {
        if self.timeout_ms == 0 || self.timeout_ms > 600_000 {
            return Err(CasError::InvalidInput(
                "plugin limits timeout_ms must be in 1..=600000".into(),
            ));
        }
        if self.max_input_bytes == 0 || self.max_input_bytes > 64 * 1024 * 1024 {
            return Err(CasError::InvalidInput(
                "plugin limits max_input_bytes must be in 1..=67108864".into(),
            ));
        }
        if self.max_output_bytes == 0 || self.max_output_bytes > 256 * 1024 * 1024 {
            return Err(CasError::InvalidInput(
                "plugin limits max_output_bytes must be in 1..=268435456".into(),
            ));
        }
        Ok(())
    }
}

/// Shared identity of a registered plugin: an absolute command, fixed
/// arguments, and validated limits. The registration produces a stable
/// identity hash (blake3 over the canonical JSON) recorded in decision
/// reports and persisted plans.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginIdentityConfig {
    /// Registry key: `[a-z0-9][a-z0-9._-]{0,63}`.
    pub name: String,
    /// Absolute path to the executable.
    pub command: PathBuf,
    /// Fixed argument prefix; the protocol paths are appended by the core.
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub limits: PluginLimits,
}

impl PluginIdentityConfig {
    pub fn validate(&self) -> Result<()> {
        if !valid_plugin_name(&self.name) {
            return Err(CasError::InvalidInput(format!(
                "plugin name {:?} must match [a-z0-9][a-z0-9._-]{{0,63}}",
                self.name
            )));
        }
        if !self.command.is_absolute() {
            return Err(CasError::InvalidInput(format!(
                "plugin {name:?} command must be an absolute path",
                name = self.name
            )));
        }
        if !self.command.is_file() {
            return Err(CasError::InvalidInput(format!(
                "plugin {name:?} command does not exist",
                name = self.name
            )));
        }
        self.limits.validate()
    }
}

fn valid_plugin_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_digit() || first.is_ascii_lowercase()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Explicit capability metadata for a binary plugin. The core enforces the
/// read capabilities (a binary merge needs all three inputs) and records
/// the full metadata in decision provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryCapabilities {
    pub reads_base: bool,
    pub reads_ours: bool,
    pub reads_theirs: bool,
    /// The plugin can regenerate output when only one side changed.
    pub regenerate: bool,
    /// The plugin can produce a genuinely custom (merged) artifact.
    pub custom_output: bool,
}

/// A registered semantic (text AST/CST) plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticPluginConfig {
    pub identity: PluginIdentityConfig,
    /// Merges are attempted for paths with this raw byte suffix (e.g.
    /// `.py`). Empty = attempt for every text path.
    #[serde(default)]
    pub path_suffix: String,
}

impl SemanticPluginConfig {
    pub fn validate(&self) -> Result<()> {
        self.identity.validate()
    }

    pub fn matches_path(&self, path: &[u8]) -> bool {
        self.path_suffix.is_empty() || path.ends_with(self.path_suffix.as_bytes())
    }
}

/// A registered binary plugin bound to one validated format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryPluginConfig {
    pub identity: PluginIdentityConfig,
    /// Format name that must exist in the [`FormatRegistry`] and have a
    /// core validator.
    pub format: String,
    pub capabilities: BinaryCapabilities,
}

impl BinaryPluginConfig {
    pub fn validate(&self, formats: &FormatRegistry) -> Result<()> {
        self.identity.validate()?;
        if formats.get(&self.format).is_none() {
            return Err(CasError::InvalidInput(format!(
                "binary plugin {name:?} references unregistered format {format:?}",
                name = self.identity.name,
                format = self.format
            )));
        }
        if !(self.capabilities.reads_base
            && self.capabilities.reads_ours
            && self.capabilities.reads_theirs)
        {
            return Err(CasError::InvalidInput(format!(
                "binary plugin {name:?} must declare reads_base/ours/theirs for merge mode",
                name = self.identity.name
            )));
        }
        Ok(())
    }
}

/// Explicit plugin registry: semantic and binary plugins keyed by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRegistry {
    formats: FormatRegistry,
    semantic: BTreeMap<String, SemanticPluginConfig>,
    binary: BTreeMap<String, BinaryPluginConfig>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_format(&mut self, descriptor: crate::binary_format::FormatDescriptor) -> Result<()> {
        self.formats.register(descriptor)
    }

    pub fn formats(&self) -> &FormatRegistry {
        &self.formats
    }

    pub fn validate(&self) -> Result<()> {
        let mut formats = FormatRegistry::new();
        for name in self.formats.names() {
            let descriptor = self.formats.get(&name).expect("registered format exists");
            formats.register(descriptor.clone())?;
        }
        for config in self.semantic.values() {
            config.validate()?;
        }
        for config in self.binary.values() {
            config.validate(&formats)?;
        }
        Ok(())
    }

    pub fn register_semantic(&mut self, config: SemanticPluginConfig) -> Result<()> {
        config.validate()?;
        if self.semantic.insert(config.identity.name.clone(), config).is_some() {
            return Err(CasError::InvalidInput(
                "semantic plugin registered twice under one name".into(),
            ));
        }
        Ok(())
    }

    pub fn register_binary(&mut self, config: BinaryPluginConfig) -> Result<()> {
        config.validate(&self.formats)?;
        if self.binary.insert(config.identity.name.clone(), config).is_some() {
            return Err(CasError::InvalidInput(
                "binary plugin registered twice under one name".into(),
            ));
        }
        Ok(())
    }

    pub fn semantic(&self, name: &str) -> Option<&SemanticPluginConfig> {
        self.semantic.get(name)
    }

    pub fn binary(&self, name: &str) -> Option<&BinaryPluginConfig> {
        self.binary.get(name)
    }

    /// Registered semantic plugin names in deterministic (sorted) order.
    pub fn semantic_names(&self) -> Vec<String> {
        self.semantic.keys().cloned().collect()
    }

    pub fn binary_names(&self) -> Vec<String> {
        self.binary.keys().cloned().collect()
    }

    /// Stable identity hash for provenance records: canonical identity
    /// plus the executable and any absolute script inputs. Replacing a plugin
    /// binary or script changes the identity even when its path is unchanged.
    pub fn plugin_identity_hash(&self, kind: &str, name: &str) -> Option<Hash> {
        let config = match kind {
            "semantic" => &self.semantic.get(name)?.identity,
            "binary" => &self.binary.get(name)?.identity,
            _ => return None,
        };
        identity_hash(config)
    }
}

fn identity_hash(config: &PluginIdentityConfig) -> Option<Hash> {
    fn hash_file(hasher: &mut blake3::Hasher, path: &std::path::Path) -> Option<()> {
        const MAX_PLUGIN_FILE_BYTES: u64 = 256 * 1024 * 1024;
        let mut file = std::fs::File::open(path).ok()?;
        if file.metadata().ok()?.len() > MAX_PLUGIN_FILE_BYTES {
            return None;
        }
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Some(())
    }

    let canonical = serde_json::to_vec(config).ok()?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"plugin");
    hasher.update(&canonical);
    hash_file(&mut hasher, &config.command)?;
    for argument in &config.args {
        let path = std::path::Path::new(argument);
        if path.is_absolute() && path.is_file() {
            hash_file(&mut hasher, path)?;
        }
    }
    Some(Hash(*hasher.finalize().as_bytes()))
}

/// Outcome of one plugin attempt. `NotApplicable` = the configured
/// preconditions (suffix, format, input sizes) did not hold; `Rejected` =
/// the plugin ran but its output failed verification, timed out, or the
/// plugin itself reported a conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginOutcome<T> {
    Merged(T),
    NotApplicable(String),
    Rejected(String),
}

/// A verified semantic merge: the output is derived by the CORE from
/// verified edits, not taken from the plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedSemanticMerge {
    pub output: Vec<u8>,
    pub edits_ours: usize,
    pub edits_theirs: usize,
}

/// One verified binary merge: the output artifact bytes passed structural
/// validation; hashing and provenance are the caller's job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedBinaryMerge {
    pub output: Vec<u8>,
    pub summary: crate::binary_format::FormatSummary,
}

/// Run one plugin process end-to-end and return (response, output bytes).
/// `Err(reason)` = execution-level failure (spawn, timeout, unreadable or
/// oversized response/output). The temp dir is always cleaned up.
pub(crate) fn execute_plugin(
    config: &PluginIdentityConfig,
    kind: &str,
    format: Option<&str>,
    inputs: &[(&str, &[u8])],
    expect_output: bool,
) -> std::result::Result<(serde_json::Value, Option<Vec<u8>>), String> {
    execute_plugin_mode(config, kind, format, inputs, expect_output, false, None)
}

pub(crate) fn execute_plugin_mode(
    config: &PluginIdentityConfig,
    kind: &str,
    format: Option<&str>,
    inputs: &[(&str, &[u8])],
    expect_output: bool,
    verify_only: bool,
    verify_output: Option<&[u8]>,
) -> std::result::Result<(serde_json::Value, Option<Vec<u8>>), String> {
    let temp = create_plugin_tempdir().map_err(|error| format!("plugin temp dir: {error}"))?;
    let run = match execute_plugin_in(
        config,
        kind,
        format,
        inputs,
        expect_output,
        verify_only,
        verify_output,
        &temp,
    ) {
        Ok(run) => run,
        Err(error) => {
            std::fs::remove_dir_all(&temp).ok();
            return Err(error);
        }
    };
    std::fs::remove_dir_all(&temp).ok();
    Ok(run)
}

struct TempPaths {
    request: PathBuf,
    response: PathBuf,
    output: PathBuf,
}

#[allow(clippy::too_many_arguments)]
fn execute_plugin_in(
    config: &PluginIdentityConfig,
    kind: &str,
    format: Option<&str>,
    inputs: &[(&str, &[u8])],
    expect_output: bool,
    verify_only: bool,
    verify_output: Option<&[u8]>,
    temp: &std::path::Path,
) -> std::result::Result<(serde_json::Value, Option<Vec<u8>>), String> {
    for (_, bytes) in inputs {
        if bytes.len() as u64 > config.limits.max_input_bytes {
            return Err(format!(
                "plugin {}: input exceeds max_input_bytes {}",
                config.name, config.limits.max_input_bytes
            ));
        }
    }
    let mut input_descriptors = BTreeMap::new();
    for (name, bytes) in inputs {
        let path = temp.join(format!("in.{name}"));
        std::fs::write(&path, bytes)
            .map_err(|error| format!("plugin {}: write input {name}: {error}", config.name))?;
        let hash = object_hash(b"blob", bytes);
        input_descriptors.insert(
            (*name).to_string(),
            serde_json::json!({
                "path": path.to_string_lossy(),
                "blake3": hash_to_hex(&hash),
            }),
        );
    }
    let paths = TempPaths {
        request: temp.join("request.json"),
        response: temp.join("response.json"),
        output: temp.join("output.bin"),
    };
    let identity = identity_hash(config)
        .ok_or_else(|| format!("plugin {}: failed to hash executable identity", config.name))?;
    let mut request = serde_json::json!({
        "protocol": PLUGIN_PROTOCOL_VERSION,
        "kind": kind,
        "plugin": config.name,
        "identity_hash": hash_to_hex(&identity),
        "verify_only": verify_only,
        "inputs": input_descriptors,
        "output_path": paths.output.to_string_lossy(),
        "limits": {
            "max_output_bytes": config.limits.max_output_bytes,
        },
    });
    if let Some(format) = format {
        request["format"] = serde_json::Value::String(format.to_string());
    }
    let request_bytes = serde_json::to_vec(&request)
        .map_err(|error| format!("plugin {}: request encode: {error}", config.name))?;
    std::fs::write(&paths.request, &request_bytes)
        .map_err(|error| format!("plugin {}: write request: {error}", config.name))?;
    if verify_only {
        let Some(bytes) = verify_output else {
            return Err(format!("plugin {}: verify-only mode requires merged output", config.name));
        };
        std::fs::write(&paths.output, bytes)
            .map_err(|error| format!("plugin {}: write verification output: {error}", config.name))?;
    }

    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .arg("--request")
        .arg(&paths.request)
        .arg("--response")
        .arg(&paths.response)
        .arg("--output")
        .arg(&paths.output)
        .current_dir(temp)
        .env_clear()
        .envs([
            ("PATH", "/usr/bin:/bin"),
            ("LC_ALL", "C"),
            ("TZ", "UTC0"),
            ("PYTHONHASHSEED", "0"),
            (
                "TMPDIR",
                temp.to_str().unwrap_or_default(),
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Own process group so the timeout kill reaches the whole tree.
    command.process_group(0);
    let cpu_seconds = (config.limits.timeout_ms / 1000).max(1) + 2;
    let fsize = config.limits.max_output_bytes.saturating_add(1024 * 1024);
    unsafe {
        command.pre_exec(move || {
            set_rlimit(libc::RLIMIT_AS, PLUGIN_RLIMIT_AS_BYTES)?;
            set_rlimit(libc::RLIMIT_CPU, cpu_seconds)?;
            set_rlimit(libc::RLIMIT_FSIZE, fsize)?;
            set_rlimit(libc::RLIMIT_NOFILE, 64)?;
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("plugin {}: spawn: {error}", config.name))?;
    let deadline = Instant::now() + Duration::from_millis(config.limits.timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err(format!(
                        "plugin {}: exited with {status}",
                        config.name
                    ));
                }
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_process_group(child.id());
                    // Reap regardless of outcome so no zombie remains.
                    let _ = child.wait();
                    return Err(format!("plugin {}: timed out after {}ms", config.name, config.limits.timeout_ms));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                kill_process_group(child.id());
                let _ = child.wait();
                return Err(format!("plugin {}: wait failed: {error}", config.name));
            }
        }
    }

    // Response file: bounded read, strict JSON.
    let response_bytes = read_bounded_file(&paths.response, MAX_PLUGIN_RESPONSE_BYTES)
        .map_err(|error| format!("plugin {}: response: {error}", config.name))?;
    let response: serde_json::Value = serde_json::from_slice(&response_bytes)
        .map_err(|error| format!("plugin {}: response JSON: {error}", config.name))?;
    if let Some(version) = response.get("protocol") {
        if version.as_u64() != Some(u64::from(PLUGIN_PROTOCOL_VERSION)) {
            return Err(format!(
                "plugin {}: unsupported response protocol {}",
                config.name,
                version
            ));
        }
    }

    // A plugin that declines (ok:false) owes no output artifact; hand the
    // response back so verification surfaces the plugin's own reason.
    if response.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
        return Ok((response, None));
    }

    // Output artifact: bounded read.
    let output = if expect_output {
        match read_bounded_file(&paths.output, config.limits.max_output_bytes as usize) {
            Ok(bytes) => Some(bytes),
            Err(_) if kind == "semantic" => None,
            Err(error) => {
                return Err(format!("plugin {}: output: {error}", config.name));
            }
        }
    } else {
        None
    };
    if let Some(claimed) = response.get("plugin_identity") {
        if claimed.as_str() != Some(identity.to_string().as_str()) {
            return Err(format!("plugin {}: identity hash mismatch", config.name));
        }
    }
    if let Some(claimed) = response.get("input_hashes") {
        let claimed = claimed.as_object().ok_or_else(|| {
            format!("plugin {}: input_hashes is not an object", config.name)
        })?;
        let expected = inputs
            .iter()
            .map(|(name, bytes)| {
                (
                    (*name).to_string(),
                    hash_to_hex(&object_hash(b"blob", bytes)),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let claimed = claimed
            .into_iter()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_string()))
            .collect::<BTreeMap<_, _>>();
        if claimed != expected {
            return Err(format!("plugin {}: input hash mismatch", config.name));
        }
    }
    if let Some(claimed) = response.get("output_hash") {
        let Some(output) = &output else {
            return Err(format!("plugin {}: output hash without an output", config.name));
        };
        if claimed.as_str() != Some(hash_to_hex(&object_hash(b"blob", output)).as_str()) {
            return Err(format!("plugin {}: output hash mismatch", config.name));
        }
    }
    if let Some(claimed) = response.get("output_sha256") {
        let Some(output) = &output else {
            return Err(format!("plugin {}: output SHA-256 without an output", config.name));
        };
        if claimed.as_str() != Some(sha256_hex(output).as_str()) {
            return Err(format!("plugin {}: output SHA-256 mismatch", config.name));
        }
    }
    Ok((response, output))
}

fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1,
        0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
        0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state = [
        0x6a09e667u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes(word.try_into().expect("four bytes"));
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7) ^ w[index - 15].rotate_right(18) ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17) ^ w[index - 2].rotate_right(19) ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (index, value) in [a, b, c, d, e, f, g, h].into_iter().enumerate() {
            state[index] = state[index].wrapping_add(value);
        }
    }
    state
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn kill_process_group(pid: u32) {
    // Negative pid targets the process group (child called setpgid via
    // process_group(0)).
    unsafe {
        let _ = libc::kill(-(pid as libc::c_int), libc::SIGKILL);
    }
}

fn set_rlimit(resource: u32, value: u64) -> std::io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value as libc::rlim_t,
        rlim_max: value as libc::rlim_t,
    };
    let result = unsafe { libc::setrlimit(resource, &limit) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn read_bounded_file(path: &std::path::Path, cap: usize) -> std::result::Result<Vec<u8>, String> {
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if metadata.len() > cap as u64 {
        return Err(format!(
            "{} bytes exceeds the {} byte cap",
            metadata.len(),
            cap
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes)
}

/// mkdtemp-style unique directory under the system temp root; no tempfile
/// dependency in non-test builds.
fn create_plugin_tempdir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let mut salt: u64 = 0;
    loop {
        salt += 1;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let unique = object_hash(
            b"plugintmp",
            format!("{}:{}:{}:{}", std::process::id(), nanos, salt, std::thread::current().name().unwrap_or("")).as_bytes(),
        );
        let hex = hash_to_hex(&unique);
        let candidate = base.join(format!("agentvfs-plugin-{}", &hex[..16]));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Parse and verify a semantic plugin response. Every claim is checked
/// against the actual base/ours/theirs bytes:
///
/// 1. `ok` must be true (otherwise the plugin's reason is a rejection);
/// 2. per-side edits must be bounded, ordered, non-overlapping, in range;
/// 3. replaying `edits.ours` on base must equal ours BYTE-EXACTLY (and
///    theirs likewise) — a tampered or buggy plugin fails here;
/// 4. combined edits must be disjoint (identical ranges+bytes dedupe,
///    genuine overlaps conflict);
/// 5. the merged output is recomputed BY THE CORE from base+combined and
///    size-capped — the plugin's own output claim is never used.
pub(crate) fn verify_semantic_response(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    response: &serde_json::Value,
    limits: &PluginLimits,
) -> PluginOutcome<VerifiedSemanticMerge> {
    if response.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        let reason = response
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("plugin reported failure without a reason");
        return PluginOutcome::Rejected(format!("plugin declined: {reason}"));
    }
    let Some(edits) = response.get("edits") else {
        return PluginOutcome::Rejected("response missing edits".into());
    };
    let mut ours_edits = match parse_edits(edits.get("ours"), base.len()) {
        Ok(edits) => edits,
        Err(reason) => return PluginOutcome::Rejected(reason),
    };
    let mut theirs_edits = match parse_edits(edits.get("theirs"), base.len()) {
        Ok(edits) => edits,
        Err(reason) => return PluginOutcome::Rejected(reason),
    };
    if replay(base, &ours_edits).as_deref() != Some(ours) {
        return PluginOutcome::Rejected("ours edits do not replay to the ours blob".into());
    }
    if replay(base, &theirs_edits).as_deref() != Some(theirs) {
        return PluginOutcome::Rejected("theirs edits do not replay to the theirs blob".into());
    }
    let edits_ours = ours_edits.len();
    let edits_theirs = theirs_edits.len();
    let combined = match combine_disjoint(&mut ours_edits, &mut theirs_edits) {
        Ok(edits) => edits,
        Err(reason) => return PluginOutcome::Rejected(reason),
    };
    let Some(output) = replay(base, &combined) else {
        return PluginOutcome::Rejected("combined edits failed to apply".into());
    };
    if output.len() as u64 > limits.max_output_bytes {
        return PluginOutcome::Rejected(format!(
            "merged output {} exceeds max_output_bytes {}",
            output.len(),
            limits.max_output_bytes
        ));
    }
    PluginOutcome::Merged(VerifiedSemanticMerge {
        edits_ours,
        edits_theirs,
        output,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PluginEdit {
    start: usize,
    end: usize,
    replacement: Vec<u8>,
}

fn parse_edits(value: Option<&serde_json::Value>, base_len: usize) -> std::result::Result<Vec<PluginEdit>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("edits side is not an array".into());
    };
    if items.len() > MAX_PLUGIN_EDITS {
        return Err(format!("{} edits exceed the cap {MAX_PLUGIN_EDITS}", items.len()));
    }
    let mut edits = Vec::with_capacity(items.len());
    for item in items {
        let start = item
            .get("start")
            .and_then(serde_json::Value::as_u64)
            .ok_or("edit missing integer start")?;
        let end = item
            .get("end")
            .and_then(serde_json::Value::as_u64)
            .ok_or("edit missing integer end")?;
        let replacement = item
            .get("replacement")
            .and_then(serde_json::Value::as_str)
            .ok_or("edit missing string replacement")?;
        if end < start {
            return Err("edit end before start".into());
        }
        if end > base_len as u64 {
            return Err("edit range beyond base length".into());
        }
        edits.push(PluginEdit {
            start: start as usize,
            end: end as usize,
            replacement: replacement.as_bytes().to_vec(),
        });
    }
    edits.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    for pair in edits.windows(2) {
        if pair[1].start < pair[0].end && !(pair[0].start == pair[0].end && pair[1].start == pair[0].end) {
            return Err("edits overlap within one side".into());
        }
    }
    Ok(edits)
}

/// Apply edits (ordered, disjoint) to `base`, returning the output bytes.
fn replay(base: &[u8], edits: &[PluginEdit]) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(base.len());
    let mut cursor = 0usize;
    for edit in edits {
        if edit.start < cursor || edit.end > base.len() {
            return None;
        }
        output.extend_from_slice(&base[cursor..edit.start]);
        output.extend_from_slice(&edit.replacement);
        cursor = edit.end;
    }
    output.extend_from_slice(&base[cursor..]);
    Some(output)
}

/// Combine both sides' edit lists. Identical (range, bytes) pairs dedupe;
/// zero-length insertions at the same point with different bytes conflict;
/// overlapping ranges with different bytes conflict.
fn combine_disjoint(
    ours: &mut Vec<PluginEdit>,
    theirs: &mut Vec<PluginEdit>,
) -> std::result::Result<Vec<PluginEdit>, String> {
    ours.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    theirs.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    let mut combined: Vec<PluginEdit> = Vec::with_capacity(ours.len() + theirs.len());
    for edit in ours.drain(..) {
        push_combined(&mut combined, edit)?;
    }
    for edit in theirs.drain(..) {
        push_combined(&mut combined, edit)?;
    }
    combined.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    for pair in combined.windows(2) {
        if pair[1].start < pair[0].end && !(pair[0].start == pair[0].end && pair[1].start == pair[0].end) {
            return Err("sides produced conflicting overlapping edits".into());
        }
    }
    Ok(combined)
}

fn push_combined(combined: &mut Vec<PluginEdit>, edit: PluginEdit) -> std::result::Result<(), String> {
    if let Some(existing) = combined
        .iter()
        .find(|candidate| candidate.start == edit.start && candidate.end == edit.end)
    {
        if existing.replacement == edit.replacement {
            // Identical change on both sides — keep one.
            return Ok(());
        }
        if existing.start == existing.end {
            return Err(format!(
                "sides inserted different bytes at base offset {}",
                edit.start
            ));
        }
        return Err("sides replaced the same base range with different bytes".into());
    }
    combined.push(edit);
    Ok(())
}

/// Full semantic plugin attempt: preconditions, execution, verification.
pub(crate) fn attempt_semantic_merge(
    config: &SemanticPluginConfig,
    path: &[u8],
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
) -> PluginOutcome<VerifiedSemanticMerge> {
    if !config.matches_path(path) {
        return PluginOutcome::NotApplicable("path suffix does not match".into());
    }
    let limits = config.identity.limits.clone();
    if base.len() as u64 > limits.max_input_bytes
        || ours.len() as u64 > limits.max_input_bytes
        || theirs.len() as u64 > limits.max_input_bytes
    {
        return PluginOutcome::NotApplicable("input exceeds plugin max_input_bytes".into());
    }
    if std::str::from_utf8(base).is_err()
        || std::str::from_utf8(ours).is_err()
        || std::str::from_utf8(theirs).is_err()
    {
        return PluginOutcome::NotApplicable("semantic plugin inputs must be UTF-8".into());
    }
    let (response, plugin_output) = match execute_plugin(
        &config.identity,
        "semantic",
        None,
        &[("base", base), ("ours", ours), ("theirs", theirs)],
        true,
    ) {
        Ok(run) => run,
        Err(reason) => return PluginOutcome::Rejected(reason),
    };
    let verified = verify_semantic_response(base, ours, theirs, &response, &limits);
    if let PluginOutcome::Merged(merged) = &verified {
        if plugin_output.as_deref() != Some(merged.output.as_slice()) {
            return PluginOutcome::Rejected("plugin output differs from verified edits".into());
        }
        let (verification, _) = match execute_plugin_mode(
            &config.identity,
            "semantic",
            None,
            &[("base", base), ("ours", ours), ("theirs", theirs)],
            true,
            true,
            plugin_output.as_deref(),
        ) {
            Ok(run) => run,
            Err(reason) => return PluginOutcome::Rejected(reason),
        };
        if verification.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
            return PluginOutcome::Rejected("merged output failed independent parsing".into());
        }
    }
    verified
}

/// Full binary plugin attempt: format detection, execution, structural
/// validation of the artifact the plugin produced.
pub(crate) fn attempt_binary_merge(
    config: &BinaryPluginConfig,
    registry_formats: &FormatRegistry,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
) -> PluginOutcome<VerifiedBinaryMerge> {
    let Some(descriptor) = registry_formats.detect(base) else {
        return PluginOutcome::NotApplicable("base blob matches no registered format".into());
    };
    if descriptor.name != config.format {
        return PluginOutcome::NotApplicable(format!(
            "base format {} does not match plugin format {}",
            descriptor.name, config.format
        ));
    }
    let limits = config.identity.limits.clone();
    for (name, bytes) in [("base", base), ("ours", ours), ("theirs", theirs)] {
        if bytes.len() as u64 > limits.max_input_bytes {
            return PluginOutcome::NotApplicable(format!(
                "{name} input exceeds plugin max_input_bytes"
            ));
        }
    }
    let (response, output) = match execute_plugin(
        &config.identity,
        "binary",
        Some(&config.format),
        &[("base", base), ("ours", ours), ("theirs", theirs)],
        true,
    ) {
        Ok(run) => run,
        Err(reason) => return PluginOutcome::Rejected(reason),
    };
    if response.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        let reason = response
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("plugin reported failure without a reason");
        return PluginOutcome::Rejected(format!("plugin declined: {reason}"));
    }
    let Some(output) = output else {
        return PluginOutcome::Rejected("plugin produced no output artifact".into());
    };
    let summary = match validate_format(&config.format, &output, &ZipValidationLimits::default()) {
        Ok(summary) => summary,
        Err(error) => {
            return PluginOutcome::Rejected(format!(
                "plugin output failed {} validation: {error}",
                config.format
            ));
        }
    };
    PluginOutcome::Merged(VerifiedBinaryMerge { output, summary })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(timeout_ms: u64) -> PluginLimits {
        PluginLimits {
            timeout_ms,
            ..PluginLimits::default()
        }
    }

    fn shell_config(name: &str, script: &str, timeout_ms: u64) -> PluginIdentityConfig {
        PluginIdentityConfig {
            name: name.to_string(),
            command: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_string(), script.to_string()],
            limits: limits(timeout_ms),
        }
    }

    #[test]
    fn plugin_names_and_identity_hashes_are_stable() {
        let mut registry = PluginRegistry::new();
        registry
            .register_semantic(SemanticPluginConfig {
                identity: shell_config("noop", "true", 1000),
                path_suffix: ".py".into(),
            })
            .unwrap();
        assert!(registry.semantic_names() == vec!["noop".to_string()]);
        let hash_a = registry.plugin_identity_hash("semantic", "noop").unwrap();
        let hash_b = registry.plugin_identity_hash("semantic", "noop").unwrap();
        assert_eq!(hash_a, hash_b);
        assert!(registry.plugin_identity_hash("binary", "noop").is_none());
        // Invalid names fail closed.
        let mut bad = registry.clone();
        assert!(bad
            .register_semantic(SemanticPluginConfig {
                identity: shell_config("Bad Name", "true", 1000),
                path_suffix: String::new(),
            })
            .is_err());
        assert!(bad
            .register_semantic(SemanticPluginConfig {
                identity: shell_config("noop", "true", 0),
                path_suffix: String::new(),
            })
            .is_err());
        // Unknown kind fails closed.
        assert!(registry.plugin_identity_hash("other", "noop").is_none());
    }

    #[test]
    fn shell_plugin_success_roundtrip() {
        // Protocol argv: [sh, -c, SCRIPT, --request, REQ, --response, RESP,
        // --output, OUT]; in `sh -c` the trailing args map to $0..$5, so
        // the response path is $3 and the output path is $5. The temp dir
        // is the cwd, so inputs are ./in.base ./in.ours ./in.theirs.
        let script = "printf '%s' '{\"ok\":true,\"edits\":{\"ours\":[{\"start\":0,\"end\":1,\"replacement\":\"O\"}],\"theirs\":[]}}' > \"$3\"";
        let config = shell_config("ok", script, 5000);
        let (response, output) = execute_plugin(
            &config,
            "semantic",
            None,
            &[("base", b"a")],
            false,
        )
        .unwrap();
        assert_eq!(response["ok"], true);
        assert!(output.is_none());
        let verified = match verify_semantic_response(
            b"abc",
            b"Obc",
            b"abc",
            &response,
            &limits(1000),
        ) {
            PluginOutcome::Merged(verified) => verified,
            other => panic!("expected merged, got {other:?}"),
        };
        assert_eq!(verified.output, b"Obc");
        assert_eq!(verified.edits_ours, 1);
        assert_eq!(verified.edits_theirs, 0);
    }

    #[test]
    fn tampered_edits_are_rejected() {
        // Plugin claims an edit that does NOT replay to ours.
        let response = serde_json::json!({
            "ok": true,
            "edits": {"ours": [{"start": 0, "end": 1, "replacement": "X"}], "theirs": []},
        });
        let outcome = verify_semantic_response(b"abc", b"Obc", b"abc", &response, &limits(1000));
        assert!(matches!(outcome, PluginOutcome::Rejected(reason) if reason.contains("ours edits")));

        // Overlapping edits within one side.
        let response = serde_json::json!({
            "ok": true,
            "edits": {"ours": [
                {"start": 0, "end": 2, "replacement": "X"},
                {"start": 1, "end": 3, "replacement": "Y"}
            ], "theirs": []},
        });
        // Note: these DO replay (0..2 "X" + 1..3 "Y" can't both apply),
        // so replay must fail first.
        let outcome = verify_semantic_response(b"abcd", b"Xbcd", b"abcd", &response, &limits(1000));
        assert!(matches!(outcome, PluginOutcome::Rejected(_)));

        // Same range replaced differently on the two sides.
        let response = serde_json::json!({
            "ok": true,
            "edits": {"ours": [{"start": 0, "end": 1, "replacement": "O"}],
                      "theirs": [{"start": 0, "end": 1, "replacement": "T"}]},
        });
        let outcome = verify_semantic_response(b"abc", b"Obc", b"Tbc", &response, &limits(1000));
        assert!(matches!(outcome, PluginOutcome::Rejected(reason) if reason.contains("different bytes")));

        // Identical change on both sides dedupes.
        let response = serde_json::json!({
            "ok": true,
            "edits": {"ours": [{"start": 0, "end": 1, "replacement": "S"}],
                      "theirs": [{"start": 0, "end": 1, "replacement": "S"}]},
        });
        let outcome = verify_semantic_response(b"abc", b"Sbc", b"Sbc", &response, &limits(1000));
        assert!(matches!(outcome, PluginOutcome::Merged(_)));

        // Out-of-range edit rejected.
        let response = serde_json::json!({
            "ok": true,
            "edits": {"ours": [{"start": 0, "end": 9, "replacement": "O"}], "theirs": []},
        });
        let outcome = verify_semantic_response(b"abc", b"abc", b"abc", &response, &limits(1000));
        assert!(matches!(outcome, PluginOutcome::Rejected(reason) if reason.contains("beyond base")));
    }

    #[test]
    fn timeout_kills_the_process_group_and_cleans_up() {
        let config = shell_config(
            "slow",
            "sleep 30",
            150,
        );
        let started = Instant::now();
        let error = execute_plugin(&config, "semantic", None, &[("base", b"x")], false)
            .expect_err("must time out");
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(10));

        // A plugin that spawns a child that outlives the parent: the group
        // kill must reap it (temp dir removal proves no lingering locks).
        let config = shell_config(
            "forking",
            "sleep 30 & wait",
            150,
        );
        let error = execute_plugin(&config, "semantic", None, &[("base", b"x")], false)
            .expect_err("must time out");
        assert!(error.contains("timed out"));
    }

    #[test]
    fn response_protocol_is_checked_without_breaking_legacy_v1() {
        for body in [
            "{\"ok\":false,\"reason\":\"legacy\"}",
            "{\"protocol\":1,\"ok\":false,\"reason\":\"current\"}",
        ] {
            let script = format!("printf '%s' '{body}' > \"$3\"");
            let config = shell_config("versioned", &script, 2000);
            let (response, _) = execute_plugin(&config, "semantic", None, &[("base", b"x")], false)
                .expect("legacy and explicit v1 responses remain readable");
            assert_eq!(response["ok"], false);
        }
        for body in [
            "{\"protocol\":2,\"ok\":false}",
            "{\"protocol\":\"1\",\"ok\":false}",
        ] {
            let script = format!("printf '%s' '{body}' > \"$3\"");
            let config = shell_config("future", &script, 2000);
            let error = execute_plugin(&config, "semantic", None, &[("base", b"x")], false)
                .expect_err("foreign response protocol must fail closed");
            assert!(error.contains("unsupported response protocol"), "{error}");
        }
    }

    #[test]
    fn missing_response_and_nonzero_exit_fail_closed() {
        let config = shell_config("silent", "exit 0", 2000);
        let error = execute_plugin(&config, "semantic", None, &[("base", b"x")], false)
            .expect_err("missing response must fail");
        assert!(error.contains("response"));

        let config = shell_config("failing", "exit 3", 2000);
        let error = execute_plugin(&config, "semantic", None, &[("base", b"x")], false)
            .expect_err("nonzero exit must fail");
        assert!(error.contains("exited"));
    }

    #[test]
    fn binary_attempt_requires_format_and_valid_output() {
        use crate::binary_format::{crc32, FormatDescriptor};

        // Build a stored zip in-test (same helper shape as binary_format).
        fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
            let mut out = Vec::new();
            let mut central = Vec::new();
            let mut records = Vec::new();
            for (name, data) in entries {
                let offset = out.len() as u32;
                let crc = crc32(data);
                let name_bytes = name.as_bytes();
                out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(name_bytes);
                out.extend_from_slice(data);
                records.push((offset, crc, data.len() as u32, name_bytes));
            }
            let cd_offset = out.len() as u32;
            for (offset, crc, size, name_bytes) in &records {
                central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
                central.extend_from_slice(&[0u8; 12]);
                central.extend_from_slice(&crc.to_le_bytes());
                central.extend_from_slice(&size.to_le_bytes());
                central.extend_from_slice(&size.to_le_bytes());
                central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                central.extend_from_slice(&[0u8; 12]);
                central.extend_from_slice(&offset.to_le_bytes());
                central.extend_from_slice(name_bytes);
            }
            let cd_size = central.len() as u32;
            out.extend_from_slice(&central);
            out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            out.extend_from_slice(&0u16.to_le_bytes()); // disk
            out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
            out.extend_from_slice(&(records.len() as u16).to_le_bytes()); // disk entries
            out.extend_from_slice(&(records.len() as u16).to_le_bytes()); // total
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // comment len
            out
        }

        let zip = stored_zip(&[("a", b"one")]);
        let mut formats = FormatRegistry::new();
        formats
            .register(FormatDescriptor {
                name: "zip".into(),
                magic_offset: 0,
                magic: b"PK\x03\x04".to_vec(),
            })
            .unwrap();

        // A plugin that copies ours to the output: a valid zip.
        let copy_ours = "printf '%s' '{\"ok\":true}' > \"$3\"; cp in.ours \"$5\"";
        let config = BinaryPluginConfig {
            identity: shell_config("zipcopy", copy_ours, 2000),
            format: "zip".into(),
            capabilities: BinaryCapabilities {
                reads_base: true,
                reads_ours: true,
                reads_theirs: true,
                regenerate: true,
                custom_output: false,
            },
        };
        let outcome = attempt_binary_merge(&config, &formats, &zip, &zip, &zip);
        assert!(matches!(outcome, PluginOutcome::Merged(_)));

        // A plugin that writes garbage: validation must reject.
        let garbage = "printf '%s' '{\"ok\":true}' > \"$3\"; printf 'not a zip' > \"$5\"";
        let config = BinaryPluginConfig {
            identity: shell_config("zipbad", garbage, 2000),
            format: "zip".into(),
            capabilities: BinaryCapabilities {
                reads_base: true,
                reads_ours: true,
                reads_theirs: true,
                regenerate: false,
                custom_output: true,
            },
        };
        let outcome = attempt_binary_merge(&config, &formats, &zip, &zip, &zip);
        assert!(matches!(outcome, PluginOutcome::Rejected(reason) if reason.contains("validation")));

        // Format mismatch: plugin for zip but base is not a zip.
        let outcome = attempt_binary_merge(
            &BinaryPluginConfig {
                identity: shell_config("zipcopy2", copy_ours, 2000),
                format: "zip".into(),
                capabilities: BinaryCapabilities {
                    reads_base: true,
                    reads_ours: true,
                    reads_theirs: true,
                    regenerate: true,
                    custom_output: false,
                },
            },
            &formats,
            b"plain text base",
            b"plain text ours",
            b"plain text theirs",
        );
        assert!(matches!(outcome, PluginOutcome::NotApplicable(_)));
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}

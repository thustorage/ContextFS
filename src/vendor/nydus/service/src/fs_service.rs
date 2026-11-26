// Copyright (C) 2020-2022 Alibaba Cloud. All rights reserved.
// Copyright 2020 Ant Group. All rights reserved.
// Copyright 2019 Intel Corporation. All Rights Reserved.
//
// SPDX-License-Identifier: (Apache-2.0 AND BSD-3-Clause)

//! Infrastructure to define and implement filesystem services.

use std::any::Any;
use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, MutexGuard};

use fuse_backend_rs::abi::fuse_abi::ROOT_ID;
#[cfg(target_os = "linux")]
use fuse_backend_rs::api::filesystem::{FileSystem, FsOptions, Layer};
use fuse_backend_rs::api::vfs::VfsError;
use fuse_backend_rs::api::{BackFileSystem, Vfs};
#[cfg(target_os = "linux")]
use fuse_backend_rs::overlayfs::{config::Config as overlay_config, OverlayFs};
#[cfg(target_os = "linux")]
use fuse_backend_rs::passthrough::{CachePolicy, Config as passthrough_config, PassthroughFs};
use nydus_api::ConfigV2;
use nydus_rafs::fs::Rafs;
use nydus_rafs::metadata::RafsInode;
use nydus_rafs::{RafsError, RafsIoRead};
use nydus_storage::factory::BLOB_FACTORY;
use serde::{Deserialize, Serialize};
use versionize::{VersionMap, Versionize, VersionizeResult};
use versionize_derive::Versionize;

use crate::upgrade::UpgradeManager;
use crate::{Error, FsBackendDescriptor, FsBackendType, Result};

/// Request structure to mount a filesystem instance.
#[derive(Clone, Versionize, Debug)]
pub struct FsBackendMountCmd {
    /// Filesystem type.
    pub fs_type: FsBackendType,
    /// Mount source.
    pub source: String,
    /// Configuration information for the mount operation.
    pub config: String,
    /// Filesystem mountpoint.
    pub mountpoint: String,
    /// Optional prefetch file list.
    pub prefetch_files: Option<Vec<String>>,
}

/// Request structure to unmount a filesystem instance.
#[derive(Clone, Deserialize, Serialize, Debug)]
pub struct FsBackendUmountCmd {
    /// Filesystem mountpoint.
    pub mountpoint: String,
}

/// List of [FsBackendDescriptor], providing filesystem metrics and statistics information.
#[derive(Default, Serialize, Clone)]
pub struct FsBackendCollection(HashMap<String, FsBackendDescriptor>);

impl FsBackendCollection {
    fn add(&mut self, id: &str, cmd: &FsBackendMountCmd) -> Result<()> {
        // We only wash Rafs backend now.
        let fs_config = match cmd.fs_type {
            FsBackendType::Rafs => {
                let cfg = ConfigV2::from_str(&cmd.config)
                    .map_err(|e| Error::InvalidConfig(format!("{}", e)))?;
                let cfg = cfg.clone_without_secrets();
                Some(cfg)
            }
            FsBackendType::PassthroughFs => {
                // Passthrough Fs has no configuration information.
                None
            }
            // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs backend type ===
            FsBackendType::AgentVfs => {
                // Same config shape as Rafs: the document is a ConfigV2 (the
                // "agentvfs" side key is ignored by ConfigV2).
                let cfg = ConfigV2::from_str(&cmd.config)
                    .map_err(|e| Error::InvalidConfig(format!("{}", e)))?;
                let cfg = cfg.clone_without_secrets();
                Some(cfg)
            }
            // === AGENTVFS LOCAL CHANGE END ===
        };

        let desc = FsBackendDescriptor {
            backend_type: cmd.fs_type.clone(),
            mountpoint: cmd.mountpoint.clone(),
            mounted_time: time::OffsetDateTime::now_utc(),
            config: fs_config,
        };

        self.0.insert(id.to_string(), desc);

        Ok(())
    }

    pub fn del(&mut self, id: &str) {
        self.0.remove(id);
    }
}

/// Abstract interfaces for filesystem service provider.
pub trait FsService: Send + Sync {
    /// Get the [Vfs](https://docs.rs/fuse-backend-rs/latest/fuse_backend_rs/api/vfs/struct.Vfs.html)
    /// object associated with the filesystem service object.
    fn get_vfs(&self) -> &Vfs;

    /// Get the [BackFileSystem](https://docs.rs/fuse-backend-rs/latest/fuse_backend_rs/api/vfs/type.BackFileSystem.html)
    /// object associated with a mount point.
    fn backend_from_mountpoint(&self, mp: &str) -> Result<Option<(Arc<BackFileSystem>, u8)>> {
        self.get_vfs().get_rootfs(mp).map_err(|e| e.into())
    }

    /// Get handle to the optional upgrade manager.
    fn upgrade_mgr(&self) -> Option<MutexGuard<'_, UpgradeManager>>;

    /// Mount a new filesystem instance.
    // NOTE: This method is not thread-safe, however, it is acceptable as
    // mount/umount/remount/restore_mount is invoked from single thread in FSM
    fn mount(&self, cmd: FsBackendMountCmd) -> Result<()> {
        if self.backend_from_mountpoint(&cmd.mountpoint)?.is_some() {
            return Err(Error::AlreadyExists);
        }
        let backend = fs_backend_factory(&cmd)?;
        let index = self.get_vfs().mount(backend, &cmd.mountpoint)?;
        info!("{} filesystem mounted at {}", &cmd.fs_type, &cmd.mountpoint);

        if let Err(e) = self.backend_collection().add(&cmd.mountpoint, &cmd) {
            warn!(
                "failed to add filesystem instance to metrics manager, {}",
                e
            );
        }
        if let Some(mut mgr_guard) = self.upgrade_mgr() {
            mgr_guard.add_mounts_state(cmd, index);
            mgr_guard.save_vfs_stat(self.get_vfs())?;
        }

        Ok(())
    }

    /// Remount a filesystem instance.
    fn remount(&self, cmd: FsBackendMountCmd) -> Result<()> {
        let (rootfs, _) = self
            .backend_from_mountpoint(&cmd.mountpoint)?
            .ok_or(Error::NotFound)?;
        let mut bootstrap = <dyn RafsIoRead>::from_file(&cmd.source)?;
        let any_fs = rootfs.deref().as_any();
        let rafs = any_fs
            .downcast_ref::<Rafs>()
            .ok_or_else(|| Error::FsTypeMismatch("RAFS".to_string()))?;
        let rafs_cfg = ConfigV2::from_str(&cmd.config).map_err(RafsError::LoadConfig)?;
        let rafs_cfg = Arc::new(rafs_cfg);

        rafs.update(&mut bootstrap, &rafs_cfg, &cmd.mountpoint)
            .map_err(|e| match e {
                RafsError::Unsupported => Error::Unsupported,
                e => Error::Rafs(e),
            })?;

        // To update mounted time and backend configurations.
        if let Err(e) = self.backend_collection().add(&cmd.mountpoint, &cmd) {
            warn!(
                "failed to update filesystem instance to metrics manager, {}",
                e
            );
        }
        // Update mounts opaque from UpgradeManager
        if let Some(mut mgr_guard) = self.upgrade_mgr() {
            mgr_guard.update_mounts_state(cmd)?;
        }

        Ok(())
    }

    /// Restore a filesystem instance.
    fn restore_mount(&self, cmd: &FsBackendMountCmd, vfs_index: u8) -> Result<()> {
        let backend = fs_backend_factory(cmd)?;
        self.get_vfs()
            .restore_mount(backend, vfs_index, &cmd.mountpoint)
            .map_err(VfsError::RestoreMount)?;
        self.backend_collection().add(&cmd.mountpoint, cmd)?;
        info!("backend fs restored at {}", cmd.mountpoint);
        Ok(())
    }

    /// Umount a filesystem instance.
    fn umount(&self, cmd: FsBackendUmountCmd) -> Result<()> {
        let (fs, fs_idx) = self
            .backend_from_mountpoint(&cmd.mountpoint)?
            .ok_or(Error::NotFound)?;

        if self.is_fuse() {
            if let Some(rafs) = fs.deref().as_any().downcast_ref::<Rafs>() {
                let root_ino = rafs.get_root_inode().unwrap();
                let (mountpoint_parent_ino, mountpoint_name) =
                    mountpoint_invalidation_target(self.get_vfs(), &cmd.mountpoint)?;
                self.walk_and_notify_invalidation(
                    mountpoint_parent_ino,
                    mountpoint_name,
                    root_ino,
                    fs_idx,
                )?;
            }
        }

        drop(fs);

        self.get_vfs().umount(&cmd.mountpoint)?;
        self.backend_collection().del(&cmd.mountpoint);
        if let Some(mut mgr_guard) = self.upgrade_mgr() {
            // Remove mount opaque from UpgradeManager
            mgr_guard.remove_mounts_state(cmd);
            mgr_guard.save_vfs_stat(self.get_vfs())?;
        }

        debug!("try to gc unused blobs");
        BLOB_FACTORY.gc(None);

        Ok(())
    }

    /// Get list of metrics information objects about mounted filesystem instances.
    fn backend_collection(&self) -> MutexGuard<'_, FsBackendCollection>;

    /// Export information about the filesystem service.
    fn export_backend_info(&self, mountpoint: &str) -> Result<String> {
        let (fs, _) = self
            .backend_from_mountpoint(mountpoint)?
            .ok_or(Error::NotFound)?;
        let any_fs = fs.deref().as_any();
        let rafs = any_fs
            .downcast_ref::<Rafs>()
            .ok_or_else(|| Error::FsTypeMismatch("RAFS".to_string()))?;
        let resp = serde_json::to_string(rafs.metadata()).map_err(Error::Serde)?;
        Ok(resp)
    }

    /// Export metrics about in-flight operations.
    fn export_inflight_ops(&self) -> Result<Option<String>>;

    /// Recursively walk the inode tree and send cache invalidation notifications.
    fn walk_and_notify_invalidation(
        &self,
        _parent_kernel_ino: u64,
        _cur_name: &str,
        _cur_inode: Arc<dyn RafsInode>,
        _fs_idx: u8,
    ) -> Result<()> {
        Ok(())
    }

    /// Check whether the filesystem service is a FUSE service.
    fn is_fuse(&self) -> bool {
        false
    }
    /// Cast `self` to trait object of [Any] to support object downcast.
    fn as_any(&self) -> &dyn Any;
}

fn mountpoint_invalidation_target<'a>(vfs: &Vfs, mountpoint: &'a str) -> Result<(u64, &'a str)> {
    if mountpoint == "/" {
        // Keep root mountpoint invalidation compatible with the previous behavior.
        // Path::file_name() does not produce a basename for "/".
        return Ok((ROOT_ID, mountpoint.trim_start_matches('/')));
    }

    let name = Path::new(mountpoint)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            Error::InvalidArguments(format!("invalid mountpoint basename {mountpoint}"))
        })?;
    let root_pseudofs = vfs.get_root_pseudofs();
    let mountpoint_ino = root_pseudofs.path_walk(mountpoint)?;
    let ino = mountpoint_ino.ok_or(Error::NotFound)?;
    let parent_ino = root_pseudofs.get_parent_inode(ino).ok_or(Error::NotFound)?;

    Ok((parent_ino, name))
}

/// Validate prefetch file list from user input.
///
/// Validation rules:
/// - an item may be file or directory.
/// - items must be separated by space, such as "<path1> <path2> <path3>".
/// - each item must be absolute path, such as "/foo1/bar1 /foo2/bar2".
fn validate_prefetch_file_list(input: &Option<Vec<String>>) -> Result<Option<Vec<PathBuf>>> {
    if let Some(list) = input {
        let list: Vec<PathBuf> = list.iter().map(PathBuf::from).collect();
        for elem in list.iter() {
            if !elem.is_absolute() {
                return Err(Error::InvalidPrefetchList);
            }
        }
        Ok(Some(list))
    } else {
        Ok(None)
    }
}

// === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs checkpoint handle stash ===
/// Phase 4 v1 checkpoint plumbing: the AgentVfs factory arm stashes a
/// checkpoint handle for the mounted layer here, so nydusd's signal hooks
/// (SIGTERM shutdown path, SIGUSR1) can commit checkpoints without owning
/// the filesystem object. Phase 5 replaces this with API-socket control.
fn agentvfs_checkpoint_handle_cell(
) -> &'static std::sync::OnceLock<agentvfs::CheckpointHandle> {
    static CELL: std::sync::OnceLock<agentvfs::CheckpointHandle> = std::sync::OnceLock::new();
    &CELL
}

/// The stashed checkpoint handle of the mounted AgentVfs layer, if any.
pub fn agentvfs_checkpoint_handle() -> Option<agentvfs::CheckpointHandle> {
    agentvfs_checkpoint_handle_cell().get().cloned()
}
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs control verbs (Phase 5) ===

/// Look up the default fs service's root ("/") backend and downcast it to
/// the mounted AgentVfs layer (the `export_backend_info`/`Rafs` precedent).
/// `Unsupported` (HTTP 501) when nothing is mounted at "/" or the mounted
/// backend is not AgentVfs.
fn with_agentvfs_root<R>(
    fs: &Arc<dyn FsService>,
    f: impl FnOnce(&agentvfs::AgentVfs) -> nydus_api::ApiResult<R>,
) -> nydus_api::ApiResult<R> {
    let (backend, _) = fs
        .backend_from_mountpoint("/")
        .map_err(|e| nydus_api::ApiError::DaemonAbnormal(e.into()))?
        .ok_or(nydus_api::ApiError::DaemonAbnormal(
            nydus_api::DaemonErrorKind::Unsupported,
        ))?;
    let vfs = backend
        .deref()
        .as_any()
        .downcast_ref::<agentvfs::AgentVfs>()
        .ok_or(nydus_api::ApiError::DaemonAbnormal(
            nydus_api::DaemonErrorKind::Unsupported,
        ))?;
    f(vfs)
}

/// Map an AgentVfs control-verb io error to the nydus API error convention:
/// unknown/corrupt root, unknown branch, bad ref name, and expected-old/dirty
/// conflicts (raw ENOENT, `NotFound`, `InvalidInput`, `WouldBlock`) read as
/// client errors (`UnexpectedEvent`, HTTP 400); anything else is a daemon
/// error (`Other`, HTTP 500).
fn agentvfs_io_error(e: std::io::Error) -> nydus_api::ApiError {
    let kind = if e.raw_os_error() == Some(libc::ENOENT)
        || matches!(
            e.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::WouldBlock
        ) {
        nydus_api::DaemonErrorKind::UnexpectedEvent(format!("{e}"))
    } else {
        nydus_api::DaemonErrorKind::Other(format!("{e}"))
    };
    nydus_api::ApiError::DaemonAbnormal(kind)
}

/// Parse a 64-char hex root hash; malformed input is a client error
/// (`UnexpectedEvent`, HTTP 400).
fn agentvfs_parse_root(hex: &str) -> nydus_api::ApiResult<agentvfs::Hash> {
    agentvfs::hex_to_hash_strict(hex).ok_or_else(|| {
        nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::UnexpectedEvent(
            format!("agentvfs: malformed root hash: {hex:?}"),
        ))
    })
}

/// The shared `{"branch","head"}` response body of the rollback and branch
/// verbs.
fn agentvfs_branch_json(branch: &str, head: &agentvfs::Hash) -> String {
    serde_json::json!({
        "branch": branch,
        "head": agentvfs::hash_to_hex(head),
    })
    .to_string()
}

/// `POST /api/v2/agentvfs/checkpoint`: commit the working tree and advance
/// the mounted branch ref. Responds `{"root","commit","objects",...}`. Phase 25:
/// block mode harvests the paused VM's upper into CAS first; the response
/// gains the `harvest` counters object (null on the fs arm).
pub fn agentvfs_api_checkpoint(fs: &Arc<dyn FsService>) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| {
        // Flush staged write state into the working tree BEFORE the commit —
        // the same ordering as the DEVICE_STATE save path (flush -> commit).
        // The fs arm's RAM-free checkpoint (Phase 32) rides this verb, so it
        // must capture any still-staged guest data; a no-op on the block arm
        // (the guest writes the upper image, never the FUSE working tree).
        vfs.flush_all_dirty().map_err(agentvfs_io_error)?;
        let outcome = vfs
            .checkpoint_handle()
            .commit()
            .map_err(agentvfs_io_error)?;
        agentvfs_checkpoint_json(&outcome)
    })
}

/// The checkpoint-family response body (`{"root","commit","objects","harvest",...}`),
/// shared by the sync verb and the Phase 57 land verb.
fn agentvfs_checkpoint_json(
    outcome: &agentvfs::vfs::CommitOutcome,
) -> nydus_api::ApiResult<String> {
    serde_json::to_string(&serde_json::json!({
            "root": agentvfs::hash_to_hex(&outcome.root),
            "commit": agentvfs::hash_to_hex(&outcome.commit),
            "objects": outcome.objects,
            "ingested": outcome.ingest.ingested,
            "dax_skipped_clean": outcome.ingest.skipped_clean,
            "dax_tracked": outcome.ingest.tracked,
            "dax_dirty_pages": outcome.ingest.dirty_pages,
            "dax_ranged_reused": outcome.ingest.ranged_chunks_reused,
            "dax_ranged_rehashed": outcome.ingest.ranged_chunks_rehashed,
            "harvest": outcome.harvest.map(|h| serde_json::json!({
                "files": h.files,
                "dirs": h.dirs,
                "symlinks": h.symlinks,
                "specials": h.specials,
                "whiteouts": h.whiteouts,
                "subtree_hides": h.subtree_hides,
                "stale_erased": h.stale_erased,
                "dead_slots": h.dead_slots,
                "reused": h.reused,
                "bytes": h.bytes,
                "wall_ms": h.wall_ms,
                "copy_ms": h.copy_ms,
                "apply_ms": h.apply_ms,
            })),
        }))
        .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
}

/// `POST /api/v2/agentvfs/block/capture`: Phase 57 async-harvest capture
/// half — the freeze-point sparse copy of the paused VM's upper, inside the
/// adapter's pause+freeze window, NOTHING else. Responds
/// `{"seq","copy_ms","watermark":"captured"}`: the CAPTURED watermark
/// (durable-as-a-copy on the images_dir device — or, with the block
/// `capture_dir` knob set, tmpfs-class: survives daemon restarts, dies on
/// host reboot, the same lifetime class as the paused VM whose upper it
/// snapshots; CAS not advanced; not rollback-able until `/block/land`
/// completes it). Block arm only.
/// Serialize the filesystem half of a runtime checkpoint without advancing
/// the branch. Memory capture/land and `/runtime/publish` complete the pair.
pub fn agentvfs_api_runtime_prepare(fs: &Arc<dyn FsService>) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| {
        vfs.flush_all_dirty().map_err(agentvfs_io_error)?;
        let prepared = vfs
            .checkpoint_handle()
            .prepare_runtime_checkpoint()
            .map_err(agentvfs_io_error)?;
        serde_json::to_string(&serde_json::json!({
            "branch": prepared.branch,
            "tree": agentvfs::hash_to_hex(&prepared.tree),
            "expected_old": prepared.expected_old.map(|head| agentvfs::hash_to_hex(&head)),
            "objects": prepared.objects,
            "ingested": prepared.ingest.ingested,
            "dax_skipped_clean": prepared.ingest.skipped_clean,
            "dax_tracked": prepared.ingest.tracked,
            "dax_dirty_pages": prepared.ingest.dirty_pages,
        }))
        .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}

/// Publish a runtime checkpoint after its exact memory manifest has landed.
#[allow(clippy::too_many_arguments)]
pub fn agentvfs_api_runtime_publish(
    fs: &Arc<dyn FsService>,
    tree: &str,
    expected_old: Option<&str>,
    manifest: &str,
    vmm: &str,
    vmm_version: &str,
    mem_bytes: u64,
    vcpus: u32,
    machine: &str,
) -> nydus_api::ApiResult<String> {
    let tree = agentvfs_parse_root(tree)?;
    let expected_old = expected_old.map(agentvfs_parse_root).transpose()?;
    let manifest = agentvfs_parse_root(manifest)?;
    let compat = agentvfs::commit::RuntimeCompat::new(
        vmm,
        vmm_version,
        mem_bytes,
        vcpus,
        machine,
    );
    with_agentvfs_root(fs, |vfs| {
        let prepared = agentvfs::vfs::PreparedRuntimeCheckpoint {
            branch: vfs.branch(),
            tree,
            expected_old,
            objects: 0,
            ingest: Default::default(),
            harvest: None,
        };
        let outcome = vfs
            .checkpoint_handle()
            .publish_runtime_checkpoint(
                &prepared,
                manifest,
                &compat,
                &agentvfs::repository::CommitProvenance::default(),
            )
            .map_err(agentvfs_io_error)?;
        agentvfs_checkpoint_json(&outcome)
    })
}

pub fn agentvfs_api_block_capture(fs: &Arc<dyn FsService>) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| {
        vfs.flush_all_dirty().map_err(agentvfs_io_error)?;
        let receipt = vfs.checkpoint_handle().capture().map_err(agentvfs_io_error)?;
        serde_json::to_string(&serde_json::json!({
            "seq": receipt.seq,
            "copy_ms": receipt.copy_ms,
            "watermark": "captured",
        }))
        .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}

/// `POST /api/v2/agentvfs/block/land`: Phase 57 async-harvest land half —
/// parse + apply + serialize + `write_ref` + `finish_checkpoint` for the
/// pending capture (the adapter's post-verb trigger; any tree-mutating verb
/// force-lands through the same path under the control mutex). Responds
/// with the checkpoint shape plus `"watermark":"landed"` — the honest
/// root-exists-only-now surface. NotFound with nothing pending.
pub fn agentvfs_api_block_land(fs: &Arc<dyn FsService>) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| {
        let outcome = vfs
            .checkpoint_handle()
            .land()
            .map_err(agentvfs_io_error)?;
        let body = agentvfs_checkpoint_json(&outcome)?;
        // splice the watermark marker into the shared checkpoint body
        let mut v: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e))
        })?;
        v["watermark"] = serde_json::json!("landed");
        serde_json::to_string(&v).map_err(|e| {
            nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e))
        })
    })
}

/// `POST /api/v2/agentvfs/block/ensure_image`: Phase 25 block mode —
/// synchronously build-or-reuse the base image for the committed root
/// `root` (the adapter's generation-boundary path); `fresh_upper` also
/// mints a fresh upper image. Responds with the serialized EnsureReport.
pub fn agentvfs_api_block_ensure_image(
    fs: &Arc<dyn FsService>,
    root: &str,
    fresh_upper: bool,
) -> nydus_api::ApiResult<String> {
    let root = agentvfs_parse_root(root)?;
    with_agentvfs_root(fs, |vfs| {
        let report = vfs
            .block_ensure_image(&root, fresh_upper)
            .map_err(agentvfs_io_error)?;
        serde_json::to_string(&report)
            .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}

/// `POST /api/v2/agentvfs/block/restore_path`: restore `path` as committed
/// at `root` into the OFFLINE upper image `upper` — the adapter's
/// single-file restore at a generation boundary (the fresh upper copy at a
/// rollback/fork rebind, before any VM binds it). Responds with the
/// serialized RestoreReport.
pub fn agentvfs_api_block_restore_path(
    fs: &Arc<dyn FsService>,
    root: &str,
    path: &str,
    upper: &str,
) -> nydus_api::ApiResult<String> {
    let root = agentvfs_parse_root(root)?;
    with_agentvfs_root(fs, |vfs| {
        let report = vfs
            .block_restore_path(&root, path.as_bytes(), std::path::Path::new(upper))
            .map_err(agentvfs_io_error)?;
        serde_json::to_string(&report)
            .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}

/// `POST /api/v2/agentvfs/block/gc_images`: sweep dead content-keyed images
/// (base-<hex>.img, uppers/upper-<hex>.img) whose root is not a live ref
/// head and not in `keep` (extra pinned roots, e.g. the lineage birth
/// image). CAS is the truth; a swept image rebuilds on demand via
/// ensure_image. Responds with the serialized GcImagesReport.
pub fn agentvfs_api_block_gc_images(
    fs: &Arc<dyn FsService>,
    keep: &[String],
) -> nydus_api::ApiResult<String> {
    let mut roots = Vec::with_capacity(keep.len());
    for k in keep {
        roots.push(agentvfs_parse_root(k)?);
    }
    with_agentvfs_root(fs, |vfs| {
        let report = vfs.block_gc_images(&roots).map_err(agentvfs_io_error)?;
        serde_json::to_string(&report)
            .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}

/// `POST /api/v2/agentvfs/tree_delta`: the replay ops bringing the
/// committed effective tree at `from` to the one at `to` — the in-place
/// rollback's guest-apply manifest on the block arm (also usable on the
/// fs arm for inspection). Responds `{"ops": [...]}`.
pub fn agentvfs_api_tree_delta(
    fs: &Arc<dyn FsService>,
    from: &str,
    to: &str,
) -> nydus_api::ApiResult<String> {
    let from = agentvfs_parse_root(from)?;
    let to = agentvfs_parse_root(to)?;
    with_agentvfs_root(fs, |vfs| {
        let ops = agentvfs::tree_delta::tree_delta_with_base(
            vfs.object_store(),
            &from,
            &to,
            &mut |p| vfs.base_probe(p),
        )
        .map_err(agentvfs_io_error)?;
        serde_json::to_string(&serde_json::json!({ "ops": ops }))
            .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}

/// `POST /api/v2/agentvfs/rollback`: move the mounted branch to the
/// committed tree `root` (git `reset --hard` semantics). `include_delta`
/// also returns the tree_delta replay ops (pre-swap tree → target,
/// computed in memory) — the block arm's in-place live rollback manifest.
/// `include_rb_pack` (default on; meaningless without `include_delta`)
/// keeps the delta rollback assembling the rb-pack side-channel; false
/// skips it — a caller with no pack consumer (the fs harness) pays
/// neither the assembly nor its reads — while `pack_manifest` honestly
/// reports false and any stale pack is still withdrawn.
/// `pack_manifest` reports a v2 rollback pack is served (the op-order
/// section rides the pack — the adapter skips the serial manifest channel).
/// `open_rewound` is the Phase 40 open-fd witness: every file with a
/// WRITABLE open handle riding the swap, flagged by whether it was
/// rewound — kept-open fds whose guest may flush dirty pages the rollback
/// can never see (the wholesale-resurrection risk set; a witness, not a
/// fix).
/// Responds `{"branch","head"}` (plus `"delta":{...}` when asked).
pub fn agentvfs_api_rollback(
    fs: &Arc<dyn FsService>,
    root: &str,
    include_delta: bool,
    include_rb_pack: bool,
) -> nydus_api::ApiResult<String> {
    let root = agentvfs_parse_root(root)?;
    with_agentvfs_root(fs, |vfs| {
        if include_delta {
            let ops = vfs
                .rollback_with_delta_opts(&root, include_rb_pack)
                .map_err(agentvfs_io_error)?;
            Ok(serde_json::json!({
                "branch": vfs.branch(),
                "head": agentvfs::hash_to_hex(&root),
                "delta": {
                    "ops": ops,
                    "pack_manifest": vfs.rb_pack_present(),
                    "open_rewound": vfs.open_rewound(),
                },
            })
            .to_string())
        } else {
            vfs.rollback(&root).map_err(agentvfs_io_error)?;
            Ok(agentvfs_branch_json(&vfs.branch(), &root))
        }
    })
}

/// Fetch an exact integration commit and apply it to the mounted fs-arm view.
/// The request carries the commit expected before the integration merge-back;
/// a dirty working tree, writable handles/DAX, or a changed head fail closed.
pub fn agentvfs_api_merge_back(
    fs: &Arc<dyn FsService>,
    source_store: &str,
    source_commit: &str,
    expected_old: &str,
    remote_ref: &str,
    source_parents: &[String],
) -> nydus_api::ApiResult<String> {
    let source_commit = agentvfs_parse_root(source_commit)?;
    let expected_old = agentvfs_parse_root(expected_old)?;
    with_agentvfs_root(fs, |vfs| {
        let outcome = vfs
            .merge_back_from_store(
                std::path::Path::new(source_store),
                source_parents,
                &source_commit,
                remote_ref,
                &expected_old,
            )
            .map_err(agentvfs_io_error)?;
        let runtime = match &outcome.runtime {
            agentvfs::vfs::RuntimeMergeBack::None => serde_json::json!({"status": "none"}),
            agentvfs::vfs::RuntimeMergeBack::Reused { manifest, compat } => {
                serde_json::json!({"status": "reused", "manifest": agentvfs::hash_to_hex(manifest), "compat": compat})
            }
            agentvfs::vfs::RuntimeMergeBack::RecaptureRequired { reason } => {
                serde_json::json!({"status": "recapture_required", "reason": reason})
            }
        };
        serde_json::to_string(&serde_json::json!({
            "branch": outcome.branch,
            "head": agentvfs::hash_to_hex(&outcome.commit),
            "commit": agentvfs::hash_to_hex(&outcome.commit),
            "root": agentvfs::hash_to_hex(&outcome.root),
            "remote_ref": outcome.remote_ref,
            "objects": outcome.transfer.objects,
            "bytes": outcome.transfer.bytes,
            "objects_present": outcome.transfer.objects_present,
            "already_applied": outcome.already_applied,
            "runtime": runtime,
        }))
        .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}

/// `POST /api/v2/agentvfs/branch/create`: a new ref `name` pointing at
/// `from` (default: the mounted branch's current head). Responds
/// `{"branch","head"}`.
pub fn agentvfs_api_branch_create(
    fs: &Arc<dyn FsService>,
    name: &str,
    from: Option<&str>,
) -> nydus_api::ApiResult<String> {
    let from = from.map(agentvfs_parse_root).transpose()?;
    with_agentvfs_root(fs, |vfs| {
        let head = vfs
            .branch_create(name, from.as_ref())
            .map_err(agentvfs_io_error)?;
        Ok(agentvfs_branch_json(name, &head))
    })
}

/// `POST /api/v2/agentvfs/branch/select`: switch the mounted branch to
/// `name`. Responds `{"branch","head"}`.
pub fn agentvfs_api_branch_select(
    fs: &Arc<dyn FsService>,
    name: &str,
) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| {
        let head = vfs.branch_select(name).map_err(agentvfs_io_error)?;
        Ok(agentvfs_branch_json(name, &head))
    })
}

/// `POST /api/v2/agentvfs/branch/delete` (p112): delete the ref `name` —
/// never the mounted branch. Responds `{"deleted": bool}`. Objects are
/// reclaimed by the GC sweep, not by the delete.
pub fn agentvfs_api_branch_delete(
    fs: &Arc<dyn FsService>,
    name: &str,
) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| {
        let deleted = vfs.branch_delete(name).map_err(agentvfs_io_error)?;
        Ok(format!("{{\"deleted\":{deleted}}}"))
    })
}

/// `POST /api/v2/agentvfs/gc` (p112c/d): run the GC sweep on the mounted
/// store. Body `{"reclaim_mem": bool}`. Responds with the GcOutcome JSON.
/// Maintenance semantics: quiesced control lock; a dirty pending set fails
/// loudly ("checkpoint first"); refuses while a child pin is live.
pub fn agentvfs_api_gc(fs: &Arc<dyn FsService>, reclaim_mem: bool) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| vfs.gc_store(reclaim_mem).map_err(agentvfs_io_error))
}

/// `GET /api/v2/agentvfs/status`: the serialized `AgentVfsStatus` (mounted
/// branch and head, every ref, table/store gauges).
pub fn agentvfs_api_status(fs: &Arc<dyn FsService>) -> nydus_api::ApiResult<String> {
    with_agentvfs_root(fs, |vfs| {
        let status = vfs.status().map_err(agentvfs_io_error)?;
        serde_json::to_string(&status)
            .map_err(|e| nydus_api::ApiError::DaemonAbnormal(nydus_api::DaemonErrorKind::Serde(e)))
    })
}
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
use std::io::{Read as _, Write as _};

/// Phase 6 (Track A) vhost-user device-state plumbing: resolve the
/// service's root ("/") backend via `Vfs::get_rootfs` and downcast it to
/// the mounted AgentVfs layer (the `with_agentvfs_root` /
/// `export_backend_info` precedent, adapted to the raw `Arc<Vfs>` the
/// virtio-fs backend handler holds). `Unsupported` — the 501-style io
/// error — when nothing is mounted at "/" or the mounted backend is not
/// AgentVfs.
fn with_agentvfs_vfs<R>(
    vfs: &Arc<Vfs>,
    f: impl FnOnce(&agentvfs::AgentVfs) -> std::io::Result<R>,
) -> std::io::Result<R> {
    let (backend, _) = vfs
        .get_rootfs("/")
        .map_err(std::io::Error::other)?
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "agentvfs: no filesystem mounted at \"/\"",
            )
        })?;
    let avfs = backend
        .deref()
        .as_any()
        .downcast_ref::<agentvfs::AgentVfs>()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "agentvfs: filesystem mounted at \"/\" is not AgentVfs",
            )
        })?;
    f(avfs)
}

/// SAVE half of vhost-user `SET_DEVICE_STATE_FD`: quiesce the mounted
/// AgentVfs layer (flush every dirty staged write, then `commit()` so the
/// committed ref provably equals the WorkingTree's merged view), then
/// serialize the minimal-faithful state blob and stream it to the
/// transfer pipe. Order matters — flush, commit, then save: the blob's
/// `root` is the ref commit just advanced.
pub fn agentvfs_device_state_save(
    vfs: &Arc<Vfs>,
    file: &mut std::fs::File,
) -> std::io::Result<()> {
    with_agentvfs_vfs(vfs, |avfs| {
        avfs.flush_all_dirty()?;
        // Phase 57: the INTERNAL commit, not `commit` — this runs inside
        // FC's synchronous snapshot/create (vmm lock held), right after
        // the adapter's /block/capture under the async-harvest knob. A
        // force-land here would put the whole land back inside the pause
        // window (the p57-val deterministic failure); `commit_internal`
        // coexists with the pending capture and is byte-identical to
        // `commit` whenever nothing is pending.
        avfs.commit_internal()?;
        let blob = avfs.save_state()?;
        file.write_all(&blob)
    })
}

/// LOAD half of vhost-user `SET_DEVICE_STATE_FD`: read the state blob to
/// EOF (the blob is EOF-terminated and framing-independent) and restore
/// it into the mounted AgentVfs layer.
pub fn agentvfs_device_state_load(
    vfs: &Arc<Vfs>,
    file: &mut std::fs::File,
) -> std::io::Result<()> {
    let mut blob = Vec::new();
    file.read_to_end(&mut blob)?;
    with_agentvfs_vfs(vfs, |avfs| avfs.restore_state(&blob))
}
// === AGENTVFS LOCAL CHANGE END ===
fn fs_backend_factory(cmd: &FsBackendMountCmd) -> Result<BackFileSystem> {
    let prefetch_files = validate_prefetch_file_list(&cmd.prefetch_files)?;

    match cmd.fs_type {
        FsBackendType::Rafs => {
            let config = ConfigV2::from_str(cmd.config.as_str()).map_err(RafsError::LoadConfig)?;
            let config = Arc::new(config);
            let (mut rafs, reader) = Rafs::new(&config, &cmd.mountpoint, Path::new(&cmd.source))?;
            rafs.import(reader, prefetch_files)?;

            // Put a writable upper layer above the rafs to create an OverlayFS with two layers.
            match &config.overlay {
                Some(ovl_conf) => {
                    // check workdir and upperdir params.
                    if ovl_conf.work_dir.is_empty() || ovl_conf.upper_dir.is_empty() {
                        return Err(Error::InvalidArguments(String::from(
                            "workdir and upperdir must be specified for overlayfs",
                        )));
                    }

                    // Create an overlay upper layer with passthroughfs.
                    #[cfg(target_os = "macos")]
                    return Err(Error::InvalidArguments(String::from(
                        "not support OverlayFs since passthroughfs isn't supported on MacOS",
                    )));
                    #[cfg(target_os = "linux")]
                    {
                        let fs_cfg = passthrough_config {
                            // Use upper_dir as root_dir as rw layer.
                            root_dir: ovl_conf.upper_dir.clone(),
                            do_import: true,
                            writeback: true,
                            no_open: true,
                            no_opendir: true,
                            xattr: true,
                            cache_policy: CachePolicy::Always,
                            ..Default::default()
                        };
                        let fsopts = FsOptions::WRITEBACK_CACHE
                            | FsOptions::ZERO_MESSAGE_OPEN
                            | FsOptions::ZERO_MESSAGE_OPENDIR;

                        let passthrough_fs = PassthroughFs::<()>::new(fs_cfg)
                            .map_err(|e| Error::InvalidConfig(format!("{}", e)))?;
                        passthrough_fs.init(fsopts).map_err(Error::PassthroughFs)?;

                        type BoxedLayer = Box<dyn Layer<Inode = u64, Handle = u64> + Send + Sync>;
                        let upper_layer = Arc::new(Box::new(passthrough_fs) as BoxedLayer);

                        // Create overlay lower layer with rafs, use lower_dir as root_dir of rafs.
                        let lower_layers = vec![Arc::new(Box::new(rafs) as BoxedLayer)];

                        let overlay_config = overlay_config {
                            work: ovl_conf.work_dir.clone(),
                            mountpoint: cmd.mountpoint.clone(),
                            do_import: false,
                            no_open: true,
                            no_opendir: true,
                            ..Default::default()
                        };
                        let overlayfs =
                            OverlayFs::new(Some(upper_layer), lower_layers, overlay_config)
                                .map_err(|e| Error::InvalidConfig(format!("{}", e)))?;
                        info!(
                            "init overlay fs inode, upper {}, work {}\n",
                            ovl_conf.upper_dir.clone(),
                            ovl_conf.work_dir.clone()
                        );
                        overlayfs
                            .import()
                            .map_err(|e| Error::InvalidConfig(format!("{}", e)))?;
                        info!("Overlay filesystem imported");
                        Ok(Box::new(overlayfs))
                    }
                }
                None => {
                    info!("RAFS filesystem imported");
                    Ok(Box::new(rafs))
                }
            }
        }
        // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs factory branch ===
        FsBackendType::AgentVfs => {
            // Double-parse of the same JSON document: ConfigV2 ignores the
            // "agentvfs" side key; AgentVfsConfigDoc reads only that key.
            // `cmd.source` is the RAFS bootstrap path, same as the Rafs arm.
            let config = ConfigV2::from_str(cmd.config.as_str()).map_err(RafsError::LoadConfig)?;
            let config = Arc::new(config);
            let doc: agentvfs::AgentVfsConfigDoc =
                serde_json::from_str(cmd.config.as_str()).map_err(|e| {
                    Error::InvalidConfig(format!("invalid agentvfs config: {}", e))
                })?;
            let fs = agentvfs::AgentVfs::new(&doc.agentvfs, config, Path::new(&cmd.source))
                .map_err(|e| Error::InvalidConfig(format!("failed to mount agentvfs: {}", e)))?;
            // Phase 4 v1: stash a checkpoint handle for nydusd's signal
            // hooks (SIGTERM shutdown path, SIGUSR1). First mount wins.
            let _ = agentvfs_checkpoint_handle_cell().set(fs.checkpoint_handle());
            info!("AgentVfs filesystem imported");
            Ok(Box::new(fs))
        }
        // === AGENTVFS LOCAL CHANGE END ===
        FsBackendType::PassthroughFs => {
            #[cfg(target_os = "macos")]
            return Err(Error::InvalidArguments(String::from(
                "not support passthroughfs",
            )));
            #[cfg(target_os = "linux")]
            {
                // Vfs by default enables no_open and writeback, passthroughfs
                // needs to specify them explicitly.
                // TODO(liubo): enable no_open_dir.
                let fs_cfg = passthrough_config {
                    root_dir: cmd.source.to_string(),
                    do_import: false,
                    writeback: true,
                    no_open: true,
                    xattr: true,
                    ..Default::default()
                };
                let passthrough_fs =
                    PassthroughFs::<()>::new(fs_cfg).map_err(Error::PassthroughFs)?;
                passthrough_fs.import().map_err(Error::PassthroughFs)?;
                info!("PassthroughFs imported");
                Ok(Box::new(passthrough_fs))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_should_add_new_backend() {
        let mut col: FsBackendCollection = Default::default();
        let config = r#"{
                "version": 2,
                "id": "factory1",
                "backend": {
                    "type": "localfs",
                    "localfs": {
                        "dir": "/tmp/nydus"
                    }
                },
                "cache": {
                    "type": "fscache",
                    "fscache": {
                        "work_dir": "/tmp/nydus"
                    }
                },
                "metadata_path": "/tmp/nydus/bootstrap1"
            }"#;
        let r = col.add(
            "test",
            &FsBackendMountCmd {
                fs_type: FsBackendType::Rafs,
                config: config.to_string(),
                mountpoint: "testmonutount".to_string(),
                source: "testsource".to_string(),
                prefetch_files: Some(vec!["testfile".to_string()]),
            },
        );
        assert!(r.is_ok(), "failed to add backend collection");

        assert_eq!(col.0.len(), 1);

        col.del("test");
        assert_eq!(col.0.len(), 0);
    }

    #[test]
    fn it_should_verify_prefetch_files() {
        let files = validate_prefetch_file_list(&Some(vec!["/etc/passwd".to_string()]));
        assert!(files.is_ok(), "failed to verify prefetch files");
        assert_eq!(1, files.unwrap().unwrap().len());

        let files = validate_prefetch_file_list(&None).unwrap();
        assert!(files.is_none());

        assert!(
            validate_prefetch_file_list(&Some(vec!["etc/passwd".to_string()])).is_err(),
            "should not pass verify"
        );

        assert!(validate_prefetch_file_list(&Some(vec![
            "/etc/passwd".to_string(),
            "relative/path".to_string(),
        ]))
        .is_err());
    }

    #[test]
    fn it_should_resolve_root_mountpoint_invalidation_target() {
        let vfs = Vfs::default();
        let (parent_ino, name) = mountpoint_invalidation_target(&vfs, "/").unwrap();

        assert_eq!(parent_ino, ROOT_ID);
        assert_eq!(name, "");
    }

    #[test]
    fn it_should_resolve_nested_mountpoint_invalidation_target() {
        let vfs = Vfs::default();
        let root_pseudofs = vfs.get_root_pseudofs();
        root_pseudofs.mount("/a/b/c").unwrap();

        let (parent_ino, name) = mountpoint_invalidation_target(&vfs, "/a/b/c").unwrap();
        let expected_parent_ino = root_pseudofs.path_walk("/a/b").unwrap().unwrap();

        assert_eq!(parent_ino, expected_parent_ino);
        assert_eq!(name, "c");
    }

    #[test]
    fn it_should_fail_to_resolve_missing_mountpoint_invalidation_target() {
        let vfs = Vfs::default();

        let err = mountpoint_invalidation_target(&vfs, "/a/b/c").unwrap_err();
        assert_eq!(
            std::mem::discriminant(&err),
            std::mem::discriminant(&Error::NotFound)
        );
    }

    #[test]
    fn it_should_fail_to_resolve_relative_mountpoint_invalidation_target() {
        let vfs = Vfs::default();

        assert!(mountpoint_invalidation_target(&vfs, "a/b/c").is_err());
    }

    #[test]
    fn it_should_reject_invalid_mountpoint_invalidation_basename() {
        let vfs = Vfs::default();

        let err = mountpoint_invalidation_target(&vfs, "/..").unwrap_err();
        assert_eq!(
            std::mem::discriminant(&err),
            std::mem::discriminant(&Error::InvalidArguments(String::new()))
        );
    }

    #[test]
    fn it_should_add_passthrough_backend_and_override() {
        let mut col: FsBackendCollection = Default::default();
        let cmd = FsBackendMountCmd {
            fs_type: FsBackendType::PassthroughFs,
            config: String::new(),
            mountpoint: "/tmp/mount".to_string(),
            source: "/tmp/source".to_string(),
            prefetch_files: None,
        };
        assert!(col.add("test", &cmd).is_ok());
        assert_eq!(col.0.len(), 1);
        assert!(col.0.get("test").unwrap().config.is_none());

        assert!(col.add("test", &cmd).is_ok());
        assert_eq!(col.0.len(), 1);

        col.del("missing");
        assert_eq!(col.0.len(), 1);
    }

    #[test]
    fn it_should_create_rafs_backend() {
        // === AGENTVFS LOCAL CHANGE BEGIN: keep the vendored workspace test hermetic ===
        let cache = vmm_sys_util::tempdir::TempDir::new().unwrap();
        let config = r#"
        {
            "device": {
              "backend": {
                "type": "localfs",
                "config": {
                  "dir": "../tests/texture/blobs"
                }
              },
              "cache": {
                "type": "blobcache",
                "compressed": false,
                "config": {
                  "work_dir": "CACHE_DIR"
                }
              }
            },
            "mode": "direct",
            "digest_validate": false,
            "enable_xattr": true,
            "fs_prefetch": {
              "enable": true,
              "threads_count": 10,
              "merging_size": 131072,
              "bandwidth_rate": 10485760
            }
          }"#
        .replace("CACHE_DIR", &cache.as_path().display().to_string());
        let bootstrap = "../tests/texture/bootstrap/rafs-v6-2.2.boot";
        // === AGENTVFS LOCAL CHANGE END ===
        if fs_backend_factory(&FsBackendMountCmd {
            fs_type: FsBackendType::Rafs,
            config: config.to_string(),
            mountpoint: "testmountpoint".to_string(),
            source: bootstrap.to_string(),
            prefetch_files: Some(vec!["/testfile".to_string()]),
        })
        .unwrap()
        .as_any()
        .downcast_ref::<Rafs>()
        .is_none()
        {
            panic!("failed to create rafs backend")
        }
    }
}

//! Control-plane resource limits and backpressure. These bounds cap work
//! accepted by one authority; they are not RSS or tenant-security limits.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::hash::Hash;
use crate::object_store::ObjectStore;
use crate::repository::map_cas;
use crate::working_tree::{EntryKind, WorkingTree};

pub const DEFAULT_MAX_WATCHERS: usize = 256;
pub const DEFAULT_FAN_IN_MAX_SOURCES: usize = 128;

fn blob_content_len(store: &ObjectStore, hash: &Hash) -> io::Result<u64> {
    let view = store.open_blob(hash).map_err(map_cas)?;
    if let Some(chunks) = &view.chunks {
        return chunks.iter().try_fold(0u64, |total, chunk| {
            store
                .chunk_len(chunk)
                .map_err(map_cas)
                .map(|len| total.saturating_add(len))
        });
    }
    if let Some(decoded) = &view.decoded {
        return Ok(decoded.len() as u64);
    }
    Ok(view.payload_size)
}

pub(crate) fn dirty_usage(store: &ObjectStore, tree: &WorkingTree) -> io::Result<(u64, u64)> {
    let mut entries = 0u64;
    let mut bytes = 0u64;
    let mut result = Ok(());
    tree.for_each_delta(&mut |_, entry| {
        entries = entries.saturating_add(1);
        if result.is_err() || !matches!(entry.kind, EntryKind::Blob | EntryKind::Symlink) {
            return;
        }
        match blob_content_len(store, &entry.hash) {
            Ok(len) => bytes = bytes.saturating_add(len),
            Err(error) => result = Err(error),
        }
    });
    result.map(|_| (entries, bytes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceLimits {
    pub max_workspaces: Option<usize>,
    pub max_watchers: usize,
    pub fan_in_max_sources: usize,
    pub max_dirty_entries: Option<u64>,
    pub max_dirty_bytes: Option<u64>,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_workspaces: None,
            max_watchers: DEFAULT_MAX_WATCHERS,
            fan_in_max_sources: DEFAULT_FAN_IN_MAX_SOURCES,
            max_dirty_entries: None,
            max_dirty_bytes: None,
        }
    }
}

fn invalid_limit(name: &str, value: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("agentvfs: {name} must be a nonnegative integer, got '{value}'"),
    )
}

fn parse_limit(name: &str, value: Option<std::ffi::OsString>, default: usize) -> io::Result<usize> {
    let Some(value) = value else {
        return Ok(default);
    };
    let text = value.to_string_lossy().into_owned();
    text.parse::<usize>()
        .map_err(|_| invalid_limit(name, &text))
}

fn optional_limit(value: usize) -> Option<usize> {
    (value != 0).then_some(value)
}

fn or_unlimited(value: usize) -> usize {
    if value == 0 {
        usize::MAX
    } else {
        value
    }
}

impl ResourceLimits {
    pub fn from_env() -> io::Result<Self> {
        let defaults = Self::default();
        Ok(Self {
            max_workspaces: optional_limit(parse_limit(
                "AGENTVFS_MAX_WORKSPACES",
                std::env::var_os("AGENTVFS_MAX_WORKSPACES"),
                0,
            )?),
            max_watchers: or_unlimited(parse_limit(
                "AGENTVFS_MAX_WATCHERS",
                std::env::var_os("AGENTVFS_MAX_WATCHERS"),
                defaults.max_watchers,
            )?),
            fan_in_max_sources: or_unlimited(parse_limit(
                "AGENTVFS_FAN_IN_MAX_SOURCES",
                std::env::var_os("AGENTVFS_FAN_IN_MAX_SOURCES"),
                defaults.fan_in_max_sources,
            )?),
            max_dirty_entries: optional_limit(parse_limit(
                "AGENTVFS_MAX_DIRTY_ENTRIES",
                std::env::var_os("AGENTVFS_MAX_DIRTY_ENTRIES"),
                0,
            )?)
            .map(|value| value as u64),
            max_dirty_bytes: optional_limit(parse_limit(
                "AGENTVFS_MAX_DIRTY_BYTES",
                std::env::var_os("AGENTVFS_MAX_DIRTY_BYTES"),
                0,
            )?)
            .map(|value| value as u64),
        })
    }

    pub fn check_workspace_count(&self, current: usize) -> io::Result<()> {
        if let Some(limit) = self.max_workspaces {
            if current >= limit {
                return Err(would_block(format!(
                    "workspace limit {limit} reached; detach a workspace first"
                )));
            }
        }
        Ok(())
    }

    pub fn check_fan_in_sources(&self, count: usize) -> io::Result<()> {
        if count > self.fan_in_max_sources {
            return Err(would_block(format!(
                "fan-in source count {count} exceeds limit {} (existing reports can still continue)",
                self.fan_in_max_sources
            )));
        }
        Ok(())
    }

    pub fn check_dirty(&self, entries: u64, bytes: u64) -> io::Result<()> {
        if let Some(limit) = self.max_dirty_entries {
            if entries > limit {
                return Err(would_block(format!(
                    "dirty entry count {entries} exceeds per-workspace limit {limit}"
                )));
            }
        }
        if let Some(limit) = self.max_dirty_bytes {
            if bytes > limit {
                return Err(would_block(format!(
                    "dirty bytes {bytes} exceed per-workspace limit {limit}"
                )));
            }
        }
        Ok(())
    }
}

fn would_block(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, format!("agentvfs: {message}"))
}

#[derive(Debug)]
pub struct WatchQuota {
    active: Arc<AtomicUsize>,
    limit: usize,
}

impl WatchQuota {
    pub fn new(limit: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            limit,
        }
    }

    pub fn try_acquire(&self) -> io::Result<WatchPermit> {
        let mut active = self.active.load(Ordering::Acquire);
        loop {
            if active >= self.limit {
                return Err(would_block(format!(
                    "concurrent watch limit {} reached; retry after a watch completes",
                    self.limit
                )));
            }
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(WatchPermit {
                        active: Arc::clone(&self.active),
                    })
                }
                Err(current) => active = current,
            }
        }
    }

    #[cfg(test)]
    fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
pub struct WatchPermit {
    active: Arc<AtomicUsize>,
}

impl Drop for WatchPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_and_fan_in_limits_fail_with_backpressure() {
        let limits = ResourceLimits {
            max_workspaces: Some(2),
            fan_in_max_sources: 2,
            ..ResourceLimits::default()
        };
        assert!(limits.check_workspace_count(1).is_ok());
        assert_eq!(
            limits.check_workspace_count(2).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(limits.check_fan_in_sources(2).is_ok());
        assert_eq!(
            limits.check_fan_in_sources(3).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn dirty_limits_allow_the_boundary_and_reject_overflow() {
        let limits = ResourceLimits {
            max_dirty_entries: Some(2),
            max_dirty_bytes: Some(1024),
            ..ResourceLimits::default()
        };
        assert!(limits.check_dirty(2, 1024).is_ok());
        assert_eq!(
            limits.check_dirty(3, 1024).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            limits.check_dirty(2, 1025).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn watch_permits_release_on_drop_and_never_exceed_the_cap() {
        let quota = WatchQuota::new(2);
        let first = quota.try_acquire().unwrap();
        let second = quota.try_acquire().unwrap();
        assert_eq!(quota.active(), 2);
        assert_eq!(
            quota.try_acquire().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(first);
        let third = quota.try_acquire().unwrap();
        assert_eq!(quota.active(), 2);
        drop(second);
        drop(third);
        assert_eq!(quota.active(), 0);
    }
}

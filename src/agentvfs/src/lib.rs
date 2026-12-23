//! AgentVFS Rust core: content-addressed store, working tree, tree
//! serialization. Ports src/cas/{hash,object_store,working_tree,tree_serialize}
//! to Rust per docs/superpowers/specs/2026-07-28-agentvfs-rust-core-design.md.
//!
//! Unix-only: path keys are raw bytes (Vec<u8>) because Linux filenames are
//! not necessarily UTF-8.
#![cfg(unix)]

pub mod attrs;
pub mod authority;
pub mod binary_format;
pub mod census;
pub mod census_detail;
mod children_index;
pub mod commit;
pub mod compress;
pub mod cow;
pub mod dax_dirty;
pub mod error;
pub mod fan_in;
mod fan_in_run;
pub mod hash;
mod host_watch;
pub mod host_workspace;
pub mod image_builder;
pub mod ingest;
pub mod inode_table;
pub mod inspection;
pub mod memserve;
pub mod memserve_fc;
pub mod memsnap;
pub mod memsnap_fc;
pub mod memsnap_mapped;
pub mod memsnap_prefault;
pub mod merge;
pub mod merge_plugins;
pub mod merge_policy;
pub mod merge_state;
pub mod notify;
pub mod object_store;
pub mod pack_store;
pub mod rebase;
pub mod rebase_state;
pub mod remote;
pub mod rename_detect;
pub mod repository;
pub mod resource;
pub mod retention;
mod reuse_cache;
pub mod sandbox_runtime;
pub mod sandbox_runtime_capture;
pub mod sandbox_runtime_family;
pub mod sandbox_runtime_pool;
pub mod sandbox_runtime_process;
pub mod session_state;
pub mod structured_merge;
#[cfg(test)]
mod sync_seam;
pub mod transfer;
pub mod tree_delta;
pub mod tree_serialize;
pub mod upper_harvest;
pub mod upper_restore;
pub mod vfs;
pub mod working_tree;
pub mod workspace;
pub mod workspace_session;

pub use attrs::{
    attrs_shared, decode_attrs_block, derive_inode_id, encode_attrs_block, read_attrs_block,
    read_inode_id, read_shared_id, write_attrs_block, AttrsBlock, XATTR_SHARED,
};
pub use commit::{decode_commit, encode_commit, Commit, COMMIT_TAG};
pub use error::{CasError, Result};
pub use hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash, ZERO_HASH};
pub use ingest::{encode_mode_v1, ingest_v1, ingest_v2};
pub use inode_table::{Backing, InodeTable, Node, NodeKey};
pub use object_store::{BlobHandle, ObjectStore, BLOB_PAYLOAD_OFFSET};
pub use tree_serialize::{
    deserialize_tree_entries, rebuild_working_tree, rebuild_working_tree_locked, serialize_tree_v1,
    serialize_tree_v2, serialize_working_tree_v1, serialize_working_tree_v2,
};
pub use vfs::{
    AgentVfs, AgentVfsConfigDoc, AgentVfsMountConfig, AgentVfsStatus, BlockConfig, CheckpointHandle,
};
pub use working_tree::{link_count, update_link_group, Entry, EntryKind, WorkingTree};

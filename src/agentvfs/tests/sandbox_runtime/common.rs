use std::path::PathBuf;

use agentvfs::hash::Hash;
use serde_json::Value;

pub fn fixture_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/sandbox_runtime/fixtures")
        .join(relative)
}

pub fn read_fixture(relative: &str) -> String {
    let path = fixture_path(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

pub fn json_fixture(relative: &str) -> Value {
    serde_json::from_str(&read_fixture(relative))
        .unwrap_or_else(|error| panic!("invalid JSON fixture {relative}: {error}"))
}

pub fn hash(byte: u8) -> Hash {
    Hash([byte; 32])
}

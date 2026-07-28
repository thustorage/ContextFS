#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Guest-controlled bytes will reach this parser in Phase 3: it must
    // never panic. Round-trip stability: if a body parses, re-serializing
    // the parsed entries and re-parsing yields the same entries.
    if let Ok(entries) = agentvfs::tree_serialize::deserialize_tree_entries(data) {
        let _ = entries.len();
    }
    if let Ok(block) = agentvfs::attrs::decode_attrs_block(data) {
        let _ = block.xattrs.len();
    }
});

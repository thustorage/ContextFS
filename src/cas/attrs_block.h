#pragma once
#include <cstddef>
#include <cstdint>
#include <vector>

namespace cas {

// One record in an attrs side-table block. `tag` discriminates the payload:
//   1 = xattr, 2 = device (major/minor), 3 = link_group.
struct AttrsRecord {
    uint8_t tag = 0;
    std::vector<uint8_t> payload;
};

// Summary of a parsed attrs block: the declared record count and the records.
// `count == records.size()` on success.
struct AttrsBlockInfo {
    uint32_t count = 0;
    std::vector<AttrsRecord> records;
};

// Validates and parses an attrs side-table body. Layout (v2):
//   magic[4] = b"AVAT" || count_u32_le || per record:
//     tag_u8(1=xattr,2=device,3=link_group) || len_u32_le || payload[len]
//
// Magic is compared as LITERAL BYTES. Strict bounds: any truncation, an
// unknown tag, or trailing bytes after the declared records return false.
// Keep minimal: this powers the C++ v2 read test and future inspection.
bool parse_attrs_block(const uint8_t* body, size_t len, AttrsBlockInfo& out);

} // namespace cas

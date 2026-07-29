#include "attrs_block.h"
#include <cstring>

namespace cas {

bool parse_attrs_block(const uint8_t* body, size_t len, AttrsBlockInfo& out) {
    out = AttrsBlockInfo{};
    if (len < 4 + 4) return false;
    // Magic is LITERAL BYTES, not an integer.
    static const uint8_t kMagic[4] = {'A', 'V', 'A', 'T'};
    if (std::memcmp(body, kMagic, 4) != 0) return false;

    uint32_t count;
    std::memcpy(&count, body + 4, 4);
    size_t pos = 8;
    out.count = count;
    constexpr size_t kMinRecordBytes = 1 + 4; // tag + payload length
    if (count > (len - pos) / kMinRecordBytes) return false;
    out.records.reserve(count);

    for (uint32_t i = 0; i < count; i++) {
        // tag(1) || len(4) || payload[len]
        if (pos + 1 > len) return false;
        uint8_t tag = body[pos];
        pos += 1;
        if (tag != 1 && tag != 2 && tag != 3) return false; // unknown tag
        if (pos + 4 > len) return false;
        uint32_t plen;
        std::memcpy(&plen, body + pos, 4);
        pos += 4;
        if (pos + plen > len) return false;
        AttrsRecord rec;
        rec.tag = tag;
        rec.payload.assign(body + pos, body + pos + plen);
        pos += plen;
        out.records.push_back(std::move(rec));
    }
    if (pos != len) return false; // trailing bytes
    return true;
}

} // namespace cas

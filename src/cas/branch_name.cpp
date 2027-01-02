#include "branch_name.h"

namespace cas {

namespace {

bool is_ascii_branch_char(unsigned char c) {
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
           (c >= '0' && c <= '9') || c == '-' || c == '_';
}

char to_ascii_lower(unsigned char c) {
    if (c >= 'A' && c <= 'Z') return static_cast<char>(c - 'A' + 'a');
    return static_cast<char>(c);
}

} // namespace

std::string canonical_branch_name(const std::string& name) {
    std::string lower;
    lower.reserve(name.size());
    for (char c : name) {
        lower.push_back(to_ascii_lower(static_cast<unsigned char>(c)));
    }
    return lower;
}

bool is_valid_branch_name(const std::string& name) {
    if (name.empty() || name.size() > 64) return false;
    for (char c : name) {
        if (!is_ascii_branch_char(static_cast<unsigned char>(c))) return false;
    }

    const std::string lower = canonical_branch_name(name);

    // Reserve "main" (used as the default branch) and git-convention-adjacent
    // names plus store subdirectory names case-insensitively so collisions
    // cannot occur on case-insensitive filesystems (Windows NTFS / macOS APFS)
    // and stores remain portable across platforms.
    static const char* kReserved[] = {
        "main", "head", "fetch_head", "orig_head", "merge_head",
        "refs", "objects", "tmp", "telemetry"
    };
    for (const char* reserved : kReserved) {
        if (lower == reserved) return false;
    }
    return true;
}

} // namespace cas

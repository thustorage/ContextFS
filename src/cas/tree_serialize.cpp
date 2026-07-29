#include "tree_serialize.h"
#include <algorithm>
#include <cstring>
#include <filesystem>
#include <map>
#include <sstream>

namespace cas {
namespace fs = std::filesystem;

static bool is_v1_entry_kind(EntryKind kind) {
    return kind == EntryKind::Blob || kind == EntryKind::Tree ||
           kind == EntryKind::Symlink || kind == EntryKind::Deleted;
}

std::vector<uint8_t> serialize_tree_entries(
    const std::vector<std::pair<std::string, WorkingTreeEntry>>& children) {
    auto sorted = children;
    std::sort(sorted.begin(), sorted.end(),
              [](auto& a, auto& b) { return a.first < b.first; });

    std::vector<uint8_t> buf;
    uint32_t count = sorted.size();
    buf.resize(4);
    std::memcpy(buf.data(), &count, 4);

    for (auto& [name, entry] : sorted) {
        uint16_t name_len = name.size();
        size_t pos = buf.size();
        buf.resize(pos + 2 + name_len + 4 + 1 + 32);
        std::memcpy(buf.data() + pos, &name_len, 2);
        std::memcpy(buf.data() + pos + 2, name.c_str(), name_len);
        std::memcpy(buf.data() + pos + 2 + name_len, &entry.mode, 4);
        buf[pos + 2 + name_len + 4] = static_cast<uint8_t>(entry.kind);
        std::memcpy(buf.data() + pos + 2 + name_len + 5, entry.hash.data(), 32);
    }
    return buf;
}

// Reads the count field of a v1 tree body at offset 0 (the first four bytes
// are NOT a magic on the v1 path). The v2 path is dispatched before this is
// reached, so the magic `b"AVT2"` is never interpreted as a count here.
static bool deserialize_tree_entries_v1(
    const std::vector<uint8_t>& body,
    std::vector<std::tuple<std::string, uint32_t, EntryKind, Hash,
                           uint32_t, uint32_t, Hash>>& out) {
    if (body.size() < 4) return false;
    uint32_t count;
    std::memcpy(&count, body.data(), 4);
    size_t pos = 4;
    out.clear();
    constexpr size_t kMinV1EntryBytes = 2 + 4 + 1 + 32;
    if (count > (body.size() - pos) / kMinV1EntryBytes) return false;
    out.reserve(count);
    for (uint32_t i = 0; i < count; i++) {
        if (pos + 2 > body.size()) return false;
        uint16_t name_len;
        std::memcpy(&name_len, body.data() + pos, 2);
        pos += 2;
        if (pos + name_len + 4 + 1 + 32 > body.size()) return false;
        std::string name(reinterpret_cast<const char*>(body.data() + pos), name_len);
        pos += name_len;
        uint32_t mode;
        std::memcpy(&mode, body.data() + pos, 4);
        pos += 4;
        EntryKind kind = static_cast<EntryKind>(body[pos]);
        pos += 1;
        Hash hash;
        std::memcpy(hash.data(), body.data() + pos, 32);
        pos += 32;
        // v1 has no uid/gid/attrs: fill defaults so callers see a uniform shape.
        out.emplace_back(std::move(name), mode, kind, hash, 0u, 0u, ZERO_HASH);
    }
    return true;
}

// Strict v2 reader. Layout (magic is LITERAL BYTES):
//   b"AVT2" || version_u32_le(==2) || count_u32_le || per entry:
//     name_len_u16_le || name || mode_u32 || uid_u32 || gid_u32 ||
//     kind_u8 || flags_u8(bit0=attrs) || hash_32 || [attrs_hash_32 iff bit0]
// kind discriminants: Blob=0 Tree=1 Symlink=2 Deleted=3 Device=4 Fifo=5
// Socket=6; anything else is corrupt. Reserved flag bits tolerated.
static bool deserialize_tree_entries_v2(
    const std::vector<uint8_t>& body,
    std::vector<std::tuple<std::string, uint32_t, EntryKind, Hash,
                           uint32_t, uint32_t, Hash>>& out) {
    // The dispatcher already matched the magic; re-assert as literal bytes for
    // defense-in-depth and to advance past it.
    static const uint8_t kMagic[4] = {'A', 'V', 'T', '2'};
    if (body.size() < 4 || std::memcmp(body.data(), kMagic, 4) != 0) return false;
    if (body.size() < 4 + 4 + 4) return false; // magic + version + count
    uint32_t version;
    std::memcpy(&version, body.data() + 4, 4);
    if (version != 2) return false;
    uint32_t count;
    std::memcpy(&count, body.data() + 8, 4);
    size_t pos = 12;
    out.clear();
    constexpr size_t kMinV2EntryBytes = 2 + 4 + 4 + 4 + 1 + 1 + 32;
    if (count > (body.size() - pos) / kMinV2EntryBytes) return false;
    out.reserve(count);
    for (uint32_t i = 0; i < count; i++) {
        if (pos + 2 > body.size()) return false;
        uint16_t name_len;
        std::memcpy(&name_len, body.data() + pos, 2);
        pos += 2;
        if (pos + name_len + 4 + 4 + 4 + 1 + 1 + 32 > body.size()) return false;
        std::string name(reinterpret_cast<const char*>(body.data() + pos), name_len);
        pos += name_len;
        uint32_t mode;
        std::memcpy(&mode, body.data() + pos, 4);
        pos += 4;
        uint32_t uid;
        std::memcpy(&uid, body.data() + pos, 4);
        pos += 4;
        uint32_t gid;
        std::memcpy(&gid, body.data() + pos, 4);
        pos += 4;
        uint8_t k = body[pos];
        pos += 1;
        uint8_t flags = body[pos];
        pos += 1;
        EntryKind kind;
        switch (k) {
            case 0: kind = EntryKind::Blob; break;
            case 1: kind = EntryKind::Tree; break;
            case 2: kind = EntryKind::Symlink; break;
            case 3: kind = EntryKind::Deleted; break;
            case 4: kind = EntryKind::Device; break;
            case 5: kind = EntryKind::Fifo; break;
            case 6: kind = EntryKind::Socket; break;
            default: return false; // unknown kind
        }
        Hash hash;
        std::memcpy(hash.data(), body.data() + pos, 32);
        pos += 32;
        Hash attrs = ZERO_HASH;
        if (flags & 0x01) {
            if (pos + 32 > body.size()) return false;
            std::memcpy(attrs.data(), body.data() + pos, 32);
            pos += 32;
        }
        out.emplace_back(std::move(name), mode, kind, hash, uid, gid, attrs);
    }
    if (pos != body.size()) return false; // trailing bytes
    return true;
}

// Dispatches on the first four bytes. b"AVT2" → v2; otherwise v1. The magic is
// compared as LITERAL BYTES (never as an integer): a v1 count field read as
// the magic would imply billions of entries.
bool deserialize_tree_entries(
    const std::vector<uint8_t>& body,
    std::vector<std::tuple<std::string, uint32_t, EntryKind, Hash,
                           uint32_t, uint32_t, Hash>>& out) {
    static const uint8_t kMagic[4] = {'A', 'V', 'T', '2'};
    if (body.size() >= 4 && std::memcmp(body.data(), kMagic, 4) == 0) {
        return deserialize_tree_entries_v2(body, out);
    }
    return deserialize_tree_entries_v1(body, out);
}

Hash serialize_working_tree(
    const WorkingTree& wt,
    ObjectStore& store,
    std::vector<Hash>& written_hashes,
    std::vector<Hash>* referenced_leaf_hashes,
    std::string* error) {

    std::map<std::string, std::vector<std::pair<std::string, WorkingTreeEntry>>> dirs;
    bool unsupported_v1_kind = false;
    std::string unsupported_path;
    EntryKind unsupported_kind = EntryKind::Blob;
    wt.for_each_including_deleted([&](const std::string& path, const WorkingTreeEntry& entry) {
        if (!is_v1_entry_kind(entry.kind)) {
            if (!unsupported_v1_kind) {
                unsupported_v1_kind = true;
                unsupported_path = path;
                unsupported_kind = entry.kind;
            }
            return;
        }
        if ((entry.kind == EntryKind::Blob || entry.kind == EntryKind::Symlink) &&
            entry.hash == ZERO_HASH) {
            return;
        }

        auto slash = path.rfind('/');
        std::string parent, name;
        if (slash == 0) {
            parent = "/";
            name = path.substr(1);
        } else if (slash != std::string::npos) {
            parent = path.substr(0, slash);
            name = path.substr(slash + 1);
        } else {
            parent = "/";
            name = path;
        }
        if (name.empty()) return;
        if (referenced_leaf_hashes &&
            (entry.kind == EntryKind::Blob || entry.kind == EntryKind::Symlink) &&
            entry.hash != ZERO_HASH) {
            referenced_leaf_hashes->push_back(entry.hash);
        }
        dirs[parent].push_back({name, entry});
    });
    if (unsupported_v1_kind) {
        if (error) {
            std::ostringstream os;
            os << "cannot serialize v2-only entry kind "
               << static_cast<unsigned>(unsupported_kind)
               << " in v1 tree at " << unsupported_path;
            *error = os.str();
        }
        return ZERO_HASH;
    }

    std::map<std::string, Hash> dir_hashes;

    std::vector<std::string> dir_paths;
    for (auto& [d, _] : dirs) dir_paths.push_back(d);
    wt.for_each([&](const std::string& path, const WorkingTreeEntry& entry) {
        if (entry.kind == EntryKind::Tree) {
            if (dirs.find(path) == dirs.end()) {
                dirs[path] = {};
                dir_paths.push_back(path);
            }
        }
    });
    std::sort(dir_paths.begin(), dir_paths.end(),
              [](auto& a, auto& b) { return a.size() > b.size(); });

    for (auto& dir : dir_paths) {
        auto& children = dirs[dir];
        for (auto& [name, entry] : children) {
            if (entry.kind == EntryKind::Tree) {
                std::string child_path = (dir == "/") ? ("/" + name) : (dir + "/" + name);
                auto it = dir_hashes.find(child_path);
                if (it != dir_hashes.end()) {
                    entry.hash = it->second;
                }
            }
        }
        auto body = serialize_tree_entries(children);
        Hash h = store.write_tree(body);
        if (h == ZERO_HASH) {
            if (error) {
                std::ostringstream os;
                os << "failed to write tree object for " << dir
                   << " (" << children.size() << " entries)";
                std::string store_error = store.last_error();
                if (!store_error.empty()) os << ": " << store_error;
                *error = os.str();
            }
            return ZERO_HASH;
        }
        written_hashes.push_back(h);
        dir_hashes[dir] = h;
    }

    auto it = dir_hashes.find("/");
    if (it != dir_hashes.end()) return it->second;
    auto body = serialize_tree_entries({});
    Hash h = store.write_tree(body);
    if (h == ZERO_HASH) {
        if (error) {
            std::string store_error = store.last_error();
            *error = store_error.empty()
                ? "failed to write empty root tree object"
                : "failed to write empty root tree object: " + store_error;
        }
        return ZERO_HASH;
    }
    written_hashes.push_back(h);
    return h;
}

bool rebuild_working_tree(
    const Hash& root_tree,
    ObjectStore& store,
    WorkingTree& wt,
    std::string* error) {

    WorkingTree::EntryMap scratch;

    struct DirWork {
        Hash hash;
        std::string prefix;
    };
    std::vector<DirWork> stack;
    stack.push_back({root_tree, "/"});

    while (!stack.empty()) {
        auto [hash, prefix] = stack.back();
        stack.pop_back();

        std::vector<uint8_t> body;
        if (!store.read_tree(hash, body)) {
            if (error) {
                const std::string hex = hash_to_hex(hash);
                std::error_code status_error;
                fs::file_status status = fs::symlink_status(
                    store.object_path(hash), status_error);
                if ((!status_error && status.type() == fs::file_type::not_found) ||
                    status_error == std::errc::no_such_file_or_directory) {
                    *error = "tree object missing: " + hex;
                } else if (status_error) {
                    *error = "failed to inspect tree object: " + hex + ": " +
                             status_error.message();
                } else {
                    // The path still exists, so a wrong tag, short read, or
                    // other read failure is not evidence of GC compaction.
                    *error = "tree object unreadable: " + hex;
                }
            }
            return false;
        }

        std::vector<std::tuple<std::string, uint32_t, EntryKind, Hash,
                               uint32_t, uint32_t, Hash>> entries;
        if (!deserialize_tree_entries(body, entries)) {
            if (error) *error = "corrupt tree object: " + hash_to_hex(hash);
            return false;
        }

        for (auto& [name, mode, kind, h, uid, gid, attrs] : entries) {
            std::string path = (prefix == "/") ? ("/" + name) : (prefix + "/" + name);
            scratch[path] = {kind, h, mode, uid, gid, attrs};
            if (kind == EntryKind::Tree) {
                stack.push_back({h, path});
            }
        }
    }

    wt.set_base(std::move(scratch));
    return true;
}

} // namespace cas

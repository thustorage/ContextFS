// cas-digest: conformance oracle. Ingests a directory into the CAS and
// prints the v1 root tree hash, or dumps an entry listing for a stored tree.
// Usage:
//   cas-digest --v1 [--store DIR] [--apply OPS] <dir>
//   cas-digest --v1 --rebuild <hex> --store DIR --dump
#include "bootstrap.h"
#include "hash.h"
#include "inode_map.h"
#include "object_store.h"
#include "tree_serialize.h"
#include "working_tree.h"

#include <chrono>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <system_error>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

using namespace cas;

namespace {

// `mkdtemp` is POSIX-only.  The oracle is part of the default CMake build,
// including the Windows job, so create a uniquely named directory through the
// C++17 filesystem API instead.  `create_directory` is atomic for a candidate
// path; retrying handles the (unlikely) timestamp collision without relying on
// a platform-specific process-id API.
struct TempDirectory {
    std::filesystem::path path;

    ~TempDirectory() {
        if (!path.empty()) {
            std::error_code ec;
            std::filesystem::remove_all(path, ec);
        }
    }
};

static std::filesystem::path make_temp_directory() {
    std::error_code ec;
    const auto base = std::filesystem::temp_directory_path(ec);
    if (ec) return {};

    const auto nonce = static_cast<unsigned long long>(
        std::chrono::high_resolution_clock::now().time_since_epoch().count());
    for (unsigned int attempt = 0; attempt < 100; ++attempt) {
        const auto candidate = base /
            ("cas-digest-" + std::to_string(nonce) + "-" +
             std::to_string(attempt));
        ec.clear();
        if (std::filesystem::create_directory(candidate, ec)) return candidate;
        // Some standard-library implementations report an existing directory
        // as `false` with a clear error_code, while others set file_exists.
        if (!ec || ec == std::errc::file_exists) continue;
        return {};
    }
    return {};
}

} // namespace

static int usage() {
    std::fprintf(stderr,
        "usage: cas-digest --v1 [--store DIR] [--apply OPS] <dir>\n"
        "       cas-digest --v1 --rebuild <hex> --store DIR --dump\n");
    return 2;
}

static void apply_ops(const std::string& ops_path, ObjectStore& store,
                      WorkingTree& wt) {
    std::ifstream in(ops_path);
    std::string line;
    while (std::getline(in, line)) {
        if (line.empty()) continue;
        std::istringstream ss(line);
        std::string op;
        ss >> op;
        if (op == "write") {
            std::string path;
            ss >> path;
            std::string content;
            std::getline(ss, content);
            if (!content.empty() && content[0] == ' ') content.erase(0, 1);
            Hash h = store.write_blob(
                reinterpret_cast<const uint8_t*>(content.data()),
                content.size());
            wt.insert(path, {EntryKind::Blob, h, 0100644u});
        } else if (op == "remove") {
            std::string path;
            ss >> path;
            wt.remove(path);
        } else if (op == "rename") {
            std::string a, b;
            ss >> a >> b;
            wt.rename_entry(a, b);
        }
    }
}

static void dump(WorkingTree& wt) {
    wt.for_each_including_deleted([](const std::string& path,
                                     const WorkingTreeEntry& e) {
        char hex8[9];
        std::snprintf(hex8, sizeof hex8, "%02x%02x%02x%02x",
                      e.hash[0], e.hash[1], e.hash[2], e.hash[3]);
        std::printf("%s %d %o %s\n", hex8, static_cast<int>(e.kind),
                    e.mode, path.c_str());
    });
}

int main(int argc, char** argv) {
    std::string store_dir, ops, rebuild_hex, src;
    bool dump_mode = false;
    for (int i = 1; i < argc; i++) {
        std::string a = argv[i];
        if (a == "--v1") { /* only mode supported by the C++ side */ }
        else if (a == "--store" && i + 1 < argc) store_dir = argv[++i];
        else if (a == "--apply" && i + 1 < argc) ops = argv[++i];
        else if (a == "--rebuild" && i + 1 < argc) rebuild_hex = argv[++i];
        else if (a == "--dump") dump_mode = true;
        else if (!a.empty() && a[0] != '-') src = a;
        else return usage();
    }
    TempDirectory temp_store;
    if (store_dir.empty()) {
        temp_store.path = make_temp_directory();
        if (temp_store.path.empty()) return 1;
        store_dir = temp_store.path.string();
    }
    ObjectStore store(store_dir);
    if (!store.init_layout()) {
        std::fprintf(stderr, "init_layout: %s\n", store.last_error().c_str());
        return 1;
    }
    WorkingTree wt;

    if (!rebuild_hex.empty()) {
        Hash root;
        if (!hex_to_hash_strict(rebuild_hex.c_str(), root)) return usage();
        std::string error;
        if (!rebuild_working_tree(root, store, wt, &error)) {
            std::fprintf(stderr, "rebuild: %s\n", error.c_str());
            return 1;
        }
        dump(wt);
        return 0;
    }

    if (src.empty()) return usage();
    InodeMap im;
    std::mutex checkpoint_mu;
    {
        Bootstrap bs(src, store, wt, im, checkpoint_mu);
        bs.start_background();
        while (bs.pending())
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        bs.stop_background();
    }
    if (!ops.empty()) apply_ops(ops, store, wt);

    if (dump_mode) {
        dump(wt);
        return 0;
    }
    std::vector<Hash> written;
    std::string error;
    Hash root = serialize_working_tree(wt, store, written, nullptr, &error);
    if (root == ZERO_HASH) {
        std::fprintf(stderr, "serialize: %s\n", error.c_str());
        return 1;
    }
    std::printf("%s\n", hash_to_hex(root).c_str());
    return 0;
}

#include "branch_mount.h"
#include "branch_name.h"
#include "daemon.h"
#include "commit.h"
#include <filesystem>
#include <set>
#ifdef _WIN32
#include <windows.h>
#else
#include <fcntl.h>
#include <sys/file.h>
#include <unistd.h>
#endif

namespace cas {
namespace fs = std::filesystem;

StoreLease::~StoreLease() {
#ifdef _WIN32
    if (handle_) CloseHandle(handle_);
#else
    if (fd_ >= 0) close(fd_);
#endif
}

bool StoreLease::acquire(const std::string& root) {
    std::error_code ec;
    fs::create_directories(root, ec);
    if (ec) return false;
    auto file = fs::path(root) / "daemon.lock";
#ifdef _WIN32
    auto h = CreateFileW(file.c_str(), GENERIC_WRITE, 0, nullptr, OPEN_ALWAYS,
                         FILE_ATTRIBUTE_NORMAL, nullptr);
    if (h == INVALID_HANDLE_VALUE) return false;
    handle_ = h;
    return true;
#else
    fd_ = open(file.c_str(), O_CREAT | O_RDWR | O_CLOEXEC, 0600);
    return fd_ >= 0 && flock(fd_, LOCK_EX | LOCK_NB) == 0;
#endif
}

static std::string folded(std::string s) {
    for (char& c : s) if (c >= 'A' && c <= 'Z') c += 'a' - 'A';
    return s;
}

static std::string canonical_key(std::string path) {
#ifdef _WIN32
    if (path.size() == 2 && path[1] == ':') path += "/";
#endif
    auto key = folded(fs::weakly_canonical(fs::absolute(path)).generic_string());
    if (key.empty()) throw fs::filesystem_error("empty mount path", std::make_error_code(std::errc::invalid_argument));
    if (key.back() != '/') key += '/';
    return key;
}

bool MountPlan::prepare(Daemon& d, const std::string& main_path,
                        const std::vector<std::string>& specs, std::string& error) {
    volumes = {{&d, d.main_branch(), main_path}};
    auto bs = std::make_unique<Bootstrap>(d.source_root(), d.store(), d.working_tree(),
                                          d.inode_map(), d.checkpoint_mutex());
    if (specs.empty()) {
        bs->ensure_path("/");
        bs->start_background();
        d.set_bootstrap(std::move(bs));
        return true;
    }

    std::set<std::string> names{"main"};
    std::vector<std::string> paths;
    std::vector<std::string> requested;
    try {
        auto add_path = [&](const std::string& path) {
            auto key = canonical_key(path);
            for (const auto& other : paths)
                if (key.find(other) == 0 || other.find(key) == 0) return false;
            paths.push_back(key);
            return true;
        };
        auto source = canonical_key(d.source_root());
        auto store = canonical_key(d.store_root());
        if ((store.find(source) == 0 && store != source + ".agentvfs-store/") ||
            source.find(store) == 0) {
            error = "use the default .agentvfs-store or a store outside the source";
            return false;
        }
        paths = {source, store};
        if (!add_path(main_path)) {
            error = "main mount overlaps source or store";
            return false;
        }
        for (const auto& spec : specs) {
            auto pos = spec.find('=');
            auto name = spec.substr(0, pos);
            if (pos == std::string::npos || pos + 1 == spec.size() ||
                !is_valid_branch_name(name) || !names.insert(folded(name)).second ||
                !add_path(spec.substr(pos + 1))) {
                error = "invalid, duplicate or overlapping branch mount: " + spec;
                return false;
            }
            requested.push_back(name);
            volumes.push_back({&d, nullptr, spec.substr(pos + 1)});
        }
    } catch (const fs::filesystem_error& ex) {
        error = ex.what();
        return false;
    }

    // A new store starts with an empty placeholder commit. Import once before
    // cloning so every branch has the same durable parent, even after restart.
    Hash head;
    std::vector<uint8_t> body;
    CommitData cd;
    if (!d.refs().read_main(head) || !d.store().read_commit(head, body) ||
        !deserialize_commit(body, cd)) {
        error = "cannot read main commit";
        return false;
    }
    std::error_code ec;
    fs::create_directories(fs::path(d.store_root()) / "exports" / "refs", ec);
    if (ec) { error = ec.message(); return false; }
    Refs exports(d.store_root() + "/exports");
    if (cd.parents.empty() && cd.label == "initial") {
        if (!bs->run_synchronously()) {
            error = "source import incomplete";
            return false;
        }
        auto result = d.checkpoint_branch_by_name("main", "mount-base");
        if (!result.ok) { error = result.error; return false; }
        head = result.commit_hash;
    }
    // Keep the first common ancestor as a three-way export baseline.
    // Never infer it from live source files on restart.
    Hash base;
    const bool existing = fs::exists(fs::path(d.store_root()) / "exports" / "refs" / ".base", ec);
    if (ec || (existing ? !exports.read_ref(".base", base)
                        : !exports.write_ref(".base", head, d.store().tmp_dir()))) {
        error = "cannot record export base";
        return false;
    }
    for (size_t i = 0; i < requested.size(); ++i) {
        auto& name = requested[i];
        auto br = d.branch_by_name(name);
        if (!br && d.create_branch(name, "main") != UINT32_MAX)
            br = d.branch_by_name(name);
        if (!br) { error = "cannot load or create branch: " + name; return false; }
        d.pin_mount(name);
        volumes[i + 1].branch = std::move(br);
    }
    return true;
}
}

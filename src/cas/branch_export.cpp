#include "daemon.h"
#include <algorithm>
#include <set>
#include <filesystem>
#include <fstream>
#include <random>
#include <stdexcept>
#ifdef _WIN32
#include <windows.h>
#endif

namespace cas {
namespace {
namespace fs = std::filesystem;
using Entry = std::optional<WorkingTreeEntry>;

bool equal(const Entry& a, const Entry& b) {
    if (!a || !b) return !a && !b;
    return a->kind == b->kind && a->mode == b->mode &&
           (a->kind == EntryKind::Tree || a->hash == b->hash);
}

// Do not let a virtual name select a device, alternate stream, parent or
// private store. Never descend through a source symlink or junction.
fs::path destination(const fs::path& root, const std::string& path) {
    if (path.size() < 2 || path[0] != '/' || path.find_first_of("\\:") != std::string::npos ||
        path.find('\0') != std::string::npos || path.find("//") != std::string::npos)
        throw std::runtime_error("unsafe export path: " + path);
    fs::path out = root;
    for (const auto& part : fs::path(path.substr(1))) {
        auto key = part.string();
        for (char& c : key) if (c >= 'A' && c <= 'Z') c += 'a' - 'A';
        if (key.empty() || key.back() == '.' || key.back() == ' ' ||
            key == ".agentvfs-store" || key == ".agentvfs-control")
            throw std::runtime_error("reserved export path: " + path);
#ifdef _WIN32
        auto stem = key.substr(0, key.find('.'));
        if (stem == "con" || stem == "prn" || stem == "aux" || stem == "nul" ||
            (stem.size() == 4 && (stem.substr(0,3) == "com" || stem.substr(0,3) == "lpt")))
            throw std::runtime_error("device path: " + path);
        auto attrs = GetFileAttributesW(out.c_str());
        if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT))
            throw std::runtime_error("reparse point in export path: " + path);
#endif
        if (fs::is_symlink(fs::symlink_status(out)))
            throw std::runtime_error("symlink in export path: " + path);
        out /= part;
    }
    return out;
}

struct Change {
    std::string path;
    Entry before, after;
    fs::path staged, backup;
    bool saved = false, installed = false;
};

// A source editor may have saved after the three-way comparison. Compare
// the moved file again before replacing it, while the backup is recoverable.
bool unchanged(ObjectStore& store, const Change& change) {
    auto st = fs::symlink_status(change.backup);
    if (change.before->kind == EntryKind::Tree)
        return fs::is_directory(st) && fs::is_empty(change.backup);
    std::vector<uint8_t> expected;
    if (!store.read_blob(change.before->hash, expected)) return false;
    if (change.before->kind == EntryKind::Symlink)
        return fs::is_symlink(st) && fs::read_symlink(change.backup).string() ==
               std::string(expected.begin(), expected.end());
    if (!fs::is_regular_file(st) || fs::file_size(change.backup) != expected.size()) return false;
    std::ifstream in(change.backup, std::ios::binary);
    char buf[16384];
    for (size_t offset = 0; offset < expected.size();) {
        size_t len = (std::min)(sizeof(buf), expected.size() - offset);
        if (!in.read(buf, len) || std::memcmp(buf, expected.data() + offset, len) != 0)
            return false;
        offset += len;
    }
    return in && in.peek() == std::char_traits<char>::eof();
}

void apply(ObjectStore& store, const fs::path& root, std::vector<Change>& changes) {
    if (changes.empty()) return;
    auto tmp = root / (".agentvfs-export-" + std::to_string(std::random_device{}()));
    if (!fs::create_directory(tmp)) throw std::runtime_error("cannot stage export");
    try {
        size_t i = 0;
        for (auto& c : changes) {
            auto id = std::to_string(i++);
            c.backup = tmp / ("old-" + id);
            c.staged = tmp / ("new-" + id);
            if (!c.after || c.after->kind == EntryKind::Tree) continue;
            std::vector<uint8_t> bytes;
            if (!store.read_blob(c.after->hash, bytes))
                throw std::runtime_error("unreadable export blob: " + c.path);
            if (c.after->kind == EntryKind::Symlink) {
                fs::create_symlink(std::string(bytes.begin(), bytes.end()), c.staged);
            } else {
                std::ofstream out;
                out.exceptions(std::ios::failbit | std::ios::badbit);
                out.open(c.staged, std::ios::binary);
                if (!bytes.empty()) out.write(reinterpret_cast<const char*>(bytes.data()), bytes.size());
                out.close();
                fs::permissions(c.staged, static_cast<fs::perms>(c.after->mode & 0777));
            }
        }
        // Move only individual leaves and empty directories. Never recursively
        // remove a source directory containing an untracked or special file.
        for (auto it = changes.rbegin(); it != changes.rend(); ++it) {
            auto& c = *it;
            if (!c.before) continue;
            auto dst = destination(root, c.path);
            if (c.before->kind == EntryKind::Tree && !fs::is_empty(dst))
                throw std::runtime_error("nonempty directory: " + c.path);
            fs::rename(dst, c.backup);
            c.saved = true;
            if (!unchanged(store, c))
                throw std::runtime_error("source changed during export: " + c.path);
        }
        for (auto& c : changes) {
            if (!c.after) continue;
            auto dst = destination(root, c.path);
            if (fs::exists(fs::symlink_status(dst)))
                throw std::runtime_error("export destination exists: " + c.path);
            if (c.after->kind == EntryKind::Tree) {
                if (!fs::create_directory(dst)) throw std::runtime_error("mkdir: " + c.path);
            } else fs::rename(c.staged, dst);
            c.installed = true;
        }
#ifndef _WIN32
        for (auto it = changes.rbegin(); it != changes.rend(); ++it)
            if (it->installed && it->after->kind == EntryKind::Tree)
                fs::permissions(destination(root, it->path),
                                static_cast<fs::perms>(it->after->mode & 0777));
#endif
    } catch (...) {
        try {
            for (auto it = changes.rbegin(); it != changes.rend(); ++it)
                if (it->installed) fs::remove(destination(root, it->path));
            for (auto& c : changes)
                if (c.saved) {
                    auto dst = destination(root, c.path);
                    if (fs::exists(fs::symlink_status(dst)))
                        throw std::runtime_error("source recreated during export");
                    fs::rename(c.backup, dst);
                }
            fs::remove_all(tmp);
        } catch (...) {
            throw std::runtime_error("export recovery incomplete; inspect " + tmp.string());
        }
        throw;
    }
    fs::remove_all(tmp);
}
} // namespace

CheckpointResult Daemon::export_branch(const std::string& name, bool dry_run,
                                       size_t* changed_paths) {
    std::lock_guard<std::recursive_mutex> publish(gc_publish_mu_);
    if (mounted_.empty() || (name != "main" && !mounted_.count(name)))
        return {false, ZERO_HASH, "export requires a mounted branch in multi-volume mode"};
    try {
        Refs exports(store_root_ + "/exports");
        Hash base_hash;
        const auto ref = fs::exists(fs::path(store_root_) / "exports" / "refs" / name)
                             ? name : ".base";
        if (!exports.read_ref(ref, base_hash))
            throw std::runtime_error("missing export baseline");
        WorkingTree base, current;
        CommitData cd;
        std::string error;
        if (!load_commit_tree(store_, base_hash, base, cd, error))
            throw std::runtime_error(error);

        auto br = branch_by_name(name);
        if (!br) throw std::runtime_error("unknown branch");
        WorkingTree snapshot;
        {
            std::lock_guard<std::mutex> lk(br->checkpoint_mu);
            if (!flush_fhs_for_branch(br->branch_id, br->wt))
                throw std::runtime_error("export flush failed");
            snapshot = br->wt.clone();
        }
        std::mutex mu;
        Bootstrap scan(source_root_, store_, current, inode_map_, mu);
        if (!scan.run_synchronously()) throw std::runtime_error("source scan incomplete");
#ifdef _WIN32
        // WinFsp exposes no POSIX mode bits. CRT permissions reconstructed
        // from an exported file cannot reproduce the original 0644/0755.
        auto normalize = [](WorkingTree& tree) {
            WorkingTree::EntryMap entries;
            tree.for_each_including_deleted([&](const std::string& p, WorkingTreeEntry e) {
                if (e.kind != EntryKind::Deleted)
                    e.mode = (e.mode & ~0777u) | ((e.mode & 0200) ? 0777u : 0555u);
                entries.emplace(p, e);
            });
            tree.set_base(std::move(entries));
        };
        normalize(base);
        normalize(current);
        auto comparable = snapshot.clone();
        normalize(comparable);
        auto merged = merge_trees(base, comparable, current);
#else
        auto merged = merge_trees(base, snapshot, current);
#endif
        if (!merged.ok) throw std::runtime_error("source conflict: " + merged.conflicts.front());

        std::set<std::string> paths;
        auto collect = [&](const std::string& p, const WorkingTreeEntry&) { paths.insert(p); };
        current.for_each(collect);
        merged.merged.for_each(collect);
        auto root = fs::canonical(source_root_);
        std::vector<Change> changes;
        for (auto& path : paths) {
            auto before = current.lookup(path), after = merged.merged.lookup(path);
            if (equal(before, after)) continue;
            if (before && after && before->kind == EntryKind::Tree &&
                after->kind == EntryKind::Tree)
                throw std::runtime_error("directory permission changes unsupported: " + path);
            destination(root, path);
            changes.push_back({path, before, after, {}, {}});
        }
        if (changed_paths) *changed_paths = changes.size();
        if (dry_run) return {true, base_hash, ""};
        // Publish exactly the frozen tree, not a later concurrent write.
        auto result = cm_.checkpoint("export", session_id_, policy_version_.load(),
                                     br->checkpoint_mu, snapshot, [] { return true; }, name);
        if (!result.ok) return result;
        apply(store_, root, changes);
        if (!exports.write_ref(name, result.commit_hash, store_.tmp_dir()))
            throw std::runtime_error("export applied but baseline update failed");
        return result;
    } catch (const std::exception& ex) {
        return {false, ZERO_HASH, ex.what()};
    }
}
} // namespace cas

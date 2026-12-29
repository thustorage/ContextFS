#include "branch_mount.h"
#include "daemon.h"
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <random>
#include <thread>

using namespace cas;
namespace fs = std::filesystem;
#define CHECK(x) do { if (!(x)) { std::fprintf(stderr, "failed at %d: %s\n", __LINE__, #x); std::abort(); } } while (0)

int main() {
    auto root = fs::temp_directory_path() / ("avfs-mount-" + std::to_string(std::random_device{}()));
    auto src = root / "source";
    auto store = (root / "store").string();
    auto main_path = (root / "main").string();
    auto a = (root / "a").string();
    auto b = (root / "b").string();
    std::vector<std::string> specs{"alice=" + a, "bob=" + b};
    fs::create_directories(src / "dir");
    std::ofstream(src / "dir" / "data") << "base";
    std::ofstream(src / "remove") << "old";
    std::string error;
    {
        StoreLease lease, second;
        CHECK(lease.acquire(store));
        CHECK(!second.acquire(store));
        Daemon d(src.string(), main_path, store);
        CHECK(d.initialize());
        MountPlan plan;
        CHECK(!plan.prepare(d, main_path, {"alice=" + a, "alice=" + b}, error));
        CHECK(!plan.prepare(d, main_path, {"alice=" + a, "bob=" + a + "/child"}, error));
        CHECK(!plan.prepare(d, main_path, {"../escape=" + a}, error));
        CHECK(!plan.prepare(d, main_path, {"alice=" + src.string()}, error));
        CHECK(plan.prepare(d, main_path, specs, error));
        CHECK(plan.volumes.size() == 3);
        CHECK(!d.delete_branch("alice"));
        CHECK(d.main_branch()->wt.base_shared_count() >= 3);
        auto alice = plan.volumes[1].branch, bob = plan.volumes[2].branch;
        CHECK(alice != bob && alice->branch_id != bob->branch_id);
        auto base = alice->wt.lookup("/dir/data")->hash;
        CHECK(base == bob->wt.lookup("/dir/data")->hash);
        auto writer = [&](std::shared_ptr<BranchContext> br, uint8_t byte) {
            for (int i = 0; i < 8; ++i) {
                {
                    std::lock_guard<std::mutex> lk(br->checkpoint_mu);
                    auto blob = d.store().write_blob(std::vector<uint8_t>{byte, uint8_t('0' + i)});
                    CHECK(blob != ZERO_HASH);
                    br->wt.insert("/dir/data", {EntryKind::Blob, blob, 0100644});
                }
                CHECK(d.checkpoint_branch(br, "save").ok);
            }
        };
        std::thread ta(writer, alice, 'A'), tb(writer, bob, 'B');
        GcPolicy policy;
        policy.keep_last = 1;
        CHECK(d.run_gc(policy).ok);
        ta.join();
        tb.join();
        CHECK(d.working_tree().lookup("/dir/data")->hash == base);
        CHECK(alice->wt.lookup("/dir/data")->hash != bob->wt.lookup("/dir/data")->hash);
        alice->wt.remove("/remove");
        std::ofstream(src / "unrelated") << "local";
        size_t changed = 0;
        CHECK(d.export_branch("alice", true, &changed).ok);
        CHECK(changed == 2);
        CHECK(fs::exists(src / "remove"));
        auto exported = d.export_branch("alice", false);
        if (!exported.ok) std::fprintf(stderr, "%s\n", exported.error.c_str());
        CHECK(exported.ok);
        CHECK(!fs::exists(src / "remove"));
        CHECK(fs::exists(src / "unrelated"));
        CHECK(!d.export_branch("bob", false).ok);
        CHECK(d.run_gc(policy).ok);
    }
    {
        StoreLease lease;
        CHECK(lease.acquire(store));
        Daemon d(src.string(), main_path, store);
        CHECK(d.initialize());
        MountPlan plan;
        CHECK(plan.prepare(d, main_path, specs, error));
        CHECK(!plan.volumes[1].branch->wt.lookup("/remove"));
        CHECK(plan.volumes[2].branch->wt.lookup("/remove"));
        auto& wt = plan.volumes[1].branch->wt;
        wt.remove("/dir/data");
        auto exported = d.export_branch("alice", false);
        if (!exported.ok) std::fprintf(stderr, "%s\n", exported.error.c_str());
        CHECK(exported.ok);
        CHECK(!fs::exists(src / "dir" / "data"));
        // A concurrently added source file must survive a failed recursive delete.
#ifndef _WIN32
        std::ofstream(src / "dir" / "extra") << "preserve";
        wt.remove("/dir");
        CHECK(!d.export_branch("alice", false).ok);
        CHECK(fs::exists(src / "dir" / "extra"));
        fs::remove(src / "dir" / "extra");
#endif
        wt.insert("/../escape", {EntryKind::Tree, ZERO_HASH, 040755});
        CHECK(!d.export_branch("alice", false).ok);
        CHECK(!fs::exists(root / "escape"));
    }
    fs::remove_all(root);
}

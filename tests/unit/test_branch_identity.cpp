#include "branch_name.h"
#include "daemon.h"
#include "refs.h"

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <future>
#include <string>
#include <thread>

namespace fs = std::filesystem;
using namespace cas;

// assert() is compiled out under -DNDEBUG; use REQUIRE for calls with side effects.
#define REQUIRE(expr) do { if (!(expr)) { \
    std::fprintf(stderr, "REQUIRE failed: %s (%s:%d)\n", #expr, __FILE__, __LINE__); \
    std::abort(); } } while (0)

struct TempStore {
    fs::path root;
    std::string src;
    std::string mnt;
    std::string sto;

    explicit TempStore(const char* tag) {
        auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
        root = fs::temp_directory_path() /
               (std::string("agentvfs-branch-identity-") + tag + "-" + std::to_string(stamp));
        std::error_code ec;
        fs::create_directories(root / "source", ec);
        fs::create_directories(root / "mount", ec);
        fs::create_directories(root / "store", ec);
        REQUIRE(!ec);
        std::ofstream(root / "source" / "hello.txt") << "hello\n";
        src = (root / "source").string();
        mnt = (root / "mount").string();
        sto = (root / "store").string();
    }

    ~TempStore() {
        std::error_code ec;
        for (auto it = fs::recursive_directory_iterator(root, ec);
             it != fs::recursive_directory_iterator(); ++it) {
            fs::permissions(it->path(), fs::perms::owner_write,
                            fs::perm_options::add, ec);
        }
        fs::remove_all(root, ec);
    }
};

static void test_case_insensitive_create_and_lookup() {
    TempStore tmp("create-lookup");
    Daemon d(tmp.src, tmp.mnt, tmp.sto);
    REQUIRE(d.initialize());

    // 1. Create 'feature', then reject 'FEATURE' and 'Feature'.
    REQUIRE(d.create_branch("feature", "main") != UINT32_MAX);
    REQUIRE(d.create_branch("FEATURE", "main") == UINT32_MAX);
    REQUIRE(d.create_branch("Feature", "main") == UINT32_MAX);

    // 2. Reverse order: create 'Dev', then reject 'dev'.
    REQUIRE(d.create_branch("Dev", "main") != UINT32_MAX);
    REQUIRE(d.create_branch("dev", "main") == UINT32_MAX);

    // 3. Lookup by differently-cased names preserves original display names.
    auto feat = d.branch_by_name("FEATURE");
    REQUIRE(feat != nullptr && feat->name == "feature");
    auto dev = d.branch_by_name("dev");
    REQUIRE(dev != nullptr && dev->name == "Dev");

    // 4. Branch creation from a differently-cased source name succeeds and
    //    leaves no stale reservation after earlier failed duplicate attempts.
    REQUIRE(d.create_branch("FromDev", "DEV") != UINT32_MAX);
    auto from_dev = d.branch_by_name("fromdev");
    REQUIRE(from_dev != nullptr && from_dev->name == "FromDev");
}

static void test_concurrent_case_collision() {
    TempStore tmp("concurrent");
    Daemon d(tmp.src, tmp.mnt, tmp.sto);
    REQUIRE(d.initialize());

    std::atomic<int> go{0};
    auto f1 = std::async(std::launch::async, [&] {
        while (!go.load()) std::this_thread::yield();
        return d.create_branch("Alpha", "main");
    });
    auto f2 = std::async(std::launch::async, [&] {
        while (!go.load()) std::this_thread::yield();
        return d.create_branch("ALPHA", "main");
    });
    go.store(1);

    uint32_t r1 = f1.get();
    uint32_t r2 = f2.get();
    int successes = (r1 != UINT32_MAX ? 1 : 0) + (r2 != UINT32_MAX ? 1 : 0);
    REQUIRE(successes == 1);

    // A subsequent differently-cased duplicate must still be rejected.
    REQUIRE(d.create_branch("alpha", "main") == UINT32_MAX);
    REQUIRE(d.branch_by_name("aLpHa") != nullptr);
}

static void test_delete_recreate_and_main_protection() {
    TempStore tmp("delete-main");
    Daemon d(tmp.src, tmp.mnt, tmp.sto);
    REQUIRE(d.initialize());

    // Protecting 'main' through Daemon and direct Refs API.
    REQUIRE(!d.delete_branch("MAIN"));
    REQUIRE(!d.delete_branch("Main"));
    REQUIRE(!d.delete_branch("mAiN"));
    REQUIRE(!d.delete_branch("main"));
    REQUIRE(!d.refs().remove_ref("MAIN"));
    REQUIRE(!d.refs().remove_ref("Main"));
    REQUIRE(!d.refs().remove_ref("mAiN"));
    REQUIRE(!d.refs().remove_ref("main"));
    Hash main_hash{};
    REQUIRE(d.refs().read_ref("main", main_hash));

    // Delete via case variant clears canonical entry and allows recreation.
    REQUIRE(d.create_branch("MyBranch", "main") != UINT32_MAX);
    REQUIRE(d.delete_branch("mybranch"));
    REQUIRE(d.branch_by_name("MyBranch") == nullptr);
    REQUIRE(d.branch_by_name("mybranch") == nullptr);
    REQUIRE(d.create_branch("MYBRANCH", "main") != UINT32_MAX);
    auto recreated = d.branch_by_name("mybranch");
    REQUIRE(recreated != nullptr && recreated->name == "MYBRANCH");
}

static void test_restart_preserves_unique_identities() {
    TempStore tmp("restart");
    {
        Daemon d1(tmp.src, tmp.mnt, tmp.sto);
        REQUIRE(d1.initialize());
        REQUIRE(d1.create_branch("feature", "main") != UINT32_MAX);
        REQUIRE(d1.create_branch("Dev", "main") != UINT32_MAX);
    }

    Daemon d2(tmp.src, tmp.mnt, tmp.sto);
    REQUIRE(d2.initialize());

    auto feat = d2.branch_by_name("FEATURE");
    REQUIRE(feat != nullptr && feat->name == "feature");
    auto dev = d2.branch_by_name("dev");
    REQUIRE(dev != nullptr && dev->name == "Dev");
    REQUIRE(d2.create_branch("FEATURE", "main") == UINT32_MAX);
    REQUIRE(d2.create_branch("dev", "main") == UINT32_MAX);
    REQUIRE(!d2.delete_branch("MAIN"));
}

int main() {
    test_case_insensitive_create_and_lookup();
    test_concurrent_case_collision();
    test_delete_recreate_and_main_protection();
    test_restart_preserves_unique_identities();
    std::printf("ALL cas_test_branch_identity checks passed\n");
    return 0;
}

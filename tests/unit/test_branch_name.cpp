#include <cstdio>
#include <filesystem>
#include <string>
#include "branch_name.h"
#include "refs.h"

namespace fs = std::filesystem;

static int g_failures = 0;

static void check(bool cond, const char* label) {
    if (!cond) {
        std::fprintf(stderr, "FAIL: %s\n", label);
        ++g_failures;
    }
}

static cas::Hash make_hash(uint8_t fill) {
    cas::Hash h{};
    h.fill(fill);
    return h;
}

static void test_refs_main_case_protection() {
    auto root = fs::temp_directory_path() / "contextfs_test_branch_name_refs";
    std::error_code ec;
    fs::remove_all(root, ec);
    fs::create_directories(root / "refs", ec);
    fs::create_directories(root / "tmp", ec);

    cas::Refs refs(root.string());
    const std::string tmp_dir = (root / "tmp").string();
    const cas::Hash h_main = make_hash(0xAB);

    check(refs.write_ref("main", h_main, tmp_dir), "write_ref(main)");
    check(!refs.remove_ref("main"), "remove_ref(main) rejected");
    check(!refs.remove_ref("MAIN"), "remove_ref(MAIN) rejected");
    check(!refs.remove_ref("Main"), "remove_ref(Main) rejected");
    check(!refs.remove_ref("mAiN"), "remove_ref(mAiN) rejected");

    cas::Hash read_back{};
    check(refs.read_ref("main", read_back), "main ref still exists after MAIN delete attempts");
    check(read_back == h_main, "main ref hash intact after MAIN delete attempts");

    // Non-main branch ref can still be removed normally.
    const cas::Hash h_feat = make_hash(0xCD);
    check(refs.write_ref("feature-1", h_feat, tmp_dir), "write_ref(feature-1)");
    check(refs.remove_ref("feature-1"), "remove_ref(feature-1) succeeds");
    check(!refs.read_ref("feature-1", read_back), "feature-1 ref removed");

    fs::remove_all(root, ec);
}

int main() {
    // canonical_branch_name
    check(cas::canonical_branch_name("MAIN") == "main", "canonical MAIN");
    check(cas::canonical_branch_name("Feature-1") == "feature-1", "canonical Feature-1");
    check(cas::canonical_branch_name("HEAD_backup") == "head_backup", "canonical HEAD_backup");
    check(cas::canonical_branch_name("") == "", "canonical empty");

    // Valid branch names (including prefixes/suffixes of reserved names).
    check(cas::is_valid_branch_name("feature-1"), "feature-1");
    check(cas::is_valid_branch_name("agent_branch_2"), "agent_branch_2");
    check(cas::is_valid_branch_name("main2"), "main2");
    check(cas::is_valid_branch_name("my-main"), "my-main");
    check(cas::is_valid_branch_name("main_work"), "main_work");
    check(cas::is_valid_branch_name("HEAD_backup"), "HEAD_backup");
    check(cas::is_valid_branch_name("refs-v2"), "refs-v2");
    check(cas::is_valid_branch_name(std::string(64, 'a')), "max length 64");

    // Length and character boundaries.
    check(!cas::is_valid_branch_name(""), "empty");
    check(!cas::is_valid_branch_name(std::string(65, 'a')), "length 65");
    check(!cas::is_valid_branch_name("bad/name"), "slash");
    check(!cas::is_valid_branch_name("bad name"), "space");
    check(!cas::is_valid_branch_name("bad.name"), "dot");
    check(!cas::is_valid_branch_name("bad\\name"), "backslash");
    check(!cas::is_valid_branch_name("caf\xC3\xA9"), "non-ascii utf8");

    // Exact reserved names.
    const char* exact_reserved[] = {
        "main", "HEAD", "FETCH_HEAD", "ORIG_HEAD", "MERGE_HEAD",
        "refs", "objects", "tmp", "telemetry"
    };
    for (const char* name : exact_reserved) {
        check(!cas::is_valid_branch_name(name), name);
    }

    // Case-insensitive variants (prevents NTFS / APFS collisions with refs/<name>).
    const char* case_variants[] = {
        "MAIN", "Main", "mAiN",
        "head", "Head",
        "fetch_head", "Fetch_Head",
        "orig_head", "Orig_Head",
        "merge_head", "Merge_Head",
        "REFS", "Refs",
        "OBJECTS", "Objects",
        "TMP", "Tmp",
        "TELEMETRY", "Telemetry"
    };
    for (const char* name : case_variants) {
        check(!cas::is_valid_branch_name(name), name);
    }

    test_refs_main_case_protection();

    if (g_failures > 0) {
        std::fprintf(stderr, "%d checks failed\n", g_failures);
        return 1;
    }
    std::printf("ALL cas_test_branch_name checks passed\n");
    return 0;
}

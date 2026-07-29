// C++ reads format v2 (backport). v2 bodies are built by hand here; the
// cross-implementation half (C++ rebuilds a Rust-written store) is driven by
// the Rust conformance test.
#include "../src/cas/attrs_block.h"
#include "../src/cas/object_store.h"
#include "../src/cas/tree_serialize.h"
#include "../src/cas/working_tree.h"
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <random>
#include <string>

#define REQUIRE(expr) do { if (!(expr)) { \
    std::fprintf(stderr, "REQUIRE failed %s:%d: %s\n", __FILE__, __LINE__, #expr); \
    return 1; } } while (0)

using namespace cas;
namespace fs = std::filesystem;

static std::string make_tmp_dir() {
    std::error_code ec;
    fs::path parent = fs::temp_directory_path(ec);
    if (ec) return {};

    static std::mt19937_64 rng(std::random_device{}());
    for (int attempt = 0; attempt < 100; ++attempt) {
        fs::path candidate = parent /
            (std::string("agentvfs-v2read-") + std::to_string(rng()));
        ec.clear();
        if (fs::create_directory(candidate, ec)) return candidate.string();
        if (ec && ec != std::errc::file_exists) return {};
    }
    return {};
}

static void put_u16(std::vector<uint8_t>& b, uint16_t v) {
    b.push_back(v & 0xff); b.push_back((v >> 8) & 0xff);
}
static void put_u32(std::vector<uint8_t>& b, uint32_t v) {
    for (int i = 0; i < 4; i++) b.push_back((v >> (8 * i)) & 0xff);
}

int main() {
    std::string tmp = make_tmp_dir();
    REQUIRE(!tmp.empty());
    ObjectStore store(tmp);
    REQUIRE(store.init_layout());

    // Count feasibility is checked before reserve: header-only bodies cannot
    // grow the output vectors when even one record cannot fit.
    std::vector<std::tuple<std::string, uint32_t, EntryKind, Hash,
                           uint32_t, uint32_t, Hash>> bounded_entries;
    std::vector<uint8_t> short_v1;
    put_u32(short_v1, 1);
    REQUIRE(!deserialize_tree_entries(short_v1, bounded_entries));
    REQUIRE(bounded_entries.capacity() == 0);

    std::vector<uint8_t> short_v2 = {'A', 'V', 'T', '2'};
    put_u32(short_v2, 2);
    put_u32(short_v2, 1);
    REQUIRE(!deserialize_tree_entries(short_v2, bounded_entries));
    REQUIRE(bounded_entries.capacity() == 0);

    AttrsBlockInfo short_attrs_info;
    std::vector<uint8_t> short_attrs = {'A', 'V', 'A', 'T'};
    put_u32(short_attrs, 1);
    REQUIRE(!parse_attrs_block(short_attrs.data(), short_attrs.size(), short_attrs_info));
    REQUIRE(short_attrs_info.records.capacity() == 0);

    // attrs block: AVAT, 1 record: device major=1 minor=3
    std::vector<uint8_t> attrs_body = {'A', 'V', 'A', 'T'};
    put_u32(attrs_body, 1);          // count
    attrs_body.push_back(2);         // tag device
    put_u32(attrs_body, 8);          // len
    put_u32(attrs_body, 1);          // major
    put_u32(attrs_body, 3);          // minor
    Hash attrs_hash = store.write_attrs(attrs_body.data(), attrs_body.size());
    REQUIRE(attrs_hash != ZERO_HASH);
    AttrsBlockInfo attrs_info;
    REQUIRE(parse_attrs_block(attrs_body.data(), attrs_body.size(), attrs_info));
    REQUIRE(attrs_info.count == 1 && attrs_info.records.size() == 1);

    // v2 tree: AVT2, version 2, two entries
    std::vector<uint8_t> body = {'A', 'V', 'T', '2'};
    put_u32(body, 2);                // version
    put_u32(body, 2);                // count
    // entry 1: "null", mode 020666, uid 0, gid 0, Device(4), flags 1, ZERO_HASH, attrs_hash
    put_u16(body, 4);
    body.insert(body.end(), {'n', 'u', 'l', 'l'});
    put_u32(body, 0020666);
    put_u32(body, 0);
    put_u32(body, 0);
    body.push_back(4);
    body.push_back(1);
    body.insert(body.end(), ZERO_HASH.begin(), ZERO_HASH.end());
    body.insert(body.end(), attrs_hash.begin(), attrs_hash.end());
    // entry 2: "ping", mode 0100755, uid 1000, gid 100, Blob(0), flags 0, hash
    Hash content = store.write_blob(reinterpret_cast<const uint8_t*>("x"), 1);
    put_u16(body, 4);
    body.insert(body.end(), {'p', 'i', 'n', 'g'});
    put_u32(body, 0100755);
    put_u32(body, 1000);
    put_u32(body, 100);
    body.push_back(0);
    body.push_back(0);
    body.insert(body.end(), content.begin(), content.end());

    Hash root = store.write_tree(body.data(), body.size());
    REQUIRE(root != ZERO_HASH);

    WorkingTree wt;
    std::string error;
    REQUIRE(rebuild_working_tree(root, store, wt, &error));
    auto dev = wt.lookup("/null");
    REQUIRE(dev.has_value());
    REQUIRE(dev->kind == EntryKind::Device);
    REQUIRE(dev->attrs == attrs_hash);
    auto ping = wt.lookup("/ping");
    REQUIRE(ping.has_value());
    REQUIRE(ping->kind == EntryKind::Blob);
    REQUIRE(ping->uid == 1000 && ping->gid == 100);
    REQUIRE(ping->hash == content);

    // The C++ writer is v1-only. Re-checkpointing a v2 tree containing a
    // Device/Fifo/Socket must fail instead of emitting an out-of-format v1 kind
    // byte that Rust's strict v1 reader rejects.
    std::vector<Hash> downgraded_written;
    std::string downgrade_error;
    Hash downgraded = serialize_working_tree(
        wt, store, downgraded_written, nullptr, &downgrade_error);
    REQUIRE(downgraded == ZERO_HASH);
    REQUIRE(downgraded_written.empty());
    REQUIRE(downgrade_error.find("v2-only entry kind") != std::string::npos);

    // v1 bodies still parse (read-both rule)
    std::vector<uint8_t> v1;
    put_u32(v1, 0); // count = 0
    Hash v1root = store.write_tree(v1.data(), v1.size());
    WorkingTree wt1;
    REQUIRE(rebuild_working_tree(v1root, store, wt1, &error));

    fs::remove_all(tmp);
    std::printf("  PASS tree v2 read backport\n");
    return 0;
}

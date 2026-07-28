// C++ reads format v2 (backport). v2 bodies are built by hand here; the
// cross-implementation half (C++ rebuilds a Rust-written store) is driven by
// the Rust conformance test.
#include "../src/cas/object_store.h"
#include "../src/cas/tree_serialize.h"
#include "../src/cas/working_tree.h"
#include <cstdio>
#include <cstring>
#include <filesystem>

#define REQUIRE(expr) do { if (!(expr)) { \
    std::fprintf(stderr, "REQUIRE failed %s:%d: %s\n", __FILE__, __LINE__, #expr); \
    return 1; } } while (0)

using namespace cas;

static void put_u16(std::vector<uint8_t>& b, uint16_t v) {
    b.push_back(v & 0xff); b.push_back((v >> 8) & 0xff);
}
static void put_u32(std::vector<uint8_t>& b, uint32_t v) {
    for (int i = 0; i < 4; i++) b.push_back((v >> (8 * i)) & 0xff);
}

int main() {
    char tmpl[] = "/tmp/agentvfs-v2read-XXXXXX";
    REQUIRE(mkdtemp(tmpl) != nullptr);
    ObjectStore store(tmpl);
    REQUIRE(store.init_layout());

    // attrs block: AVAT, 1 record: device major=1 minor=3
    std::vector<uint8_t> attrs_body = {'A', 'V', 'A', 'T'};
    put_u32(attrs_body, 1);          // count
    attrs_body.push_back(2);         // tag device
    put_u32(attrs_body, 8);          // len
    put_u32(attrs_body, 1);          // major
    put_u32(attrs_body, 3);          // minor
    Hash attrs_hash = store.write_attrs(attrs_body.data(), attrs_body.size());
    REQUIRE(attrs_hash != ZERO_HASH);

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

    // v1 bodies still parse (read-both rule)
    std::vector<uint8_t> v1;
    put_u32(v1, 0); // count = 0
    Hash v1root = store.write_tree(v1.data(), v1.size());
    WorkingTree wt1;
    REQUIRE(rebuild_working_tree(v1root, store, wt1, &error));

    std::filesystem::remove_all(tmpl);
    std::printf("  PASS tree v2 read backport\n");
    return 0;
}

// The embedded client talks to the production CYD packet dispatcher and SD store.
#include "kura/object_client.h"
#include "object_store.hpp"
#include "object_wire.hpp"
#include <SdFat.h>
#include <algorithm>
#include <array>
#include <cassert>
#include <filesystem>
#include <vector>

#if defined(__APPLE__)
#include <CommonCrypto/CommonHMAC.h>
#else
#include <openssl/hmac.h>
#endif

uint32_t test_time;
bool fail_sync;

namespace {
constexpr unsigned read_op = 2, write_op = 4, commit_op = 5;
constexpr uint32_t delay = 10;
const std::array<uint8_t, 32> secret = {0x31, 0xc9, 0x57, 0x0a};

void sign(void *, const uint8_t *data, size_t n, uint8_t out[32])
{
#if defined(__APPLE__)
    CCHmac(kCCHmacAlgSHA256, secret.data(), secret.size(), data, n, out);
#else
    unsigned bytes = 0;
    assert(HMAC(EVP_sha256(), secret.data(), secret.size(), data, n, out, &bytes) && bytes == 32);
#endif
}

struct Reply {
    std::array<uint8_t, KOW1_MAX_PACKET> packet{};
    size_t bytes;
    uint32_t due;
};

struct Link {
    std::vector<Reply> pending;
    uint8_t drop_once = 0, drop_all = 0;
    bool corrupt_read = false, reorder = false;
    unsigned sent[7] = {};

    static void send(void *ctx, const uint8_t *packet, size_t n)
    {
        Link &link = *static_cast<Link *>(ctx);
        Reply r{};
        auto op = packet[4];
        assert(op > 0 && op < 7);
        ++link.sent[op];
        r.bytes = object_dispatch(secret.data(), packet, n, r.packet.data(), r.packet.size());
        assert(r.bytes != 0);
        if (link.drop_all == op || link.drop_once == op) {
            if (link.drop_once == op) link.drop_once = 0;
            return;
        }
        if (op == read_op && link.corrupt_read) {
            r.packet[r.bytes - 1] ^= 0x80;
            link.corrupt_read = false;
        }
        r.due = test_time + delay;
        link.pending.push_back(r);
    }

    void deliver(kura_object_client &c)
    {
        // Deliver the newest of the same-deadline packets first when requested.
        std::vector<Reply> ready;
        for (auto i = pending.begin(); i != pending.end();) {
            if ((int32_t)(test_time - i->due) < 0) {
                ++i;
                continue;
            }
            ready.push_back(*i);
            i = pending.erase(i);
        }
        if (reorder) std::reverse(ready.begin(), ready.end());
        for (const Reply &reply : ready)
            kura_object_receive(&c, reply.packet.data(), reply.bytes);
    }

    uint32_t run(kura_object_client &c)
    {
        uint32_t start = test_time;
        while (c.result == KURA_OBJECT_PENDING) {
            assert(test_time - start <= 61000);
            deliver(c);
            kura_object_poll(&c, test_time);
            ++test_time;
        }
        return test_time - start - 1;
    }
};
}

int main()
{
    namespace fs = std::filesystem;
    auto old = fs::current_path();
    char directory[] = "/tmp/kura-object-client-XXXXXX";
    assert(mkdtemp(directory));
    fs::current_path(directory);
    SdFs disk;
    assert(object_store_open(disk) == 0);
    kura_object_client client{};
    Link link;
    kura_object_io io{&link, Link::send, sign, 0, 0};
    assert(kura_object_init(&client, &io, 19));

    assert(kura_object_stat(&client, "../bad") == KURA_OBJECT_INVALID);
    assert(kura_object_stat(&client, "project") == KURA_OBJECT_PENDING);
    assert(kura_object_stat(&client, "other") == KURA_OBJECT_BUSY);
    link.run(client);
    assert(client.result == KURA_OBJECT_MISSING);

    constexpr size_t n = 256 * 1024 + 39;
    std::vector<uint8_t> original(n), copy(n);
    for (size_t i = 0; i < n; ++i) original[i] = (uint8_t)(i ^ (i >> 7) ^ (i >> 13));
    link.drop_once = write_op;
    assert(kura_object_replace(&client, "project", 0, original.data(), n) == KURA_OBJECT_PENDING);
    link.run(client);
    assert(client.result == KURA_OBJECT_OK && client.info.bytes == n && client.confirmed == n);
    assert(link.sent[write_op] == (n + KURA_OBJECT_BLOCK - 1) / KURA_OBJECT_BLOCK + 1);
    auto initial = client.info;

    uint32_t elapsed[2]{};
    for (size_t i = 0; i < 2; ++i) {
        io.read_window = i == 0 ? 1 : KURA_OBJECT_WINDOW;
        assert(kura_object_init(&client, &io, 100000 + i * 1000));
        link.reorder = i != 0;
        assert(kura_object_read(&client, "project", initial, 0, copy.data(), n) == KURA_OBJECT_PENDING);
        elapsed[i] = link.run(client);
        assert(client.result == KURA_OBJECT_OK && client.confirmed == n && copy == original);
    }
    assert(elapsed[1] * 5 < elapsed[0]);
    std::printf("%zu bytes, %u ms synthetic RTT: single %u ms, window %u ms; state %zu bytes\n",
                n, delay, elapsed[0], elapsed[1], sizeof(client));

    io.send_budget = 1;
    assert(kura_object_init(&client, &io, 132000));
    unsigned sent = link.sent[read_op];
    assert(kura_object_read(&client, "project", initial, 0, copy.data(), n) == KURA_OBJECT_PENDING);
    for (unsigned i = 1; i <= KURA_OBJECT_WINDOW; ++i) {
        kura_object_poll(&client, test_time);
        assert(link.sent[read_op] == sent + i && client.confirmed == 0);
    }
    kura_object_poll(&client, test_time);
    assert(link.sent[read_op] == sent + KURA_OBJECT_WINDOW);
    link.run(client);
    assert(client.result == KURA_OBJECT_OK && copy == original);
    io.send_budget = 0;
    assert(kura_object_init(&client, &io, 143000));

    std::fill(copy.begin(), copy.end(), 0);
    constexpr size_t offset = 713;
    constexpr size_t span = KURA_OBJECT_BLOCK * 2 + 41;
    link.reorder = true;
    link.corrupt_read = true;
    assert(kura_object_read(&client, "project", initial, offset, copy.data(), span) == KURA_OBJECT_PENDING);
    kura_object_poll(&client, test_time);
    test_time += delay;
    link.deliver(client);
    assert(client.result == KURA_OBJECT_PENDING && client.confirmed == 0 && copy[0] == 0);
    link.run(client);
    assert(client.result == KURA_OBJECT_OK && client.confirmed == span);
    assert(std::equal(copy.begin(), copy.begin() + span, original.begin() + offset));
    assert(kura_object_read(&client, "project", initial, initial.bytes, copy.data(), 1) == KURA_OBJECT_INVALID);
    assert(kura_object_read(&client, "project", initial, initial.bytes, nullptr, 0) == KURA_OBJECT_OK);

    // A publication can be committed even if every COMMIT reply is lost.
    link.drop_all = commit_op;
    const std::array<uint8_t, 4> patch{1, 7, 11, 9};
    assert(kura_object_replace(&client, "project", initial.generation, patch.data(), patch.size()) == KURA_OBJECT_PENDING);
    link.run(client);
    assert(client.result == KURA_OBJECT_UNCERTAIN && client.confirmed == patch.size());
    link.drop_all = 0;
    object_store_close();
    assert(object_store_open(disk) == 0);
    assert(kura_object_stat(&client, "project") == KURA_OBJECT_PENDING);
    link.run(client);
    assert(client.result == KURA_OBJECT_OK && client.info.generation != initial.generation);
    auto saved = client.info;
    assert(kura_object_read(&client, "project", saved, 0, copy.data(), patch.size()) == KURA_OBJECT_PENDING);
    link.run(client);
    assert(client.result == KURA_OBJECT_OK && std::equal(patch.begin(), patch.end(), copy.begin()));
    assert(kura_object_read(&client, "project", initial, 0, copy.data(), 2) == KURA_OBJECT_PENDING);
    link.run(client);
    assert(client.result == KURA_OBJECT_STALE && client.confirmed == 0);
    assert(kura_object_replace(&client, "project", initial.generation, nullptr, 0) == KURA_OBJECT_PENDING);
    link.run(client);
    assert(client.result == KURA_OBJECT_STALE);
    assert(kura_object_replace(&client, "project", saved.generation, nullptr, 0) == KURA_OBJECT_PENDING);
    link.run(client);
    assert(client.result == KURA_OBJECT_OK && client.info.bytes == 0 && client.info.crc32 == 0);

    object_store_close();
    fs::current_path(old);
    fs::remove_all(directory);
}

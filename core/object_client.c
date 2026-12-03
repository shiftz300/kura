#include "kura/object_client.h"
#include "kura/range_wire.h"
#include <string.h>

enum { STAT = 1, READ, BEGIN, WRITE, COMMIT, ABORT, CHECKSUM };
enum { HEADER = 48, TAG = 16 };

static uint64_t next_id(kura_object_client *c)
{
    if (++c->id == 0) ++c->id;
    return c->id;
}

static uint32_t update_crc(uint32_t crc, const uint8_t *data, uint32_t bytes)
{
    static const uint32_t table[16] = {
        0x00000000u, 0x1db71064u, 0x3b6e20c8u, 0x26d930acu,
        0x76dc4190u, 0x6b6b51f4u, 0x4db26158u, 0x5005713cu,
        0xedb88320u, 0xf00f9344u, 0xd6d6a3e8u, 0xcb61b38cu,
        0x9b64c2b0u, 0x86d3d2d4u, 0xa00ae278u, 0xbdbdf21cu
    };
    crc = ~crc;
    while (bytes--) {
        crc ^= *data++;
        crc = (crc >> 4) ^ table[crc & 15u];
        crc = (crc >> 4) ^ table[crc & 15u];
    }
    return ~crc;
}

static uint16_t encode(kura_object_client *c, uint8_t op, uint64_t id, uint64_t generation,
                       uint32_t arg, uint32_t crc, const uint8_t *data, uint16_t bytes)
{
    uint8_t *p = c->packet;
    unsigned body = HEADER + c->name_bytes + bytes;
    uint8_t mac[32];
    memset(p, 0, HEADER);
    memcpy(p, "KOW1", 4);
    p[4] = op;
    p[6] = c->name_bytes;
    kura_be_store(p + 8, 8, id);
    kura_be_store(p + 16, 8, c->transaction);
    kura_be_store(p + 24, 8, generation);
    kura_be_store(p + 32, 8, arg);
    kura_be_store(p + 40, 4, crc);
    kura_be_store(p + 44, 2, bytes);
    memcpy(p + HEADER, c->key, c->name_bytes);
    if (bytes) memcpy(p + HEADER + c->name_bytes, data, bytes);
    c->io.hmac(c->io.context, p, body, mac);
    memcpy(p + body, mac, TAG);
    return (uint16_t)(body + TAG);
}

static void request(kura_object_client *c, uint8_t op, uint64_t generation,
                    uint32_t arg, uint32_t crc, const uint8_t *data, uint16_t bytes)
{
    c->packet_bytes = encode(c, op, next_id(c), generation, arg, crc, data, bytes);
    c->op = op;
    c->attempts = 0;
}

static void finish(kura_object_client *c, kura_object_result result)
{
    c->result = result;
    c->op = 0;
    c->transaction = 0;
    c->source = NULL;
    c->target = NULL;
}

static void fail(kura_object_client *c, kura_object_result result)
{
    if (c->op == COMMIT && c->attempts) {
        result = KURA_OBJECT_UNCERTAIN;
    } else if (c->transaction && (c->op == WRITE || c->op == COMMIT ||
                                  (c->op == BEGIN && c->attempts))) {
        request(c, ABORT, 0, 0, 0, NULL, 0);
        c->io.send(c->io.context, c->packet, c->packet_bytes);
    }
    finish(c, result);
}

static kura_object_result start(kura_object_client *c, const char *name)
{
    if (!c || !c->io.send || !name) return KURA_OBJECT_INVALID;
    if (c->result == KURA_OBJECT_PENDING) return KURA_OBJECT_BUSY;
    unsigned n = 0;
    for (; n < KURA_OBJECT_NAME_MAX && name[n]; ++n) {
        char ch = name[n];
        if (!((ch >= 'a' && ch <= 'z') || (ch >= '0' && ch <= '9') ||
              ch == '_' || ch == '-'))
            return KURA_OBJECT_INVALID;
    }
    if (!n || name[n]) return KURA_OBJECT_INVALID;
    memcpy(c->key, name, n);
    c->name_bytes = (uint8_t)n;
    c->confirmed = 0;
    c->result = KURA_OBJECT_PENDING;
    return c->result;
}

int kura_object_init(kura_object_client *c, const kura_object_io *io, uint64_t seed)
{
    if (!c || !io || !io->send || !io->hmac || !seed || io->read_window > KURA_OBJECT_WINDOW)
        return 0;
    memset(c, 0, sizeof(*c));
    c->io = *io;
    if (!c->io.read_window) c->io.read_window = KURA_OBJECT_WINDOW;
    c->id = seed;
    c->result = KURA_OBJECT_IDLE;
    return 1;
}

kura_object_result kura_object_stat(kura_object_client *c, const char *name)
{
    kura_object_result result = start(c, name);
    if (result == KURA_OBJECT_PENDING) {
        memset(&c->info, 0, sizeof(c->info));
        request(c, STAT, 0, 0, 0, NULL, 0);
    }
    return result;
}

static uint16_t block_size(uint32_t remaining)
{
    return (uint16_t)(remaining < KURA_OBJECT_BLOCK ? remaining : KURA_OBJECT_BLOCK);
}

kura_object_result kura_object_read(kura_object_client *c, const char *name, kura_object_info info,
                                   uint32_t offset, void *data, size_t bytes)
{
    if (!info.generation || info.bytes > KURA_OBJECT_MAX || offset > info.bytes ||
        bytes > info.bytes - offset || (bytes && !data))
        return KURA_OBJECT_INVALID;
    kura_object_result result = start(c, name);
    if (result != KURA_OBJECT_PENDING) return result;
    c->info = info;
    if (!bytes) {
        finish(c, KURA_OBJECT_OK);
        return c->result;
    }
    c->generation = info.generation;
    c->base = offset;
    c->length = (uint32_t)bytes;
    c->target = data;
    c->issued = 0;
    c->op = READ;
    memset(c->reads, 0, sizeof(c->reads));
    return c->result;
}

kura_object_result kura_object_replace(kura_object_client *c, const char *name, uint64_t expected,
                                      const void *data, size_t bytes)
{
    if (bytes > KURA_OBJECT_MAX) return KURA_OBJECT_TOO_LARGE;
    if (bytes && !data) return KURA_OBJECT_INVALID;
    kura_object_result result = start(c, name);
    if (result != KURA_OBJECT_PENDING) return result;
    memset(&c->info, 0, sizeof(c->info));
    c->generation = expected;
    c->source = data;
    c->length = (uint32_t)bytes;
    c->checksum = 0;
    c->crc_at = 0;
    c->op = CHECKSUM;
    return c->result;
}

static void write_next(kura_object_client *c)
{
    if (c->confirmed == c->length) {
        request(c, COMMIT, 0, 0, 0, NULL, 0);
        return;
    }
    c->block = block_size(c->length - c->confirmed);
    request(c, WRITE, 0, c->confirmed, 0, c->source + c->confirmed, c->block);
}

static const uint16_t read_begin[] = {150, 450, 4400, 20000, 35000};

static void poll_read(kura_object_client *c, uint32_t now)
{
    unsigned budget = c->io.send_budget ? c->io.send_budget : c->io.read_window;
    for (unsigned i = 0; i < c->io.read_window; ++i) {
        kura_object_read_slot *slot = &c->reads[i];
        if (!slot->id) {
            if (c->issued == c->length) continue;
            *slot = (kura_object_read_slot){.id = next_id(c), .offset = c->issued};
            c->issued += block_size(c->length - c->issued);
        }
        if (slot->received || (slot->attempts && (int32_t)(now - slot->deadline) < 0))
            continue;
        if (slot->attempts >= sizeof(read_begin) / sizeof(read_begin[0])) {
            fail(c, KURA_OBJECT_TIMEOUT);
            return;
        }
        uint16_t bytes = encode(c, READ, slot->id, c->generation, c->base + slot->offset,
                                block_size(c->length - slot->offset), NULL, 0);
        slot->deadline = now + read_begin[slot->attempts++];
        c->io.send(c->io.context, c->packet, bytes);
        if (!--budget) return;
    }
}

void kura_object_poll(kura_object_client *c, uint32_t now)
{
    static const uint16_t metadata[] = {1000, 5000, 18000, 36000};
    static const uint16_t write[] = {150, 300, 600, 1200, 1200, 1200};
    if (c->result != KURA_OBJECT_PENDING) return;
    if (c->op == READ) {
        poll_read(c, now);
        return;
    }
    if (c->op == CHECKSUM) {
        uint16_t n = block_size(c->length - c->crc_at);
        if (n) c->checksum = update_crc(c->checksum, c->source + c->crc_at, n);
        c->crc_at += n;
        if (c->crc_at != c->length) return;
        c->transaction = next_id(c);
        request(c, BEGIN, c->generation, c->length, c->checksum, NULL, 0);
    }
    if (c->attempts && (int32_t)(now - c->deadline) < 0) return;
    const uint16_t *wait = write;
    unsigned count = sizeof(write) / sizeof(write[0]);
    if (c->op == STAT || c->op == COMMIT) {
        wait = metadata;
        count = sizeof(metadata) / sizeof(metadata[0]);
    } else if (c->op == BEGIN) {
        wait = read_begin;
        count = sizeof(read_begin) / sizeof(read_begin[0]);
    }
    if (c->attempts >= count) {
        fail(c, KURA_OBJECT_TIMEOUT);
        return;
    }
    c->deadline = now + wait[c->attempts++];
    c->io.send(c->io.context, c->packet, c->packet_bytes);
}

static int matches(kura_object_client *c, const uint8_t *p, size_t n, size_t *bytes)
{
    size_t base = HEADER + c->name_bytes;
    if (!p || n < base + TAG || n > KURA_OBJECT_PACKET || memcmp(p, "KOW1", 4) ||
        p[4] != (c->op | 0x80u) || p[6] != c->name_bytes || p[7] || p[46] || p[47] ||
        kura_be_load(p + 16, 8) != c->transaction ||
        memcmp(p + HEADER, c->key, c->name_bytes))
        return 0;
    *bytes = (size_t)kura_be_load(p + 44, 2);
    if (*bytes > KURA_OBJECT_BLOCK || n != base + *bytes + TAG) return 0;
    uint8_t mac[32], diff = 0;
    c->io.hmac(c->io.context, p, n - TAG, mac);
    for (unsigned i = 0; i < TAG; ++i) diff |= mac[i] ^ p[n - TAG + i];
    return diff == 0;
}

static kura_object_read_slot *find_read(kura_object_client *c, uint64_t id)
{
    for (unsigned i = 0; i < c->io.read_window; ++i) {
        kura_object_read_slot *slot = &c->reads[i];
        if (slot->id == id && slot->attempts && !slot->received) return slot;
    }
    return NULL;
}

static void read_received(kura_object_client *c, kura_object_read_slot *slot, const uint8_t *p,
                          uint16_t bytes)
{
    memcpy(c->target + slot->offset, p + HEADER + c->name_bytes, bytes);
    slot->received = 1;
    unsigned i = 0;
    while (i < c->io.read_window) {
        slot = &c->reads[i++];
        if (slot->id && slot->received && slot->offset == c->confirmed) {
            c->confirmed += block_size(c->length - c->confirmed);
            slot->id = 0;
            i = 0;
        }
    }
    if (c->confirmed == c->length) finish(c, KURA_OBJECT_OK);
}

void kura_object_receive(kura_object_client *c, const uint8_t *p, size_t n)
{
    size_t bytes;
    if (c->result != KURA_OBJECT_PENDING || c->op == CHECKSUM || !p || n < HEADER + TAG)
        return;
    kura_object_read_slot *slot = NULL;
    uint64_t id = kura_be_load(p + 8, 8);
    if (c->op == READ) {
        slot = find_read(c, id);
        if (!slot) return;
    } else if (!c->attempts || id != c->id) return;
    if (!matches(c, p, n, &bytes)) return;
    uint64_t generation = kura_be_load(p + 24, 8), arg = kura_be_load(p + 32, 8);
    uint32_t crc = (uint32_t)kura_be_load(p + 40, 4);
    if (p[5]) {
        if (p[5] > KURA_OBJECT_NO_SPACE || bytes || generation || arg || crc) {
            fail(c, KURA_OBJECT_PROTOCOL);
        } else if (c->op == BEGIN) {
            finish(c, (kura_object_result)p[5]); /* node declined the transaction */
        } else {
            fail(c, (kura_object_result)p[5]);
        }
        return;
    }
    switch (c->op) {
    case STAT:
    case COMMIT:
        if (bytes || !generation || arg > KURA_OBJECT_MAX || (!arg && crc) ||
            (c->op == COMMIT && (generation <= c->generation ||
                                 arg != c->length || crc != c->checksum)))
            break;
        c->info = (kura_object_info){generation, (uint32_t)arg, crc};
        finish(c, KURA_OBJECT_OK);
        return;
    case READ:
        if (generation != c->generation || arg != c->base + slot->offset ||
            bytes != block_size(c->length - slot->offset) || crc)
            break;
        read_received(c, slot, p, (uint16_t)bytes);
        return;
    case BEGIN:
        if (bytes || generation || arg || crc) break;
        write_next(c);
        return;
    case WRITE:
        if (bytes || generation || arg != c->confirmed + c->block || crc) break;
        c->confirmed += c->block;
        write_next(c);
        return;
    }
    fail(c, KURA_OBJECT_PROTOCOL);
}

void kura_object_cancel(kura_object_client *c)
{
    if (c->result == KURA_OBJECT_PENDING) fail(c, KURA_OBJECT_CANCELLED);
}

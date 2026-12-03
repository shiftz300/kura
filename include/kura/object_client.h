#ifndef KURA_OBJECT_CLIENT_H
#define KURA_OBJECT_CLIENT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    KURA_OBJECT_NAME_MAX = 32,
    KURA_OBJECT_BLOCK = 1024,
    KURA_OBJECT_WINDOW = 6,
    KURA_OBJECT_MAX = 16u << 20,
    KURA_OBJECT_PACKET = 48 + KURA_OBJECT_NAME_MAX + KURA_OBJECT_BLOCK + 16
};

/* Values 0–9 are the authenticated node status codes. */
typedef enum {
    KURA_OBJECT_OK, KURA_OBJECT_INVALID, KURA_OBJECT_MISSING, KURA_OBJECT_BUSY,
    KURA_OBJECT_STALE, KURA_OBJECT_RETRY, KURA_OBJECT_INTEGRITY, KURA_OBJECT_IO,
    KURA_OBJECT_TOO_LARGE, KURA_OBJECT_NO_SPACE,
    KURA_OBJECT_IDLE = 16, KURA_OBJECT_PENDING, KURA_OBJECT_TIMEOUT,
    KURA_OBJECT_UNCERTAIN, KURA_OBJECT_CANCELLED, KURA_OBJECT_PROTOCOL
} kura_object_result;

typedef struct {
    uint64_t generation;
    uint32_t bytes, crc32;
} kura_object_info;

typedef struct {
    void *context;
    /* Consume or copy one datagram during this call. Deliver replies separately. */
    void (*send)(void *, const uint8_t *, size_t);
    /* HMAC-SHA256 with the current 32-byte object-session key. */
    void (*hmac)(void *, const uint8_t *, size_t, uint8_t mac[32]);
    /* 0 selects the maximum. Use 1 for a transport that cannot pipeline. */
    uint8_t read_window;
    /* Maximum sends per poll; 0 allows all ready requests in the window. */
    uint8_t send_budget;
} kura_object_io;

typedef struct {
    uint64_t id;
    uint32_t offset, deadline;
    uint8_t attempts, received;
} kura_object_read_slot;

/* Caller-owned, no heap. Serialize calls on one main loop. Inspect result, info
 * and confirmed after poll/receive; the remaining fields are driver state. */
typedef struct {
    kura_object_result result;
    kura_object_info info;
    uint32_t confirmed;
    kura_object_io io;
    uint64_t id, transaction, generation;
    uint32_t base, length, checksum, crc_at, deadline, issued;
    const uint8_t *source;
    uint8_t *target;
    char key[KURA_OBJECT_NAME_MAX];
    uint8_t packet[KURA_OBJECT_PACKET];
    kura_object_read_slot reads[KURA_OBJECT_WINDOW];
    uint16_t packet_bytes, block;
    uint8_t name_bytes, op, attempts;
} kura_object_client;

/* Seed from a fresh 64-bit random value when opening the transport. The
 * transport supplies only replies from the configured UDP peer. */
int kura_object_init(kura_object_client *, const kura_object_io *, uint64_t seed);
kura_object_result kura_object_stat(kura_object_client *, const char *name);
/* Metadata pins the read to one publication. Keep the buffer exclusively
 * available until completion. On failure, confirmed is the valid prefix;
 * packets completed out of order may also have written beyond it. */
kura_object_result kura_object_read(kura_object_client *, const char *name,
                                   kura_object_info, uint32_t offset, void *, size_t);
/* Atomic whole-object replacement. Expected generation 0 creates a new key.
 * Keep data unchanged until completion. An uncertain commit requires STAT
 * and, if needed, a byte comparison before retrying with a new transaction. */
kura_object_result kura_object_replace(kura_object_client *, const char *name,
                                      uint64_t expected_generation, const void *, size_t);
void kura_object_poll(kura_object_client *, uint32_t now_ms);
void kura_object_receive(kura_object_client *, const uint8_t *, size_t);
void kura_object_cancel(kura_object_client *);

#ifdef __cplusplus
}
#endif
#endif

#pragma once
#include <stddef.h>
#include <stdint.h>
#include "node_log.hpp"

constexpr size_t KOW1_HEADER = 48, KOW1_KEY_MAX = 32, KOW1_PAYLOAD_MAX = 1024, KOW1_TAG = 16;
constexpr size_t KOW1_MAX_PACKET = KOW1_HEADER + KOW1_KEY_MAX + KOW1_PAYLOAD_MAX + KOW1_TAG;

struct ObjectActivity {
    IoOperation operation = IoOperation::None;
    char name[KOW1_KEY_MAX + 1]{};
};

// Single storage owner. Input and output must not overlap. Pass a full UDP
// datagram (detect truncation with a one-byte-larger receive buffer).
// Returns the authenticated reply size, or zero to discard the datagram.
size_t object_dispatch(const uint8_t secret[32], const uint8_t *request, size_t request_len,
                       uint8_t *reply, size_t capacity, ObjectActivity *activity = nullptr);

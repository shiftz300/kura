#pragma once
#include <cstdint>
#include <cstddef>
inline uint32_t esp_crc32_le(uint32_t initial, const uint8_t *p, size_t n) {
    uint32_t crc=~initial;
    while(n--) {
        crc ^= *p++;
        for(unsigned bit=0;bit<8;bit++) crc = (crc>>1) ^ ((crc&1) ? 0xedb88320u : 0);
    }
    return ~crc;
}

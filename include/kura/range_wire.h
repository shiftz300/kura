#ifndef KURA_RANGE_WIRE_H
#define KURA_RANGE_WIRE_H

#include <stdint.h>

#define KURA_RANGE_MAGIC "KUR1"
#define KURA_RANGE_LIMIT 16384u
#define KURA_RANGE_HEADER 12u

static inline uint64_t kura_be_load(const unsigned char *p, unsigned n)
{
    uint64_t v = 0;
    for (unsigned i = 0; i < n; ++i) v = (v << 8) | p[i];
    return v;
}

static inline void kura_be_store(unsigned char *p, unsigned n, uint64_t v)
{
    while (n) { p[--n] = (unsigned char)v; v >>= 8; }
}

#endif

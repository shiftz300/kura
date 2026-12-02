#include "storage.h"
#include <errno.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>

/* Aligned workload uses sectors that differ by position. */
static unsigned char pattern(uint64_t address)
{
    uint32_t x = (uint32_t)address;
    x = (x ^ (x >> 16)) * 0x45d9f3bu;
    return (unsigned char)(x ^ (x >> 13));
}

void bench_pattern(unsigned char *out, uint64_t offset, size_t n)
{
    for (size_t i = 0; i < n; ++i) out[i] = pattern(offset + i);
}

static int compare_times(const void *a, const void *b)
{
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

bool bench_matches(const unsigned char *data, uint64_t offset, size_t n)
{
    for (size_t i = 0; i < n; ++i)
        if (data[i] != pattern(offset+i)) return false;
    return true;
}

void bench_header(void)
{
    puts("layer,op,chunk,ops,bytes,io_ns,first_ns,p50_ns,p95_ns,p99_ns,max_ns,sync_ns");
}

static int measure(const kura_resource *r, const char *layer, unsigned char *buf,
             size_t chunk, bool writing, bool random, bool verify, size_t interval, size_t hot, bench_clock now)
{
    static uint64_t times[BENCH_BYTES / 512];
    if (chunk < 512 || chunk > BENCH_MAX_CHUNK || BENCH_BYTES % chunk ||
        r->extent < BENCH_BYTES) return EINVAL;
    size_t ops = BENCH_BYTES / chunk;
    uint64_t total = 0, sync = 0;
    uint32_t seed = 0x4b555241;
    for (size_t i = 0; i < ops; ++i) {
        seed = seed * 1664525u + 1013904223u;
        size_t index = random ? ((uint64_t)seed * ops >> 32) : i;
        size_t offset = index * chunk, done;
        if (hot) offset = (hot == 4096 ? 8192 : hot) + offset % hot;
        if (writing) bench_pattern(buf, offset, chunk);
        uint64_t start = now();
        int err = writing ? kura_write_exact(r, offset, buf, chunk, &done)
                          : kura_read_exact(r, offset, buf, chunk, &done);
        times[i] = now() - start;
        if (err) return err;
        total += times[i];
        if (writing && interval && (i + 1) * chunk % interval == 0) {
            start = now();
            err = kura_sync(r);
            sync += now() - start;
            if (err) return err;
        }
        if (verify && !writing && !bench_matches(buf, offset, chunk)) return EIO;
    }
    if (writing && (!interval || BENCH_BYTES % interval)) {
        uint64_t start = now();
        int err = kura_sync(r);
        sync += now() - start;
        if (err) return err;
    }
    uint64_t first = times[0];
    qsort(times, ops, sizeof(times[0]), compare_times);
    printf("%s,%s%s,%zu,%zu,%u,%" PRIu64 ",%" PRIu64 ",%" PRIu64
           ",%" PRIu64 ",%" PRIu64 ",%" PRIu64 ",%" PRIu64 "\n",
           layer, hot == 65536 ? "hot64k_" : hot ? "hot4k_" : random ? "rand_" : "seq_", writing ? (interval ? "write_sync8k" : "write") : "read",
           chunk, ops, BENCH_BYTES, total, first, times[(ops-1)/2],
           times[(95*ops+99)/100-1], times[(99*ops+99)/100-1], times[ops-1], sync);
    return 0;
}

int bench_io(const kura_resource *r, const char *layer, unsigned char *buf,
             size_t chunk, bool writing, bool random, bool verify, bench_clock now)
{
    return measure(r, layer, buf, chunk, writing, random, verify, 0, false, now);
}

int bench_write_sync8k(const kura_resource *r, const char *layer, unsigned char *buf,
                         size_t chunk, bench_clock now)
{
    const size_t interval = 8192;
    if (!chunk || interval % chunk) return EINVAL;
    return measure(r, layer, buf, chunk, true, false, false, interval, false, now);
}

int bench_hot_read(const kura_resource *r, const char *layer, unsigned char *buf, size_t span, bench_clock now)
{
    if (span != 4096 && span != 65536) return EINVAL;
    return measure(r, layer, buf, 512, false, false, true, 0, span, now);
}

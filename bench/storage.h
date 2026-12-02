#ifndef KURA_BENCH_STORAGE_H
#define KURA_BENCH_STORAGE_H

#include "kura/resource.h"
#include <stdbool.h>

#define BENCH_BYTES (1024u * 1024u)
#define BENCH_MAX_CHUNK 16384u

/* Caller supplies one DMA-compatible transfer buffer; single benchmarking task.
 * clock callback returns monotonic nanoseconds. CSV latency columns are ns. */
typedef uint64_t (*bench_clock)(void);
int bench_io(const kura_resource *, const char *layer, unsigned char *buffer,
             size_t chunk, bool writing, bool random, bool verify, bench_clock);
/* Sequential write with an explicit durability barrier every 8 KiB.
 * 8 KiB must be a multiple of chunk. Reports accumulated barrier time. */
int bench_write_sync8k(const kura_resource *, const char *layer, unsigned char *,
                         size_t chunk, bench_clock);
int bench_hot_read(const kura_resource *, const char *layer, unsigned char *, size_t span, bench_clock);
bool bench_matches(const unsigned char *, uint64_t offset, size_t length);
void bench_pattern(unsigned char *, uint64_t offset, size_t length);
void bench_header(void);

#endif

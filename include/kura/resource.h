#ifndef KURA_RESOURCE_H
#define KURA_RESOURCE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Borrowed backend and buffers. Exactly one caller at a time per handle.
 * Callbacks return a positive errno value or 0, and report confirmed bytes.
 * A short successful operation is allowed. A zero-byte read means EOF.
 * Handles expose only a fixed address range [0, extent). A writer can
 * populate a newly created file within that range. No implicit sync. */
typedef struct {
    void *context;
    uint64_t extent;
    int (*read)(void *, uint64_t, void *, size_t, size_t *);
    int (*write)(void *, uint64_t, const void *, size_t, size_t *);
    int (*sync)(void *);
} kura_resource;

int kura_read_exact(const kura_resource *, uint64_t, void *, size_t, size_t *done);
int kura_write_exact(const kura_resource *, uint64_t, const void *, size_t, size_t *done);
int kura_sync(const kura_resource *);

#ifdef __cplusplus
}
#endif
#endif

#ifndef KURA_WINDOW_H
#define KURA_WINDOW_H
#include "kura/resource.h"
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Read-only view over an immutable resource. All storage is borrowed.
 * Use caller-supplied memory only while the view owns it exclusively.
 * Destroy/rebind on mutation, reconnect, or media change. */
typedef struct {
    const kura_resource *source;
    unsigned char *buffer;
    size_t capacity, valid;
    uint64_t start, previous, next, mask;
    bool have_next;
} kura_window;

int kura_window_bind(kura_window *, const kura_resource *, void *buffer, size_t capacity,
                     kura_resource *out);
/* Direct-mapped immutable pages. Slots and page storage belong to the caller.
 * Both page size and slot count must be powers of two. */
typedef struct {
    kura_window *slots;
    size_t count, page_size;
    unsigned shift;
    uint64_t next;
    bool have_next;
} kura_pages;

int kura_pages_bind(kura_pages *, kura_window *slots, size_t count, const kura_resource *source,
                    void *storage, size_t storage_size, size_t page_size, kura_resource *out);
#ifdef __cplusplus
}
#endif
#endif

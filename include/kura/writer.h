#ifndef KURA_WRITER_H
#define KURA_WRITER_H
#include "kura/resource.h"

#ifdef __cplusplus
extern "C" {
#endif

/* Sequential write view starting at offset zero. Accepted bytes can reside in
 * the caller's staging buffer until sync. After any backend failure the view
 * stays failed. Inspect the destination before deciding where to resume. */
typedef struct {
    const kura_resource *destination;
    unsigned char *buffer;
    size_t capacity, used;
    uint64_t submitted;
    int error;
} kura_writer;

int kura_writer_bind(kura_writer *, const kura_resource *, void *, size_t, kura_resource *);
#ifdef __cplusplus
}
#endif
#endif

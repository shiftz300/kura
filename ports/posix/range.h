#ifndef KURA_RANGE_H
#define KURA_RANGE_H

#include "kura/resource.h"
#include <stdbool.h>

/* Experimental immutable single-resource peer. Caller owns a connected stream,
 * sets socket timeouts, and closes/reconnects it after any transport error.
 * This handle has exclusive access to both directions of the socket. */
typedef struct {
    int fd;
    size_t chunk;
    unsigned depth;
    bool failed;
} kura_range;

int kura_range_attach(kura_range *, int fd, size_t chunk, unsigned depth, kura_resource *);

#endif

#ifndef KURA_SERVE_H
#define KURA_SERVE_H
#include "kura/resource.h"

/* Serve one immutable resource until clean EOF between requests or error.
 * Connected stream has exclusive ownership for this call. Caller handles
 * deadlines, close, and supplies KURA_RANGE_LIMIT bytes of workspace. */
int kura_range_serve(int fd, const kura_resource *, unsigned char *workspace, size_t size);
#endif

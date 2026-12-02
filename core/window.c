#include "kura/window.h"
#include <errno.h>
#include <string.h>

static int window_read(void *context, uint64_t off, void *dst, size_t n, size_t *done)
{
    kura_window *w = context;
    *done = 0;
    int err = 0;
    bool hit = off >= w->start && off - w->start < w->valid;
    // Two nearby requests to the same page establish locality. Aligning the
    // fill retains the first sector when the client revisits the entire page.
    uint64_t page = off - off % w->capacity;
    bool nearby = w->have_next && w->previous >= page && w->previous-page < w->capacity;
    if (!hit && n < w->capacity && w->have_next && (off == w->next || nearby)) {
        w->start = page;
        uint64_t remaining = w->source->extent-page;
        size_t fill = remaining < w->capacity ? (size_t)remaining : w->capacity;
        err = kura_read_exact(w->source, page, w->buffer, fill, &w->valid);
        hit = off-page < w->valid;
        // A failed speculative prefix need not prevent the requested bytes
        // from being read. Try the precise range below if the prefix failed.
    }
    if (hit) {
        size_t index = (size_t)(off-w->start);
        size_t available = w->valid-index;
        *done = n < available ? n : available;
        memcpy(dst, w->buffer+index, *done);
        if (*done == n) err = 0;
    } else {
        err = kura_read_exact(w->source, off, dst, n, done);
    }
    w->previous = off;
    w->next = off + *done;
    w->have_next = err == 0;
    return err;
}

int kura_window_bind(kura_window *w, const kura_resource *r, void *buf, size_t cap, kura_resource *out)
{
    if (!w || !r || !r->read || !buf || !cap || !out || r == out) return EINVAL;
    *w = (kura_window){.source=r, .buffer=buf, .capacity=cap};
    *out = (kura_resource){.context=w, .extent=r->extent, .read=window_read};
    return 0;
}

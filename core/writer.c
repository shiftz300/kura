#include "kura/writer.h"
#include <errno.h>
#include <string.h>

static int submit(kura_writer *w, const void *data, size_t size)
{
    size_t done;
    w->error = kura_write_exact(w->destination, w->submitted, data, size, &done);
    w->submitted += done;
    return w->error;
}

static int flush(kura_writer *w)
{
    if (w->error || !w->used) return w->error;
    int err = submit(w, w->buffer, w->used);
    if (!err) w->used = 0;
    return err;
}

static int append(void *ctx, uint64_t offset, const void *src, size_t size, size_t *done)
{
    kura_writer *w = ctx;
    *done = 0;
    if (w->error) return w->error;
    if (offset != w->submitted + w->used) return ESPIPE;
    if (!w->used && size >= w->capacity) {
        // An already large request needs no intermediate copy.
        int err = submit(w, src, size);
        *done = (size_t)(w->submitted - offset);
        return err;
    }
    size_t room = w->capacity - w->used;
    *done = size < room ? size : room;
    memcpy(w->buffer + w->used, src, *done);
    w->used += *done;
    return w->used == w->capacity ? flush(w) : 0;
}

static int commit(void *ctx)
{
    kura_writer *w = ctx;
    int err = flush(w);
    if (err) return err;
    w->error = kura_sync(w->destination);
    return w->error;
}

int kura_writer_bind(kura_writer *w, const kura_resource *r, void *buf, size_t cap, kura_resource *out)
{
    if (!w || !r || !r->write || !r->sync || !buf || !cap || !out || r == out) return EINVAL;
    *w = (kura_writer){.destination=r, .buffer=buf, .capacity=cap};
    *out = (kura_resource){.context=w, .extent=r->extent, .write=append, .sync=commit};
    return 0;
}

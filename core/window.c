#include "kura/window.h"
#include <errno.h>
#include <string.h>

static int window_read(void *context, uint64_t off, void *dst, size_t n, size_t *done)
{
    kura_window *w = context;
    *done = 0;
    int err = 0;
    bool hit = off >= w->start && off - w->start < w->valid;
    if (!hit && n < w->capacity) {
        uint64_t page = w->mask ? off & ~w->mask : off - off % w->capacity;
        bool nearby = w->have_next && w->previous >= page && w->previous-page < w->capacity;
        if (w->have_next && (off == w->next || nearby)) {
            // Preserve a confirmed prefix of this immutable page. In particular
            // a second sequential read can continue from the file's SD cursor.
            size_t keep = w->start == page ? w->valid : 0;
            uint64_t remaining = w->source->extent-page;
            size_t fill = remaining < w->capacity ? (size_t)remaining : w->capacity;
            size_t added;
            err = kura_read_exact(w->source, page+keep, w->buffer+keep, fill-keep, &added);
            w->start = page;
            w->valid = keep+added;
            hit = off-page < w->valid;
            if (err && !hit) w->valid = 0;
        } else if (!w->valid && off == page) {
            err = kura_read_exact(w->source, off, w->buffer, n, &w->valid);
            w->start = off;
            *done = w->valid;
            memcpy(dst, w->buffer, *done);
            goto complete;
        }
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
complete:
    w->previous = off;
    w->next = off + *done;
    w->have_next = err == 0;
    return err;
}

int kura_window_bind(kura_window *w, const kura_resource *r, void *buf, size_t cap, kura_resource *out)
{
    if (!w || !r || !r->read || !buf || !cap || !out || r == out) return EINVAL;
    *w = (kura_window){.source=r, .buffer=buf, .capacity=cap,
                       .mask=(cap & (cap-1)) == 0 ? cap-1 : 0};
    *out = (kura_resource){.context=w, .extent=r->extent, .read=window_read};
    return 0;
}

static int pages_read(void *ctx, uint64_t off, void *dst, size_t n, size_t *done)
{
    kura_pages *p = ctx;
    size_t index = (off >> p->shift) & (p->count-1);
    kura_window *slot = &p->slots[index];
    bool sequential = p->have_next && off == p->next;
    p->have_next = false;
    bool resident = off >= slot->start && off-slot->start < slot->valid;
    if (!resident && n > p->page_size) {
        // Preserve the backend's multi-block I/O on cold large requests.
        return kura_read_exact(slot->source, off, dst, n, done);
    }
    size_t room = p->page_size - (off & (p->page_size-1));
    if (!resident && n == room && room == p->page_size) {
        int err = kura_read_exact(slot->source, off, slot->buffer, n, done);
        slot->start = off;
        slot->valid = *done;
        slot->previous = off;
        slot->next = off + *done;
        slot->have_next = err == 0;
        memcpy(dst, slot->buffer, *done);
        return err;
    }
    // The logical stream continues across slot boundaries even when this
    // particular slot last saw an unrelated page.
    if (!resident && sequential && room == p->page_size && n < room) {
        slot->have_next = true;
        slot->next = off;
    }
    int err = window_read(slot, off, dst, n < room ? n : room, done);
    p->next = off+*done;
    p->have_next = !err;
    return err;
}

int kura_pages_bind(kura_pages *p, kura_window *slots, size_t count, const kura_resource *source,
                    void *storage, size_t storage_size, size_t page_size, kura_resource *out)
{
    if (!p || !slots || !storage || !source || !source->read || !out || out == source ||
        !count || (count & (count-1)) || !page_size || (page_size & (page_size-1)) ||
        count > storage_size/page_size) return EINVAL;
    unsigned shift = 0;
    for (size_t n = page_size; n > 1; n >>= 1) ++shift;
    for (size_t i = 0; i < count; ++i) {
        slots[i] = (kura_window){.source=source, .buffer=(unsigned char *)storage+i*page_size,
                                .capacity=page_size, .mask=page_size-1};
    }
    *p = (kura_pages){.slots=slots, .count=count, .page_size=page_size, .shift=shift};
    *out = (kura_resource){.context=p, .extent=source->extent, .read=pages_read};
    return 0;
}

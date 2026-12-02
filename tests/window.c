#include "kura/window.h"
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line %d: %s\n", __LINE__, #x); exit(1); } } while (0)

typedef struct { size_t calls, last, confirmed; } fixture;
static int read_at(void *ctx, uint64_t off, void *dst, size_t n, size_t *done)
{
    fixture *f = ctx;
    f->calls++;
    f->last = n;
    *done = n < f->confirmed ? n : f->confirmed;
    for (size_t i = 0; i < *done; ++i) ((unsigned char *)dst)[i] = (unsigned char)(off + i);
    return n == *done ? 0 : EIO;
}

int main(void)
{
    fixture f = {.confirmed=64};
    kura_resource r = {.context=&f, .extent=32, .read=read_at}, view;
    kura_window w;
    unsigned char cache[8], out[16];
    size_t done;
    CHECK(!kura_window_bind(&w, &r, cache, sizeof(cache), &view));
    CHECK(!kura_read_exact(&view, 0, out, 2, &done) && f.last == 2);
    CHECK(!kura_read_exact(&view, 2, out, 2, &done) && f.last == 8);
    CHECK(!kura_read_exact(&view, 4, out, 4, &done) && f.calls == 2);
    CHECK(!kura_read_exact(&view, 8, out, 6, &done) && f.calls == 3 && out[5] == 13);
    CHECK(!kura_read_exact(&view, 29, out, 1, &done) && f.last == 1);
    CHECK(!kura_read_exact(&view, 30, out, 1, &done) && f.last == 8);
    CHECK(!kura_read_exact(&view, 1, out, 2, &done));
    f.confirmed = 3;
    CHECK(!kura_read_exact(&view, 3, out, 2, &done) && done == 2);
    CHECK(kura_read_exact(&view, 5, out, 6, &done) == EIO && done == 3);
    f.confirmed = 64;
    CHECK(!kura_window_bind(&w, &r, cache, sizeof(cache), &view));
    CHECK(!kura_read_exact(&view, 19, out, 1, &done));
    CHECK(!kura_read_exact(&view, 23, out, 1, &done) && f.last == 8);
    size_t calls = f.calls;
    CHECK(!kura_read_exact(&view, 16, out, 3, &done) && out[2] == 18 && f.calls == calls);
    return 0;
}

#include "kura/writer.h"
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line %d: %s\n", __LINE__, #x); exit(1); } } while (0)

typedef struct { unsigned writes, syncs; int error; char bytes[32]; } fixture;
static int store(void *ctx, uint64_t off, const void *buf, size_t n, size_t *done)
{
    fixture *f = ctx;
    *done = f->error && n ? n-1 : n;
    memcpy(f->bytes + off, buf, *done);
    ++f->writes;
    return f->error;
}
static int sync_file(void *ctx)
{
    fixture *f = ctx;
    ++f->syncs;
    return f->error;
}
int main(void)
{
    fixture f = {0};
    kura_resource r = {.context=&f, .extent=32, .write=store, .sync=sync_file}, out;
    char buffer[4];
    kura_writer w;
    size_t done;
    CHECK(!kura_writer_bind(&w, &r, buffer, sizeof(buffer), &out));
    CHECK(!kura_write_exact(&out, 0, "ab", 2, &done) && done == 2 && !f.writes);
    CHECK(kura_write_exact(&out, 1, "X", 1, &done) == ESPIPE && !done);
    CHECK(!kura_write_exact(&out, 2, "cdefg", 5, &done) && done == 5 && f.writes == 1);
    CHECK(!kura_sync(&out) && f.writes == 2 && f.syncs == 1 && !memcmp(f.bytes,"abcdefg",7));
    CHECK(!kura_write_exact(&out, 7, "1234", 4, &done) && w.submitted == 11);
    f.error = EIO;
    CHECK(kura_write_exact(&out, 11, "5678", 4, &done) == EIO && done == 3);
    CHECK(kura_sync(&out) == EIO && f.syncs == 1);
    CHECK(kura_write_exact(&out, 14, "x", 1, &done) == EIO && !done);
    CHECK(!kura_writer_bind(&w, &r, buffer, 4, &out));
    CHECK(!kura_write_exact(&out, 0, "x", 1, &done));
    CHECK(kura_sync(&out) == EIO && w.submitted == 0);
    return 0;
}

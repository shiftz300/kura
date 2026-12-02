#include "file.h"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line %d: %s\n", __LINE__, #x); exit(1); } } while (0)

struct source { unsigned calls; int error; size_t count; };
static int stub(void *context, uint64_t off, void *dst, size_t len, size_t *done)
{
    struct source *s = context;
    s->calls++;
    if (s->count <= len) memset(dst, (int)off, s->count);
    *done = s->count;
    return s->error;
}
static int failing_sync(void *unused) { (void)unused; return EIO; }

int main(void)
{
    struct source s = {.count=1};
    kura_resource r = {.context=&s, .extent=4, .read=stub, .sync=failing_sync};
    unsigned char bytes[4] = {0};
    size_t done;
    CHECK(kura_read_exact(&r, 0, bytes, 4, &done) == 0 && done == 4 && s.calls == 4);
    CHECK(memcmp(bytes, "\0\1\2\3", 4) == 0);
    CHECK(kura_read_exact(&r, UINT64_MAX, bytes, 1, &done) == ERANGE && done == 0);
    CHECK(kura_read_exact(&r, 4, NULL, 0, &done) == 0 && s.calls == 4);
    CHECK(kura_read_exact(&r, 3, bytes, 2, &done) == ERANGE && s.calls == 4);
    CHECK(kura_write_exact(&r, 0, bytes, 1, &done) == ENOTSUP);
    CHECK(kura_read_exact(&r, 0, NULL, 1, &done) == EINVAL);
    CHECK(kura_sync(&r) == EIO);
    s.error = ENODEV;
    CHECK(kura_read_exact(&r, 0, bytes, 4, &done) == ENODEV && done == 1);
    s.error = 0;
    s.count = 5;
    CHECK(kura_read_exact(&r, 0, bytes, 4, &done) == EIO && done == 0);
    s.count = 0;
    CHECK(kura_read_exact(&r, 0, bytes, 4, &done) == ENODATA && done == 0);

    char path[] = "/tmp/kura-test-XXXXXX";
    int fd = mkstemp(path);
    CHECK(fd >= 0 && unlink(path) == 0);
    kura_file file;
    r = kura_file_bind(&file, fd, 8, true);
    CHECK(kura_write_exact(&r, 0, "abcd", 4, &done) == 0 && done == 4);
    CHECK(kura_sync(&r) == 0);
    CHECK(kura_read_exact(&r, 2, bytes, 4, &done) == ENODATA && done == 2);
    CHECK(kura_write_exact(&r, 4, "efgh", 4, &done) == 0);
    CHECK(kura_read_exact(&r, 4, bytes, 4, &done) == 0 && !memcmp(bytes, "efgh", 4));
    CHECK(close(fd) == 0);
    CHECK(kura_read_exact(&r, 0, bytes, 1, &done) == EBADF && done == 0);
    return 0;
}

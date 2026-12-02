#include "storage.h"
#include "file.h"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#ifdef __APPLE__
#include <mach/mach_time.h>
static mach_timebase_info_data_t timebase;
#endif

static uint64_t now(void)
{
#ifdef __APPLE__
    uint64_t ticks = mach_absolute_time();
    return ticks / timebase.denom * timebase.numer +
           ticks % timebase.denom * timebase.numer / timebase.denom;
#else
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) abort();
    return (uint64_t)ts.tv_sec * 1000000000u + ts.tv_nsec;
#endif
}

static int mem_read(void *ctx, uint64_t off, void *buf, size_t size, size_t *done)
{
    memcpy(buf, (unsigned char *)ctx + off, size);
    *done = size;
    return 0;
}

static int run(int fd, const char *path, bool keep)
{
    static unsigned char buf[BENCH_MAX_CHUNK], data[BENCH_BYTES];
    const size_t chunks[] = {512, 2048, 8192, 16384};
    kura_file file;
    kura_resource disk = kura_file_bind(&file, fd, BENCH_BYTES, true);
    bench_pattern(data, 0, sizeof(data));
    kura_resource memory = {.context=data, .extent=sizeof(data), .read=mem_read};
    bench_header();
    int err = 0;
    for (size_t i = 0; !err && i < sizeof(chunks)/sizeof(chunks[0]); ++i) {
        err = bench_io(&disk, "file", buf, chunks[i], true, false, false, now);
        if (close(fd) && !err) err = errno;
        fd = -1;
        if (err) break;
        fd = open(path, O_RDWR);
        if (fd < 0) { err = errno; break; }
        disk = kura_file_bind(&file, fd, BENCH_BYTES, true);
        err = bench_io(&disk, "file", buf, chunks[i], false, false, true, now);
        if (!err) err = bench_io(&disk, "file", buf, chunks[i], false, true, true, now);
        if (!err) err = bench_io(&memory, "memcpy", buf, chunks[i], false, false, true, now);
    }
    if (fd >= 0 && close(fd) && !err) err = errno;
    if (!keep && unlink(path) && !err) err = errno;
    return err;
}

int main(int argc, char **argv)
{
#ifdef __APPLE__
    if (mach_timebase_info(&timebase) != KERN_SUCCESS) return 1;
#endif
    if (argc > 2) { fprintf(stderr, "usage: %s [new fixture file]\n", argv[0]); return 2; }
    char temp[] = "/tmp/kura-bench-XXXXXX";
    bool keep = argc == 2;
    const char *path = keep ? argv[1] : temp;
    int fd = keep ? open(path, O_RDWR | O_CREAT | O_EXCL, 0600) : mkstemp(temp);
    int err = fd < 0 ? errno : run(fd, path, keep);
    if (err) fprintf(stderr, "%s: %s\n", path, strerror(err));
    return err != 0;
}

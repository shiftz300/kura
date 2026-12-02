#include "file.h"
#include <errno.h>
#include <limits.h>
#include <unistd.h>

static int position(kura_file *file, uint64_t offset)
{
    off_t target = (off_t)offset;
    if (target < 0 || (uint64_t)target != offset) return EOVERFLOW;
    if (file->positioned && file->position == offset) return 0;
    file->positioned = false;
    off_t actual = lseek(file->fd, target, SEEK_SET);
    if (actual < 0) return errno;
    if (actual != target) return ERANGE;
    file->position = offset;
    file->positioned = true;
    return 0;
}

static int file_io(void *context, uint64_t offset, void *dst, const void *src,
                   size_t size, size_t *count)
{
    kura_file *file = context;
    int err = position(file, offset);
    if (err) return err;
    if (size > INT_MAX) size = INT_MAX;
    ssize_t result;
    do {
        result = src ? write(file->fd, src, size) : read(file->fd, dst, size);
    } while (result < 0 && errno == EINTR);
    if (result < 0) {
        file->positioned = false;
        return errno;
    }
    *count = (size_t)result;
    file->position += *count;
    return 0;
}

static int file_read(void *f, uint64_t off, void *buf, size_t n, size_t *count)
{
    return file_io(f, off, buf, NULL, n, count);
}

static int file_write(void *f, uint64_t off, const void *buf, size_t n, size_t *count)
{
    return file_io(f, off, NULL, buf, n, count);
}

static int file_sync(void *context)
{
    kura_file *file = context;
    int rc;
    do {
        rc = fsync(file->fd);
    } while (rc < 0 && errno == EINTR);
    return rc < 0 ? errno : 0;
}

kura_resource kura_file_bind(kura_file *file, int fd, uint64_t extent, bool writable)
{
    *file = (kura_file){.fd = fd};
    return (kura_resource){file, extent, file_read, writable ? file_write : NULL,
                           writable ? file_sync : NULL};
}

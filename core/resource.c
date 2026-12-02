#include "kura/resource.h"
#include <errno.h>
#include <stdbool.h>

static int transfer(const kura_resource *r, uint64_t offset, void *dst,
                    const void *src, size_t length, size_t *done, bool writing)
{
    if (!done) return EINVAL;
    *done = 0;
    if (!r || (length && !dst && !src)) return EINVAL;
    if (offset > r->extent || length > r->extent - offset) return ERANGE;
    if (writing ? !r->write : !r->read) return ENOTSUP;
    while (*done < length) {
        size_t count = 0;
        size_t left = length - *done;
        int err;
        if (writing) {
            err = r->write(r->context, offset + *done,
                           (const unsigned char *)src + *done, left, &count);
        } else {
            err = r->read(r->context, offset + *done,
                          (unsigned char *)dst + *done, left, &count);
        }
        if (count > left) return EIO;
        *done += count;
        if (err) return err;
        if (!count) return writing ? EIO : ENODATA;
    }
    return 0;
}

int kura_read_exact(const kura_resource *r, uint64_t off, void *buf, size_t n, size_t *done)
{
    return transfer(r, off, buf, NULL, n, done, false);
}

int kura_write_exact(const kura_resource *r, uint64_t off, const void *buf, size_t n, size_t *done)
{
    return transfer(r, off, NULL, buf, n, done, true);
}

int kura_sync(const kura_resource *r)
{
    if (!r) return EINVAL;
    return r->sync ? r->sync(r->context) : ENOTSUP;
}

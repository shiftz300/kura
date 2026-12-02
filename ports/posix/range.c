#include "range.h"
#include "serve.h"
#include "kura/range_wire.h"
#include <errno.h>
#include <string.h>
#include <sys/socket.h>

static int socket_io(int fd, void *dst, const void *src, size_t size, size_t *done)
{
    *done = 0;
    while (*done < size) {
        ssize_t n;
        if (src) {
#ifdef MSG_NOSIGNAL
            const int flags = MSG_NOSIGNAL;
#else
            const int flags = 0;
#endif
            n = send(fd, (const unsigned char *)src + *done, size - *done, flags);
        } else {
            n = recv(fd, (unsigned char *)dst + *done, size - *done, 0);
        }
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return n < 0 ? errno : ENODATA;
        *done += (size_t)n;
    }
    return 0;
}

static int range_read(void *ctx, uint64_t off, void *dst, size_t size, size_t *done)
{
    kura_range *peer = ctx;
    if (peer->failed) return ENOTCONN;
    size_t issued = 0;
    *done = 0;
    const size_t window = peer->chunk * peer->depth;
    int err = 0;
    while (*done < size) {
        while (issued < size && issued - *done < window) {
            size_t chunk = size - issued < peer->chunk ? size - issued : peer->chunk;
            unsigned char request[KURA_RANGE_HEADER];
            kura_be_store(request, 8, off + issued);
            kura_be_store(request + 8, 4, chunk);
            size_t sent;
            err = socket_io(peer->fd, NULL, request, sizeof(request), &sent);
            if (err) goto failed;
            issued += chunk;
        }
        size_t chunk = issued - *done < peer->chunk ? issued - *done : peer->chunk;
        size_t received;
        err = socket_io(peer->fd, (unsigned char *)dst + *done, NULL, chunk, &received);
        *done += received;
        if (err) goto failed;
    }
    return 0;
failed:
    peer->failed = true;
    return err;
}

static int prepare_stream(int fd)
{
    (void)fd;
#ifdef SO_NOSIGPIPE
    const int enabled = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &enabled, sizeof(enabled)) != 0) return errno;
#endif
    return 0;
}

int kura_range_attach(kura_range *peer, int fd, size_t chunk, unsigned depth, kura_resource *out)
{
    if (!peer || !out || fd < 0 || !chunk || chunk > KURA_RANGE_LIMIT || !depth || depth > 32)
        return EINVAL;
    int err = prepare_stream(fd);
    if (err) return err;
    unsigned char header[KURA_RANGE_HEADER];
    size_t got;
    err = socket_io(fd, header, NULL, sizeof(header), &got);
    if (err) return err;
    if (memcmp(header, KURA_RANGE_MAGIC, 4)) return EPROTO;
    *peer = (kura_range){.fd=fd, .chunk=chunk, .depth=depth};
    *out = (kura_resource){.context=peer, .extent=kura_be_load(header + 4, 8), .read=range_read};
    return 0;
}

int kura_range_serve(int fd, const kura_resource *r, unsigned char *workspace, size_t size)
{
    if (fd < 0 || !r || !r->read || !workspace || size < KURA_RANGE_LIMIT) return EINVAL;
    int err = prepare_stream(fd);
    if (err) return err;
    unsigned char header[KURA_RANGE_HEADER] = KURA_RANGE_MAGIC;
    kura_be_store(header + 4, 8, r->extent);
    size_t done;
    err = socket_io(fd, NULL, header, sizeof(header), &done);
    while (!err) {
        err = socket_io(fd, header, NULL, sizeof(header), &done);
        if (err == ENODATA && !done) return 0;
        if (err) break;
        uint64_t off = kura_be_load(header, 8);
        size_t count = (size_t)kura_be_load(header + 8, 4);
        if (!count || count > KURA_RANGE_LIMIT) return EPROTO;
        err = kura_read_exact(r, off, workspace, count, &done);
        if (!err) err = socket_io(fd, NULL, workspace, count, &done);
    }
    return err;
}

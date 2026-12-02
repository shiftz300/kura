#include "udp.h"
#include "file.h"
#include <fcntl.h>
#include <errno.h>
#include <netdb.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

static int dial(const char *host, const char *port)
{
    struct addrinfo hint = {.ai_socktype=SOCK_DGRAM}, *list;
    int status = getaddrinfo(host, port, &hint, &list);
    if (status) {
        fprintf(stderr, "address lookup: %s\n", gai_strerror(status));
        return -1;
    }
    int sock = -1, error = EHOSTUNREACH;
    for (struct addrinfo *addr = list; addr; addr = addr->ai_next) {
        sock = socket(addr->ai_family, addr->ai_socktype, addr->ai_protocol);
        if (sock < 0) { error = errno; continue; }
        struct timeval timeout = {.tv_sec=10};
        if (!setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) &&
            !setsockopt(sock, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) &&
            !connect(sock, addr->ai_addr, addr->ai_addrlen)) break;
        error = errno;
        close(sock);
        sock = -1;
    }
    freeaddrinfo(list);
    if (sock < 0) fprintf(stderr, "connection: %s\n", strerror(error));
    return sock;
}

static int receive_file(int fd, const kura_resource *source)
{
    kura_file file;
    kura_resource out = kura_file_bind(&file, fd, source->extent, true);
    unsigned char buffer[64 * KURA_UDP_PAYLOAD];
    for (uint64_t off = 0; off < source->extent;) {
        uint64_t remaining = source->extent - off;
        size_t len = remaining < sizeof(buffer) ? (size_t)remaining : sizeof(buffer), done;
        int err = kura_read_exact(source, off, buffer, len, &done);
        if (!err) err = kura_write_exact(&out, off, buffer, len, &done);
        if (err) return err;
        off += len;
    }
    return kura_sync(&out);
}

static int save(const char *path, const kura_resource *source)
{
    const char suffix[] = ".kura-XXXXXX";
    size_t len = strlen(path);
    if (SIZE_MAX - len < sizeof(suffix)) return ENAMETOOLONG;
    char *temp = malloc(len + sizeof(suffix));
    if (!temp) return ENOMEM;
    memcpy(temp, path, len);
    memcpy(temp + len, suffix, sizeof(suffix));
    int fd = mkstemp(temp);
    int err = fd < 0 ? errno : 0;
    if (fd >= 0) {
        err = receive_file(fd, source);
        if (close(fd) && !err) err = errno;
        // POSIX link publishes atomically and refuses an existing destination.
        if (!err && link(temp, path)) err = errno;
        if (unlink(temp) && !err) err = errno;
    }
    free(temp);
    return err;
}

int main(int argc, char **argv)
{
    if (argc != 4 && argc != 5) {
        fprintf(stderr, "usage: kura-get HOST PORT NEW_FILE [WINDOW]\n");
        return 2;
    }
    char *end = NULL;
    long window = argc == 5 ? strtol(argv[4], &end, 10) : 8;
    if ((end && *end) || window < 1 || window > KURA_UDP_MAX_WINDOW) return 2;
    int sock = dial(argv[1], argv[2]);
    if (sock < 0) return 1;
    uint32_t nonce;
    int random_fd = open("/dev/urandom", O_RDONLY);
    if (random_fd < 0 || read(random_fd, &nonce, sizeof(nonce)) != sizeof(nonce)) {
        perror("random source");
        if (random_fd >= 0) close(random_fd);
        close(sock);
        return 1;
    }
    close(random_fd);
    kura_udp peer;
    kura_resource src;
    int err = kura_udp_attach(&peer, sock, nonce, (unsigned)window, &src);
    if (!err) err = save(argv[3], &src);
    if (close(sock) && !err) err = errno;
    if (err) fprintf(stderr, "download: %s\n", strerror(err));
    return err != 0;
}

#include "udp.h"
#include "file.h"
#include <fcntl.h>
#include <inttypes.h>
#include <time.h>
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

static void report_retry(uint32_t id, unsigned timeout)
{
    fprintf(stderr, "READ_RETRY id=%" PRIu32 " rto_ms=%u\n", id, timeout);
}

static void report_winner(uint32_t id, unsigned attempt, unsigned elapsed)
{
    fprintf(stderr, "RETRIED_DATA id=%" PRIu32 " attempt=%u elapsed_ms=%u\n", id, attempt, elapsed);
}

// One millisecond bins. The overflow bucket reports the observed maximum.
static uint64_t samples, latency_bins[1001];
static unsigned maximum;
static void completion(unsigned ms)
{
    ++samples;
    ++latency_bins[ms < 1000 ? ms : 1000];
    if (ms > maximum) maximum = ms;
}
static unsigned p99(void)
{
    uint64_t rank = samples - samples/100;
    for (unsigned i = 0; i < 1000; ++i) {
        if (rank <= latency_bins[i]) return i;
        rank -= latency_bins[i];
    }
    return maximum;
}
int main(int argc, char **argv)
{
    bool tagged = argc > 1 && !strcmp(argv[1], "--trace-attempts");
    bool trace = tagged || (argc > 1 && !strcmp(argv[1], "--trace-retries"));
    bool stats = trace || (argc > 1 && !strcmp(argv[1], "--stats"));
    if (stats) { --argc; ++argv; }
    if (argc != 4 && argc != 5) {
        fprintf(stderr, "usage: kura-get [--stats | --trace-retries | --trace-attempts] HOST PORT NEW_FILE [WINDOW]\n");
        return 2;
    }
    char *end = NULL;
    long window = argc == 5 ? strtol(argv[4], &end, 10) : KURA_UDP_DEFAULT_WINDOW;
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
    unsigned hello_retries = err ? 0 : peer.retries;
    if (!err && stats) peer.on_completion_ms = completion;
    if (!err && trace) peer.on_read_retry = report_retry;
    if (!err && tagged) peer.on_retried_data = report_winner;
    struct timespec start, finish;
    if (!err && stats && clock_gettime(CLOCK_MONOTONIC, &start)) err = errno;
    if (!err) err = save(argv[3], &src);
    if (!err && stats) {
        if (clock_gettime(CLOCK_MONOTONIC, &finish)) err = errno;
        else printf("bytes=%" PRIu64 " seconds=%.6f retries=%u hello_retries=%u read_p99_ms=%u read_max_ms=%u\n", src.extent,
                    finish.tv_sec-start.tv_sec+(finish.tv_nsec-start.tv_nsec)*1e-9, peer.retries, hello_retries, p99(), maximum);
    }
    if (close(sock) && !err) err = errno;
    if (err) fprintf(stderr, "download: %s\n", strerror(err));
    return err != 0;
}

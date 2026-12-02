/* Benchmark worker. stdin is a connected TCP or bound UDP socket. */
#include "file.h"
#ifdef KURA_BENCH_UDP
#include "udp.h"
#else
#include "serve.h"
#include "kura/range_wire.h"
#endif
#include <sys/stat.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int memory_read(void *ctx, uint64_t off, void *buf, size_t len, size_t *done)
{
    memcpy(buf, (const unsigned char *)ctx + off, len);
    *done = len;
    return 0;
}

int main(int argc, char **argv)
{
    if (argc != 3) return 2;
    bool memory = strcmp(argv[1], "memory") == 0;
    if (!memory && strcmp(argv[1], "file")) return 2;
    int fd = open(argv[2], O_RDONLY);
    if (fd < 0) return 1;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size < 0) { close(fd); return 1; }
    uint64_t size = (uint64_t)st.st_size;
    kura_file file;
    kura_resource r = kura_file_bind(&file, fd, size, false);
    unsigned char *data = NULL;
    int err = 0;
    if (memory) {
        if (size > 1024u * 1024u) { close(fd); return 1; }
        data = malloc(size ? (size_t)size : 1);
        size_t done;
        err = data ? kura_read_exact(&r, 0, data, (size_t)size, &done) : ENOMEM;
    }
    if (data) r = (kura_resource){.context=data, .extent=size, .read=memory_read};
#ifdef KURA_BENCH_UDP
    unsigned char buffer[KURA_UDP_PACKET+1];
    // Each worker serves a single fixed benchmark fixture until terminated
    // by its parent. A new process gets a separate socket.
    while (!err) err = kura_udp_serve_one(STDIN_FILENO, 1, &r, buffer, sizeof(buffer));
#else
    unsigned char buffer[KURA_RANGE_LIMIT];
    if (!err) err = kura_range_serve(STDIN_FILENO, &r, buffer, sizeof(buffer));
#endif
    if (close(fd) && !err) err = errno;
    free(data);
    if (err) fprintf(stderr, "range worker: %s\n", strerror(err));
    return err != 0;
}

#include "range.h"
#include "serve.h"
#include "kura/range_wire.h"
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line %d: %s\n", __LINE__, #x); exit(1); } } while (0)

static int generated(void *unused, uint64_t off, void *buf, size_t n, size_t *done)
{
    (void)unused;
    for (size_t i = 0; i < n; ++i) ((unsigned char *)buf)[i] = (unsigned char)(off + i);
    *done = n;
    return 0;
}

int main(void)
{
    int fd[2];
    CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, fd));
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        close(fd[0]);
        kura_resource r = {.extent=UINT64_MAX, .read=generated};
        unsigned char workspace[KURA_RANGE_LIMIT];
        int err = kura_range_serve(fd[1], &r, workspace, sizeof(workspace));
        close(fd[1]);
        _exit(err ? 1 : 0);
    }
    close(fd[1]);
    kura_range peer;
    kura_resource remote;
    CHECK(!kura_range_attach(&peer, fd[0], 512, 4, &remote));
    unsigned char buf[33001];
    size_t done;
    uint64_t offset = (UINT64_C(1) << 40) + 123;
    CHECK(!kura_read_exact(&remote, offset, buf, sizeof(buf), &done) && done == sizeof(buf));
    for (size_t i = 0; i < done; ++i) CHECK(buf[i] == (unsigned char)(offset + i));
    CHECK(close(fd[0]) == 0);
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);

    CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, fd));
    unsigned char truncated[KURA_RANGE_HEADER + 2] = KURA_RANGE_MAGIC;
    kura_be_store(truncated + 4, 8, 8);
    CHECK(write(fd[1], truncated, sizeof(truncated)) == sizeof(truncated));
    CHECK(!shutdown(fd[1], SHUT_WR));
    CHECK(!kura_range_attach(&peer, fd[0], 8, 1, &remote));
    CHECK(kura_read_exact(&remote, 0, buf, 8, &done) == ENODATA && done == 2);
    CHECK(kura_read_exact(&remote, 0, buf, 8, &done) == ENOTCONN && !done);
    close(fd[0]);
    close(fd[1]);
    return 0;
}

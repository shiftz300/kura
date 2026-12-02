#include "file.h"
#include "range.h"
#include "serve.h"
#include "storage.h"
#include "esp_heap_caps.h"
#include "esp_netif.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "lwip/sockets.h"
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>

typedef struct {
    TaskHandle_t owner;
    kura_resource source;
    int socket;
    unsigned char *buffer;
    int result;
} session;

static void serve_task(void *ctx)
{
    session *s = ctx;
    s->result = kura_range_serve(s->socket, &s->source, s->buffer, BENCH_MAX_CHUNK);
    if (close(s->socket) && !s->result) s->result = errno;
    xTaskNotifyGive(s->owner);
    vTaskDelete(NULL);
}

static int configure(int fd)
{
    struct timeval tv = {.tv_sec=5};
    int on = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) ||
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv)) ||
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &on, sizeof(on))) return errno;
    return 0;
}

static int transfer(int client, int server, int file_fd, unsigned char *server_buf,
                    unsigned char *client_buf, unsigned depth, bench_clock now)
{
    kura_file file;
    session s = {.owner=xTaskGetCurrentTaskHandle(), .socket=server, .buffer=server_buf,
                 .source=kura_file_bind(&file, file_fd, BENCH_BYTES, false)};
    if (xTaskCreate(serve_task, "range-read", 4096, &s, 3, NULL) != pdPASS) {
        close(server);
        return ENOMEM;
    }
    kura_range peer;
    kura_resource r;
    int err = kura_range_attach(&peer, client, 4096, depth, &r);
    if (!err) err = bench_io(&r, depth == 1 ? "lwip_file_d1" : "lwip_file_d4", client_buf,
                             BENCH_MAX_CHUNK, false, false, true, now);
    shutdown(client, SHUT_RDWR);
    ulTaskNotifyTake(pdTRUE, portMAX_DELAY);
    return err ? err : s.result;
}

int cyd_loopback_bench(const char *path, unsigned char *server_buf, bench_clock now)
{
    if (esp_netif_init() != ESP_OK) return EIO;
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener < 0) return errno;
    struct sockaddr_in addr = {.sin_family=AF_INET, .sin_addr.s_addr=htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    int err = 0;
    if (bind(listener, (struct sockaddr *)&addr, len) || listen(listener, 1) ||
        getsockname(listener, (struct sockaddr *)&addr, &len)) err = errno;
    int file_fd = open(path, O_RDONLY);
    if (file_fd < 0 && !err) err = errno;
    unsigned char *buf = heap_caps_malloc(BENCH_MAX_CHUNK, MALLOC_CAP_8BIT);
    if (!buf && !err) err = ENOMEM;
    for (unsigned depth = 1; !err && depth <= 4; depth *= 4) {
        int client = socket(AF_INET, SOCK_STREAM, 0);
        if (client < 0) { err = errno; break; }
        err = configure(client);
        if (!err && connect(client, (struct sockaddr *)&addr, len)) err = errno;
        if (!err) {
            int server = accept(listener, NULL, NULL);
            if (server < 0) err = errno;
            else {
                err = configure(server);
                if (!err) err = transfer(client, server, file_fd, server_buf, buf, depth, now);
                else close(server);
            }
        }
        if (close(client) && !err) err = errno;
    }
    heap_caps_free(buf);
    if (file_fd >= 0 && close(file_fd) && !err) err = errno;
    if (close(listener) && !err) err = errno;
    return err;
}

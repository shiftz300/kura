// One nonblocking HTTP/1.1 connection, polled by the SD owner alongside UDP.
// The caller provides scratch from the idle file-serving cache.
#pragma once
#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <strings.h>
#include <fcntl.h>
#ifdef ARDUINO_ARCH_ESP32
#include <lwip/sockets.h>
#else
#include <arpa/inet.h>
#include <sys/socket.h>
#include <unistd.h>
#endif
#include "object_wire.hpp"

class ObjectHttp {
    static constexpr size_t headers = 2048, input = headers + KOW1_MAX_PACKET;
    int listener = -1, client = -1;
    size_t received = 0, sent = 0, pending = 0;
    uint32_t since = 0;
    bool close_after = false;
    void drop() {
        if (client >= 0) close(client);
        client = -1;
        received = sent = pending = 0;
        close_after = false;
    }
    static bool nonblocking(int fd) { return fcntl(fd, F_SETFL, O_NONBLOCK) >= 0; }
public:
    static constexpr size_t scratch_size = input + 1 + 512 + KOW1_MAX_PACKET;
    int begin(uint32_t address, uint16_t port) {
        sockaddr_in local{};
        local.sin_family = AF_INET;
        local.sin_addr.s_addr = address;
        local.sin_port = htons(port);
        listener = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        if (listener < 0) return errno;
        int reuse = 1;
        setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, &reuse, sizeof(reuse));
        if (nonblocking(listener) && !bind(listener, (sockaddr*)&local, sizeof(local)) &&
            !listen(listener, 2)) return 0;
        const int error = errno;
        end();
        return error;
    }
    void end() {
        drop();
        if (listener >= 0) close(listener);
        listener = -1;
    }
    template<class Dispatch>
    void poll(uint32_t now, uint8_t *buf, Dispatch dispatch) {
        if (listener < 0) return;
        if (client < 0) {
            client = accept(listener, nullptr, nullptr);
            if (client < 0) return;
            if (!nonblocking(client)) { drop(); return; }
            since = now;
        }
        if (now - since >= 5000) { drop(); return; }
        auto *out = buf + input + 1;
        if (!pending) {
            ssize_t n = recv(client, buf + received, input - received, 0);
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) return;
            if (n <= 0) { drop(); return; }
            if (!received) since = now;
            received += n;
            buf[received] = 0;
            char *start = reinterpret_cast<char*>(buf);
            char *boundary = strstr(start, "\r\n\r\n");
            if (!boundary) { if (received >= headers) drop(); return; }
            size_t head = boundary - start + 4;
            if (head > headers) { drop(); return; }
            constexpr char post[] = "POST /kow1 HTTP/1.1\r\n";
            constexpr char options[] = "OPTIONS /kow1 HTTP/1.1\r\n";
            bool preflight = !strncmp(start, options, sizeof(options)-1);
            size_t length = 0;
            bool valid = preflight || !strncmp(start, post, sizeof(post)-1);
            bool has_length = false;
            for (char *line = strstr(start,"\r\n")+2; line < boundary; ) {
                char *next = strstr(line,"\r\n");
                if (!strncasecmp(line,"Content-Length:",15)) {
                    char *p = line+15;
                    while (*p==' ' || *p=='\t') ++p;
                    char *end;
                    length = strtoul(p, &end, 10);
                    valid &= !has_length && *p >= '0' && *p <= '9' && end == next && length <= KOW1_MAX_PACKET;
                    has_length = true;
                }
                if (!strncasecmp(line,"Transfer-Encoding:",18)) valid = false;
                line = next+2;
            }
            valid &= preflight ? !length : has_length && length >= KOW1_HEADER + KOW1_TAG + 1;
            if (valid && received < head + length) return;
            valid &= received == head + length;
            size_t bytes = valid && !preflight ? dispatch(buf+head, length, out+512) : 0;
            const char *status = !valid ? "400 Bad Request" : preflight ? "204 No Content" :
                                 bytes ? "200 OK" : "403 Forbidden";
            close_after = !valid || (!preflight && !bytes);
            int h = snprintf(reinterpret_cast<char*>(out), 512,
                "HTTP/1.1 %s\r\nAccess-Control-Allow-Origin: *\r\n"
                "Access-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\n"
                "Access-Control-Allow-Private-Network: true\r\nAccess-Control-Max-Age: 600\r\n"
                "Content-Type: application/octet-stream\r\nCache-Control: no-store\r\n"
                "Connection: %s\r\nContent-Length: %u\r\n\r\n",
                status, close_after ? "close" : "keep-alive", unsigned(bytes));
            memmove(out+h, out+512, bytes);
            pending = h+bytes;
        }
        ssize_t n = send(client, out+sent, pending-sent, 0);
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) return;
        if (n <= 0) { drop(); return; }
        sent += n;
        if (sent == pending) {
            if (close_after) drop();
            received = sent = pending = 0;
            since = now;
        }
    }
};

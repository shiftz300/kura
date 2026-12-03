// Exercise the TCP framing around KOW1 without an SD card or a radio.
#include "object_http.hpp"
#include <array>
#include <cassert>
#include <string>

int main() {
    sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int reservation = socket(AF_INET, SOCK_STREAM, 0);
    assert(reservation >= 0 && bind(reservation, (sockaddr*)&addr, sizeof(addr)) == 0);
    socklen_t len = sizeof(addr);
    assert(getsockname(reservation, (sockaddr*)&addr, &len) == 0);
    close(reservation);
    ObjectHttp http;
    assert(http.begin(addr.sin_addr.s_addr, ntohs(addr.sin_port)) == 0);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    assert(connect(client, (sockaddr*)&addr, sizeof(addr)) == 0);
    std::array<uint8_t, ObjectHttp::scratch_size> scratch{};
    unsigned calls = 0;
    std::string packet(KOW1_HEADER + KOW1_TAG + 1, '\0');
    auto dispatch = [&](const uint8_t *data, size_t size, uint8_t *reply) -> size_t {
        ++calls;
        assert(size == packet.size() && !memcmp(data, packet.data(), size));
        memcpy(reply, data, size);
        return size;
    };
    unsigned now = 0;
    auto send_part = [&](const std::string &part, unsigned time) {
        assert(send(client, part.data(), part.size(), 0) == (ssize_t)part.size());
        now = time;
        http.poll(now, scratch.data(), dispatch);
    };
    auto response = [&](const char *status, const std::string &body) {
        char bytes[1024];
        std::string result;
        for (int i = 0; i < 100; ++i) {
            http.poll(++now, scratch.data(), dispatch);
            auto n = recv(client, bytes, sizeof(bytes), MSG_DONTWAIT);
            if (n > 0) result.append(bytes, n);
            auto end = result.find("\r\n\r\n");
            if (end != std::string::npos && result.size() >= end+4+body.size()) {
                assert(result.find(status) == 0 && result.substr(end+4) == body);
                return;
            }
            usleep(1000);
        }
        assert(false && "missing HTTP response");
    };
    send_part("OPTIONS /kow1 HTTP/1.1\r\nOrigin: https://example.org\r\n\r\n", 1);
    response("HTTP/1.1 204", "");
    assert(!calls);
    std::string header = "POST /kow1 HTTP/1.1\r\nContent-Length: " + std::to_string(packet.size()) + "\r\n";
    send_part(header + "\r\n" + packet.substr(0, 3), 150);
    assert(!calls);
    send_part(packet.substr(3), 151);
    response("HTTP/1.1 200", packet);
    assert(calls == 1);
    send_part(header + "Content-Length: 1\r\n\r\n" + packet, 200);
    response("HTTP/1.1 400", "");
    assert(calls == 1);
    close(client);
    http.end();
}

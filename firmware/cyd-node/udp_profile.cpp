#include "udp_profile.hpp"
#include "udp.h"
#include "kura/range_wire.h"
#include <Arduino.h>
#include <atomic>
#include <algorithm>
#include <esp_timer.h>
#include <lwip/api.h>
#include <lwip/priv/api_msg.h>
#include <lwip/sockets.h>

namespace {
struct Times {
    uint64_t total;
    uint32_t count, maximum, bins[33];
    void add(uint32_t us) {
        ++count;
        total += us;
        if (us > maximum) maximum = us;
        unsigned bucket = us <= 1 ? 0 : 32u - __builtin_clz(us-1);
        ++bins[bucket];
    }
    uint32_t percentile(unsigned percent) const {
        uint32_t rank = (count*percent+99)/100, below = 0;
        for (unsigned i=0; i<32 && rank; ++i) {
            below += bins[i];
            if (below >= rank) return std::min(maximum, uint32_t(1) << i);
        }
        return maximum;
    }
    void print(const char *stage) const {
        Serial.printf("TIMING stage=%s count=%u total_us=%llu p50_le_us=%u p99_le_us=%u max_us=%u\n",
                      stage, count, total, percentile(50), percentile(99), maximum);
    }
};
struct Counters {
    Times receive, idle, logical, file, send, service, queued, board;
    uint32_t reads, accepted, send_errors, receive_errors, posted, refused, unclassified;
    uint64_t file_bytes;
};
struct IdCount { uint8_t read, refused, received_mask, refused_mask; };
// One producer (lwIP) and one receiver. Reserve the timestamp before posting:
// the owner task may already have consumed the message when trypost returns.
struct Arrival { uint32_t id; int64_t us; };
static Arrival arrivals[CONFIG_LWIP_UDP_RECVMBOX_SIZE+2];
static int64_t queued_at;
static Counters counts;
static IdCount *ids;
static unsigned blocks;
static uint64_t token;
static std::atomic<int> observed_fd{-1};
static std::atomic<TaskHandle_t> receiver{nullptr};
static std::atomic<sys_mbox_t *> mailbox{nullptr};
static portMUX_TYPE lock = portMUX_INITIALIZER_UNLOCKED;
static bool started, serving;
static int64_t received_at;
static kura_resource inner_file, inner_view;

static unsigned read_id(const uint8_t *p, size_t n) {
    if (n != KURA_UDP_HEADER || memcmp(p, "KUD1", 4) || kura_be_load(p+4,4) != 3 ||
        kura_be_load(p+8,8) != token || kura_be_load(p+28,4) != KURA_UDP_PAYLOAD) return 0;
    uint32_t wire = kura_be_load(p+24,4);
    uint32_t id = wire & KURA_UDP_ID_MASK;
    return id && id <= blocks && kura_be_load(p+16,8) == uint64_t(id-1)*KURA_UDP_PAYLOAD ? wire : 0;
}
static int timed_read(void *ctx, uint64_t off, void *dst, size_t n, size_t *done) {
    auto *inner = static_cast<kura_resource *>(ctx);
    if (!ids) return inner->read(inner->context, off, dst, n, done);
    int64_t start = esp_timer_get_time();
    int err = inner->read(inner->context, off, dst, n, done);
    (inner == &inner_file ? counts.file : counts.logical).add(esp_timer_get_time()-start);
    if (inner == &inner_file) counts.file_bytes += *done;
    return err;
}
}
void profile_wrap_reads(kura_resource &r, bool backend) {
    kura_resource &inner = backend ? inner_file : inner_view;
    inner = r;
    r = {&inner, inner.extent, timed_read, nullptr, nullptr};
}

int profile_begin(int fd, uint64_t generation, uint64_t size) {
    if (ids) return EBUSY;
    if (fd < 0 || size == 0 || size > (16u<<20) || size % KURA_UDP_PAYLOAD) return EINVAL;
    blocks = size / KURA_UDP_PAYLOAD;
    ids = static_cast<IdCount *>(calloc(blocks, sizeof(IdCount)));
    if (!ids) return ENOMEM;
    token = generation;
    counts = {};
    memset(arrivals, 0, sizeof(arrivals));
    serving = started = false;
    observed_fd.store(fd);
    return 0;
}
static void disarm() {
    observed_fd.store(-1);
    // Finish any counters update on the TCP/IP task before reading/freeing.
    portENTER_CRITICAL(&lock);
    mailbox.store(nullptr);
    portEXIT_CRITICAL(&lock);
}
void profile_stop() {
    disarm();
    free(ids);
    ids = nullptr;
}
int profile_report() {
    if (!ids) return EINVAL;
    disarm();
    counts.queued.print("queue_to_recv");
    counts.board.print("queue_to_send_done");
    counts.receive.print("recv_read");
    counts.idle.print("recv_timeout");
    counts.logical.print("resource");
    counts.file.print("sdfat");
    counts.send.print("send_data");
    counts.service.print("after_recv_to_send_done");
    Serial.printf("PROFILE reads=%u accepted=%u send_errors=%u recv_errors=%u posted=%u refused=%u unclassified=%u file_bytes=%llu blocks=%u\n",
                  counts.reads, counts.accepted, counts.send_errors, counts.receive_errors,
                  counts.posted, counts.refused, counts.unclassified, counts.file_bytes, blocks);
    // Ordinary IDs are implicit: one READ, no queue refusal.
    for (unsigned i=0; i<blocks; ++i)
        if (ids[i].read != 1 || ids[i].refused || ids[i].received_mask != 1)
            Serial.printf("PROFILE_ID id=%u received=%u refused=%u received_mask=%u refused_mask=%u\n",
                          i+1, ids[i].read, ids[i].refused, ids[i].received_mask, ids[i].refused_mask);
    profile_stop();
    return 0;
}

extern "C" {
ssize_t __real_lwip_recvfrom(int, void *, size_t, int, sockaddr *, socklen_t *);
ssize_t __wrap_lwip_recvfrom(int fd, void *buf, size_t n, int flags, sockaddr *from, socklen_t *len) {
    if (fd != observed_fd.load()) return __real_lwip_recvfrom(fd, buf, n, flags, from, len);
    receiver.store(xTaskGetCurrentTaskHandle());
    int64_t start = esp_timer_get_time();
    ssize_t got = __real_lwip_recvfrom(fd, buf, n, flags, from, len);
    int saved = errno;
    received_at = esp_timer_get_time();
    receiver.store(nullptr);
    serving = false;
    if (got < 0) {
        if (saved == EAGAIN || saved == EWOULDBLOCK || saved == ETIMEDOUT) {
            if (started) counts.idle.add(received_at-start);
        } else ++counts.receive_errors;
    } else if (uint32_t wire = read_id(static_cast<uint8_t *>(buf), got)) {
        unsigned id = wire & KURA_UDP_ID_MASK;
        queued_at = 0;
        portENTER_CRITICAL(&lock);
        for (auto &arrival : arrivals) {
            if (arrival.id == wire) {
                queued_at = arrival.us;
                arrival = {};
                break;
            }
        }
        portEXIT_CRITICAL(&lock);
        if (queued_at) counts.queued.add(received_at-queued_at);
        ids[id-1].received_mask |= 1u << (wire >> KURA_UDP_ATTEMPT_SHIFT);
        serving = started = true;
        ++counts.reads;
        ++ids[id-1].read;
        counts.receive.add(received_at-start);
    }
    errno = saved;
    return got;
}

ssize_t __real_lwip_sendto(int, const void *, size_t, int, const sockaddr *, socklen_t);
ssize_t __wrap_lwip_sendto(int fd, const void *buf, size_t n, int flags, const sockaddr *to, socklen_t len) {
    if (fd != observed_fd.load() || !serving) return __real_lwip_sendto(fd, buf, n, flags, to, len);
    int64_t start = esp_timer_get_time();
    ssize_t sent = __real_lwip_sendto(fd, buf, n, flags, to, len);
    int saved = errno;
    int64_t end = esp_timer_get_time();
    counts.send.add(end-start);
    counts.service.add(end-received_at);
    if (queued_at) counts.board.add(end-queued_at);
    if (sent == KURA_UDP_PACKET && n == KURA_UDP_PACKET) ++counts.accepted;
    else ++counts.send_errors;
    serving = false;
    errno = saved;
    return sent;
}

err_t __real_netconn_recv_udp_raw_netbuf_flags(netconn *, netbuf **, u8_t);
err_t __wrap_netconn_recv_udp_raw_netbuf_flags(netconn *conn, netbuf **buf, u8_t flags) {
    if (receiver.load() == xTaskGetCurrentTaskHandle()) mailbox.store(&conn->recvmbox);
    return __real_netconn_recv_udp_raw_netbuf_flags(conn, buf, flags);
}

err_t __real_sys_mbox_trypost(sys_mbox_t *, void *);
err_t __wrap_sys_mbox_trypost(sys_mbox_t *box, void *msg) {
    if (mailbox.load() != box) return __real_sys_mbox_trypost(box, msg);
    uint32_t wire = 0;
    Arrival *stamp = nullptr;
    portENTER_CRITICAL(&lock);
    if (mailbox.load() == box) {
        auto *nb = static_cast<netbuf *>(msg);
        uint8_t hdr[KURA_UDP_HEADER];
        err_t notification;
        if (nb && !lwip_netconn_is_deallocated_msg(msg) && !lwip_netconn_is_err_msg(msg, &notification) &&
            nb->p && nb->p->tot_len == sizeof(hdr) &&
            pbuf_copy_partial(nb->p, hdr, sizeof(hdr), 0) == sizeof(hdr))
            wire = read_id(hdr, sizeof(hdr));
        if (wire) {
            for (auto &arrival : arrivals) {
                if (!arrival.id) {
                    stamp = &arrival;
                    arrival = {wire, esp_timer_get_time()};
                    break;
                }
            }
        }
    }
    portEXIT_CRITICAL(&lock);
    err_t err = __real_sys_mbox_trypost(box, msg);
    portENTER_CRITICAL(&lock);
    if (mailbox.load() == box) {
        if (err == ERR_OK) ++counts.posted;
        else {
            ++counts.refused;
            if (stamp) *stamp = {};
            if (wire) {
                IdCount &entry = ids[(wire & KURA_UDP_ID_MASK)-1];
                ++entry.refused;
                entry.refused_mask |= 1u << (wire >> KURA_UDP_ATTEMPT_SHIFT);
            } else ++counts.unclassified;
        }
    }
    portEXIT_CRITICAL(&lock);
    return err;
}
}

#include "udp.h"
#include "kura/range_wire.h"
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <string.h>
#include <sys/poll.h>
#include <sys/socket.h>
#include <time.h>

enum { HELLO=1, INFO, READ, DATA, ERROR_REPLY };
enum { WRONG_GENERATION=1, INVALID_RANGE, MEDIA_ERROR };
enum { MAX_SENDS=6, INITIAL_RTO=150, MAX_RTO=1200 };

static void header(unsigned char *p, unsigned op, uint64_t generation, uint64_t offset,
                   uint32_t id, unsigned value)
{
    memcpy(p, "KUD1", 4);
    kura_be_store(p+4, 4, op);
    kura_be_store(p+8, 8, generation);
    kura_be_store(p+16, 8, offset);
    kura_be_store(p+24, 4, id);
    kura_be_store(p+28, 4, value);
}

static int64_t milliseconds(void)
{
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) return -1;
    return (int64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static unsigned retry_delay(unsigned base, unsigned sends)
{
    unsigned delay = base << (sends - 1);
    return delay < MAX_RTO ? delay : MAX_RTO;
}

/* An absolute deadline also bounds waits in a stream of unrelated packets. */
static int receive_until(int fd, int64_t deadline, unsigned char *p, size_t *n)
{
    for (;;) {
        int64_t now = milliseconds();
        if (now < 0) return EIO;
        int64_t ms = deadline - now;
        if (ms <= 0) return ETIMEDOUT;
        struct pollfd set = {.fd=fd, .events=POLLIN};
        int ready = poll(&set, 1, (int)ms);
        if (ready < 0 && errno == EINTR) continue;
        if (ready < 0) return errno;
        if (!ready) return ETIMEDOUT;
        ssize_t got = recv(fd, p, KURA_UDP_PACKET+1, 0);
        if (got < 0 && errno == EINTR) continue;
        if (got < 0) return errno;
        *n = (size_t)got;
        return 0;
    }
}

static int request(int fd, unsigned op, uint64_t generation, uint64_t off,
                   uint32_t id, unsigned len)
{
    unsigned char p[KURA_UDP_HEADER];
    header(p, op, generation, off, id, len);
    ssize_t n;
    do { n = send(fd, p, sizeof(p), 0); } while (n < 0 && errno == EINTR);
    return n == sizeof(p) ? 0 : (n < 0 ? errno : EIO);
}

typedef struct {
    size_t pos;
    uint32_t id;
    unsigned len, sends;
    int64_t first_sent, sent_at, deadline;
    bool arrived;
} pending_read;

static int send_read(kura_udp *peer, uint64_t base, pending_read *s, int64_t now)
{
    if (s->sends >= MAX_SENDS) return ETIMEDOUT;
    uint32_t wire_id = s->id;
    if (peer->on_retried_data) wire_id |= (uint32_t)s->sends << KURA_UDP_ATTEMPT_SHIFT;
    int err = request(peer->fd, READ, peer->generation, base+s->pos, wire_id, s->len);
    if (err) return err;
    if (s->sends) {
        ++peer->retries;
        if (peer->on_read_retry)
            peer->on_read_retry(s->id, (unsigned)(s->deadline-s->sent_at));
    }
    if (!s->sends) s->first_sent = now;
    s->sent_at = now;
    s->deadline = now + retry_delay(peer->rto_ms, ++s->sends);
    return 0;
}

static int read_at(void *ctx, uint64_t off, void *dst, size_t size, size_t *done)
{
    kura_udp *peer = ctx;
    pending_read slots[KURA_UDP_MAX_WINDOW];
    unsigned char packet[KURA_UDP_PACKET+1];
    unsigned first = 0, count = 0;
    size_t issued = 0;
    *done = 0;
    while (*done < size) {
        int64_t now = milliseconds(), earliest = INT64_MAX;
        if (now < 0) return EIO;
        while (count < peer->depth && issued < size) {
            if (!peer->next_id || (peer->on_retried_data && peer->next_id > KURA_UDP_ID_MASK))
                return EOVERFLOW;
            size_t left = size - issued;
            unsigned n = left < KURA_UDP_PAYLOAD ? (unsigned)left : KURA_UDP_PAYLOAD;
            pending_read *s = &slots[(first+count) % peer->depth];
            *s = (pending_read){.pos=issued, .id=peer->next_id++, .len=n};
            ++count;
            issued += n;
        }
        for (unsigned i = 0; i < count; ++i) {
            pending_read *s = &slots[(first+i) % peer->depth];
            if (s->arrived) continue;
            if (s->deadline <= now) {
                int err = send_read(peer, off, s, now);
                if (err) return err;
            }
            if (s->deadline < earliest) earliest = s->deadline;
        }
        size_t n;
        int err = receive_until(peer->fd, earliest, packet, &n);
        if (err == ETIMEDOUT) continue;
        if (err) return err;
        if (n < KURA_UDP_HEADER || memcmp(packet, "KUD1", 4) ||
            kura_be_load(packet+8, 8) != peer->generation) continue;
        uint32_t wire_id = (uint32_t)kura_be_load(packet+24, 4);
        unsigned attempt = peer->on_retried_data ? wire_id >> KURA_UDP_ATTEMPT_SHIFT : 0;
        uint32_t id = peer->on_retried_data ? wire_id & KURA_UDP_ID_MASK : wire_id;
        uint32_t index = id - slots[first].id;
        if (index >= count) continue;
        pending_read *s = &slots[(first+index) % peer->depth];
        if (s->arrived || attempt >= s->sends || kura_be_load(packet+16, 8) != off+s->pos) continue;
        unsigned op = (unsigned)kura_be_load(packet+4, 4);
        unsigned value = (unsigned)kura_be_load(packet+28, 4);
        if (op == ERROR_REPLY && n == KURA_UDP_HEADER) {
            if (value == WRONG_GENERATION) return ESTALE;
            if (value == INVALID_RANGE) return ERANGE;
            return EIO;
        }
        if (op != DATA || value != s->len || n != KURA_UDP_HEADER+s->len) continue;
        memcpy((unsigned char *)dst+s->pos, packet+KURA_UDP_HEADER, s->len);
        s->arrived = true;
        if (peer->on_completion_ms) {
            int64_t elapsed = milliseconds() - s->first_sent;
            if (elapsed >= 0) peer->on_completion_ms((unsigned)elapsed);
        }
        if (s->sends > 1 && peer->on_retried_data) {
            int64_t elapsed = milliseconds() - s->first_sent;
            if (elapsed >= 0) peer->on_retried_data(s->id, attempt, (unsigned)elapsed);
        }
        if (s->sends == 1) {
            int64_t elapsed = milliseconds() - s->sent_at;
            if (elapsed >= 0 && elapsed <= MAX_RTO) {
                unsigned target = (unsigned)elapsed*3+20;
                if (target > MAX_RTO) target = MAX_RTO;
                peer->rto_ms = (7*peer->rto_ms+target+7)/8;
            }
        }
        while (count && slots[first].arrived) {
            *done += slots[first].len;
            first = (first+1) % peer->depth;
            --count;
        }
    }
    return 0;
}

int kura_udp_attach(kura_udp *peer, int fd, uint32_t id, unsigned depth, kura_resource *out)
{
    if (!peer || !out || fd < 0 || !depth || depth > KURA_UDP_MAX_WINDOW)
        return EINVAL;
    unsigned char p[KURA_UDP_PACKET+1];
    for (unsigned attempt=1; attempt <= MAX_SENDS; ++attempt) {
        int err = request(fd, HELLO, 0, 0, id, 0);
        if (err) return err;
        int64_t start = milliseconds();
        if (start < 0) return EIO;
        int64_t deadline = start + retry_delay(INITIAL_RTO, attempt);
        for (;;) {
            size_t n;
            err = receive_until(fd, deadline, p, &n);
            if (err == ETIMEDOUT) break;
            if (err) return err;
            if (n != KURA_UDP_HEADER || memcmp(p, "KUD1", 4) ||
                kura_be_load(p+4, 4) != INFO || kura_be_load(p+24, 4) != id ||
                !kura_be_load(p+8, 8) || kura_be_load(p+28, 4) != KURA_UDP_PAYLOAD) continue;
            *peer = (kura_udp){.fd=fd, .generation=kura_be_load(p+8, 8),
                .next_id=1, .depth=depth, .rto_ms=INITIAL_RTO, .retries=attempt-1};
            *out = (kura_resource){.context=peer, .extent=kura_be_load(p+16, 8), .read=read_at};
            return 0;
        }
    }
    return ETIMEDOUT;
}

int kura_udp_serve_counted(int fd, uint64_t generation, const kura_resource *r,
                           unsigned char *p, size_t capacity, kura_udp_counts *counts)
{
    if (!r || !generation || !p || capacity < KURA_UDP_PACKET+1) return EINVAL;
    struct sockaddr_storage addr;
    socklen_t addrlen = sizeof(addr);
    ssize_t n = recvfrom(fd, p, capacity, 0, (struct sockaddr *)&addr, &addrlen);
    if (n < 0) return errno;
    if (counts) {
        counts->rx_bytes += (size_t)n;
        ++counts->rx_packets;
    }
    if (n != KURA_UDP_HEADER || memcmp(p, "KUD1", 4)) return 0;
    unsigned op = (unsigned)kura_be_load(p+4, 4);
    uint64_t token = kura_be_load(p+8, 8), off = kura_be_load(p+16, 8);
    uint32_t id = (uint32_t)kura_be_load(p+24, 4);
    unsigned len = (unsigned)kura_be_load(p+28, 4);
    size_t reply = KURA_UDP_HEADER;
    int backend_error = 0;
    if (op == HELLO && !token && !off && !len) {
        header(p, INFO, generation, r->extent, id, KURA_UDP_PAYLOAD);
    } else if (op == READ && len && len <= KURA_UDP_PAYLOAD) {
        if (token != generation) header(p, ERROR_REPLY, token, off, id, WRONG_GENERATION);
        else if (off > r->extent || len > r->extent-off)
            header(p, ERROR_REPLY, token, off, id, INVALID_RANGE);
        else {
            size_t got;
            backend_error = kura_read_exact(r, off, p+KURA_UDP_HEADER, len, &got);
            if (backend_error) header(p, ERROR_REPLY, token, off, id, MEDIA_ERROR);
            else {
                header(p, DATA, token, off, id, len);
                reply += len;
            }
        }
    } else return 0;
    n = sendto(fd, p, reply, 0, (struct sockaddr *)&addr, addrlen);
    if (counts) {
        if (n == (ssize_t)reply) {
            counts->tx_bytes += reply;
            ++counts->tx_packets;
        } else {
            ++counts->send_errors;
        }
    }
    if (backend_error) return EIO;
    return n == (ssize_t)reply ? 0 : (n < 0 ? errno : EIO);
}


int kura_udp_serve_one(int fd, uint64_t generation, const kura_resource *r,
                       unsigned char *p, size_t capacity)
{
    return kura_udp_serve_counted(fd, generation, r, p, capacity, NULL);
}

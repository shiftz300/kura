#ifndef KURA_UDP_H
#define KURA_UDP_H
#include "kura/resource.h"
#ifdef __cplusplus
extern "C" {
#endif

// Diagnostic clients can encode a zero-based attempt in an opaque READ ID.
#define KURA_UDP_ATTEMPT_SHIFT 29u
#define KURA_UDP_ID_MASK ((UINT32_C(1) << KURA_UDP_ATTEMPT_SHIFT)-1)
#define KURA_UDP_HEADER 32u
#define KURA_UDP_PAYLOAD 1024u
#define KURA_UDP_DEFAULT_WINDOW 6u
#define KURA_UDP_MAX_WINDOW 16u
#define KURA_UDP_PACKET (KURA_UDP_HEADER + KURA_UDP_PAYLOAD)

/* Borrow a connected datagram socket for one immutable publication. The
 * caller chooses a fresh hello ID and bounds the window. No heap allocation. */
typedef struct {
    int fd;
    uint64_t generation;
    uint32_t next_id;
    unsigned depth;
    unsigned rto_ms;
    unsigned retries;
    /* Optional observer of a successfully submitted READ retry and the
     * expired attempt's timeout. HELLO retries are counted separately. */
    void (*on_read_retry)(uint32_t id, unsigned expired_timeout_ms);
    /* Enabling this observer tags each attempt and reports which DATA won. */
    void (*on_completion_ms)(unsigned elapsed_ms);
    void (*on_retried_data)(uint32_t id, unsigned attempt, unsigned elapsed_ms);
} kura_udp;

int kura_udp_attach(kura_udp *, int fd, uint32_t hello_id, unsigned depth, kura_resource *);

/* Handle one datagram on a bound socket. The caller owns one immutable source,
 * a fresh nonzero generation per publication, and KURA_UDP_PACKET+1 bytes.
 * Malformed requests are discarded. A media error is returned after replying. */
/* Cumulative UDP payload bytes. Owned by the thread servicing the socket.
 * rx_bytes counts bytes copied by recvfrom (oversized datagrams can truncate). */
typedef struct {
    uint64_t rx_bytes, tx_bytes, rx_packets, tx_packets, send_errors;
} kura_udp_counts;
int kura_udp_serve_counted(int fd, uint64_t generation, const kura_resource *,
                           unsigned char *packet, size_t capacity, kura_udp_counts *);
int kura_udp_serve_one(int fd, uint64_t generation, const kura_resource *,
                       unsigned char *packet, size_t capacity);
#ifdef __cplusplus
}
#endif
#endif

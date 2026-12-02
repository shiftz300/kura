#ifndef KURA_UDP_H
#define KURA_UDP_H
#include "kura/resource.h"
#ifdef __cplusplus
extern "C" {
#endif

#define KURA_UDP_HEADER 32u
#define KURA_UDP_PAYLOAD 1024u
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
} kura_udp;

int kura_udp_attach(kura_udp *, int fd, uint32_t hello_id, unsigned depth, kura_resource *);

/* Handle one datagram on a bound socket. The caller owns one immutable source,
 * a fresh nonzero generation per publication, and KURA_UDP_PACKET+1 bytes.
 * Malformed requests are discarded. A media error is returned after replying. */
int kura_udp_serve_one(int fd, uint64_t generation, const kura_resource *,
                       unsigned char *packet, size_t capacity);
#ifdef __cplusplus
}
#endif
#endif

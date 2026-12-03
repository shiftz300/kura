#include "object_io.h"
#include "kura_auth.h"
#include "kura_net.h"

static void send(void *context, const uint8_t *packet, size_t n)
{
    (void)context;
    (void)kn_send(packet, (unsigned)n);
}

static void sign(void *context, const uint8_t *packet, size_t n, uint8_t mac[32])
{
    kura_hmac(context, packet, (unsigned)n, mac);
}

int kura_fm1_object_open(kura_object_client *client, const uint8_t key[32])
{
    if (!key || kn_state() != 1) return 0;
    /* FM-1 waits for each TX DMA. Keep the window open across polls. */
    const kura_object_io io = {
        .context = (void *)key, .send = send, .hmac = sign, .send_budget = 1
    };
    return kura_object_init(client, &io, kn_nonce());
}

#ifndef KURA_FM1_OBJECT_IO_H
#define KURA_FM1_OBJECT_IO_H

#include "kura/object_client.h"

/* The firmware owns the associated fm1-dock radio and the session key.
 * Keep the key valid until the client is cancelled and the radio is closed. */
int kura_fm1_object_open(kura_object_client *, const uint8_t session_key[32]);

#endif

#ifndef KURA_FILE_H
#define KURA_FILE_H

#include "kura/resource.h"
#include <stdbool.h>

/* Exclusive use of a seekable fd through this handle. Caller owns close.
 * The descriptor must not be O_APPEND. extent specifies accessible bytes. */
typedef struct {
    int fd;
    uint64_t position;
    bool positioned;
} kura_file;

kura_resource kura_file_bind(kura_file *, int fd, uint64_t extent, bool writable);

#endif

#include "resource.hpp"
#include <errno.h>

static int raw(void *ctx, uint64_t off, void *buf, size_t len, size_t *done)
{
    if (off % 512 || len % 512) return EINVAL;
    if (!static_cast<SdCard *>(ctx)->readSectors(off / 512, static_cast<uint8_t *>(buf), len / 512))
        return EIO;
    *done = len;
    return 0;
}

static int read_at(void *ctx, uint64_t off, void *buf, size_t len, size_t *done)
{
    auto &file = *static_cast<FsFile *>(ctx);
    if (file.curPosition() != off && !file.seekSet(off)) return EIO;
    int count = file.read(buf, len);
    if (count < 0) return EIO;
    *done = count;
    return 0;
}

static int write_at(void *ctx, uint64_t off, const void *buf, size_t len, size_t *done)
{
    auto &file = *static_cast<FsFile *>(ctx);
    if (file.curPosition() != off && !file.seekSet(off)) return EIO;
    *done = file.write(buf, len);
    return file.getWriteError() ? EIO : 0;
}

static int sync_file(void *ctx)
{
    return static_cast<FsFile *>(ctx)->sync() ? 0 : EIO;
}

kura_resource kura_sdfat_sectors(SdCard &card)
{
    return {&card, static_cast<uint64_t>(card.sectorCount()) * 512, raw, nullptr, nullptr};
}

kura_resource kura_sdfat_file(FsFile &file, uint64_t extent, bool writable)
{
    return {&file, extent, read_at, writable ? write_at : nullptr, writable ? sync_file : nullptr};
}

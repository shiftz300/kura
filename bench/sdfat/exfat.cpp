// ESP32 integration fixture. All LBAs belong to a sparse RAM disk. No SD or
// SPI object is initialized by this firmware.
#include <Arduino.h>
#include <SdFat.h>
#include <cerrno>
#include "resource.hpp"
#include "kura/window.h"

static constexpr size_t block = 16 * 1024;
static constexpr uint64_t boundary = UINT64_C(1) << 32;
static const uint8_t zeros[block] = {};
static uint8_t cache[block];

class RamDisk final : public FsBlockDeviceInterface {
    struct Sector { Sector_t lba; uint8_t bytes[512]; };
    Sector saved[112];
    size_t used = 0;

    size_t locate(Sector_t at) const {
        size_t i = 0;
        while (i < used && saved[i].lba != at) ++i;
        return i;
    }

public:
    bool isBusy() override { return false; }
    bool syncDevice() override { return true; }
    Sector_t sectorCount() override { return 134217728; }
    bool readSector(Sector_t at, uint8_t *dst) override {
        if (at >= sectorCount()) return false;
        size_t i = locate(at);
        memcpy(dst, i < used ? saved[i].bytes : zeros, 512);
        return true;
    }
    bool readSectors(Sector_t at, uint8_t *dst, size_t n) override {
        if (at > sectorCount() || n > sectorCount()-at) return false;
        for (size_t i=0; i<n; ++i)
            if (!readSector(at+i, dst+512*i)) return false;
        return true;
    }
    bool writeSector(Sector_t at, const uint8_t *src) override {
        if (at >= sectorCount()) return false;
        size_t i = locate(at);
        if (!memcmp(src, zeros, 512)) {
            if (i < used) saved[i] = saved[--used];
        } else {
            if (i == used) {
                if (used == sizeof(saved)/sizeof(saved[0])) return false;
                saved[used++].lba = at;
            }
            memcpy(saved[i].bytes, src, 512);
        }
        return true;
    }
    bool writeSectors(Sector_t at, const uint8_t *src, size_t n) override {
        if (at > sectorCount() || n > sectorCount()-at) return false;
        // The fixture streams this immutable zero buffer through real file
        // writes to advance exFAT ValidDataLength across the 32-bit boundary.
        if (src == zeros && n <= sizeof(zeros)/512) {
            for (size_t i = used; i-- > 0;)
                if (saved[i].lba >= at && saved[i].lba-at < n) saved[i] = saved[--used];
            return true;
        }
        for (size_t i=0; i<n; ++i)
            if (!writeSector(at+i, src+512*i)) return false;
        return true;
    }
};

static RamDisk disk;
static FsVolume volume;
static uint8_t io[block];
static uint8_t sentinel(size_t pos) { return (uint8_t)(17 + 13*pos + (pos >> 9)); }

static bool exercise()
{
    ExFatFormatter formatter;
    if (!formatter.format(&disk, io) || !volume.begin(&disk) || volume.fatType() != FAT_TYPE_EXFAT)
        return false;
    FsFile file = volume.open("/LARGE.BIN", O_RDWR | O_CREAT | O_EXCL);
    if (!file || !file.preAllocate(boundary+block)) return false;
    for (uint64_t off=0; off<boundary; off+=block) {
        if (file.write(zeros, block) != block) return false;
        if (!(off % (64u*1024*1024))) delay(1);
    }
    for (size_t i=0; i<block; ++i) io[i] = sentinel(i);
    if (file.write(io, block) != block || !file.sync() || !file.close()) return false;
    volume.end();
    if (!volume.begin(&disk) || !file.open("/LARGE.BIN", O_RDONLY) ||
        file.fileSize() != boundary+block) return false;
    kura_resource source = kura_sdfat_file(file, file.fileSize(), false), view;
    kura_window window;
    if (kura_window_bind(&window, &source, cache, sizeof(cache), &view)) return false;
    size_t got;
    if (kura_read_exact(&view, boundary-512, io, 1024, &got) || memcmp(io, zeros, 512)) return false;
    for (size_t i=0; i<512; ++i) if (io[512+i] != sentinel(i)) return false;
    for (unsigned pass=0; pass<64; ++pass) {
        for (size_t pos=0; pos<4096; pos+=512) {
            if (kura_read_exact(&view, boundary+pos, io, 512, &got)) return false;
            for (size_t i=0; i<512; ++i) if (io[i] != sentinel(pos+i)) return false;
        }
    }
    if (kura_read_exact(&view, 0, io, 512, &got) || memcmp(io, zeros, 512)) return false;
    if (kura_read_exact(&view, source.extent-1, io, 2, &got) != ERANGE) return false;
    if (!file.close()) return false;
    Serial.println("ram_disk_GiB=64 fs=exFAT file_bytes=4294983680 remount=ok cross_4GiB=ok hot_verified_bytes=262144");
    return true;
}

void setup() { Serial.begin(115200); Serial.println(exercise() ? "sweep=ok" : "sweep=failed"); }
void loop() { delay(1000); }

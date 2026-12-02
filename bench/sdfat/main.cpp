#include "kura/boards/cyd_sd.h"
#include <Arduino.h>
#include "resource.hpp"
#include "kura/window.h"
#ifdef KURA_DMA_SPI
#include "dma_spi.hpp"
static DmaSpi dma_spi;
#endif
#ifdef KURA_DIRECT_SPI
#include "cyd_spi.hpp"
static CydSpi direct_spi;
#endif
#include <esp_timer.h>
extern "C" {
#include "storage.h"
}

// Same dedicated default SPI and requested clock as CYDnote. This comparison
// firmware measures reads and verified scratch writes with its UI/Wi-Fi idle.
static SdFs sd;
static const char *scratch = "/KURATMP.BIN";
static uint8_t buffer[BENCH_MAX_CHUNK] __attribute__((aligned(4)));

static uint64_t now_ns()
{
    return static_cast<uint64_t>(esp_timer_get_time()) * 1000;
}

static int test(size_t chunk, bool frequent_sync = false)
{
    FsFile file;
    kura_resource r = kura_sdfat_sectors(*sd.card());
    int err = frequent_sync ? 0 : bench_io(&r, "sdfat_raw", buffer, chunk, false, false, false, now_ns);
    if (!err && !frequent_sync) err = bench_io(&r, "sdfat_raw", buffer, chunk, false, true, false, now_ns);
    if (err) return err;
    if (!file.open(scratch, O_RDWR | O_CREAT | O_EXCL)) return EIO;
    r = kura_sdfat_file(file, BENCH_BYTES, true);
    err = frequent_sync ? bench_write_sync8k(&r, "sdfat", buffer, chunk, now_ns)
                        : bench_io(&r, "sdfat", buffer, chunk, true, false, false, now_ns);
    if (!file.close() && !err) err = EIO;
    if (err) return err;
    if (!file.open(scratch, O_RDONLY)) return EIO;
    r = kura_sdfat_file(file, BENCH_BYTES, false);
    const char *layer = frequent_sync ? "sdfat_after_sync8k" : "sdfat";
    err = bench_io(&r, layer, buffer, chunk, false, false, true, now_ns);
    if (!err) err = bench_io(&r, layer, buffer, chunk, false, true, true, now_ns);
    if (!file.close() && !err) err = EIO;
    if (!err && !sd.remove(scratch)) err = EIO;
    return err;
}

#ifdef KURA_READ_WINDOWS
#ifdef KURA_LARGE_WINDOW
alignas(4) static uint8_t cache[65536];
#else
alignas(4) static uint8_t cache[BENCH_MAX_CHUNK];
#endif

struct ReadCounter {
    kura_resource file;
    unsigned calls;
    size_t bytes;
};
static int counted_read(void *ctx, uint64_t off, void *dst, size_t n, size_t *done)
{
    auto &c = *static_cast<ReadCounter *>(ctx);
    ++c.calls;
    int err = kura_read_exact(&c.file, off, dst, n, done);
    c.bytes += *done;
    return err;
}
#ifdef KURA_LONG_READS
// Keep one file allocation and read an 8 or 16 MiB prefix from a new handle.
// Only backend calls are timed. Validate every byte after each timed read.
static int compare_long_reads()
{
    const char *path = "/KURALONG.BIN";
    const size_t maximum = 16u*1024*1024;
    FsFile file;
    if (!file.open(path, O_RDWR | O_CREAT | O_EXCL)) return EIO;
    int err = 0;
    for (size_t off=0; !err && off<maximum; off+=sizeof(buffer)) {
        bench_pattern(buffer, off, sizeof(buffer));
        if (file.write(buffer, sizeof(buffer)) != sizeof(buffer)) err = EIO;
    }
    if (!err && !file.sync()) err = EIO;
    if (!file.close() && !err) err = EIO;
    for (size_t bytes : {maximum/2, maximum}) {
        for (unsigned mode=0; !err && mode<4; ++mode) {
            if (!file.open(path, O_RDONLY)) return EIO;
            if (file.fileSize() != maximum) { file.close(); return EIO; }
            kura_resource source = kura_sdfat_file(file, bytes, false), view = source;
            kura_window slots[16];
            kura_pages pages;
            const char *labels[] = {"direct16k", "window4k", "window64k", "pages64k"};
            if (mode == 1 || mode == 2)
                err = kura_window_bind(slots, &source, cache, mode == 1 ? 4096 : 65536, &view);
            if (mode == 3)
                err = kura_pages_bind(&pages, slots, 16, &source, cache, sizeof(cache), 4096, &view);
            size_t chunk = mode ? 1024 : sizeof(buffer);
            uint64_t total = 0;
            uint32_t first = 0, longest = 0;
            for (size_t off=0; !err && off<bytes; off+=chunk) {
                size_t got;
                int64_t start = esp_timer_get_time();
                err = kura_read_exact(&view, off, buffer, chunk, &got);
                uint32_t elapsed = esp_timer_get_time()-start;
                total += elapsed;
                if (!off) first = elapsed;
                if (elapsed > longest) longest = elapsed;
                if (!err && !bench_matches(buffer, off, chunk)) err = EIO;
            }
            if (!file.close() && !err) err = EIO;
            if (!err) Serial.printf("long_read mode=%s bytes=%u chunk=%u io_us=%llu first_us=%u max_us=%u verified=1\n",
                                    labels[mode], (unsigned)bytes, (unsigned)chunk, total, first, longest);
        }
    }
    if (!sd.remove(path) && !err) err = EIO;
    return err;
}
#endif
static int compare_windows()
{
    FsFile file;
    if (!file.open(scratch, O_RDWR | O_CREAT | O_EXCL)) return EIO;
    kura_resource source = kura_sdfat_file(file, BENCH_BYTES, true);
    int err = bench_io(&source, "fixture", buffer, sizeof(buffer), true, false, false, now_ns);
    if (!file.close() && !err) err = EIO;
#ifdef KURA_LARGE_WINDOW
    const size_t capacities[] = {0, 4096, 16384, sizeof(cache), sizeof(cache)};
    const char *names[] = {"sdfat", "sdfat_window4k", "sdfat_window16k", "sdfat_window64k", "sdfat_pages64k"};
    const unsigned workloads = 4;
#else
    const size_t capacities[] = {0, 4096, sizeof(cache)};
    const char *names[] = {"sdfat", "sdfat_window4k", "sdfat_window16k"};
    const unsigned workloads = 3;
#endif
    for (size_t i = 0; !err && i < sizeof(capacities)/sizeof(*capacities); ++i) {
        for (unsigned workload = 0; workload < workloads; ++workload) {
            if (err || !file.open(scratch, O_RDONLY)) return err ? err : EIO;
            source = kura_sdfat_file(file, file.fileSize(), false);
            ReadCounter counter = {source, 0, 0};
            kura_resource measured = {&counter, source.extent, counted_read, nullptr, nullptr};
            kura_resource view = measured;
            kura_window window;
#ifdef KURA_LARGE_WINDOW
            kura_window slots[16];
            kura_pages pages;
            if (i == 4)
                err = kura_pages_bind(&pages, slots, 16, &measured, cache, sizeof(cache), 4096, &view);
            else
#endif
            if (capacities[i])
                err = kura_window_bind(&window, &measured, cache, capacities[i], &view);
            if (!err && workload >= 2) err = bench_hot_read(&view, names[i], buffer,
                                                            workload == 2 ? 4096 : 65536, now_ns);
            else if (!err) err = bench_io(&view, names[i], buffer, 512, false, workload == 1, true, now_ns);
            if (!err) Serial.printf("source=%s window=%u workload=%u file_reads=%u file_bytes=%u\n",
                names[i], (unsigned)capacities[i], workload, counter.calls, (unsigned)counter.bytes);
            if (!file.close() && !err) err = EIO;
        }
    }
    if (!err && !sd.remove(scratch)) err = EIO;
    return err;
}
#endif

void setup()
{
    Serial.begin(115200);
    Serial.setDebugOutput(true);
#ifdef KURA_DMA_SPI
    auto *port_driver = &dma_spi;
#elif defined(KURA_DIRECT_SPI)
    auto *port_driver = &direct_spi;
#else
    auto *port_driver = &SPI;
#endif
#ifdef KURA_DMA_SPI
    const uint32_t requested = SD_SCK_MHZ(20);
#else
    const uint32_t requested = SD_SCK_MHZ(25);
#endif
    if (!sd.begin(SdSpiConfig(CYD_SD_CS, DEDICATED_SPI, requested, port_driver))) {
        Serial.printf("SdFat mount failed code=%u data=%u\n", sd.sdErrorCode(), sd.sdErrorData());
        return;
    }
#ifdef KURA_HIGH_SPEED
    const char *reason = cyd_high_speed(*sd.card(), direct_spi, buffer, sizeof(buffer), KURA_HIGH_SPEED);
    if (reason) {
        Serial.printf("sweep failed: %s, code=%u data=%u clock=%u Hz\n", reason,
                      sd.sdErrorCode(), sd.sdErrorData(), spiClockDivToFrequency(SPI.getClockDivider()));
        return;
    }
#endif
#ifdef KURA_DMA_SPI
    Serial.printf("SdFat native SPI3 DMA requested=20000000 CRC=%d\n", USE_SD_CRC);
#else
    Serial.printf("SdFat FAT type=%u clock divider indicates %u Hz; bulk=%d CRC=%d\n",
                  sd.fatType(), spiClockDivToFrequency(SPI.getClockDivider()),
                  USE_SPI_ARRAY_TRANSFER, USE_SD_CRC);
#endif
    Serial.printf("card fs_type=%u sectors=%llu sector_bytes=512 cluster_bytes=%lu\n", sd.fatType(),
                  (unsigned long long)sd.card()->sectorCount(), (unsigned long)sd.bytesPerCluster());
    bench_header();
#ifdef KURA_READ_WINDOWS
#ifdef KURA_LONG_READS
    int err = compare_long_reads();
#else
    int err = compare_windows();
#endif
    if (err) { Serial.printf("sweep failed errno=%d\n", err); return; }
#else
    for (size_t chunk : {512u, 2048u, 8192u, 16384u}) {
        int err = test(chunk);
        if (!err && chunk == 2048) err = test(chunk, true);
#ifdef KURA_DMA_SPI
        if (dma_spi.error != ESP_OK) err = EIO;
#endif
        if (err) { Serial.printf("sweep failed errno=%d\n", err); return; }
    }
#endif
    Serial.println("sweep=ok");
}

void loop() { delay(1000); }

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
alignas(4) static uint8_t cache[BENCH_MAX_CHUNK];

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
static int compare_windows()
{
    FsFile file;
    if (!file.open(scratch, O_RDWR | O_CREAT | O_EXCL)) return EIO;
    kura_resource source = kura_sdfat_file(file, BENCH_BYTES, true);
    int err = bench_io(&source, "fixture", buffer, sizeof(buffer), true, false, false, now_ns);
    if (!file.close() && !err) err = EIO;
    const size_t capacities[] = {0, 4096, sizeof(cache)};
    const char *names[] = {"sdfat", "sdfat_window4k", "sdfat_window16k"};
    for (size_t i = 0; !err && i < 3; ++i) {
        for (unsigned workload = 0; workload < 3; ++workload) {
            if (err || !file.open(scratch, O_RDONLY)) return err ? err : EIO;
            source = kura_sdfat_file(file, file.fileSize(), false);
            ReadCounter counter = {source, 0, 0};
            kura_resource measured = {&counter, source.extent, counted_read, nullptr, nullptr};
            kura_resource view = measured;
            kura_window window;
            if (capacities[i])
                err = kura_window_bind(&window, &measured, cache, capacities[i], &view);
            if (!err && workload == 2) err = bench_hot_read(&view, names[i], buffer, now_ns);
            else if (!err) err = bench_io(&view, names[i], buffer, 512, false, workload == 1, true, now_ns);
            if (!err) Serial.printf("window=%u workload=%u file_reads=%u file_bytes=%u\n",
                (unsigned)capacities[i], workload, counter.calls, (unsigned)counter.bytes);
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
    if (!sd.begin(SdSpiConfig(5, DEDICATED_SPI, requested, port_driver))) {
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
    int err = compare_windows();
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

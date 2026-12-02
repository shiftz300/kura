#include "card.h"
#include "kura/window.h"
#include "kura/writer.h"
#include "file.h"
#include "storage.h"
#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_timer.h"
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

#define MOUNT KURA_SD_PATH
static const char *tag = "kura";
static const size_t chunks[] = {512, 2048, 8192, 16384};

static uint64_t now(void)
{
    return (uint64_t)esp_timer_get_time() * 1000;
}

static int read_fixture(const char *path, const char *layer, uint8_t *buf, size_t chunk)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) return errno;
    kura_file file;
    kura_resource r = kura_file_bind(&file, fd, BENCH_BYTES, false);
    int err = bench_io(&r, layer, buf, chunk, false, false, true, now);
    if (!err) err = bench_io(&r, layer, buf, chunk, false, true, true, now);
    if (!err && chunk == 512) {
        uint8_t *cache = heap_caps_malloc(8192, MALLOC_CAP_INTERNAL | MALLOC_CAP_DMA);
        kura_window window;
        kura_resource view;
        err = cache ? kura_window_bind(&window, &r, cache, 8192, &view) : ENOMEM;
        if (!err) err = bench_io(&view, "fatfs_window8k", buf, chunk, false, false, true, now);
        if (!err) err = kura_window_bind(&window, &r, cache, 8192, &view);
        if (!err) err = bench_io(&view, "fatfs_window8k", buf, chunk, false, true, true, now);
        heap_caps_free(cache);
    }
    if (close(fd) && !err) err = errno;
    return err;
}

#ifdef CONFIG_KURA_BENCH_LOOPBACK
int cyd_loopback_bench(const char *path, unsigned char *server_buf, bench_clock now);
#endif

#ifdef CONFIG_KURA_BENCH_WRITE
static int scratch(uint8_t *buf, size_t chunk, bool frequent_sync, size_t staging)
{
    const char *path = MOUNT "/KURATMP.BIN";
    int fd = open(path, O_RDWR | O_CREAT | O_EXCL, 0600);
    if (fd < 0) return errno;
    kura_file file;
    kura_resource r = kura_file_bind(&file, fd, BENCH_BYTES, true);
    int err = 0;
    const char *layer = "fatfs";
    kura_resource out = r;
    kura_writer writer;
    uint8_t *stage = NULL;
    if (staging) {
        stage = heap_caps_malloc(staging, MALLOC_CAP_INTERNAL | MALLOC_CAP_DMA);
        err = stage ? kura_writer_bind(&writer, &r, stage, staging, &out) : ENOMEM;
        layer = staging == 8192 ? "fatfs_stage8k" : "fatfs_stage16k";
    }
    if (!err) err = frequent_sync ? bench_write_sync8k(&out, layer, buf, chunk, now)
                                  : bench_io(&out, layer, buf, chunk, true, false, false, now);
    heap_caps_free(stage);
    if (close(fd) && !err) err = errno;
    if (!err) err = read_fixture(path, frequent_sync ? "fatfs_after_sync8k" : layer, buf,
                                 staging ? BENCH_MAX_CHUNK : chunk);
    // Preserve a failed write/verification for inspection. The verified
    // scratch file is ours and can be removed even if transport setup fails.
    if (err) return err;
#ifdef CONFIG_KURA_BENCH_LOOPBACK
    if (chunk == BENCH_MAX_CHUNK) err = cyd_loopback_bench(path, buf, now);
#endif
    if (unlink(path)) {
        int cleanup = errno;
        ESP_LOGE(tag, "scratch cleanup failed: errno %d", cleanup);
        if (!err) err = cleanup;
    }
    return err;
}
#endif

static int sweep(cyd_card *sd, uint8_t *buf)
{
    kura_resource raw = cyd_card_reader(sd);
    bench_header();
#ifdef CONFIG_KURA_BENCH_COALESCE_ONLY
    {
        if (cyd_card_mount(sd) != ESP_OK) return EIO;
        int err = scratch(buf, 512, false, 8192);
        return err ? err : scratch(buf, 512, false, 16384);
    }
#endif
    for (size_t i = 0; i < sizeof(chunks)/sizeof(chunks[0]); ++i) {
        int err = bench_io(&raw, "sdspi", buf, chunks[i], false, false, false, now);
        if (!err) err = bench_io(&raw, "sdspi", buf, chunks[i], false, true, false, now);
        if (err) return err;
    }
    esp_err_t mounted = cyd_card_mount(sd);
    if (mounted != ESP_OK) {
        ESP_LOGE(tag, "FAT mount: %s", esp_err_to_name(mounted));
        return EIO;
    }
    for (size_t i = 0; i < sizeof(chunks)/sizeof(chunks[0]); ++i) {
#ifdef CONFIG_KURA_BENCH_WRITE
        int err = scratch(buf, chunks[i], false, 0);
        if (!err && chunks[i] == 2048) err = scratch(buf, chunks[i], true, 0);
#else
        int err = read_fixture(MOUNT "/KURA.BIN", "fatfs", buf, chunks[i]);
        if (err == ENOENT) {
            ESP_LOGW(tag, "KURA.BIN fixture missing; reporting raw reads only");
            return 0;
        }
#endif
        if (err) return err;
    }
    return 0;
}

#ifdef CONFIG_FREERTOS_GENERATE_RUN_TIME_STATS
static uint64_t task_runtime_us(void)
{
    // Charge the currently running slice before taking the scheduler snapshot.
    vTaskDelay(1);
    TaskStatus_t status;
    vTaskGetInfo(NULL, &status, pdFALSE, eRunning);
    return status.ulRunTimeCounter;
}
#endif

void app_main(void)
{
    cyd_card sd = {0};
    esp_err_t err = cyd_card_open(&sd, CONFIG_KURA_SD_CLOCK_KHZ);
    int rc = EIO;
    if (err == ESP_OK) {
        sdmmc_card_print_info(stdout, &sd.card);
        ESP_LOGI(tag, "configured=%d kHz actual=%d kHz", CONFIG_KURA_SD_CLOCK_KHZ, sd.card.real_freq_khz);
        uint8_t *buf = heap_caps_malloc(BENCH_MAX_CHUNK, MALLOC_CAP_INTERNAL | MALLOC_CAP_DMA);
#ifdef CONFIG_FREERTOS_GENERATE_RUN_TIME_STATS
        uint64_t cpu_start = task_runtime_us(), wall_start = now();
#endif
        rc = buf ? sweep(&sd, buf) : ENOMEM;
#ifdef CONFIG_FREERTOS_GENERATE_RUN_TIME_STATS
        uint64_t cpu_us = task_runtime_us() - cpu_start;
        ESP_LOGI(tag, "sweep wall_us=%" PRIu64 " owner_cpu_us=%" PRIu64,
                 (now() - wall_start) / 1000, cpu_us);
#endif
        heap_caps_free(buf);
    } else {
        ESP_LOGE(tag, "card initialization: %s", esp_err_to_name(err));
    }
    err = cyd_card_close(&sd);
    if (err != ESP_OK) ESP_LOGE(tag, "card cleanup: %s", esp_err_to_name(err));
#ifdef CONFIG_KURA_BENCH_COALESCE_ONLY
    if (!err && !rc) {
        // Reuse the same owner and volume in one boot to exercise teardown.
        err = cyd_card_open(&sd, CONFIG_KURA_SD_CLOCK_KHZ);
        if (err == ESP_OK) err = cyd_card_mount(&sd);
        if (err == ESP_OK) {
            struct stat st;
            if (stat(MOUNT "/KURATMP.BIN", &st) == 0 || errno != ENOENT) rc = EIO;
        }
        esp_err_t cleanup = cyd_card_close(&sd);
        if (err == ESP_OK) err = cleanup;
        ESP_LOGI(tag, "remount and scratch cleanup: %s", err || rc ? "failed" : "ok");
    }
#endif
    ESP_LOGI(tag, "sweep=%s errno=%d internal heap low-water=%zu bytes",
             rc || err ? "failed" : "ok", rc, heap_caps_get_minimum_free_size(MALLOC_CAP_INTERNAL));
}

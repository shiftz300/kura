#include "kura/boards/cyd_sd.h"
#include "card.h"
#include "diskio_impl.h"
#include "diskio_sdmmc.h"
#include "driver/spi_master.h"
#include "driver/gpio.h"
#include "esp_log.h"
#include "esp_vfs_fat.h"
#include <errno.h>
#include <inttypes.h>

static const char *tag = "cyd_sd";

esp_err_t cyd_card_open(cyd_card *sd, int max_khz)
{
    if (sd->bus_open) return ESP_ERR_INVALID_STATE;
    const spi_bus_config_t bus = {.mosi_io_num=CYD_SD_MOSI, .miso_io_num=CYD_SD_MISO, .sclk_io_num=CYD_SD_SCK,
        .quadwp_io_num=-1, .quadhd_io_num=-1, .max_transfer_sz=16384};
    esp_err_t err = spi_bus_initialize(SPI3_HOST, &bus, SPI_DMA_CH_AUTO);
    if (err != ESP_OK) return err;
    sd->bus_open = true;
    sdmmc_host_t host = SDSPI_HOST_DEFAULT();
    host.max_freq_khz = max_khz;
    sdspi_device_config_t slot = SDSPI_DEVICE_CONFIG_DEFAULT();
    slot.host_id = SPI3_HOST;
    slot.gpio_cs = CYD_SD_CS;
    err = sdspi_host_init();
    if (err == ESP_OK) err = sdspi_host_init_device(&slot, &sd->device);
    if (err == ESP_OK) {
        sd->device_open = true;
        host.slot = sd->device;
        err = sdmmc_card_init(&host, &sd->card);
        sd->card_ready = err == ESP_OK;
    }
    return err; // Owner calls close even after partially successful initialization.
}

static int sector_read(void *context, uint64_t offset, void *buf, size_t len, size_t *done)
{
    cyd_card *sd = context;
    if (!sd->card_ready) return ENODEV;
    size_t sector = sd->card.csd.sector_size;
    if (offset % sector || len % sector) return EINVAL;
    esp_err_t err = sdmmc_read_sectors(&sd->card, buf, offset / sector, len / sector);
    if (err != ESP_OK) {
        ESP_LOGE(tag, "sector read at %" PRIu64 ": %s", offset, esp_err_to_name(err));
        return EIO;
    }
    *done = len;
    return 0;
}

kura_resource cyd_card_reader(cyd_card *sd)
{
    return (kura_resource){.context=sd, .read=sector_read,
        .extent=(uint64_t)sd->card.csd.capacity * sd->card.csd.sector_size};
}

esp_err_t cyd_card_mount(cyd_card *sd)
{
    if (!sd->card_ready || sd->registered) return ESP_ERR_INVALID_STATE;
    esp_err_t err = ff_diskio_get_drive(&sd->drive);
    if (err != ESP_OK) return err;
    sd->volume[0] = '0' + sd->drive;
    sd->volume[1] = ':';
    sd->volume[2] = 0;
    const esp_vfs_fat_conf_t config = {
        .base_path=KURA_SD_PATH, .fat_drive=sd->volume, .max_files=2};
    FATFS *fs;
    err = esp_vfs_fat_register(&config, &fs);
    if (err != ESP_OK) return err;
    sd->registered = true;
    ff_diskio_register_sdmmc(sd->drive, &sd->card);
    FRESULT result = f_mount(fs, sd->volume, 1);
    if (result == FR_OK) {
        ESP_LOGI(tag, "FAT type=%u sectors/cluster=%u", fs->fs_type, fs->csize);
        return ESP_OK;
    }
    ESP_LOGE(tag, "f_mount returned %d", (int)result);
    return ESP_FAIL;
}

esp_err_t cyd_card_close(cyd_card *sd)
{
    esp_err_t err;
    if (sd->registered) {
        if (f_mount(NULL, sd->volume, 0) != FR_OK) return ESP_FAIL;
        err = esp_vfs_fat_unregister_path(KURA_SD_PATH);
        if (err != ESP_OK) return err;
        ff_diskio_unregister(sd->drive);
        sd->registered = false;
    }
    if (sd->card_ready) {
        err = sdmmc_card_deinit(&sd->card);
        if (err != ESP_OK) return err;
        sd->card_ready = false;
    }
    if (sd->device_open) {
        // SDSPI v6.1.1 leaves its GPIO-output reservation on software CS.
        // End that ownership after card deinit, before SDSPI sets CS to input.
        err = gpio_reset_pin(CYD_SD_CS);
        if (err != ESP_OK) return err;
        err = sdspi_host_remove_device(sd->device);
        if (err != ESP_OK) return err;
        sd->device_open = false;
    }
    if (sd->bus_open) {
        err = spi_bus_free(SPI3_HOST);
        if (err != ESP_OK) return err;
        sd->bus_open = false;
    }
    return ESP_OK;
}

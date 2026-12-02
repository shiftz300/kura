#pragma once

#include "driver/sdspi_host.h"
#include "esp_err.h"
#include "sdmmc_cmd.h"
#include "ff.h"
#include "kura/resource.h"

#define KURA_SD_PATH "/sd"

/* Zero-initialize, open, optionally mount, close. Same owner task throughout.
 * Close all files before unmount. Raw resource is read-only and synchronous. */
typedef struct {
    sdmmc_card_t card;
    sdspi_dev_handle_t device;
    bool bus_open, device_open, card_ready, registered;
    BYTE drive;
    char volume[3];
} cyd_card;

esp_err_t cyd_card_open(cyd_card *sd, int max_khz);
kura_resource cyd_card_reader(cyd_card *sd);
esp_err_t cyd_card_mount(cyd_card *sd);
esp_err_t cyd_card_close(cyd_card *sd);

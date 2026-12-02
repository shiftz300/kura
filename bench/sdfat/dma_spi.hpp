#pragma once
#include "kura/boards/cyd_sd.h"
#include <SdFat.h>
#include <driver/spi_master.h>
#include <esp_heap_caps.h>
#include <string.h>

// Benchmark transport using IDF SPI3 DMA underneath the same SdFat
// multi-block protocol. The device controls CS in SdFat across transactions.
class DmaSpi final : public SdSpiBaseClass {
    spi_device_handle_t device = nullptr;
    uint32_t hz = 400000;
    bool bus = false, acquired = false;
    alignas(4) uint8_t dummy[512];
public:
    esp_err_t error = ESP_OK;

    void begin(SdSpiConfig) override {
        memset(dummy, 0xff, sizeof(dummy));
        spi_bus_config_t config = {};
        config.mosi_io_num = CYD_SD_MOSI;
        config.miso_io_num = CYD_SD_MISO;
        config.sclk_io_num = CYD_SD_SCK;
        config.quadwp_io_num = -1;
        config.quadhd_io_num = -1;
        config.max_transfer_sz = sizeof(dummy);
        error = spi_bus_initialize(SPI3_HOST, &config, SPI_DMA_CH_AUTO);
        bus = error == ESP_OK;
        if (bus) setSckSpeed(hz);
    }
    void setSckSpeed(uint32_t speed) override {
        hz = speed;
        if (!bus || error != ESP_OK) return;
        if (device) {
            error = spi_bus_remove_device(device);
            if (error != ESP_OK) return;
            device = nullptr;
        }
        spi_device_interface_config_t config = {};
        config.clock_speed_hz = hz;
        config.spics_io_num = -1;
        config.queue_size = 1;
        error = spi_bus_add_device(SPI3_HOST, &config, &device);
    }
    void end() override {
        deactivate();
        if (device && spi_bus_remove_device(device) == ESP_OK) device = nullptr;
        if (bus && !device && spi_bus_free(SPI3_HOST) == ESP_OK) bus = false;
    }
    void activate() override {
        if (error == ESP_OK) {
            error = spi_device_acquire_bus(device, portMAX_DELAY);
            acquired = error == ESP_OK;
        }
    }
    void deactivate() override {
        if (acquired) { spi_device_release_bus(device); acquired = false; }
    }
    uint8_t receive() override {
        uint8_t byte = 0;
        transfer(nullptr, &byte, 1);
        return byte;
    }
    uint8_t receive(uint8_t *buf, size_t n) override {
        transfer(nullptr, buf, n);
        return error != ESP_OK;
    }
    void send(uint8_t byte) override { transfer(&byte, nullptr, 1); }
    void send(const uint8_t *buf, size_t n) override { transfer(buf, nullptr, n); }
private:
    void transfer(const uint8_t *src, uint8_t *dst, size_t n) {
        while (n && error == ESP_OK) {
            size_t len = n < sizeof(dummy) ? n : sizeof(dummy);
            spi_transaction_t t = {};
            t.length = len * 8;
            if (len <= sizeof(t.tx_data)) {
                t.flags = SPI_TRANS_USE_TXDATA;
                memcpy(t.tx_data, src ? src : dummy, len);
                if (dst) t.flags |= SPI_TRANS_USE_RXDATA;
            } else {
                t.tx_buffer = src ? src : dummy;
                t.rx_buffer = dst;
            }
            error = spi_device_polling_transmit(device, &t);
            if (error != ESP_OK) break;
            if (dst) {
                if (t.flags & SPI_TRANS_USE_RXDATA) memcpy(dst, t.rx_data, len);
                dst += len;
            }
            if (src) src += len;
            n -= len;
        }
    }
};

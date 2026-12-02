#pragma once
#include "kura/boards/cyd_sd.h"
#include <Arduino.h>
#include <SPI.h>
#include <SdFat.h>

#ifdef KURA_SPI3_BURSTS
#include "soc/spi_struct.h"
// The dedicated VSPI transaction owns SPI3 here. All wire transfers finish
// before returning. Keep arbitration and clock changes in SPIClass.
static inline void cyd_start_burst()
{
    SPI3.cmd.usr = 1;
    while (SPI3.cmd.usr) {}
}

static inline uint8_t cyd_transfer_byte(uint8_t value)
{
    SPI3.mosi_dlen.val = 7;
    SPI3.miso_dlen.val = 7;
    SPI3.data_buf[0] = value;
    cyd_start_burst();
    return static_cast<uint8_t>(SPI3.data_buf[0]);
}

template<bool reading>
static inline void cyd_full_bursts(const uint8_t *src, uint8_t *dst, size_t count)
{
    SPI3.mosi_dlen.val = 511;
    SPI3.miso_dlen.val = reading ? 511 : 0;
    for (size_t pos = 0; pos < count; pos += 64) {
#pragma GCC unroll 16
        for (unsigned i = 0; i < 16; ++i) {
            uint32_t word = UINT32_MAX;
            if (!reading) memcpy(&word, src + pos + 4*i, sizeof(word));
            SPI3.data_buf[i] = word;
        }
        cyd_start_burst();
        if (reading) {
#pragma GCC unroll 16
            for (unsigned i = 0; i < 16; ++i) {
                uint32_t word = SPI3.data_buf[i];
                memcpy(dst + pos + 4*i, &word, sizeof(word));
            }
        }
    }
}
#endif

// Full sectors go to/from the HAL FIFO without SdFat's temporary send copy
// or filling the destination with FF. Arduino-ESP32 2.x loads/stores uint32_t
// in its bulk HAL, so byte-transfer an unaligned prefix and any trailing bytes.
class CydSpi final : public SdSpiBaseClass {
    SPISettings settings;
public:
    void begin(SdSpiConfig) override { SPI.begin(CYD_SD_SCK, CYD_SD_MISO, CYD_SD_MOSI, CYD_SD_CS); }
    void end() override { SPI.end(); }
    void activate() override { SPI.beginTransaction(settings); }
    void deactivate() override { SPI.endTransaction(); }
    void setSckSpeed(uint32_t hz) override { settings = SPISettings(hz, MSBFIRST, SPI_MODE0); }
#ifdef KURA_SPI3_BURSTS
    uint8_t receive() override { return cyd_transfer_byte(0xff); }
    void send(uint8_t value) override { cyd_transfer_byte(value); }
#else
    uint8_t receive() override { return SPI.transfer(0xff); }
    void send(uint8_t value) override { SPI.transfer(value); }
#endif

    uint8_t receive(uint8_t *buf, size_t count) override {
        while (count && (reinterpret_cast<uintptr_t>(buf) & 3)) { *buf++ = receive(); --count; }
        size_t bulk = count & ~size_t(3);
#ifdef KURA_SPI3_BURSTS
        size_t bursts = bulk & ~size_t(63);
        if (bursts) {
            cyd_full_bursts<true>(nullptr, buf, bursts);
            buf += bursts;
            count -= bursts;
            bulk -= bursts;
        }
#endif
        if (bulk) SPI.transferBytes(nullptr, buf, bulk);
        for (size_t i = bulk; i < count; ++i) buf[i] = receive();
        return 0;
    }
    void send(const uint8_t *buf, size_t count) override {
        while (count && (reinterpret_cast<uintptr_t>(buf) & 3)) { send(*buf++); --count; }
        size_t bulk = count & ~size_t(3);
#ifdef KURA_SPI3_BURSTS
        size_t bursts = bulk & ~size_t(63);
        if (bursts) {
            cyd_full_bursts<false>(buf, nullptr, bursts);
            buf += bursts;
            count -= bursts;
            bulk -= bursts;
        }
#endif
        if (bulk) SPI.writeBytes(buf, bulk);
        for (size_t i = bulk; i < count; ++i) send(buf[i]);
    }
};

// Call before exposing the volume. Caller provides space for 17 sectors.
// Any failure leaves the card unsuitable for I/O until closed and re-probed.
inline const char *cyd_high_speed(SdCard &card, CydSpi &spi, uint8_t *samples, size_t size, uint32_t hz)
{
    if (size < 17 * 512) return "probe workspace too small";
    uint32_t sectors = card.sectorCount();
    if (sectors < 16) return "invalid sector count";
    for (size_t i = 0; i < 16; ++i) {
        uint32_t lba = (uint64_t)(sectors-1) * i / 15;
        if (!card.readSectors(lba, samples + i*512, 1)) return "baseline sector read failed";
    }
    scr_t scr;
    alignas(4) uint8_t status[64];
    if (!card.readSCR(&scr)) return "SCR read failed";
    if (scr.sdSpecVer() <= 101) return "older SCR version";
    // CMD6 group 1 function 1: check support/readiness, then select high speed.
    if (!card.cardCMD6(0x00fffff1, status)) return "CMD6 check rejected";
    if (!(status[13] & 2)) return "high speed not advertised";
    if ((status[16] & 15) != 1) return "high speed not ready";
    if (status[17] == 1 && (status[29] & 2)) return "function busy";
    if (!card.cardCMD6(0x80fffff1, status)) return "CMD6 switch rejected";
    if ((status[16] & 15) != 1) return "selection not confirmed";
    spi.setSckSpeed(hz);
    uint8_t *check = samples + 16*512;
    for (size_t i = 0; i < 16; ++i) {
        uint32_t lba = (uint64_t)(sectors-1) * i / 15;
        if (!card.readSectors(lba, check, 1)) return "high-speed sector read failed";
        if (memcmp(check, samples+i*512, 512)) return "sector contents changed";
    }
    return card.syncDevice() ? nullptr : "final device sync failed";
}

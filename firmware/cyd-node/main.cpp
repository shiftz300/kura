#include <Arduino.h>
#include "access_point.hpp"
#include <sys/poll.h>
#include <bootloader_random.h>
#include <esp_system.h>
#include <esp_heap_caps.h>
#include <lwip/sockets.h>
#include "resource.hpp"
#include "cyd_spi.hpp"
#include "udp.h"
#include "kura/window.h"

static constexpr uint16_t port = 9042;
static constexpr size_t fixture_size = 1024 * 1024;
static const char *fixture = "/KURATMP.BIN";
static SdFs sd;
static CydSpi card_spi;
static IPAddress address;
static int listener = -1;
static FsFile published_file;
static kura_resource source, cached;
static kura_window window;
static uint64_t generation;
static constexpr size_t io_size = 16 * 1024;
static constexpr size_t read_cache_size = 4096;
alignas(4) static uint8_t io_buffer[io_size];
alignas(4) static uint8_t packet[KURA_UDP_PACKET+1];
static bool mounted;
static bool high_clock;

static bool mount_baseline()
{
    return sd.begin(SdSpiConfig(5, DEDICATED_SPI, SD_SCK_MHZ(20), &card_spi));
}

static int service_once(int timeout_ms)
{
    struct pollfd p = {.fd=listener, .events=POLLIN, .revents=0};
    int ready = poll(&p, 1, timeout_ms);
    if (ready < 0) return errno;
    if (!ready) return 0;
    return kura_udp_serve_one(listener, generation, &cached, packet, sizeof(packet));
}

static int stop_service()
{
    if (listener < 0) return 0;
    int err = close(listener) == 0 ? 0 : errno;
    listener = -1;
    if (!published_file.close() && !err) err = EIO;
    int stopped = kura_ap_stop();
    return err ? err : stopped;
}

static int start_service(const char *path, bool show_credentials)
{
    if (!mounted) return ENODEV;
    if (listener >= 0) return EBUSY;
    if (path[0] != '/' || strlen(path) >= 256) return EINVAL;
    if (!published_file.open(path, O_RDONLY)) return ENOENT;
    if (!published_file.isFile()) {
        published_file.close();
        return EINVAL;
    }
    source = kura_sdfat_file(published_file, published_file.fileSize(), false);
    int err = kura_window_bind(&window, &source, io_buffer, read_cache_size, &cached);
    if (err) { published_file.close(); return err; }
    char password[33];
    uint8_t entropy[16];
    // The storage-only board does not use ADC. Enable the ESP32 entropy source
    // briefly while the radio is off, then release it before Wi-Fi starts.
    bootloader_random_enable();
    esp_fill_random(entropy, sizeof(entropy));
    do { esp_fill_random(&generation, sizeof(generation)); } while (!generation);
    bootloader_random_disable();
    for (size_t i = 0; i < sizeof(entropy); ++i)
        snprintf(password + 2*i, 3, "%02x", entropy[i]);
    err = kura_ap_start(password, address);
    if (err) { published_file.close(); return err; }
    listener = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    struct sockaddr_in endpoint = {};
    endpoint.sin_family = AF_INET;
    endpoint.sin_addr.s_addr = static_cast<uint32_t>(address);
    endpoint.sin_port = htons(port);
    if (listener < 0 || bind(listener, (struct sockaddr *)&endpoint, sizeof(endpoint)) < 0) {
        err = errno;
        if (listener >= 0) close(listener);
        listener = -1;
        kura_ap_stop();
        published_file.close();
        return err;
    }
    if (show_credentials) {
        Serial.printf("SSID=Kura-CYD WPA2=%s IP=%s udp_port=%u file=%s\n",
                      password, address.toString().c_str(), port, path);
    }
    return 0;
}

static uint8_t sample(size_t address)
{
    uint32_t x = address;
    x = (x ^ (x >> 16)) * 0x45d9f3bu;
    return (uint8_t)(x ^ (x >> 13));
}

struct ClientTest {
    TaskHandle_t owner;
    IPAddress address;
    int error;
    uint32_t elapsed;
    unsigned retries;
};

static void verify_client(void *ctx)
{
    ClientTest *test = static_cast<ClientTest *>(ctx);
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    int err = fd < 0 ? errno : 0;
    struct sockaddr_in endpoint = {};
    endpoint.sin_family = AF_INET;
    endpoint.sin_addr.s_addr = static_cast<uint32_t>(test->address);
    endpoint.sin_port = htons(port);
    if (!err && connect(fd, (struct sockaddr *)&endpoint, sizeof(endpoint))) err = errno;
    uint8_t *buf = static_cast<uint8_t *>(malloc(io_size));
    if (!buf && !err) err = ENOMEM;
    kura_udp peer = {};
    kura_resource remote;
    if (!err) err = kura_udp_attach(&peer, fd, esp_random(), 4, &remote);
    if (!err && remote.extent != fixture_size) err = EIO;
    uint32_t start = micros();
    for (size_t off = 0; !err && off < fixture_size; off += io_size) {
        size_t done;
        err = kura_read_exact(&remote, off, buf, io_size, &done);
        for (size_t i = 0; !err && i < done; ++i)
            if (buf[i] != sample(off+i)) err = EIO;
    }
    test->elapsed = micros() - start;
    test->error = err;
    test->retries = peer.retries;
    if (fd >= 0) close(fd);
    free(buf);
    xTaskNotifyGive(test->owner);
    vTaskDelete(nullptr);
}

static int selftest()
{
    if (!mounted) return ENODEV;
    if (listener >= 0) return EBUSY;
    FsFile file;
    if (!file.open(fixture, O_RDWR | O_CREAT | O_EXCL)) return EIO;
    kura_resource r = kura_sdfat_file(file, fixture_size, true);
    int err = 0;
    for (size_t off = 0; !err && off < fixture_size; off += sizeof(io_buffer)) {
        for (size_t i = 0; i < sizeof(io_buffer); ++i) io_buffer[i] = sample(off+i);
        size_t done;
        err = kura_write_exact(&r, off, io_buffer, sizeof(io_buffer), &done);
    }
    if (!err) err = kura_sync(&r);
    if (!file.close() && !err) err = EIO;
    if (!err) err = start_service(fixture, false);
    if (!err) {
        ClientTest test = {xTaskGetCurrentTaskHandle(), address, 0, 0, 0};
        if (xTaskCreate(verify_client, "udp-verify", 8192, &test, 2, nullptr) == pdPASS) {
            while (!ulTaskNotifyTake(pdTRUE, 0)) {
                if (!err) err = service_once(5);
                else delay(1);
            }
            if (!err) err = test.error;
            if (!err) Serial.printf("verified_bytes=%u udp_elapsed_us=%u retries=%u internal_8bit_low_water=%u\n",
                                    (unsigned)fixture_size, test.elapsed, test.retries,
                                    (unsigned)heap_caps_get_minimum_free_size(MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT));
        } else err = ENOMEM;
        int stopped = stop_service();
        if (!err) err = stopped;
    }
    if (!sd.remove(fixture) && !err) err = EIO;
    return err;
}

void setup()
{
    Serial.begin(115200);
    mounted = mount_baseline();
#ifdef KURA_NODE_QUALIFY_HZ
    if (mounted) {
        const char *reason = cyd_high_speed(*sd.card(), card_spi, io_buffer, sizeof(io_buffer),
                                            KURA_NODE_QUALIFY_HZ);
        if (reason) {
            Serial.printf("Using baseline clock after qualification: %s\n", reason);
            sd.end();
            mounted = mount_baseline();
        } else high_clock = true;
    }
#endif
    if (mounted) Serial.printf("SD clock=%u Hz fs_type=%u sectors=%llu sector_bytes=512 cluster_bytes=%lu cache_bytes=%u transport=UDP\n",
                               spiClockDivToFrequency(SPI.getClockDivider()), sd.fatType(),
                               (unsigned long long)sd.card()->sectorCount(),
                               (unsigned long)sd.bytesPerCluster(), (unsigned)read_cache_size);
    if (!mounted) Serial.printf("mount failed code=%u data=%u\n", sd.sdErrorCode(), sd.sdErrorData());
    Serial.println("Kura ready. Commands: serve /path, stop, selftest");
}

void loop()
{
    static char line[272];
    static size_t used;
    static bool overflow;
    while (Serial.available()) {
        int c = Serial.read();
        if (c == '\r') continue;
        if (c != '\n') {
            if (c <= 0 || used == sizeof(line)-1) overflow = true;
            else line[used++] = (char)c;
            continue;
        }
        line[used] = 0;
        int err = EINVAL;
        if (overflow) err = ENAMETOOLONG;
        else if (!strcmp(line, "stop")) err = stop_service();
        else if (!strcmp(line, "selftest")) err = selftest();
        else if (!strncmp(line, "serve ", 6)) err = start_service(line+6, true);
        Serial.printf("command errno=%d\n", err);
        used = 0;
        overflow = false;
    }
    if (listener >= 0) {
        int err = service_once(5);
        if (err && err != ENOBUFS && err != EAGAIN && err != EINTR) {
            Serial.printf("UDP publication failed errno=%d\n", err);
            stop_service();
            if (err == EIO && high_clock) {
                high_clock = false;
                sd.end();
                mounted = mount_baseline();
                Serial.printf("card re-probe at 20 MHz: %s\n", mounted ? "ok" : "failed");
            }
        }
    } else delay(1);
}

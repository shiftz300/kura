#include "kura/boards/cyd_sd.h"
#include <Arduino.h>
#include <algorithm>
#include "access_point.hpp"
#include "wifi_settings.hpp"
#include <mbedtls/platform_util.h>
#include <bootloader_random.h>
#include <esp_system.h>
#include <esp_heap_caps.h>
#include <lwip/sockets.h>
#include "resource.hpp"
#include "cyd_spi.hpp"
#include "udp.h"
#ifdef KURA_UDP_PROFILE
#include "udp_profile.hpp"
#endif
#include "kura/window.h"
#ifdef KURA_MONITOR
#include "monitor.hpp"
#include "dashboard.hpp"
#include "file_tree.hpp"
#include "network_ui.hpp"
#include "object_store.hpp"
#include "object_wire.hpp"
#include "object_http.hpp"
#endif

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
static bool lan_active, bench_active, owns_bench_file;
static uint8_t *large_cache;
static kura_pages pages;
static kura_window *page_slots;
static constexpr char bench_path[] = "/KURALAN.BIN";
static constexpr size_t pattern_size = 4096;
static uint32_t lan_last_activity;


static bool mount_baseline()
{
    return sd.begin(SdSpiConfig(CYD_SD_CS, DEDICATED_SPI, SD_SCK_MHZ(20), &card_spi));
}

#ifdef KURA_MONITOR
static bool object_active;
static uint8_t object_secret[32];
static ObjectHttp object_http;
static size_t dispatch_object(const uint8_t *request, size_t length, uint8_t *response)
{
    const uint64_t before_read = object_read_bytes(), before_write = object_write_bytes();
    ObjectActivity activity;
    size_t reply = object_dispatch(object_secret, request, length, response, KOW1_MAX_PACKET, &activity);
    monitor_log(activity.operation, activity.name);
    monitor_storage_io(object_read_bytes()-before_read, object_write_bytes()-before_write);
    return reply;
}
static int serve_object()
{
    // File-serving cache storage is idle while the dedicated object endpoint is active.
    static_assert(2*KOW1_MAX_PACKET+1 <= sizeof(io_buffer), "object packets fit");
    auto *request = io_buffer;
    auto *response = io_buffer + KOW1_MAX_PACKET+1;
    sockaddr_storage peer{};
    socklen_t addr_len = sizeof(peer);
    constexpr size_t http_offset = 2*KOW1_MAX_PACKET+1;
    static_assert(http_offset + ObjectHttp::scratch_size <= sizeof(io_buffer), "HTTP scratch fits");
    object_tick(millis());
    object_http.poll(millis(), io_buffer + http_offset, dispatch_object);
    ssize_t n = recvfrom(listener, request, KOW1_MAX_PACKET+1, 0, (sockaddr *)&peer, &addr_len);
    if (n < 0) return errno;
    auto *traffic = monitor_udp();
    if (traffic) { traffic->rx_bytes += n; ++traffic->rx_packets; }
    if (n > (ssize_t)KOW1_MAX_PACKET) return 0;
    size_t reply = dispatch_object(request, n, response);
    if (!reply) return 0;
    ssize_t sent = sendto(listener, response, reply, 0, (sockaddr *)&peer, addr_len);
    if (sent != (ssize_t)reply) {
        int err = sent < 0 ? errno : EIO;
        if (traffic) ++traffic->send_errors;
        return err;
    }
    if (traffic) { traffic->tx_bytes += reply; ++traffic->tx_packets; }
    return 0;
}
#endif

static int service_once()
{
#ifdef KURA_MONITOR
    monitor_tick();
    int err = object_active ? serve_object() : kura_udp_serve_counted(listener, generation, &cached, packet, sizeof(packet), monitor_udp());
#else
    int err = kura_udp_serve_one(listener, generation, &cached, packet, sizeof(packet));
#endif
    if (bench_active && !err) lan_last_activity = millis();
    if (err == EAGAIN || err == EWOULDBLOCK || err == ETIMEDOUT || err == EINTR) return 0;
    return err;
}

static int open_listener()
{
    listener = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (listener < 0) return errno;
    struct sockaddr_in endpoint = {};
    endpoint.sin_family = AF_INET;
    endpoint.sin_addr.s_addr = static_cast<uint32_t>(address);
    endpoint.sin_port = htons(port);
    struct timeval timeout = {.tv_sec=0, .tv_usec=10000};
    if (setsockopt(listener, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ||
        bind(listener, (struct sockaddr *)&endpoint, sizeof(endpoint))) {
        int err = errno;
        close(listener);
        listener = -1;
        return err;
    }
    return 0;
}

static void release_cache()
{
    free(large_cache);
    large_cache = nullptr;
    free(page_slots);
    page_slots = nullptr;
}

static int reserve_cache(size_t bytes, bool paged)
{
    if (bytes <= sizeof(io_buffer)) return 0;
    large_cache = static_cast<uint8_t *>(heap_caps_malloc(bytes, MALLOC_CAP_8BIT | MALLOC_CAP_INTERNAL));
    if (!large_cache) return ENOMEM;
    if (paged) {
        page_slots = static_cast<kura_window *>(calloc(bytes/read_cache_size, sizeof(kura_window)));
        if (!page_slots) { release_cache(); return ENOMEM; }
    }
    return 0;
}

static int bind_cache(size_t bytes, const char *path = nullptr)
{
#ifdef KURA_MONITOR
    source = monitor_file(source, path);
#else
    (void)path;
#endif
    if (page_slots)
        return kura_pages_bind(&pages, page_slots, bytes/read_cache_size, &source, large_cache,
                               bytes, read_cache_size, &cached);
    return kura_window_bind(&window, &source, large_cache ? large_cache : io_buffer, bytes, &cached);
}

static int stop_service()
{
#ifdef KURA_UDP_PROFILE
    profile_stop();
#endif
#ifdef KURA_MONITOR
    if (object_active) {
        object_http.end();
        object_store_close();
        object_active = false;
        mbedtls_platform_zeroize(object_secret, sizeof(object_secret));
    }
#endif
    int err = 0;
    if (listener >= 0 && close(listener)) err = errno;
    listener = -1;
    if (published_file.isOpen() && !published_file.close() && !err) err = EIO;
    if (owns_bench_file && !sd.remove(bench_path) && !err) err = EIO;
    owns_bench_file = false;
    release_cache();
    int stopped = kura_wifi_stop();
    bench_active = false;
    lan_active = false;
#ifdef KURA_MONITOR
    monitor_status(mounted, false, 0, port);
    kura_ui_idle();
#endif
    return err ? err : stopped;
}

static int start_service(const char *path, bool show_credentials, size_t cache_size = read_cache_size,
                         const StationCredentials *station = nullptr)
{
    if (!mounted) return ENODEV;
    if (listener >= 0) return EBUSY;
    if (path[0] != '/' || strlen(path) >= 256) return EINVAL;
    int err = kura_wifi_stop();
    if (err) return err;
    if (!published_file.open(path, O_RDONLY)) return ENOENT;
    if (!published_file.isFile()) {
        published_file.close();
        return EINVAL;
    }
    source = kura_sdfat_file(published_file, published_file.fileSize(), false);
    err = reserve_cache(cache_size, cache_size > read_cache_size);
    if (!err) err = bind_cache(cache_size, path);
    NodeCredentials credentials;
    if (!err && !station) err = node_credentials_load(credentials);
    if (err) { published_file.close(); release_cache(); return err; }
    const char *password = credentials.hotspot_password;
    // The storage-only board does not use ADC. Enable the ESP32 entropy source
    // briefly while the radio is off, then release it before Wi-Fi starts.
    bootloader_random_enable();
    do { esp_fill_random(&generation, sizeof(generation)); } while (!generation);
    bootloader_random_disable();
    int channel = 0, rssi = 0;
    err = station ? kura_sta_start(station->ssid,station->ssid_len,station->pass,station->pass_len,address,channel,rssi)
                  : kura_ap_start(password,address);
    if (!err) {
        lan_active = station != nullptr;
        err = open_listener();
        if (err) stop_service();
        else {
#ifdef KURA_MONITOR
            monitor_status(mounted,true,address,port);
            kura_ui_online(lan_active, station ? station->ssid : nullptr, station ? station->ssid_len : 0,
                           station ? nullptr : password, nullptr, address, port);
#endif
            if (show_credentials) {
                if (!station) Serial.printf("SSID=Kura-CYD WPA2=%s IP=%s udp_port=%u file=%s\n",
                                            password,address.toString().c_str(),port,path);
                Serial.printf("FILE_READY ip=%s port=%u\n",address.toString().c_str(),port);
            }
        }
    } else {
        published_file.close();
        release_cache();
    }
    return err;
}

static uint8_t sample(size_t address)
{
    uint32_t x = address;
    x = (x ^ (x >> 16)) * 0x45d9f3bu;
    return (uint8_t)(x ^ (x >> 13));
}

// Both sources repeat the same 4 KiB pattern; only the SD source touches media.
// Encode each 1 KiB block address so a repeated or displaced block cannot
// pass the host content check even when the rest of the pattern is identical.
static void mark_addresses(uint8_t *dst, size_t off, size_t n)
{
    for (size_t block=off & ~size_t(1023); block<off+n; block+=1024) {
        for (unsigned j=0; j<4; ++j)
            if (block+j >= off && block+j < off+n) dst[block+j-off] = block >> (8*j);
    }
}

static int ram_read(void *, uint64_t off, void *dst, size_t n, size_t *done)
{
    size_t at = off % pattern_size;
    *done = std::min(n, pattern_size-at);
    memcpy(dst, io_buffer+at, *done);
    mark_addresses(static_cast<uint8_t *>(dst), off, *done);
    return 0;
}

static int prepare_lan_source(bool use_sd, size_t bytes, size_t cache_size)
{
    for (size_t i=0; i<sizeof(io_buffer); ++i) io_buffer[i] = sample(i % pattern_size);
    if (!use_sd) {
        cached = {nullptr, bytes, ram_read, nullptr, nullptr};
        return 0;
    }
    if (!mounted) return ENODEV;
    if (sd.exists(bench_path)) return EEXIST;
    if (!published_file.open(bench_path, O_RDWR | O_CREAT | O_EXCL)) return EIO;
    owns_bench_file = true;
    for (size_t at=0; at<bytes; at+=sizeof(io_buffer)) {
        mark_addresses(io_buffer, at, sizeof(io_buffer));
        if (published_file.write(io_buffer, sizeof(io_buffer)) != sizeof(io_buffer)) return EIO;
    }
    if (!published_file.sync() || !published_file.close() ||
        !published_file.open(bench_path, O_RDONLY)) return EIO;
    if (published_file.fileSize() != bytes) return EIO;
    source = kura_sdfat_file(published_file, bytes, false);
#ifdef KURA_UDP_PROFILE
    profile_wrap_reads(source, true);
#endif
    return bind_cache(cache_size);
}

static int hex_digit(char c)
{
    if (c >= '0' && c <= '9') return c-'0';
    if (c >= 'a' && c <= 'f') return c-'a'+10;
    return -1;
}

static bool decode(char *hex, uint8_t *dst, size_t cap, size_t &size)
{
    size_t n = strlen(hex);
    if (n%2 || n/2 > cap) return false;
    size = n/2;
    for (size_t i=0; i<size; ++i) {
        int hi = hex_digit(hex[2*i]), lo = hex_digit(hex[2*i+1]);
        if (hi < 0 || lo < 0) return false;
        dst[i] = (hi<<4) | lo;
    }
    return true;
}

// Consume exactly two space-delimited hexadecimal fields. For file publication
// the remainder is the original absolute path, including internal spaces.
static int parse_station(char *args, StationCredentials &station, char **path = nullptr)
{
    char *second = strchr(args, ' ');
    if (!second) return EINVAL;
    *second++ = 0;
    char *rest = strchr(second, ' ');
    if (path) {
        if (!rest || rest[1] != '/') return EINVAL;
        *rest++ = 0;
        *path = rest;
    } else if (rest) return EINVAL;
    if (!decode(args,station.ssid,sizeof(station.ssid),station.ssid_len) || !station.ssid_len ||
        !decode(second,station.pass,sizeof(station.pass),station.pass_len) || station.pass_len < 8)
        return EINVAL;
    return 0;
}

static int serve_lan(char *args, size_t cache_size)
{
    StationCredentials station;
    char *path;
    int err = parse_station(args,station,&path);
    return err ? err : start_service(path,true,cache_size,&station);
}

#ifdef KURA_MONITOR
// Report the active object service on the wired console.
static int report_object_session()
{
    if (!object_active || listener < 0) return ENOTCONN;
    KuraWifiState active{};
    kura_ui_snapshot(active);
    if (active.station) {
        Serial.print("FM1_SSID_HEX=");
        for (const char *p = active.ssid; *p; ++p) Serial.printf("%02x", (uint8_t)*p);
        Serial.println();
    } else if (active.ap_password[0]) {
        Serial.printf("SSID=Kura-CYD WPA2=%s\n", active.ap_password);
    }
    Serial.printf("OBJECT_READY ip=%s port=%u max_bytes=16777216 key=", address.toString().c_str(), port);
    for (uint8_t byte : object_secret) Serial.printf("%02x", byte);
    Serial.println();
    mbedtls_platform_zeroize(&active, sizeof(active));
    return 0;
}

static int start_objects(const StationCredentials *station, bool remember = false)
{
    if (listener >= 0) return EBUSY;
    if (!mounted) return ENODEV;
    NodeCredentials credentials;
    int err = kura_wifi_stop();
    if (!err) err = node_credentials_load(credentials);
    if (!err) err = object_store_open(sd);
    if (err) return err;
    const char *wifi_key = credentials.hotspot_password;
    int channel = 0, rssi = 0;
    err = station ? kura_sta_start(station->ssid,station->ssid_len,station->pass,station->pass_len,address,channel,rssi)
                  : kura_ap_start(wifi_key,address);
    if (!err) {
        memcpy(object_secret, credentials.object_key, sizeof(object_secret));
        lan_active = station != nullptr;
        object_active = true;
        err = open_listener();
        if (!err) {
            int http_error = object_http.begin(address, port);
            if (http_error) Serial.printf("OBJECT_HTTP errno=%d\n", http_error);
            int settings_error = remember ? wifi_settings_save(*station) : 0;
            if (!station) Serial.printf("SSID=Kura-CYD WPA2=%s\n", wifi_key);
            Serial.printf("OBJECT_READY ip=%s port=%u max_bytes=16777216 key=", address.toString().c_str(),port);
            for (uint8_t byte : object_secret) Serial.printf("%02x", byte);
            Serial.println();
            monitor_status(mounted,true,address,port);
            kura_ui_online(lan_active, station ? station->ssid : nullptr, station ? station->ssid_len : 0,
                           station ? nullptr : wifi_key,object_secret,address,port);
            if (remember) {
                kura_ui_saved(station->ssid, station->ssid_len, settings_error);
                Serial.printf("WIFI_SETTINGS errno=%d\n", settings_error);
            }
        } else stop_service();
    } else {
        object_store_close();
        mbedtls_platform_zeroize(object_secret,sizeof(object_secret));
    }
    return err;
}

static int objects_saved()
{
    if (listener >= 0) return EBUSY;
    StationCredentials station;
    int err = wifi_settings_load(station);
    return err ? err : start_objects(&station);
}

static int import_object_key(char *hex)
{
    if (listener >= 0) return EBUSY;
    NodeCredentials credentials;
    size_t size;
    if (!decode(hex, credentials.object_key, sizeof(credentials.object_key), size) ||
        size != sizeof(credentials.object_key)) return EINVAL;
    return node_credentials_import(credentials.object_key);
}

static int forget_wifi()
{
    if (listener >= 0) return EBUSY;
    int err = wifi_settings_forget();
    if (!err) kura_ui_saved(nullptr, 0);
    return err;
}
#endif

static int lan_bench(char *args)
{
    if (listener >= 0) return EBUSY;
    char *context = nullptr;
    char *mode = strtok_r(args, " ", &context);
    char *length = strtok_r(nullptr, " ", &context);
    char *capacity = strtok_r(nullptr, " ", &context);
    char *first = strtok_r(nullptr, " ", &context);
    char *second = strtok_r(nullptr, " ", &context);
    if (!mode || !length || !capacity || !first || !second || strtok_r(nullptr, " ", &context)) return EINVAL;
    bool use_sd = !strcmp(mode, "sd");
    if (!use_sd && strcmp(mode, "ram")) return EINVAL;
    if (strcmp(length, "8") && strcmp(length, "16")) return EINVAL;
    bool paged = !strcmp(capacity, "64p");
    if (strcmp(capacity, "4") && strcmp(capacity, "64") && !paged) return EINVAL;
    size_t bytes = atoi(length) * 1024u * 1024u;
    size_t cache_size = atoi(capacity) * 1024u;
    if (use_sd) {
        int err = reserve_cache(cache_size, paged);
        if (err) return err;
    }
    uint8_t ssid[32], pass[64];
    size_t n, m;
    int channel = 0, rssi = 0;
    int err = EINVAL;
    if (decode(first, ssid, sizeof(ssid), n) && decode(second, pass, sizeof(pass), m))
        err = kura_sta_start(ssid, n, pass, m, address, channel, rssi);
    mbedtls_platform_zeroize(pass, sizeof(pass));
    if (err) { release_cache(); return err; }
    lan_active = bench_active = true;
    do { esp_fill_random(&generation, sizeof(generation)); } while (!generation);
    err = prepare_lan_source(use_sd, bytes, cache_size);
#ifdef KURA_UDP_PROFILE
    if (!err) profile_wrap_reads(cached, false);
#endif
    if (!err) err = open_listener();
    if (err) { stop_service(); return err; }
    lan_last_activity = millis();
#ifdef KURA_MONITOR
    monitor_status(mounted, true, address, port);
    kura_ui_online(true,ssid,n,nullptr,nullptr,address,port);
#endif
    Serial.printf("LAN_READY ip=%s port=%u channel=%d rssi=%d source=%s bytes=%u cache=%u free_heap=%u\n",
                  address.toString().c_str(), port, channel, rssi, mode, (unsigned)bytes,
                  use_sd ? (unsigned)cache_size : 0,
                  (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT));
    return 0;
}

// USB authorizes a short paced downlink to one local unicast receiver.
// The UDP listener itself never accepts commands to start a burst.
static int raw_burst(char *args)
{
    char ip[16], extra;
    unsigned peer_port, rate;
#ifdef KURA_MONITOR
    if (object_active) return EBUSY;
#endif
    if (!bench_active || listener < 0) return ENOTCONN;
    if (sscanf(args, "%15s %u %u %c", ip, &peer_port, &rate, &extra) != 3 ||
        peer_port < 1024 || peer_port > 65535 || !rate || rate > 32) return EINVAL;
    struct sockaddr_in peer = {};
    peer.sin_family = AF_INET;
    peer.sin_port = htons(peer_port);
    if (inet_pton(AF_INET, ip, &peer.sin_addr) != 1 ||
        !kura_sta_local_peer(peer.sin_addr.s_addr)) return EINVAL;
    const size_t bytes = 1024;
    const unsigned packets = rate * 1000000ULL * 2 / (8*bytes);
    memset(packet, 0x5a, bytes);
    memcpy(packet, "KRB1", 4);
    unsigned sent = 0;
    uint32_t start = micros();
    for (unsigned i=0; i<packets; ++i) {
        uint32_t due = (uint64_t)i * (8*bytes) / rate;
        int32_t wait = (int32_t)(due - (micros()-start));
        if (wait > 0) delayMicroseconds(wait);
        uint32_t seq = htonl(i);
        memcpy(packet+4, &seq, sizeof(seq));
        ssize_t n = sendto(listener, packet, bytes, 0, (struct sockaddr *)&peer, sizeof(peer));
        if (n == (ssize_t)bytes) ++sent;
        else if (n >= 0) return EIO;
        else if (errno != ENOBUFS && errno != ENOMEM && errno != EAGAIN) return errno;
    }
    Serial.printf("BURST_DONE packets=%u sent=%u elapsed_us=%u\n", packets, sent, micros()-start);
    return 0;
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
    if (!err) err = kura_udp_attach(&peer, fd, esp_random(), KURA_UDP_DEFAULT_WINDOW, &remote);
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
                if (!err) err = service_once();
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

static void print_help()
{
    Serial.println("KUD1  AP: serve /path | serve64 /path");
    Serial.println("KUD1 STA: serve-lan SSID_HEX PASSWORD_HEX /path | serve64-lan SSID_HEX PASSWORD_HEX /path");
#ifdef KURA_MONITOR
    Serial.println("KOW1  AP: objects");
    Serial.println("KOW1 STA: objects-lan SSID_HEX PASSWORD_HEX");
    Serial.println("KOW1 migration over USB: objects-key-import KEY_HEX (before initial setup)");
    Serial.println("Saved Wi-Fi: objects-lan-save SSID_HEX PASSWORD_HEX | objects-saved | wifi-forget");
    Serial.println("Hotspot on boot: hotspot-boot on | hotspot-boot off");
    Serial.println("USB: stats | screen | view live/details/files | tap X Y | monitor off/stats/screen | info /path");
#endif
    Serial.println("Control: stop | help. Diagnostics: selftest | lanbench");
}

void setup()
{
    Serial.begin(115200);
    mounted = mount_baseline();
#ifdef KURA_MONITOR
    monitor_begin();
#endif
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
#ifdef KURA_MONITOR
    monitor_status(mounted, false, 0, port);
    {
        StationCredentials saved;
        int err = wifi_settings_load(saved);
        if (!err) kura_ui_saved(saved.ssid,saved.ssid_len);
        else if (err != ENOENT) Serial.printf("Wi-Fi settings unavailable errno=%d\n",err);
    }
    if (mounted) {
        bool enabled;
        int err = hotspot_boot_enabled(enabled);
        if (!err && enabled) err = start_objects(nullptr);
        if (err) {
            Serial.printf("Hotspot boot errno=%d\n",err);
            kura_ui_failed(err);
        }
    }
#endif
    Serial.println("Kura ready. Type help for AP and STA commands.");
    print_help();
}

#ifdef KURA_MONITOR
static void handle_network_touch()
{
    KuraRequest request;
    if (!kura_ui_receive(request)) return;
    int err = 0;
    switch (request.action) {
    case KuraAction::Scan: {
        KuraNetworks networks{};
        err = kura_wifi_scan(networks);
        if (!err) kura_ui_scanned(networks);
        break;
    }
    case KuraAction::Join: {
        StationCredentials station;
        station.ssid_len = strlen(request.ssid);
        station.pass_len = strlen(request.password);
        memcpy(station.ssid, request.ssid, station.ssid_len);
        memcpy(station.pass, request.password, station.pass_len);
        mbedtls_platform_zeroize(request.password, sizeof(request.password));
        err = start_objects(&station,request.remember);
        break;
    }
    case KuraAction::Reconnect:
        err = objects_saved();
        break;
    case KuraAction::Forget: {
        err = forget_wifi();
        if (!err) kura_ui_idle();
        break;
    }
    case KuraAction::Hotspot:
        err = start_objects(nullptr);
        break;
    case KuraAction::Stop:
        err = listener >= 0 ? stop_service() : kura_wifi_stop();
        if (!err) kura_ui_idle();
        break;
    }
    if (err) kura_ui_failed(err);
}

static void report_screen()
{
    const auto screen = dashboard_screen();
    if (screen.view == DashboardView::Files) {
        const auto &folder = screen.folder;
        Serial.printf("SCREEN files path=%s loading=%u status=%u count=%u prev=%u next=%u\n",
                      folder.path[0] ? folder.path : "/", unsigned(screen.loading), unsigned(folder.status),
                      unsigned(folder.count), unsigned(folder.previous), unsigned(folder.next));
        if (!screen.loading && folder.status == FileStatus::Ready)
            for (unsigned i = 0; i < folder.count; ++i)
                Serial.printf("SCREEN %s %s\n", folder.entries[i].directory ? "dir" : "file",
                              folder.entries[i].name);
    } else if (screen.view == DashboardView::Live) {
        Serial.println("SCREEN live");
        for (const auto &entry : screen.logs) {
            if (entry.operation == IoOperation::None) continue;
            char line[64];
            format_log(entry, line);
            Serial.printf("SCREEN %s\n", line);
        }
    } else Serial.println("SCREEN details");
}

static int serial_tap(const char *args)
{
    unsigned x, y;
    char extra;
    if (sscanf(args,"%u %u %c",&x,&y,&extra) != 2 || x >= 320 || y >= 240) return EINVAL;
    return dashboard_tap(x,y) ? 0 : EBUSY;
}
#endif

void loop()
{
    // Prefix + two hex fields (64 + 128 chars) + separators + 255-byte path.
    static char line[464];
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
        else if (!strcmp(line, "help")) { print_help(); err = 0; }
#ifdef KURA_MONITOR
        else if (!strcmp(line, "objects")) err = start_objects(nullptr);
        else if (!strcmp(line, "objects-info")) err = report_object_session();
        else if (!strncmp(line, "objects-key-import ", sizeof("objects-key-import ")-1))
            err = import_object_key(line + sizeof("objects-key-import ")-1);
        else if (!strcmp(line, "objects-saved")) err = objects_saved();
        else if (!strcmp(line, "hotspot-boot on")) err = hotspot_boot_set(true);
        else if (!strcmp(line, "hotspot-boot off")) err = hotspot_boot_set(false);
        else if (!strcmp(line, "wifi-forget")) err = forget_wifi();
        else if (!strncmp(line, "objects-lan-save ", 17)) {
            StationCredentials station;
            err = parse_station(line+17,station);
            if (!err) err = start_objects(&station,true);
        }
        else if (!strncmp(line, "objects-lan ", 12)) {
            StationCredentials station;
            err = parse_station(line+12,station);
            if (!err) err = start_objects(&station);
        }
        else if (!strcmp(line, "stats")) { monitor_report(); err = 0; }
        else if (!strcmp(line, "screen")) { report_screen(); err = 0; }
        else if (!strncmp(line, "tap ", 4)) err = serial_tap(line+4);
        else if (!strncmp(line, "view ", 5)) err = monitor_view(line+5);
        else if (!strncmp(line, "info /", 6)) {
            FsFile object;
            if (!mounted) err = ENODEV;
            else if (!object.open(line+5, O_RDONLY)) err = ENOENT;
            else {
                Serial.printf("FILE {\"v\":1,\"directory\":%u,\"bytes\":%llu}\n",
                              unsigned(object.isDir()), (unsigned long long)object.fileSize());
                err = object.close() ? 0 : EIO;
            }
        }
        else if (!strncmp(line, "monitor ", 8)) err = monitor_mode(line+8);
#endif
        else if (!strcmp(line, "stop")) err = listener >= 0 ? stop_service() : kura_wifi_stop();
#ifdef KURA_UDP_PROFILE
        else if (!strcmp(line, "profile start") && lan_active)
            err = profile_begin(listener, generation, cached.extent);
        else if (!strcmp(line, "profile end") && lan_active) err = profile_report();
#endif
        else if (!strncmp(line, "burst ", 6)) err = raw_burst(line+6);
        else if (!strncmp(line, "lanbench ", 9)) err = lan_bench(line+9);
        else if (!strcmp(line, "selftest")) err = selftest();
        else if (!strncmp(line, "serve-lan ", 10)) err = serve_lan(line+10,read_cache_size);
        else if (!strncmp(line, "serve64-lan ", 12)) err = serve_lan(line+12,65536);
        else if (!strncmp(line, "serve64 ", 8)) err = start_service(line+8, true, 65536);
        else if (!strncmp(line, "serve ", 6)) err = start_service(line+6, true);
        Serial.printf("command errno=%d\n", err);
        mbedtls_platform_zeroize(line, sizeof(line));
        used = 0;
        overflow = false;
    }
#ifdef KURA_MONITOR
    handle_network_touch();
    file_tree_poll(sd, mounted);
#endif
    if (listener >= 0) {
        static uint32_t link_check_ms;
        if (lan_active && millis()-link_check_ms >= 1000) {
            link_check_ms = millis();
            if (kura_sta_disconnected()) {
                int err = stop_service();
                Serial.printf("STA disconnected errno=%d; service stopped\n", err ? err : ENETDOWN);
#ifdef KURA_MONITOR
                kura_ui_failed(err ? err : ENETDOWN);
#endif
                return;
            }
        }
        if (bench_active && millis()-lan_last_activity > 180000) { stop_service(); return; }
        int err = service_once();
        if (err && err != ENOBUFS && err != EAGAIN && err != EINTR) {
            Serial.printf("UDP publication failed errno=%d\n", err);
            stop_service();
            if (err == EIO && high_clock) {
                high_clock = false;
#ifdef KURA_MONITOR
                file_tree_unmount();
#endif
                sd.end();
                mounted = mount_baseline();
                Serial.printf("card re-probe at 20 MHz: %s\n", mounted ? "ok" : "failed");
#ifdef KURA_MONITOR
                monitor_status(mounted, false, 0, port);
#endif
            }
        }
    } else {
#ifdef KURA_MONITOR
        monitor_tick();
#endif
        delay(1);
    }
}

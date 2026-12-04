#include "wifi_settings.hpp"
#include <esp_littlefs.h>
#include <esp_partition.h>
#include <esp_crc.h>
#include <esp_system.h>
#include <bootloader_random.h>
#include <mbedtls/platform_util.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

namespace {
constexpr char label[] = "spiffs";  // CYDnote stores LittleFS in this partition.
constexpr char mountpoint[] = "/kuracfg";
constexpr char profile[] = "/kuracfg/.kura-wifi-v1";
constexpr char staged[] = "/kuracfg/.kura-wifi-v1.tmp";
constexpr char node_profile[] = "/kuracfg/.kura-node-v1";
constexpr char node_staged[] = "/kuracfg/.kura-node-v1.tmp";
constexpr char hotspot_boot[] = "/kuracfg/.kura-hotspot-boot-v1";
constexpr char hotspot_staged[] = "/kuracfg/.kura-hotspot-boot-v1.tmp";

struct Record {
    char magic[4] = {'K', 'W', 'F', '1'};
    uint8_t ssid_len = 0, pass_len = 0;
    uint8_t ssid[32]{}, pass[64]{}, checksum[4]{};
    ~Record() { mbedtls_platform_zeroize(pass, sizeof(pass)); }
};
static_assert(sizeof(Record) == 106, "Wi-Fi record layout");

struct NodeRecord {
    char magic[4] = {'K', 'N', 'C', '1'};
    uint8_t hotspot_seed[16]{}, object_key[32]{}, checksum[4]{};
    ~NodeRecord() { mbedtls_platform_zeroize(this, sizeof(*this)); }
};
static_assert(sizeof(NodeRecord) == 56, "Node credential record layout");

struct HotspotRecord {
    char magic[4] = {'K', 'H', 'B', '1'};
    uint8_t checksum[4]{};
};

bool is_erased(const esp_partition_t &partition) {
    uint8_t buffer[512];
    if (partition.encrypted) return false;
    for (size_t offset = 0; offset < partition.size; offset += sizeof(buffer)) {
        size_t count = partition.size - offset;
        if (count > sizeof(buffer)) count = sizeof(buffer);
        if (esp_partition_read(&partition, offset, buffer, count) != ESP_OK) return false;
        for (size_t i=0; i<count; ++i) if (buffer[i] != 0xff) return false;
    }
    return true;
}

int mount(bool create) {
    static bool mounted;
    if (mounted) return 0;
    const auto *partition = esp_partition_find_first(ESP_PARTITION_TYPE_DATA,
                                                     ESP_PARTITION_SUBTYPE_DATA_SPIFFS, label);
    if (!partition) return ENODEV;
    esp_vfs_littlefs_conf_t config{};
    config.base_path = mountpoint;
    config.partition_label = label;
    esp_err_t err = esp_vfs_littlefs_register(&config);
    if (err == ESP_FAIL && is_erased(*partition)) {
        if (!create) return ENOENT;
        // Initialize a virgin partition only. An incompatible or damaged
        // volume keeps its original contents and returns an error.
        if (esp_littlefs_format(label) == ESP_OK) err = esp_vfs_littlefs_register(&config);
    }
    if (err != ESP_OK) return EIO;
    mounted = true;
    return 0;
}

template <typename T>
void checksum(T &record) {
    uint32_t crc = esp_crc32_le(0, reinterpret_cast<const uint8_t *>(&record),
                               offsetof(T, checksum));
    for (unsigned i=0; i<4; ++i) record.checksum[i] = crc >> (8*i);
}

bool valid(const Record &r) {
    if (memcmp(r.magic, "KWF1", 4) || !r.ssid_len || r.ssid_len > sizeof(r.ssid) ||
        r.pass_len < 8 || r.pass_len > sizeof(r.pass) ||
        memchr(r.ssid,0,r.ssid_len) || memchr(r.pass,0,r.pass_len)) return false;
    if (r.pass_len < 64) return true;
    for (uint8_t c : r.pass)
        if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')))
            return false;
    return true;
}

bool valid_object_key(const uint8_t (&key)[32]) {
    for (uint8_t byte : key) if (byte) return true;
    return false;
}

bool valid(const NodeRecord &r) {
    return !memcmp(r.magic, "KNC1", 4) && valid_object_key(r.object_key);
}

bool valid(const HotspotRecord &r) {
    return !memcmp(r.magic, "KHB1", 4);
}

template <typename T>
int read_record(const char *path, T &r) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return errno;
    const ssize_t count = read(fd, &r, sizeof(r));
    char extra;
    const bool exact = count == sizeof(r) && read(fd,&extra,1) == 0;
    if (close(fd) || !exact) return EIO;
    uint8_t saved[4];
    memcpy(saved, r.checksum, sizeof(saved));
    checksum(r);
    return valid(r) && !memcmp(saved,r.checksum,sizeof(saved)) ? 0 : EIO;
}

int remove_file(const char *path) {
    return unlink(path) && errno != ENOENT ? errno : 0;
}

template <typename T>
int write_record(const char *path, const char *temporary, T &r) {
    checksum(r);
    int err = remove_file(temporary);
    if (err) return err;
    int fd = open(temporary, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd < 0) return errno;
    if (write(fd, &r, sizeof(r)) != sizeof(r) || fsync(fd)) err = EIO;
    if (close(fd) && !err) err = errno;
    if (!err && rename(temporary, path)) err = errno;
    if (err) remove_file(temporary);
    return err;
}

// The service loop is the only caller. Persist the first identity before
// advertising it, and keep a damaged record available for recovery.
int load_node_record(NodeRecord &r, const uint8_t (*imported_key)[32]) {
    int err = mount(true);
    if (err) return err;
    err = read_record(node_profile, r);
    if (err != ENOENT) return !err && imported_key ? EEXIST : err;
    bootloader_random_enable();
    esp_fill_random(r.hotspot_seed, sizeof(r.hotspot_seed));
    if (imported_key) memcpy(r.object_key, *imported_key, sizeof(r.object_key));
    else do { esp_fill_random(r.object_key, sizeof(r.object_key)); } while (!valid_object_key(r.object_key));
    bootloader_random_disable();
    return write_record(node_profile, node_staged, r);
}
}

int wifi_settings_load(StationCredentials &station) {
    int err = mount(false);
    if (err) return err;
    Record r;
    err = read_record(profile, r);
    if (err) return err;
    station.ssid_len = r.ssid_len;
    station.pass_len = r.pass_len;
    memcpy(station.ssid, r.ssid, sizeof(r.ssid));
    memcpy(station.pass, r.pass, sizeof(r.pass));
    return 0;
}

int wifi_settings_save(const StationCredentials &station) {
    if (station.ssid_len > sizeof(station.ssid) || station.pass_len > sizeof(station.pass))
        return EINVAL;
    Record r;
    r.ssid_len = station.ssid_len;
    r.pass_len = station.pass_len;
    memcpy(r.ssid,station.ssid,r.ssid_len);
    memcpy(r.pass,station.pass,r.pass_len);
    if (!valid(r)) return EINVAL;
    int err = mount(true);
    if (err) return err;
    checksum(r);
    Record old;
    if (!read_record(profile, old) && !memcmp(&r,&old,sizeof(r))) return 0;
    return write_record(profile, staged, r);
}

int wifi_settings_forget() {
    int err = mount(false);
    if (err == ENOENT) return 0;
    if (err) return err;
    err = remove_file(staged);
    return err ? err : remove_file(profile);
}

int node_credentials_load(NodeCredentials &credentials) {
    NodeRecord r;
    int err = load_node_record(r, nullptr);
    if (err) return err;
    constexpr char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < sizeof(r.hotspot_seed); ++i) {
        credentials.hotspot_password[2*i] = hex[r.hotspot_seed[i] >> 4];
        credentials.hotspot_password[2*i+1] = hex[r.hotspot_seed[i] & 15];
    }
    credentials.hotspot_password[sizeof(credentials.hotspot_password)-1] = '\0';
    memcpy(credentials.object_key, r.object_key, sizeof(r.object_key));
    return 0;
}

int node_credentials_import(const uint8_t (&object_key)[32]) {
    if (!valid_object_key(object_key)) return EINVAL;
    NodeRecord r;
    return load_node_record(r, &object_key);
}

int hotspot_boot_enabled(bool &enabled) {
    enabled = false;
    int err = mount(false);
    HotspotRecord record;
    if (!err) err = read_record(hotspot_boot, record);
    if (err == ENOENT) return 0;
    enabled = !err;
    return err;
}

int hotspot_boot_set(bool enabled) {
    int err = mount(enabled);
    if (!enabled && err == ENOENT) return 0;
    if (err) return err;
    if (!enabled) return remove_file(hotspot_boot);
    HotspotRecord record;
    if (!read_record(hotspot_boot, record)) return 0;
    return write_record(hotspot_boot, hotspot_staged, record);
}

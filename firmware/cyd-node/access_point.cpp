#include "access_point.hpp"
#ifdef KURA_MONITOR
#include "network_ui.hpp"
#include <algorithm>
#endif
#include <esp_event.h>
#include <esp_netif.h>
#include <esp_wifi.h>
#include <freertos/event_groups.h>
#include <mbedtls/platform_util.h>
#include <errno.h>

namespace {
esp_netif_t *ap_interface, *station;
EventGroupHandle_t events;
wifi_mode_t running = WIFI_MODE_NULL;
bool stopping;
constexpr EventBits_t got_ip = BIT0, lost_link = BIT1, ap_ready = BIT2,
                      sta_stopped = BIT3, ap_stopped = BIT4;

void wifi_event(void *, esp_event_base_t base, int32_t id, void *data)
{
    if (base == IP_EVENT) {
        auto *ip = static_cast<ip_event_got_ip_t *>(data);
        if (ip->esp_netif == station) xEventGroupSetBits(events, got_ip);
        return;
    }
    switch (id) {
    case WIFI_EVENT_AP_START: xEventGroupSetBits(events, ap_ready); break;
    case WIFI_EVENT_AP_STOP: xEventGroupSetBits(events, ap_stopped); break;
    case WIFI_EVENT_STA_STOP: xEventGroupSetBits(events, sta_stopped); break;
    case WIFI_EVENT_STA_DISCONNECTED: xEventGroupSetBits(events, lost_link); break;
    default: break;
    }
}

int initialize()
{
    if (events) return 0;
    if (esp_netif_init() != ESP_OK) return EIO;
    esp_err_t err = esp_event_loop_create_default();
    if (err != ESP_OK && err != ESP_ERR_INVALID_STATE) return EIO;
    events = xEventGroupCreate();
    if (!events) return ENOMEM;
    ap_interface = esp_netif_create_default_wifi_ap();
    station = esp_netif_create_default_wifi_sta();
    if (ap_interface && station) {
        wifi_init_config_t init = WIFI_INIT_CONFIG_DEFAULT();
        init.nvs_enable = 0;
        if (esp_wifi_init(&init) == ESP_OK) {
            if (esp_event_handler_register(WIFI_EVENT, ESP_EVENT_ANY_ID, wifi_event, nullptr) == ESP_OK) {
                if (esp_event_handler_register(IP_EVENT, IP_EVENT_STA_GOT_IP, wifi_event, nullptr) == ESP_OK)
                    return 0;
                esp_event_handler_unregister(WIFI_EVENT, ESP_EVENT_ANY_ID, wifi_event);
            }
            esp_wifi_deinit();
        }
    }
    if (station) esp_netif_destroy_default_wifi(station);
    if (ap_interface) esp_netif_destroy_default_wifi(ap_interface);
    station = ap_interface = nullptr;
    vEventGroupDelete(events);
    events = nullptr;
    return EIO;
}

int start_radio(wifi_mode_t mode, wifi_config_t &config)
{
    int err = initialize();
    if (!err && running != WIFI_MODE_NULL) err = kura_wifi_stop();
    const wifi_interface_t iface = mode == WIFI_MODE_STA ? WIFI_IF_STA : WIFI_IF_AP;
    if (!err) {
        xEventGroupClearBits(events, got_ip | lost_link | ap_ready | sta_stopped | ap_stopped);
        if (esp_wifi_set_storage(WIFI_STORAGE_RAM) != ESP_OK ||
            esp_wifi_set_mode(mode) != ESP_OK || esp_wifi_set_config(iface, &config) != ESP_OK ||
            esp_wifi_start() != ESP_OK) err = EIO;
        else running = mode;
    }
    mbedtls_platform_zeroize(&config, sizeof(config));
    return err;
}
}

// Register each default netif once. Wait for STOP before clearing events for
// another session, so a late DISCONNECTED cannot reject the next association.
int kura_wifi_stop()
{
    if (running == WIFI_MODE_NULL) return 0;
    if (!stopping) {
        if (esp_wifi_stop() != ESP_OK) return EIO;
        stopping = true;
    }
    EventBits_t done = running == WIFI_MODE_STA ? sta_stopped : ap_stopped;
    if (!(xEventGroupWaitBits(events, done, pdFALSE, pdTRUE, pdMS_TO_TICKS(3000)) & done))
        return ETIMEDOUT;
    wifi_mode_t old = running;
    running = WIFI_MODE_NULL;
    stopping = false;
    if (old == WIFI_MODE_STA) {
        wifi_config_t empty{};
        if (esp_wifi_set_config(WIFI_IF_STA, &empty) != ESP_OK) return EIO;
    }
    return 0;
}

int kura_ap_start(const char *password, IPAddress &address)
{
    wifi_config_t config{};
    size_t n = strlen(password);
    if (n < 8 || n >= sizeof(config.ap.password)) return EINVAL;
    memcpy(config.ap.ssid, "Kura-CYD", 8);
    config.ap.ssid_len = 8;
    config.ap.channel = 1;
    config.ap.authmode = WIFI_AUTH_WPA2_PSK;
    // The FM-1 fetch stage and its installer associate separately. Keep room
    // for the installer if the first association has not been released yet.
    config.ap.max_connection = 4;
    config.ap.beacon_interval = 100;
    memcpy(config.ap.password, password, n);
    int err = start_radio(WIFI_MODE_AP, config);
    if (err) return err;
    esp_netif_ip_info_t info;
    if (!(xEventGroupWaitBits(events, ap_ready, pdTRUE, pdFALSE, pdMS_TO_TICKS(3000)) & ap_ready))
        err = ETIMEDOUT;
    else if (esp_netif_get_ip_info(ap_interface, &info) != ESP_OK || !info.ip.addr) err = EIO;
    if (!err && esp_wifi_set_inactive_time(WIFI_IF_AP, 30) != ESP_OK) err = EIO;
    if (err) { kura_wifi_stop(); return err; }
    address = IPAddress(info.ip.addr);
    return 0;
}

int kura_sta_start(const uint8_t *ssid, size_t ssid_n, const uint8_t *pass, size_t pass_n,
                   IPAddress &address, int &channel, int &rssi)
{
    wifi_config_t config{};
    if (!ssid_n || ssid_n > sizeof(config.sta.ssid) || pass_n < 8 ||
        pass_n > sizeof(config.sta.password) || memchr(ssid,0,ssid_n) || memchr(pass,0,pass_n))
        return EINVAL;
    if (pass_n == sizeof(config.sta.password)) {
        for (size_t i = 0; i < pass_n; ++i) {
            const uint8_t c = pass[i];
            if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')))
                return EINVAL;
        }
    }
    memcpy(config.sta.ssid, ssid, ssid_n);
    memcpy(config.sta.password, pass, pass_n);
    config.sta.threshold.authmode = WIFI_AUTH_WPA2_PSK;
    int err = start_radio(WIFI_MODE_STA, config);
    if (err) return err;
    if (esp_wifi_set_ps(WIFI_PS_NONE) != ESP_OK) err = EIO;
    // A router may reject the first association immediately after the previous
    // service stopped. Retry a disconnected station within one UI deadline.
    const uint32_t started = millis();
    for (unsigned attempt = 0; !err && attempt < 3; ++attempt) {
        if (attempt) delay(200 * attempt);
        const uint32_t elapsed = millis() - started;
        if (elapsed >= 20000) { err = ETIMEDOUT; break; }
        if (esp_wifi_connect() != ESP_OK) { err = EIO; break; }
        EventBits_t bits = xEventGroupWaitBits(events, got_ip | lost_link, pdTRUE, pdFALSE,
                                               pdMS_TO_TICKS(20000 - elapsed));
        if (!(bits & lost_link)) {
            if (!(bits & got_ip)) err = ETIMEDOUT;
            break;
        }
        if (attempt == 2) err = ENETUNREACH;
    }
    esp_netif_ip_info_t info;
    wifi_ap_record_t ap;
    if (!err && (esp_netif_get_ip_info(station, &info) != ESP_OK || !info.ip.addr ||
                 esp_wifi_sta_get_ap_info(&ap) != ESP_OK)) err = EIO;
    if (err) { kura_wifi_stop(); return err; }
    address = IPAddress(info.ip.addr);
    channel = ap.primary;
    rssi = ap.rssi;
    return 0;
}

bool kura_sta_disconnected()
{
    return running == WIFI_MODE_STA && (xEventGroupGetBits(events) & lost_link);
}

bool kura_sta_local_peer(uint32_t peer)
{
    esp_netif_ip_info_t info;
    if (!station || esp_netif_get_ip_info(station, &info) != ESP_OK || !info.netmask.addr) return false;
    const uint32_t host = peer & ~info.netmask.addr;
    return (peer & info.netmask.addr) == (info.ip.addr & info.netmask.addr) &&
           host && host != ~info.netmask.addr && peer != info.ip.addr;
}

#ifdef KURA_MONITOR
int kura_wifi_scan(KuraNetworks &out)
{
    out = {};
    if (running != WIFI_MODE_NULL && !stopping) return EBUSY;
    wifi_config_t station_config{};
    int err = start_radio(WIFI_MODE_STA,station_config);
    if (err) return err;

    wifi_scan_config_t scan{};
    uint16_t found = 0;
    if (esp_wifi_scan_start(&scan,true) != ESP_OK || esp_wifi_scan_get_ap_num(&found) != ESP_OK) err = EIO;
    if (!err && found) {
        // IDF 4.4 returns APs sorted by decreasing RSSI. Keep scratch bounded
        // even in dense environments; the UI also accepts manual SSIDs.
        uint16_t count = std::min<uint16_t>(found,32);
        auto *records = static_cast<wifi_ap_record_t *>(malloc(count * sizeof(wifi_ap_record_t)));
        if (!records) err = ENOMEM;
        else {
            if (esp_wifi_scan_get_ap_records(&count,records) != ESP_OK) err = EIO;
            for (unsigned i = 0; !err && i < count && out.count < 8; ++i) {
                const auto &ap = records[i];
                if (ap.authmode != WIFI_AUTH_WPA2_PSK && ap.authmode != WIFI_AUTH_WPA_WPA2_PSK &&
                    ap.authmode != WIFI_AUTH_WPA2_WPA3_PSK) continue;
                const char *name = reinterpret_cast<const char *>(ap.ssid);
                size_t len = strnlen(name,32);
                if (!len) continue;
                unsigned j = 0;
                while (j < out.count && strncmp(out.ssid[j],name,32)) ++j;
                if (j == out.count) {
                    memcpy(out.ssid[j],name,len);
                    out.ssid[j][len] = 0;
                    ++out.count;
                }
            }
            free(records);
        }
    }
    esp_wifi_clear_ap_list();
    int stopped = kura_wifi_stop();
    return err ? err : stopped;
}
#endif

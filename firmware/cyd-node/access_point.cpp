#include "access_point.hpp"
#include <esp_event.h>
#include <esp_netif.h>
#include <esp_wifi.h>
#include <freertos/event_groups.h>
#include <mbedtls/platform_util.h>
#include <errno.h>

static esp_netif_t *interface;
static bool initialized;

static int initialize()
{
    if (initialized) return 0;
    if (esp_netif_init() != ESP_OK) return EIO;
    esp_err_t err = esp_event_loop_create_default();
    if (err != ESP_OK && err != ESP_ERR_INVALID_STATE) return EIO;
    interface = esp_netif_create_default_wifi_ap();
    if (!interface) return ENOMEM;
    wifi_init_config_t init = WIFI_INIT_CONFIG_DEFAULT();
    init.nvs_enable = 0;
    err = esp_wifi_init(&init);
    if (err != ESP_OK) {
        esp_netif_destroy_default_wifi(interface);
        interface = nullptr;
        return EIO;
    }
    initialized = true;
    return 0;
}

int kura_ap_start(const char *password, IPAddress &address)
{
    int err = initialize();
    if (err) return err;
    wifi_config_t config = {};
    memcpy(config.ap.ssid, "Kura-CYD", 8);
    config.ap.ssid_len = 8;
    config.ap.channel = 1;
    config.ap.authmode = WIFI_AUTH_WPA2_PSK;
    config.ap.max_connection = 1;
    config.ap.beacon_interval = 100;
    size_t n = strlen(password);
    if (n < 8 || n >= sizeof(config.ap.password)) return EINVAL;
    memcpy(config.ap.password, password, n);
    if (esp_wifi_set_storage(WIFI_STORAGE_RAM) != ESP_OK ||
        esp_wifi_set_mode(WIFI_MODE_AP) != ESP_OK ||
        esp_wifi_set_config(WIFI_IF_AP, &config) != ESP_OK ||
        esp_wifi_start() != ESP_OK) return EIO;
    esp_netif_ip_info_t info;
    if (esp_netif_get_ip_info(interface, &info) != ESP_OK) {
        esp_wifi_stop();
        return EIO;
    }
    address = IPAddress(info.ip.addr);
    return 0;
}

int kura_ap_stop()
{
    // Retain the initialized driver/netif. The event loop may still be
    // delivering AP_STOP. A subsequent session reuses them after radio stop.
    return esp_wifi_stop() == ESP_OK ? 0 : EIO;
}


static EventGroupHandle_t station_events;
static esp_netif_t *station;
static constexpr EventBits_t got_ip = BIT0, lost_link = BIT1;

static void station_event(void *, esp_event_base_t base, int32_t, void *)
{
    xEventGroupSetBits(station_events, base == IP_EVENT ? got_ip : lost_link);
}

static int station_init()
{
    int err = initialize();
    if (err || station) return err;
    station_events = xEventGroupCreate();
    if (!station_events) return ENOMEM;
    station = esp_netif_create_default_wifi_sta();
    if (!station) { vEventGroupDelete(station_events); return ENOMEM; }
    if (esp_event_handler_register(IP_EVENT, IP_EVENT_STA_GOT_IP, station_event, nullptr) == ESP_OK) {
        if (esp_event_handler_register(WIFI_EVENT, WIFI_EVENT_STA_DISCONNECTED, station_event, nullptr) == ESP_OK)
            return 0;
        esp_event_handler_unregister(IP_EVENT, IP_EVENT_STA_GOT_IP, station_event);
    }
    esp_netif_destroy_default_wifi(station);
    station = nullptr;
    vEventGroupDelete(station_events);
    return EIO;
}

int kura_sta_stop()
{
    esp_err_t stopped = esp_wifi_stop();
    wifi_config_t empty = {};
    esp_err_t cleared = esp_wifi_set_config(WIFI_IF_STA, &empty);
    return stopped == ESP_OK && cleared == ESP_OK ? 0 : EIO;
}

int kura_sta_start(const uint8_t *ssid, size_t ssid_n, const uint8_t *pass, size_t pass_n,
                   IPAddress &address, int &channel, int &rssi)
{
    wifi_config_t config = {};
    if (!ssid_n || ssid_n > sizeof(config.sta.ssid) || pass_n < 8 ||
        pass_n > sizeof(config.sta.password)) return EINVAL;
    int err = station_init();
    if (err) return err;
    memcpy(config.sta.ssid, ssid, ssid_n);
    memcpy(config.sta.password, pass, pass_n);
    config.sta.threshold.authmode = WIFI_AUTH_WPA2_PSK;
    xEventGroupClearBits(station_events, got_ip | lost_link);
    bool configured = esp_wifi_set_storage(WIFI_STORAGE_RAM) == ESP_OK &&
                      esp_wifi_set_mode(WIFI_MODE_STA) == ESP_OK &&
                      esp_wifi_set_config(WIFI_IF_STA, &config) == ESP_OK;
    mbedtls_platform_zeroize(&config, sizeof(config));
    if (!configured || esp_wifi_start() != ESP_OK ||
        esp_wifi_set_ps(WIFI_PS_NONE) != ESP_OK || esp_wifi_connect() != ESP_OK) err = EIO;
    if (!err) {
        EventBits_t bits = xEventGroupWaitBits(station_events, got_ip | lost_link, pdTRUE, pdFALSE,
                                               pdMS_TO_TICKS(20000));
        if (bits & lost_link) err = ENETUNREACH;
        else if (!(bits & got_ip)) err = ETIMEDOUT;
    }
    esp_netif_ip_info_t info;
    wifi_ap_record_t ap;
    if (!err && (esp_netif_get_ip_info(station, &info) != ESP_OK || !info.ip.addr ||
                 esp_wifi_sta_get_ap_info(&ap) != ESP_OK)) err = EIO;
    if (err) { kura_sta_stop(); return err; }
    address = IPAddress(info.ip.addr);
    channel = ap.primary;
    rssi = ap.rssi;
    return 0;
}

bool kura_sta_local_peer(uint32_t peer)
{
    esp_netif_ip_info_t info;
    if (!station || esp_netif_get_ip_info(station, &info) != ESP_OK || !info.netmask.addr) return false;
    const uint32_t host = peer & ~info.netmask.addr;
    return (peer & info.netmask.addr) == (info.ip.addr & info.netmask.addr) &&
           host && host != ~info.netmask.addr && peer != info.ip.addr;
}

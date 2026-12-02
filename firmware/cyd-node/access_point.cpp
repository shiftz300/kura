#include "access_point.hpp"
#include <esp_event.h>
#include <esp_netif.h>
#include <esp_wifi.h>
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

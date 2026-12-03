#pragma once
#include <stddef.h>
#include <stdint.h>
#include <mbedtls/platform_util.h>

struct StationCredentials {
    uint8_t ssid[32]{}, pass[64]{};
    size_t ssid_len = 0, pass_len = 0;
    ~StationCredentials() { mbedtls_platform_zeroize(pass, sizeof(pass)); }
};

int wifi_settings_load(StationCredentials &station);
int wifi_settings_save(const StationCredentials &station);
int wifi_settings_forget();

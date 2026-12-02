#pragma once
#include <Arduino.h>
#include <IPAddress.h>

int kura_ap_start(const char *password, IPAddress &address);
int kura_wifi_stop();

int kura_sta_start(const uint8_t *ssid, size_t ssid_n, const uint8_t *pass, size_t pass_n,
                   IPAddress &address, int &channel, int &rssi);
bool kura_sta_disconnected();
bool kura_sta_local_peer(uint32_t peer);

struct KuraNetworks;
int kura_wifi_scan(KuraNetworks &out);

#pragma once
#include <Arduino.h>
#include <IPAddress.h>

int kura_ap_start(const char *password, IPAddress &address);
int kura_ap_stop();

int kura_sta_start(const uint8_t *ssid, size_t ssid_n, const uint8_t *pass, size_t pass_n,
                   IPAddress &address, int &channel, int &rssi);
int kura_sta_stop();
bool kura_sta_local_peer(uint32_t peer);

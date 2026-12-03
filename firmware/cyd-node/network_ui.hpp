#pragma once
#include <stddef.h>
#include <stdint.h>

struct KuraNetworks {
    char ssid[8][33];
    uint8_t count;
};
enum class KuraAction : uint8_t { Scan, Join, Hotspot, Stop, Reconnect, Forget };
enum class KuraPhase : uint8_t { Idle, Scanning, Joining, StartingAp, Online, Failed };
struct KuraRequest {
    KuraAction action;
    char ssid[33], password[65];
    bool remember;
};
struct KuraWifiState {
    uint32_t revision, ip;
    uint16_t port;
    KuraPhase phase;
    bool station;
    int error;
    KuraNetworks networks;
    char ssid[33], ap_password[33], object_key[65];
    char saved_ssid[33];
    int save_error;
};

// Display task posts one action and polls the revision once per frame. Only
// the service task touches the radio, the UDP socket and the mounted volume.
bool kura_ui_submit(KuraAction action, const char *ssid = nullptr, const char *password = nullptr,
                    bool remember = false);
bool kura_ui_snapshot(KuraWifiState &last);
bool kura_ui_receive(KuraRequest &request);
void kura_ui_scanned(const KuraNetworks &networks);
void kura_ui_failed(int error);
void kura_ui_online(bool station, const uint8_t *ssid, size_t ssid_len, const char *ap_password,
                    const uint8_t *object_key, uint32_t ip, uint16_t port);
void kura_ui_idle();
void kura_ui_saved(const uint8_t *ssid, size_t len, int error = 0);

#include "network_ui.hpp"
#include <freertos/FreeRTOS.h>
#include <mbedtls/platform_util.h>
#include <string.h>

namespace {
portMUX_TYPE lock = portMUX_INITIALIZER_UNLOCKED;
KuraWifiState state{1};
KuraRequest pending{};
bool has_request;
uint32_t request_revision;

void clear_session() {
    state.ip = state.port = 0;
    state.station = false;
    state.save_error = 0;
    state.ssid[0] = 0;
    mbedtls_platform_zeroize(state.ap_password, sizeof(state.ap_password));
    mbedtls_platform_zeroize(state.object_key, sizeof(state.object_key));
}
}

bool kura_ui_submit(KuraAction action, const char *ssid, const char *password, bool remember) {
    size_t name = ssid ? strlen(ssid) : 0, pass = password ? strlen(password) : 0;
    if (action == KuraAction::Join && (!name || name > 32 || pass < 8 || pass > 64)) return false;
    portENTER_CRITICAL(&lock);
    bool idle = state.phase == KuraPhase::Idle || state.phase == KuraPhase::Failed;
    bool accepted = !has_request && (action == KuraAction::Stop ? state.phase == KuraPhase::Online : idle);
    if (accepted) {
        pending.action = action;
        if (action == KuraAction::Join) {
            memcpy(pending.ssid, ssid, name + 1);
            memcpy(pending.password, password, pass + 1);
            pending.remember = remember;
        }
        request_revision = state.revision;
        has_request = true;
    }
    portEXIT_CRITICAL(&lock);
    return accepted;
}

bool kura_ui_receive(KuraRequest &request) {
    portENTER_CRITICAL(&lock);
    bool ready = has_request && request_revision == state.revision;
    if (has_request && !ready) {
        mbedtls_platform_zeroize(&pending, sizeof(pending));
        has_request = false;
    }
    if (ready) {
        request = pending;
        mbedtls_platform_zeroize(&pending, sizeof(pending));
        has_request = false;
        // Set the phase before releasing the mailbox so a second touch cannot
        // enqueue a second connection while the first is starting.
        if (request.action != KuraAction::Stop && state.phase != KuraPhase::Online) {
            state.phase = (request.action == KuraAction::Join || request.action == KuraAction::Reconnect) ? KuraPhase::Joining :
                request.action == KuraAction::Hotspot ? KuraPhase::StartingAp : KuraPhase::Scanning;
            state.error = 0;
            ++state.revision;
        }
    }
    portEXIT_CRITICAL(&lock);
    return ready;
}

bool kura_ui_snapshot(KuraWifiState &last) {
    portENTER_CRITICAL(&lock);
    bool changed = last.revision != state.revision;
    if (changed) last = state;
    portEXIT_CRITICAL(&lock);
    return changed;
}

void kura_ui_scanned(const KuraNetworks &networks) {
    portENTER_CRITICAL(&lock);
    state.networks = networks;
    state.phase = KuraPhase::Idle;
    state.error = 0;
    ++state.revision;
    portEXIT_CRITICAL(&lock);
}

void kura_ui_idle() {
    portENTER_CRITICAL(&lock);
    clear_session();
    state.error = 0;
    state.phase = KuraPhase::Idle;
    ++state.revision;
    portEXIT_CRITICAL(&lock);
}

void kura_ui_saved(const uint8_t *ssid, size_t len, int error) {
    portENTER_CRITICAL(&lock);
    if (!error) {
        if (len) memcpy(state.saved_ssid, ssid, len);
        state.saved_ssid[len] = 0;
    }
    state.save_error = error;
    ++state.revision;
    portEXIT_CRITICAL(&lock);
}

void kura_ui_failed(int error) {
    portENTER_CRITICAL(&lock);
    clear_session();
    state.phase = KuraPhase::Failed;
    state.error = error;
    ++state.revision;
    portEXIT_CRITICAL(&lock);
}

void kura_ui_online(bool station, const uint8_t *ssid, size_t ssid_len, const char *ap_password,
                    const uint8_t *object_key, uint32_t ip, uint16_t port) {
    static constexpr char hex[] = "0123456789abcdef";
    portENTER_CRITICAL(&lock);
    clear_session();
    state.station = station;
    if (!station) strcpy(state.ssid, "Kura-CYD");
    else if (ssid) {
        size_t size = ssid_len < sizeof(state.ssid)-1 ? ssid_len : sizeof(state.ssid)-1;
        memcpy(state.ssid, ssid, size);
        state.ssid[size] = 0;
    }
    if (ap_password) memcpy(state.ap_password, ap_password, strnlen(ap_password, sizeof(state.ap_password)-1));
    if (object_key) for (size_t i=0; i<32; ++i) {
        state.object_key[2*i] = hex[object_key[i] >> 4];
        state.object_key[2*i+1] = hex[object_key[i] & 15];
    }
    state.ip = ip;
    state.port = port;
    state.phase = KuraPhase::Online;
    state.error = 0;
    ++state.revision;
    portEXIT_CRITICAL(&lock);
}

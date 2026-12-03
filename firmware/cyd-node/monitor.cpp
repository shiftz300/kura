#include "monitor.hpp"
#include "dashboard.hpp"
#include <Arduino.h>
#include <algorithm>
#include <esp_heap_caps.h>
#include <esp_timer.h>

namespace {
enum class Mode { Off, Stats, Screen };
Mode mode;
bool available;
TrafficMeter meter;
kura_resource file;
char file_name[33];
IoLog io_log;
DisplayState state{};
uint32_t free_heap() { return heap_caps_get_free_size(MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT); }
void publish() {
    state.sample = meter.snapshot(esp_timer_get_time());
    memcpy(state.logs, io_log.entries, sizeof(state.logs));
    state.log_revision = io_log.revision;
    dashboard_publish(state);
}
int counted_read(void *, uint64_t off, void *dst, size_t n, size_t *done) {
    *done = 0;
    int err = file.read(file.context, off, dst, n, done);
    if (mode != Mode::Off) meter.sd_bytes += *done;
    if (!err && *done) monitor_log(IoOperation::Read, file_name);
    return err;
}
const char *name() {
    return mode == Mode::Screen ? "screen" : mode == Mode::Stats ? "stats" : "off";
}
}

kura_resource monitor_file(kura_resource source, const char *path) {
    file = source;
    const char *slash = path ? strrchr(path, '/') : nullptr;
    display_name(file_name, slash ? slash + 1 : path ? path : "");
    return {nullptr, file.extent, counted_read, nullptr, nullptr};
}
kura_udp_counts *monitor_udp() { return mode == Mode::Off ? nullptr : &meter.udp; }

int monitor_mode(const char *value) {
    if (!strcmp(value, "screen") && !available) return ENODEV;
    if (!strcmp(value, "screen")) mode = Mode::Screen;
    else if (!strcmp(value, "stats")) mode = Mode::Stats;
    else if (!strcmp(value, "off")) mode = Mode::Off;
    else return EINVAL;
    state.epoch = esp_timer_get_time();
    meter.reset(state.epoch);
    state.min_heap = free_heap();
    state.enabled = mode == Mode::Screen;
    publish();
    return 0;
}
void monitor_begin() {
    available = dashboard_begin();
    monitor_mode(available ? "screen" : "stats");
}
void monitor_tick() {
    if (mode == Mode::Off || !meter.sample(esp_timer_get_time())) return;
    state.min_heap = std::min(state.min_heap, free_heap());
    if (state.enabled) publish();
}
void monitor_report() {
    const NodeSample s = meter.snapshot(esp_timer_get_time());
    FrameStats f = dashboard_stats();
    if (f.epoch != state.epoch) f = {};
    Serial.printf("NODE {\"v\":1,\"epoch_us\":%llu,\"view\":\"%s\",\"mounted\":%u,\"online\":%u,\"mode\":\"%s\",\"time_us\":%llu,\"rates_at_us\":%llu,"
        "\"tx_bytes\":%llu,\"rx_bytes\":%llu,\"sd_bytes\":%llu,\"tx_packets\":%llu,\"rx_packets\":%llu,"
        "\"sd_write_bytes\":%llu,\"sd_write_Bps\":%u,\"send_errors\":%llu,\"tx_Bps\":%u,\"rx_Bps\":%u,\"sd_Bps\":%u,\"frames\":%llu,"
        "\"missed\":%llu,\"frame_p99_le_ms\":%u,\"gap_max_us\":%u,\"render_max_us\":%u,\"min_heap\":%u,\"touches\":%u,\"service_core\":%d,\"display_core\":%d}\n",
        state.epoch,f.page ? f.page : "live",state.mounted,state.online,name(),s.time_us,s.rates_at_us,s.udp.tx_bytes,s.udp.rx_bytes,s.sd_bytes,s.udp.tx_packets,
        s.udp.rx_packets,s.sd_write_bytes,s.sd_write_bps,s.udp.send_errors,s.tx_bps,s.rx_bps,s.sd_bps,f.frames,f.missed,f.p99_ms,f.gap_max_us,f.render_max_us,state.min_heap,f.taps,xPortGetCoreID(),available ? 0 : -1);
}
void monitor_status(bool mounted, bool online, uint32_t ip, uint16_t port) {
    state.mounted = mounted;
    state.online = online;
    state.ip = ip;
    state.port = port;
    publish();
}
int monitor_view(const char *view) {
    if (!available) return ENODEV;
    if (!strcmp(view, "live")) state.view = DashboardView::Live;
    else if (!strcmp(view, "details")) state.view = DashboardView::Details;
    else if (!strcmp(view, "files")) state.view = DashboardView::Files;
    else return EINVAL;
    ++state.view_command;
    publish();
    return 0;
}

void monitor_storage_io(uint64_t read, uint64_t written) {
    if (mode != Mode::Off) {
        meter.sd_bytes += read;
        meter.sd_write_bytes += written;
    }
}

void monitor_log(IoOperation operation, const char *name) {
    if (mode != Mode::Off && operation != IoOperation::None)
        io_log.record(operation, name, esp_timer_get_time());
}

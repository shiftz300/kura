#include "dashboard.hpp"
#include "flow_plot.hpp"
#include "network_view.hpp"
#include "touch_input.hpp"
#include <Arduino.h>
#include <TFT_eSPI.h>
#include <algorithm>
#include <esp_timer.h>

namespace {
constexpr uint32_t period_us = 33333;
FlowPlot plot;
constexpr uint16_t background = TFT_BLACK, rail = 0x18c3, grid = 0x39c7, muted = 0xad76;
constexpr uint16_t colors[] = {0xfda6, 0xbdf7, 0x6e12, 0x8c7f};
constexpr unsigned backlight = 21;
QueueHandle_t inbox, test_taps;
portMUX_TYPE stats_lock = portMUX_INITIALIZER_UNLOCKED;
FrameStats report;
// All state below, including the HSPI peripheral, belongs to the LCD task.
TFT_eSPI panel;
NetworkMenu menu;
NetworkView<TFT_eSPI> network_view(panel);
KuraWifiState wifi{};
TouchPoint contact{};

TFT_eSprite small_number(&panel);
constexpr uint16_t wire_color(uint16_t c) { return (c << 8) | (c >> 8); }
constexpr uint16_t wire_colors[] = {wire_color(colors[0]), wire_color(colors[1]), wire_color(colors[2]), wire_color(colors[3])};
DisplayState state{};
FrameStats stats{};
uint32_t gap_bins[256], smooth[4], edge_ms;
uint64_t last_plot;
uint64_t deadline, last_frame;
bool details, labels_dirty, pressed, stable;
char endpoint[28];
uint32_t shown[4];
uint64_t shown_sd;
uint32_t shown_heap;

void text(const char *label, int x, int y, int font, uint16_t ink) {
    panel.setTextColor(ink, background);
    panel.drawString(label, x, y, font);
}
void right(const char *label, int x, int y, int font, uint16_t ink) {
    panel.setTextColor(ink, background);
    panel.drawRightString(label, x, y, font);
}
void footer(const char *action) {
    panel.fillRect(0, 208, 320, 32, rail);
    panel.setTextColor(TFT_WHITE, rail);
    panel.drawString(action, 12, 216, 2);
    panel.setTextColor(muted, rail);
    panel.drawFastVLine(159, 214, 19, grid);
    panel.setTextColor(TFT_WHITE, rail);
    panel.drawString("Network", 174, 216, 2);
    panel.drawLine(297, 218, 303, 224, muted);
    panel.drawLine(303, 224, 297, 230, muted);
}

void title() {
    panel.fillScreen(background);
    plot.invalidate();
    panel.setTextSize(1);
    panel.fillRect(0, 0, 320, 28, rail);
    panel.setTextColor(TFT_WHITE, rail);
    panel.drawString("KURA", 12, 3, 2);
    panel.setTextColor(muted, rail);
    panel.drawString(details ? "/  NODE" : "/  TRAFFIC", 64, 8, 1);
    const char *status = state.online ? "SERVING" : state.mounted ? "CARD READY" : "NO CARD";
    panel.drawRightString(status, 307, 8, 1);
    if (details) {
        text("STORAGE", 12, 40, 1, muted);
        text("microSD", 11, 51, 4, TFT_WHITE);
        right(state.mounted ? "Mounted" : "Unavailable", 307, 59, 2,
              state.mounted ? colors[2] : colors[0]);
        panel.drawFastHLine(12, 87, 296, grid);
        text("UDP ENDPOINT", 12, 100, 1, muted);
        right(state.online ? endpoint : "Idle", 307, 94, 2, TFT_WHITE);
        text("CARD READ", 12, 139, 1, muted);
        text("MIN FREE RAM", 12, 174, 1, muted);
        footer("Live traffic");
    } else {
        text("NETWORK", 12, 36, 1, muted);
        text("RX", 71, 36, 1, colors[1]);
        text("TX", 194, 36, 1, colors[0]);
        right("0 - 512 KiB/s", 307, 105, 1, muted);
        text("STORAGE", 12, 123, 1, muted);
        text("READ", 71, 123, 1, colors[2]);
        text("WRITE", 194, 123, 1, colors[3]);
        text("-10 s", 12, 196, 1, muted);
        right("0 - 2 MiB/s   Now", 307, 196, 1, muted);
        footer("Node details");
    }
    std::fill_n(shown, 4, UINT32_MAX);
    shown_sd = UINT64_MAX;
    shown_heap = UINT32_MAX;
    labels_dirty = true;
}

// Erase and typeset offscreen. Every label reaches the panel in one opaque transfer.
void number_at(TFT_eSprite &tile, int x, int y, int font, const char *value) {
    tile.fillSprite(0);
    tile.setTextColor(TFT_WHITE, TFT_BLACK);
    tile.drawRightString(value, tile.width(), 0, font);
    tile.pushSprite(x, y);
}

void draw(const NodeSample &s, uint64_t now) {
    const uint32_t values[] = {s.tx_bps, s.rx_bps, s.sd_bps, s.sd_write_bps};
    char number[24];
    if (details) {
        if (labels_dirty && s.sd_bytes/1024 != shown_sd) {
            shown_sd = s.sd_bytes/1024;
            if (shown_sd < 1024*1024)
                snprintf(number, sizeof(number), "%llu KiB", (unsigned long long)shown_sd);
            else
                snprintf(number, sizeof(number), "%llu GiB", (unsigned long long)(shown_sd >> 20));
            number_at(small_number, 220, 133, 2, number);
        }
        if (labels_dirty && state.min_heap/1024 != shown_heap) {
            shown_heap = state.min_heap/1024;
            snprintf(number, sizeof(number), "%u KiB", shown_heap);
            number_at(small_number, 220, 168, 2, number);
        }
        labels_dirty = false;
        return;
    }
    if (labels_dirty) {
        for (unsigned k=0; k<4; ++k) {
            const uint32_t v = values[k]/1024;
            if (shown[k] == v) continue;
            shown[k] = v;
            snprintf(number, sizeof(number), "%u KiB/s", v);
            const int x = (k==1 || k==2) ? 101 : 225;
            const int y = k<2 ? 31 : 118;
            number_at(small_number, x, y, 2, number);
        }
        labels_dirty = false;
    }
    FlowPlot::Point newest;
    for (unsigned k=0; k<4; ++k) {
        smooth[k] = ((uint64_t)smooth[k]*3 + values[k]) / 4;
        constexpr int band=FlowPlot::height/2;
        const unsigned scale=k<2 ? 512u*1024 : 2u*1024*1024;
        newest[k]=(k<2 ? 0 : band) + band-1 - std::min<uint64_t>(band-1, uint64_t(smooth[k])*(band-1)/scale);
    }
    // The phase is tied to the clock. Late then early wakeups cannot add
    // an extra column or a false missing-data stripe.
    const uint64_t tick = now/period_us;
    if (last_plot == tick) return;
    const unsigned steps = last_plot ? std::min<uint64_t>(FlowPlot::width+1, tick-last_plot) : 1;
    last_plot = tick;
    panel.startWrite();
    plot.advance(newest, steps, wire_colors, [](int x, int y, int w, int h, uint16_t *rgb) {
        panel.pushImage(12+x, 53+y+(y>=FlowPlot::height/2 ? 40 : 0), w, h, rgb);
    }, wire_color(0x2124), steps <= 4 && now >= s.rates_at_us && now-s.rates_at_us < 500000);
    panel.endWrite();
}

void accept(const DisplayState &next) {
    const bool epoch = next.epoch != state.epoch;
    const bool command = next.view_command != state.view_command;
    const bool redraw = epoch || command || next.online != state.online ||
        next.mounted != state.mounted || next.ip != state.ip || next.port != state.port;
    state = next;
    if (command) { details = state.details; menu.close(); }
    if (!state.enabled) menu.close();
    if (epoch) {
        stats = {};
        stats.epoch = state.epoch;
        last_frame = last_plot = 0;
        plot.clear();
        deadline = esp_timer_get_time();
        std::fill_n(gap_bins, 256, 0);
        std::fill_n(smooth, 4, 0);
        digitalWrite(backlight, state.enabled ? HIGH : LOW);
    }
    if (redraw && state.enabled) {
        IPAddress ip(state.ip);
        snprintf(endpoint, sizeof(endpoint), "%u.%u.%u.%u:%u", ip[0],ip[1],ip[2],ip[3],state.port);
        if (menu.page==NetworkMenu::Page::Closed) title();
        else network_view.render(menu,wifi);
    }
    labels_dirty = true;
}
void publish_stats() {
    stats.details = menu.page==NetworkMenu::Page::Closed && details;
    stats.page = menu.page!=NetworkMenu::Page::Closed ? menu.name() : details ? "details" : "live";
    portENTER_CRITICAL(&stats_lock);
    report = stats;
    portEXIT_CRITICAL(&stats_lock);
}
void activate(int x,int y) {
    ++stats.taps;
    if (menu.page == NetworkMenu::Page::Closed) {
        if (y<208) return;
        if (x<160) { details=!details; title(); }
        else { menu.enter(wifi); network_view.render(menu,wifi); }
        return;
    }
    const auto previous=menu.page;
    const auto paint=menu.tap(x,y,wifi);
    if (paint==NetworkMenu::Paint::All) {
        if (menu.page==NetworkMenu::Page::Closed) title();
        else network_view.render(menu,wifi);
    } else if (paint==NetworkMenu::Paint::Field) network_view.field(menu);
    if (menu.page==previous && paint!=NetworkMenu::Paint::None &&
        (menu.page==NetworkMenu::Page::Password || menu.page==NetworkMenu::Page::Ssid))
        network_view.pressed_key(x,y,millis());
}
void touch(uint32_t ms) {
    TouchPoint injected{};
    if (xQueueReceive(test_taps,&injected,0)) activate(injected.x,injected.y);
    TouchPoint position{};
    bool down = touch_read(position);
    if (down) contact=position;
    if (down != pressed) { pressed=down; edge_ms=ms; }
    if (down!=stable && ms-edge_ms>=25) {
        stable=down;
        if (down) activate(contact.x,contact.y);
    }
}
void run(void *) {
    pinMode(backlight, OUTPUT);
    touch_begin();
    panel.init();
    panel.setRotation(1);
    panel.setSwapBytes(false);
    small_number.setBitmapColor(TFT_WHITE,TFT_BLACK);
    for (;;) {
        DisplayState next;
        uint64_t now = esp_timer_get_time();
        TickType_t wait = state.enabled ? (deadline > now ?
            pdMS_TO_TICKS((deadline-now+999)/1000) : 0) : portMAX_DELAY;
        if (xQueueReceive(inbox, &next, wait)) {
            accept(next);
            publish_stats();
        }
        now = esp_timer_get_time();
        if (!state.enabled || now < deadline) continue;
        const uint64_t skipped = (now-deadline)/period_us;
        deadline += (1+skipped)*period_us;
        stats.missed += skipped;
        if (last_frame) {
            uint32_t gap = std::min<uint64_t>(UINT32_MAX, now-last_frame);
            ++gap_bins[std::min<uint32_t>(255, (gap-1)/1000)];
            stats.gap_max_us = std::max(stats.gap_max_us, gap);
        }
        last_frame = now;
        if (kura_ui_snapshot(wifi) && menu.changed(wifi)==NetworkMenu::Paint::All)
            network_view.render(menu,wifi);
        const uint32_t ms=millis();
        touch(ms);
        if (menu.page==NetworkMenu::Page::Closed) draw(state.sample,now);
        else network_view.animate(menu.page,millis());
        ++stats.frames;
        stats.render_max_us = std::max(stats.render_max_us, (uint32_t)(esp_timer_get_time()-now));
        uint64_t count = 0, rank = stats.frames-1-(stats.frames-1)/100;
        unsigned p99=0;
        while (p99<256 && count<rank) count += gap_bins[p99++];
        stats.p99_ms = p99 == 256 ? (stats.gap_max_us+999)/1000 : p99;
        publish_stats();
    }
}
}

bool dashboard_begin() {
    inbox = xQueueCreate(1, sizeof(DisplayState));
    if (!inbox) return false;
    test_taps=xQueueCreate(4,sizeof(TouchPoint));
    if (!test_taps) { vQueueDelete(inbox); inbox=nullptr; return false; }
    // Shared fixed-width value tile. Allocation happens once.
    small_number.setColorDepth(1);
    bool tiles = small_number.createSprite(80,16);
    // Arduino runs the storage/service task on core 1. Radio tasks on core 0
    // can preempt this priority-1 display task, including during SPI transfers.
    if (tiles && xTaskCreatePinnedToCore(run,"kura-lcd",4096,nullptr,1,nullptr,0) == pdPASS) return true;
    vQueueDelete(test_taps); test_taps=nullptr;
    small_number.deleteSprite();
    vQueueDelete(inbox);
    inbox = nullptr;
    return false;
}
void dashboard_publish(const DisplayState &state) {
    if (inbox) xQueueOverwrite(inbox, &state);
}
FrameStats dashboard_stats() {
    portENTER_CRITICAL(&stats_lock);
    FrameStats copy = report;
    portEXIT_CRITICAL(&stats_lock);
    return copy;
}

bool dashboard_tap(unsigned x,unsigned y) {
    if (!test_taps || x>=320 || y>=240) return false;
    const TouchPoint p{(int16_t)x,(int16_t)y};
    return xQueueSend(test_taps,&p,0)==pdTRUE;
}

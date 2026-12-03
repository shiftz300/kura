#include "dashboard.hpp"
#include "file_tree.hpp"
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
DrawnScreen drawn;
// All state below, including the HSPI peripheral, belongs to the LCD task.
TFT_eSPI panel;
NetworkMenu menu;
NetworkView<TFT_eSPI> network_view(panel);
KuraWifiState wifi{};
TouchPoint contact{};

TFT_eSprite small_number(&panel), file_strip(&panel);
constexpr uint16_t wire_color(uint16_t c) { return (c << 8) | (c >> 8); }
constexpr uint16_t wire_colors[] = {wire_color(colors[0]), wire_color(colors[1]), wire_color(colors[2]), wire_color(colors[3])};
DisplayState state{};
FrameStats stats{};
uint32_t gap_bins[256], smooth[4], edge_ms;
uint64_t last_plot;
uint64_t deadline, last_frame;
bool details, files, files_waiting, files_revealing, labels_dirty, pressed, stable;
FilePage current_files{}, incoming_files{};
FileAction file_action;
uint32_t file_request_ms, file_reveal_ms;
int file_revealed, file_indicator = -1;
uint32_t shown_log_revision;
constexpr int screen_width = 320, content_x = 12, content_w = 296, header_center = 15;
constexpr int footer_top = 216, footer_height = 24;
constexpr int network_row = 38, network_plot = 48, network_scale = 85;
constexpr int storage_row = 100, storage_plot = 110, storage_scale = 149;
constexpr int number_height = 18;
constexpr int log_top = 160, log_height = 42;
constexpr int file_top = 56, file_row_height = 24, file_height = FilePage::rows * file_row_height;
constexpr uint32_t file_reveal_duration = 130;
enum : uint8_t { file_bg, file_ink, file_muted, file_grid, file_accent, file_selected };
static_assert(network_plot + FlowPlot::group_height <= network_scale - 4);
static_assert(network_scale + 4 <= storage_row - number_height / 2);
static_assert(storage_plot + FlowPlot::group_height <= storage_scale - 4);
static_assert(log_top + log_height <= footer_top && file_top + file_height <= footer_top);
char endpoint[28];
uint32_t shown[4];
uint64_t shown_sd;
uint32_t shown_heap;

void text(const char *label, int x, int y, int font, uint16_t ink,
          uint8_t datum = ML_DATUM, uint16_t paper = background) {
    panel.setTextColor(ink, paper);
    panel.setTextDatum(datum);
    panel.drawString(label, x, y, font);
    panel.setTextDatum(TL_DATUM);
}
void footer_labels(const char *left, const char *middle, const char *right) {
    file_strip.fillSprite(file_selected);
    file_strip.setTextDatum(MC_DATUM);
    file_strip.setTextColor(file_ink, file_selected);
    const char *labels[] = {left, middle, right};
    const int centers[] = {53, 160, 267};
    for (int x : {106, 213}) file_strip.drawFastVLine(x, 5, 14, file_grid);
    for (unsigned i = 0; i < 3; ++i) {
        if (!labels[i]) continue;
        file_strip.drawString(labels[i], centers[i], footer_height / 2 + 1, 2);
    }
    file_strip.setTextDatum(ML_DATUM);
    file_strip.pushSprite(0, footer_top);
}

void draw_log() {
    panel.fillRect(content_x, log_top, content_w, log_height, background);
    for (unsigned i = 0; i < IoLog::rows; ++i) {
        const auto &entry = state.logs[i];
        if (entry.operation == IoOperation::None) continue;
        char line[64];
        format_log(entry, line);
        text(line, content_x, log_top + 7 + i * 14, 1, entry.operation == IoOperation::Write ? colors[3] : colors[2]);
    }
    shown_log_revision = state.log_revision;
    portENTER_CRITICAL(&stats_lock);
    drawn.view = DashboardView::Live;
    memcpy(drawn.logs, state.logs, sizeof(drawn.logs));
    portEXIT_CRITICAL(&stats_lock);
}

void publish_files() {
    portENTER_CRITICAL(&stats_lock);
    drawn.view = DashboardView::Files;
    drawn.folder = current_files;
    drawn.loading = files_waiting;
    portEXIT_CRITICAL(&stats_lock);
}

void draw_file_controls() {
    panel.fillRect(content_x, 31, content_w, 22, background);
    if (current_files.path[0]) text(current_files.path, content_x, 42, 1, muted);
    file_indicator = -1;
    footer_labels(current_files.previous ? "Prev" : nullptr, current_files.up ? "Up" : nullptr,
                  current_files.next ? "Next" : nullptr);
}

void paint_file_row(const FilePage &page, unsigned row, bool selected = false) {
    const uint8_t paper = selected ? file_selected : file_bg;
    file_strip.fillSprite(paper);
    if (page.status == FileStatus::Ready && row < page.count) {
        const auto &entry = page.entries[row];
        file_strip.drawFastHLine(content_x, 0, content_w, file_grid);
        if (entry.directory) {
            file_strip.drawRect(content_x, 8, 13, 10, file_accent);
            file_strip.drawFastHLine(content_x + 1, 6, 5, file_accent);
        } else file_strip.drawRect(content_x + 2, 6, 8, 12, file_muted);
        file_strip.setTextColor(file_ink, paper);
        file_strip.drawString(entry.name, content_x + 20, 13, 1);
        if (entry.directory) {
            file_strip.setTextColor(file_accent, paper);
            file_strip.drawString(">", 301, 13, 1);
        }
    } else if (!row) {
        const char *message = page.status == FileStatus::NoCard ? "No card" :
            page.status == FileStatus::Unavailable ? "Folder unavailable" :
            page.status == FileStatus::NameTooLong ? "Path too long" : "Empty folder";
        file_strip.setTextColor(file_muted, paper);
        file_strip.drawString(message, content_x, 13, 2);
    }
}

void draw_file_range(const FilePage &page, int first, int end) {
    panel.startWrite();
    for (int y = first; y < end; y += file_row_height) {
        paint_file_row(page, y / file_row_height);
        file_strip.pushSprite(0, file_top + y);
    }
    panel.endWrite();
}

void request_files(FileAction action, unsigned row = 0) {
    if (action == FileAction::Open) {
        while (file_tree_page(current_files)) {}
        current_files = {};
        panel.fillScreen(background);
        panel.fillRect(0, 0, 320, 28, rail);
        text("Files", content_x, header_center, 2, TFT_WHITE, ML_DATUM, rail);
        text("Back", 307, header_center, 2, TFT_WHITE, MR_DATUM, rail);
        draw_file_controls();
    }
    file_action = action;
    file_request_ms = millis();
    files_revealing = false;
    files_waiting = file_tree_request(action, row);
    if (files_waiting && action == FileAction::Enter) {
        paint_file_row(current_files, row, true);
        file_strip.pushSprite(0, file_top + row * file_row_height);
    } else if (!files_waiting) {
        current_files = {};
        current_files.status = FileStatus::Unavailable;
        draw_file_range(current_files, 0, file_height);
        draw_file_controls();
    }
    publish_files();
}

void update_files(uint32_t ms) {
    if (file_tree_page(incoming_files)) {
        if (files_waiting && current_files.count && incoming_files.status == FileStatus::Ready) {
            files_revealing = true;
            file_revealed = 0;
            file_reveal_ms = ms;
        } else {
            current_files = incoming_files;
            files_waiting = files_revealing = false;
            draw_file_range(current_files, 0, file_height);
            draw_file_controls();
            publish_files();
        }
    }
    if (files_revealing) {
        const unsigned elapsed = std::min(ms - file_reveal_ms, file_reveal_duration);
        const unsigned remaining = file_reveal_duration - elapsed;
        constexpr unsigned duration_squared = file_reveal_duration * file_reveal_duration;
        const int revealed_rows = FilePage::rows * (duration_squared - remaining * remaining) / duration_squared;
        const int extent = revealed_rows * file_row_height;
        const bool backward = file_action == FileAction::Previous || file_action == FileAction::Up;
        if (extent > file_revealed) {
            draw_file_range(incoming_files, backward ? file_height - extent : file_revealed,
                            backward ? file_height - file_revealed : extent);
            file_revealed = extent;
        }
        if (extent == file_height) {
            current_files = incoming_files;
            files_waiting = files_revealing = false;
            draw_file_controls();
            publish_files();
        }
    } else if (files_waiting && ms - file_request_ms >= 100) {
        const unsigned phase = (ms - file_request_ms - 100) % 800;
        const int x = 270 + (phase < 400 ? phase : 800 - phase) / 20;
        if (x != file_indicator) {
            if (file_indicator >= 0) panel.fillRect(file_indicator, 51, 12, 2, background);
            panel.fillRect(x, 51, 12, 2, colors[2]);
            file_indicator = x;
        }
    }
}

void title() {
    panel.fillScreen(background);
    plot.invalidate();
    panel.setTextSize(1);
    panel.fillRect(0, 0, 320, 28, rail);
    text("KURA", content_x, header_center, 2, TFT_WHITE, ML_DATUM, rail);
    if (details) text("/  NODE", 64, header_center, 1, muted, ML_DATUM, rail);
    else if (state.ip) {
        const IPAddress ip(state.ip);
        char address[16];
        snprintf(address, sizeof(address), "%u.%u.%u.%u", ip[0], ip[1], ip[2], ip[3]);
        text(address, 64, header_center, 2, TFT_WHITE, ML_DATUM, rail);
    } else text("No IP", 64, header_center, 2, muted, ML_DATUM, rail);
    const char *status = state.online ? "SERVING" : state.mounted ? "CARD READY" : "NO CARD";
    text(status, 307, header_center, 1, muted, MR_DATUM, rail);
    if (details) {
        text("STORAGE", content_x, 45, 1, muted);
        text("microSD", 11, 68, 4, TFT_WHITE);
        text(state.mounted ? "Mounted" : "Unavailable", 307, 68, 2,
             state.mounted ? colors[2] : colors[0], MR_DATUM);
        panel.drawFastHLine(12, 87, 296, grid);
        text("UDP ENDPOINT", content_x, 105, 1, muted);
        text(state.online ? endpoint : "Idle", 307, 105, 2, TFT_WHITE, MR_DATUM);
        text("CARD READ", content_x, 144, 1, muted);
        text("MIN FREE RAM", content_x, 179, 1, muted);
        footer_labels("Traffic", "Files", "Network");
        portENTER_CRITICAL(&stats_lock);
        drawn.view = DashboardView::Details;
        portEXIT_CRITICAL(&stats_lock);
    } else {
        text("NETWORK", content_x, network_row, 1, muted);
        text("RX", 71, network_row, 1, colors[1]);
        text("TX", 194, network_row, 1, colors[0]);
        text("0 - 512 KiB/s", 307, network_scale, 1, muted, MR_DATUM);
        text("STORAGE", content_x, storage_row, 1, muted);
        text("READ", 71, storage_row, 1, colors[2]);
        text("WRITE", 194, storage_row, 1, colors[3]);
        text("-10 s", content_x, storage_scale, 1, muted);
        text("0 - 2 MiB/s   Now", 307, storage_scale, 1, muted, MR_DATUM);
        panel.drawFastHLine(content_x, 156, content_w, grid);
        draw_log();
        footer_labels("Details", "Files", "Network");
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
    tile.drawString(value, tile.width(), number_height / 2, font);
    tile.pushSprite(x, y - number_height / 2);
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
            number_at(small_number, 227, 144, 2, number);
        }
        if (labels_dirty && state.min_heap/1024 != shown_heap) {
            shown_heap = state.min_heap/1024;
            snprintf(number, sizeof(number), "%u KiB", shown_heap);
            number_at(small_number, 227, 179, 2, number);
        }
        labels_dirty = false;
        return;
    }
    if (state.log_revision != shown_log_revision) draw_log();
    if (labels_dirty) {
        for (unsigned k=0; k<4; ++k) {
            const uint32_t v = values[k]/1024;
            if (shown[k] == v) continue;
            shown[k] = v;
            snprintf(number, sizeof(number), "%u KiB/s", v);
            const int x = (k==1 || k==2) ? 101 : 225;
            const int y = k<2 ? network_row : storage_row;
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
        const int top = y < FlowPlot::group_height ? network_plot : storage_plot - FlowPlot::group_height;
        panel.pushImage(content_x+x, top+y, w, h, rgb);
    }, wire_color(0x2124), steps <= 4 && now >= s.rates_at_us && now-s.rates_at_us < 500000);
    panel.endWrite();
}

void accept(const DisplayState &next) {
    const bool epoch = next.epoch != state.epoch;
    const bool command = next.view_command != state.view_command;
    const bool redraw = epoch || command || next.online != state.online ||
        next.mounted != state.mounted || next.ip != state.ip || next.port != state.port;
    state = next;
    if (command || !state.enabled) {
        if (files) file_tree_request(FileAction::Close);
        files = state.enabled && command && state.view == DashboardView::Files;
        if (command) details = state.view == DashboardView::Details;
        menu.close();
    }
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
        if (files) {
            if (command) request_files(FileAction::Open);
        } else if (menu.page == NetworkMenu::Page::Closed) title();
        else network_view.render(menu,wifi);
    }
    labels_dirty = true;
}
void publish_stats() {
    stats.details = menu.page==NetworkMenu::Page::Closed && !files && details;
    stats.page = menu.page!=NetworkMenu::Page::Closed ? menu.name() : files ? "files" : details ? "details" : "live";
    portENTER_CRITICAL(&stats_lock);
    report = stats;
    portEXIT_CRITICAL(&stats_lock);
}
void activate(int x,int y) {
    ++stats.taps;
    if (files) {
        if (y < 28 && x >= 236) {
            file_tree_request(FileAction::Close);
            files = false;
            title();
            return;
        }
        if (files_waiting) return;
        if (y >= 208) {
            if (x < 106 && current_files.previous) request_files(FileAction::Previous);
            if (x >= 106 && x < 213 && current_files.up) request_files(FileAction::Up);
            if (x >= 213 && current_files.next) request_files(FileAction::Next);
        } else if (y >= file_top) {
            const unsigned row = (y - file_top) / file_row_height;
            if (row < current_files.count && current_files.status == FileStatus::Ready &&
                current_files.entries[row].directory) request_files(FileAction::Enter, row);
        }
        return;
    }
    if (menu.page == NetworkMenu::Page::Closed) {
        if (y < 208) return;
        if (x < 106) { details = !details; title(); }
        else if (x < 213) { files = true; request_files(FileAction::Open); }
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
        if (files) update_files(millis());
        else if (menu.page==NetworkMenu::Page::Closed) draw(state.sample,now);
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
    const bool tiles = small_number.createSprite(80, number_height);
    small_number.setTextDatum(MR_DATUM);
    file_strip.setColorDepth(4);
    const bool strip = file_strip.createSprite(screen_width, file_row_height);
    if (strip) {
        file_strip.setPaletteColor(file_bg, background);
        file_strip.setPaletteColor(file_ink, TFT_WHITE);
        file_strip.setPaletteColor(file_muted, muted);
        file_strip.setPaletteColor(file_grid, grid);
        file_strip.setPaletteColor(file_accent, colors[2]);
        file_strip.setPaletteColor(file_selected, rail);
        file_strip.setTextDatum(ML_DATUM);
    }
    // Arduino runs the storage/service task on core 1. Radio tasks on core 0
    // can preempt this priority-1 display task, including during SPI transfers.
    if (tiles && strip && file_tree_begin() &&
        xTaskCreatePinnedToCore(run,"kura-lcd",4096,nullptr,1,nullptr,0) == pdPASS) return true;
    vQueueDelete(test_taps); test_taps=nullptr;
    small_number.deleteSprite();
    file_strip.deleteSprite();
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

DrawnScreen dashboard_screen() {
    portENTER_CRITICAL(&stats_lock);
    DrawnScreen copy = drawn;
    portEXIT_CRITICAL(&stats_lock);
    return copy;
}

bool dashboard_tap(unsigned x,unsigned y) {
    if (!test_taps || x>=320 || y>=240) return false;
    const TouchPoint p{(int16_t)x,(int16_t)y};
    return xQueueSend(test_taps,&p,0)==pdTRUE;
}

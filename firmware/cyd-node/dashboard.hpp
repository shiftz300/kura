#pragma once
#include "node_metrics.hpp"

// Immutable copy from the storage/service task to the display task.
struct DisplayState {
    NodeSample sample;
    uint64_t epoch;
    uint32_t ip, min_heap, view_command;
    uint16_t port;
    bool enabled, mounted, online, details;
};
struct FrameStats {
    uint64_t epoch, frames, missed;
    uint32_t p99_ms, gap_max_us, render_max_us, taps;
    bool details;
    const char *page; // points to immutable UI names
};
bool dashboard_begin();
void dashboard_publish(const DisplayState &state);
FrameStats dashboard_stats();
bool dashboard_tap(unsigned x,unsigned y);

#pragma once
#include "node_metrics.hpp"
#include "node_log.hpp"
#include "file_tree.hpp"

enum class DashboardView : uint8_t { Live, Details, Files };

// Immutable copy from the storage/service task to the display task.
struct DisplayState {
    NodeSample sample;
    uint64_t epoch;
    uint32_t ip, min_heap, view_command;
    uint16_t port;
    bool enabled, mounted, online;
    DashboardView view;
    LogEntry logs[IoLog::rows];
    uint32_t log_revision;
};
struct FrameStats {
    uint64_t epoch, frames, missed;
    uint32_t p99_ms, gap_max_us, render_max_us, taps;
    bool details;
    const char *page; // points to immutable UI names
};
struct DrawnScreen {
    DashboardView view;
    FilePage folder;
    bool loading;
    LogEntry logs[IoLog::rows];
};
DrawnScreen dashboard_screen();
bool dashboard_begin();
void dashboard_publish(const DisplayState &state);
FrameStats dashboard_stats();
bool dashboard_tap(unsigned x,unsigned y);

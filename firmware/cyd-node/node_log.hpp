#pragma once
#include <cstdio>
#include <cstring>
#include <stdint.h>

enum class IoOperation : uint8_t { None, Read, Write };

template<size_t N>
void display_name(char (&out)[N], const char *name) {
    size_t i = 0;
    for (; i + 1 < N && name[i]; ++i) {
        const unsigned char c = name[i];
        out[i] = c >= 32 && c <= 126 ? c : '?';
    }
    out[i] = 0;
}

struct LogEntry {
    uint32_t uptime;
    IoOperation operation;
    char name[33];
};

struct IoLog {
    static constexpr unsigned rows = 3;
    LogEntry entries[rows]{};
    uint32_t revision = 0;
    uint64_t last_us = 0;

    void record(IoOperation operation, const char *name, uint64_t now) {
        if (operation == IoOperation::None || !name || !*name) return;
        char label[sizeof(entries[0].name)]{};
        display_name(label, name);
        const auto &latest = entries[rows - 1];
        const bool continuation = latest.operation == operation &&
            now - last_us < 1000000 && !strcmp(latest.name, label);
        last_us = now;
        if (continuation) return;
        for (unsigned i = 1; i < rows; ++i) entries[i - 1] = entries[i];
        entries[rows - 1] = {static_cast<uint32_t>(now / 1000000), operation, {}};
        memcpy(entries[rows - 1].name, label, sizeof(label));
        ++revision;
    }
};

inline void format_log(const LogEntry &entry, char (&label)[64]) {
    const uint32_t seconds = entry.uptime;
    snprintf(label, sizeof(label), "[+%02lu:%02lu:%02lu] %s %s",
             (unsigned long)(seconds / 3600), (unsigned long)(seconds / 60 % 60),
             (unsigned long)(seconds % 60), entry.operation == IoOperation::Write ? "write" : "read",
             entry.name);
}

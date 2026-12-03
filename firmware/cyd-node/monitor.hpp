#pragma once
#include <stdint.h>
#include "udp.h"
#include "node_log.hpp"

void monitor_begin();
void monitor_tick();
int monitor_mode(const char *mode);
void monitor_report();
kura_udp_counts *monitor_udp();
kura_resource monitor_file(kura_resource source, const char *path);
void monitor_status(bool mounted, bool online, uint32_t ip, uint16_t port);
int monitor_view(const char *view);
void monitor_storage_io(uint64_t read, uint64_t written);
void monitor_log(IoOperation operation, const char *name);

#pragma once
#include "udp.h"
#include <stdint.h>

// Single writer. Consumers receive a value copy and never borrow a socket or file.
struct NodeSample {
    uint64_t time_us, rates_at_us, sd_bytes, sd_write_bytes;
    kura_udp_counts udp;
    uint32_t tx_bps, rx_bps, sd_bps, sd_write_bps;  // bytes per second
};

class TrafficMeter {
    NodeSample previous{};
    static uint32_t rate(uint64_t bytes, uint64_t dt) {
        // A 250 ms interval on this board bounds the normal range well below u32.
        if (bytes > UINT64_MAX/1000000) return UINT32_MAX;
        uint64_t per_second = bytes*1000000/dt;
        return per_second > UINT32_MAX ? UINT32_MAX : static_cast<uint32_t>(per_second);
    }
public:
    kura_udp_counts udp{};
    uint64_t sd_bytes = 0, sd_write_bytes = 0;
    void reset(uint64_t now) {
        udp = {};
        sd_bytes = sd_write_bytes = 0;
        previous = {};
        previous.time_us = previous.rates_at_us = now;
    }
    NodeSample snapshot(uint64_t now) const {
        NodeSample s = previous;
        s.time_us = now;
        s.udp = udp;
        s.sd_bytes = sd_bytes;
        s.sd_write_bytes = sd_write_bytes;
        return s;
    }
    bool sample(uint64_t now) {
        if (now < previous.time_us || now - previous.time_us < 250000) return false;
        auto s = snapshot(now);
        const uint64_t dt = now - previous.time_us;
        s.rates_at_us = now;
        s.tx_bps = rate(udp.tx_bytes - previous.udp.tx_bytes, dt);
        s.rx_bps = rate(udp.rx_bytes - previous.udp.rx_bytes, dt);
        s.sd_bps = rate(sd_bytes - previous.sd_bytes, dt);
        s.sd_write_bps = rate(sd_write_bytes - previous.sd_write_bytes, dt);
        previous = s;
        return true;
    }
};

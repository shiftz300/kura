#include "../firmware/cyd-node/node_metrics.hpp"
#include "../firmware/cyd-node/node_log.hpp"
#include <cassert>

int main() {
    TrafficMeter meter;
    meter.reset(20);
    meter.udp.tx_bytes = 65536;
    meter.sd_bytes = 4096;
    assert(!meter.sample(250019));
    assert(meter.sample(250020));
    auto sample = meter.snapshot(250021);
    assert(sample.rates_at_us == 250020 && sample.time_us == 250021);
    assert(sample.tx_bps == 262144 && sample.sd_bps == 16384);
    assert(meter.sample(750020));
    assert(meter.snapshot(750021).tx_bps == 0);
    meter.reset(1000000);
    assert(!meter.sample(999999));
    assert(meter.snapshot(1000001).udp.tx_bytes == 0);
    IoLog log;
    log.record(IoOperation::None, "unused", 0);
    log.record(IoOperation::Read, "firmware", 0);
    log.record(IoOperation::Read, "firmware", 900000);
    log.record(IoOperation::Read, "firmware", 1800000);
    assert(log.revision == 1);
    log.record(IoOperation::Read, "firmware", 2800000);
    log.record(IoOperation::Write, "project", 3723000000);
    log.record(IoOperation::Read, "new\nfile", 3724000000);
    assert(log.revision == 4 && log.entries[0].uptime == 2);
    char label[64];
    format_log(log.entries[1], label);
    assert(!strcmp(label, "[+01:02:03] write project"));
    format_log(log.entries[2], label);
    assert(!strcmp(label, "[+01:02:04] read new?file"));

}

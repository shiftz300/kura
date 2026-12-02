#include "../firmware/cyd-node/node_metrics.hpp"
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
}

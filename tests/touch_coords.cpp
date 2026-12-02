#include "../firmware/cyd-node/touch_coords.hpp"
#include <algorithm>
#include <cassert>

static void at(unsigned x, unsigned y, int sx, int sy) {
    const auto p = cyd_touch::landscape(x, y);
    assert(p.x == sx && p.y == sy);
}
int main() {
    at(240, 395, 0, 0);
    at(3800, 3895, 319, 239);
    at(0, 4095, 0, 239);
    at(4095, 0, 319, 0);
    at(2020, 2145, 159, 120);
    int16_t last_x = 0, last_y = 0;
    for (unsigned n = 0; n <= 4095; ++n) {
        auto p = cyd_touch::landscape(n, n);
        assert(last_x <= p.x && p.x <= 319 && last_y <= p.y && p.y <= 239);
        last_x = p.x; last_y = p.y;
    }
    unsigned values[3] = {5, 1800, 4021};
    do { assert(cyd_touch::median(values[0], values[1], values[2]) == 1800); }
    while (std::next_permutation(values, values+3));
    assert(cyd_touch::median(4000, 300, 300) == 300);
}

#pragma once
#include <stdint.h>

struct TouchPoint {
    int16_t x;
    int16_t y;
};

namespace cyd_touch {
inline uint16_t median(uint16_t a, uint16_t b, uint16_t c) {
    if (b < a) { const uint16_t t = a; a = b; b = t; }
    if (b <= c) return b;
    return a < c ? c : a;
}

inline int16_t scale(int raw, int low, int high, int last_pixel) {
    if (raw <= low) return 0;
    if (raw >= high) return last_pixel;
    return (raw - low) * last_pixel / (high - low);
}

// The tested CYDnote portrait calibration used XPT rotation 0. TFT rotation
// 1 maps its portrait y to landscape x and its inverted portrait x to y.
inline TouchPoint landscape(uint16_t adc90, uint16_t adcd0) {
    return {scale(adc90, 240, 3800, 319),
            static_cast<int16_t>(239 - scale(4095 - adcd0, 200, 3700, 239))};
}
} // namespace cyd_touch

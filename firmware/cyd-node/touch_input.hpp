#pragma once
#include <Arduino.h>
#include "touch_coords.hpp"

namespace cyd_touch {
// ESP32-2432S028R routes the resistive panel to five dedicated signals.
// Software mode-0 SPI leaves SPI2 and SPI3 owned by the LCD and card.
constexpr int clk = 25, mosi = 32, miso = 39, cs = 33, irq = 36;

inline void send_command(uint8_t command) {
    for (unsigned mask = 0x80; mask; mask >>= 1) {
        digitalWrite(mosi, (command & mask) ? HIGH : LOW);
        delayMicroseconds(1);
        digitalWrite(clk, HIGH);
        delayMicroseconds(1);
        digitalWrite(clk, LOW);
    }
}
inline uint16_t convert(uint8_t command) {
    send_command(command);
    digitalWrite(mosi, LOW);
    uint16_t value = 0;
    for (unsigned i = 0; i < 16; ++i) {
        delayMicroseconds(1);
        digitalWrite(clk, HIGH);
        value = (value << 1) | (digitalRead(miso) == HIGH);
        delayMicroseconds(1);
        digitalWrite(clk, LOW);
    }
    return (value >> 3) & 0xfff;
}
inline uint16_t axis(uint8_t command) {
    // Discard the first conversion after switching panel drive electrodes.
    convert(command);
    const uint16_t a = convert(command);
    const uint16_t b = convert(command);
    return median(a, b, convert(command));
}
} // namespace cyd_touch

inline void touch_begin() {
    using namespace cyd_touch;
    pinMode(cs, OUTPUT);
    digitalWrite(cs, HIGH);
    pinMode(clk, OUTPUT);
    digitalWrite(clk, LOW);
    pinMode(mosi, OUTPUT);
    digitalWrite(mosi, LOW);
    pinMode(miso, INPUT);
    pinMode(irq, INPUT); // GPIO36/39 are input-only; PENIRQ is pulled up on the board.
    digitalWrite(cs, LOW);
    convert(0xd0); // End in power-down mode with PENIRQ enabled.
    digitalWrite(cs, HIGH);
}

inline bool touch_read(TouchPoint &point) {
    using namespace cyd_touch;
    if (digitalRead(irq) != LOW) return false;
    digitalWrite(cs, LOW);
    const int z1 = convert(0xb1);
    const int z2 = convert(0xc1);
    const bool pressed = z1 + 4095 - z2 >= 180;
    uint16_t adc90 = 0, adcd0 = 0;
    if (pressed) {
        adc90 = axis(0x91);
        adcd0 = axis(0xd1);
    }
    convert(0xd0);
    digitalWrite(cs, HIGH);
    delayMicroseconds(3);
    if (!pressed || digitalRead(irq) != LOW) return false;
    point = landscape(adc90, adcd0);
    return true;
}

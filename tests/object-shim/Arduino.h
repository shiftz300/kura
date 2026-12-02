#pragma once
#include <cstdint>
extern uint32_t test_time;
inline uint32_t millis() { return test_time; }

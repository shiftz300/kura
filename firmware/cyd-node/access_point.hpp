#pragma once
#include <Arduino.h>
#include <IPAddress.h>

int kura_ap_start(const char *password, IPAddress &address);
int kura_ap_stop();

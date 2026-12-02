#pragma once
#include "kura/resource.h"

// Serial-controlled diagnostics for one benchmark download on the owner task.
int profile_begin(int listener, uint64_t generation, uint64_t size);
int profile_report();
void profile_stop();
void profile_wrap_reads(kura_resource &view, bool file_backend);

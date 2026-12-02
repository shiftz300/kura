#pragma once
#include <SdFat.h>
extern "C" {
#include "kura/resource.h"
}

// Borrowed single-owner handles. Open/close and card lifetime belong to caller.
kura_resource kura_sdfat_sectors(SdCard &card);
kura_resource kura_sdfat_file(FsFile &file, uint64_t extent, bool writable);

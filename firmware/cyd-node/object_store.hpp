#pragma once
#include <stddef.h>
#include <stdint.h>
class SdFs;
struct ObjectInfo { uint64_t generation, size; uint32_t crc32; };

// Single service-task owner. Keys are 1..32 lower-case ASCII letters, digits, '_' or '-'.
int object_store_open(SdFs &sd);
void object_store_close();
int object_stat(const char *key, ObjectInfo &out);
int object_read(const char *key, uint64_t generation, uint64_t offset, void *dst, size_t len);
int object_begin(const char *key, uint64_t tx, uint64_t expected_generation, uint64_t size, uint32_t crc32);
int object_write(const char *key, uint64_t tx, uint64_t offset, const void *src, size_t len);
int object_commit(const char *key, uint64_t tx, ObjectInfo &out);
int object_abort(const char *key, uint64_t tx);
void object_tick(uint32_t now_ms);
uint64_t object_read_bytes();
uint64_t object_write_bytes();

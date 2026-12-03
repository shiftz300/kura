#pragma once
#include <stdint.h>

class SdFs;

enum class FileAction : uint8_t { Open, Close, Up, Previous, Next, Enter };
enum class FileStatus : uint8_t { Ready, NoCard, Unavailable, NameTooLong };

struct FilePage {
    static constexpr unsigned rows = 6;
    struct Entry {
        char name[44];
        bool directory;
    };
    Entry entries[rows];
    char path[49];
    uint32_t request;
    FileStatus status;
    uint8_t count;
    bool up, previous, next;
};

bool file_tree_begin();
bool file_tree_request(FileAction action, unsigned row = 0);
bool file_tree_page(FilePage &page);
void file_tree_poll(SdFs &sd, bool mounted);
void file_tree_unmount();

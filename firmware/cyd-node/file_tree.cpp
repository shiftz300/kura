#include "file_tree.hpp"
#include "node_log.hpp"
#include <Arduino.h>
#include <SdFat.h>

namespace {
struct Request { FileAction action; unsigned row; uint32_t id; };
QueueHandle_t requests, results;
uint32_t expected_request; // LCD task only
// Only loop() touches SdFat. The display receives copied directory metadata.
FsFile directory;
char current[768] = "/";
FilePage page{};
uint64_t offsets[FilePage::rows], next_offset;
constexpr unsigned recent_pages = 16;
struct PageMark { uint32_t number; uint64_t offset; } page_marks[recent_pages];
uint32_t page_number, to_skip, current_request;
bool active, scanning;

void publish(FileStatus status) {
    page.status = status;
    page.request = current_request;
    const size_t length = strlen(current);
    if (length < sizeof(page.path)) display_name(page.path, current);
    else {
        display_name(page.path, current + length - sizeof(page.path) + 1);
        memcpy(page.path, "...", 3);
    }
    page.up = length > 1 && status != FileStatus::NoCard;
    page.previous = page_number != 0 && status == FileStatus::Ready;
    if (status != FileStatus::Ready) page.next = false;
    scanning = false;
    xQueueOverwrite(results, &page);
}

void close() {
    scanning = false;
    if (directory.isOpen()) directory.close();
}

void open(SdFs &sd, bool mounted) {
    close();
    page = {};
    page_number = to_skip = 0;
    memset(page_marks, 0, sizeof(page_marks));
    if (!mounted) publish(FileStatus::NoCard);
    else if (!directory.open(&sd, current, O_RDONLY) || !directory.isDir()) {
        close();
        publish(FileStatus::Unavailable);
    } else scanning = true;
}

void fetch() {
    FsFile item;
    // Yield to UDP and serial between batches, including backward seeks
    // through very large directories.
    for (unsigned i = 0; i < FilePage::rows; ++i) {
        const auto offset = directory.curPosition();
        if (!item.openNext(&directory, O_RDONLY)) {
            publish(directory.getError() ? FileStatus::Unavailable : FileStatus::Ready);
            return;
        }
        if (to_skip) --to_skip;
        else if (page.count == FilePage::rows) {
            next_offset = offset;
            page.next = true;
            item.close();
            publish(FileStatus::Ready);
            return;
        } else {
            char name[3 * 255 + 1]{};
            const size_t n = item.getName(name, sizeof(name));
            auto &entry = page.entries[page.count];
            display_name(entry.name, n ? name : "?");
            entry.directory = n && item.isDir();
            offsets[page.count++] = offset;
        }
        item.close();
    }
}

void enter(SdFs &sd, unsigned row) {
    if (row >= page.count || !page.entries[row].directory || !directory.seekSet(offsets[row])) {
        publish(FileStatus::Unavailable);
        return;
    }
    FsFile item;
    if (!item.openNext(&directory, O_RDONLY) || !item.isDir()) {
        if (item.isOpen()) item.close();
        publish(FileStatus::Unavailable);
        return;
    }
    char name[3 * 255 + 1]{};
    size_t n = item.getName(name, sizeof(name));
    item.close();
    const size_t end = strlen(current);
    if (!n || !strcmp(name, ".") || !strcmp(name, "..") || strchr(name, '/')) {
        publish(FileStatus::Unavailable);
        return;
    }
    if (end + (end > 1) + n >= sizeof(current)) {
        publish(FileStatus::NameTooLong);
        return;
    }
    if (end > 1) current[end] = '/';
    memcpy(current + end + (end > 1), name, n + 1);
    open(sd, true);
}
}

bool file_tree_begin() {
    requests = xQueueCreate(1, sizeof(Request));
    results = xQueueCreate(1, sizeof(FilePage));
    if (requests && results) return true;
    if (requests) vQueueDelete(requests);
    if (results) vQueueDelete(results);
    requests = results = nullptr;
    return false;
}

bool file_tree_request(FileAction action, unsigned row) {
    if (!requests) return false;
    const Request request{action, row, ++expected_request};
    return xQueueOverwrite(requests, &request) == pdTRUE;
}

bool file_tree_page(FilePage &out) {
    FilePage result;
    if (!results || xQueueReceive(results, &result, 0) != pdTRUE || result.request != expected_request)
        return false;
    out = result;
    return true;
}

void file_tree_unmount() {
    close();
    page = {};
    if (active) publish(FileStatus::NoCard);
}

void file_tree_poll(SdFs &sd, bool mounted) {
    if (!requests) return;
    Request request;
    if (xQueueReceive(requests, &request, 0) == pdTRUE) {
        current_request = request.id;
        if (request.action == FileAction::Open) {
            active = true;
            FsFile kura;
            const bool managed = mounted && kura.open(&sd, "/KURA", O_RDONLY) && kura.isDir();
            if (kura.isOpen()) kura.close();
            strcpy(current, managed ? "/KURA" : "/");
            open(sd, mounted);
        } else if (request.action == FileAction::Close) {
            active = false;
            close();
            xQueueReset(results);
        } else if (active && !mounted) publish(FileStatus::NoCard);
        else if (active) {
            switch (request.action) {
            case FileAction::Up: {
                char *slash = strrchr(current, '/');
                slash[slash == current ? 1 : 0] = 0;
                open(sd, mounted);
                break;
            }
            case FileAction::Enter: enter(sd, request.row); break;
            case FileAction::Previous:
                if (page_number) {
                    const uint32_t before = page_number - 1;
                    const auto &mark = page_marks[before % recent_pages];
                    if (before && mark.number == before) {
                        if (!directory.seekSet(mark.offset)) {
                            publish(FileStatus::Unavailable);
                            break;
                        }
                        to_skip = 0;
                    } else {
                        directory.rewind();
                        to_skip = before * FilePage::rows;
                    }
                    page_number = before;
                    page = {};
                    scanning = true;
                }
                break;
            case FileAction::Next:
                if (page.next && directory.seekSet(next_offset)) {
                    ++page_number;
                    page_marks[page_number % recent_pages] = {page_number, next_offset};
                    page = {};
                    scanning = true;
                } else publish(FileStatus::Unavailable);
                break;
            default: break;
            }
        }
    }
    if (scanning) fetch();
}

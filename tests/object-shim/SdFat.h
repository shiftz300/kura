// Host-only file API subset used by the real object_store.cpp.
// Each test runs under its own temporary current working directory.
#pragma once
#include <unistd.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <cstdint>
#include <cstdlib>
#include <cstdio>
extern bool fail_sync;
inline const char *relative_path(const char *path) {
    if(path[0]!='/') std::abort();
    return path+1;
}
class FsFile {
    int fd=-1;
public:
    bool open(const char *path,int mode) { if(fd>=0) return false; fd=::open(relative_path(path),mode,0600); return fd>=0; }
    bool close() { int f=fd; fd=-1; return f>=0 && ::close(f)==0; }
    bool isOpen() const { return fd>=0; }
    bool isFile() const { struct stat s; return !fstat(fd,&s) && S_ISREG(s.st_mode); }
    uint64_t fileSize() const { struct stat s; return !fstat(fd,&s) ? s.st_size : 0; }
    bool seekSet(uint64_t off) { return lseek(fd,off,SEEK_SET)==off_t(off); }
    uint64_t curPosition() { return lseek(fd,0,SEEK_CUR); }
    int read(void *dst,size_t len) { return ::read(fd,dst,len); }
    size_t write(const void *src,size_t len) {
        ssize_t n=::write(fd,src,len);
        return n<0 ? 0 : size_t(n);
    }
    bool getWriteError() const { return false; }
    bool truncate(uint64_t n) { return ftruncate(fd,n)==0; }
    bool sync() { if(fail_sync) {fail_sync=false;return false;} return fsync(fd)==0; }
};
class SdFs {
public:
    bool exists(const char *path) { return access(relative_path(path),F_OK)==0; }
    bool mkdir(const char *path,bool) { return ::mkdir(relative_path(path),0700)==0; }
};

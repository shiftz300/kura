#include "object_store.hpp"
#include <Arduino.h>
#include <SdFat.h>
#include <esp_crc.h>
#include <algorithm>
#include <cerrno>
#include <cstdio>
#include <cstring>

namespace {
constexpr char root[] = "/KURA";
constexpr char object_root[] = "/KURA/objects";
constexpr char object_owner[] = "/KURA/objects/OWNER.KUR";
constexpr char firmware_root[] = "/KURA/firmware";
constexpr char owner[] = "Kura managed objects v1\n";
constexpr char magic[] = "KURAOBJ1";
constexpr uint32_t data_at = 512, max_size = 16u << 20, timeout_ms = 60000;
constexpr size_t prefix = 40, header_size = 84;
SdFs *disk;
struct File : FsFile {
    ~File() { if (isOpen()) close(); }
};
struct Record {
    ObjectInfo info{};
    uint64_t tx = 0, parent = 0;
    int slot = -1;
    Record() = default;
    Record(ObjectInfo info_, uint64_t tx_, int slot_, uint64_t parent_)
        : info(info_), tx(tx_), parent(parent_), slot(slot_) {}
};
struct Reader {
    char key[33]{};
    Record record;
    uint64_t highest = 0;
    File file;
} reader;
struct Upload {
    char key[33]{};
    uint64_t expected = 0, received = 0;
    uint32_t activity = 0;
    Record record;
    File file;
} writing;
uint8_t scratch[4096];
uint64_t reads, writes, aborted_tx;
char aborted_key[33];
bool valid(const char *key) {
    if (!key || !*key) return false;
    for (unsigned i=0; key[i]; ++i) {
        char c = key[i];
        if (i == 32 || !((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
                          c == '_' || c == '-')) return false;
    }
    return true;
}
const char *firmware_file(const char *key) {
    if (strncmp(key,"fm1",3) || key[3]=='\0' || key[4]!='-' || !key[5]) return nullptr;
    switch (key[3]) {
        case 'i': return "image";
        case 'c': return "cover";
        case 'x': return "xip";
        case 'p': return "profile";
        default: return nullptr;
    }
}
void path(char (&out)[64], const char *key, int slot) {
    if (const char *file=firmware_file(key)) {
        snprintf(out,sizeof(out),"%s/%s/%s.%c",firmware_root,key+5,file,'a'+slot);
    } else {
        snprintf(out,sizeof(out),"%s/k_%s.%c",object_root,key,'a'+slot);
    }
}
void put(uint8_t *p, uint64_t v, unsigned n) {
    for(unsigned i=0; i<n; ++i) { p[i] = uint8_t(v); v >>= 8; }
}
uint64_t get(const uint8_t *p, unsigned n) {
    uint64_t v = 0;
    while(n) v = (v<<8) | p[--n];
    return v;
}
void identity(uint8_t *p, const char *key) {
    memcpy(p,magic,8);
    memset(p+8,0,32);
    memcpy(p+8,key,strlen(key));
}
void encode(uint8_t *p,const char *key,const Record &r) {
    identity(p,key);
    put(p+40,r.tx,8);
    put(p+48,r.info.generation,8);
    put(p+56,r.info.size,8);
    put(p+64,r.info.crc32,4);
    put(p+68,esp_crc32_le(0,p,68),4);
    put(p+72,r.parent,8);
    put(p+80,esp_crc32_le(0,p,80),4);
}
int read_data(File &f, uint64_t off, void *dst, size_t n) {
    if (f.curPosition()!=data_at+off && !f.seekSet(data_at+off)) return EIO;
    int got=f.read(dst,n);
    if (got>0) reads+=unsigned(got);
    return got==int(n) ? 0 : EIO;
}
int verify(File &f,const ObjectInfo &info) {
    if (f.fileSize()!=data_at+info.size) return EBADMSG;
    uint32_t crc=0;
    for(uint64_t off=0; off<info.size;) {
        size_t n=std::min<uint64_t>(sizeof(scratch),info.size-off);
        int err=read_data(f,off,scratch,n);
        if(err) return err;
        crc=esp_crc32_le(crc,scratch,n);
        off+=n;
    }
    return crc==info.crc32 ? 0 : EBADMSG;
}
void forget_reader() {
    if(reader.file.isOpen()) reader.file.close();
    reader.key[0]=0;
    reader.record={};
    reader.highest=0;
}
void end_upload() {
    if(writing.file.isOpen()) writing.file.close();
    writing.key[0]=0;
    writing.record={};
}
// A zero record marks a staging slot. Only the final synchronized header
// publishes a value. Arbitrary object bytes never overlap the header sector.
int decode(File &f, const char *key, int slot, Record &record) {
    if(!f.isFile()) return EEXIST;
    uint8_t h[header_size], tag[prefix];
    identity(tag,key);
    if(f.fileSize()<prefix) return EEXIST;
    if(f.read(h,prefix)!=int(prefix)) return EIO;
    if(memcmp(h,tag,prefix)) return EEXIST;
    if(f.fileSize()<header_size) return 0;
    if(f.read(h+prefix,header_size-prefix)!=int(header_size-prefix)) return EIO;
    if(get(h+68,4)!=esp_crc32_le(0,h,68)) return 0;
    uint64_t tx=get(h+40,8), gen=get(h+48,8), size=get(h+56,8);
    // The initial v1 seal left bytes 72..83 zero and used consecutive generations.
    const bool legacy = get(h+72,8)==0 && get(h+80,4)==0;
    if(!legacy && get(h+80,4)!=esp_crc32_le(0,h,80)) return 0;
    if(tx && gen && size<=max_size) record={{gen,size,uint32_t(get(h+64,4))},tx,slot,
                                            legacy ? gen-1 : get(h+72,8)};
    return 0;
}
int inspect(const char *key,int slot,Record &record) {
    char name[64]; path(name,key,slot);
    if(writing.record.tx && slot==writing.record.slot && !strcmp(key,writing.key)) return 0;
    File f;
    if(!f.open(name,O_RDONLY)) return disk->exists(name) ? EIO : 0;
    return decode(f,key,slot,record);
}
// Reboot recovery is lazy per key. Check both headers, then verify the
// newest candidate. A checksum mismatch can fall back to the preceding slot.
// A device I/O error stops recovery rather than interpreting it as an empty key.
int resolve(const char *key) {
    if(!disk) return ENODEV;
    if(!valid(key)) return EINVAL;
    if(!strcmp(key,reader.key)) return 0;
    forget_reader();
    Record a,b;
    bool collision = false;
    int err = inspect(key,0,a);
    if (err == EEXIST) collision = true;
    else if (err) return err;
    err = inspect(key,1,b);
    if (err == EEXIST) collision = true;
    else if (err) return err;
    if(a.slot>=0 && b.slot>=0 && a.info.generation==b.info.generation) return EBADMSG;
    if(b.info.generation>a.info.generation) std::swap(a,b);
    bool damaged=false;
    for(const Record &r : {a,b}) {
        if(r.slot<0) continue;
        char name[64]; path(name,key,r.slot);
        if(!reader.file.open(name,O_RDONLY)) return EIO;
        err=verify(reader.file,r.info);
        if(!err) {
            reader.record=r;
            reader.highest=a.info.generation;
            strcpy(reader.key,key);
            return 0;
        }
        forget_reader();
        if(err!=EBADMSG) return err;
        damaged=true;
    }
    if (damaged) return EBADMSG;
    return collision ? EEXIST : ENOENT;
}
bool active(const char *key,uint64_t tx) {
    return writing.record.tx==tx && !strcmp(writing.key,key);
}
int prepare(const char *key, int slot, uint64_t new_generation) {
    if (firmware_file(key)) {
        char directory[64];
        snprintf(directory,sizeof(directory),"%s/%s",firmware_root,key+5);
        if ((!disk->exists(root) && !disk->mkdir(root,false)) ||
            (!disk->exists(firmware_root) && !disk->mkdir(firmware_root,false)) ||
            (!disk->exists(directory) && !disk->mkdir(directory,false))) return EIO;
    }
    char name[64]; path(name,key,slot);
    File &f=writing.file;
    // Exclusive create protects paths that appeared after slot selection.
    if(f.open(name,O_RDWR|O_CREAT|O_EXCL)) {
        memset(scratch,0,data_at);
        identity(scratch,key);
        if(f.write(scratch,data_at)!=data_at || !f.sync()) return EIO;
    } else {
        if(!f.open(name,O_RDWR)) return EIO;
        // If discovery missed an existing committed version, fail closed.
        // In particular never truncate a valid committed slot to create generation 1.
        Record existing;
        int err=decode(f,key,slot,existing);
        if(err || existing.info.generation >= new_generation) return err ? err : ESTALE;
        if(!f.seekSet(prefix)) return EIO;
        // Invalidate the old seal durably before touching any payload.
        memset(scratch,0,data_at-prefix);
        if(f.write(scratch,data_at-prefix)!=data_at-prefix || !f.sync() ||
           !f.truncate(data_at) || !f.sync()) return EIO;
    }
    return 0;
}
}

int object_store_open(SdFs &sd) {
    if(disk) return EBUSY;
    File marker;
    if(!sd.exists(object_root)) {
        if((!sd.exists(root) && !sd.mkdir(root,false)) ||
           !sd.mkdir(object_root,false) || !marker.open(object_owner,O_RDWR|O_CREAT|O_EXCL) ||
           marker.write(owner,sizeof(owner)-1)!=sizeof(owner)-1 || !marker.sync() || !marker.close())
            return EIO;
    } else {
        char buf[sizeof(owner)-1];
        if(!marker.open(object_owner,O_RDONLY) || !marker.isFile() || marker.fileSize()!=sizeof(buf) ||
           marker.read(buf,sizeof(buf))!=int(sizeof(buf)) || memcmp(buf,owner,sizeof(buf))) return EEXIST;
        if(!marker.close()) return EIO;
    }
    disk=&sd;
    reads=writes=aborted_tx=0;
    aborted_key[0]=0;
    return 0;
}
void object_store_close() { end_upload(); forget_reader(); disk=nullptr; }
int object_stat(const char *key,ObjectInfo &out) {
    int err=resolve(key);
    if(!err) out=reader.record.info;
    return err;
}
int object_read(const char *key,uint64_t generation,uint64_t offset,void *dst,size_t len) {
    if(!dst || !len || len>1024 || !generation) return EINVAL;
    int err=resolve(key);
    if(err) return err;
    const auto &info=reader.record.info;
    if(generation!=info.generation) return ESTALE;
    if(offset>info.size || len>info.size-offset) return ERANGE;
    return read_data(reader.file,offset,dst,len);
}
int object_begin(const char *key,uint64_t tx,uint64_t expected,uint64_t size,uint32_t crc) {
    if(!disk) return ENODEV;
    if(!valid(key) || !tx || (!size && crc)) return EINVAL;
    if(size>max_size) return EFBIG;
    if(writing.record.tx) {
        if(!active(key,tx)) return EBUSY;
        if(writing.expected!=expected || writing.record.info.size!=size || writing.record.info.crc32!=crc) return EINVAL;
        writing.activity=millis();
        return 0;
    }
    int err=resolve(key);
    if(err && err!=ENOENT) return err;
    Record old=err ? Record{} : reader.record;
    if(tx==old.tx) {
        return old.parent==expected && old.info.size==size && old.info.crc32==crc ? 0 : ESTALE;
    }
    if(old.info.generation!=expected) return ESTALE;
    uint64_t highest=old.slot<0 ? 0 : reader.highest;
    if(highest==UINT64_MAX) return EOVERFLOW;
    int slot=old.slot==0 ? 1 : 0;
    err=prepare(key,slot,highest+1);
    if(err) { end_upload(); return err; }
    strcpy(writing.key,key);
    writing.expected=expected;
    writing.received=0;
    writing.activity=millis();
    writing.record={{highest+1,size,crc},tx,slot,expected};
    return 0;
}
int object_write(const char *key,uint64_t tx,uint64_t off,const void *src,size_t n) {
    if(!disk) return ENODEV;
    if(!valid(key) || !tx || !src || !n || n>1024) return EINVAL;
    bool staging=active(key,tx);
    if(!staging) {
        int err=resolve(key);
        if(err && err!=ENOENT) return err;
        if(err || reader.record.tx!=tx) return ESTALE;
    }
    const uint64_t size=staging ? writing.record.info.size : reader.record.info.size;
    if(off>size || n>size-off) return ERANGE;
    if(staging) writing.activity=millis();
    if(!staging || off<writing.received) {
        if(staging && n>writing.received-off) return EINVAL;
        int err=read_data(staging ? writing.file : reader.file,off,scratch,n);
        if(err) return err;
        return memcmp(scratch,src,n)==0 ? 0 : EBADMSG;
    }
    if(off!=writing.received) return EAGAIN;
    File &f=writing.file;
    if(f.curPosition()!=data_at+off && !f.seekSet(data_at+off)) return EIO;
    size_t done=f.write(src,n);
    writes+=done;
    if(done!=n || f.getWriteError()) { end_upload(); return EIO; }
    writing.received+=done;
    return 0;
}
int object_commit(const char *key,uint64_t tx,ObjectInfo &out) {
    if(!disk) return ENODEV;
    if(!valid(key) || !tx) return EINVAL;
    if(!active(key,tx)) {
        int err=resolve(key);
        if(err && err!=ENOENT) return err;
        if(err || reader.record.tx!=tx) return ESTALE;
        out=reader.record.info;
        return 0;
    }
    writing.activity=millis();
    if(writing.received!=writing.record.info.size) return EAGAIN;
    File &f=writing.file;
    char name[64]; path(name,key,writing.record.slot);
    int err=0;
    if(!f.sync() || !f.close() || !f.open(name,O_RDWR)) err=EIO;
    if(!err) err=verify(f,writing.record.info);
    if(!err) {
        uint8_t h[header_size];
        encode(h,key,writing.record);
        if(!f.seekSet(prefix) || f.write(h+prefix,header_size-prefix)!=header_size-prefix ||
           !f.sync() || !f.close()) err=EIO;
        // Even when synchronization reports an error the new seal could have
        // reached the card. Subsequent requests resolve its on-media state.
        forget_reader();
    }
    if(!err) out=writing.record.info;
    end_upload();
    return err;
}
int object_abort(const char *key,uint64_t tx) {
    if(!disk) return ENODEV;
    if(!valid(key) || !tx) return EINVAL;
    if(!active(key,tx)) return tx==aborted_tx && !strcmp(key,aborted_key) ? 0 : ESTALE;
    strcpy(aborted_key,key);
    aborted_tx=tx;
    end_upload();
    return 0;
}
void object_tick(uint32_t now_ms) {
    if(writing.record.tx && now_ms-writing.activity>=timeout_ms) end_upload();
}
uint64_t object_read_bytes() { return reads; }
uint64_t object_write_bytes() { return writes; }

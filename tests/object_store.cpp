// Native recovery and fault-injection test with a private filesystem directory.
#include "object_store.hpp"
#include <SdFat.h>
#include <esp_crc.h>
#include <array>
#include <cassert>
#include <cerrno>
#include <filesystem>
#include <fstream>
#include <string>
uint32_t test_time=0;
bool fail_sync=false;
static SdFs disk;

static void publish(const char *key,uint64_t tx,uint64_t expected,const std::string &data,ObjectInfo &out) {
    const uint32_t crc=esp_crc32_le(0,reinterpret_cast<const uint8_t*>(data.data()),data.size());
    assert(object_begin(key,tx,expected,data.size(),crc)==0);
    for(size_t off=0;off<data.size();off+=1024) {
        size_t n=std::min<size_t>(1024,data.size()-off);
        assert(object_write(key,tx,off,data.data()+off,n)==0);
    }
    assert(object_commit(key,tx,out)==0);
}
int main() {
    namespace fs=std::filesystem;
    auto old=fs::current_path();
    char tmp[]="/tmp/kura-object-test-XXXXXX";
    assert(mkdtemp(tmp));
    fs::current_path(tmp);
    fs::create_directories("KURA/objects");
    std::ofstream("KURA/objects/unrelated")<<"mine";
    assert(object_store_open(disk)==EEXIST);
    assert(fs::file_size("KURA/objects/unrelated")==4);
    fs::rename("KURA/objects","original");
    assert(object_store_open(disk)==0);
    assert(fs::exists("KURA/objects/OWNER.KUR"));
    ObjectInfo info{};
    assert(object_stat("bad/../key",info)==EINVAL);
    assert(object_stat("X",info)==EINVAL);
    assert(object_stat("object",info)==ENOENT);
    ObjectInfo empty;
    publish("empty",101,0,"",empty);
    assert(empty.size==0 && empty.crc32==0);
    std::string old_data="123456789", next(1221,'b');
    publish("object",1,0,old_data,info);
    assert(info.generation!=0 && info.crc32==0xcbf43926);
    uint64_t gen1=info.generation;
    assert(object_begin("object",2,0,1,0)==ESTALE);
    uint32_t crc=esp_crc32_le(0,reinterpret_cast<const uint8_t*>(next.data()),next.size());
    assert(object_begin("object",2,gen1,next.size(),crc)==0);
    assert(object_begin("object",2,gen1,next.size(),crc)==0);
    assert(object_begin("other",3,0,1,0)==EBUSY);
    assert(object_write("other",2,0,next.data(),1)==ESTALE);
    assert(object_write("object",2,1024,next.data()+1024,next.size()-1024)==EAGAIN);
    assert(object_commit("object",2,info)==EAGAIN);
    assert(object_write("object",2,0,next.data(),1024)==0);
    assert(object_write("object",2,0,next.data(),1024)==0);
    assert(object_write("object",2,0,"different",9)==EBADMSG);
    assert(object_write("object",2,1024,next.data()+1024,next.size()-1024)==0);
    char buf[64]={};
    assert(object_read("object",gen1,0,buf,9)==0 && std::string(buf,9)==old_data);
    assert(object_commit("object",2,info)==0 && info.generation!=gen1);
    auto gen2=info.generation;
    assert(object_begin("object",2,gen1,next.size(),crc)==0);
    assert(object_read("object",gen1,0,buf,1)==ESTALE);
    assert(object_write_bytes()>next.size());
    object_store_close(); assert(object_store_open(disk)==0);
    assert(object_commit("object",2,info)==0 && info.generation==gen2);
    assert(object_write("object",2,512,next.data()+512,512)==0);
    assert(object_read_bytes()>=next.size()+512);
    assert(object_begin("object",3,gen2,1,42)==0);
    assert(object_write("object",3,0,"x",1)==0);
    assert(object_commit("object",3,info)==EBADMSG);
    assert(object_stat("object",info)==0 && info.generation==gen2);
    assert(object_begin("object",4,gen2,0,0)==0);
    fail_sync=true;
    assert(object_commit("object",4,info)==EIO);
    assert(object_stat("object",info)==0 && info.generation==gen2);
    assert(object_begin("object",5,gen2,0,0)==0);
    test_time+=60001; object_tick(test_time);
    assert(object_commit("object",5,info)==ESTALE);
    assert(object_begin("object",6,gen2,0,0)==0);
    object_store_close(); assert(object_store_open(disk)==0);
    assert(object_commit("object",6,info)==ESTALE);
    assert(object_stat("object",info)==0 && info.generation==gen2);
    assert(object_begin("object",7,gen2,0,0)==0);
    assert(object_abort("other",7)==ESTALE);
    assert(object_abort("object",7)==0 && object_abort("object",7)==0);
    publish("object",8,gen2,"third",info);
    const uint64_t broken=info.generation;
    object_store_close();
    fs::resize_file("KURA/objects/k_object.a",513);
    assert(object_store_open(disk)==0);
    assert(object_stat("object",info)==0 && info.generation==gen2);
    publish("object",9,gen2,"recovered",info);
    assert(info.generation>broken);
    assert(object_begin("object",9,gen2,9,info.crc32)==0);
    assert(object_read("object",broken,0,buf,1)==ESTALE);
    // An interrupted first allocation can leave a zero-length sibling slot.
    // Keep the committed value readable and refuse to overwrite unowned data.
    publish("reserved",201,0,"safe",info);
    object_store_close();
    std::ofstream("KURA/objects/k_reserved.b");
    assert(object_store_open(disk)==0);
    assert(object_stat("reserved",info)==0 && info.size==4);
    assert(object_begin("reserved",202,info.generation,0,0)==EEXIST);
    assert(fs::file_size("KURA/objects/k_reserved.b")==0);
    std::ofstream("KURA/objects/k_collision.a")<<"private, not a Kura slot";
    assert(object_begin("collision",99,0,0,0)==EEXIST);
    assert(fs::file_size("KURA/objects/k_collision.a")==24);
    publish("fm1i-clipper",301,0,"image",info);
    publish("fm1c-clipper",302,0,"cover",info);
    publish("fm1p-clipper",303,0,"profile",info);
    object_store_close();
    assert(fs::file_size("KURA/firmware/clipper/image.a")==517);
    assert(fs::file_size("KURA/firmware/clipper/cover.a")==517);
    assert(fs::file_size("KURA/firmware/clipper/profile.a")==519);
    assert(object_store_open(disk)==0);
    assert(object_stat("fm1p-clipper",info)==0 && info.size==7);
    assert(object_stat("object",info)==0 && info.size==9);
    publish("fm1i-x0x",304,0,"new image",info);
    object_store_close();
    assert(fs::exists("KURA/firmware/x0x/image.a"));
    fs::current_path(old);
    fs::remove_all(tmp);
}

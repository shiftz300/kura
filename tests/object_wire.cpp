// Build with firmware/cyd-node/object_wire.cpp and -Iinclude -Ifirmware/cyd-node.
// macOS uses system CommonCrypto. On Linux link with -lcrypto.
#include "object_wire.hpp"
#include "object_store.hpp"
#include "kura/range_wire.h"
#include <algorithm>
#include <array>
#include <cassert>
#include <cerrno>
#include <cstring>
#include <vector>

#if defined(__APPLE__)
#include <CommonCrypto/CommonHMAC.h>
#else
#include <openssl/hmac.h>
#endif

using Bytes = std::vector<uint8_t>;
const std::array<uint8_t,32> secret = [] {
    std::array<uint8_t,32> s{};
    for (unsigned i=0; i<s.size(); ++i) s[i]=i;
    return s;
}();
unsigned calls[7] = {};
int store_error;
ObjectActivity activity;

int object_stat(const char *key, ObjectInfo &out) {
    assert(!strcmp(key,"x"));
    ++calls[1]; out={4,11,0x11223344}; return store_error;
}
int object_read(const char *key,uint64_t gen,uint64_t off,void *dst,size_t len) {
    assert(!strcmp(key,"x") && gen==4 && off==5 && len==6);
    ++calls[2]; memcpy(dst,"kow123",len); return store_error;
}
int object_begin(const char *key,uint64_t tx,uint64_t gen,uint64_t size,uint32_t crc) {
    assert(!strcmp(key,"x") && tx==12 && gen==4 && size==10 && crc==0x11223344);
    ++calls[3]; return store_error;
}
int object_write(const char *key,uint64_t tx,uint64_t off,const void *src,size_t len) {
    assert(!strcmp(key,"x") && tx==12 && off==1 && len==3 && !memcmp(src,"123",3));
    ++calls[4]; return store_error;
}
int object_commit(const char *key,uint64_t tx,ObjectInfo &out) {
    assert(!strcmp(key,"x") && tx==12);
    ++calls[5]; out={5,10,0x11223344}; return store_error;
}
int object_abort(const char *key,uint64_t tx) {
    assert(!strcmp(key,"x") && tx==12);
    ++calls[6]; return store_error;
}

Bytes mac(const Bytes &bytes) {
    Bytes full(32);
#if defined(__APPLE__)
    CCHmac(kCCHmacAlgSHA256,secret.data(),32,bytes.data(),bytes.size(),full.data());
#else
    unsigned n=0;
    assert(HMAC(EVP_sha256(),secret.data(),32,bytes.data(),bytes.size(),full.data(),&n) && n==32);
#endif
    full.resize(16);
    return full;
}
Bytes sign(Bytes body) {
    auto digest=mac(body);
    body.insert(body.end(),digest.begin(),digest.end());
    return body;
}
Bytes request(uint8_t op,uint64_t tx=0,uint64_t gen=0,uint64_t arg=0,uint32_t crc=0,Bytes data={}) {
    Bytes body(49,0);
    memcpy(body.data(),"KOW1",4);
    body[4]=op; body[6]=1; body[48]='x';
    kura_be_store(body.data()+8,8,0x1122334455667788ULL);
    kura_be_store(body.data()+16,8,tx);
    kura_be_store(body.data()+24,8,gen);
    kura_be_store(body.data()+32,8,arg);
    kura_be_store(body.data()+40,4,crc);
    kura_be_store(body.data()+44,2,data.size());
    body.insert(body.end(),data.begin(),data.end());
    return body;
}
Bytes dispatch(const Bytes &p,size_t cap=KOW1_MAX_PACKET) {
    Bytes out(cap+1,0x9a);
    size_t n=object_dispatch(secret.data(),p.data(),p.size(),out.data(),cap,&activity);
    assert(n<=cap && out.back()==0x9a);
    out.resize(n);
    return out;
}
Bytes response(const Bytes &body,uint8_t status=0) {
    Bytes out=dispatch(sign(body));
    assert(out.size()>=65);
    Bytes unsigned_reply(out.begin(),out.end()-16);
    auto tag=mac(unsigned_reply);
    assert(std::equal(tag.begin(),tag.end(),out.end()-16));
    assert(unsigned_reply[4]==(body[4]|0x80) && unsigned_reply[5]==status);
    assert(!memcmp(&out[8],&body[8],16) && out[48]==body[48]);
    if (status) {
        assert(out.size()==65);
        assert(std::all_of(out.begin()+24,out.begin()+48,[](uint8_t b){return b==0;}));
    }
    return unsigned_reply;
}

int main() {
    auto stat=request(1);
    // Independently generated with Python's hmac.digest(key, header+b'x', 'sha256').
    const Bytes expected={0x0f,0x86,0x0a,0x30,0xc7,0xc9,0x02,0x05,0x79,0x19,0xe8,0x0c,0x4b,0xdf,0xdc,0x08};
    assert(mac(stat)==expected);
    auto pkt=sign(stat);
    for (size_t i=0; i<pkt.size(); ++i) {
        auto corrupt=pkt; corrupt[i]^=0x40;
        assert(dispatch(corrupt).empty() && activity.operation == IoOperation::None);
    }
    for (size_t n=0; n<pkt.size(); ++n)
        assert(dispatch(Bytes(pkt.begin(),pkt.begin()+n)).empty());
    assert(dispatch(pkt,pkt.size()-1).empty() && calls[1]==0);
    auto s=response(stat);
    assert(kura_be_load(s.data()+24,8)==4 && kura_be_load(s.data()+32,8)==11);
    assert(dispatch(sign(s)).empty());
    auto read=request(2,0,4,5,6);
    assert(dispatch(sign(read),70).empty() && calls[2]==0);
    auto r=response(read);
    assert(activity.operation == IoOperation::Read && !strcmp(activity.name, "x"));
    assert(r.size()==55 && kura_be_load(r.data()+44,2)==6 && !memcmp(&r[49],"kow123",6));
    response(request(3,12,4,10,0x11223344));
    auto write=request(4,12,0,1,0,{'1','2','3'});
    auto w=response(write);
    assert(kura_be_load(w.data()+32,8)==4 && w==response(write));
    assert(activity.operation == IoOperation::None);
    auto c=response(request(5,12));
    assert(activity.operation == IoOperation::Write && !strcmp(activity.name, "x"));
    assert(kura_be_load(c.data()+24,8)==5 && kura_be_load(c.data()+32,8)==10);
    response(request(6,12));

    for (const auto &e : {std::make_pair(ENOENT,2),{EBUSY,3},{ESTALE,4},{EAGAIN,5},
                          {EBADMSG,6},{EIO,7},{EFBIG,8},{ENOSPC,9}}) {
        store_error=e.first; response(stat,e.second);
    }
    store_error=EIO;
    response(read,7);
    assert(activity.operation == IoOperation::None);
    response(request(5,12),7);
    assert(activity.operation == IoOperation::None);
    store_error=0;
    std::array<unsigned,7> before;
    std::copy_n(calls,7,before.begin());
    for (unsigned i : {5,7,46,47}) {
        auto malformed=stat; malformed[i]=1; response(malformed,1);
    }
    for (uint8_t bad : std::array<uint8_t,5>{0,'.','/','A',127}) {
        auto name=stat; name.back()=bad; response(name,1);
    }
    for (auto bad : {request(99),request(1,4),request(2,0,0,1,3),request(2,0,4,1,1025),
                     request(4,12,0,0),request(3,0),request(3,12,4,0,123),
                     request(5,12,0,0,0,{1}),request(6,12,1)}) response(bad,1);
    response(request(2,0,4,UINT64_MAX,3),8);
    response(request(4,12,0,UINT64_MAX,0,{1}),8);
    response(request(3,12,4,1+(16u<<20),0x11223344),8);
    assert(std::equal(before.begin(),before.end(),calls));
}

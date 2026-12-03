#include "object_wire.hpp"
#include "object_store.hpp"
#include "kura/range_wire.h"
#include <errno.h>
#include <string.h>

#if defined(ARDUINO_ARCH_ESP32)
extern "C" {
#include <mbedtls/constant_time.h>
}
#include <mbedtls/md.h>
#include <mbedtls/platform_util.h>
#elif defined(__APPLE__)
#include <CommonCrypto/CommonHMAC.h>
#else
#include <openssl/crypto.h>
#include <openssl/hmac.h>
#endif

namespace {
constexpr uint64_t limit = 16u << 20;
enum Op : uint8_t { Stat=1, Read, Begin, Write, Commit, Abort };
enum Status : uint8_t { Ok, Invalid, Missing, Busy, Stale, Retry, Integrity, Io, TooLarge, NoSpace };

bool tag(const uint8_t *secret, const uint8_t *data, size_t n, uint8_t out[KOW1_TAG]) {
    uint8_t full[32];
#if defined(ARDUINO_ARCH_ESP32)
    const auto *sha = mbedtls_md_info_from_type(MBEDTLS_MD_SHA256);
    if (!sha || mbedtls_md_hmac(sha, secret, 32, data, n, full)) return false;
#elif defined(__APPLE__)
    CCHmac(kCCHmacAlgSHA256, secret, 32, data, n, full);
#else
    unsigned bytes = 0;
    if (!HMAC(EVP_sha256(), secret, 32, data, n, full, &bytes) || bytes != sizeof(full)) return false;
#endif
    memcpy(out, full, KOW1_TAG);
#if defined(ARDUINO_ARCH_ESP32)
    mbedtls_platform_zeroize(full, sizeof(full));
#endif
    return true;
}
bool valid_tag(const uint8_t *secret, const uint8_t *p, size_t n) {
    uint8_t want[KOW1_TAG];
    if (!tag(secret, p, n, want)) return false;
#if defined(ARDUINO_ARCH_ESP32)
    return mbedtls_ct_memcmp(want,p+n,KOW1_TAG) == 0;
#elif defined(__APPLE__)
    return timingsafe_bcmp(want,p+n,KOW1_TAG) == 0;
#else
    return CRYPTO_memcmp(want,p+n,KOW1_TAG) == 0;
#endif
}
bool valid_name(const uint8_t *p, size_t n) {
    for (size_t i=0; i<n; ++i) {
        uint8_t c = p[i];
        if (!((c>='a' && c<='z') || (c>='0' && c<='9') || c=='_' || c=='-')) return false;
    }
    return true;
}
Status status_of(int e) {
    switch (e) {
    case 0: return Ok;
    case EINVAL: case ERANGE: return Invalid;
    case ENOENT: return Missing;
    case EBUSY: return Busy;
    case ESTALE: return Stale;
    case EAGAIN: return Retry;
    case EBADMSG: return Integrity;
    case EFBIG: case EOVERFLOW: return TooLarge;
    case ENOSPC: return NoSpace;
    default: return Io;
    }
}
}

size_t object_dispatch(const uint8_t secret[32], const uint8_t *p, size_t n,
                       uint8_t *out, size_t capacity, ObjectActivity *activity) {
    if (activity) *activity = {};
    if (!secret || !p || !out || n<KOW1_HEADER+KOW1_TAG || n>KOW1_MAX_PACKET ||
        memcmp(p,"KOW1",4) != 0 || (p[4]&0x80)) return 0;
    const uint8_t op = p[4], key_len = p[6];
    const size_t len = kura_be_load(p+44,2);
    const size_t base = KOW1_HEADER+key_len;
    if (!key_len || key_len>KOW1_KEY_MAX || len>KOW1_PAYLOAD_MAX ||
        n != base+len+KOW1_TAG || capacity < base+KOW1_TAG || !valid_tag(secret,p,n-KOW1_TAG))
        return 0;

    const uint64_t id = kura_be_load(p+8,8), tx = kura_be_load(p+16,8);
    const uint64_t generation = kura_be_load(p+24,8), arg = kura_be_load(p+32,8);
    const uint32_t crc = kura_be_load(p+40,4);
    char key[KOW1_KEY_MAX+1];
    memcpy(key,p+KOW1_HEADER,key_len);
    key[key_len]=0;
    Status status = Invalid;
    ObjectInfo result{};
    size_t data_size = 0;
    if (id && !p[5] && !p[7] && !p[46] && !p[47] && valid_name(p+KOW1_HEADER,key_len)) {
        switch (op) {
        case Stat:
            if (!tx && !generation && !arg && !crc && !len)
                status = status_of(object_stat(key,result));
            break;
        case Read:
            if (!tx && generation && !len && crc && crc<=KOW1_PAYLOAD_MAX) {
                if (arg > limit || crc > limit-arg) { status=TooLarge; break; }
                if (capacity-base-KOW1_TAG < crc) return 0;
                status = status_of(object_read(key,generation,arg,out+base,crc));
                if (status == Ok) {
                    data_size=crc;
                    result.generation=generation;
                    result.size=arg;
                }
            }
            break;
        case Begin:
            if (tx && !len) {
                if (arg>limit) status=TooLarge;
                else if (arg || !crc) status=status_of(object_begin(key,tx,generation,arg,crc));
            }
            break;
        case Write:
            if (tx && !generation && !crc && len) {
                if (arg > limit || len > limit-arg) { status=TooLarge; break; }
                status=status_of(object_write(key,tx,arg,p+base,len));
                if (status==Ok) result.size=arg+len;
            }
            break;
        case Commit:
            if (tx && !generation && !arg && !crc && !len)
                status=status_of(object_commit(key,tx,result));
            break;
        case Abort:
            if (tx && !generation && !arg && !crc && !len)
                status=status_of(object_abort(key,tx));
            break;
        }
    }
    if (status != Ok) result = {};
    memcpy(out,p,base);
    out[4]=op|0x80;
    out[5]=status;
    out[7]=out[46]=out[47]=0;
    kura_be_store(out+24,8,result.generation);
    kura_be_store(out+32,8,result.size);
    kura_be_store(out+40,4,result.crc32);
    kura_be_store(out+44,2,data_size);
    const size_t body = base+data_size;
    if (!tag(secret,out,body,out+body)) return 0;
    if (activity && status == Ok && (op == Read || op == Commit)) {
        activity->operation = op == Read ? IoOperation::Read : IoOperation::Write;
        memcpy(activity->name, key, key_len + 1);
    }
    return body+KOW1_TAG;
}

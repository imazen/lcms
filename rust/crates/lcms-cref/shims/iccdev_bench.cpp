// Optional C++ benchmark shim for ICC's reference `iccDEV` (`IccProfLib`).
// Compiled only when `LCMS_BENCH_ICCDEV_SRC` and `LCMS_BENCH_ICCDEV_LIB` are
// set in the environment when building `lcms-cref`.

#include "IccCmm.h"
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <vector>

namespace {

struct IccDevHandle {
    std::vector<icUInt8Number> src_mem;
    std::vector<icUInt8Number> dst_mem;
    CIccCmm cmm;
    std::vector<icFloatNumber> scratch_in;
    std::vector<icFloatNumber> scratch_out;

    IccDevHandle() : cmm(icSigUnknownData, icSigUnknownData, true) {}
};

inline uint8_t f32_to_u8(float v) {
    if (v <= 0.0f) return 0;
    if (v >= 1.0f) return 255;
    return static_cast<uint8_t>(v * 255.0f + 0.5f);
}

inline uint16_t f32_to_u16(float v) {
    if (v <= 0.0f) return 0;
    if (v >= 1.0f) return 65535;
    return static_cast<uint16_t>(v * 65535.0f + 0.5f);
}

} // namespace

extern "C" {

void *iccdev_cmm_create(const uint8_t *src, uint32_t src_len,
                        const uint8_t *dst, uint32_t dst_len,
                        int32_t intent, int32_t interp) {
    auto *h = new (std::nothrow) IccDevHandle();
    if (!h) return nullptr;
    h->src_mem.assign(src, src + src_len);
    h->dst_mem.assign(dst, dst + dst_len);
    auto ri = static_cast<icRenderingIntent>(intent);
    auto ip = static_cast<icXformInterp>(interp);
    if (h->cmm.AddXform(h->src_mem.data(), src_len, ri, ip) != icCmmStatOk) {
        delete h;
        return nullptr;
    }
    if (h->cmm.AddXform(h->dst_mem.data(), dst_len, ri, ip) != icCmmStatOk) {
        delete h;
        return nullptr;
    }
    if (h->cmm.Begin(true, false) != icCmmStatOk) {
        delete h;
        return nullptr;
    }
    return h;
}

void iccdev_cmm_destroy(void *ptr) {
    delete static_cast<IccDevHandle *>(ptr);
}

void iccdev_cmm_apply_f32(void *ptr, const float *src, float *dst,
                          uint32_t npix, int32_t src_ch, int32_t dst_ch) {
    auto *h = static_cast<IccDevHandle *>(ptr);
    if (dst_ch == 3) {
        h->cmm.Apply(dst, src, npix);
        return;
    }
    // RGBA -> RGBA: pack 3 color channels, apply batch, unpack + copy alpha.
    h->scratch_in.resize(static_cast<size_t>(npix) * 3);
    h->scratch_out.resize(static_cast<size_t>(npix) * 3);
    for (uint32_t i = 0; i < npix; ++i) {
        h->scratch_in[i * 3 + 0] = src[i * src_ch + 0];
        h->scratch_in[i * 3 + 1] = src[i * src_ch + 1];
        h->scratch_in[i * 3 + 2] = src[i * src_ch + 2];
    }
    h->cmm.Apply(h->scratch_out.data(), h->scratch_in.data(), npix);
    for (uint32_t i = 0; i < npix; ++i) {
        dst[i * 4 + 0] = h->scratch_out[i * 3 + 0];
        dst[i * 4 + 1] = h->scratch_out[i * 3 + 1];
        dst[i * 4 + 2] = h->scratch_out[i * 3 + 2];
        dst[i * 4 + 3] = src[i * src_ch + 3];
    }
}

void iccdev_cmm_apply_u8(void *ptr, const uint8_t *src, uint8_t *dst,
                         uint32_t npix, int32_t src_ch, int32_t dst_ch) {
    auto *h = static_cast<IccDevHandle *>(ptr);
    const int32_t in_color = (dst_ch == 4) ? 3 : src_ch;
    h->scratch_in.resize(static_cast<size_t>(npix) * in_color);
    h->scratch_out.resize(static_cast<size_t>(npix) * 3);
    constexpr float inv255 = 1.0f / 255.0f;
    for (uint32_t i = 0; i < npix; ++i) {
        for (int32_t c = 0; c < in_color; ++c) {
            h->scratch_in[i * in_color + c] = src[i * src_ch + c] * inv255;
        }
    }
    h->cmm.Apply(h->scratch_out.data(), h->scratch_in.data(), npix);
    for (uint32_t i = 0; i < npix; ++i) {
        dst[i * dst_ch + 0] = f32_to_u8(h->scratch_out[i * 3 + 0]);
        dst[i * dst_ch + 1] = f32_to_u8(h->scratch_out[i * 3 + 1]);
        dst[i * dst_ch + 2] = f32_to_u8(h->scratch_out[i * 3 + 2]);
        if (dst_ch == 4) {
            dst[i * 4 + 3] = src[i * src_ch + 3];
        }
    }
}

void iccdev_cmm_apply_u16(void *ptr, const uint16_t *src, uint16_t *dst,
                          uint32_t npix, int32_t src_ch, int32_t dst_ch) {
    auto *h = static_cast<IccDevHandle *>(ptr);
    const int32_t in_color = (dst_ch == 4) ? 3 : src_ch;
    h->scratch_in.resize(static_cast<size_t>(npix) * in_color);
    h->scratch_out.resize(static_cast<size_t>(npix) * 3);
    constexpr float inv65535 = 1.0f / 65535.0f;
    for (uint32_t i = 0; i < npix; ++i) {
        for (int32_t c = 0; c < in_color; ++c) {
            h->scratch_in[i * in_color + c] = src[i * src_ch + c] * inv65535;
        }
    }
    h->cmm.Apply(h->scratch_out.data(), h->scratch_in.data(), npix);
    for (uint32_t i = 0; i < npix; ++i) {
        dst[i * dst_ch + 0] = f32_to_u16(h->scratch_out[i * 3 + 0]);
        dst[i * dst_ch + 1] = f32_to_u16(h->scratch_out[i * 3 + 1]);
        dst[i * dst_ch + 2] = f32_to_u16(h->scratch_out[i * 3 + 2]);
        if (dst_ch == 4) {
            dst[i * 4 + 3] = src[i * src_ch + 3];
        }
    }
}

} // extern "C"

// Windows D3D11 GPU enhancement engine:
// - Native D3D11 HLSL ArtCNN-C4F16 Neural Shader SR (zero external DLL)
// - Dynamic ONNX Runtime SR & RIFE VFI (DirectML / TensorRT / CUDA / CPU)
// - NVIDIA RTX VSR / TrueHDR, Intel VPE VSR, AMD FSR 1.0 (EASU+RCAS), CAS
// - Perceptual ITM AutoHDR
// - 3-Level Coarse-to-Fine Pyramid GPU Optical-Flow with monotonic frame selector
// MIT OR Apache-2.0.
#include "d3d11_enhance.h"
#include "ort_enhance.h"
#include <d3d10.h>
#include <d3d11_1.h>
#include <d3dcompiler.h>
#include <dxgi.h>
#include <wrl/client.h>
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <memory>
#include <stdexcept>
#include <string>
#include <unordered_map>
#include <vector>

using Microsoft::WRL::ComPtr;

namespace {

struct SrwMutex {
    SRWLOCK lock = SRWLOCK_INIT;
};
struct SrwLock {
    SrwMutex& m;
    explicit SrwLock(SrwMutex& mu) : m(mu) { AcquireSRWLockExclusive(&m.lock); }
    ~SrwLock() { ReleaseSRWLockExclusive(&m.lock); }
};

constexpr uint32_t kVendorNvidia = 0x10DE;
constexpr uint32_t kVendorAmd = 0x1002;
constexpr uint32_t kVendorIntel = 0x8086;
constexpr size_t kArtCnnPackedFloats = 12340;
constexpr size_t kArtCnnFloat4Count = kArtCnnPackedFloats / 4; // 3085

// Process-wide shader bytecode cache so each HLSL entry is compiled at most once.
struct ShaderBlobCache {
    SrwMutex mu;
    std::unordered_map<std::string, std::vector<uint8_t>> blobs;
};

ShaderBlobCache g_shader_cache;

const std::vector<uint8_t>* get_or_compile_shader_blob(
    const char* src,
    size_t src_len,
    const char* entry,
    const char* target,
    UINT flags) {
    std::string key = std::string(entry) + ":" + target;
    {
        SrwLock lock(g_shader_cache.mu);
        auto it = g_shader_cache.blobs.find(key);
        if (it != g_shader_cache.blobs.end()) {
            return it->second.empty() ? nullptr : &it->second;
        }
    }
    ComPtr<ID3DBlob> blob, err;
    HRESULT hr = D3DCompile(src, src_len, nullptr, nullptr, nullptr,
                            entry, target, flags, 0, &blob, &err);
    std::vector<uint8_t> bytes;
    if (SUCCEEDED(hr) && blob && blob->GetBufferSize() > 0) {
        const auto* p = static_cast<const uint8_t*>(blob->GetBufferPointer());
        bytes.assign(p, p + blob->GetBufferSize());
    } else if (err) {
        std::fprintf(stderr, "eclipse-enhance shader %s failed: %.*s\n",
                     entry, (int)err->GetBufferSize(), (const char*)err->GetBufferPointer());
    }
    SrwLock lock(g_shader_cache.mu);
    auto& slot = g_shader_cache.blobs[key];
    if (slot.empty() && !bytes.empty()) {
        slot = std::move(bytes);
    }
    return slot.empty() ? nullptr : &slot;
}

// Process-wide hot-reloadable AI asset configuration under `<app_dir>/ai/`.
struct GlobalAiConfig {
    SrwMutex mu;
    uint64_t generation = 0;
    std::string runtime_path;
    std::string sr_model_path;
    std::string vfi_model_path;
    std::string cache_dir;
    std::vector<float> artcnn_weights;
};

GlobalAiConfig g_ai_cfg;

// Driver-private D3D11 VideoProcessor extension GUIDs (same ABI as Chromium / VLC).
constexpr GUID kNvidiaPPEInterfaceGUID = {
    0xd43ce1b3, 0x1f4b, 0x48ac, {0xba, 0xee, 0xc3, 0xc2, 0x53, 0x75, 0xe6, 0xf7}
};
constexpr GUID kNvidiaTrueHDRInterfaceGUID = {
    0xfdd62bb4, 0x620b, 0x4fd7, {0x9a, 0xb3, 0x1e, 0x59, 0xd0, 0xd5, 0x44, 0xb3}
};
constexpr GUID kIntelVpeInterfaceGUID = {
    0xedd1d4b9, 0x8659, 0x4cbc, {0xa4, 0xd6, 0x98, 0x31, 0xa2, 0x16, 0x3a, 0xc3}
};

constexpr UINT kNvidiaExtVersionV1 = 0x1;
constexpr UINT kNvidiaExtMethodSuperResolution = 0x2;
constexpr UINT kNvidiaExtVersionV4 = 0x4;
constexpr UINT kNvidiaExtMethodTrueHDR = 0x3;

constexpr UINT kIntelVpeFnVersion = 0x01;
constexpr UINT kIntelVpeFnMode = 0x20;
constexpr UINT kIntelVpeFnScaling = 0x37;
constexpr UINT kIntelVpeVersion3 = 0x0003;
constexpr UINT kIntelVpeModePreproc = 0x01;
constexpr UINT kIntelVpeScalingSuperResolution = 0x02;

struct NvidiaStreamExt {
    UINT version;
    UINT method;
    UINT enable;
};

struct IntelVpeExt {
    UINT function;
    void* param;
};

struct alignas(16) ShaderParams {
    float src_size[4]; // src_w, src_h, 1/src_w, 1/src_h
    float dst_size[4]; // dst_w, dst_h, 1/dst_w, 1/dst_h
    float options[4];  // sharpness / layer_base, sdr_white_nits, peak_nits, saturation
    float fg[4];       // alpha, search_radius, is_hdr_input, has_coarse_mv
};

// Core enhancement + 3-level pyramid optical-flow shaders (Feature Level 11_0).
const char kEnhanceHlsl[] = R"(
Texture2D<float4> tex0 : register(t0);
Texture2D<float4> tex1 : register(t1);
Texture2D<float4> tex2 : register(t2);
SamplerState linear_samp : register(s0);
SamplerState point_samp : register(s1);

cbuffer EnhanceCB : register(b0) {
    float4 src_size; // x=w, y=h, z=1/w, w=1/h
    float4 dst_size; // x=w, y=h, z=1/w, w=1/h
    float4 options;  // x=sharpness, y=sdr_white_nits, z=peak_nits, w=saturation
    float4 fg;       // x=alpha, y=search_radius, z=is_hdr_input, w=has_coarse_mv
};

float4 vs_full(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
}

float luma709(float3 c) {
    return dot(c, float3(0.2126, 0.7152, 0.0722));
}

float3 srgb_to_linear(float3 c) {
    c = saturate(c);
    return lerp(c / 12.92, pow((c + 0.055) / 1.055, 2.4), step(0.04045, c));
}

// -----------------------------------------------------------------------------
// Pass 1: AMD FSR 1.0 style Edge-Adaptive Spatial Upsampling (EASU)
// -----------------------------------------------------------------------------
void easu_dir(inout float2 dir, inout float len, float2 pp,
              float b, float c, float e, float f, float g, float h, float i, float j, float k, float l, float n, float o) {
    float w0 = (1.0 - pp.x) * (1.0 - pp.y);
    float w1 = pp.x * (1.0 - pp.y);
    float w2 = (1.0 - pp.x) * pp.y;
    float w3 = pp.x * pp.y;

    float2 d0 = float2(g - e, j - b);
    float l0 = saturate(max(abs(g - f) + abs(f - e), abs(j - f) + abs(f - b)) / max(max(max(g, e), max(j, b)) - min(min(g, e), min(j, b)), 1e-4));
    float2 d1 = float2(h - f, k - c);
    float l1 = saturate(max(abs(h - g) + abs(g - f), abs(k - g) + abs(g - c)) / max(max(max(h, f), max(k, c)) - min(min(h, f), min(k, c)), 1e-4));
    float2 d2 = float2(k - i, n - f);
    float l2 = saturate(max(abs(k - j) + abs(j - i), abs(n - j) + abs(j - f)) / max(max(max(k, i), max(n, f)) - min(min(k, i), min(n, f)), 1e-4));
    float2 d3 = float2(l - j, o - g);
    float l3 = saturate(max(abs(l - k) + abs(k - j), abs(o - k) + abs(k - g)) / max(max(max(l, j), max(o, g)) - min(min(l, j), min(o, g)), 1e-4));

    dir += d0 * w0 + d1 * w1 + d2 * w2 + d3 * w3;
    len += l0 * l0 * w0 + l1 * l1 * w1 + l2 * l2 * w2 + l3 * l3 * w3;
}

float easu_weight(float2 offset, float2 dir, float2 scale, float lob, float clp) {
    float2 v = float2(dot(offset, dir), dot(offset, float2(-dir.y, dir.x))) * scale;
    float d2 = min(dot(v, v), clp);
    float wB = 0.4 * d2 - 1.0;
    float wA = lob * d2 - 1.0;
    wB *= wB;
    wA *= wA;
    wB = 1.5625 * wB - 0.5625;
    return wB * wA;
}

float4 ps_fsr1_easu(float4 pos : SV_Position) : SV_Target {
    float2 pp = pos.xy * dst_size.zw * src_size.xy - 0.5;
    float2 fp = floor(pp);
    float2 frac_p = pp - fp;
    float2 base = (fp + 0.5) * src_size.zw;
    float2 inv = src_size.zw;

    float3 cb = tex0.SampleLevel(point_samp, base + float2( 0, -1) * inv, 0).rgb;
    float3 cc = tex0.SampleLevel(point_samp, base + float2( 1, -1) * inv, 0).rgb;
    float3 ce = tex0.SampleLevel(point_samp, base + float2(-1,  0) * inv, 0).rgb;
    float3 cf = tex0.SampleLevel(point_samp, base + float2( 0,  0) * inv, 0).rgb;
    float3 cg = tex0.SampleLevel(point_samp, base + float2( 1,  0) * inv, 0).rgb;
    float3 ch = tex0.SampleLevel(point_samp, base + float2( 2,  0) * inv, 0).rgb;
    float3 ci = tex0.SampleLevel(point_samp, base + float2(-1,  1) * inv, 0).rgb;
    float3 cj = tex0.SampleLevel(point_samp, base + float2( 0,  1) * inv, 0).rgb;
    float3 ck = tex0.SampleLevel(point_samp, base + float2( 1,  1) * inv, 0).rgb;
    float3 cl = tex0.SampleLevel(point_samp, base + float2( 2,  1) * inv, 0).rgb;
    float3 cn = tex0.SampleLevel(point_samp, base + float2( 0,  2) * inv, 0).rgb;
    float3 co = tex0.SampleLevel(point_samp, base + float2( 1,  2) * inv, 0).rgb;

    float2 dir = 0.0;
    float len = 0.0;
    easu_dir(dir, len, frac_p,
             luma709(cb), luma709(cc), luma709(ce), luma709(cf), luma709(cg), luma709(ch),
             luma709(ci), luma709(cj), luma709(ck), luma709(cl), luma709(cn), luma709(co));

    float dir_len = dot(dir, dir);
    if (dir_len < 1e-6) {
        dir = float2(1.0, 0.0);
    } else {
        dir *= rsqrt(dir_len);
    }
    len = saturate(len) * 0.5;
    len *= len;

    float stretch = (dir.x * dir.x + dir.y * dir.y) / max(abs(dir.x), abs(dir.y));
    float2 aniso = float2(1.0 + (stretch - 1.0) * len, 1.0 - 0.5 * len);
    float lob = 0.5 + ((1.0 / 4.0 - 0.04) - 0.5) * len;
    float clp = 1.0 / lob;

    float3 min4 = min(min(cf, cg), min(cj, ck));
    float3 max4 = max(max(cf, cg), max(cj, ck));

    float3 acc = 0.0;
    float wsum = 0.0;
    #define TAP(c, ox, oy) { float w = easu_weight(float2(ox, oy) - frac_p, dir, aniso, lob, clp); acc += (c) * w; wsum += w; }
    TAP(cb,  0, -1); TAP(cc,  1, -1);
    TAP(ce, -1,  0); TAP(cf,  0,  0); TAP(cg,  1,  0); TAP(ch,  2,  0);
    TAP(ci, -1,  1); TAP(cj,  0,  1); TAP(ck,  1,  1); TAP(cl,  2,  1);
    TAP(cn,  0,  2); TAP(co,  1,  2);
    #undef TAP

    float3 result = clamp(acc / max(wsum, 1e-5), min4, max4);
    return float4(result, 1.0);
}

// -----------------------------------------------------------------------------
// Pass 2: AMD RCAS / CAS Contrast-Adaptive Sharpening (5-tap anti-ringing)
// -----------------------------------------------------------------------------
float4 ps_rcas_cas(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float2 inv = src_size.zw;
    float3 e = tex0.SampleLevel(linear_samp, uv, 0).rgb;
    if (options.x <= 0.01) {
        return float4(e, 1.0);
    }
    float3 b = tex0.SampleLevel(linear_samp, uv + float2( 0, -1) * inv, 0).rgb;
    float3 d = tex0.SampleLevel(linear_samp, uv + float2(-1,  0) * inv, 0).rgb;
    float3 f = tex0.SampleLevel(linear_samp, uv + float2( 1,  0) * inv, 0).rgb;
    float3 h = tex0.SampleLevel(linear_samp, uv + float2( 0,  1) * inv, 0).rgb;

    float3 mn = min(min(min(b, d), min(f, h)), e);
    float3 mx = max(max(max(b, d), max(f, h)), e);
    float3 amp = sqrt(saturate(min(mn, max(1.0 - mx, 0.0)) / max(mx, 1e-4)));
    float peak = -1.0 / lerp(8.0, 5.0, saturate(options.x));
    float3 w = amp * peak;
    float3 rcp = 1.0 / (1.0 + 4.0 * w);
    float3 sharp = saturate(((b + d + f + h) * w + e) * rcp);
    if (fg.z > 0.5) {
        sharp = max(((b + d + f + h) * w + e) * rcp, 0.0);
    }
    return float4(sharp, 1.0);
}

// -----------------------------------------------------------------------------
// Pass 3: Perceptual SDR -> scRGB HDR Inverse Tone Mapping
// -----------------------------------------------------------------------------
float4 ps_auto_hdr_itm(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float3 srgb = tex0.SampleLevel(linear_samp, uv, 0).rgb;
    float3 lin = srgb_to_linear(srgb);
    float sdr_white = clamp(options.y, 80.0, 500.0);
    float peak = clamp(options.z, sdr_white, 2000.0);
    float headroom = max(peak / sdr_white, 1.0);

    float luma = max(luma709(lin), 0.0);
    float knee = 0.55;
    float expanded = luma;
    if (luma > knee) {
        float t = saturate((luma - knee) / (1.0 - knee));
        float boost = 1.0 + (headroom - 1.0) * t * t * (2.0 - t);
        expanded = luma * boost;
    }
    float scale = (luma > 1e-5) ? (expanded / luma) : 1.0;
    float sat = clamp(options.w, 0.8, 1.4);
    float3 boosted = lin * scale;
    float3 out_lin = max(expanded.xxx + (boosted - expanded.xxx) * sat, 0.0);
    return float4(out_lin * (sdr_white / 80.0), 1.0);
}

// -----------------------------------------------------------------------------
// 3-Level Coarse-to-Fine Gaussian Pyramid Optical-Flow Frame Generation
// -----------------------------------------------------------------------------
float4 ps_fg_luma(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float2 o = src_size.zw * 0.75;
    float3 c = 0.25 * (
        tex0.SampleLevel(linear_samp, uv + float2(-o.x, -o.y), 0).rgb +
        tex0.SampleLevel(linear_samp, uv + float2( o.x, -o.y), 0).rgb +
        tex0.SampleLevel(linear_samp, uv + float2(-o.x,  o.y), 0).rgb +
        tex0.SampleLevel(linear_samp, uv + float2( o.x,  o.y), 0).rgb);
    float y = luma709(c);
    if (fg.z > 0.5) {
        y = y / (1.0 + max(y, 0.0));
    }
    return float4(y, y, y, 1.0);
}

// Gaussian 2x downsample for luma pyramid levels (L0 -> L1 -> L2).
float4 ps_fg_down2(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float2 o = src_size.zw * 0.5;
    float y = 0.25 * (
        tex0.SampleLevel(linear_samp, uv + float2(-o.x, -o.y), 0).r +
        tex0.SampleLevel(linear_samp, uv + float2( o.x, -o.y), 0).r +
        tex0.SampleLevel(linear_samp, uv + float2(-o.x,  o.y), 0).r +
        tex0.SampleLevel(linear_samp, uv + float2( o.x,  o.y), 0).r);
    return float4(y, y, y, 1.0);
}

// Pyramid motion estimation pass: prev_luma=t0, curr_luma=t1, optional coarse_mv=t2
// Output: RG=motion vector in normalized UV space, B=mean abs error, A=1.0
float4 ps_fg_estimate(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float2 px = dst_size.zw;
    int radius = (int)clamp(fg.y, 2.0, 5.0);
    bool has_coarse = (fg.w > 0.5);

    // Zero-motion static UI protection: if the 3x3 patch is virtually unchanged, lock MV = 0.
    float zero_err = 0.0;
    [unroll] for (int py = -1; py <= 1; py++) {
        [unroll] for (int px_i = -1; px_i <= 1; px_i++) {
            float2 o = float2(px_i, py) * px;
            zero_err += abs(tex0.SampleLevel(linear_samp, uv + o, 0).r
                          - tex1.SampleLevel(linear_samp, uv + o, 0).r);
        }
    }
    if (zero_err < 0.015 * 9.0) {
        return float4(0.0, 0.0, zero_err / 9.0, 1.0);
    }

    float2 base_mv = has_coarse ? tex2.SampleLevel(linear_samp, uv, 0).xy : float2(0.0, 0.0);
    float best_err = zero_err;
    float2 best_mv = float2(0.0, 0.0);

    // Evaluate coarse prior first if available.
    if (has_coarse) {
        float c_err = 0.0;
        [unroll] for (int py = -1; py <= 1; py++) {
            [unroll] for (int px_i = -1; px_i <= 1; px_i++) {
                float2 o = float2(px_i, py) * px;
                c_err += abs(tex0.SampleLevel(linear_samp, uv + o - 0.5 * base_mv, 0).r
                           - tex1.SampleLevel(linear_samp, uv + o + 0.5 * base_mv, 0).r);
            }
        }
        if (c_err < best_err) {
            best_err = c_err;
            best_mv = base_mv;
        }
    }

    // Refine around base_mv within [-radius, +radius] at current pyramid scale.
    for (int dy = -radius; dy <= radius; dy++) {
        for (int dx = -radius; dx <= radius; dx++) {
            if (dx == 0 && dy == 0) continue;
            float2 mv = base_mv + float2(dx, dy) * px;
            float err = 0.0;
            [unroll] for (int py = -1; py <= 1; py++) {
                [unroll] for (int px_i = -1; px_i <= 1; px_i++) {
                    float2 o = float2(px_i, py) * px;
                    err += abs(tex0.SampleLevel(linear_samp, uv + o - 0.5 * mv, 0).r
                             - tex1.SampleLevel(linear_samp, uv + o + 0.5 * mv, 0).r);
                }
            }
            // Small regularization suppresses noisy vectors on flat regions.
            err += (abs(dx) + abs(dy)) * 0.003;
            if (err < best_err) {
                best_err = err;
                best_mv = mv;
            }
        }
    }
    return float4(best_mv.x, best_mv.y, best_err / 9.0, 1.0);
}

// 3x3 outlier-resistant edge-preserving motion vector smoother.
float4 ps_fg_smooth(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float2 px = dst_size.zw;
    float4 c = tex0.SampleLevel(point_samp, uv, 0);
    float2 acc = c.xy * 2.0;
    float wsum = 2.0;
    float err_acc = c.z * 2.0;
    [unroll] for (int dy = -1; dy <= 1; dy++) {
        [unroll] for (int dx = -1; dx <= 1; dx++) {
            if (dx == 0 && dy == 0) continue;
            float4 n = tex0.SampleLevel(point_samp, uv + float2(dx, dy) * px, 0);
            float w = 1.0 / (1.0 + n.z * 18.0);
            acc += n.xy * w;
            err_acc += n.z * w;
            wsum += w;
        }
    }
    return float4(acc / wsum, err_acc / wsum, 1.0);
}

// Bidirectional occlusion-aware motion-compensated synthesis with static UI lock.
float4 ps_fg_warp(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float alpha = saturate(fg.x);

    float4 orig0 = tex0.SampleLevel(linear_samp, uv, 0);
    float4 orig1 = tex1.SampleLevel(linear_samp, uv, 0);
    // Static UI / text pixel lock: identical between frames -> zero warp blur.
    if (dot(abs(orig0.rgb - orig1.rgb), float3(1.0, 1.0, 1.0)) < 0.03) {
        return orig1;
    }

    float4 mv_info = tex2.SampleLevel(linear_samp, uv, 0);
    float2 mv = mv_info.xy;
    float conf = mv_info.z;

    // Clean scene cut fallback (avoids muddy cross-fade or ghosting).
    if (conf > 0.20) {
        return (alpha < 0.5) ? orig0 : orig1;
    }

    float2 uv0 = saturate(uv - alpha * mv);
    float2 uv1 = saturate(uv + (1.0 - alpha) * mv);
    float4 c0 = tex0.SampleLevel(linear_samp, uv0, 0);
    float4 c1 = tex1.SampleLevel(linear_samp, uv1, 0);

    float diff = length(c0.rgb - c1.rgb);
    float reliability = saturate(1.0 - diff * 1.8);
    float4 warped = lerp(c0, c1, alpha);
    float4 fallback = lerp(orig0, orig1, alpha);
    return lerp(fallback, warped, reliability);
}
)";

// -----------------------------------------------------------------------------
// Native D3D11 HLSL ArtCNN_C4F16_DN Neural Super-Resolution (7-layer residual CNN)
// Executes the exact trained 51 KB ArtCNN_C4F16_DN weights 100% on GPU shaders
// with ZERO ONNX Runtime dependency and ZERO CPU/PCIe round-trip!
// -----------------------------------------------------------------------------
const char kArtCnnHlsl[] = R"(
Texture2D<float4> feat0 : register(t0);
Texture2D<float4> feat1 : register(t1);
Texture2D<float4> feat2 : register(t2);
Texture2D<float4> feat3 : register(t3);
Texture2D<float4> skip0 : register(t4);
Texture2D<float4> skip1 : register(t5);
Texture2D<float4> skip2 : register(t6);
Texture2D<float4> skip3 : register(t7);
StructuredBuffer<float4> W : register(t8);
SamplerState linear_samp : register(s0);

cbuffer ArtCB : register(b0) {
    float4 src_size; // x=w, y=h, z=1/w, w=1/h
    float4 dst_size; // x=w, y=h, z=1/w, w=1/h
    float4 options;  // x=layer_base_float4
    float4 fg;
};

struct Mrt4 {
    float4 c0 : SV_Target0;
    float4 c1 : SV_Target1;
    float4 c2 : SV_Target2;
    float4 c3 : SV_Target3;
};

int2 clamp_xy(int2 p, int2 max_xy) {
    return clamp(p, int2(0, 0), max_xy);
}

// Conv_0: RGB -> Y (BT.709) -> [16, 1, 3, 3] + bias (NO ReLU, feeds skip connection)
Mrt4 ps_artcnn_l0(float4 pos : SV_Position) : SV_Target {
    int2 xy = int2(pos.xy);
    int2 max_xy = int2((int)src_size.x - 1, (int)src_size.y - 1);
    float4 a0 = W[36];
    float4 a1 = W[37];
    float4 a2 = W[38];
    float4 a3 = W[39];
    uint k = 0;
    [unroll] for (int dy = -1; dy <= 1; dy++) {
        [unroll] for (int dx = -1; dx <= 1; dx++) {
            float3 rgb = feat0.Load(int3(clamp_xy(xy + int2(dx, dy), max_xy), 0)).rgb;
            float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
            uint base = k * 4;
            a0 += y * W[base + 0];
            a1 += y * W[base + 1];
            a2 += y * W[base + 2];
            a3 += y * W[base + 3];
            k++;
        }
    }
    Mrt4 o;
    o.c0 = a0; o.c1 = a1; o.c2 = a2; o.c3 = a3;
    return o;
}

// Helper: evaluates 1 output channel across the 3x3 neighborhood of 16 feature channels.
float artcnn_conv16_ch(uint ob, float4 t0[9], float4 t1[9], float4 t2[9], float4 t3[9]) {
    float acc = 0.0;
    [loop] for (uint k = 0; k < 9; k++) {
        uint kb = ob + k * 4;
        acc += dot(t0[k], W[kb + 0])
             + dot(t1[k], W[kb + 1])
             + dot(t2[k], W[kb + 2])
             + dot(t3[k], W[kb + 3]);
    }
    return acc;
}

float4 artcnn_conv16_group4(uint base, uint g, float4 t0[9], float4 t1[9], float4 t2[9], float4 t3[9]) {
    uint o0 = g * 4;
    return float4(
        artcnn_conv16_ch(base + (o0 + 0) * 36, t0, t1, t2, t3),
        artcnn_conv16_ch(base + (o0 + 1) * 36, t0, t1, t2, t3),
        artcnn_conv16_ch(base + (o0 + 2) * 36, t0, t1, t2, t3),
        artcnn_conv16_ch(base + (o0 + 3) * 36, t0, t1, t2, t3));
}

// Conv_1..4: 16ch -> 16ch [16, 16, 3, 3] + bias + ReLU
Mrt4 ps_artcnn_mid(float4 pos : SV_Position) : SV_Target {
    int2 xy = int2(pos.xy);
    int2 max_xy = int2((int)src_size.x - 1, (int)src_size.y - 1);
    uint base = (uint)options.x;

    float4 t0[9], t1[9], t2[9], t3[9];
    uint idx = 0;
    [unroll] for (int dy = -1; dy <= 1; dy++) {
        [unroll] for (int dx = -1; dx <= 1; dx++) {
            int3 p = int3(clamp_xy(xy + int2(dx, dy), max_xy), 0);
            t0[idx] = feat0.Load(p);
            t1[idx] = feat1.Load(p);
            t2[idx] = feat2.Load(p);
            t3[idx] = feat3.Load(p);
            idx++;
        }
    }

    Mrt4 res;
    res.c0 = max(artcnn_conv16_group4(base, 0, t0, t1, t2, t3) + W[base + 576], 0.0);
    res.c1 = max(artcnn_conv16_group4(base, 1, t0, t1, t2, t3) + W[base + 577], 0.0);
    res.c2 = max(artcnn_conv16_group4(base, 2, t0, t1, t2, t3) + W[base + 578], 0.0);
    res.c3 = max(artcnn_conv16_group4(base, 3, t0, t1, t2, t3) + W[base + 579], 0.0);
    return res;
}

// Conv_5 + Skip Add: 16ch -> 16ch + skip0..3 (NO ReLU)
Mrt4 ps_artcnn_l5_add(float4 pos : SV_Position) : SV_Target {
    int2 xy = int2(pos.xy);
    int2 max_xy = int2((int)src_size.x - 1, (int)src_size.y - 1);
    uint base = 2360;

    float4 t0[9], t1[9], t2[9], t3[9];
    uint idx = 0;
    [unroll] for (int dy = -1; dy <= 1; dy++) {
        [unroll] for (int dx = -1; dx <= 1; dx++) {
            int3 p = int3(clamp_xy(xy + int2(dx, dy), max_xy), 0);
            t0[idx] = feat0.Load(p);
            t1[idx] = feat1.Load(p);
            t2[idx] = feat2.Load(p);
            t3[idx] = feat3.Load(p);
            idx++;
        }
    }

    int3 cp = int3(clamp_xy(xy, max_xy), 0);
    Mrt4 res;
    res.c0 = artcnn_conv16_group4(base, 0, t0, t1, t2, t3) + W[base + 576] + skip0.Load(cp);
    res.c1 = artcnn_conv16_group4(base, 1, t0, t1, t2, t3) + W[base + 577] + skip1.Load(cp);
    res.c2 = artcnn_conv16_group4(base, 2, t0, t1, t2, t3) + W[base + 578] + skip2.Load(cp);
    res.c3 = artcnn_conv16_group4(base, 3, t0, t1, t2, t3) + W[base + 579] + skip3.Load(cp);
    return res;
}

// Conv_6 + DepthToSpace(2x) + Clip(0,1) + BT.709 Chroma Recombination
// feat0..3 = layer 5 output, skip0 = original RGB source texture
float4 ps_artcnn_out_2x(float4 pos : SV_Position) : SV_Target {
    int2 oxy = int2(pos.xy);
    int2 sxy = oxy >> 1;
    int2 max_xy = int2((int)src_size.x - 1, (int)src_size.y - 1);
    uint sub = ((uint)(oxy.y & 1) << 1) | (uint)(oxy.x & 1);
    uint ob = 2940 + sub * 36;

    float4 b6 = W[3084];
    float acc = (sub == 0) ? b6.x : ((sub == 1) ? b6.y : ((sub == 2) ? b6.z : b6.w));
    uint k = 0;
    [unroll] for (int dy = -1; dy <= 1; dy++) {
        [unroll] for (int dx = -1; dx <= 1; dx++) {
            int3 p = int3(clamp_xy(sxy + int2(dx, dy), max_xy), 0);
            uint kb = ob + k * 4;
            acc += dot(feat0.Load(p), W[kb + 0])
                 + dot(feat1.Load(p), W[kb + 1])
                 + dot(feat2.Load(p), W[kb + 2])
                 + dot(feat3.Load(p), W[kb + 3]);
            k++;
        }
    }
    float y_sr = saturate(acc);

    // Recombine sharp neural Luma with smooth BT.709 chroma from source RGB.
    float2 uv = pos.xy * dst_size.zw;
    float3 rgb = skip0.SampleLevel(linear_samp, uv, 0).rgb;
    float y_orig = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float cb = (rgb.b - y_orig) * (1.0 / 1.8556);
    float cr = (rgb.r - y_orig) * (1.0 / 1.5748);
    float3 out_rgb = float3(
        y_sr + 1.5748 * cr,
        y_sr - 0.187324 * cb - 0.468124 * cr,
        y_sr + 1.8556 * cb);
    return float4(saturate(out_rgb), 1.0);
}
)";

struct RenderTex {
    ComPtr<ID3D11Texture2D> tex;
    ComPtr<ID3D11ShaderResourceView> srv;
    ComPtr<ID3D11RenderTargetView> rtv;
    unsigned w = 0, h = 0;
    DXGI_FORMAT fmt = DXGI_FORMAT_UNKNOWN;

    bool ensure(ID3D11Device* dev, unsigned width, unsigned height, DXGI_FORMAT format) {
        if (tex && w == width && h == height && fmt == format) return true;
        tex.Reset(); srv.Reset(); rtv.Reset();
        D3D11_TEXTURE2D_DESC td{};
        td.Width = width;
        td.Height = height;
        td.MipLevels = 1;
        td.ArraySize = 1;
        td.Format = format;
        td.SampleDesc.Count = 1;
        td.Usage = D3D11_USAGE_DEFAULT;
        td.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        if (FAILED(dev->CreateTexture2D(&td, nullptr, &tex))) return false;
        if (FAILED(dev->CreateShaderResourceView(tex.Get(), nullptr, &srv))) { tex.Reset(); return false; }
        if (FAILED(dev->CreateRenderTargetView(tex.Get(), nullptr, &rtv))) { tex.Reset(); srv.Reset(); return false; }
        w = width; h = height; fmt = format;
        return true;
    }
};

struct StagingTex {
    ComPtr<ID3D11Texture2D> tex;
    unsigned w = 0, h = 0;
    DXGI_FORMAT fmt = DXGI_FORMAT_UNKNOWN;

    bool ensure(ID3D11Device* dev, unsigned width, unsigned height, DXGI_FORMAT format) {
        if (tex && w == width && h == height && fmt == format) return true;
        tex.Reset();
        D3D11_TEXTURE2D_DESC td{};
        td.Width = width;
        td.Height = height;
        td.MipLevels = 1;
        td.ArraySize = 1;
        td.Format = format;
        td.SampleDesc.Count = 1;
        td.Usage = D3D11_USAGE_STAGING;
        td.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        if (FAILED(dev->CreateTexture2D(&td, nullptr, &tex))) return false;
        w = width; h = height; fmt = format;
        return true;
    }
};

} // namespace

struct EclipseEnhancer {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    uint32_t vendor_id = 0;

    // Core HLSL pipeline (lazily compiled on first use, bytecode cached globally)
    bool core_init_attempted = false;
    bool shaders_ready = false;
    bool artcnn_init_attempted = false;
    bool artcnn_shaders_ready = false;
    ComPtr<ID3D11VertexShader> vs_full;
    ComPtr<ID3D11PixelShader> ps_easu;
    ComPtr<ID3D11PixelShader> ps_rcas;
    ComPtr<ID3D11PixelShader> ps_itm;
    ComPtr<ID3D11PixelShader> ps_fg_luma;
    ComPtr<ID3D11PixelShader> ps_fg_down2;
    ComPtr<ID3D11PixelShader> ps_fg_est;
    ComPtr<ID3D11PixelShader> ps_fg_smooth;
    ComPtr<ID3D11PixelShader> ps_fg_warp;

    // ArtCNN HLSL neural shader pipeline (zero ORT DLL)
    ComPtr<ID3D11PixelShader> ps_art_l0;
    ComPtr<ID3D11PixelShader> ps_art_mid;
    ComPtr<ID3D11PixelShader> ps_art_l5;
    ComPtr<ID3D11PixelShader> ps_art_out;
    ComPtr<ID3D11Buffer> art_weight_buf;
    ComPtr<ID3D11ShaderResourceView> art_weight_srv;
    bool artcnn_weights_ready = false;
    RenderTex art_skip[4];
    RenderTex art_a[4];
    RenderTex art_b[4];
    RenderTex art_out_2x;

    ComPtr<ID3D11Buffer> cbuffer;
    ComPtr<ID3D11SamplerState> linear_samp;
    ComPtr<ID3D11SamplerState> point_samp;
    ComPtr<ID3D11RasterizerState> rasterizer;
    ComPtr<ID3D11DepthStencilState> depth;

    // Intermediate GPU targets (SR + AutoHDR)
    RenderTex easu_tex;
    RenderTex sr_out_tex;
    RenderTex hdr_out_tex;

    // Dynamic ONNX Runtime AI state (hot-reloaded from g_ai_cfg)
    uint64_t synced_ai_gen = 0;
    std::string cur_runtime_path;
    std::string cur_sr_model_path;
    std::string cur_vfi_model_path;
    std::string cur_cache_dir;
    EclipseOrtSr* ort_sr = nullptr;
    EclipseOrtVfi* ort_vfi = nullptr;
    StagingTex ort_read_sr;
    RenderTex ort_sr_tex;
    StagingTex ort_read_fg0;
    StagingTex ort_read_fg1;
    std::vector<uint8_t> ort_tmp_bgra0;
    std::vector<uint8_t> ort_tmp_bgra1;
    std::vector<uint8_t> ort_out_bgra;

    // Vendor D3D11 VideoProcessor (NVIDIA VSR / TrueHDR, Intel VPE VSR)
    ComPtr<ID3D11VideoDevice> video_dev;
    ComPtr<ID3D11VideoContext> video_ctx;
    ComPtr<ID3D11VideoContext1> video_ctx1;
    ComPtr<ID3D11VideoProcessorEnumerator> vp_enum;
    ComPtr<ID3D11VideoProcessor> vp;
    ComPtr<ID3D11Texture2D> vp_out_tex;
    ComPtr<ID3D11VideoProcessorOutputView> vp_out_view;
    unsigned vp_src_w = 0, vp_src_h = 0, vp_dst_w = 0, vp_dst_h = 0;
    DXGI_FORMAT vp_out_fmt = DXGI_FORMAT_UNKNOWN;
    bool nv_vsr_failed = false;
    bool nv_truehdr_failed = false;
    bool intel_vsr_failed = false;

    // 3-Level Pyramid Optical-Flow Frame Generation ring (prev + curr)
    RenderTex fg_history[2];
    unsigned fg_curr_idx = 0;
    unsigned fg_count = 0;
    uint64_t fg_push_epoch = 0;
    RenderTex fg_luma_l0[2]; // w/4 x h/4
    RenderTex fg_luma_l1[2]; // w/8 x h/8
    RenderTex fg_luma_l2[2]; // w/16 x h/16
    RenderTex fg_mv_l2;
    RenderTex fg_mv_l2_s;
    RenderTex fg_mv_l1;
    RenderTex fg_mv_l1_s;
    RenderTex fg_mv_raw;
    RenderTex fg_mv_smooth;
    RenderTex fg_output;
    // Cached interpolated output to avoid redundant GPU/RIFE work on static/cursor redraws
    uint64_t fg_interp_epoch = 0;
    float fg_interp_alpha = -1.f;
    uint32_t fg_interp_quality = 0;
    uint32_t fg_interp_backend = 0;
    bool fg_interp_valid = false;

    EclipseEnhancer(ID3D11Device* dev, ID3D11DeviceContext* ctx)
        : device(dev), context(ctx), vendor_id(eclipse_enhancer_vendor_id(dev)) {
        dev->QueryInterface(IID_PPV_ARGS(&video_dev));
        ctx->QueryInterface(IID_PPV_ARGS(&video_ctx));
        ctx->QueryInterface(IID_PPV_ARGS(&video_ctx1));
    }

    ~EclipseEnhancer() {
        eclipse_ort_sr_destroy(ort_sr);
        eclipse_ort_vfi_destroy(ort_vfi);
    }

    bool compile_ps_src(const char* src, size_t src_len, const char* entry, UINT flags, ComPtr<ID3D11PixelShader>& out) {
        const auto* bytes = get_or_compile_shader_blob(src, src_len, entry, "ps_5_0", flags);
        if (!bytes) return false;
        return SUCCEEDED(device->CreatePixelShader(bytes->data(), bytes->size(), nullptr, &out));
    }

    bool ensure_core_shaders() {
        if (shaders_ready) return true;
        if (core_init_attempted) return false;
        core_init_attempted = true;

        const auto* vs_bytes = get_or_compile_shader_blob(
            kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "vs_full", "vs_5_0", D3DCOMPILE_OPTIMIZATION_LEVEL1);
        if (!vs_bytes) return false;
        if (FAILED(device->CreateVertexShader(vs_bytes->data(), vs_bytes->size(), nullptr, &vs_full))) {
            return false;
        }
        if (!compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_fsr1_easu", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_easu) ||
            !compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_rcas_cas", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_rcas) ||
            !compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_auto_hdr_itm", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_itm) ||
            !compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_fg_luma", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_fg_luma) ||
            !compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_fg_down2", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_fg_down2) ||
            !compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_fg_estimate", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_fg_est) ||
            !compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_fg_smooth", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_fg_smooth) ||
            !compile_ps_src(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, "ps_fg_warp", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_fg_warp)) {
            return false;
        }

        D3D11_BUFFER_DESC bd{};
        bd.ByteWidth = sizeof(ShaderParams);
        bd.Usage = D3D11_USAGE_DEFAULT;
        bd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        if (FAILED(device->CreateBuffer(&bd, nullptr, &cbuffer))) return false;

        D3D11_SAMPLER_DESC sd{};
        sd.AddressU = sd.AddressV = sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        sd.MaxLOD = D3D11_FLOAT32_MAX;
        sd.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
        if (FAILED(device->CreateSamplerState(&sd, &linear_samp))) return false;
        sd.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
        if (FAILED(device->CreateSamplerState(&sd, &point_samp))) return false;

        D3D11_RASTERIZER_DESC rd{};
        rd.FillMode = D3D11_FILL_SOLID;
        rd.CullMode = D3D11_CULL_NONE;
        rd.DepthClipEnable = TRUE;
        if (FAILED(device->CreateRasterizerState(&rd, &rasterizer))) return false;

        D3D11_DEPTH_STENCIL_DESC dd{};
        dd.DepthEnable = FALSE;
        dd.StencilEnable = FALSE;
        if (FAILED(device->CreateDepthStencilState(&dd, &depth))) return false;

        shaders_ready = true;
        return true;
    }

    bool ensure_artcnn_shaders() {
        if (artcnn_shaders_ready) return true;
        if (artcnn_init_attempted) return false;
        if (!ensure_core_shaders()) return false;
        artcnn_init_attempted = true;
        artcnn_shaders_ready =
            compile_ps_src(kArtCnnHlsl, sizeof(kArtCnnHlsl) - 1, "ps_artcnn_l0", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_art_l0) &&
            compile_ps_src(kArtCnnHlsl, sizeof(kArtCnnHlsl) - 1, "ps_artcnn_mid", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_art_mid) &&
            compile_ps_src(kArtCnnHlsl, sizeof(kArtCnnHlsl) - 1, "ps_artcnn_l5_add", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_art_l5) &&
            compile_ps_src(kArtCnnHlsl, sizeof(kArtCnnHlsl) - 1, "ps_artcnn_out_2x", D3DCOMPILE_OPTIMIZATION_LEVEL1, ps_art_out);
        return artcnn_shaders_ready;
    }

    void sync_ai_assets() {
        std::string rt, sr_p, vfi_p, cache;
        std::vector<float> art_w;
        uint64_t gen = 0;
        {
            SrwLock lock(g_ai_cfg.mu);
            if (synced_ai_gen == g_ai_cfg.generation) return;
            gen = g_ai_cfg.generation;
            rt = g_ai_cfg.runtime_path;
            sr_p = g_ai_cfg.sr_model_path;
            vfi_p = g_ai_cfg.vfi_model_path;
            cache = g_ai_cfg.cache_dir;
            art_w = g_ai_cfg.artcnn_weights;
        }
        synced_ai_gen = gen;

        // 1) Upload ArtCNN_C4F16_DN weights into GPU StructuredBuffer<float4>.
        if (art_w.size() == kArtCnnPackedFloats) {
            art_weight_srv.Reset();
            art_weight_buf.Reset();
            D3D11_BUFFER_DESC bd{};
            bd.ByteWidth = static_cast<UINT>(art_w.size() * sizeof(float));
            bd.Usage = D3D11_USAGE_IMMUTABLE;
            bd.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            bd.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_STRUCTURED;
            bd.StructureByteStride = 16; // float4
            D3D11_SUBRESOURCE_DATA init{};
            init.pSysMem = art_w.data();
            if (SUCCEEDED(device->CreateBuffer(&bd, &init, &art_weight_buf))) {
                D3D11_SHADER_RESOURCE_VIEW_DESC vd{};
                vd.Format = DXGI_FORMAT_UNKNOWN;
                vd.ViewDimension = D3D11_SRV_DIMENSION_BUFFER;
                vd.Buffer.FirstElement = 0;
                vd.Buffer.NumElements = static_cast<UINT>(kArtCnnFloat4Count);
                artcnn_weights_ready = SUCCEEDED(device->CreateShaderResourceView(
                    art_weight_buf.Get(), &vd, &art_weight_srv));
            } else {
                artcnn_weights_ready = false;
            }
        } else {
            art_weight_srv.Reset();
            art_weight_buf.Reset();
            artcnn_weights_ready = false;
        }

        // 2) Reload ONNX Runtime SR session if runtime/model paths changed.
        if (rt != cur_runtime_path || sr_p != cur_sr_model_path || cache != cur_cache_dir) {
            eclipse_ort_sr_destroy(ort_sr);
            ort_sr = nullptr;
            if (!rt.empty() && !sr_p.empty()) {
                ort_sr = eclipse_ort_sr_create(rt.c_str(), sr_p.c_str(), cache.c_str(), vendor_id);
            }
        }
        // 3) Reload ONNX Runtime VFI session (RIFE) if runtime/model paths changed.
        if (rt != cur_runtime_path || vfi_p != cur_vfi_model_path || cache != cur_cache_dir) {
            eclipse_ort_vfi_destroy(ort_vfi);
            ort_vfi = nullptr;
            fg_interp_valid = false;
            if (!rt.empty() && !vfi_p.empty()) {
                ort_vfi = eclipse_ort_vfi_create(rt.c_str(), vfi_p.c_str(), cache.c_str(), vendor_id);
            }
        }
        cur_runtime_path = std::move(rt);
        cur_sr_model_path = std::move(sr_p);
        cur_vfi_model_path = std::move(vfi_p);
        cur_cache_dir = std::move(cache);
    }

    void run_pass(ID3D11PixelShader* ps,
                  ID3D11RenderTargetView* rtv,
                  unsigned out_w, unsigned out_h,
                  ID3D11ShaderResourceView* s0,
                  ID3D11ShaderResourceView* s1,
                  ID3D11ShaderResourceView* s2,
                  const ShaderParams& params) {
        context->UpdateSubresource(cbuffer.Get(), 0, nullptr, &params, 0, 0);
        context->IASetInputLayout(nullptr);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->VSSetShader(vs_full.Get(), nullptr, 0);
        context->PSSetShader(ps, nullptr, 0);
        context->GSSetShader(nullptr, nullptr, 0);
        context->HSSetShader(nullptr, nullptr, 0);
        context->DSSetShader(nullptr, nullptr, 0);
        ID3D11Buffer* cb = cbuffer.Get();
        context->PSSetConstantBuffers(0, 1, &cb);
        ID3D11SamplerState* samps[2] = { linear_samp.Get(), point_samp.Get() };
        context->PSSetSamplers(0, 2, samps);
        ID3D11ShaderResourceView* srvs[3] = { s0, s1, s2 };
        context->PSSetShaderResources(0, 3, srvs);
        context->OMSetBlendState(nullptr, nullptr, 0xffffffff);
        context->OMSetDepthStencilState(depth.Get(), 0);
        context->RSSetState(rasterizer.Get());
        D3D11_VIEWPORT vp_rect{ 0.f, 0.f, float(out_w), float(out_h), 0.f, 1.f };
        context->RSSetViewports(1, &vp_rect);
        context->OMSetRenderTargets(1, &rtv, nullptr);
        context->Draw(3, 0);
        ID3D11ShaderResourceView* none[3] = {};
        context->PSSetShaderResources(0, 3, none);
        context->OMSetRenderTargets(0, nullptr, nullptr);
    }

    void run_artcnn_mrt(ID3D11PixelShader* ps,
                        ID3D11RenderTargetView* const* rtvs,
                        unsigned rtv_count,
                        unsigned out_w, unsigned out_h,
                        ID3D11ShaderResourceView* const* srvs,
                        unsigned srv_count,
                        const ShaderParams& params) {
        context->UpdateSubresource(cbuffer.Get(), 0, nullptr, &params, 0, 0);
        context->IASetInputLayout(nullptr);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->VSSetShader(vs_full.Get(), nullptr, 0);
        context->PSSetShader(ps, nullptr, 0);
        context->GSSetShader(nullptr, nullptr, 0);
        context->HSSetShader(nullptr, nullptr, 0);
        context->DSSetShader(nullptr, nullptr, 0);
        ID3D11Buffer* cb = cbuffer.Get();
        context->PSSetConstantBuffers(0, 1, &cb);
        ID3D11SamplerState* samps[1] = { linear_samp.Get() };
        context->PSSetSamplers(0, 1, samps);
        context->PSSetShaderResources(0, srv_count, srvs);
        ID3D11ShaderResourceView* w_srv = art_weight_srv.Get();
        context->PSSetShaderResources(8, 1, &w_srv);
        context->OMSetBlendState(nullptr, nullptr, 0xffffffff);
        context->OMSetDepthStencilState(depth.Get(), 0);
        context->RSSetState(rasterizer.Get());
        D3D11_VIEWPORT vp_rect{ 0.f, 0.f, float(out_w), float(out_h), 0.f, 1.f };
        context->RSSetViewports(1, &vp_rect);
        context->OMSetRenderTargets(rtv_count, rtvs, nullptr);
        context->Draw(3, 0);
        ID3D11ShaderResourceView* none[9] = {};
        context->PSSetShaderResources(0, 9, none);
        context->OMSetRenderTargets(0, nullptr, nullptr);
    }

    // Runs 7-layer ArtCNN_C4F16_DN 2x neural super-resolution completely on D3D11 GPU!
    bool try_artcnn_hlsl(ID3D11ShaderResourceView* src_srv,
                         unsigned src_w, unsigned src_h,
                         unsigned dst_w, unsigned dst_h,
                         float sharpness,
                         ID3D11Texture2D** out_tex,
                         ID3D11ShaderResourceView** out_srv,
                         unsigned* out_w, unsigned* out_h) {
        if (!ensure_artcnn_shaders() || !artcnn_weights_ready || !art_weight_srv) {
            return false;
        }
        // Guard against extreme 4K->8K feature map allocations.
        if (src_w > 2560 || src_h > 1440) return false;
        const unsigned up_w = src_w * 2;
        const unsigned up_h = src_h * 2;
        for (int i = 0; i < 4; i++) {
            if (!art_skip[i].ensure(device.Get(), src_w, src_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
                !art_a[i].ensure(device.Get(), src_w, src_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
                !art_b[i].ensure(device.Get(), src_w, src_h, DXGI_FORMAT_R16G16B16A16_FLOAT)) {
                return false;
            }
        }
        if (!art_out_2x.ensure(device.Get(), up_w, up_h, DXGI_FORMAT_R8G8B8A8_UNORM)) {
            return false;
        }

        ShaderParams sp{};
        sp.src_size[0] = float(src_w); sp.src_size[1] = float(src_h);
        sp.src_size[2] = 1.f / float(src_w); sp.src_size[3] = 1.f / float(src_h);
        sp.dst_size[0] = float(src_w); sp.dst_size[1] = float(src_h);
        sp.dst_size[2] = 1.f / float(src_w); sp.dst_size[3] = 1.f / float(src_h);

        auto rtvs4 = [](RenderTex (&arr)[4], ID3D11RenderTargetView* out[4]) {
            for (int i = 0; i < 4; i++) out[i] = arr[i].rtv.Get();
        };
        auto srvs4 = [](RenderTex (&arr)[4], ID3D11ShaderResourceView* out[4]) {
            for (int i = 0; i < 4; i++) out[i] = arr[i].srv.Get();
        };

        ID3D11RenderTargetView* r4[4];
        ID3D11ShaderResourceView* s8[8] = {};

        // Layer 0: RGB -> Y -> art_skip[0..3]
        rtvs4(art_skip, r4);
        s8[0] = src_srv;
        run_artcnn_mrt(ps_art_l0.Get(), r4, 4, src_w, src_h, s8, 1, sp);

        // Layer 1: art_skip -> art_a (base 40)
        sp.options[0] = 40.f;
        srvs4(art_skip, s8);
        rtvs4(art_a, r4);
        run_artcnn_mrt(ps_art_mid.Get(), r4, 4, src_w, src_h, s8, 4, sp);

        // Layer 2: art_a -> art_b (base 620)
        sp.options[0] = 620.f;
        srvs4(art_a, s8);
        rtvs4(art_b, r4);
        run_artcnn_mrt(ps_art_mid.Get(), r4, 4, src_w, src_h, s8, 4, sp);

        // Layer 3: art_b -> art_a (base 1200)
        sp.options[0] = 1200.f;
        srvs4(art_b, s8);
        rtvs4(art_a, r4);
        run_artcnn_mrt(ps_art_mid.Get(), r4, 4, src_w, src_h, s8, 4, sp);

        // Layer 4: art_a -> art_b (base 1780)
        sp.options[0] = 1780.f;
        srvs4(art_a, s8);
        rtvs4(art_b, r4);
        run_artcnn_mrt(ps_art_mid.Get(), r4, 4, src_w, src_h, s8, 4, sp);

        // Layer 5 + skip add: art_b + art_skip -> art_a
        srvs4(art_b, s8);
        for (int i = 0; i < 4; i++) s8[4 + i] = art_skip[i].srv.Get();
        rtvs4(art_a, r4);
        run_artcnn_mrt(ps_art_l5.Get(), r4, 4, src_w, src_h, s8, 8, sp);

        // Layer 6 + DepthToSpace(2x) + chroma recombination -> art_out_2x (up_w x up_h)
        sp.dst_size[0] = float(up_w); sp.dst_size[1] = float(up_h);
        sp.dst_size[2] = 1.f / float(up_w); sp.dst_size[3] = 1.f / float(up_h);
        srvs4(art_a, s8);
        s8[4] = src_srv;
        ID3D11RenderTargetView* out_rtv[1] = { art_out_2x.rtv.Get() };
        run_artcnn_mrt(ps_art_out.Get(), out_rtv, 1, up_w, up_h, s8, 5, sp);

        // Resample / optional subtle RCAS to exact display rectangle `(dst_w, dst_h)` (supersamples 1440p->1080p!).
        if (up_w != dst_w || up_h != dst_h || sharpness > 0.05f) {
            if (sr_out_tex.ensure(device.Get(), dst_w, dst_h, DXGI_FORMAT_R8G8B8A8_UNORM)) {
                ShaderParams rp{};
                rp.src_size[0] = float(up_w); rp.src_size[1] = float(up_h);
                rp.src_size[2] = 1.f / float(up_w); rp.src_size[3] = 1.f / float(up_h);
                rp.dst_size[0] = float(dst_w); rp.dst_size[1] = float(dst_h);
                rp.dst_size[2] = 1.f / float(dst_w); rp.dst_size[3] = 1.f / float(dst_h);
                // Keep RCAS gentle on neural output to avoid over-sharpening artifacts.
                rp.options[0] = sharpness * 0.45f;
                run_pass(ps_rcas.Get(), sr_out_tex.rtv.Get(), dst_w, dst_h, art_out_2x.srv.Get(), nullptr, nullptr, rp);
                *out_tex = sr_out_tex.tex.Get();
                *out_srv = sr_out_tex.srv.Get();
                *out_w = dst_w;
                *out_h = dst_h;
                return true;
            }
        }
        *out_tex = art_out_2x.tex.Get();
        *out_srv = art_out_2x.srv.Get();
        *out_w = up_w;
        *out_h = up_h;
        return true;
    }

    bool read_texture_to_bgra(ID3D11Texture2D* tex, StagingTex& staging, std::vector<uint8_t>& out_bgra, unsigned& w, unsigned& h) {
        D3D11_TEXTURE2D_DESC td{};
        tex->GetDesc(&td);
        if (td.Format != DXGI_FORMAT_B8G8R8A8_UNORM && td.Format != DXGI_FORMAT_R8G8B8A8_UNORM) {
            return false;
        }
        if (!staging.ensure(device.Get(), td.Width, td.Height, td.Format)) return false;
        context->CopyResource(staging.tex.Get(), tex);
        D3D11_MAPPED_SUBRESOURCE map{};
        if (FAILED(context->Map(staging.tex.Get(), 0, D3D11_MAP_READ, 0, &map))) return false;
        w = td.Width;
        h = td.Height;
        out_bgra.resize(static_cast<size_t>(w) * h * 4);
        const bool swap_rb = (td.Format == DXGI_FORMAT_R8G8B8A8_UNORM);
        for (unsigned y = 0; y < h; y++) {
            const uint8_t* src = static_cast<const uint8_t*>(map.pData) + static_cast<size_t>(y) * map.RowPitch;
            uint8_t* dst = out_bgra.data() + static_cast<size_t>(y) * w * 4;
            if (!swap_rb) {
                std::memcpy(dst, src, static_cast<size_t>(w) * 4);
            } else {
                for (unsigned x = 0; x < w; x++) {
                    dst[x * 4 + 0] = src[x * 4 + 2];
                    dst[x * 4 + 1] = src[x * 4 + 1];
                    dst[x * 4 + 2] = src[x * 4 + 0];
                    dst[x * 4 + 3] = 255;
                }
            }
        }
        context->Unmap(staging.tex.Get(), 0);
        return true;
    }

    bool try_onnx_sr(ID3D11Texture2D* source,
                     unsigned src_w, unsigned src_h,
                     unsigned dst_w, unsigned dst_h,
                     float sharpness,
                     ID3D11Texture2D** out_tex,
                     ID3D11ShaderResourceView** out_srv,
                     unsigned* out_w, unsigned* out_h) {
        if (!ort_sr || src_w > 2560 || src_h > 1440) return false;
        unsigned rw = 0, rh = 0;
        if (!read_texture_to_bgra(source, ort_read_sr, ort_tmp_bgra0, rw, rh)) return false;
        uint32_t ow = 0, oh = 0;
        if (!eclipse_ort_sr_run_bgra(ort_sr, ort_tmp_bgra0.data(), rw * 4, rw, rh, ort_out_bgra, &ow, &oh)) {
            return false;
        }
        if (!ort_sr_tex.ensure(device.Get(), ow, oh, DXGI_FORMAT_B8G8R8A8_UNORM)) return false;
        context->UpdateSubresource(ort_sr_tex.tex.Get(), 0, nullptr, ort_out_bgra.data(), ow * 4, 0);

        if ((ow != dst_w || oh != dst_h || sharpness > 0.05f) && ensure_core_shaders() &&
            sr_out_tex.ensure(device.Get(), dst_w, dst_h, DXGI_FORMAT_R8G8B8A8_UNORM)) {
            ShaderParams rp{};
            rp.src_size[0] = float(ow); rp.src_size[1] = float(oh);
            rp.src_size[2] = 1.f / float(ow); rp.src_size[3] = 1.f / float(oh);
            rp.dst_size[0] = float(dst_w); rp.dst_size[1] = float(dst_h);
            rp.dst_size[2] = 1.f / float(dst_w); rp.dst_size[3] = 1.f / float(dst_h);
            rp.options[0] = sharpness * 0.4f;
            run_pass(ps_rcas.Get(), sr_out_tex.rtv.Get(), dst_w, dst_h, ort_sr_tex.srv.Get(), nullptr, nullptr, rp);
            *out_tex = sr_out_tex.tex.Get();
            *out_srv = sr_out_tex.srv.Get();
            *out_w = dst_w;
            *out_h = dst_h;
            return true;
        }
        *out_tex = ort_sr_tex.tex.Get();
        *out_srv = ort_sr_tex.srv.Get();
        *out_w = ow;
        *out_h = oh;
        return true;
    }

    bool ensure_vp(unsigned src_w, unsigned src_h, unsigned dst_w, unsigned dst_h, DXGI_FORMAT out_fmt) {
        if (!video_dev || !video_ctx) return false;
        if (vp && vp_src_w == src_w && vp_src_h == src_h && vp_dst_w == dst_w && vp_dst_h == dst_h && vp_out_fmt == out_fmt) {
            return true;
        }
        vp.Reset(); vp_enum.Reset(); vp_out_view.Reset(); vp_out_tex.Reset();
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
        desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputFrameRate = { 60, 1 };
        desc.InputWidth = src_w;
        desc.InputHeight = src_h;
        desc.OutputFrameRate = { 60, 1 };
        desc.OutputWidth = dst_w;
        desc.OutputHeight = dst_h;
        desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
        if (FAILED(video_dev->CreateVideoProcessorEnumerator(&desc, &vp_enum))) return false;
        if (FAILED(video_dev->CreateVideoProcessor(vp_enum.Get(), 0, &vp))) return false;

        D3D11_TEXTURE2D_DESC td{};
        td.Width = dst_w;
        td.Height = dst_h;
        td.MipLevels = 1;
        td.ArraySize = 1;
        td.Format = out_fmt;
        td.SampleDesc.Count = 1;
        td.Usage = D3D11_USAGE_DEFAULT;
        td.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        if (FAILED(device->CreateTexture2D(&td, nullptr, &vp_out_tex))) return false;

        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC vd{};
        vd.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        vd.Texture2D.MipSlice = 0;
        if (FAILED(video_dev->CreateVideoProcessorOutputView(vp_out_tex.Get(), vp_enum.Get(), &vd, &vp_out_view))) {
            vp_out_tex.Reset();
            return false;
        }
        vp_src_w = src_w; vp_src_h = src_h; vp_dst_w = dst_w; vp_dst_h = dst_h; vp_out_fmt = out_fmt;
        return true;
    }

    bool try_vendor_vp(ID3D11Texture2D* source,
                       unsigned src_w, unsigned src_h,
                       unsigned dst_w, unsigned dst_h,
                       bool want_nv_vsr,
                       bool want_nv_truehdr,
                       bool want_intel_vsr,
                       bool* out_nv_vsr_used,
                       bool* out_nv_truehdr_used,
                       bool* out_intel_vsr_used) {
        *out_nv_vsr_used = false;
        *out_nv_truehdr_used = false;
        *out_intel_vsr_used = false;
        if (!want_nv_vsr && !want_nv_truehdr && !want_intel_vsr) return false;
        const DXGI_FORMAT out_fmt = want_nv_truehdr ? DXGI_FORMAT_R16G16B16A16_FLOAT : DXGI_FORMAT_B8G8R8A8_UNORM;
        if (!ensure_vp(src_w, src_h, dst_w, dst_h, out_fmt)) return false;

        RECT src_r{ 0, 0, (LONG)src_w, (LONG)src_h };
        RECT dst_r{ 0, 0, (LONG)dst_w, (LONG)dst_h };
        video_ctx->VideoProcessorSetStreamFrameFormat(vp.Get(), 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        video_ctx->VideoProcessorSetStreamSourceRect(vp.Get(), 0, TRUE, &src_r);
        video_ctx->VideoProcessorSetStreamDestRect(vp.Get(), 0, TRUE, &dst_r);
        video_ctx->VideoProcessorSetOutputTargetRect(vp.Get(), TRUE, &dst_r);

        if (video_ctx1) {
            video_ctx1->VideoProcessorSetStreamColorSpace1(vp.Get(), 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            video_ctx1->VideoProcessorSetOutputColorSpace1(
                vp.Get(),
                want_nv_truehdr ? DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709 : DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
        }

        if (want_nv_vsr && !nv_vsr_failed) {
            NvidiaStreamExt ext{ kNvidiaExtVersionV1, kNvidiaExtMethodSuperResolution, 1u };
            HRESULT hr = video_ctx->VideoProcessorSetStreamExtension(
                vp.Get(), 0, &kNvidiaPPEInterfaceGUID, sizeof(ext), &ext);
            if (SUCCEEDED(hr)) {
                *out_nv_vsr_used = true;
            } else {
                nv_vsr_failed = true;
            }
        }
        if (want_nv_truehdr && !nv_truehdr_failed) {
            NvidiaStreamExt ext{ kNvidiaExtVersionV4, kNvidiaExtMethodTrueHDR, 1u };
            HRESULT hr = video_ctx->VideoProcessorSetStreamExtension(
                vp.Get(), 0, &kNvidiaTrueHDRInterfaceGUID, sizeof(ext), &ext);
            if (SUCCEEDED(hr)) {
                *out_nv_truehdr_used = true;
            } else {
                nv_truehdr_failed = true;
            }
        }
        if (want_intel_vsr && !intel_vsr_failed) {
            UINT ver = kIntelVpeVersion3;
            IntelVpeExt ext_ver{ kIntelVpeFnVersion, &ver };
            UINT mode = kIntelVpeModePreproc;
            IntelVpeExt ext_mode{ kIntelVpeFnMode, &mode };
            UINT scaling = kIntelVpeScalingSuperResolution;
            IntelVpeExt ext_scale{ kIntelVpeFnScaling, &scaling };
            HRESULT hr = video_ctx->VideoProcessorSetOutputExtension(
                vp.Get(), &kIntelVpeInterfaceGUID, sizeof(ext_ver), &ext_ver);
            if (SUCCEEDED(hr)) {
                hr = video_ctx->VideoProcessorSetStreamExtension(
                    vp.Get(), 0, &kIntelVpeInterfaceGUID, sizeof(ext_mode), &ext_mode);
            }
            if (SUCCEEDED(hr)) {
                hr = video_ctx->VideoProcessorSetStreamExtension(
                    vp.Get(), 0, &kIntelVpeInterfaceGUID, sizeof(ext_scale), &ext_scale);
            }
            if (SUCCEEDED(hr)) {
                *out_intel_vsr_used = true;
            } else {
                intel_vsr_failed = true;
            }
        }

        if (!*out_nv_vsr_used && !*out_nv_truehdr_used && !*out_intel_vsr_used) {
            return false;
        }

        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC ivd{};
        ivd.FourCC = 0;
        ivd.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        ivd.Texture2D.MipSlice = 0;
        ivd.Texture2D.ArraySlice = 0;
        ComPtr<ID3D11VideoProcessorInputView> in_view;
        if (FAILED(video_dev->CreateVideoProcessorInputView(source, vp_enum.Get(), &ivd, &in_view))) {
            *out_nv_vsr_used = *out_nv_truehdr_used = *out_intel_vsr_used = false;
            return false;
        }
        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE;
        stream.pInputSurface = in_view.Get();
        if (FAILED(video_ctx->VideoProcessorBlt(vp.Get(), vp_out_view.Get(), 0, 1, &stream))) {
            *out_nv_vsr_used = *out_nv_truehdr_used = *out_intel_vsr_used = false;
            return false;
        }
        return true;
    }
};

uint32_t eclipse_enhancer_vendor_id(ID3D11Device* device) {
    if (!device) return 0;
    ComPtr<IDXGIDevice> dxgi_dev;
    if (FAILED(device->QueryInterface(IID_PPV_ARGS(&dxgi_dev))) || !dxgi_dev) return 0;
    ComPtr<IDXGIAdapter> adapter;
    if (FAILED(dxgi_dev->GetAdapter(&adapter)) || !adapter) return 0;
    DXGI_ADAPTER_DESC desc{};
    if (FAILED(adapter->GetDesc(&desc))) return 0;
    return desc.VendorId;
}

EclipseEnhancer* eclipse_enhancer_create(ID3D11Device* device, ID3D11DeviceContext* context) {
    if (!device || !context) return nullptr;
    try {
        return new EclipseEnhancer(device, context);
    } catch (...) {
        return nullptr;
    }
}

void eclipse_enhancer_destroy(EclipseEnhancer* enhancer) {
    delete enhancer;
}

ID3D11Texture2D* eclipse_enhancer_process(
    EclipseEnhancer* enhancer,
    ID3D11Texture2D* source,
    ID3D11ShaderResourceView* source_srv,
    unsigned src_w,
    unsigned src_h,
    unsigned dst_w,
    unsigned dst_h,
    bool source_is_hdr,
    bool output_hdr_capable,
    float sdr_white_nits,
    const EclipseEnhanceParams& params,
    bool* out_is_hdr,
    EclipseEnhanceStatus* out_status) {
    if (out_is_hdr) *out_is_hdr = source_is_hdr;
    if (out_status) {
        out_status->vendor_id = enhancer ? enhancer->vendor_id : 0;
        out_status->active_sr = 0;
        out_status->active_auto_hdr = 0;
        out_status->active_fg = 0;
    }
    if (!enhancer || !source || !source_srv || src_w < 2 || src_h < 2 || dst_w < 2 || dst_h < 2) {
        return nullptr;
    }
    enhancer->sync_ai_assets();

    const bool want_sr = params.sr_method != 0;
    const bool want_auto_hdr = params.auto_hdr_method != 0 && !source_is_hdr && output_hdr_capable;
    if (!want_sr && !want_auto_hdr) {
        return nullptr;
    }

    const bool is_upscaling = (dst_w > src_w || dst_h > src_h);
    ID3D11Texture2D* current_tex = source;
    ComPtr<ID3D11ShaderResourceView> owned_srv;
    ID3D11ShaderResourceView* current_srv = source_srv;
    unsigned cur_w = src_w;
    unsigned cur_h = src_h;
    bool cur_hdr = source_is_hdr;
    uint32_t active_sr = 0;
    uint32_t active_hdr = 0;

    // Step 1A: Explicit ONNX AI SR (7) or Auto (1) when ONNX SR is loaded on non-NVIDIA
    // (on NVIDIA, Auto prefers hardware RTX VSR first for <0.5ms latency, unless user picked OnnxModel).
    const bool prefer_onnx_sr = want_sr && is_upscaling && !source_is_hdr && enhancer->ort_sr &&
        (params.sr_method == 7 || (params.sr_method == 1 && enhancer->vendor_id != kVendorNvidia));
    if (prefer_onnx_sr) {
        ID3D11Texture2D* t = nullptr;
        ID3D11ShaderResourceView* s = nullptr;
        unsigned ow = 0, oh = 0;
        if (enhancer->try_onnx_sr(current_tex, cur_w, cur_h, dst_w, dst_h, params.sr_sharpness, &t, &s, &ow, &oh)) {
            current_tex = t;
            current_srv = s;
            cur_w = ow;
            cur_h = oh;
            active_sr = 6;
        }
    }

    // Step 1B: Native D3D11 HLSL ArtCNN-C4F16 Neural Shader (zero ORT DLL, runs on Intel UHD/Arc/AMD/NV!)
    const bool prefer_artcnn = want_sr && active_sr == 0 && is_upscaling && !source_is_hdr &&
        enhancer->artcnn_weights_ready &&
        (params.sr_method == 6 || params.sr_method == 7 ||
         (params.sr_method == 1 && enhancer->vendor_id != kVendorNvidia));
    if (prefer_artcnn) {
        ID3D11Texture2D* t = nullptr;
        ID3D11ShaderResourceView* s = nullptr;
        unsigned ow = 0, oh = 0;
        if (enhancer->try_artcnn_hlsl(current_srv, cur_w, cur_h, dst_w, dst_h, params.sr_sharpness, &t, &s, &ow, &oh)) {
            current_tex = t;
            current_srv = s;
            cur_w = ow;
            cur_h = oh;
            active_sr = 5;
        }
    }

    // Step 1C: Hardware VideoProcessor extensions (NVIDIA RTX VSR / TrueHDR, Intel VSR).
    const bool want_nv_vsr = want_sr && active_sr == 0 && is_upscaling && !source_is_hdr &&
        enhancer->vendor_id == kVendorNvidia &&
        (params.sr_method == 1 || params.sr_method == 2);
    const bool want_intel_vsr = want_sr && active_sr == 0 && is_upscaling && !source_is_hdr &&
        enhancer->vendor_id == kVendorIntel &&
        (params.sr_method == 1 || params.sr_method == 3);
    const bool want_nv_truehdr = want_auto_hdr && !cur_hdr &&
        enhancer->vendor_id == kVendorNvidia &&
        (params.auto_hdr_method == 1 || params.auto_hdr_method == 2);

    bool nv_vsr_ok = false, nv_hdr_ok = false, intel_vsr_ok = false;
    if (enhancer->try_vendor_vp(current_tex, cur_w, cur_h,
                                (want_nv_vsr || want_intel_vsr) ? dst_w : cur_w,
                                (want_nv_vsr || want_intel_vsr) ? dst_h : cur_h,
                                want_nv_vsr, want_nv_truehdr, want_intel_vsr,
                                &nv_vsr_ok, &nv_hdr_ok, &intel_vsr_ok)) {
        if (SUCCEEDED(enhancer->device->CreateShaderResourceView(enhancer->vp_out_tex.Get(), nullptr, &owned_srv))) {
            current_tex = enhancer->vp_out_tex.Get();
            current_srv = owned_srv.Get();
            cur_w = enhancer->vp_dst_w;
            cur_h = enhancer->vp_dst_h;
            if (nv_vsr_ok) active_sr = 1;
            else if (intel_vsr_ok) active_sr = 2;
            if (nv_hdr_ok) {
                cur_hdr = true;
                active_hdr = 1;
            }
        }
    }

    // Step 1D: Fallback on NVIDIA Auto -> ONNX SR -> ArtCNN HLSL if RTX VSR wasn't available.
    if (want_sr && active_sr == 0 && is_upscaling && !cur_hdr && params.sr_method == 1) {
        ID3D11Texture2D* t = nullptr;
        ID3D11ShaderResourceView* s = nullptr;
        unsigned ow = 0, oh = 0;
        if (enhancer->ort_sr &&
            enhancer->try_onnx_sr(current_tex, cur_w, cur_h, dst_w, dst_h, params.sr_sharpness, &t, &s, &ow, &oh)) {
            current_tex = t; current_srv = s; cur_w = ow; cur_h = oh; active_sr = 6;
        } else if (enhancer->artcnn_weights_ready &&
                   enhancer->try_artcnn_hlsl(current_srv, cur_w, cur_h, dst_w, dst_h, params.sr_sharpness, &t, &s, &ow, &oh)) {
            current_tex = t; current_srv = s; cur_w = ow; cur_h = oh; active_sr = 5;
        }
    }

    // Step 2: Cross-vendor HLSL Super Resolution fallback (FSR 1.0 EASU+RCAS or CAS).
    if (want_sr && active_sr == 0 && enhancer->ensure_core_shaders()) {
        const DXGI_FORMAT fmt = cur_hdr ? DXGI_FORMAT_R16G16B16A16_FLOAT : DXGI_FORMAT_R8G8B8A8_UNORM;
        const bool use_fsr1 = (params.sr_method != 5) && is_upscaling;
        if (use_fsr1) {
            if (enhancer->easu_tex.ensure(enhancer->device.Get(), dst_w, dst_h, fmt) &&
                enhancer->sr_out_tex.ensure(enhancer->device.Get(), dst_w, dst_h, fmt)) {
                ShaderParams sp{};
                sp.src_size[0] = float(cur_w); sp.src_size[1] = float(cur_h);
                sp.src_size[2] = 1.f / float(cur_w); sp.src_size[3] = 1.f / float(cur_h);
                sp.dst_size[0] = float(dst_w); sp.dst_size[1] = float(dst_h);
                sp.dst_size[2] = 1.f / float(dst_w); sp.dst_size[3] = 1.f / float(dst_h);
                sp.options[0] = params.sr_sharpness;
                sp.fg[2] = cur_hdr ? 1.f : 0.f;
                enhancer->run_pass(enhancer->ps_easu.Get(), enhancer->easu_tex.rtv.Get(),
                                   dst_w, dst_h, current_srv, nullptr, nullptr, sp);

                sp.src_size[0] = float(dst_w); sp.src_size[1] = float(dst_h);
                sp.src_size[2] = 1.f / float(dst_w); sp.src_size[3] = 1.f / float(dst_h);
                enhancer->run_pass(enhancer->ps_rcas.Get(), enhancer->sr_out_tex.rtv.Get(),
                                   dst_w, dst_h, enhancer->easu_tex.srv.Get(), nullptr, nullptr, sp);
                current_tex = enhancer->sr_out_tex.tex.Get();
                current_srv = enhancer->sr_out_tex.srv.Get();
                cur_w = dst_w;
                cur_h = dst_h;
                active_sr = 3;
            }
        } else {
            if (enhancer->sr_out_tex.ensure(enhancer->device.Get(), dst_w, dst_h, fmt)) {
                ShaderParams sp{};
                sp.src_size[0] = float(cur_w); sp.src_size[1] = float(cur_h);
                sp.src_size[2] = 1.f / float(cur_w); sp.src_size[3] = 1.f / float(cur_h);
                sp.dst_size[0] = float(dst_w); sp.dst_size[1] = float(dst_h);
                sp.dst_size[2] = 1.f / float(dst_w); sp.dst_size[3] = 1.f / float(dst_h);
                sp.options[0] = params.sr_sharpness;
                sp.fg[2] = cur_hdr ? 1.f : 0.f;
                enhancer->run_pass(enhancer->ps_rcas.Get(), enhancer->sr_out_tex.rtv.Get(),
                                   dst_w, dst_h, current_srv, nullptr, nullptr, sp);
                current_tex = enhancer->sr_out_tex.tex.Get();
                current_srv = enhancer->sr_out_tex.srv.Get();
                cur_w = dst_w;
                cur_h = dst_h;
                active_sr = 4;
            }
        }
    }

    // Step 3: Cross-vendor Perceptual Inverse Tone Mapping (Auto HDR) if TrueHDR didn't run.
    if (want_auto_hdr && !cur_hdr && enhancer->ensure_core_shaders()) {
        if (enhancer->hdr_out_tex.ensure(enhancer->device.Get(), cur_w, cur_h, DXGI_FORMAT_R16G16B16A16_FLOAT)) {
            ShaderParams sp{};
            sp.src_size[0] = float(cur_w); sp.src_size[1] = float(cur_h);
            sp.src_size[2] = 1.f / float(cur_w); sp.src_size[3] = 1.f / float(cur_h);
            sp.dst_size[0] = float(cur_w); sp.dst_size[1] = float(cur_h);
            sp.dst_size[2] = 1.f / float(cur_w); sp.dst_size[3] = 1.f / float(cur_h);
            sp.options[1] = sdr_white_nits;
            sp.options[2] = params.auto_hdr_peak_nits;
            sp.options[3] = params.auto_hdr_saturation;
            enhancer->run_pass(enhancer->ps_itm.Get(), enhancer->hdr_out_tex.rtv.Get(),
                               cur_w, cur_h, current_srv, nullptr, nullptr, sp);
            current_tex = enhancer->hdr_out_tex.tex.Get();
            current_srv = enhancer->hdr_out_tex.srv.Get();
            cur_hdr = true;
            active_hdr = 2;
        }
    }

    if (out_is_hdr) *out_is_hdr = cur_hdr;
    if (out_status) {
        out_status->vendor_id = enhancer->vendor_id;
        out_status->active_sr = active_sr;
        out_status->active_auto_hdr = active_hdr;
    }
    return (current_tex != source) ? current_tex : nullptr;
}

void eclipse_enhancer_push_fg_frame(
    EclipseEnhancer* enhancer,
    ID3D11Texture2D* frame,
    unsigned w,
    unsigned h,
    DXGI_FORMAT format) {
    if (!enhancer || !frame || !enhancer->ensure_core_shaders() || w < 16 || h < 16) return;
    if (enhancer->fg_count > 0 &&
        (enhancer->fg_history[enhancer->fg_curr_idx].w != w ||
         enhancer->fg_history[enhancer->fg_curr_idx].h != h ||
         enhancer->fg_history[enhancer->fg_curr_idx].fmt != format)) {
        enhancer->fg_count = 0;
    }
    const unsigned next = (enhancer->fg_count == 0) ? 0 : (1 - enhancer->fg_curr_idx);
    if (!enhancer->fg_history[next].ensure(enhancer->device.Get(), w, h, format)) return;
    enhancer->context->CopyResource(enhancer->fg_history[next].tex.Get(), frame);

    // Build 3-level Gaussian luma pyramid: L0 (w/4), L1 (w/8), L2 (w/16).
    const unsigned l0_w = std::max(16u, w / 4);
    const unsigned l0_h = std::max(16u, h / 4);
    const unsigned l1_w = std::max(8u, l0_w / 2);
    const unsigned l1_h = std::max(8u, l0_h / 2);
    const unsigned l2_w = std::max(4u, l1_w / 2);
    const unsigned l2_h = std::max(4u, l1_h / 2);

    if (enhancer->fg_luma_l0[next].ensure(enhancer->device.Get(), l0_w, l0_h, DXGI_FORMAT_R16_FLOAT) &&
        enhancer->fg_luma_l1[next].ensure(enhancer->device.Get(), l1_w, l1_h, DXGI_FORMAT_R16_FLOAT) &&
        enhancer->fg_luma_l2[next].ensure(enhancer->device.Get(), l2_w, l2_h, DXGI_FORMAT_R16_FLOAT)) {
        ShaderParams sp{};
        sp.src_size[0] = float(w); sp.src_size[1] = float(h);
        sp.src_size[2] = 1.f / float(w); sp.src_size[3] = 1.f / float(h);
        sp.dst_size[0] = float(l0_w); sp.dst_size[1] = float(l0_h);
        sp.dst_size[2] = 1.f / float(l0_w); sp.dst_size[3] = 1.f / float(l0_h);
        sp.fg[2] = (format == DXGI_FORMAT_R16G16B16A16_FLOAT) ? 1.f : 0.f;
        enhancer->run_pass(enhancer->ps_fg_luma.Get(), enhancer->fg_luma_l0[next].rtv.Get(),
                           l0_w, l0_h, enhancer->fg_history[next].srv.Get(), nullptr, nullptr, sp);

        sp.src_size[0] = float(l0_w); sp.src_size[1] = float(l0_h);
        sp.src_size[2] = 1.f / float(l0_w); sp.src_size[3] = 1.f / float(l0_h);
        sp.dst_size[0] = float(l1_w); sp.dst_size[1] = float(l1_h);
        sp.dst_size[2] = 1.f / float(l1_w); sp.dst_size[3] = 1.f / float(l1_h);
        enhancer->run_pass(enhancer->ps_fg_down2.Get(), enhancer->fg_luma_l1[next].rtv.Get(),
                           l1_w, l1_h, enhancer->fg_luma_l0[next].srv.Get(), nullptr, nullptr, sp);

        sp.src_size[0] = float(l1_w); sp.src_size[1] = float(l1_h);
        sp.src_size[2] = 1.f / float(l1_w); sp.src_size[3] = 1.f / float(l1_h);
        sp.dst_size[0] = float(l2_w); sp.dst_size[1] = float(l2_h);
        sp.dst_size[2] = 1.f / float(l2_w); sp.dst_size[3] = 1.f / float(l2_h);
        enhancer->run_pass(enhancer->ps_fg_down2.Get(), enhancer->fg_luma_l2[next].rtv.Get(),
                           l2_w, l2_h, enhancer->fg_luma_l1[next].srv.Get(), nullptr, nullptr, sp);
    }
    enhancer->fg_curr_idx = next;
    if (enhancer->fg_count < 2) enhancer->fg_count++;
    enhancer->fg_push_epoch++;
    enhancer->fg_interp_valid = false;
}

ID3D11Texture2D* eclipse_enhancer_interpolate(
    EclipseEnhancer* enhancer,
    uint32_t quality,
    float alpha,
    EclipseEnhanceStatus* out_status) {
    if (!enhancer || !enhancer->ensure_core_shaders() || enhancer->fg_count < 2) return nullptr;
    enhancer->sync_ai_assets();

    // Reuse cached interpolated texture when redrawing the same frame pair (e.g. cursor move).
    if (enhancer->fg_interp_valid &&
        enhancer->fg_interp_epoch == enhancer->fg_push_epoch &&
        enhancer->fg_interp_quality == quality &&
        std::fabs(enhancer->fg_interp_alpha - alpha) < 0.02f &&
        enhancer->fg_output.tex) {
        if (out_status) out_status->active_fg = enhancer->fg_interp_backend;
        return enhancer->fg_output.tex.Get();
    }

    const unsigned curr_i = enhancer->fg_curr_idx;
    const unsigned prev_i = 1 - curr_i;
    auto& prev_tex = enhancer->fg_history[prev_i];
    auto& curr_tex = enhancer->fg_history[curr_i];
    if (!prev_tex.srv || !curr_tex.srv) return nullptr;

    const unsigned w = curr_tex.w;
    const unsigned h = curr_tex.h;

    // 1) Try RIFE ONNX AI Frame Interpolation when installed and SDR 8-bit texture.
    if (enhancer->ort_vfi &&
        (curr_tex.fmt == DXGI_FORMAT_B8G8R8A8_UNORM || curr_tex.fmt == DXGI_FORMAT_R8G8B8A8_UNORM) &&
        w <= 2560 && h <= 1440) {
        unsigned w0 = 0, h0 = 0, w1 = 0, h1 = 0;
        if (enhancer->read_texture_to_bgra(prev_tex.tex.Get(), enhancer->ort_read_fg0, enhancer->ort_tmp_bgra0, w0, h0) &&
            enhancer->read_texture_to_bgra(curr_tex.tex.Get(), enhancer->ort_read_fg1, enhancer->ort_tmp_bgra1, w1, h1) &&
            w0 == w && h0 == h && w1 == w && h1 == h &&
            eclipse_ort_vfi_run_bgra(
                enhancer->ort_vfi,
                enhancer->ort_tmp_bgra0.data(), w * 4,
                enhancer->ort_tmp_bgra1.data(), w * 4,
                w, h, alpha, enhancer->ort_out_bgra) &&
            enhancer->fg_output.ensure(enhancer->device.Get(), w, h, DXGI_FORMAT_B8G8R8A8_UNORM)) {
            enhancer->context->UpdateSubresource(
                enhancer->fg_output.tex.Get(), 0, nullptr, enhancer->ort_out_bgra.data(), w * 4, 0);
            enhancer->fg_interp_epoch = enhancer->fg_push_epoch;
            enhancer->fg_interp_alpha = alpha;
            enhancer->fg_interp_quality = quality;
            enhancer->fg_interp_backend = 2;
            enhancer->fg_interp_valid = true;
            if (out_status) out_status->active_fg = 2;
            return enhancer->fg_output.tex.Get();
        }
    }

    // 2) 3-Level Coarse-to-Fine Gaussian Pyramid GPU Optical Flow.
    auto& prev_l0 = enhancer->fg_luma_l0[prev_i];
    auto& curr_l0 = enhancer->fg_luma_l0[curr_i];
    auto& prev_l1 = enhancer->fg_luma_l1[prev_i];
    auto& curr_l1 = enhancer->fg_luma_l1[curr_i];
    auto& prev_l2 = enhancer->fg_luma_l2[prev_i];
    auto& curr_l2 = enhancer->fg_luma_l2[curr_i];
    if (!prev_l0.srv || !curr_l0.srv || !prev_l1.srv || !curr_l1.srv || !prev_l2.srv || !curr_l2.srv) {
        return nullptr;
    }

    const unsigned l0_w = curr_l0.w, l0_h = curr_l0.h;
    const unsigned l1_w = curr_l1.w, l1_h = curr_l1.h;
    const unsigned l2_w = curr_l2.w, l2_h = curr_l2.h;

    if (!enhancer->fg_mv_l2.ensure(enhancer->device.Get(), l2_w, l2_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_mv_l2_s.ensure(enhancer->device.Get(), l2_w, l2_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_mv_l1.ensure(enhancer->device.Get(), l1_w, l1_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_mv_l1_s.ensure(enhancer->device.Get(), l1_w, l1_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_mv_raw.ensure(enhancer->device.Get(), l0_w, l0_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_mv_smooth.ensure(enhancer->device.Get(), l0_w, l0_h, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_output.ensure(enhancer->device.Get(), w, h, curr_tex.fmt)) {
        return nullptr;
    }

    const float r_coarse = (quality <= 1) ? 2.f : (quality == 2 ? 3.f : 4.f);
    const float r_fine = (quality <= 1) ? 2.f : (quality == 2 ? 3.f : 4.f);

    // Level 2 (w/16): coarse search up to +/-64 full-res px.
    ShaderParams sp{};
    sp.src_size[0] = float(l2_w); sp.src_size[1] = float(l2_h);
    sp.src_size[2] = 1.f / float(l2_w); sp.src_size[3] = 1.f / float(l2_h);
    sp.dst_size[0] = float(l2_w); sp.dst_size[1] = float(l2_h);
    sp.dst_size[2] = 1.f / float(l2_w); sp.dst_size[3] = 1.f / float(l2_h);
    sp.fg[0] = alpha; sp.fg[1] = r_coarse; sp.fg[3] = 0.f;
    enhancer->run_pass(enhancer->ps_fg_est.Get(), enhancer->fg_mv_l2.rtv.Get(),
                       l2_w, l2_h, prev_l2.srv.Get(), curr_l2.srv.Get(), nullptr, sp);
    enhancer->run_pass(enhancer->ps_fg_smooth.Get(), enhancer->fg_mv_l2_s.rtv.Get(),
                       l2_w, l2_h, enhancer->fg_mv_l2.srv.Get(), nullptr, nullptr, sp);

    // Level 1 (w/8): refine from L2 coarse prior.
    sp.src_size[0] = float(l1_w); sp.src_size[1] = float(l1_h);
    sp.src_size[2] = 1.f / float(l1_w); sp.src_size[3] = 1.f / float(l1_h);
    sp.dst_size[0] = float(l1_w); sp.dst_size[1] = float(l1_h);
    sp.dst_size[2] = 1.f / float(l1_w); sp.dst_size[3] = 1.f / float(l1_h);
    sp.fg[1] = 2.f; sp.fg[3] = 1.f;
    enhancer->run_pass(enhancer->ps_fg_est.Get(), enhancer->fg_mv_l1.rtv.Get(),
                       l1_w, l1_h, prev_l1.srv.Get(), curr_l1.srv.Get(), enhancer->fg_mv_l2_s.srv.Get(), sp);
    enhancer->run_pass(enhancer->ps_fg_smooth.Get(), enhancer->fg_mv_l1_s.rtv.Get(),
                       l1_w, l1_h, enhancer->fg_mv_l1.srv.Get(), nullptr, nullptr, sp);

    // Level 0 (w/4): final fine refinement.
    sp.src_size[0] = float(l0_w); sp.src_size[1] = float(l0_h);
    sp.src_size[2] = 1.f / float(l0_w); sp.src_size[3] = 1.f / float(l0_h);
    sp.dst_size[0] = float(l0_w); sp.dst_size[1] = float(l0_h);
    sp.dst_size[2] = 1.f / float(l0_w); sp.dst_size[3] = 1.f / float(l0_h);
    sp.fg[1] = r_fine; sp.fg[3] = 1.f;
    enhancer->run_pass(enhancer->ps_fg_est.Get(), enhancer->fg_mv_raw.rtv.Get(),
                       l0_w, l0_h, prev_l0.srv.Get(), curr_l0.srv.Get(), enhancer->fg_mv_l1_s.srv.Get(), sp);
    enhancer->run_pass(enhancer->ps_fg_smooth.Get(), enhancer->fg_mv_smooth.rtv.Get(),
                       l0_w, l0_h, enhancer->fg_mv_raw.srv.Get(), nullptr, nullptr, sp);

    // Final occlusion-aware bidirectional warp at full resolution.
    sp.src_size[0] = float(w); sp.src_size[1] = float(h);
    sp.src_size[2] = 1.f / float(w); sp.src_size[3] = 1.f / float(h);
    sp.dst_size[0] = float(w); sp.dst_size[1] = float(h);
    sp.dst_size[2] = 1.f / float(w); sp.dst_size[3] = 1.f / float(h);
    enhancer->run_pass(enhancer->ps_fg_warp.Get(), enhancer->fg_output.rtv.Get(),
                       w, h, prev_tex.srv.Get(), curr_tex.srv.Get(), enhancer->fg_mv_smooth.srv.Get(), sp);

    enhancer->fg_interp_epoch = enhancer->fg_push_epoch;
    enhancer->fg_interp_alpha = alpha;
    enhancer->fg_interp_quality = quality;
    enhancer->fg_interp_backend = 1;
    enhancer->fg_interp_valid = true;
    if (out_status) out_status->active_fg = 1;
    return enhancer->fg_output.tex.Get();
}

ID3D11Texture2D* eclipse_enhancer_fg_select(
    EclipseEnhancer* enhancer,
    uint32_t quality,
    float blend,
    EclipseEnhanceStatus* out_status) {
    if (!enhancer || enhancer->fg_count == 0) return nullptr;
    enhancer->sync_ai_assets();
    const uint32_t backend = enhancer->ort_vfi ? 2u : 1u;
    if (enhancer->fg_count < 2) {
        if (out_status) out_status->active_fg = backend;
        return enhancer->fg_history[enhancer->fg_curr_idx].tex.Get();
    }
    const unsigned curr_i = enhancer->fg_curr_idx;
    const unsigned prev_i = 1 - curr_i;

    // Strictly monotonic 1-source-frame-delay presentation queue:
    //   ShowPrev (blend <= 0.05) -> F_{N-1}
    //   ShowMid  (0.05..0.95)    -> interp(F_{N-1}, F_N, blend)
    //   ShowCurr (blend >= 0.95) -> F_N (static desktop settle, zero lag on idle)
    if (blend <= 0.05f) {
        if (out_status) out_status->active_fg = backend;
        return enhancer->fg_history[prev_i].tex.Get();
    }
    if (blend >= 0.95f) {
        if (out_status) out_status->active_fg = backend;
        return enhancer->fg_history[curr_i].tex.Get();
    }
    if (ID3D11Texture2D* interp = eclipse_enhancer_interpolate(enhancer, quality, blend, out_status)) {
        return interp;
    }
    if (out_status) out_status->active_fg = backend;
    return enhancer->fg_history[curr_i].tex.Get();
}

namespace {
struct HostFgState {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D10Multithread> threading;
    EclipseEnhancer* enhancer = nullptr;
    ~HostFgState() {
        eclipse_enhancer_destroy(enhancer);
    }
};
} // namespace

extern "C" uint32_t eclipse_primary_gpu_vendor_id() {
    ComPtr<IDXGIFactory1> factory;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory))) || !factory) return 0;
    ComPtr<IDXGIAdapter1> adapter;
    if (FAILED(factory->EnumAdapters1(0, &adapter)) || !adapter) return 0;
    DXGI_ADAPTER_DESC1 desc{};
    if (FAILED(adapter->GetDesc1(&desc))) return 0;
    return desc.VendorId;
}

extern "C" void eclipse_ai_configure(
    const char* runtime_path,
    const char* sr_model_path,
    const char* vfi_model_path,
    const char* cache_dir) {
    SrwLock lock(g_ai_cfg.mu);
    std::string rt = runtime_path ? runtime_path : "";
    std::string sr = sr_model_path ? sr_model_path : "";
    std::string vfi = vfi_model_path ? vfi_model_path : "";
    std::string cache = cache_dir ? cache_dir : "";
    if (rt == g_ai_cfg.runtime_path &&
        sr == g_ai_cfg.sr_model_path &&
        vfi == g_ai_cfg.vfi_model_path &&
        cache == g_ai_cfg.cache_dir) {
        return;
    }
    g_ai_cfg.runtime_path = std::move(rt);
    g_ai_cfg.sr_model_path = std::move(sr);
    g_ai_cfg.vfi_model_path = std::move(vfi);
    g_ai_cfg.cache_dir = std::move(cache);
    g_ai_cfg.generation++;
}

extern "C" void eclipse_ai_set_artcnn_weights(const float* weights, size_t float_count) {
    SrwLock lock(g_ai_cfg.mu);
    if (!weights || float_count != kArtCnnPackedFloats) {
        if (!g_ai_cfg.artcnn_weights.empty()) {
            g_ai_cfg.artcnn_weights.clear();
            g_ai_cfg.generation++;
        }
        return;
    }
    if (g_ai_cfg.artcnn_weights.size() == float_count &&
        std::memcmp(g_ai_cfg.artcnn_weights.data(), weights, float_count * sizeof(float)) == 0) {
        return;
    }
    g_ai_cfg.artcnn_weights.assign(weights, weights + float_count);
    g_ai_cfg.generation++;
}

extern "C" void* eclipse_host_fg_open(void* raw_device) {
    if (!raw_device) return nullptr;
    try {
        auto* dev = static_cast<ID3D11Device*>(raw_device);
        auto state = std::make_unique<HostFgState>();
        state->device = dev;
        dev->GetImmediateContext(&state->context);
        if (!state->context) return nullptr;
        if (SUCCEEDED(state->context.As(&state->threading)) && state->threading) {
            state->threading->SetMultithreadProtected(TRUE);
        }
        state->enhancer = eclipse_enhancer_create(dev, state->context.Get());
        if (!state->enhancer || !state->enhancer->ensure_core_shaders()) return nullptr;
        return state.release();
    } catch (...) {
        return nullptr;
    }
}

extern "C" void eclipse_host_fg_close(void* fg) {
    delete static_cast<HostFgState*>(fg);
}

extern "C" void* eclipse_host_fg_step(void* raw_fg, void* raw_texture, uint32_t quality, float alpha) {
    if (!raw_fg || !raw_texture) return nullptr;
    auto* state = static_cast<HostFgState*>(raw_fg);
    auto* tex = static_cast<ID3D11Texture2D*>(raw_texture);
    struct Lock {
        ID3D10Multithread* p;
        explicit Lock(ID3D10Multithread* v) : p(v) { if (p) p->Enter(); }
        ~Lock() { if (p) p->Leave(); }
    } lock(state->threading.Get());

    D3D11_TEXTURE2D_DESC td{};
    tex->GetDesc(&td);
    if (td.Width < 16 || td.Height < 16 || td.ArraySize != 1 || td.MipLevels != 1) return nullptr;
    if (td.Format != DXGI_FORMAT_B8G8R8A8_UNORM && td.Format != DXGI_FORMAT_R16G16B16A16_FLOAT) {
        return nullptr;
    }
    eclipse_enhancer_push_fg_frame(state->enhancer, tex, td.Width, td.Height, td.Format);
    EclipseEnhanceStatus st{};
    ID3D11Texture2D* interp = eclipse_enhancer_interpolate(state->enhancer, quality, alpha, &st);
    if (!interp) return nullptr;

    D3D11_TEXTURE2D_DESC out_desc{};
    out_desc.Width = td.Width;
    out_desc.Height = td.Height;
    out_desc.MipLevels = 1;
    out_desc.ArraySize = 1;
    out_desc.Format = td.Format;
    out_desc.SampleDesc.Count = 1;
    out_desc.Usage = D3D11_USAGE_DEFAULT;
    out_desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    ComPtr<ID3D11Texture2D> out_tex;
    if (FAILED(state->device->CreateTexture2D(&out_desc, nullptr, &out_tex)) || !out_tex) {
        return nullptr;
    }
    state->context->CopyResource(out_tex.Get(), interp);
    state->context->Flush();
    return out_tex.Detach();
}

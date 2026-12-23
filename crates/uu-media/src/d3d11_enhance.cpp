// Windows D3D11 GPU enhancement engine: NVIDIA RTX VSR / TrueHDR, Intel VPE VSR,
// AMD FSR 1.0 (EASU+RCAS), CAS sharpening, Perceptual ITM AutoHDR, and GPU
// bidirectional optical-flow frame interpolation. MIT OR Apache-2.0.
#include "d3d11_enhance.h"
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

using Microsoft::WRL::ComPtr;

namespace {

constexpr uint32_t kVendorNvidia = 0x10DE;
constexpr uint32_t kVendorAmd = 0x1002;
constexpr uint32_t kVendorIntel = 0x8086;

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
    float options[4];  // sharpness, sdr_white_nits, peak_nits, saturation
    float fg[4];       // alpha, search_radius, is_hdr_input, flags
};

// All passes are compiled as Feature Level 11_0 vs_5_0 / ps_5_0 full-screen
// triangle passes so they run reliably across RTX 4090, RX 7900 XTX, and Intel Arc.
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
    float4 fg;       // x=alpha, y=search_radius, z=is_hdr_input, w=flags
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
// 12-tap directional elliptical Lanczos2 filter with local gradient analysis.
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

    // 12-tap cross pattern:
    //     b c
    //   e f g h
    //   i j k l
    //     n o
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
    // Preserve HDR headroom when input is linear scRGB (> 1.0).
    if (fg.z > 0.5) {
        sharp = max(((b + d + f + h) * w + e) * rcp, 0.0);
    }
    return float4(sharp, 1.0);
}

// -----------------------------------------------------------------------------
// Pass 3: Perceptual SDR -> scRGB HDR Inverse Tone Mapping
// Output is linear BT.709 scRGB where 1.0 = 80 nits (matches Eclipse HDR chain).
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
// Frame Generation Passes (GPU Bidirectional Optical-Flow Interpolation)
// -----------------------------------------------------------------------------
// FG Pass A: Downsample RGB to quarter-res luma for fast block motion search.
float4 ps_fg_luma(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float3 c = tex0.SampleLevel(linear_samp, uv, 0).rgb;
    float y = luma709(c);
    if (fg.z > 0.5) {
        // Compress scRGB HDR luminance into [0,1] perceptual space for SAD stability.
        y = y / (1.0 + max(y, 0.0));
    }
    return float4(y, y, y, 1.0);
}

// FG Pass B: Block-matching motion estimation (prev=t0, curr=t1) -> RG16F (dx, dy) in UV space, B=error
float4 ps_fg_estimate(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float2 px = dst_size.zw;
    int radius = (int)clamp(fg.y, 2.0, 8.0);
    int step_sz = (radius > 4) ? 2 : 1;

    float best_err = 1e9;
    float2 best_mv = 0.0;

    // 3x3 patch SAD around current quarter-res pixel.
    float zero_err = 0.0;
    [unroll] for (int py = -1; py <= 1; py++) {
        [unroll] for (int px_i = -1; px_i <= 1; px_i++) {
            float2 o = float2(px_i, py) * px;
            zero_err += abs(tex0.SampleLevel(linear_samp, uv + o, 0).r - tex1.SampleLevel(linear_samp, uv + o, 0).r);
        }
    }
    best_err = zero_err;

    if (zero_err > 0.04) {
        for (int dy = -radius; dy <= radius; dy += step_sz) {
            for (int dx = -radius; dx <= radius; dx += step_sz) {
                if (dx == 0 && dy == 0) continue;
                float2 mv = float2(dx, dy) * px;
                float err = 0.0;
                [unroll] for (int py = -1; py <= 1; py++) {
                    [unroll] for (int px_i = -1; px_i <= 1; px_i++) {
                        float2 o = float2(px_i, py) * px;
                        err += abs(tex0.SampleLevel(linear_samp, uv + o - 0.5 * mv, 0).r
                                 - tex1.SampleLevel(linear_samp, uv + o + 0.5 * mv, 0).r);
                    }
                }
                // Small distance penalty suppresses spurious vectors on flat areas.
                err += (abs(dx) + abs(dy)) * 0.004;
                if (err < best_err) {
                    best_err = err;
                    best_mv = mv;
                }
            }
        }
        // Fine +/-1 refinement around coarse best.
        if (step_sz > 1) {
            float2 center = best_mv;
            for (int dy = -1; dy <= 1; dy++) {
                for (int dx = -1; dx <= 1; dx++) {
                    if (dx == 0 && dy == 0) continue;
                    float2 mv = center + float2(dx, dy) * px;
                    float err = 0.0;
                    [unroll] for (int py = -1; py <= 1; py++) {
                        [unroll] for (int px_i = -1; px_i <= 1; px_i++) {
                            float2 o = float2(px_i, py) * px;
                            err += abs(tex0.SampleLevel(linear_samp, uv + o - 0.5 * mv, 0).r
                                     - tex1.SampleLevel(linear_samp, uv + o + 0.5 * mv, 0).r);
                        }
                    }
                    err += (abs(mv.x / px.x) + abs(mv.y / px.y)) * 0.004;
                    if (err < best_err) {
                        best_err = err;
                        best_mv = mv;
                    }
                }
            }
        }
    }
    return float4(best_mv.x, best_mv.y, best_err / 9.0, 1.0);
}

// FG Pass C: 3x3 outlier-resistant motion vector smoothing (edge-preserving).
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
            float w = 1.0 / (1.0 + n.z * 16.0);
            acc += n.xy * w;
            err_acc += n.z * w;
            wsum += w;
        }
    }
    return float4(acc / wsum, err_acc / wsum, 1.0);
}

// FG Pass D: Bidirectional occlusion-aware motion-compensated synthesis at phase alpha.
// prev=t0, curr=t1, smooth_mv=t2
float4 ps_fg_warp(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy * dst_size.zw;
    float alpha = saturate(fg.x);
    float4 mv_info = tex2.SampleLevel(linear_samp, uv, 0);
    float2 mv = mv_info.xy;
    float conf = mv_info.z;

    // Scene cut or severe occlusion fallback: cross-fade/hold curr cleanly.
    if (conf > 0.22) {
        return tex1.SampleLevel(linear_samp, uv, 0);
    }

    float2 uv0 = saturate(uv - alpha * mv);
    float2 uv1 = saturate(uv + (1.0 - alpha) * mv);
    float4 c0 = tex0.SampleLevel(linear_samp, uv0, 0);
    float4 c1 = tex1.SampleLevel(linear_samp, uv1, 0);

    // Consistency check between warped samples reduces edge ghosting.
    float diff = length(c0.rgb - c1.rgb);
    float reliability = saturate(1.0 - diff * 1.5);
    float4 warped = lerp(c0, c1, alpha);
    float4 fallback = lerp(tex0.SampleLevel(linear_samp, uv, 0), tex1.SampleLevel(linear_samp, uv, 0), alpha);
    return lerp(fallback, warped, reliability);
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

} // namespace

struct EclipseEnhancer {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    uint32_t vendor_id = 0;

    // HLSL pipeline
    bool shaders_ready = false;
    ComPtr<ID3D11VertexShader> vs_full;
    ComPtr<ID3D11PixelShader> ps_easu;
    ComPtr<ID3D11PixelShader> ps_rcas;
    ComPtr<ID3D11PixelShader> ps_itm;
    ComPtr<ID3D11PixelShader> ps_fg_luma;
    ComPtr<ID3D11PixelShader> ps_fg_est;
    ComPtr<ID3D11PixelShader> ps_fg_smooth;
    ComPtr<ID3D11PixelShader> ps_fg_warp;
    ComPtr<ID3D11Buffer> cbuffer;
    ComPtr<ID3D11SamplerState> linear_samp;
    ComPtr<ID3D11SamplerState> point_samp;
    ComPtr<ID3D11RasterizerState> rasterizer;
    ComPtr<ID3D11DepthStencilState> depth;

    // Intermediate GPU targets (SR + AutoHDR)
    RenderTex easu_tex;
    RenderTex sr_out_tex;
    RenderTex hdr_out_tex;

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

    // Optical-flow Frame Generation ring (prev + curr)
    RenderTex fg_history[2];
    unsigned fg_curr_idx = 0;
    unsigned fg_count = 0;
    RenderTex fg_luma[2];
    RenderTex fg_mv_raw;
    RenderTex fg_mv_smooth;
    RenderTex fg_output;

    EclipseEnhancer(ID3D11Device* dev, ID3D11DeviceContext* ctx)
        : device(dev), context(ctx), vendor_id(eclipse_enhancer_vendor_id(dev)) {
        init_shaders();
        dev->QueryInterface(IID_PPV_ARGS(&video_dev));
        ctx->QueryInterface(IID_PPV_ARGS(&video_ctx));
        ctx->QueryInterface(IID_PPV_ARGS(&video_ctx1));
    }

    bool compile_ps(const char* entry, ComPtr<ID3D11PixelShader>& out) {
        ComPtr<ID3DBlob> blob, err;
        HRESULT hr = D3DCompile(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, nullptr, nullptr, nullptr,
                                entry, "ps_5_0", D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &blob, &err);
        if (FAILED(hr)) {
            if (err) {
                std::fprintf(stderr, "eclipse-enhance shader %s failed: %.*s\n",
                             entry, (int)err->GetBufferSize(), (const char*)err->GetBufferPointer());
            }
            return false;
        }
        return SUCCEEDED(device->CreatePixelShader(blob->GetBufferPointer(), blob->GetBufferSize(), nullptr, &out));
    }

    void init_shaders() {
        ComPtr<ID3DBlob> vs_blob, err;
        if (FAILED(D3DCompile(kEnhanceHlsl, sizeof(kEnhanceHlsl) - 1, nullptr, nullptr, nullptr,
                              "vs_full", "vs_5_0", D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &vs_blob, &err))) {
            return;
        }
        if (FAILED(device->CreateVertexShader(vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &vs_full))) {
            return;
        }
        if (!compile_ps("ps_fsr1_easu", ps_easu) ||
            !compile_ps("ps_rcas_cas", ps_rcas) ||
            !compile_ps("ps_auto_hdr_itm", ps_itm) ||
            !compile_ps("ps_fg_luma", ps_fg_luma) ||
            !compile_ps("ps_fg_estimate", ps_fg_est) ||
            !compile_ps("ps_fg_smooth", ps_fg_smooth) ||
            !compile_ps("ps_fg_warp", ps_fg_warp)) {
            return;
        }
        D3D11_BUFFER_DESC bd{};
        bd.ByteWidth = sizeof(ShaderParams);
        bd.Usage = D3D11_USAGE_DEFAULT;
        bd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        if (FAILED(device->CreateBuffer(&bd, nullptr, &cbuffer))) return;

        D3D11_SAMPLER_DESC sd{};
        sd.AddressU = sd.AddressV = sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        sd.MaxLOD = D3D11_FLOAT32_MAX;
        sd.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
        if (FAILED(device->CreateSamplerState(&sd, &linear_samp))) return;
        sd.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
        if (FAILED(device->CreateSamplerState(&sd, &point_samp))) return;

        D3D11_RASTERIZER_DESC rd{};
        rd.FillMode = D3D11_FILL_SOLID;
        rd.CullMode = D3D11_CULL_NONE;
        rd.DepthClipEnable = TRUE;
        if (FAILED(device->CreateRasterizerState(&rd, &rasterizer))) return;

        D3D11_DEPTH_STENCIL_DESC dd{};
        dd.DepthEnable = FALSE;
        dd.StencilEnable = FALSE;
        if (FAILED(device->CreateDepthStencilState(&dd, &depth))) return;

        shaders_ready = true;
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

    const bool want_sr = params.sr_method != 0;
    const bool want_auto_hdr = params.auto_hdr_method != 0 && !source_is_hdr && output_hdr_capable;
    if (!want_sr && !want_auto_hdr) {
        return nullptr;
    }

    const bool is_upscaling = (dst_w > src_w || dst_h > src_h);
    const bool want_nv_vsr = want_sr && is_upscaling && !source_is_hdr &&
        enhancer->vendor_id == kVendorNvidia &&
        (params.sr_method == 1 || params.sr_method == 2);
    const bool want_intel_vsr = want_sr && is_upscaling && !source_is_hdr &&
        enhancer->vendor_id == kVendorIntel &&
        (params.sr_method == 1 || params.sr_method == 3);
    const bool want_nv_truehdr = want_auto_hdr &&
        enhancer->vendor_id == kVendorNvidia &&
        (params.auto_hdr_method == 1 || params.auto_hdr_method == 2);

    ID3D11Texture2D* current_tex = source;
    ComPtr<ID3D11ShaderResourceView> owned_srv;
    ID3D11ShaderResourceView* current_srv = source_srv;
    unsigned cur_w = src_w;
    unsigned cur_h = src_h;
    bool cur_hdr = source_is_hdr;
    uint32_t active_sr = 0;
    uint32_t active_hdr = 0;

    // Step 1: Hardware VideoProcessor extensions (NVIDIA VSR / TrueHDR, Intel VSR).
    bool nv_vsr_ok = false, nv_hdr_ok = false, intel_vsr_ok = false;
    if (enhancer->try_vendor_vp(source, src_w, src_h,
                                (want_nv_vsr || want_intel_vsr) ? dst_w : src_w,
                                (want_nv_vsr || want_intel_vsr) ? dst_h : src_h,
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

    // Step 2: Cross-vendor HLSL Super Resolution (FSR 1.0 EASU+RCAS or CAS).
    if (want_sr && active_sr == 0 && enhancer->shaders_ready) {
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
            // Single-pass CAS sharpening (native resolution or explicit CAS).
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
    if (want_auto_hdr && !cur_hdr && enhancer->shaders_ready) {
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
    if (!enhancer || !frame || !enhancer->shaders_ready || w < 8 || h < 8) return;
    if (enhancer->fg_count > 0 &&
        (enhancer->fg_history[enhancer->fg_curr_idx].w != w ||
         enhancer->fg_history[enhancer->fg_curr_idx].h != h ||
         enhancer->fg_history[enhancer->fg_curr_idx].fmt != format)) {
        enhancer->fg_count = 0;
    }
    const unsigned next = (enhancer->fg_count == 0) ? 0 : (1 - enhancer->fg_curr_idx);
    if (!enhancer->fg_history[next].ensure(enhancer->device.Get(), w, h, format)) return;
    enhancer->context->CopyResource(enhancer->fg_history[next].tex.Get(), frame);

    const unsigned lw = std::max(8u, w / 4);
    const unsigned lh = std::max(8u, h / 4);
    if (enhancer->fg_luma[next].ensure(enhancer->device.Get(), lw, lh, DXGI_FORMAT_R16_FLOAT)) {
        ShaderParams sp{};
        sp.src_size[0] = float(w); sp.src_size[1] = float(h);
        sp.src_size[2] = 1.f / float(w); sp.src_size[3] = 1.f / float(h);
        sp.dst_size[0] = float(lw); sp.dst_size[1] = float(lh);
        sp.dst_size[2] = 1.f / float(lw); sp.dst_size[3] = 1.f / float(lh);
        sp.fg[2] = (format == DXGI_FORMAT_R16G16B16A16_FLOAT) ? 1.f : 0.f;
        enhancer->run_pass(enhancer->ps_fg_luma.Get(), enhancer->fg_luma[next].rtv.Get(),
                           lw, lh, enhancer->fg_history[next].srv.Get(), nullptr, nullptr, sp);
    }
    enhancer->fg_curr_idx = next;
    if (enhancer->fg_count < 2) enhancer->fg_count++;
}

ID3D11Texture2D* eclipse_enhancer_interpolate(
    EclipseEnhancer* enhancer,
    uint32_t quality,
    float alpha,
    EclipseEnhanceStatus* out_status) {
    if (!enhancer || !enhancer->shaders_ready || enhancer->fg_count < 2) return nullptr;
    const unsigned curr_i = enhancer->fg_curr_idx;
    const unsigned prev_i = 1 - curr_i;
    auto& prev_tex = enhancer->fg_history[prev_i];
    auto& curr_tex = enhancer->fg_history[curr_i];
    auto& prev_luma = enhancer->fg_luma[prev_i];
    auto& curr_luma = enhancer->fg_luma[curr_i];
    if (!prev_tex.srv || !curr_tex.srv || !prev_luma.srv || !curr_luma.srv) return nullptr;

    const unsigned w = curr_tex.w;
    const unsigned h = curr_tex.h;
    const unsigned lw = curr_luma.w;
    const unsigned lh = curr_luma.h;
    if (!enhancer->fg_mv_raw.ensure(enhancer->device.Get(), lw, lh, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_mv_smooth.ensure(enhancer->device.Get(), lw, lh, DXGI_FORMAT_R16G16B16A16_FLOAT) ||
        !enhancer->fg_output.ensure(enhancer->device.Get(), w, h, curr_tex.fmt)) {
        return nullptr;
    }

    const float radius = (quality <= 1) ? 3.f : (quality == 2 ? 5.f : 8.f);
    ShaderParams sp{};
    sp.src_size[0] = float(lw); sp.src_size[1] = float(lh);
    sp.src_size[2] = 1.f / float(lw); sp.src_size[3] = 1.f / float(lh);
    sp.dst_size[0] = float(lw); sp.dst_size[1] = float(lh);
    sp.dst_size[2] = 1.f / float(lw); sp.dst_size[3] = 1.f / float(lh);
    sp.fg[0] = alpha;
    sp.fg[1] = radius;
    enhancer->run_pass(enhancer->ps_fg_est.Get(), enhancer->fg_mv_raw.rtv.Get(),
                       lw, lh, prev_luma.srv.Get(), curr_luma.srv.Get(), nullptr, sp);

    enhancer->run_pass(enhancer->ps_fg_smooth.Get(), enhancer->fg_mv_smooth.rtv.Get(),
                       lw, lh, enhancer->fg_mv_raw.srv.Get(), nullptr, nullptr, sp);

    sp.src_size[0] = float(w); sp.src_size[1] = float(h);
    sp.src_size[2] = 1.f / float(w); sp.src_size[3] = 1.f / float(h);
    sp.dst_size[0] = float(w); sp.dst_size[1] = float(h);
    sp.dst_size[2] = 1.f / float(w); sp.dst_size[3] = 1.f / float(h);
    enhancer->run_pass(enhancer->ps_fg_warp.Get(), enhancer->fg_output.rtv.Get(),
                       w, h, prev_tex.srv.Get(), curr_tex.srv.Get(), enhancer->fg_mv_smooth.srv.Get(), sp);

    if (out_status) out_status->active_fg = 1;
    return enhancer->fg_output.tex.Get();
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
        if (!state->enhancer || !state->enhancer->shaders_ready) return nullptr;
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
    if (td.Width < 8 || td.Height < 8 || td.ArraySize != 1 || td.MipLevels != 1) return nullptr;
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

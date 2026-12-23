// Windows D3D11 real-time video enhancement engine (NVIDIA VSR / RTX TrueHDR,
// Intel VPE VSR, AMD FSR 1.0 EASU+RCAS, CAS sharpening, Perceptual ITM AutoHDR,
// and GPU optical-flow motion-compensated frame interpolation). MIT OR Apache-2.0.
#pragma once
#include <d3d11.h>
#include <cstdint>

struct EclipseEnhanceParams {
    uint32_t sr_method;        // 0=off, 1=auto, 2=nv_vsr, 3=intel_vsr, 4=fsr1, 5=cas
    uint32_t sr_vsr_quality;   // 1..4
    float sr_sharpness;        // 0.0..1.0
    uint32_t auto_hdr_method;  // 0=off, 1=auto, 2=nv_truehdr, 3=itm
    float auto_hdr_peak_nits;  // 250..2000
    float auto_hdr_saturation; // 0.8..1.4
    uint32_t fg_quality;       // 0=off, 1=fast, 2=balanced, 3=quality
    float fg_blend;            // 0.0 = current frame, 0.05..0.95 = interpolated phase
};

struct EclipseEnhanceStatus {
    uint32_t vendor_id;       // 0x10DE NVIDIA, 0x1002 AMD, 0x8086 Intel
    uint32_t active_sr;       // 0=off, 1=nv_vsr, 2=intel_vsr, 3=fsr1, 4=cas
    uint32_t active_auto_hdr; // 0=off, 1=nv_truehdr, 2=itm
    uint32_t active_fg;       // 0=off, 1=gpu_optical_flow
};

struct EclipseEnhancer;

EclipseEnhancer* eclipse_enhancer_create(ID3D11Device* device, ID3D11DeviceContext* context);
void eclipse_enhancer_destroy(EclipseEnhancer* enhancer);

// Processes `source` (RGBA8/BGRA8/FP16 SRV texture) into an enhanced GPU texture
// of size `(dst_w, dst_h)` with optional Super Resolution and/or Auto HDR (linear
// scRGB FP16 when `output_hdr` is true, or RGBA8/FP16 matching source).
// Returns the processed texture (owned by `enhancer`, valid until next call),
// or nullptr if no pass was needed (caller uses original `source`).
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
    EclipseEnhanceStatus* out_status);

// Records a newly arrived source frame (after SR/AutoHDR or raw RGB) into the
// 2-slot GPU history ring for optical-flow frame interpolation.
void eclipse_enhancer_push_fg_frame(
    EclipseEnhancer* enhancer,
    ID3D11Texture2D* frame,
    unsigned w,
    unsigned h,
    DXGI_FORMAT format);

// Synthesizes a motion-compensated intermediate frame at `alpha` (e.g. 0.5)
// between the two most recent pushed frames. Returns nullptr if fewer than 2
// frames have been pushed or GPU resources could not be allocated.
ID3D11Texture2D* eclipse_enhancer_interpolate(
    EclipseEnhancer* enhancer,
    uint32_t quality,
    float alpha,
    EclipseEnhanceStatus* out_status);

// Queries PCI vendor ID of `device` (0x10DE / 0x1002 / 0x8086 / 0).
uint32_t eclipse_enhancer_vendor_id(ID3D11Device* device);

extern "C" {
// Queries PCI vendor ID of primary DXGI adapter (0x10DE / 0x1002 / 0x8086 / 0).
uint32_t eclipse_primary_gpu_vendor_id();
// Host-side standalone GPU optical-flow frame generator on a capture D3D11 device.
void* eclipse_host_fg_open(void* device);
void eclipse_host_fg_close(void* fg);
// Pushes `texture` into history and, when at least 2 frames exist, returns a
// freshly allocated AddRef'd ID3D11Texture2D* at phase `alpha` (e.g. 0.5).
void* eclipse_host_fg_step(void* fg, void* texture, uint32_t quality, float alpha);
}

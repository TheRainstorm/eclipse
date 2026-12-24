// Windows D3D11 real-time video enhancement engine:
// - Native D3D11 HLSL ArtCNN-C4F16 Neural Super Resolution (zero ORT DLL)
// - Dynamic ONNX Runtime AI Super Resolution & RIFE Frame Interpolation
// - NVIDIA RTX VSR / TrueHDR & Intel VPE VSR
// - AMD FSR 1.0 (EASU+RCAS), CAS sharpening, Perceptual ITM AutoHDR
// - 3-Level Coarse-to-Fine Pyramid GPU Optical-Flow with monotonic frame pacing
// MIT OR Apache-2.0.
#pragma once
#include <d3d11.h>
#include <cstddef>
#include <cstdint>

struct EclipseEnhanceParams {
    uint32_t sr_method;        // 0=off, 1=auto, 2=nv_vsr, 3=intel_vsr, 4=fsr1, 5=cas, 6=artcnn_hlsl, 7=onnx_sr
    uint32_t sr_vsr_quality;   // 1..4
    float sr_sharpness;        // 0.0..1.0
    uint32_t auto_hdr_method;  // 0=off, 1=auto, 2=nv_truehdr, 3=itm
    float auto_hdr_peak_nits;  // 250..2000
    float auto_hdr_saturation; // 0.8..1.4
    uint32_t fg_quality;       // 0=off, 1=fast, 2=balanced, 3=quality
    float fg_blend;            // 0.0 = prev (F_{N-1}), 0.05..0.95 = interp (F_{N-0.5}), 1.0 = curr (F_N)
};

struct EclipseEnhanceStatus {
    uint32_t vendor_id;       // 0x10DE NVIDIA, 0x1002 AMD, 0x8086 Intel
    uint32_t active_sr;       // 0=off, 1=nv_vsr, 2=intel_vsr, 3=fsr1, 4=cas, 5=artcnn_hlsl, 6=onnx_sr
    uint32_t active_auto_hdr; // 0=off, 1=nv_truehdr, 2=itm
    uint32_t active_fg;       // 0=off, 1=pyramid_optical_flow, 2=rife_onnx
};

struct EclipseEnhancer;

EclipseEnhancer* eclipse_enhancer_create(ID3D11Device* device, ID3D11DeviceContext* context);
void eclipse_enhancer_destroy(EclipseEnhancer* enhancer);

// Processes `source` (RGBA8/BGRA8/FP16 SRV texture) into an enhanced GPU texture
// of size `(dst_w, dst_h)` with optional Super Resolution and/or Auto HDR (linear
// scRGB FP16 when `output_hdr` is true, or RGBA8/BGRA8/FP16 matching source).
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
// 2-slot GPU history ring and builds its 3-level luma pyramid.
void eclipse_enhancer_push_fg_frame(
    EclipseEnhancer* enhancer,
    ID3D11Texture2D* frame,
    unsigned w,
    unsigned h,
    DXGI_FORMAT format);

// Monotonic frame-generation presentation selector:
// - blend <= 0.05: returns prev (F_{N-1}) when >=2 frames exist, preventing temporal reversal flicker.
// - 0.05 < blend < 0.95: returns cached RIFE ONNX or 3-level pyramid optical-flow intermediate frame.
// - blend >= 0.95: returns curr (F_N) for zero-lag static desktop settling.
ID3D11Texture2D* eclipse_enhancer_fg_select(
    EclipseEnhancer* enhancer,
    uint32_t quality,
    float blend,
    EclipseEnhanceStatus* out_status);

// Synthesizes a motion-compensated intermediate frame at `alpha` (e.g. 0.5).
ID3D11Texture2D* eclipse_enhancer_interpolate(
    EclipseEnhancer* enhancer,
    uint32_t quality,
    float alpha,
    EclipseEnhanceStatus* out_status);

// Queries PCI vendor ID of `device` (0x10DE / 0x1002 / 0x8086 / 0).
uint32_t eclipse_enhancer_vendor_id(ID3D11Device* device);

// Returns true when an async AI worker frame, non-blocking readback, or hot-reloaded
// AI asset config is ready to be harvested so cached presentation frames should refresh.
bool eclipse_enhancer_has_pending_update(EclipseEnhancer* enhancer);

extern "C" {
// Queries PCI vendor ID of primary DXGI adapter (0x10DE / 0x1002 / 0x8086 / 0).
uint32_t eclipse_primary_gpu_vendor_id();

// Configures process-wide AI runtime/model paths under `<app_dir>/ai/` (hot-reloaded by all enhancers).
void eclipse_ai_configure(
    const char* runtime_path,
    const char* sr_model_path,
    const char* vfi_model_path,
    const char* cache_dir);

// Uploads packed ArtCNN_C4F16_DN weights (12,340 floats = 3,085 float4s) for zero-DLL D3D11 HLSL SR.
// Passing nullptr or count == 0 clears the weights.
void eclipse_ai_set_artcnn_weights(const float* weights, size_t float_count);

// Host-side standalone GPU frame generator on a capture D3D11 device.
void* eclipse_host_fg_open(void* device);
void eclipse_host_fg_close(void* fg);
void* eclipse_host_fg_step(void* fg, void* texture, uint32_t quality, float alpha);
}

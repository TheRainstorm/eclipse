// Dynamic ONNX Runtime AI inference backend for Super Resolution (1-ch Y-Luma
// & 3-ch RGB, dynamic & overlapped fixed-tile) and AI Frame Interpolation (RIFE).
// Loads onnxruntime.dll / libonnxruntime.so dynamically from <app_dir>/ai/runtimes/.
// MIT OR Apache-2.0.
#pragma once
#include <cstddef>
#include <cstdint>
#include <vector>

struct EclipseOrtSr;
struct EclipseOrtVfi;

// Creates a Super Resolution session using the dynamically loaded ORT library at
// `runtime_path` and ONNX model at `model_path`. `cache_dir` is optional (used
// for TensorRT/OpenVINO compiled engine cache). Returns nullptr on failure.
EclipseOrtSr* eclipse_ort_sr_create(
    const char* runtime_path,
    const char* model_path,
    const char* cache_dir,
    uint32_t gpu_vendor_id);

void eclipse_ort_sr_destroy(EclipseOrtSr* sr);

// Returns a short string identifying the active Execution Provider (e.g. "DirectML", "CUDA", "CPU").
const char* eclipse_ort_sr_ep_name(const EclipseOrtSr* sr);

// Upscales a BGRA8 frame (`src_w x src_h`) into `out_bgra` (tightly packed `out_w * 4` bytes/row).
// Returns true on success.
bool eclipse_ort_sr_run_bgra(
    EclipseOrtSr* sr,
    const uint8_t* src_bgra,
    uint32_t src_stride,
    uint32_t src_w,
    uint32_t src_h,
    std::vector<uint8_t>& out_bgra,
    uint32_t* out_w,
    uint32_t* out_h);

// Creates a Frame Interpolation session (e.g. RIFE v4.25-lite ONNX).
EclipseOrtVfi* eclipse_ort_vfi_create(
    const char* runtime_path,
    const char* model_path,
    const char* cache_dir,
    uint32_t gpu_vendor_id);

void eclipse_ort_vfi_destroy(EclipseOrtVfi* vfi);

const char* eclipse_ort_vfi_ep_name(const EclipseOrtVfi* vfi);

// Interpolates between `prev_bgra` and `curr_bgra` (`w x h`) at `alpha` (typically 0.5).
bool eclipse_ort_vfi_run_bgra(
    EclipseOrtVfi* vfi,
    const uint8_t* prev_bgra,
    uint32_t prev_stride,
    const uint8_t* curr_bgra,
    uint32_t curr_stride,
    uint32_t w,
    uint32_t h,
    float alpha,
    std::vector<uint8_t>& out_bgra);

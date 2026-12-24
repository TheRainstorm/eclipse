// Dynamic ONNX Runtime AI inference backend (zero link-time dependency).
// Supports DirectML (Windows Intel/AMD/NVIDIA), TensorRT/CUDA (NVIDIA), and CPU.
// MIT OR Apache-2.0.
#include "ort_enhance.h"

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#if defined(__MINGW32__) && !defined(_stdcall)
#define _stdcall __stdcall
#endif
#if defined(__MINGW32__) && !defined(_Frees_ptr_opt_)
#define _Frees_ptr_opt_
#endif
#else
#include <dlfcn.h>
#endif

#define ORT_API_MANUAL_INIT
#include "onnxruntime_c_api.h"

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <memory>
#ifndef _WIN32
#include <mutex>
#endif
#include <string>
#include <vector>

namespace {

#ifdef _WIN32
struct SimpleMutex {
    SRWLOCK lock = SRWLOCK_INIT;
};
struct SimpleLock {
    SimpleMutex& m;
    explicit SimpleLock(SimpleMutex& mu) : m(mu) { AcquireSRWLockExclusive(&m.lock); }
    ~SimpleLock() { ReleaseSRWLockExclusive(&m.lock); }
};
#else
using SimpleMutex = std::mutex;
using SimpleLock = std::lock_guard<std::mutex>;
#endif

constexpr uint32_t kVendorNvidia = 0x10DE;

#ifdef _WIN32
std::wstring utf8_to_wide(const char* s) {
    if (!s || !*s) return {};
    int len = MultiByteToWideChar(CP_UTF8, 0, s, -1, nullptr, 0);
    if (len <= 0) return {};
    std::wstring out(static_cast<size_t>(len - 1), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, s, -1, out.data(), len);
    return out;
}
#endif

using AppendDmlFn = OrtStatus*(ORT_API_CALL*)(OrtSessionOptions* options, int device_id);
using AppendCudaFn = OrtStatus*(ORT_API_CALL*)(OrtSessionOptions* options, int device_id);
using AppendTrtFn = OrtStatus*(ORT_API_CALL*)(OrtSessionOptions* options, int device_id);

struct OrtLib {
    const OrtApi* api = nullptr;
    OrtEnv* env = nullptr;
    AppendDmlFn append_dml = nullptr;
    AppendCudaFn append_cuda = nullptr;
    AppendTrtFn append_trt = nullptr;
    std::string loaded_path;
#ifdef _WIN32
    HMODULE handle = nullptr;
#else
    void* handle = nullptr;
#endif

    void unload() {
        if (env && api) {
            api->ReleaseEnv(env);
            env = nullptr;
        }
        api = nullptr;
        append_dml = nullptr;
        append_cuda = nullptr;
        append_trt = nullptr;
        if (handle) {
#ifdef _WIN32
            FreeLibrary(handle);
#else
            dlclose(handle);
#endif
            handle = nullptr;
        }
        loaded_path.clear();
    }

    bool ensure_loaded(const char* runtime_path) {
        if (!runtime_path || !*runtime_path) return false;
        if (api && env && loaded_path == runtime_path) return true;
        unload();
#ifdef _WIN32
        std::wstring wpath = utf8_to_wide(runtime_path);
        if (wpath.empty()) return false;
        handle = LoadLibraryExW(wpath.c_str(), nullptr, LOAD_WITH_ALTERED_SEARCH_PATH);
        if (!handle) {
            handle = LoadLibraryW(wpath.c_str());
        }
        if (!handle) return false;
        auto get_base = reinterpret_cast<const OrtApiBase*(ORT_API_CALL*)()>(
            reinterpret_cast<void*>(GetProcAddress(handle, "OrtGetApiBase")));
        append_dml = reinterpret_cast<AppendDmlFn>(
            reinterpret_cast<void*>(GetProcAddress(handle, "OrtSessionOptionsAppendExecutionProvider_DML")));
        append_cuda = reinterpret_cast<AppendCudaFn>(
            reinterpret_cast<void*>(GetProcAddress(handle, "OrtSessionOptionsAppendExecutionProvider_CUDA")));
        append_trt = reinterpret_cast<AppendTrtFn>(
            reinterpret_cast<void*>(GetProcAddress(handle, "OrtSessionOptionsAppendExecutionProvider_Tensorrt")));
#else
        handle = dlopen(runtime_path, RTLD_LAZY | RTLD_LOCAL);
        if (!handle) return false;
        auto get_base = reinterpret_cast<const OrtApiBase*(*)()>(
            dlsym(handle, "OrtGetApiBase"));
        append_cuda = reinterpret_cast<AppendCudaFn>(
            dlsym(handle, "OrtSessionOptionsAppendExecutionProvider_CUDA"));
        append_trt = reinterpret_cast<AppendTrtFn>(
            dlsym(handle, "OrtSessionOptionsAppendExecutionProvider_Tensorrt"));
#endif
        if (!get_base) {
            unload();
            return false;
        }
        const OrtApiBase* base = get_base();
        if (!base || !base->GetApi) {
            unload();
            return false;
        }
        for (uint32_t ver : {20u, 19u, 18u, 17u}) {
            api = base->GetApi(ver);
            if (api) break;
        }
        if (!api) {
            unload();
            return false;
        }
        OrtStatus* st = api->CreateEnv(ORT_LOGGING_LEVEL_ERROR, "eclipse-ai", &env);
        if (st) {
            api->ReleaseStatus(st);
            unload();
            return false;
        }
        loaded_path = runtime_path;
        return true;
    }
};

SimpleMutex g_ort_mutex;
OrtLib g_ort_lib;

bool check_status(const OrtApi* api, OrtStatus* st, const char* context = nullptr) {
    if (!st) return true;
    if (context && api->GetErrorMessage) {
        const char* msg = api->GetErrorMessage(st);
        if (msg && *msg) {
            std::fprintf(stderr, "eclipse-ort %s: %s\n", context, msg);
        }
    }
    api->ReleaseStatus(st);
    return false;
}

uint16_t float32_to_float16(float value) {
    uint32_t bits = 0;
    std::memcpy(&bits, &value, sizeof(bits));
    uint32_t sign = (bits >> 16) & 0x8000u;
    int32_t exp = static_cast<int32_t>((bits >> 23) & 0xFFu) - 127 + 15;
    uint32_t mant = bits & 0x007FFFFFu;
    if (exp <= 0) {
        if (exp < -10) return static_cast<uint16_t>(sign);
        mant |= 0x00800000u;
        return static_cast<uint16_t>(sign | (mant >> (14 - exp)));
    }
    if (exp >= 31) {
        return static_cast<uint16_t>(sign | 0x7C00u);
    }
    return static_cast<uint16_t>(sign | (static_cast<uint32_t>(exp) << 10) | (mant >> 13));
}

float float16_to_float32(uint16_t h) {
    uint32_t sign = static_cast<uint32_t>(h & 0x8000u) << 16;
    uint32_t exp = (h >> 10) & 0x1Fu;
    uint32_t mant = h & 0x03FFu;
    uint32_t bits = 0;
    if (exp == 0) {
        if (mant == 0) {
            bits = sign;
        } else {
            exp = 1;
            while ((mant & 0x0400u) == 0) {
                mant <<= 1;
                exp--;
            }
            mant &= 0x03FFu;
            bits = sign | ((exp + (127 - 15)) << 23) | (mant << 13);
        }
    } else if (exp == 31) {
        bits = sign | 0x7F800000u | (mant << 13);
    } else {
        bits = sign | ((exp + (127 - 15)) << 23) | (mant << 13);
    }
    float out = 0.f;
    std::memcpy(&out, &bits, sizeof(out));
    return out;
}

inline uint8_t clamp_u8(float v) {
    if (v <= 0.f) return 0;
    if (v >= 255.f) return 255;
    return static_cast<uint8_t>(v + 0.5f);
}

OrtSession* create_session_with_best_ep(
    OrtLib& lib,
    const char* model_path,
    const char* cache_dir,
    uint32_t vendor_id,
    std::string& out_ep_name) {
    const OrtApi* api = lib.api;
    OrtSessionOptions* opts = nullptr;
    if (!check_status(api, api->CreateSessionOptions(&opts))) return nullptr;
    (void)check_status(api, api->SetIntraOpNumThreads(opts, 4));
    (void)check_status(api, api->SetSessionGraphOptimizationLevel(opts, ORT_ENABLE_ALL));

    bool ep_attached = false;
    out_ep_name = "CPU";

    // On NVIDIA, try TensorRT (with FP16 & engine cache) / CUDA if present in runtime DLL.
    if (vendor_id == kVendorNvidia && !ep_attached && lib.append_trt) {
        OrtTensorRTProviderOptionsV2* trt_opts = nullptr;
        if (api->CreateTensorRTProviderOptions &&
            check_status(api, api->CreateTensorRTProviderOptions(&trt_opts))) {
            const char* keys[3] = {"trt_fp16_enable", "trt_engine_cache_enable", "trt_engine_cache_path"};
            const char* vals[3] = {"1", (cache_dir && *cache_dir) ? "1" : "0", (cache_dir && *cache_dir) ? cache_dir : ""};
            (void)check_status(api, api->UpdateTensorRTProviderOptions(trt_opts, keys, vals, (cache_dir && *cache_dir) ? 3 : 1));
            if (check_status(api, api->SessionOptionsAppendExecutionProvider_TensorRT_V2(opts, trt_opts))) {
                ep_attached = true;
                out_ep_name = "TensorRT";
            }
            api->ReleaseTensorRTProviderOptions(trt_opts);
        } else if (check_status(api, lib.append_trt(opts, 0))) {
            ep_attached = true;
            out_ep_name = "TensorRT";
        }
    }
    if (vendor_id == kVendorNvidia && !ep_attached && lib.append_cuda) {
        if (check_status(api, lib.append_cuda(opts, 0))) {
            ep_attached = true;
            out_ep_name = "CUDA";
        }
    }
    // Windows universal GPU acceleration: DirectML (Intel UHD / Arc / AMD / NVIDIA).
    // DirectML strictly requires ORT_SEQUENTIAL + DisableMemPattern().
    if (!ep_attached && lib.append_dml) {
        (void)check_status(api, api->SetSessionExecutionMode(opts, ORT_SEQUENTIAL));
        (void)check_status(api, api->DisableMemPattern(opts));
        if (check_status(api, lib.append_dml(opts, 0), "append DirectML")) {
            ep_attached = true;
            out_ep_name = "DirectML";
        }
    }

    // Real-time video SR / VFI is never usable on CPU fallback (takes 5-60s/frame).
    // Require a hardware GPU execution provider so we stay on pure-GPU HLSL shaders
    // instead of stalling inference on CPU.
    if (!ep_attached) {
        std::fprintf(stderr, "eclipse-ort: no GPU execution provider available for %s, skipping CPU fallback\n", model_path);
        api->ReleaseSessionOptions(opts);
        return nullptr;
    }

    OrtSession* session = nullptr;
#ifdef _WIN32
    std::wstring wmodel = utf8_to_wide(model_path);
    OrtStatus* st = api->CreateSession(lib.env, wmodel.c_str(), opts, &session);
#else
    OrtStatus* st = api->CreateSession(lib.env, model_path, opts, &session);
#endif
    api->ReleaseSessionOptions(opts);
    if (!check_status(api, st, "CreateSession")) {
        return nullptr;
    }
    std::fprintf(stderr, "eclipse-ort: loaded %s via %s\n", model_path, out_ep_name.c_str());
    return session;
}

} // namespace

struct EclipseOrtSr {
    const OrtApi* api = nullptr;
    OrtSession* session = nullptr;
    OrtMemoryInfo* mem_info = nullptr;
    std::string ep_name;
    std::string input_name;
    std::string output_name;
    int64_t in_channels = 3; // 1 (Y luma) or 3 (RGB)
    int64_t fixed_h = 0;
    int64_t fixed_w = 0;
    ONNXTensorElementDataType in_dtype = ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT;

    // Reusable scratch buffers to minimize per-frame allocations.
    std::vector<float> in_f32;
    std::vector<uint16_t> in_f16;

    ~EclipseOrtSr() {
        if (mem_info && api) api->ReleaseMemoryInfo(mem_info);
        if (session && api) api->ReleaseSession(session);
    }

    bool run_tensor(
        const float* nchw_f32,
        int64_t h,
        int64_t w,
        std::vector<float>& out_nchw,
        int64_t& out_c,
        int64_t& out_h,
        int64_t& out_w) {
        const int64_t dims[4] = {1, in_channels, h, w};
        const size_t elem_count = static_cast<size_t>(in_channels * h * w);
        OrtValue* input_tensor = nullptr;
        OrtStatus* st = nullptr;
        if (in_dtype == ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT16) {
            in_f16.resize(elem_count);
            for (size_t i = 0; i < elem_count; i++) {
                in_f16[i] = float32_to_float16(nchw_f32[i]);
            }
            st = api->CreateTensorWithDataAsOrtValue(
                mem_info, in_f16.data(), elem_count * sizeof(uint16_t),
                dims, 4, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT16, &input_tensor);
        } else {
            st = api->CreateTensorWithDataAsOrtValue(
                mem_info, const_cast<float*>(nchw_f32), elem_count * sizeof(float),
                dims, 4, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &input_tensor);
        }
        if (!check_status(api, st) || !input_tensor) return false;

        const char* in_names[1] = {input_name.c_str()};
        const char* out_names[1] = {output_name.c_str()};
        OrtValue* out_tensor = nullptr;
        st = api->Run(session, nullptr, in_names, &input_tensor, 1, out_names, 1, &out_tensor);
        api->ReleaseValue(input_tensor);
        if (!check_status(api, st) || !out_tensor) return false;

        OrtTensorTypeAndShapeInfo* info = nullptr;
        bool ok = false;
        if (check_status(api, api->GetTensorTypeAndShape(out_tensor, &info)) && info) {
            size_t ndims = 0;
            ONNXTensorElementDataType odtype = ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT;
            (void)check_status(api, api->GetDimensionsCount(info, &ndims));
            (void)check_status(api, api->GetTensorElementType(info, &odtype));
            if (ndims == 4) {
                int64_t odims[4] = {};
                if (check_status(api, api->GetDimensions(info, odims, 4)) &&
                    odims[1] > 0 && odims[2] > 0 && odims[3] > 0) {
                    out_c = odims[1];
                    out_h = odims[2];
                    out_w = odims[3];
                    const size_t ocount = static_cast<size_t>(out_c * out_h * out_w);
                    out_nchw.resize(ocount);
                    void* raw = nullptr;
                    if (check_status(api, api->GetTensorMutableData(out_tensor, &raw)) && raw) {
                        if (odtype == ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT) {
                            std::memcpy(out_nchw.data(), raw, ocount * sizeof(float));
                            ok = true;
                        } else if (odtype == ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT16) {
                            const auto* src16 = static_cast<const uint16_t*>(raw);
                            for (size_t i = 0; i < ocount; i++) {
                                out_nchw[i] = float16_to_float32(src16[i]);
                            }
                            ok = true;
                        }
                    }
                }
            }
            api->ReleaseTensorTypeAndShapeInfo(info);
        }
        api->ReleaseValue(out_tensor);
        return ok;
    }
};

EclipseOrtSr* eclipse_ort_sr_create(
    const char* runtime_path,
    const char* model_path,
    const char* cache_dir,
    uint32_t gpu_vendor_id) {
    if (!runtime_path || !model_path || !*runtime_path || !*model_path) return nullptr;
    SimpleLock lock(g_ort_mutex);
    if (!g_ort_lib.ensure_loaded(runtime_path)) return nullptr;

    std::string ep_name;
    OrtSession* session = create_session_with_best_ep(g_ort_lib, model_path, cache_dir, gpu_vendor_id, ep_name);
    if (!session) return nullptr;

    const OrtApi* api = g_ort_lib.api;
    auto sr = std::unique_ptr<EclipseOrtSr>(new EclipseOrtSr());
    sr->api = api;
    sr->session = session;
    sr->ep_name = std::move(ep_name);

    if (!check_status(api, api->CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &sr->mem_info))) {
        return nullptr;
    }

    OrtAllocator* alloc = nullptr;
    if (!check_status(api, api->GetAllocatorWithDefaultOptions(&alloc)) || !alloc) return nullptr;

    char* in_name = nullptr;
    char* out_name = nullptr;
    if (!check_status(api, api->SessionGetInputName(session, 0, alloc, &in_name)) || !in_name) return nullptr;
    sr->input_name = in_name;
    (void)check_status(api, api->AllocatorFree(alloc, in_name));

    if (!check_status(api, api->SessionGetOutputName(session, 0, alloc, &out_name)) || !out_name) return nullptr;
    sr->output_name = out_name;
    (void)check_status(api, api->AllocatorFree(alloc, out_name));

    OrtTypeInfo* tinfo = nullptr;
    if (check_status(api, api->SessionGetInputTypeInfo(session, 0, &tinfo)) && tinfo) {
        const OrtTensorTypeAndShapeInfo* sinfo = nullptr;
        if (check_status(api, api->CastTypeInfoToTensorInfo(tinfo, &sinfo)) && sinfo) {
            size_t ndims = 0;
            (void)check_status(api, api->GetTensorElementType(sinfo, &sr->in_dtype));
            if (check_status(api, api->GetDimensionsCount(sinfo, &ndims)) && ndims == 4) {
                int64_t dims[4] = {};
                if (check_status(api, api->GetDimensions(sinfo, dims, 4))) {
                    if (dims[1] == 1 || dims[1] == 3) sr->in_channels = dims[1];
                    if (dims[2] > 0) sr->fixed_h = dims[2];
                    if (dims[3] > 0) sr->fixed_w = dims[3];
                }
            }
        }
        api->ReleaseTypeInfo(tinfo);
    }

    return sr.release();
}

void eclipse_ort_sr_destroy(EclipseOrtSr* sr) {
    delete sr;
}

const char* eclipse_ort_sr_ep_name(const EclipseOrtSr* sr) {
    return sr ? sr->ep_name.c_str() : "";
}

bool eclipse_ort_sr_run_bgra(
    EclipseOrtSr* sr,
    const uint8_t* src_bgra,
    uint32_t src_stride,
    uint32_t src_w,
    uint32_t src_h,
    std::vector<uint8_t>& out_bgra,
    uint32_t* out_w,
    uint32_t* out_h) {
    if (!sr || !src_bgra || src_w < 2 || src_h < 2 || !out_w || !out_h) return false;

    auto extract_patch = [&](uint32_t x0, uint32_t y0, uint32_t pw, uint32_t ph, std::vector<float>& dst) {
        const size_t plane = static_cast<size_t>(pw) * ph;
        dst.resize(static_cast<size_t>(sr->in_channels) * plane);
        if (sr->in_channels == 1) {
            for (uint32_t y = 0; y < ph; y++) {
                const uint32_t sy = std::min(y0 + y, src_h - 1);
                const uint8_t* row = src_bgra + static_cast<size_t>(sy) * src_stride;
                float* drow = dst.data() + static_cast<size_t>(y) * pw;
                for (uint32_t x = 0; x < pw; x++) {
                    const uint32_t sx = std::min(x0 + x, src_w - 1);
                    const uint8_t* p = row + sx * 4;
                    drow[x] = (0.0722f * p[0] + 0.7152f * p[1] + 0.2126f * p[2]) * (1.f / 255.f);
                }
            }
        } else {
            float* r_plane = dst.data();
            float* g_plane = dst.data() + plane;
            float* b_plane = dst.data() + plane * 2;
            for (uint32_t y = 0; y < ph; y++) {
                const uint32_t sy = std::min(y0 + y, src_h - 1);
                const uint8_t* row = src_bgra + static_cast<size_t>(sy) * src_stride;
                const size_t off = static_cast<size_t>(y) * pw;
                for (uint32_t x = 0; x < pw; x++) {
                    const uint32_t sx = std::min(x0 + x, src_w - 1);
                    const uint8_t* p = row + sx * 4;
                    b_plane[off + x] = p[0] * (1.f / 255.f);
                    g_plane[off + x] = p[1] * (1.f / 255.f);
                    r_plane[off + x] = p[2] * (1.f / 255.f);
                }
            }
        }
    };

    auto recombine_luma = [&](const float* y_sr, uint32_t ow, uint32_t oh, uint8_t* dst_bgra) {
        for (uint32_t y = 0; y < oh; y++) {
            float fy = (static_cast<float>(y) + 0.5f) * static_cast<float>(src_h) / static_cast<float>(oh) - 0.5f;
            int iy0 = std::clamp(static_cast<int>(std::floor(fy)), 0, static_cast<int>(src_h) - 1);
            int iy1 = std::min(iy0 + 1, static_cast<int>(src_h) - 1);
            float ty = std::clamp(fy - iy0, 0.f, 1.f);
            const uint8_t* r0 = src_bgra + static_cast<size_t>(iy0) * src_stride;
            const uint8_t* r1 = src_bgra + static_cast<size_t>(iy1) * src_stride;
            uint8_t* drow = dst_bgra + static_cast<size_t>(y) * ow * 4;
            const float* yrow = y_sr + static_cast<size_t>(y) * ow;
            for (uint32_t x = 0; x < ow; x++) {
                float fx = (static_cast<float>(x) + 0.5f) * static_cast<float>(src_w) / static_cast<float>(ow) - 0.5f;
                int ix0 = std::clamp(static_cast<int>(std::floor(fx)), 0, static_cast<int>(src_w) - 1);
                int ix1 = std::min(ix0 + 1, static_cast<int>(src_w) - 1);
                float tx = std::clamp(fx - ix0, 0.f, 1.f);
                const uint8_t* p00 = r0 + ix0 * 4;
                const uint8_t* p10 = r0 + ix1 * 4;
                const uint8_t* p01 = r1 + ix0 * 4;
                const uint8_t* p11 = r1 + ix1 * 4;
                auto bilerp = [&](int c) {
                    float top = p00[c] + (p10[c] - p00[c]) * tx;
                    float bot = p01[c] + (p11[c] - p01[c]) * tx;
                    return (top + (bot - top) * ty) * (1.f / 255.f);
                };
                float b = bilerp(0), g = bilerp(1), r = bilerp(2);
                float y_orig = 0.2126f * r + 0.7152f * g + 0.0722f * b;
                float cb = (b - y_orig) * (1.f / 1.8556f);
                float cr = (r - y_orig) * (1.f / 1.5748f);
                float yn = std::clamp(yrow[x], 0.f, 1.f);
                drow[x * 4 + 0] = clamp_u8((yn + 1.8556f * cb) * 255.f);
                drow[x * 4 + 1] = clamp_u8((yn - 0.187324f * cb - 0.468124f * cr) * 255.f);
                drow[x * 4 + 2] = clamp_u8((yn + 1.5748f * cr) * 255.f);
                drow[x * 4 + 3] = 255;
            }
        }
    };

    // Fast path: dynamic spatial dimensions -> single inference call.
    if (sr->fixed_h == 0 && sr->fixed_w == 0) {
        extract_patch(0, 0, src_w, src_h, sr->in_f32);
        std::vector<float> out_nchw;
        int64_t oc = 0, oh = 0, ow = 0;
        if (!sr->run_tensor(sr->in_f32.data(), src_h, src_w, out_nchw, oc, oh, ow)) return false;
        *out_w = static_cast<uint32_t>(ow);
        *out_h = static_cast<uint32_t>(oh);
        out_bgra.resize(static_cast<size_t>(ow) * oh * 4);
        if (oc == 1) {
            recombine_luma(out_nchw.data(), *out_w, *out_h, out_bgra.data());
            return true;
        }
        if (oc >= 3) {
            const size_t plane = static_cast<size_t>(ow) * oh;
            const float* rp = out_nchw.data();
            const float* gp = out_nchw.data() + plane;
            const float* bp = out_nchw.data() + plane * 2;
            for (size_t i = 0; i < plane; i++) {
                out_bgra[i * 4 + 0] = clamp_u8(bp[i] * 255.f);
                out_bgra[i * 4 + 1] = clamp_u8(gp[i] * 255.f);
                out_bgra[i * 4 + 2] = clamp_u8(rp[i] * 255.f);
                out_bgra[i * 4 + 3] = 255;
            }
            return true;
        }
        return false;
    }

    // Fixed-tile path (e.g. 512x512 RealPLKSR x2 / Real-ESRGAN AnimeVideo v3):
    // overlapped tiling with clean interior cropping to avoid tile seams.
    const uint32_t tw = static_cast<uint32_t>(sr->fixed_w > 0 ? sr->fixed_w : src_w);
    const uint32_t th = static_cast<uint32_t>(sr->fixed_h > 0 ? sr->fixed_h : src_h);
    const uint32_t overlap = (tw >= 64 && th >= 64) ? 16u : 0u;
    const uint32_t step_x = std::max(1u, tw - overlap * 2);
    const uint32_t step_y = std::max(1u, th - overlap * 2);

    uint32_t scale = 0;
    uint32_t total_ow = 0, total_oh = 0;
    std::vector<float> tile_out;

    for (uint32_t y0 = 0; y0 < src_h; y0 += step_y) {
        const uint32_t in_y = (y0 + th <= src_h) ? y0 : (src_h > th ? src_h - th : 0);
        for (uint32_t x0 = 0; x0 < src_w; x0 += step_x) {
            const uint32_t in_x = (x0 + tw <= src_w) ? x0 : (src_w > tw ? src_w - tw : 0);
            extract_patch(in_x, in_y, tw, th, sr->in_f32);
            int64_t oc = 0, oh = 0, ow = 0;
            if (!sr->run_tensor(sr->in_f32.data(), th, tw, tile_out, oc, oh, ow)) return false;
            if (scale == 0) {
                scale = static_cast<uint32_t>(std::max<int64_t>(1, ow / tw));
                total_ow = src_w * scale;
                total_oh = src_h * scale;
                out_bgra.assign(static_cast<size_t>(total_ow) * total_oh * 4, 255);
                *out_w = total_ow;
                *out_h = total_oh;
            }
            const uint32_t valid_x0 = (x0 == 0) ? 0 : (x0 + overlap - in_x);
            const uint32_t valid_y0 = (y0 == 0) ? 0 : (y0 + overlap - in_y);
            const uint32_t valid_x1 = std::min(tw, src_w - in_x);
            const uint32_t valid_y1 = std::min(th, src_h - in_y);
            const size_t plane = static_cast<size_t>(ow) * oh;
            for (uint32_t ty = valid_y0 * scale; ty < valid_y1 * scale; ty++) {
                const uint32_t dy = in_y * scale + ty;
                if (dy >= total_oh) break;
                uint8_t* drow = out_bgra.data() + static_cast<size_t>(dy) * total_ow * 4;
                for (uint32_t tx = valid_x0 * scale; tx < valid_x1 * scale; tx++) {
                    const uint32_t dx = in_x * scale + tx;
                    if (dx >= total_ow) break;
                    const size_t idx = static_cast<size_t>(ty) * ow + tx;
                    if (oc >= 3) {
                        drow[dx * 4 + 0] = clamp_u8(tile_out[plane * 2 + idx] * 255.f);
                        drow[dx * 4 + 1] = clamp_u8(tile_out[plane + idx] * 255.f);
                        drow[dx * 4 + 2] = clamp_u8(tile_out[idx] * 255.f);
                        drow[dx * 4 + 3] = 255;
                    } else {
                        uint8_t yv = clamp_u8(tile_out[idx] * 255.f);
                        drow[dx * 4 + 0] = yv;
                        drow[dx * 4 + 1] = yv;
                        drow[dx * 4 + 2] = yv;
                        drow[dx * 4 + 3] = 255;
                    }
                }
            }
            if (x0 + tw >= src_w) break;
        }
        if (y0 + th >= src_h) break;
    }
    return scale > 0;
}

// -----------------------------------------------------------------------------
// RIFE v4.25-lite / ONNX AI Frame Interpolation
// -----------------------------------------------------------------------------
struct EclipseOrtVfi {
    const OrtApi* api = nullptr;
    OrtSession* session = nullptr;
    OrtMemoryInfo* mem_info = nullptr;
    std::string ep_name;
    std::vector<std::string> input_names;
    std::string output_name;
    size_t timestep_rank = 4; // rife_v425lite uses [1, 1, 1, 1]
    std::vector<float> buf0;
    std::vector<float> buf1;

    ~EclipseOrtVfi() {
        if (mem_info && api) api->ReleaseMemoryInfo(mem_info);
        if (session && api) api->ReleaseSession(session);
    }
};

EclipseOrtVfi* eclipse_ort_vfi_create(
    const char* runtime_path,
    const char* model_path,
    const char* cache_dir,
    uint32_t gpu_vendor_id) {
    if (!runtime_path || !model_path || !*runtime_path || !*model_path) return nullptr;
    SimpleLock lock(g_ort_mutex);
    if (!g_ort_lib.ensure_loaded(runtime_path)) return nullptr;

    std::string ep_name;
    OrtSession* session = create_session_with_best_ep(g_ort_lib, model_path, cache_dir, gpu_vendor_id, ep_name);
    if (!session) return nullptr;

    const OrtApi* api = g_ort_lib.api;
    auto vfi = std::unique_ptr<EclipseOrtVfi>(new EclipseOrtVfi());
    vfi->api = api;
    vfi->session = session;
    vfi->ep_name = std::move(ep_name);

    if (!check_status(api, api->CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &vfi->mem_info))) {
        return nullptr;
    }

    OrtAllocator* alloc = nullptr;
    if (!check_status(api, api->GetAllocatorWithDefaultOptions(&alloc)) || !alloc) return nullptr;

    size_t in_count = 0;
    if (!check_status(api, api->SessionGetInputCount(session, &in_count)) || in_count < 2) return nullptr;
    for (size_t i = 0; i < in_count; i++) {
        char* name = nullptr;
        if (!check_status(api, api->SessionGetInputName(session, i, alloc, &name)) || !name) return nullptr;
        vfi->input_names.emplace_back(name);
        (void)check_status(api, api->AllocatorFree(alloc, name));
    }
    if (in_count >= 3) {
        OrtTypeInfo* tinfo = nullptr;
        if (check_status(api, api->SessionGetInputTypeInfo(session, 2, &tinfo)) && tinfo) {
            const OrtTensorTypeAndShapeInfo* sinfo = nullptr;
            if (check_status(api, api->CastTypeInfoToTensorInfo(tinfo, &sinfo)) && sinfo) {
                size_t ndims = 0;
                if (check_status(api, api->GetDimensionsCount(sinfo, &ndims)) && ndims >= 1 && ndims <= 4) {
                    vfi->timestep_rank = ndims;
                }
            }
            api->ReleaseTypeInfo(tinfo);
        }
    }

    char* out_name = nullptr;
    if (!check_status(api, api->SessionGetOutputName(session, 0, alloc, &out_name)) || !out_name) return nullptr;
    vfi->output_name = out_name;
    (void)check_status(api, api->AllocatorFree(alloc, out_name));

    return vfi.release();
}

void eclipse_ort_vfi_destroy(EclipseOrtVfi* vfi) {
    delete vfi;
}

const char* eclipse_ort_vfi_ep_name(const EclipseOrtVfi* vfi) {
    return vfi ? vfi->ep_name.c_str() : "";
}

bool eclipse_ort_vfi_run_bgra(
    EclipseOrtVfi* vfi,
    const uint8_t* prev_bgra,
    uint32_t prev_stride,
    const uint8_t* curr_bgra,
    uint32_t curr_stride,
    uint32_t w,
    uint32_t h,
    float alpha,
    std::vector<uint8_t>& out_bgra) {
    if (!vfi || !prev_bgra || !curr_bgra || w < 8 || h < 8) return false;
    // RIFE requires spatial dims divisible by 32.
    const uint32_t pw = (w + 31u) & ~31u;
    const uint32_t ph = (h + 31u) & ~31u;
    const size_t plane = static_cast<size_t>(pw) * ph;
    vfi->buf0.resize(plane * 3);
    vfi->buf1.resize(plane * 3);

    auto pack_bgra = [&](const uint8_t* src, uint32_t stride, std::vector<float>& dst) {
        float* rp = dst.data();
        float* gp = dst.data() + plane;
        float* bp = dst.data() + plane * 2;
        for (uint32_t y = 0; y < ph; y++) {
            const uint32_t sy = std::min(y, h - 1);
            const uint8_t* row = src + static_cast<size_t>(sy) * stride;
            const size_t off = static_cast<size_t>(y) * pw;
            for (uint32_t x = 0; x < pw; x++) {
                const uint32_t sx = std::min(x, w - 1);
                const uint8_t* p = row + sx * 4;
                bp[off + x] = p[0] * (1.f / 255.f);
                gp[off + x] = p[1] * (1.f / 255.f);
                rp[off + x] = p[2] * (1.f / 255.f);
            }
        }
    };
    pack_bgra(prev_bgra, prev_stride, vfi->buf0);
    pack_bgra(curr_bgra, curr_stride, vfi->buf1);

    const int64_t img_dims[4] = {1, 3, static_cast<int64_t>(ph), static_cast<int64_t>(pw)};
    OrtValue* t0 = nullptr;
    OrtValue* t1 = nullptr;
    OrtValue* t2 = nullptr;
    float ts_val = std::clamp(alpha, 0.05f, 0.95f);
    const int64_t ts_dims[4] = {1, 1, 1, 1};

    if (!check_status(vfi->api, vfi->api->CreateTensorWithDataAsOrtValue(
            vfi->mem_info, vfi->buf0.data(), vfi->buf0.size() * sizeof(float),
            img_dims, 4, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &t0))) {
        return false;
    }
    if (!check_status(vfi->api, vfi->api->CreateTensorWithDataAsOrtValue(
            vfi->mem_info, vfi->buf1.data(), vfi->buf1.size() * sizeof(float),
            img_dims, 4, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &t1))) {
        vfi->api->ReleaseValue(t0);
        return false;
    }

    std::vector<const char*> in_names;
    std::vector<const OrtValue*> in_vals;
    in_names.push_back(vfi->input_names[0].c_str());
    in_names.push_back(vfi->input_names[1].c_str());
    in_vals.push_back(t0);
    in_vals.push_back(t1);

    if (vfi->input_names.size() >= 3) {
        if (check_status(vfi->api, vfi->api->CreateTensorWithDataAsOrtValue(
                vfi->mem_info, &ts_val, sizeof(float),
                ts_dims, vfi->timestep_rank, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &t2))) {
            in_names.push_back(vfi->input_names[2].c_str());
            in_vals.push_back(t2);
        }
    }

    const char* out_names[1] = {vfi->output_name.c_str()};
    OrtValue* out_tensor = nullptr;
    OrtStatus* st = vfi->api->Run(
        vfi->session, nullptr,
        in_names.data(), in_vals.data(), in_vals.size(),
        out_names, 1, &out_tensor);
    vfi->api->ReleaseValue(t0);
    vfi->api->ReleaseValue(t1);
    if (t2) vfi->api->ReleaseValue(t2);
    if (!check_status(vfi->api, st) || !out_tensor) return false;

    bool ok = false;
    void* raw = nullptr;
    if (check_status(vfi->api, vfi->api->GetTensorMutableData(out_tensor, &raw)) && raw) {
        const float* out_f = static_cast<const float*>(raw);
        const float* rp = out_f;
        const float* gp = out_f + plane;
        const float* bp = out_f + plane * 2;
        out_bgra.resize(static_cast<size_t>(w) * h * 4);
        for (uint32_t y = 0; y < h; y++) {
            const size_t soff = static_cast<size_t>(y) * pw;
            uint8_t* drow = out_bgra.data() + static_cast<size_t>(y) * w * 4;
            for (uint32_t x = 0; x < w; x++) {
                drow[x * 4 + 0] = clamp_u8(bp[soff + x] * 255.f);
                drow[x * 4 + 1] = clamp_u8(gp[soff + x] * 255.f);
                drow[x * 4 + 2] = clamp_u8(rp[soff + x] * 255.f);
                drow[x * 4 + 3] = 255;
            }
        }
        ok = true;
    }
    vfi->api->ReleaseValue(out_tensor);
    return ok;
}

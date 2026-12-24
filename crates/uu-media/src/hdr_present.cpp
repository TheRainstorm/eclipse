// DXGI presentation for a single native video window. MIT OR Apache-2.0.
#include "d3d11_hdr_display.h"
#include "d3d11_enhance.h"
#include <d3d11.h>
#include <d3d11_4.h>
#include <d3dcompiler.h>
#include <array>
#include <vector>
#include <cstring>
#include <cstdlib>
#include <cmath>
#include <d3d10.h>
#include <dxgi1_5.h>
#include <wrl/client.h>
#include <cstdio>
#include <stdexcept>
#include <memory>
#include <string>
#include <atomic>
#include <cstddef>
#include <cstdint>
using Microsoft::WRL::ComPtr;
namespace {
// Raw opt-in evidence for an offline profiler, never a display-time contract.
struct RawPresentObservation {
    uint32_t version,struct_size;
    uint64_t serial,chain_id,surface_epoch,chain_address,native_source_id,native_source_ready,qpc_frequency;
    int64_t present_before_qpc,present_after_qpc;
    int32_t present_hresult;
    uint32_t sync_interval,present_flags;
    int32_t last_present_count_hresult;
    uint32_t last_present_count,stats_present_count,stats_present_refresh_count,stats_sync_refresh_count;
    int32_t stats_hresult;
    uint32_t reserved;
    int64_t last_count_query_before_qpc,last_count_query_after_qpc,stats_query_before_qpc,stats_query_after_qpc,stats_sync_qpc_time,stats_sync_gpu_time;
    uint64_t surface_epoch_after_query;
};
static_assert(sizeof(RawPresentObservation)==176,"present observation Rust/C++ size");
static_assert(offsetof(RawPresentObservation,chain_id)==16,"present observation chain offset");
static_assert(offsetof(RawPresentObservation,present_before_qpc)==64,"present observation QPC offset");
static_assert(offsetof(RawPresentObservation,last_count_query_before_qpc)==120,"present observation query offset");
static_assert(offsetof(RawPresentObservation,surface_epoch_after_query)==168,"present observation epoch offset");
std::atomic<uint64_t> next_present_identity{1};
uint64_t present_identity(){auto value=next_present_identity.fetch_add(1,std::memory_order_relaxed);return value?value:next_present_identity.fetch_add(1,std::memory_order_relaxed);}
int64_t present_qpc(){LARGE_INTEGER value{};return QueryPerformanceCounter(&value)?value.QuadPart:0;}
void check(HRESULT hr,const char* operation){if(FAILED(hr))throw std::runtime_error(std::string(operation)+": HRESULT="+std::to_string((unsigned long)hr));}
UINT presentation_queue_limit() {
    // One process-wide policy, frozen when its first presenter is constructed.
    // Experiments must start a new client process, never retune a live chain.
    static const UINT limit=[] {
        const char* value=std::getenv("ECLIPSE_PRESENT_QUEUE_LIMIT");
        if(!value)return UINT(3);
        if(value[0]>='1'&&value[0]<='3'&&value[1]=='\0')return UINT(value[0]-'0');
        throw std::runtime_error("ECLIPSE_PRESENT_QUEUE_LIMIT must be 1, 2, or 3");
    }();
    return limit;
}
bool native_sdr_r8_requested() {
    static const bool enabled=[] {
        const char* value=std::getenv("ECLIPSE_NATIVE_SDR_R8");
        return value&&std::strcmp(value,"1")==0;
    }();
    return enabled;
}
constexpr DXGI_FORMAT scrgb_format=DXGI_FORMAT_R16G16B16A16_FLOAT;
constexpr DXGI_FORMAT sdr_format=DXGI_FORMAT_R8G8B8A8_UNORM;
struct Apartment {
    HRESULT result=CoInitializeEx(nullptr,COINIT_APARTMENTTHREADED);
    Apartment(){if(FAILED(result)&&result!=RPC_E_CHANGED_MODE)check(result,"initialize composition apartment");}
    ~Apartment(){if(SUCCEEDED(result))CoUninitialize();}
};
// Keep the D3D swap chain and the WGL drawable on different HWNDs. A fullscreen
// WGL window can otherwise prevent the native surface from displaying. This child has
// no GL drawable or redirection bitmap and always passes input to its parent.
struct CompositionWindow {
    HWND value=nullptr;
    static LRESULT CALLBACK procedure(HWND window,UINT message,WPARAM w,LPARAM l) {
        if(message==WM_NCCREATE) {
            SetWindowLongPtrW(window,GWLP_USERDATA,(LONG_PTR)((CREATESTRUCTW*)l)->lpCreateParams);
        }else if(message==WM_NCDESTROY) {
            auto owner=(CompositionWindow*)GetWindowLongPtrW(window,GWLP_USERDATA);
            if(owner)owner->value=nullptr;
        }
        if(message==WM_NCHITTEST)return HTTRANSPARENT;
        if(message==WM_MOUSEACTIVATE)return MA_NOACTIVATE;
        return DefWindowProcW(window,message,w,l);
    }
    explicit CompositionWindow(HWND parent) {
        // HTTRANSPARENT only routes through windows on the same UI thread.
        if(!IsWindow(parent)||GetWindowThreadProcessId(parent,nullptr)!=GetCurrentThreadId())
            throw std::runtime_error("native composition requires its parent's UI thread");
        static const ATOM registered=[] {
            WNDCLASSW definition{};
            definition.lpfnWndProc=procedure;
            definition.hInstance=GetModuleHandleW(nullptr);
            definition.lpszClassName=L"EclipseNativeCompositionSurface";
            return RegisterClassW(&definition);
        }();
        if(!registered)throw std::runtime_error("register native composition window");
        value=CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP|WS_EX_NOACTIVATE|WS_EX_TRANSPARENT,
            L"EclipseNativeCompositionSurface",L"",WS_CHILD|WS_CLIPSIBLINGS,
            0,0,1,1,parent,nullptr,GetModuleHandleW(nullptr),this);
        if(!value)throw std::runtime_error("create native composition window");
    }
    CompositionWindow(const CompositionWindow&)=delete;
    CompositionWindow& operator=(const CompositionWindow&)=delete;
    ~CompositionWindow(){if(value)DestroyWindow(value);}
    void resize(unsigned width,unsigned height) {
        if(value&&!SetWindowPos(value,HWND_TOP,0,0,width,height,SWP_NOACTIVATE))
            throw std::runtime_error("resize native composition window");
    }
    void visible(bool show){if(value)ShowWindow(value,show?SW_SHOWNOACTIVATE:SW_HIDE);}
};
struct Presentation {
    const UINT configured_frame_queue_limit=presentation_queue_limit();
    Apartment apartment;
    CompositionWindow content_window;
    HWND window;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    HANDLE frame_ready=nullptr;
    UINT frame_queue_limit=0;
    bool frame_admitted=false;
    ComPtr<ID3D11Query> busy_batch;
    bool busy_batch_pending=false;
    ComPtr<IDXGIFactory2> factory;
    ComPtr<IDXGIFactory1> inventory;
    ComPtr<EclipseOutput6> active_output;
    ComPtr<IDXGISwapChain3> chain;
    ComPtr<ID3D11Texture2D> shared_texture;
    unsigned width=0,height=0;
    DXGI_FORMAT buffer_format=scrgb_format;
    bool hdr=false;
    bool known_sdr_output=false;
    bool allow_tearing=false;
    float white=80;
    HMONITOR monitor=nullptr;
    ULONGLONG queried=0;
    uint64_t chain_id=0,surface_epoch=0,observation_serial=0,observation_frequency=0;
    bool observation_enabled=false,observation_ready=false;
    RawPresentObservation observation{};
    Presentation(HWND hwnd,bool allow_sdr=false):content_window(hwnd),window(hwnd) {
        if(!IsWindow(hwnd))throw std::runtime_error("HDR presentation requires a live native window");
        check(CreateDXGIFactory1(__uuidof(IDXGIFactory1),(void**)inventory.GetAddressOf()),"create HDR inventory");
        ComPtr<IDXGIAdapter1> selected;
        HMONITOR active=MonitorFromWindow(hwnd,MONITOR_DEFAULTTONEAREST);
        // An unavailable adapter or output must not hide another display owner.
        char first_error[128]{};
        auto remember_failure=[&](const char* query,HRESULT result) {
            if(first_error[0])return;
            const HRESULT failure=FAILED(result)?result:E_UNEXPECTED;
            std::snprintf(first_error,sizeof(first_error),": %s HRESULT=0x%08lX",query,(unsigned long)failure);
        };
        for(UINT ai=0;ai<32&&!selected;ai++) {
            ComPtr<IDXGIAdapter1> adapter;
            HRESULT result=inventory->EnumAdapters1(ai,&adapter);
            if(result==DXGI_ERROR_NOT_FOUND)break;
            if(FAILED(result)||!adapter){remember_failure("EnumAdapters1",result);continue;}
            for(UINT oi=0;oi<32;oi++) {
                ComPtr<IDXGIOutput> output;
                result=adapter->EnumOutputs(oi,&output);
                if(result==DXGI_ERROR_NOT_FOUND)break;
                if(FAILED(result)||!output){remember_failure("EnumOutputs",result);continue;}
                DXGI_OUTPUT_DESC desc{};
                result=output->GetDesc(&desc);
                if(FAILED(result)){remember_failure("GetDesc",result);continue;}
                if(desc.AttachedToDesktop&&desc.Monitor==active){selected=adapter;break;}
            }
        }
        if(!selected)throw std::runtime_error(std::string("no adapter owns the window's output")+first_error);
        D3D_FEATURE_LEVEL level=D3D_FEATURE_LEVEL_11_0;
        check(D3D11CreateDevice(selected.Get(),D3D_DRIVER_TYPE_UNKNOWN,nullptr,D3D11_CREATE_DEVICE_BGRA_SUPPORT,&level,1,D3D11_SDK_VERSION,&device,nullptr,&context),"create HDR presentation device");
        ComPtr<ID3D10Multithread> threading;check(context.As(&threading),"query HDR presentation threading");threading->SetMultithreadProtected(TRUE);
        check(selected->GetParent(__uuidof(IDXGIFactory2),(void**)factory.GetAddressOf()),"get HDR composition factory");
        ComPtr<IDXGIFactory5> modern;
        BOOL supported=FALSE;
        if(SUCCEEDED(factory.As(&modern)) && SUCCEEDED(modern->CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING,&supported,sizeof(supported))))allow_tearing=supported!=FALSE;
        refresh(true);
        if(!hdr&&!allow_sdr)throw std::runtime_error("the current display output has HDR disabled");
        // This child owns no WGL drawable, so it can own a normal HWND flip
        // chain. A composition chain routes even SyncInterval=0 through DWM;
        // the direct chain permits independent presentation/tearing instead.
        check(factory->MakeWindowAssociation(content_window.value,DXGI_MWA_NO_WINDOW_CHANGES|DXGI_MWA_NO_ALT_ENTER),"own native window presentation");
        // The child becomes visible only after GL registration and the first frame.
    }
    ~Presentation(){if(frame_ready)CloseHandle(frame_ready);}
    void refresh(bool force=false) {
        auto now=GetTickCount64();auto active=MonitorFromWindow(window,MONITOR_DEFAULTTONEAREST);
        if(!force&&active==monitor&&now-queried<500)return;
        bool changed=active!=monitor;monitor=active;queried=now;hdr=false;known_sdr_output=false;white=80;
        if(!inventory || !inventory->IsCurrent()) {
            inventory.Reset();active_output.Reset();changed=true;
            if(FAILED(CreateDXGIFactory1(__uuidof(IDXGIFactory1),(void**)inventory.GetAddressOf())))return;
        }
        if(changed&&chain)surface_epoch=present_identity();
        if(changed||!active_output) {
            active_output.Reset();
            for(UINT ai=0;ai<32&&!active_output;ai++) {
                ComPtr<IDXGIAdapter1> adapter;HRESULT result=inventory->EnumAdapters1(ai,&adapter);if(result==DXGI_ERROR_NOT_FOUND)break;if(FAILED(result))continue;
                for(UINT oi=0;oi<32;oi++) {
                    ComPtr<IDXGIOutput> output;result=adapter->EnumOutputs(oi,&output);if(result==DXGI_ERROR_NOT_FOUND)break;if(FAILED(result))continue;
                    ComPtr<EclipseOutput6> advanced;if(FAILED(output->QueryInterface(eclipse_output6_iid,(void**)advanced.GetAddressOf())))continue;
                    EclipseOutputDesc1 desc{};if(SUCCEEDED(advanced->GetDesc1(&desc))&&desc.attached&&desc.monitor==active){active_output=advanced;break;}
                }
            }
        }
        EclipseOutputDesc1 desc{};
        if(active_output && SUCCEEDED(active_output->GetDesc1(&desc))) {
            hdr=desc.color==DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
            known_sdr_output=desc.attached&&desc.monitor==active&&desc.color==DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            white=hdr?eclipse_sdr_white(desc.name):80.f;
        }
    }

    void resize(unsigned w,unsigned h,bool allocate_shared=true,DXGI_FORMAT format=scrgb_format) {
        if(!w||!h||w>16384||h>16384)throw std::runtime_error("invalid HDR window size");
        if(width==w&&height==h&&buffer_format==format)return;
        if(width!=w||height!=h)content_window.resize(w,h);
        // Caller has unregistered the old WGL object before this replacement.
        shared_texture.Reset();
        const bool set_color=!chain||buffer_format!=format;
        if(!chain) {
            DXGI_SWAP_CHAIN_DESC1 desc{};desc.Width=w;desc.Height=h;desc.Format=format;
            desc.SampleDesc.Count=1;desc.BufferUsage=DXGI_USAGE_RENDER_TARGET_OUTPUT;
            // Retain room for the driver allowance, the backbuffer and DWM.
            // SyncInterval=0 can replace queued flips; starving this ring or
            // imposing a one-frame device cap can instead block on composition.
            desc.BufferCount=5;
            desc.SwapEffect=DXGI_SWAP_EFFECT_FLIP_DISCARD;desc.AlphaMode=DXGI_ALPHA_MODE_IGNORE;
            desc.Scaling=DXGI_SCALING_STRETCH;
            desc.Flags=DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT|(allow_tearing?DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING:0);
            ComPtr<IDXGISwapChain1> initial;
            HRESULT created=factory->CreateSwapChainForHwnd(device.Get(),content_window.value,&desc,nullptr,nullptr,&initial);
            if(allow_tearing&&(created==DXGI_ERROR_INVALID_CALL||created==DXGI_ERROR_UNSUPPORTED)) {
                allow_tearing=false;desc.Flags=DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
                created=factory->CreateSwapChainForHwnd(device.Get(),content_window.value,&desc,nullptr,nullptr,&initial);
            }
            check(created,"create window swap chain");
            std::fprintf(stderr,"HDR HWND flip-discard allow_tearing=%s buffers=%u\n",allow_tearing?"true":"false",desc.BufferCount);
            check(initial.As(&chain),"query HDR swap chain");
            frame_ready=chain->GetFrameLatencyWaitableObject();
            if(!frame_ready)throw std::runtime_error("get presentation frame readiness");
            chain_id=present_identity();
        }else check(chain->ResizeBuffers(5,w,h,format,DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT|(allow_tearing?DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING:0)),"resize window swap chain");
        // Publish the allocated format before SetColorSpace1. If the driver
        // rejects the color space, the caller must resize these actual buffers back.
        buffer_format=format;
        if(set_color)check(chain->SetColorSpace1(format==sdr_format?DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709:DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709),"set swap chain color space");
        surface_epoch=present_identity();observation_ready=false;
        D3D11_TEXTURE2D_DESC td{};td.Width=w;td.Height=h;td.MipLevels=1;td.ArraySize=1;td.Format=DXGI_FORMAT_R16G16B16A16_FLOAT;
        td.SampleDesc.Count=1;td.Usage=D3D11_USAGE_DEFAULT;td.BindFlags=D3D11_BIND_RENDER_TARGET|D3D11_BIND_SHADER_RESOURCE;td.MiscFlags=D3D11_RESOURCE_MISC_SHARED;
        if(allocate_shared)check(device->CreateTexture2D(&td,nullptr,&shared_texture),"create HDR GL composition texture");
        width=w;height=h;
    }
    void deactivate() {
        surface_epoch=present_identity();observation_ready=false;
        content_window.visible(false);
        content_visible=false;
    }
    bool present(bool vsync) {
        if(!chain||!shared_texture)throw std::runtime_error("HDR presentation surface is not ready");
        if(!admit_frame(vsync))return false;
        ComPtr<ID3D11Texture2D> backbuffer;check(chain->GetBuffer(0,__uuidof(ID3D11Texture2D),(void**)backbuffer.GetAddressOf()),"get HDR backbuffer");
        context->CopyResource(backbuffer.Get(),shared_texture.Get());
        const HRESULT result=present_chain(0,present_flags(vsync));
        if(result==DXGI_ERROR_WAS_STILL_DRAWING)return false;
        check(result,"present scRGB HDR frame");
        attach();return true;
    }
    void attach() {
        if(!content_visible) {
            content_visible=true;
            content_window.visible(true);
        }
    }
    bool content_visible=false;
    void observe(bool enabled) {
        observation_enabled=enabled;observation_ready=false;
        LARGE_INTEGER frequency{};
        observation_frequency=enabled&&QueryPerformanceFrequency(&frequency)&&frequency.QuadPart>0?uint64_t(frequency.QuadPart):0;
    }
    UINT present_flags(bool vsync) const {
        // These are windowed flip chains, including borderless fullscreen.
        // Interval 0 lets DXGI replace stale queued images at the next refresh;
        // without ALLOW_TEARING the output remains tear-free. Interval 1 plus
        // a one-frame cap can stall inside Present even after ready is signaled
        // and with DO_NOT_WAIT, delaying the shared window/input thread.
        return DXGI_PRESENT_DO_NOT_WAIT|(!vsync&&allow_tearing?DXGI_PRESENT_ALLOW_TEARING:0);
    }
    bool admit_frame(bool /*vsync*/) {
        // The default leaves room for DWM and the driver in the five-buffer chain.
        // Interval 0 replaces pending flips instead of displaying a FIFO of
        // old frames. The opt-in experiment changes only this admission limit.
        // Readiness and busy-batch gates still bound submissions.
        const UINT limit=configured_frame_queue_limit;
        if(frame_queue_limit!=limit) {
            check(chain->SetMaximumFrameLatency(limit),"set presentation frame queue");
            frame_queue_limit=limit;
            // Record the selected policy once, after DXGI actually accepted it.
            static const bool reported=[limit] {
                std::fprintf(stderr,"{\"event\":\"native_present_queue_policy\",\"limit\":%u,\"default_limit\":3,\"scope\":\"process_frozen\"}\n",limit);
                return true;
            }();
            (void)reported;
            // A readiness credit belongs to the old queue policy. In
            // particular, an unsynchronised busy Present cannot create one.
            frame_admitted=false;
        }
        // A failed Present can still have queued Copy/Draw and a consumer
        // signal. Do not queue another batch behind an unfinished retry,
        // including when the latest image, cursor or UI has changed.
        if(busy_batch_pending) {
            BOOL complete=FALSE;
            const HRESULT result=context->GetData(busy_batch.Get(),&complete,sizeof(complete),D3D11_ASYNC_GETDATA_DONOTFLUSH);
            check(result,"query deferred presentation GPU completion");
            if(result!=S_OK||!complete)return false;
            busy_batch_pending=false;
        }
        // Never wait for a refresh on the window/input thread. Retain a consumed
        // admission if a nonblocking Present has to be retried before succeeding.
        if(frame_admitted)return true;
        const DWORD ready=WaitForSingleObject(frame_ready,0);
        if(ready==WAIT_TIMEOUT)return false;
        if(ready!=WAIT_OBJECT_0)throw std::runtime_error("query presentation frame readiness");
        frame_admitted=true;return true;
    }
    void finish_present(HRESULT result) {
        if(result!=DXGI_ERROR_WAS_STILL_DRAWING){frame_admitted=false;return;}
        // Busy retains an existing readiness credit but never creates one.
        // This event only bounds queued GPU work; it is not a display receipt.
        if(!busy_batch) {
            D3D11_QUERY_DESC desc{D3D11_QUERY_EVENT,0};
            check(device->CreateQuery(&desc,&busy_batch),"create deferred presentation GPU query");
        }
        context->End(busy_batch.Get());
        busy_batch_pending=true;
        context->Flush();
    }
    HRESULT present_chain(UINT interval,UINT flags,uint64_t source=0,uint64_t ready=0) {
        if(!observation_enabled){const HRESULT result=chain->Present(interval,flags);finish_present(result);return result;}
        RawPresentObservation raw{};raw.version=1;raw.struct_size=sizeof(raw);
        raw.serial=++observation_serial;raw.chain_id=chain_id;raw.surface_epoch=surface_epoch;
        raw.chain_address=uint64_t(reinterpret_cast<uintptr_t>(chain.Get()));
        raw.native_source_id=source;raw.native_source_ready=ready;raw.qpc_frequency=observation_frequency;
        raw.sync_interval=interval;raw.present_flags=flags;
        raw.present_before_qpc=present_qpc();
        const HRESULT result=chain->Present(interval,flags);
        raw.present_after_qpc=present_qpc();raw.present_hresult=int32_t(result);
        finish_present(result);
        UINT count=0;
        raw.last_count_query_before_qpc=present_qpc();
        raw.last_present_count_hresult=int32_t(chain->GetLastPresentCount(&count));
        raw.last_count_query_after_qpc=present_qpc();raw.last_present_count=count;
        DXGI_FRAME_STATISTICS stats{};
        raw.stats_query_before_qpc=present_qpc();
        const HRESULT statistics=chain->GetFrameStatistics(&stats);
        raw.stats_query_after_qpc=present_qpc();raw.stats_hresult=int32_t(statistics);
        raw.stats_present_count=stats.PresentCount;raw.stats_present_refresh_count=stats.PresentRefreshCount;raw.stats_sync_refresh_count=stats.SyncRefreshCount;
        raw.stats_sync_qpc_time=stats.SyncQPCTime.QuadPart;raw.stats_sync_gpu_time=stats.SyncGPUTime.QuadPart;
        if(statistics==DXGI_ERROR_FRAME_STATISTICS_DISJOINT)surface_epoch=present_identity();
        raw.surface_epoch_after_query=surface_epoch;
        observation=raw;observation_ready=true;
        return result;
    }

};
struct NativePresentation:Presentation {
    ComPtr<ID3D11RenderTargetView> render_target;
    std::array<ComPtr<ID3D11Texture2D>,3> overlays;
    std::array<ComPtr<ID3D11ShaderResourceView>,3> overlay_views;
    ComPtr<ID3D11Device5> modern;
    ComPtr<ID3D11DeviceContext4> commands;
    ComPtr<ID3D11Texture2D> image;
    ComPtr<ID3D11ShaderResourceView> image_view,chroma_view;
    ComPtr<ID3D11Fence> ready,consumed;
    ComPtr<ID3D11VertexShader> vertex;
    ComPtr<ID3D11PixelShader> pixel,sdr_pixel;
    ComPtr<ID3D11Buffer> parameters;
    ComPtr<ID3D11SamplerState> linear,nearest;
    ComPtr<ID3D11RasterizerState> rasterizer;
    std::array<ComPtr<ID3D11Texture2D>,2> cursors;
    std::array<ComPtr<ID3D11ShaderResourceView>,2> cursor_views;
    unsigned cursor_width=0,cursor_height=0;
    uint64_t source_id=0,ready_value=0,return_value=0;
    bool offered=false;uint64_t submitted_return=0;
    HRESULT last_present_result=E_FAIL;
    bool debug_enabled=false;int debug_hdr=-1;float debug_white=0;uint64_t debug_serial=0;
    ComPtr<ID3D11Texture2D> debug_target;std::vector<uint16_t> debug_pixels;
    unsigned debug_width=0,debug_height=0;
    EclipseEnhancer* enhancer=nullptr;
    EclipseEnhanceParams enhance_params{};
    EclipseEnhanceStatus enhance_status{};
    ComPtr<ID3D11Texture2D> enhanced_tex;
    ComPtr<ID3D11ShaderResourceView> enhanced_srv;
    ComPtr<ID3D11Texture2D> nv12_rgb_tex;
    ComPtr<ID3D11RenderTargetView> nv12_rgb_rtv;
    ComPtr<ID3D11ShaderResourceView> nv12_rgb_srv;
    ComPtr<ID3D11PixelShader> nv12_to_rgb_ps;
    unsigned nv12_rgb_w=0,nv12_rgb_h=0;
    uint64_t last_fg_source=0,last_fg_ready=0;
    // Per-source-frame cache for SR + AutoHDR so cursor moves and UI hovers cost 0 ms!
    uint64_t sr_cache_source=0,sr_cache_ready=0;
    unsigned sr_cache_dst_w=0,sr_cache_dst_h=0;
    bool sr_cache_out_hdr=false,sr_cache_src_hdr=false,sr_cache_res_hdr=false,sr_cache_valid=false;
    float sr_cache_white=0.f;
    EclipseEnhanceParams sr_cache_params{};
    EclipseEnhanceStatus sr_cache_status{};
    ID3D11Texture2D* sr_cache_tex=nullptr;
    unsigned image_width=0,image_height=0;
    struct alignas(16) Params {float rect[4]{},output[4]{},flags[4]{},cursor[4]{},levels[4]{},coeff[4]{},planes[4]{},ui_bounds[4]{};} params;
    explicit NativePresentation(HWND hwnd):Presentation(hwnd,true) {
        check(device.As(&modern),"query native presentation fence device");check(context.As(&commands),"query native presentation fence context");
        enhancer=eclipse_enhancer_create(device.Get(),context.Get());
        enhance_status.vendor_id=eclipse_enhancer_vendor_id(device.Get());
        std::fprintf(stderr,"{\"event\":\"native_composition\",\"ui_slots\":3}\n");
        const char shader[]=R"(
Texture2D<float2> chroma:register(t4);
Texture2D<float4> video:register(t0);Texture2D<float4> overlay:register(t1);
Texture2D<float4> cursor_alpha:register(t2);Texture2D<float4> cursor_xor:register(t3);
SamplerState bilinear:register(s0);SamplerState point_sample:register(s1);
cbuffer Params:register(b0){float4 rect;float4 output;float4 flags;float4 cursor;float4 levels;float4 coeff;float4 planes;float4 ui_bounds;}
float4 vs(uint id:SV_VertexID):SV_Position{float2 p=float2((id<<1)&2,id&2);return float4(p.x*2-1,1-p.y*2,0,1);}
float3 gamma_rgb(float3 v){return sign(v)*lerp(abs(v)*12.92,1.055*pow(abs(v),1.0/2.4)-0.055,step(0.0031308,abs(v)));}
float3 linear_rgb(float3 v){return sign(v)*lerp(abs(v)/12.92,pow((abs(v)+0.055)/1.055,2.4),step(0.04045,abs(v)));}
float3 compose(float4 pos){
 float2 uv=(pos.xy-rect.xy)/max(rect.zw,1);float3 base=0;
 if(flags.z>0 && all(uv>=0) && all(uv<1)){
  float3 rgb=video.SampleLevel(bilinear,uv,0).rgb;
  // NV12 is only exported for exact 1:1, pixel-aligned SDR. Preserve LEFT
  // chroma siting and the old RGB8 clamping before cursor and UI blending.
  if(planes.x>0) {
   float2 chroma_uv=clamp(uv+float2(0.5*planes.x,0),planes.xy,1-planes.xy);
   float y=(rgb.r-levels.x)*levels.y;
   float2 cc=(chroma.SampleLevel(bilinear,chroma_uv,0)-levels.z)*levels.w;
   rgb=round(saturate(float3(y+coeff.x*cc.y,y-coeff.y*cc.x-coeff.z*cc.y,y+coeff.w*cc.x))*255)/255;
  }
  if(flags.x>0){
   if(flags.y>0)rgb=gamma_rgb(rgb/output.z);
   else{rgb=max(rgb*80/output.w,0);float peak=max(rgb.r,max(rgb.g,rgb.b));if(peak>0.75)rgb=rgb/peak*(1-0.25*exp(-4*(peak-0.75)));rgb=gamma_rgb(rgb);}
  }
  if(flags.w>0){float2 c=(uv-cursor.xy)/cursor.zw;
   if(all(c>=0)&&all(c<1)){float4 a=cursor_alpha.SampleLevel(point_sample,c,0);rgb=lerp(rgb,a.rgb,a.a);uint3 x=(uint3)round(cursor_xor.SampleLevel(point_sample,c,0).rgb*255);if(any(x!=0))rgb=float3(((uint3)round(saturate(rgb)*255))^x)/255;}
  }
  // Keep video in gamma space until UI blending. The former linear-to-gamma
  // round trip cancelled itself and spent two extra transfer functions per pixel.
  base=rgb;
 }
 float4 ui=0;
 [branch] if(flags.z==0 || planes.z==0 || (all(pos.xy>=ui_bounds.xy) && all(pos.xy<=ui_bounds.zw))){
    float2 screen=pos.xy/output.xy;
    ui=overlay.SampleLevel(bilinear,float2(screen.x,1-screen.y),0);
 }
 // Match egui's gamma-space premultiplied blending, including additive
 // colors with zero alpha. Never unpremultiply gamma channels as linear RGB.
 return ui.rgb+base*(1-ui.a);
}
float4 ps(float4 pos:SV_Position):SV_Target{return float4(linear_rgb(compose(pos))*output.z,1);}
float4 ps_sdr(float4 pos:SV_Position):SV_Target{return float4(compose(pos),1);}
float4 ps_nv12_rgb(float4 pos:SV_Position):SV_Target{
 float2 uv=pos.xy/max(output.xy,1);
 float2 chroma_uv=clamp(uv+float2(0.5*planes.x,0),planes.xy,1-planes.xy);
 float y=(video.SampleLevel(bilinear,uv,0).r-levels.x)*levels.y;
 float2 cc=(chroma.SampleLevel(bilinear,chroma_uv,0)-levels.z)*levels.w;
 float3 rgb=saturate(float3(y+coeff.x*cc.y,y-coeff.y*cc.x-coeff.z*cc.y,y+coeff.w*cc.x));
 return float4(rgb,1);
}
)";
        ComPtr<ID3DBlob> vs,ps,error;
        HRESULT result=D3DCompile(shader,sizeof(shader),nullptr,nullptr,nullptr,"vs","vs_5_0",D3DCOMPILE_OPTIMIZATION_LEVEL3,0,&vs,&error);
        if(FAILED(result)&&error)throw std::runtime_error((const char*)error->GetBufferPointer());check(result,"compile native composition vertex shader");
        error.Reset();result=D3DCompile(shader,sizeof(shader),nullptr,nullptr,nullptr,"ps","ps_5_0",D3DCOMPILE_OPTIMIZATION_LEVEL3,0,&ps,&error);
        if(FAILED(result)&&error)throw std::runtime_error((const char*)error->GetBufferPointer());check(result,"compile native composition pixel shader");
        check(device->CreateVertexShader(vs->GetBufferPointer(),vs->GetBufferSize(),nullptr,&vertex),"create native composition vertex shader");
        check(device->CreatePixelShader(ps->GetBufferPointer(),ps->GetBufferSize(),nullptr,&pixel),"create native composition pixel shader");
        {
            ComPtr<ID3DBlob> n2r;
            if(SUCCEEDED(D3DCompile(shader,sizeof(shader),nullptr,nullptr,nullptr,"ps_nv12_rgb","ps_5_0",D3DCOMPILE_OPTIMIZATION_LEVEL3,0,&n2r,nullptr))) {
                device->CreatePixelShader(n2r->GetBufferPointer(),n2r->GetBufferSize(),nullptr,&nv12_to_rgb_ps);
            }
        }
        if(native_sdr_r8_requested()){
            ComPtr<ID3DBlob> sdr;
            HRESULT hr=D3DCompile(shader,sizeof(shader),nullptr,nullptr,nullptr,"ps_sdr","ps_5_0",D3DCOMPILE_OPTIMIZATION_LEVEL3,0,&sdr,nullptr);
            if(SUCCEEDED(hr))hr=device->CreatePixelShader(sdr->GetBufferPointer(),sdr->GetBufferSize(),nullptr,&sdr_pixel);
            if(FAILED(hr))std::fprintf(stderr,"{\"event\":\"native_present_sdr_r8_fallback\",\"stage\":\"shader\",\"hr\":%ld}\n",long(hr));
        }
        D3D11_BUFFER_DESC bd{};bd.ByteWidth=sizeof(Params);bd.Usage=D3D11_USAGE_DEFAULT;bd.BindFlags=D3D11_BIND_CONSTANT_BUFFER;check(device->CreateBuffer(&bd,nullptr,&parameters),"create native composition parameters");
        D3D11_SAMPLER_DESC sd{};sd.AddressU=sd.AddressV=sd.AddressW=D3D11_TEXTURE_ADDRESS_CLAMP;sd.MaxLOD=D3D11_FLOAT32_MAX;sd.Filter=D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
        check(device->CreateSamplerState(&sd,&linear),"create native video sampler");sd.Filter=D3D11_FILTER_MIN_MAG_MIP_POINT;check(device->CreateSamplerState(&sd,&nearest),"create native cursor sampler");
        D3D11_RASTERIZER_DESC rd{};rd.FillMode=D3D11_FILL_SOLID;rd.CullMode=D3D11_CULL_NONE;rd.DepthClipEnable=TRUE;check(device->CreateRasterizerState(&rd,&rasterizer),"create native composition rasterizer");
    }
    ~NativePresentation(){if(enhancer){eclipse_enhancer_destroy(enhancer);enhancer=nullptr;}}
    void bind_target(unsigned w,unsigned h,DXGI_FORMAT format){
        // D3D11 keeps buffer zero's view usable across flips. All references
        // to the old buffer must be released before ResizeBuffers.
        render_target.Reset();
        debug_target.Reset();debug_pixels.clear();
        last_present_result=E_FAIL;
        Presentation::resize(w,h,false,format);
        ComPtr<ID3D11Texture2D> backbuffer;
        check(chain->GetBuffer(0,IID_PPV_ARGS(&backbuffer)),"get native video backbuffer");
        D3D11_TEXTURE2D_DESC actual{};
        backbuffer->GetDesc(&actual);
        if(actual.Format!=format)throw std::runtime_error("unexpected native backbuffer format");
        check(device->CreateRenderTargetView(backbuffer.Get(),nullptr,&render_target),"create native video target");
        std::fprintf(stderr,"{\"event\":\"native_present_surface\",\"chain_id\":%llu,\"surface_epoch\":%llu,\"qpc\":%lld,\"format\":\"%s\",\"color_space\":\"%s\",\"sdr_r8_requested\":%s,\"width\":%u,\"height\":%u}\n",
            (unsigned long long)chain_id,(unsigned long long)surface_epoch,(long long)present_qpc(),format==sdr_format?"rgba8":"rgba16f",
            format==sdr_format?"srgb-p709":"scrgb-linear-p709",native_sdr_r8_requested()?"true":"false",actual.Width,actual.Height);
    }
    void configure_target(unsigned w,unsigned h,DXGI_FORMAT format){
        if(format==sdr_format){
            try{bind_target(w,h,format);return;}
            catch(const std::exception& e){
                std::fprintf(stderr,"{\"event\":\"native_present_sdr_r8_fallback\",\"stage\":\"backbuffer\",\"reason\":\"%s\"}\n",e.what());
                sdr_pixel.Reset(); // This window stays on the known working path.
            }
        }
        bind_target(w,h,scrgb_format);
    }
    void resize(unsigned w,unsigned h){
        // The target is bound before the UI ring is built. If any ring view
        // failed to initialize, a same-size retry still has to rebuild the ring.
        if(width==w&&height==h&&render_target&&overlay_views.back())return;
        for(auto& view:overlay_views)view.Reset();for(auto& texture:overlays)texture.Reset();
        configure_target(w,h,buffer_format);
        D3D11_TEXTURE2D_DESC td{};td.Width=w;td.Height=h;td.MipLevels=1;td.ArraySize=1;td.Format=DXGI_FORMAT_R16G16B16A16_FLOAT;td.SampleDesc.Count=1;
        td.Usage=D3D11_USAGE_DEFAULT;td.BindFlags=D3D11_BIND_RENDER_TARGET|D3D11_BIND_SHADER_RESOURCE;td.MiscFlags=D3D11_RESOURCE_MISC_SHARED;
        for(unsigned i=0;i<3;i++){
            check(device->CreateTexture2D(&td,nullptr,&overlays[i]),"create native UI ring texture");
            ComPtr<ID3D11Texture2D> sampled=overlays[i];
            check(device->CreateShaderResourceView(sampled.Get(),nullptr,&overlay_views[i]),"create native UI ring view");
        }
    }
    void offer(uint64_t id,void* const* handles,uint64_t produced_value,uint64_t consumed_value,const float* rect,bool source_hdr,float source_white,const float* levels,const float* coeff,const float* bounds){
        if(source_id!=id){
            ComPtr<ID3D11Texture2D> next_image;ComPtr<ID3D11Fence> next_ready,next_consumed;ComPtr<ID3D11ShaderResourceView> next_view;
            check(modern->OpenSharedResource1(handles[0],IID_PPV_ARGS(&next_image)),"open native video image");
            check(modern->OpenSharedFence(handles[1],IID_PPV_ARGS(&next_ready)),"open native video ready fence");
            check(modern->OpenSharedFence(handles[2],IID_PPV_ARGS(&next_consumed)),"open native video return fence");
            D3D11_TEXTURE2D_DESC desc{};
            next_image->GetDesc(&desc);
            ComPtr<ID3D11ShaderResourceView> next_chroma;
            if(desc.Format==DXGI_FORMAT_NV12){
                D3D11_SHADER_RESOURCE_VIEW_DESC vd{};
                vd.ViewDimension=D3D11_SRV_DIMENSION_TEXTURE2D;
                vd.Texture2D.MipLevels=1;
                vd.Format=DXGI_FORMAT_R8_UNORM;
                check(device->CreateShaderResourceView(next_image.Get(),&vd,&next_view),"open shared Y plane");
                vd.Format=DXGI_FORMAT_R8G8_UNORM;
                check(device->CreateShaderResourceView(next_image.Get(),&vd,&next_chroma),"open shared UV plane");
            } else {
                check(device->CreateShaderResourceView(next_image.Get(),nullptr,&next_view),"create native video view");
            }
            chroma_view=std::move(next_chroma);
            params.planes[0]=chroma_view?1.f/desc.Width:0;
            params.planes[1]=chroma_view?1.f/desc.Height:0;
            image_width=desc.Width;image_height=desc.Height;
            enhanced_srv.Reset();enhanced_tex.Reset();
            sr_cache_valid=false;sr_cache_tex=nullptr;
            image=next_image;image_view=next_view;ready=next_ready;consumed=next_consumed;source_id=id;
        }
        params.planes[2]=bounds?1.f:0.f;
        for(unsigned i=0;i<4;i++){
            params.levels[i]=levels[i];params.coeff[i]=coeff[i];
            params.ui_bounds[i]=bounds?bounds[i]:0;
        }
        offered=true;ready_value=produced_value;return_value=consumed_value;
        for(unsigned i=0;i<4;i++)params.rect[i]=rect[i];params.flags[0]=source_hdr?1:0;params.output[3]=source_white;
    }
    void cursor_shape(unsigned w,unsigned h,const unsigned char* alpha,const unsigned char* xored){
        if(!w||!h||w>512||h>512)throw std::runtime_error("invalid native cursor dimensions");
        if(w!=cursor_width||h!=cursor_height){
            D3D11_TEXTURE2D_DESC td{};td.Width=w;td.Height=h;td.MipLevels=td.ArraySize=1;td.Format=DXGI_FORMAT_R8G8B8A8_UNORM;td.SampleDesc.Count=1;td.Usage=D3D11_USAGE_DEFAULT;td.BindFlags=D3D11_BIND_SHADER_RESOURCE;
            for(unsigned i=0;i<2;i++){cursor_views[i].Reset();cursors[i].Reset();check(device->CreateTexture2D(&td,nullptr,&cursors[i]),"create native cursor texture");check(device->CreateShaderResourceView(cursors[i].Get(),nullptr,&cursor_views[i]),"create native cursor view");}cursor_width=w;cursor_height=h;
        }
        context->UpdateSubresource(cursors[0].Get(),0,nullptr,alpha,w*4,0);context->UpdateSubresource(cursors[1].Get(),0,nullptr,xored,w*4,0);
    }
    void cursor_position(const float* rect){params.flags[3]=rect?1:0;if(rect)for(unsigned i=0;i<4;i++)params.cursor[i]=rect[i];}
    void deactivate(){
        Presentation::deactivate();
        last_present_result=E_FAIL;
        chroma_view.Reset();image_view.Reset();image.Reset();ready.Reset();consumed.Reset();source_id=0;
        enhanced_srv.Reset();enhanced_tex.Reset();nv12_rgb_srv.Reset();nv12_rgb_rtv.Reset();nv12_rgb_tex.Reset();nv12_rgb_w=nv12_rgb_h=0;last_fg_source=0;last_fg_ready=0;sr_cache_valid=false;sr_cache_tex=nullptr;sr_cache_source=0;sr_cache_ready=0;image_width=0;image_height=0;
        offered=false;submitted_return=0;params.flags[3]=0;
        for(auto& v:cursor_views)v.Reset();for(auto& c:cursors)c.Reset();cursor_width=cursor_height=0;
    }
    void begin(){offered=false;params.flags[3]=0;observation_ready=false;}
    DXGI_FORMAT desired_format() const {
        // info() refreshes the physical output in begin(), even with a cached
        // scene. Unknown destinations, HDR, Auto HDR on an HDR display, and the
        // linear FP16 pixel inspector all retain the floating-point path.
        const bool sdr_video=offered&&params.flags[0]==0;
        const bool client_auto_hdr=enhance_params.auto_hdr_method!=0&&hdr;
        return sdr_pixel&&sdr_video&&!client_auto_hdr&&known_sdr_output&&!debug_enabled?sdr_format:scrgb_format;
    }
    int present(unsigned index,bool vsync,bool unchanged){
        submitted_return=0;
        if(index>=3||!render_target)throw std::runtime_error("native presentation ring is not ready");
        const DXGI_FORMAT desired=desired_format();
        // Retry occluded/failed submissions; only S_OK establishes reusable
        // content. No D3D read or consumed-fence signal occurs on this path.
        if(unchanged&&desired==buffer_format&&last_present_result==S_OK&&content_visible)return 1;
        if(!admit_frame(vsync))return 2;
        if(desired!=buffer_format)configure_target(width,height,desired);
        if(offered)check(commands->Wait(ready.Get(),ready_value),"GPU wait for converted native video");
        const bool output_hdr=(debug_enabled&&debug_hdr>=0?debug_hdr!=0:hdr);
        const float output_white=(debug_enabled&&debug_white>0?debug_white:white);
        ID3D11ShaderResourceView* active_video_view=offered?image_view.Get():nullptr;
        ID3D11ShaderResourceView* active_chroma_view=offered?chroma_view.Get():nullptr;
        bool effective_source_hdr=(params.flags[0]>0.5f);
        enhance_status={enhancer?eclipse_enhancer_vendor_id(device.Get()):0,0,0,0};
        const float saved_planes0=params.planes[0];
        if(offered&&enhancer&&image&&image_view&&image_width>=2&&image_height>=2) {
            const bool want_any=(enhance_params.sr_method!=0)||(enhance_params.auto_hdr_method!=0&&!effective_source_hdr&&output_hdr)||(enhance_params.fg_quality!=0);
            if(want_any) {
                unsigned dst_w=(unsigned)std::max(2.f,std::min(float(width),std::round(params.rect[2])));
                unsigned dst_h=(unsigned)std::max(2.f,std::min(float(height),std::round(params.rect[3])));
                const bool cache_hit=sr_cache_valid &&
                    sr_cache_tex!=nullptr &&
                    sr_cache_source==source_id &&
                    sr_cache_ready==ready_value &&
                    sr_cache_dst_w==dst_w &&
                    sr_cache_dst_h==dst_h &&
                    sr_cache_out_hdr==output_hdr &&
                    sr_cache_src_hdr==effective_source_hdr &&
                    std::fabs(sr_cache_white-output_white)<0.5f &&
                    sr_cache_params.sr_method==enhance_params.sr_method &&
                    sr_cache_params.sr_vsr_quality==enhance_params.sr_vsr_quality &&
                    std::fabs(sr_cache_params.sr_sharpness-enhance_params.sr_sharpness)<0.005f &&
                    sr_cache_params.auto_hdr_method==enhance_params.auto_hdr_method &&
                    std::fabs(sr_cache_params.auto_hdr_peak_nits-enhance_params.auto_hdr_peak_nits)<0.5f &&
                    std::fabs(sr_cache_params.auto_hdr_saturation-enhance_params.auto_hdr_saturation)<0.005f &&
                    !eclipse_enhancer_has_pending_update(enhancer);

                ID3D11Texture2D* stage_tex=nullptr;
                bool src_ready=false;
                if(cache_hit) {
                    stage_tex=sr_cache_tex;
                    effective_source_hdr=sr_cache_res_hdr;
                    enhance_status=sr_cache_status;
                    src_ready=true;
                } else {
                    ID3D11Texture2D* src_tex=image.Get();
                    ID3D11ShaderResourceView* src_srv=image_view.Get();
                    src_ready=true;
                    // Convert 1:1 direct-present NV12 to RGBA8 when enhancements are active so
                    // FrameGen, AutoHDR, and SR/CAS work seamlessly on every stream.
                    if(chroma_view) {
                        src_ready=false;
                        if(nv12_to_rgb_ps) {
                            if(!nv12_rgb_tex||nv12_rgb_w!=image_width||nv12_rgb_h!=image_height) {
                                nv12_rgb_srv.Reset();nv12_rgb_rtv.Reset();nv12_rgb_tex.Reset();
                                D3D11_TEXTURE2D_DESC td{};td.Width=image_width;td.Height=image_height;td.MipLevels=td.ArraySize=1;
                                td.Format=DXGI_FORMAT_R8G8B8A8_UNORM;td.SampleDesc.Count=1;td.Usage=D3D11_USAGE_DEFAULT;
                                td.BindFlags=D3D11_BIND_RENDER_TARGET|D3D11_BIND_SHADER_RESOURCE;
                                if(SUCCEEDED(device->CreateTexture2D(&td,nullptr,&nv12_rgb_tex)) &&
                                   SUCCEEDED(device->CreateRenderTargetView(nv12_rgb_tex.Get(),nullptr,&nv12_rgb_rtv)) &&
                                   SUCCEEDED(device->CreateShaderResourceView(nv12_rgb_tex.Get(),nullptr,&nv12_rgb_srv))) {
                                    nv12_rgb_w=image_width;nv12_rgb_h=image_height;
                                } else {
                                    nv12_rgb_srv.Reset();nv12_rgb_rtv.Reset();nv12_rgb_tex.Reset();nv12_rgb_w=nv12_rgb_h=0;
                                }
                            }
                            if(nv12_rgb_rtv&&nv12_rgb_srv) {
                                Params cp=params;cp.output[0]=float(image_width);cp.output[1]=float(image_height);
                                context->UpdateSubresource(parameters.Get(),0,nullptr,&cp,0,0);
                                context->OMSetRenderTargets(1,nv12_rgb_rtv.GetAddressOf(),nullptr);
                                context->OMSetBlendState(nullptr,nullptr,0xffffffff);
                                context->OMSetDepthStencilState(nullptr,0);
                                context->RSSetState(rasterizer.Get());
                                D3D11_VIEWPORT vp_n{0,0,float(image_width),float(image_height),0,1};
                                context->RSSetViewports(1,&vp_n);
                                context->IASetInputLayout(nullptr);
                                context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                                context->VSSetShader(vertex.Get(),nullptr,0);
                                context->PSSetShader(nv12_to_rgb_ps.Get(),nullptr,0);
                                context->PSSetConstantBuffers(0,1,parameters.GetAddressOf());
                                ID3D11ShaderResourceView* nv_views[5]={image_view.Get(),nullptr,nullptr,nullptr,chroma_view.Get()};
                                context->PSSetShaderResources(0,5,nv_views);
                                ID3D11SamplerState* nv_samps[2]={linear.Get(),nearest.Get()};
                                context->PSSetSamplers(0,2,nv_samps);
                                context->Draw(3,0);
                                ID3D11ShaderResourceView* nv_none[5]={};
                                context->PSSetShaderResources(0,5,nv_none);
                                context->OMSetRenderTargets(0,nullptr,nullptr);
                                src_tex=nv12_rgb_tex.Get();
                                src_srv=nv12_rgb_srv.Get();
                                src_ready=true;
                            }
                        }
                    }
                    if(src_ready) {
                        const bool orig_src_hdr=effective_source_hdr;
                        stage_tex=src_tex;
                        bool stage_hdr=effective_source_hdr;
                        if(ID3D11Texture2D* processed=eclipse_enhancer_process(
                            enhancer,src_tex,src_srv,image_width,image_height,dst_w,dst_h,
                            effective_source_hdr,output_hdr,output_white,enhance_params,&stage_hdr,&enhance_status)) {
                            stage_tex=processed;
                            effective_source_hdr=stage_hdr;
                        }
                        sr_cache_source=source_id;
                        sr_cache_ready=ready_value;
                        sr_cache_dst_w=dst_w;
                        sr_cache_dst_h=dst_h;
                        sr_cache_out_hdr=output_hdr;
                        sr_cache_src_hdr=orig_src_hdr;
                        sr_cache_res_hdr=effective_source_hdr;
                        sr_cache_white=output_white;
                        sr_cache_params=enhance_params;
                        sr_cache_status=enhance_status;
                        sr_cache_tex=stage_tex;
                        sr_cache_valid=(stage_tex!=nullptr);
                    }
                }
                if(src_ready&&stage_tex) {
                    if(enhance_params.fg_quality!=0) {
                        D3D11_TEXTURE2D_DESC sd{};stage_tex->GetDesc(&sd);
                        if(source_id!=last_fg_source||ready_value!=last_fg_ready) {
                            eclipse_enhancer_push_fg_frame(enhancer,stage_tex,sd.Width,sd.Height,sd.Format);
                            last_fg_source=source_id;last_fg_ready=ready_value;
                        }
                        // Monotonic selector: ShowPrev (F_{N-1}) -> ShowMid (F_{N-0.5}) -> ShowCurr (F_N)
                        if(ID3D11Texture2D* selected=eclipse_enhancer_fg_select(enhancer,enhance_params.fg_quality,enhance_params.fg_blend,&enhance_status)) {
                            stage_tex=selected;
                        }
                    }
                    if(stage_tex!=image.Get()) {
                        if(enhanced_tex.Get()!=stage_tex||!enhanced_srv) {
                            enhanced_srv.Reset();
                            if(SUCCEEDED(device->CreateShaderResourceView(stage_tex,nullptr,&enhanced_srv))) {
                                enhanced_tex=stage_tex;
                            } else {
                                enhanced_tex.Reset();
                            }
                        }
                        if(enhanced_srv) {
                            active_video_view=enhanced_srv.Get();
                            active_chroma_view=nullptr;
                            params.planes[0]=0.f;
                        }
                    }
                }
            } else {
                sr_cache_valid=false;
                sr_cache_tex=nullptr;
            }
        }
        params.output[0]=float(width);params.output[1]=float(height);params.output[2]=output_white/80;params.flags[0]=effective_source_hdr?1:0;params.flags[1]=output_hdr?1:0;params.flags[2]=offered?1:0;
        context->UpdateSubresource(parameters.Get(),0,nullptr,&params,0,0);
        params.planes[0]=saved_planes0;
        context->OMSetRenderTargets(1,render_target.GetAddressOf(),nullptr);context->OMSetBlendState(nullptr,nullptr,0xffffffff);context->OMSetDepthStencilState(nullptr,0);context->RSSetState(rasterizer.Get());
        D3D11_VIEWPORT viewport{0,0,float(width),float(height),0,1};context->RSSetViewports(1,&viewport);context->IASetInputLayout(nullptr);context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->VSSetShader(vertex.Get(),nullptr,0);context->PSSetShader(buffer_format==sdr_format?sdr_pixel.Get():pixel.Get(),nullptr,0);context->PSSetConstantBuffers(0,1,parameters.GetAddressOf());
        ID3D11ShaderResourceView* views[5]={active_video_view,overlay_views[index].Get(),cursor_views[0].Get(),cursor_views[1].Get(),active_chroma_view};context->PSSetShaderResources(0,5,views);
        ID3D11SamplerState* samplers[2]={linear.Get(),nearest.Get()};context->PSSetSamplers(0,2,samplers);context->Draw(3,0);
        ID3D11ShaderResourceView* none[5]={};context->PSSetShaderResources(0,5,none);context->OMSetRenderTargets(0,nullptr,nullptr);
        if(offered){check(commands->Signal(consumed.Get(),return_value),"return native video image to producer");submitted_return=return_value;}
        if(debug_enabled){
            // Explicit generated-image probe only. Production never allocates a
            // staging buffer or copies a video frame to the CPU.
            if(width>2048||height>2048)throw std::runtime_error("native pixel probe target too large");
            ComPtr<ID3D11Texture2D> backbuffer;
            check(chain->GetBuffer(0,IID_PPV_ARGS(&backbuffer)),"get native video pixel probe backbuffer");
            if(!debug_target){D3D11_TEXTURE2D_DESC td{};backbuffer->GetDesc(&td);td.Usage=D3D11_USAGE_STAGING;td.BindFlags=td.MiscFlags=0;td.CPUAccessFlags=D3D11_CPU_ACCESS_READ;check(device->CreateTexture2D(&td,nullptr,&debug_target),"create native pixel probe staging");}
            context->CopyResource(debug_target.Get(),backbuffer.Get());D3D11_MAPPED_SUBRESOURCE map{};check(context->Map(debug_target.Get(),0,D3D11_MAP_READ,0,&map),"read generated native composition");
            debug_pixels.resize(size_t(width)*height*4);for(unsigned y=0;y<height;y++)std::memcpy(debug_pixels.data()+size_t(y)*width*4,(const unsigned char*)map.pData+size_t(y)*map.RowPitch,size_t(width)*8);context->Unmap(debug_target.Get(),0);
            debug_width=width;debug_height=height;debug_serial++;
        }
        last_present_result=present_chain(0,present_flags(vsync),offered?source_id:0,offered?ready_value:0);
        if(last_present_result==DXGI_ERROR_WAS_STILL_DRAWING)return 2;
        check(last_present_result,"present native composed video");attach();return 0;
    }
};

}
extern "C" float eclipse_hdr_desktop_white(const WCHAR* name){return eclipse_sdr_white(name);}
extern "C" void* eclipse_hdr_present_open(void* hwnd,char* error,size_t capacity) {
    try{return new Presentation((HWND)hwnd);}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return nullptr;}
}
extern "C" void eclipse_hdr_present_close(void* value){delete (Presentation*)value;}
extern "C" void* eclipse_hdr_present_device(void* value){return ((Presentation*)value)->device.Get();}
extern "C" void* eclipse_hdr_present_texture(void* value){return ((Presentation*)value)->shared_texture.Get();}
extern "C" int eclipse_hdr_present_resize(void* value,unsigned w,unsigned h,char* error,size_t capacity) {
    try{((Presentation*)value)->resize(w,h);return 0;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}
}
extern "C" void eclipse_hdr_present_info(void* value,int* hdr,float* white) {auto p=(Presentation*)value;p->refresh();*hdr=p->hdr?1:0;*white=p->white;}
extern "C" int eclipse_hdr_present_admit(void* value,int vsync,char* error,size_t capacity) {
    try{return ((Presentation*)value)->admit_frame(vsync!=0)?0:2;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}
}
extern "C" int eclipse_hdr_present_frame(void* value,int vsync,char* error,size_t capacity) {
    try{return ((Presentation*)value)->present(vsync!=0)?0:2;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}
}

extern "C" int eclipse_hdr_present_deactivate(void* value,char* error,size_t capacity) {
    try{((Presentation*)value)->deactivate();return 0;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}
}

extern "C" void* eclipse_native_present_open(void* hwnd,char* error,size_t capacity){try{return new NativePresentation((HWND)hwnd);}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return nullptr;}}
extern "C" void eclipse_native_present_close(void* value){delete (NativePresentation*)value;}
extern "C" void* eclipse_native_present_texture(void* value,unsigned index){return index<3?((NativePresentation*)value)->overlays[index].Get():nullptr;}
extern "C" int eclipse_native_present_resize(void* value,unsigned w,unsigned h,char* error,size_t capacity){try{((NativePresentation*)value)->resize(w,h);return 0;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}}
extern "C" int eclipse_native_present_admit(void* value,int vsync,char* error,size_t capacity) {
    try{return ((NativePresentation*)value)->admit_frame(vsync!=0)?0:2;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}
}
extern "C" void eclipse_native_present_begin(void* value){((NativePresentation*)value)->begin();}
extern "C" int eclipse_native_present_image(void* value,uint64_t id,void* const* handles,uint64_t ready,uint64_t consumed,const float* rect,int hdr,float white,const float* levels,const float* coeff,const float* bounds,char* error,size_t capacity){try{((NativePresentation*)value)->offer(id,handles,ready,consumed,rect,hdr!=0,white,levels,coeff,bounds);return 0;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}}
extern "C" int eclipse_native_present_cursor(void* value,unsigned w,unsigned h,const unsigned char* alpha,const unsigned char* xored,char* error,size_t capacity){try{((NativePresentation*)value)->cursor_shape(w,h,alpha,xored);return 0;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}}
extern "C" void eclipse_native_present_cursor_position(void* value,const float* rect){((NativePresentation*)value)->cursor_position(rect);}
extern "C" int eclipse_native_present_frame(void* value,unsigned index,int vsync,int unchanged,uint64_t* submitted,char* error,size_t capacity){auto p=(NativePresentation*)value;try{const int result=p->present(index,vsync!=0,unchanged!=0);*submitted=p->submitted_return;return result;}catch(const std::exception& e){p->last_present_result=E_FAIL;p->context->Flush();*submitted=p->submitted_return;if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}}
extern "C" void eclipse_native_present_observe(void* value,int enabled){((NativePresentation*)value)->observe(enabled!=0);}
extern "C" int eclipse_native_present_observation(void* value,RawPresentObservation* observation,size_t size){
    if(!value||!observation||size!=sizeof(RawPresentObservation))return -1;
    auto p=(NativePresentation*)value;if(!p->observation_ready)return 0;
    *observation=p->observation;p->observation_ready=false;return 1;
}

extern "C" void eclipse_native_present_debug(void* value,int enabled,int hdr,float white){auto p=(NativePresentation*)value;p->debug_enabled=enabled!=0;p->debug_hdr=hdr;p->debug_white=white;if(!enabled){p->debug_target.Reset();p->debug_pixels.clear();}}
extern "C" size_t eclipse_native_present_debug_pixels(void* value,uint16_t* data,size_t capacity,unsigned* w,unsigned* h,uint64_t* serial){auto p=(NativePresentation*)value;*w=p->debug_width;*h=p->debug_height;*serial=p->debug_serial;if(data&&capacity>=p->debug_pixels.size())std::memcpy(data,p->debug_pixels.data(),p->debug_pixels.size()*2);return p->debug_pixels.size();}

extern "C" void* eclipse_native_present_device(void* value){return ((NativePresentation*)value)->device.Get();}

extern "C" int eclipse_native_present_deactivate(void* value,char* error,size_t capacity){try{((NativePresentation*)value)->deactivate();return 0;}catch(const std::exception& e){if(capacity)std::snprintf(error,capacity,"%s",e.what());return -1;}}
extern "C" void eclipse_native_present_info(void* value,int* hdr,float* white){auto p=(NativePresentation*)value;p->refresh();*hdr=p->hdr?1:0;*white=p->white;}
extern "C" void eclipse_native_present_enhance(void* value,const EclipseEnhanceParams* params){if(value&&params)((NativePresentation*)value)->enhance_params=*params;}
extern "C" void eclipse_native_present_enhance_status(void* value,EclipseEnhanceStatus* status){if(value&&status)*status=((NativePresentation*)value)->enhance_status;}

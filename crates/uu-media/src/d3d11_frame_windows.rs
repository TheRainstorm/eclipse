#[path="d3d11_external.rs"]
mod external;
pub use external::ExternalSync;
use crate::color::YuvColor;
use std::{ffi::c_void, mem::ManuallyDrop};
use windows::{
    core::Interface,
    Win32::{
        Foundation::RECT,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        Media::MediaFoundation::IMFSample,
    },
};

#[derive(Debug)]
pub struct Frame {
    // A cropped view retains the original lease, including capture-pool
    // exclusivity and decoder sample ownership.
    _parent: Option<std::sync::Arc<Frame>>,
    // A COM reference to the texture alone does not prevent MFT sample reuse.
    _sample: Option<IMFSample>,
    _foundation: Option<std::sync::Arc<Foundation>>,
    _external: Option<std::sync::Arc<dyn std::fmt::Debug+Send+Sync>>,
    texture: ID3D11Texture2D,
    device: ID3D11Device,
    index: u32,
    visible: [u32; 2],
    allocation: [u32; 2],
    format: DXGI_FORMAT,
    // Drop opened view/device references before the shared owner emits its close proof.
    #[cfg(all(feature="mf-encode",feature="h264"))]
    shared: Option<std::sync::Arc<crate::shared_capture::Slot>>,
}
// Shared frame leases are immutable. MFT samples retain their decoder slots;
// capture snapshots may be updated only after exclusive ownership is recovered.
// Native source reads and copies use the same protected immediate context, so
// queued GPU work remains ordered after its CPU lease is released.
unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}
impl Frame {
    pub(crate) fn new(
        sample: IMFSample,
        texture: ID3D11Texture2D,
        index: u32,
        device: ID3D11Device,
        visible: [u32; 2],
        allocation: [u32; 2],
        foundation: std::sync::Arc<Foundation>,
    ) -> Result<Self, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        if desc.MipLevels != 1
            || index >= desc.ArraySize
            || !matches!(desc.Format,DXGI_FORMAT_NV12|DXGI_FORMAT_P010)
            || desc.SampleDesc.Count != 1
        {
            return Err("unsupported D3D11 decoder texture layout".into());
        }
        let frame = Self {
            #[cfg(all(feature="mf-encode",feature="h264"))] shared:None,
            _parent: None,
            _sample: Some(sample),
            _foundation: Some(foundation),
            _external: None,
            texture,
            device,
            index,
            visible,
            allocation,
            format:desc.Format,
        };
        if !frame.valid(visible) {
            return Err("invalid leased D3D11 surface".into());
        }
        Ok(frame)
    }
    pub fn valid(&self, visible: [u32; 2]) -> bool {
        (visible == self.visible || (matches!(self.format,DXGI_FORMAT_B8G8R8A8_UNORM|DXGI_FORMAT_R16G16B16A16_FLOAT)
            && visible[0]<=self.visible[0] && visible[1]<=self.visible[1]))
            && visible.iter().all(|v| *v >= 2 && *v <= 8192 && *v % 2 == 0)
            && self.allocation.iter().all(|v| *v <= 8192)
            && self.allocation[0] >= visible[0]
            && self.allocation[1] >= visible[1]
    }
    pub fn visible_size(&self)->[u32;2]{self.visible}
    pub fn device_ptr(&self) -> *mut c_void {
        self.device.as_raw()
    }
    /// The caller transfers an immutable snapshot for the duration of its frame
    /// leases. A capture pool may refresh it only with exclusive ownership and
    /// ordered GPU copies. The duplication surface must not escape ReleaseFrame.
    /// Shared devices must have ID3D10Multithread protection enabled.
    pub fn captured(texture:ID3D11Texture2D,device:ID3D11Device)->Result<Self,String> {
        let mut desc=D3D11_TEXTURE2D_DESC::default();
        unsafe{texture.GetDesc(&mut desc);}
        if !matches!(desc.Format,DXGI_FORMAT_B8G8R8A8_UNORM|DXGI_FORMAT_R16G16B16A16_FLOAT) || desc.ArraySize!=1
            || desc.MipLevels!=1 || desc.SampleDesc.Count!=1 {
            return Err("unsupported GPU capture surface".into());
        }
        let actual=unsafe{texture.GetDevice()}.map_err(|e|e.to_string())?;
        if actual.as_raw()!=device.as_raw(){return Err("capture texture/device mismatch".into());}
        Ok(Self{#[cfg(all(feature="mf-encode",feature="h264"))] shared:None,_parent:None,_sample:None,_foundation:None,_external:None,texture,device,index:0,
            visible:[desc.Width,desc.Height],allocation:[desc.Width,desc.Height],format:desc.Format})
    }
    /// A foreign decoder owns this immutable RGB slot until its frame lease
    /// is dropped. Keeping only the texture's COM reference is insufficient.
    pub(crate) fn external_rgb(texture:ID3D11Texture2D,device:ID3D11Device,
        owner:std::sync::Arc<dyn std::fmt::Debug+Send+Sync>)->Result<Self,String> {
        let mut frame=Self::captured(texture,device)?;frame._external=Some(owner);Ok(frame)
    }
    #[cfg(all(feature="mf-encode",feature="h264"))]
    pub(crate) fn shared_capture(slot:std::sync::Arc<crate::shared_capture::Slot>,device:ID3D11Device)->Result<Self,String>{
        let mut frame=Self::captured(slot.view(),device)?;frame.shared=Some(slot);Ok(frame)
    }
    #[cfg(all(feature="mf-encode",feature="h264"))]
    pub fn shared_capture_info(&self)->Option<serde_json::Value>{self.shared.as_ref().map(|s|s.proof())}
    #[cfg(all(feature="mf-encode",feature="h264"))]
    pub(crate) fn capture_read(&self)->Result<Option<crate::shared_capture::Guard<'_>>,String>{self.shared.as_ref().map(|s|s.read()).transpose()}
    #[cfg(all(feature="mf-encode",feature="h264"))]
    pub(crate) fn shared_write(&self,context:&ID3D11DeviceContext,source:&ID3D11Texture2D)->Option<Result<(),String>>{self.shared.as_ref().map(|s|s.write(context,source))}
    pub(crate) fn cropped_view(source:&std::sync::Arc<Self>,visible:[u32;2])->Result<Self,String> {
        if !source.valid(source.visible) || visible.iter().any(|v|*v<2 || *v%2!=0)
            || visible[0]>source.visible[0] || visible[1]>source.visible[1] {
            return Err("invalid decoded GPU display geometry".into());
        }
        Ok(Self{#[cfg(all(feature="mf-encode",feature="h264"))] shared:source.shared.clone(),_parent:Some(source.clone()),_sample:None,_foundation:None,_external:source._external.clone(),
            texture:source.texture.clone(),device:source.device.clone(),index:source.index,
            visible,allocation:source.allocation,format:source.format})
    }
    pub(crate) fn capture_texture(&self)->Result<(&ID3D11Texture2D,&ID3D11Device),String> {
        if !matches!(self.format,DXGI_FORMAT_B8G8R8A8_UNORM|DXGI_FORMAT_R16G16B16A16_FLOAT) {return Err("encoder requires a BGRA capture surface".into());}
        Ok((&self.texture,&self.device))
    }
}

/// One reusable RGB output surface on the decoder's device. Called only by the
/// renderer thread, with the GL interop object unlocked during D3D operations.
/// The caller keeps the input Frame leased through GPU synchronization.
struct SdrConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    completion: ID3D11Query,
    size: [u32; 2],
    allocation: [u32; 2],
}
impl SdrConverter {
    /// WGL interop2 needs DEFAULT usage, not a DXGI shared-handle allocation.
    /// Some drivers may still require exportable storage when registering it.
    pub fn with_shared_export(frame: &Frame, shared: bool) -> Result<Self, String> {
        Self::create(frame, shared).map_err(|e| format!("D3D11 video processor: {e}"))
    }
    fn create(frame: &Frame, shared: bool) -> windows::core::Result<Self> {
        unsafe {
            let device = frame.device.clone();
            let context = device.GetImmediateContext()?;
            let video: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let size = frame.visible;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: frame.allocation[0],
                InputHeight: frame.allocation[1],
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: size[0],
                OutputHeight: size[1],
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = video.CreateVideoProcessorEnumerator(&desc)?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            let mut output = None;
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size[0],
                    Height: size[1],
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                    MiscFlags: if shared {
                        D3D11_RESOURCE_MISC_SHARED.0 as u32
                    } else {
                        0
                    },
                    ..Default::default()
                },
                None,
                Some(&mut output),
            )?;
            let output = output.unwrap();
            let mut completion = None;
            device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                },
                Some(&mut completion),
            )?;
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view = None;
            video.CreateVideoProcessorOutputView(
                &output,
                &enumerator,
                &desc,
                Some(&mut output_view),
            )?;
            let rect = RECT {
                left: 0,
                top: 0,
                right: size[0] as i32,
                bottom: size[1] as i32,
            };
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&rect));
            // Full-range RGB output; no enhancement, deinterlacing or frame pacing.
            video_context.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 },
            );
            Ok(Self {
                device,
                context,
                video,
                video_context,
                enumerator,
                processor,
                output,
                output_view: output_view.unwrap(),
                completion: completion.unwrap(),
                size,
                allocation: frame.allocation,
            })
        }
    }
    pub fn matches(&self, frame: &Frame) -> bool {
        self.device.as_raw() == frame.device.as_raw()
            && self.size == frame.visible
            && self.allocation == frame.allocation
    }
    pub fn device_ptr(&self) -> *mut c_void {
        self.device.as_raw()
    }
    pub fn texture_ptr(&self) -> *mut c_void {
        self.output.as_raw()
    }
    /// Queue GPU conversion. The caller must synchronize before releasing frame
    /// or accessing the output in another graphics API (WGL interop lock).
    pub fn convert(&self, frame: &Frame, color: YuvColor) -> Result<(), String> {
        unsafe {
            if !self.matches(frame) {
                return Err("D3D11 converter device/geometry mismatch".into());
            }
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: frame.index,
                    },
                },
            };
            let mut input = None;
            self.video
                .CreateVideoProcessorInputView(
                    &frame.texture,
                    &self.enumerator,
                    &desc,
                    Some(&mut input),
                )
                .map_err(|e| format!("video input view: {e}"))?;
            let matrix = matches!(color, YuvColor::Full709 | YuvColor::Limited709) as u32;
            let nominal = if matches!(color, YuvColor::Limited601 | YuvColor::Limited709) {
                D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235
            } else {
                D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255
            };
            // D3D11_VIDEO_PROCESSOR_COLOR_SPACE: YCbCr_Matrix bit2,
            // Nominal_Range bits4..5. Use SDK constants (1=limited, 2=full).
            self.video_context.VideoProcessorSetStreamColorSpace(
                &self.processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (matrix << 2) | ((nominal.0 as u32) << 4),
                },
            );
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            self.context.Flush();
            result.map_err(|e| format!("video GPU conversion: {e}"))
        }
    }
    /// Wait without copying pixels, for offline timing and interop error cleanup.
    /// Normal presentation uses WGL synchronization instead.
    pub fn synchronize(&self) -> Result<(), String> {
        unsafe {
            // Older feature levels need a resource Map to include video work.
            if self.device.GetFeatureLevel().0
                < windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0.0
            {
                return self.readback().map(|_| ());
            }
            self.context.End(&self.completion);
            self.context.Flush();
            let started = std::time::Instant::now();
            loop {
                let mut complete = 0_i32;
                self.context
                    .GetData(
                        &self.completion,
                        Some((&mut complete as *mut i32).cast()),
                        4,
                        D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                    )
                    .map_err(|e| e.to_string())?;
                if complete != 0 {
                    return Ok(());
                }
                if started.elapsed() > std::time::Duration::from_secs(5) {
                    return Err("D3D11 GPU completion timed out".into());
                }
                std::thread::yield_now();
            }
        }
    }
    /// CPU readback for offline correctness tests and synchronization on interop
    /// failure only. The normal rendering path never calls this method.
    pub fn readback(&self) -> Result<Vec<u8>, String> {readback_bgra(&self.device,&self.context,&self.output,self.size)}

}
fn readback_bgra(device:&ID3D11Device,context:&ID3D11DeviceContext,output:&ID3D11Texture2D,size:[u32;2])->Result<Vec<u8>,String>{
    unsafe {
        let mut staging = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size[0],
            Height: size[1],
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| e.to_string())?;
        let staging = staging.unwrap();
        context.CopyResource(&staging, output);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| e.to_string())?;
        let row = size[0] as usize * 4;
        let mut data = vec![0; row * size[1] as usize];
        for y in 0..size[1] as usize {
            std::ptr::copy_nonoverlapping(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                data.as_mut_ptr().add(y * row),
                row,
            );
        }
        context.Unmap(&staging, 0);
        Ok(data)
    }
}


/// Explicit shader colour conversion; video-processor fallback for older SDR devices.
pub struct Converter(Conversion);
enum Conversion {Sdr(SdrConverter),Shader(ShaderConverter),Copy(CopyConverter)}
struct CopyConverter {
    format: DXGI_FORMAT,
    allocation: [u32; 2],
    device:ID3D11Device,context:ID3D11DeviceContext,output:ID3D11Texture2D,
    completion:ID3D11Query,size:[u32;2],
}
impl CopyConverter {
    fn create(frame:&Frame,sharing:i32)->Result<Self,String> {
        (||->windows::core::Result<_>{unsafe {
            let mut output=None;let mut completion=None;
            frame.device.CreateTexture2D(&D3D11_TEXTURE2D_DESC{Width:frame.visible[0],Height:frame.visible[1],MipLevels:1,ArraySize:1,
                Format:frame.format,SampleDesc:DXGI_SAMPLE_DESC{Count:1,Quality:0},Usage:D3D11_USAGE_DEFAULT,
                BindFlags:(D3D11_BIND_RENDER_TARGET|D3D11_BIND_SHADER_RESOURCE).0 as u32,
                MiscFlags:if sharing!=0{(D3D11_RESOURCE_MISC_SHARED.0|if sharing==2{D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0}else{0}) as u32}else{0},..Default::default()},None,Some(&mut output))?;
            frame.device.CreateQuery(&D3D11_QUERY_DESC{Query:D3D11_QUERY_EVENT,MiscFlags:0},Some(&mut completion))?;
            Ok(Self { format: frame.format, allocation: frame.allocation, size: frame.visible,
                device: frame.device.clone(), context: frame.device.GetImmediateContext()?,
                output: output.unwrap(), completion: completion.unwrap() })
        }})().map_err(|e|format!("video copy surface: {e}"))
    }
}
struct ShaderConverter {
    hdr:bool,
    color:crate::d3d11_color::Converter,
    device:ID3D11Device,
    context:ID3D11DeviceContext,
    completion:ID3D11Query,
    size:[u32;2],allocation:[u32;2],output_size:[u32;2],
}
impl Converter {
    pub fn new(frame:&Frame)->Result<Self,String>{Self::with_shared_export(frame,false)}
    pub fn with_shared_export(frame:&Frame,shared:bool)->Result<Self,String> {Self::with_sharing(frame,i32::from(shared))}
    pub fn with_external_export(frame:&Frame)->Result<Self,String>{Self::with_sharing(frame,2)}
    /// Export the visible NV12 planes as one owned texture. The consumer
    /// samples both planes and performs the RGB conversion while composing UI.
    /// Decoder surfaces stay leased until the producer's copy fence completes.
    pub fn with_external_nv12(frame: &Frame) -> Result<Self, String> {
        if frame.format != DXGI_FORMAT_NV12 || frame.visible.iter().any(|n| *n == 0 || n % 2 != 0) {
            return Err("planar export requires even NV12 geometry".into());
        }
        CopyConverter::create(frame, 2).map(|v| Self(Conversion::Copy(v)))
    }
    /// Experimental exact 2:1 SDR output. Input geometry and sample ownership
    /// stay unchanged; callers must independently validate the display rect.
    pub fn with_external_sdr_half(frame: &Frame) -> Result<Self, String> {
        if frame.format != DXGI_FORMAT_NV12 {
            return Err("half-size conversion requires NV12".into());
        }
        Self::shader(frame, 2, true)
    }
    pub fn external_sync(&self)->Result<ExternalSync,String>{ExternalSync::new(self)}
    fn with_sharing(frame:&Frame,sharing:i32)->Result<Self,String> {
        let shared=sharing!=0;
        if frame.format==DXGI_FORMAT_B8G8R8A8_UNORM {return CopyConverter::create(frame,sharing).map(|v|Self(Conversion::Copy(v)));}
        let hdr=frame.format==DXGI_FORMAT_P010;
        let shader=Self::shader(frame,sharing,false);
        if hdr||sharing>=2{return shader;}
        match shader {Ok(value)=>Ok(value),Err(error)=>{
            tracing::warn!(%error,"SDR shader unavailable; using video processor");
            SdrConverter::with_shared_export(frame,shared).map(|c|Self(Conversion::Sdr(c)))
        }}
    }
    fn shader(frame: &Frame, sharing: i32, half: bool) -> Result<Self, String> {
        let hdr = frame.format == DXGI_FORMAT_P010;
        let color = if half {
            crate::d3d11_color::Converter::external_sdr_half(&frame.device, frame.visible)?
        } else {
            crate::d3d11_color::Converter::with_sharing(
                &frame.device, frame.visible, true, hdr, sharing, 203.,
            )?
        };
        let context = unsafe { frame.device.GetImmediateContext() }.map_err(|e| e.to_string())?;
        let mut completion = None;
        unsafe {
            frame.device.CreateQuery(
                &D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 },
                Some(&mut completion),
            )
        }.map_err(|e| e.to_string())?;
        let output_size = if half { frame.visible.map(|v| v / 2) } else { frame.visible };
        Ok(Self(Conversion::Shader(ShaderConverter {
            hdr, color, device: frame.device.clone(), context,
            completion: completion.ok_or("missing GPU query")?,
            size: frame.visible, allocation: frame.allocation, output_size,
        })))
    }
    pub fn backend_name(&self)->&'static str {match &self.0 {Conversion::Sdr(_)=>"video-processor",Conversion::Shader(c)=>if c.hdr{"p010-shader"}else if c.output_size!=c.size{"nv12-half-r10-shader"}else{"nv12-shader"},Conversion::Copy(c) if c.format==DXGI_FORMAT_NV12=>"nv12-copy",Conversion::Copy(_)=>"rgb-copy"}}
    pub fn output_size(&self)->[u32;2]{match &self.0{Conversion::Sdr(c)=>c.size,Conversion::Shader(c)=>c.output_size,Conversion::Copy(c)=>c.size}}

    pub fn matches(&self,frame:&Frame)->bool {match &self.0 {
        Conversion::Sdr(c)=>frame.format==DXGI_FORMAT_NV12 && c.matches(frame),
        Conversion::Shader(c)=>frame.format==(if c.hdr{DXGI_FORMAT_P010}else{DXGI_FORMAT_NV12}) && c.device.as_raw()==frame.device.as_raw() && c.size==frame.visible && c.allocation==frame.allocation,
        // A cached shader for the same source generation is allocation-specific.
        Conversion::Copy(c) => frame.format == c.format && frame.device.as_raw() == c.device.as_raw()
            && frame.visible == c.size && frame.allocation == c.allocation,
    }}
    pub fn device_ptr(&self)->*mut c_void {match &self.0 {Conversion::Sdr(c)=>c.device_ptr(),Conversion::Shader(c)=>c.device.as_raw(),Conversion::Copy(c)=>c.device.as_raw()}}
    pub fn texture_ptr(&self)->*mut c_void {match &self.0 {Conversion::Sdr(c)=>c.texture_ptr(),Conversion::Shader(c)=>c.color.output(),Conversion::Copy(c)=>c.output.as_raw()}}
    pub fn convert(&self,frame:&Frame,color:YuvColor)->Result<(),String> {
        if !self.matches(frame){return Err("D3D11 conversion layout changed".into());}
        match &self.0 {Conversion::Sdr(c)=>c.convert(frame,color),Conversion::Shader(c)=>{
            if !c.hdr{return c.color.convert_sdr(&frame.texture,frame.index,color).map(|_|());}
            if !color.hdr(){return Err("P010 presentation requires PQ/BT.2020 metadata".into());}
            c.color.convert(&frame.texture,frame.index,color==YuvColor::Full2020Pq).map(|_|())
        },Conversion::Copy(c)=>unsafe{
            let area=windows::Win32::Graphics::Direct3D11::D3D11_BOX{left:0,top:0,front:0,right:c.size[0],bottom:c.size[1],back:1};
            c.context.CopySubresourceRegion(&c.output,0,0,0,0,&frame.texture,frame.index,Some(&area));Ok(())
        }}
    }
    pub fn synchronize(&self)->Result<(),String> {match &self.0 {
        Conversion::Sdr(c)=>c.synchronize(),Conversion::Shader(c)=>unsafe{
            c.context.End(&c.completion);c.context.Flush();let started=std::time::Instant::now();
            loop {let mut done=0i32;c.context.GetData(&c.completion,Some((&mut done as *mut i32).cast()),4,D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32).map_err(|e|e.to_string())?;
                if done!=0{return Ok(());}if started.elapsed()>std::time::Duration::from_secs(5){return Err("GPU conversion completion timed out".into());}std::thread::yield_now();}
        },Conversion::Copy(c)=>unsafe{
            c.context.End(&c.completion);c.context.Flush();let started=std::time::Instant::now();
            loop {let mut done=0i32;c.context.GetData(&c.completion,Some((&mut done as *mut i32).cast()),4,D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32).map_err(|e|e.to_string())?;
                if done!=0{return Ok(());}if started.elapsed()>std::time::Duration::from_secs(5){return Err("video copy completion timed out".into());}std::thread::yield_now();}
        }
    }}
    pub fn readback(&self)->Result<Vec<u8>,String> {match &self.0 {
        Conversion::Sdr(c)=>c.readback(),Conversion::Shader(c)=>{
            if !c.hdr{
                if c.output_size!=c.size{return Err("R10 native output has no BGRA readback".into());}
                let raw=c.color.output();let texture=unsafe{ID3D11Texture2D::from_raw_borrowed(&raw)}.ok_or("missing SDR shader output")?;return readback_bgra(&c.device,&c.context,texture,c.size);
            }

            let words=self.readback_fp16()?;
            let data=words.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
            let frame=crate::RawFrame{width:c.size[0],height:c.size[1],format:crate::PixelFormat::ScRgb16,stride:c.size[0]*8,data:data.into(),pts:crate::Timestamp(0),gpu:false,dma_buf:None,d3d11:None};
            let mut rgba=crate::convert::frame_to_rgba(&frame);for p in rgba.chunks_exact_mut(4){p.swap(0,2);}Ok(rgba)
        },
        Conversion::Copy(c) if c.format == DXGI_FORMAT_NV12 => Err("native NV12 plane export has no BGRA readback".into()),
        Conversion::Copy(c)=>readback_bgra(&c.device,&c.context,&c.output,c.size),
    }}
    /// Offline HDR correctness inspection. The live renderer never maps pixels.
    pub fn readback_fp16(&self)->Result<Vec<u16>,String> {
        let Conversion::Shader(c)=&self.0 else{return Err("FP16 readback requires HDR conversion".into())};
        if !c.hdr{return Err("FP16 readback requires HDR conversion".into());}
        unsafe {
            let mut staging=None;
            c.device.CreateTexture2D(&D3D11_TEXTURE2D_DESC{Width:c.size[0],Height:c.size[1],MipLevels:1,ArraySize:1,Format:DXGI_FORMAT_R16G16B16A16_FLOAT,
                SampleDesc:DXGI_SAMPLE_DESC{Count:1,Quality:0},Usage:D3D11_USAGE_STAGING,CPUAccessFlags:D3D11_CPU_ACCESS_READ.0 as u32,..Default::default()},None,Some(&mut staging)).map_err(|e|e.to_string())?;
            let staging=staging.ok_or("missing HDR readback surface")?;
            let raw=c.color.output();let output=ID3D11Texture2D::from_raw_borrowed(&raw).ok_or("missing HDR output")?;
            c.context.CopyResource(&staging,output);let mut mapped=D3D11_MAPPED_SUBRESOURCE::default();
            c.context.Map(&staging,0,D3D11_MAP_READ,0,Some(&mut mapped)).map_err(|e|e.to_string())?;
            let row=c.size[0] as usize*4;let mut words=vec![0u16;row*c.size[1] as usize];
            for y in 0..c.size[1] as usize {std::ptr::copy_nonoverlapping((mapped.pData as *const u8).add(y*mapped.RowPitch as usize).cast::<u16>(),words.as_mut_ptr().add(y*row),row);}
            c.context.Unmap(&staging,0);Ok(words)
        }
    }

}

// MF lifetime is process-wide; a retained output sample may outlive decoder
// recreation. COM apartment teardown remains on the decoder worker thread.
#[derive(Debug)]
pub(crate) struct Foundation;
impl Foundation {
    pub(crate) fn start() -> windows::core::Result<std::sync::Arc<Self>> {
        unsafe {
            windows::Win32::Media::MediaFoundation::MFStartup(
                windows::Win32::Media::MediaFoundation::MF_VERSION,
                windows::Win32::Media::MediaFoundation::MFSTARTUP_FULL,
            )?;
        }
        Ok(std::sync::Arc::new(Self))
    }
}
impl Drop for Foundation {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Media::MediaFoundation::MFShutdown();
        }
    }
}

unsafe extern "C" {
    fn eclipse_primary_gpu_vendor_id() -> u32;
    fn eclipse_ai_configure(
        runtime_path: *const std::ffi::c_char,
        sr_model_path: *const std::ffi::c_char,
        vfi_model_path: *const std::ffi::c_char,
        cache_dir: *const std::ffi::c_char,
    );
    fn eclipse_ai_set_artcnn_weights(weights: *const f32, float_count: usize);
    fn eclipse_host_fg_open(device: *mut c_void) -> *mut c_void;
    fn eclipse_host_fg_close(fg: *mut c_void);
    fn eclipse_host_fg_step(fg: *mut c_void, texture: *mut c_void, quality: u32, alpha: f32) -> *mut c_void;
}

/// Returns the PCI vendor ID of the primary DXGI adapter (`0x10DE` NVIDIA,
/// `0x1002` AMD, `0x8086` Intel, or `0` if unavailable).
pub fn primary_gpu_vendor_id() -> u32 {
    unsafe { eclipse_primary_gpu_vendor_id() }
}

/// Configures process-wide AI runtime/model paths (hot-reloaded by Client & Host enhancers).
pub fn configure_native_ai_paths(
    runtime_path: Option<&str>,
    sr_model_path: Option<&str>,
    vfi_model_path: Option<&str>,
    cache_dir: Option<&str>,
) {
    let to_c = |opt: Option<&str>| -> std::ffi::CString {
        std::ffi::CString::new(opt.unwrap_or("")).unwrap_or_default()
    };
    let rt = to_c(runtime_path);
    let sr = to_c(sr_model_path);
    let vfi = to_c(vfi_model_path);
    let cache = to_c(cache_dir);
    unsafe {
        eclipse_ai_configure(rt.as_ptr(), sr.as_ptr(), vfi.as_ptr(), cache.as_ptr());
    }
}

/// Uploads packed ArtCNN_C4F16_DN weights (`12,340` floats) for native D3D11 HLSL SR.
pub fn set_native_artcnn_weights(weights: Option<&[f32]>) {
    unsafe {
        match weights {
            Some(w) if w.len() == crate::enhance::ARTCNN_C4F16_PACKED_FLOATS => {
                eclipse_ai_set_artcnn_weights(w.as_ptr(), w.len());
            }
            _ => eclipse_ai_set_artcnn_weights(std::ptr::null(), 0),
        }
    }
}

/// Host-side GPU bidirectional optical-flow frame generator operating directly
/// on D3D11 capture textures (`BGRA8` or `ScRgb16`) without CPU readback.
pub struct HostGpuFrameGen {
    state: *mut c_void,
    device_raw: *mut c_void,
    last_pts: Option<crate::Timestamp>,
}

unsafe impl Send for HostGpuFrameGen {}

impl HostGpuFrameGen {
    pub fn new() -> Self {
        Self {
            state: std::ptr::null_mut(),
            device_raw: std::ptr::null_mut(),
            last_pts: None,
        }
    }

    pub fn reset(&mut self) {
        if !self.state.is_null() {
            unsafe { eclipse_host_fg_close(self.state) };
            self.state = std::ptr::null_mut();
            self.device_raw = std::ptr::null_mut();
        }
        self.last_pts = None;
    }

    /// Pushes `frame` into the GPU optical-flow ring. When a valid previous
    /// frame exists within 200ms, returns a freshly synthesized GPU `RawFrame`
    /// at midpoint `t = 0.5` ready to encode immediately before `frame`.
    pub fn step(
        &mut self,
        frame: &crate::RawFrame,
        quality: crate::enhance::FrameGenQuality,
    ) -> Option<crate::RawFrame> {
        let surface = frame.d3d11.as_ref()?;
        let (texture, device) = surface.capture_texture().ok()?;
        let dev_raw = device.as_raw();
        if self.state.is_null() || self.device_raw != dev_raw {
            self.reset();
            let opened = unsafe { eclipse_host_fg_open(dev_raw) };
            if opened.is_null() {
                return None;
            }
            self.state = opened;
            self.device_raw = dev_raw;
        }
        let prev_pts = self.last_pts;
        self.last_pts = Some(frame.pts);
        #[cfg(all(feature = "mf-encode", feature = "h264"))]
        let guard = surface.capture_read().ok().flatten();
        let raw_out = unsafe {
            eclipse_host_fg_step(self.state, texture.as_raw(), quality.to_c_id(), 0.5)
        };
        #[cfg(all(feature = "mf-encode", feature = "h264"))]
        if let Some(guard) = guard {
            let _ = guard.finish();
        }
        if raw_out.is_null() {
            return None;
        }
        let prev = prev_pts?;
        let delta = frame.pts.0.saturating_sub(prev.0);
        if delta < 1_000 || delta > 200_000 {
            // Release the unused COM reference when PTS gap is invalid or scene-stalled.
            let _drop = unsafe { ID3D11Texture2D::from_raw(raw_out) };
            return None;
        }
        let out_tex = unsafe { ID3D11Texture2D::from_raw(raw_out) };
        let wrapped = Frame::captured(out_tex, device.clone()).ok()?;
        Some(crate::RawFrame {
            width: frame.width,
            height: frame.height,
            format: frame.format,
            stride: frame.stride,
            data: bytes::Bytes::new(),
            pts: crate::Timestamp(prev.0 + delta / 2),
            gpu: true,
            dma_buf: None,
            d3d11: Some(std::sync::Arc::new(wrapped)),
        })
    }
}

impl Default for HostGpuFrameGen {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HostGpuFrameGen {
    fn drop(&mut self) {
        self.reset();
    }
}

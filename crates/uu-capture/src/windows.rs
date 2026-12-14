//! DXGI Desktop Duplication on the current OS input desktop. Windowless workers
//! bind explicitly; access to secure desktops still requires LocalSystem.
use crate::{
    pixels::{bgra_rows, Rotation},
    Capture, CaptureError, CaptureSource, CaptureTarget,
};
use std::time::{Duration, Instant};
use uu_media::{
    frame::{PixelFormat, RawFrame},
    Timestamp,
};
use windows::core::Interface;
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_11_0,
        },
        Direct3D11::*,
        Dxgi::{Common::*, *},
    },
};
#[path = "windows_gdi.rs"]
mod gdi;

fn backend(error: impl std::fmt::Display) -> CaptureError {
    CaptureError::Backend(format!("DXGI: {error}"))
}

/// A desktop switch can leave a duplication's frame ownership unusable even
/// after ReleaseFrame. Retire that object; never replay its cached pixels or
/// retry AcquireNextFrame on the same object. Bound unexpected state recovery
/// separately from Windows' normal desktop/access transitions.
#[derive(Default)]
struct DuplicationRecovery {
    invalid_states: u8,
}
impl DuplicationRecovery {
    fn retry(&mut self, code: windows::core::HRESULT, reopening: bool) -> bool {
        if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_SESSION_DISCONNECTED
            || code == DXGI_ERROR_UNSUPPORTED || code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
            || code == windows::Win32::Foundation::E_ACCESSDENIED {
            return true;
        }
        // Invalid arguments to AcquireNextFrame are programmer errors. During
        // reopening, DuplicateOutput may instead reject a transitioning output.
        if code != DXGI_ERROR_INVALID_CALL
            && !(reopening && code == windows::Win32::Foundation::E_INVALIDARG) {
            return false;
        }
        if self.invalid_states >= 3 { return false; }
        self.invalid_states += 1;
        true
    }
    fn frame_ready(&mut self) { self.invalid_states = 0; }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct OutputIdentity { adapter:[u32;2], monitor_interface:String }
fn monitor_interface(name:&str)->Result<String,CaptureError> {
    use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW,EnumDisplayDevicesW};
    let name:Vec<u16>=name.encode_utf16().chain(Some(0)).collect();
    let mut monitor=DISPLAY_DEVICEW::default();monitor.cb=std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
    if !unsafe{EnumDisplayDevicesW(windows::core::PCWSTR(name.as_ptr()),0,&mut monitor,1)}.as_bool(){return Err(backend("cannot resolve the selected monitor interface"));}
    let end=monitor.DeviceID.iter().position(|c|*c==0).unwrap_or(monitor.DeviceID.len());
    let interface=String::from_utf16_lossy(&monitor.DeviceID[..end]).to_ascii_lowercase();
    if interface.is_empty(){return Err(backend("selected monitor interface is unavailable"));}
    Ok(interface)
}
fn output_identity(output:&Output)->Result<OutputIdentity,CaptureError> {
    let interface=monitor_interface(&output.monitor.name)?;
    let adapter=unsafe{output.adapter.GetDesc1()}.map_err(backend)?.AdapterLuid;
    Ok(OutputIdentity{adapter:[adapter.LowPart,adapter.HighPart as u32],monitor_interface:interface})
}
struct Output {
    monitor: Monitor,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
    rotation: Rotation,
}
fn outputs() -> Result<Vec<Output>, CaptureError> {
    // DXGI caches DPI-virtualized coordinates when its factory is created.
    // Establish physical pixels before CreateDXGIFactory1, not just GetDesc,
    // so a service's first negotiation matches duplication textures and input.
    let _coordinates = uu_input::windows_desktop::PhysicalCoordinates::enter().map_err(backend)?;
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().map_err(backend)? };
    let mut list = Vec::new();
    for index in 0..128 {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(backend(e)),
        };
        for index in 0..128 {
            let output = match unsafe { adapter.EnumOutputs(index) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(backend(e)),
            };
            let desc = unsafe { output.GetDesc().map_err(backend)? };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let rect = desc.DesktopCoordinates;
            let width = u32::try_from(rect.right - rect.left).map_err(backend)?;
            let height = u32::try_from(rect.bottom - rect.top).map_err(backend)?;
            if width == 0 || height == 0 {
                continue;
            }
            let end = desc
                .DeviceName
                .iter()
                .position(|v| *v == 0)
                .unwrap_or(desc.DeviceName.len());
            let rotation = match desc.Rotation {
                DXGI_MODE_ROTATION_ROTATE90 => Rotation::Clockwise90,
                DXGI_MODE_ROTATION_ROTATE180 => Rotation::Half,
                DXGI_MODE_ROTATION_ROTATE270 => Rotation::Clockwise270,
                _ => Rotation::None,
            };
            list.push(Output {
                monitor: Monitor {
                    name: String::from_utf16_lossy(&desc.DeviceName[..end]),
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                    primary: rect.left == 0 && rect.top == 0,
                },
                adapter: adapter.clone(),
                output,
                rotation,
            });
        }
    }
    if list.is_empty() {
        return Err(backend(
            "没有有效显示输出；需要可用的本机控制台显示会话，并启用物理或虚拟显示器。锁屏或登录屏串流需安装并启动 Windows 后台服务",
        ));
    }
    Ok(list)
}
pub fn monitors() -> Result<Vec<Monitor>, CaptureError> {
    // Callers include GUI threads with windows/hooks; those threads cannot
    // change desktops. Enumerate on a short-lived windowless worker instead.
    std::thread::Builder::new()
        .name("uu-display-inventory".into())
        .spawn(|| {
            uu_input::windows_desktop::sync_input_desktop()
                .map_err(|e| backend(uu_input::windows_desktop::access_error(&e)))?;
            Ok(outputs()?.into_iter().map(|o| o.monitor).collect())
        })
        .map_err(backend)?
        .join()
        .map_err(|_| backend("显示器枚举工作线程异常"))?
}

/// Read-only diagnostics from the authorized desktop, with explicit units.
#[derive(serde::Serialize)]
pub struct MonitorDiagnostic {
    pub name: String,
    pub friendly_name: Option<String>,
    /// X, Y, width, height in physical desktop pixels.
    pub physical_bounds: [i32;4],
    pub primary: bool,
    pub adapter: String,
    pub adapter_vendor: u32,
    pub refresh_hz: Option<u32>,
    #[serde(skip)]
    pub exact_mode: Option<(String, u32)>,
    pub color_space: Option<i32>,
    pub bits_per_color: Option<u32>,
    pub hdr_enabled: Option<bool>,
}
pub fn diagnostic_monitors() -> Result<Vec<MonitorDiagnostic>,CaptureError> {
    std::thread::spawn(|| {
        use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW,DEVMODEW,ENUM_CURRENT_SETTINGS};
        uu_input::windows_desktop::sync_input_desktop().map_err(backend)?;
        let _coordinates=uu_input::windows_desktop::PhysicalCoordinates::enter().map_err(backend)?;
        let active=ccd_outputs();
        outputs()?.into_iter().map(|output| {
            let adapter=unsafe{output.adapter.GetDesc1()}.map_err(backend)?;
            let advanced=output.output.cast::<IDXGIOutput6>().ok().and_then(|o|unsafe{o.GetDesc1().ok()});
            let mut mode=DEVMODEW::default();mode.dmSize=std::mem::size_of::<DEVMODEW>() as u16;
            let name:Vec<u16>=output.monitor.name.encode_utf16().chain(Some(0)).collect();
            let current=unsafe{EnumDisplaySettingsW(windows::core::PCWSTR(name.as_ptr()),ENUM_CURRENT_SETTINGS,&mut mode)}.as_bool();
            let end=adapter.Description.iter().position(|v|*v==0).unwrap_or(adapter.Description.len());
            Ok(MonitorDiagnostic {
                friendly_name:active.get(&output.monitor.name).and_then(|value| value.label.clone()),
                exact_mode:active.get(&output.monitor.name).and_then(|value| value.mode.as_ref()).and_then(|mode| {
                    // A topology change between CCD and DXGI enumeration cannot
                    // pair yesterday's mode with a reused Windows display name.
                    let interface = monitor_interface(&output.monitor.name).ok()?;
                    (mode.interface == interface && mode.size == [output.monitor.width, output.monitor.height])
                        .then_some((interface, mode.millihz))
                }),
                name:output.monitor.name,physical_bounds:[output.monitor.x,output.monitor.y,output.monitor.width as i32,output.monitor.height as i32],
                primary:output.monitor.primary,adapter:String::from_utf16_lossy(&adapter.Description[..end]),adapter_vendor:adapter.VendorId,
                refresh_hz:current.then_some(mode.dmDisplayFrequency).filter(|hz|*hz>1),
                color_space:advanced.as_ref().map(|a|a.ColorSpace.0),bits_per_color:advanced.as_ref().map(|a|a.BitsPerColor),
                hdr_enabled:advanced.map(|a|a.ColorSpace==DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020),
            })
        }).collect()
    }).join().map_err(|_|backend("显示诊断工作线程异常"))?
}

/// CCD supplies the monitor's EDID/driver label; the DXGI/GDI name remains the
/// capture identity. Missing or cloned/ambiguous labels fall back at the UI.
struct CcdMode { interface: String, size: [u32; 2], millihz: u32 }
struct CcdOutput { label: Option<String>, mode: Option<CcdMode> }
fn ccd_outputs()->std::collections::HashMap<String,CcdOutput> {
    use windows::Win32::Devices::Display::*;
    let text=|v:&[u16]|String::from_utf16_lossy(&v[..v.iter().position(|c|*c==0).unwrap_or(v.len())]);
    let flags = QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE;
    for _ in 0..3 {
        let (mut np,mut nm)=(0,0);
        if unsafe{GetDisplayConfigBufferSizes(flags,&mut np,&mut nm)}.0!=0 || np>256 || nm>1024 {break;}
        let mut paths=vec![DISPLAYCONFIG_PATH_INFO::default();np as usize];
        let mut modes=vec![DISPLAYCONFIG_MODE_INFO::default();nm as usize];
        let result=unsafe{QueryDisplayConfig(flags,&mut np,paths.as_mut_ptr(),&mut nm,modes.as_mut_ptr(),None)};
        if result.0==122 {continue;}
        if result.0!=0 {break;}
        let mut found=std::collections::HashMap::<String,CcdOutput>::new();
        for path in paths.iter().take(np as usize) {
            let mut source=DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header=DISPLAYCONFIG_DEVICE_INFO_HEADER{r#type:DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,size:std::mem::size_of_val(&source) as u32,adapterId:path.sourceInfo.adapterId,id:path.sourceInfo.id};
            let mut target=DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target.header=DISPLAYCONFIG_DEVICE_INFO_HEADER{r#type:DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,size:std::mem::size_of_val(&target) as u32,adapterId:path.targetInfo.adapterId,id:path.targetInfo.id};
            if unsafe{DisplayConfigGetDeviceInfo(&mut source.header)}!=0 || unsafe{DisplayConfigGetDeviceInfo(&mut target.header)}!=0 {continue;}
            let (source,name)=(text(&source.viewGdiDeviceName),text(&target.monitorFriendlyDeviceName));
            if source.is_empty() {continue;}
            let label = (!name.trim().is_empty()).then_some(name);
            let packed = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
            let index = if path.flags & windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0 { packed >> 16 } else { packed } as usize;
            let mode = modes[..nm as usize].get(index).filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && m.id == path.sourceInfo.id && m.adapterId == path.sourceInfo.adapterId).and_then(|m| {
                let size = unsafe { m.Anonymous.sourceMode };
                let rate = path.targetInfo.refreshRate;
                let d = u64::from(rate.Denominator);
                let mhz = (u64::from(rate.Numerator) * 1000 + d / 2).checked_div(d)?;
                let interface = text(&target.monitorDevicePath).to_ascii_lowercase();
                if interface.is_empty() || mhz == 0 { return None; }
                Some(CcdMode { interface, size: [size.width, size.height], millihz: u32::try_from(mhz).ok()? })
            });
            found.entry(source).and_modify(|previous| {
                if previous.label != label { previous.label = None; }
                previous.mode = None; // two cloned targets cannot identify a single reusable display
            }).or_insert(CcdOutput { label, mode });
        }
        return found;
    }
    Default::default()
}

pub struct DxgiCapture {
    diagnostics: Option<crate::capture_diagnostics::Recorder>,
    cursor:crate::cursor::Stream,
    pointer: crate::cursor::motion::Tracker,
    source: Monitor,
    identity:OutputIdentity,
    mapping:crate::DesktopMapping,
    rotation: Rotation,
    last: Option<RawFrame>,
    initial_hdr: Option<RawFrame>,
    cpu_fallback: bool,
    source_frames: crate::frame_info::SourceFrames,
    present_info: Option<crate::frame_info::SourceTime>,
    accumulated_frames: u32,
    qpc_frequency: u64,
    started: Instant,
    staging: Option<ID3D11Texture2D>,
    gdi_upload: Option<ID3D11Texture2D>,
    capture_pool: Option<uu_media::encoder::CapturePool>,
    gpu: bool,
    overlap:bool,
    encode_device:Option<uu_media::encoder::InputDevice>,
    hdr: Option<uu_media::hdr::Metadata>,
    display_hdr_active: bool,
    allow_hdr:bool,
    adapter_vendor: u16,
    duplication: Option<IDXGIOutputDuplication>,
    recovery: DuplicationRecovery,
    retry_at: Instant,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
}
impl DxgiCapture {
    #[cfg(test)]
    pub(crate) fn privacy_probe_frame(&mut self) -> Result<Option<RawFrame>, CaptureError> {
        self.acquire(Some(Duration::from_millis(16)))
    }
    pub fn open(source: &CaptureSource) -> Result<Self, CaptureError> {Self::open_hdr(source,false)}
    pub fn open_hdr(source: &CaptureSource,allow_hdr:bool) -> Result<Self,CaptureError> {
        // Enumeration and duplication must share physical DPI semantics. An
        // aware output restored into an unaware caller can reject HDR duplication.
        let _coordinates = uu_input::windows_desktop::PhysicalCoordinates::enter().map_err(backend)?;
        uu_input::windows_desktop::sync_input_desktop()
            .map_err(|e| backend(uu_input::windows_desktop::access_error(&e)))?;
        let selected = match source {
            CaptureSource::Primary | CaptureSource::Desktop { initial_monitor:None } => outputs()?
                .into_iter()
                .find(|o| o.monitor.primary)
                .ok_or_else(|| backend("当前没有活动的桌面显示输出；请确认本机控制台显示会话可用，且物理或虚拟显示输出保持启用。锁屏或登录屏共享需安装并启动 Windows 后台服务"))?,
            CaptureSource::Monitor(name) | CaptureSource::Desktop {initial_monitor:Some(name)} => outputs()?
                .into_iter()
                .find(|o| &o.monitor.name == name)
                .ok_or_else(|| CaptureError::TargetNotFound(CaptureTarget::Output(name.clone())))?,
            CaptureSource::Window(id) => {
                return Err(CaptureError::TargetNotFound(CaptureTarget::Window(*id)))
            }
            _ => return Err(CaptureError::NoBackend),
        };
        let identity=output_identity(&selected)?;
        let mapping=crate::DesktopMapping::new(crate::DesktopRect{x:selected.monitor.x,y:selected.monitor.y,width:selected.monitor.width,height:selected.monitor.height})
            .with_monitor_interface(&identity.monitor_interface);
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &selected.adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[
                    D3D_FEATURE_LEVEL_11_0,
                    D3D_FEATURE_LEVEL_10_1,
                    D3D_FEATURE_LEVEL_10_0,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|error| backend(format!("D3D11CreateDevice for {}: {error}", selected.monitor.name)))?;
        }
        let device = device.ok_or_else(|| backend("device unavailable"))?;
        let context = context.ok_or_else(|| backend("device context unavailable"))?;
        let multithread: windows::Win32::Graphics::Direct3D10::ID3D10Multithread =
            context.cast().map_err(backend)?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
        let adapter_vendor =
            unsafe { selected.adapter.GetDesc1().map_err(backend)? }.VendorId as u16;
        let hdr_output = unrotated_hdr_output(&selected);
        let hdr = if allow_hdr { hdr_output.as_ref().and_then(output_hdr_metadata) } else { None };
        let duplication=duplicate(&selected.output,&device,hdr.is_some()).map_err(|e| {
            if e.code()==windows::Win32::Foundation::E_ACCESSDENIED {backend("当前桌面拒绝采集；锁屏和 UAC 安全桌面需要 Windows 后台服务以 LocalSystem 运行")}
            else{backend(format!("{} for {}: {e}", if hdr.is_some(){"DuplicateOutput1 HDR"}else{"DuplicateOutput SDR"}, selected.monitor.name))}
        })?;
        let qpc_frequency = qpc_frequency();
        let diagnostics = crate::capture_diagnostics::requested(
            std::env::var("ECLIPSE_CONTINUOUS_TRACE").ok().as_deref(),
            std::env::var("ECLIPSE_CAPTURE_DIAGNOSTIC").ok().as_deref(),
        ).then(|| crate::capture_diagnostics::Recorder::new(qpc_now(), qpc_frequency,
            unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }, crate::capture_diagnostics::CAPACITY));
        let mut capture = Self {
            diagnostics,
            cursor:Default::default(),
            pointer: Default::default(),
            source: selected.monitor,
            identity,
            mapping,
            rotation: selected.rotation,
            last: None,
            initial_hdr: None,
            cpu_fallback: false,
            source_frames: Default::default(),
            present_info: None,
            accumulated_frames: 0,
            qpc_frequency,
            started: Instant::now(),
            staging: None,
            gdi_upload: None,
            capture_pool: None,
            gpu: false,
            overlap:false,
            encode_device:None,
            hdr,
            display_hdr_active: hdr_output.is_some(),
            allow_hdr:allow_hdr && selected.rotation==Rotation::None,
            adapter_vendor,
            duplication: Some(duplication),
            recovery: Default::default(),
            retry_at: Instant::now(),
            context,
            device,
        };
        if capture.hdr.is_some() {
            capture.prepare_hdr()?;
        }
        Ok(capture)
    }
    fn timestamp(&self) -> Timestamp {
        Timestamp(self.started.elapsed().as_micros().min(u64::MAX as u128) as u64)
    }
    fn output_rect(&self) -> crate::DesktopRect {
        crate::DesktopRect {
            x: self.source.x,
            y: self.source.y,
            width: self.source.width,
            height: self.source.height,
        }
    }
    fn update_cursor(&mut self,duplication:&IDXGIOutputDuplication,frame:&DXGI_OUTDUPL_FRAME_INFO) {
        let previous=self.cursor.snapshot();
        let position=if frame.LastMouseUpdateTime!=0 {
            frame.PointerPosition.Visible.as_bool().then_some([frame.PointerPosition.Position.x,frame.PointerPosition.Position.y])
        }else{previous.position};
        let mut shape=None;
        if frame.PointerShapeBufferSize>0 || (position.is_some()&&previous.shape.is_none()) {
            let mut size=frame.PointerShapeBufferSize.max(4096);
            for _ in 0..2 {
                if size as usize>crate::cursor::MAX_BYTES {break;}
                let mut data=vec![0;size as usize];let mut needed=0;let mut info=DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                let result=unsafe{duplication.GetFramePointerShape(size,data.as_mut_ptr().cast(),&mut needed,&mut info)};
                if result.is_ok()&&needed<=size {
                    data.truncate(needed as usize);
                    let value=crate::cursor::Shape{description:crate::cursor::Description{kind:info.Type,width:info.Width,height:info.Height,pitch:info.Pitch,hotspot:[info.HotSpot.x,info.HotSpot.y]},data};
                    if value.valid(){shape=Some(value);}break;
                }
                if needed<=size {break;}size=needed;
            }
            if shape.is_none() {
                self.pointer = Default::default();
                self.cursor.clear();
                return;
            }
        }
        let desktop = [self.source.width, self.source.height];
        let position = self.pointer.reconcile(
            &previous, position, shape.as_ref().map(|s| s.description), frame.LastMouseUpdateTime,
        );
        self.cursor.update(desktop, position, shape);
        if frame.LastMouseUpdateTime > 0 && position.is_some() {
            self.pointer.bind(self.output_rect(), &self.cursor, observe_pointer);
        }
    }
    fn invalidate(&mut self) {
        self.pointer = Default::default();
        self.cpu_fallback=false;
        self.mapping.update(None);
        if let Some(observer) = &mut self.diagnostics {
            observer.retired(self.source_frames.snapshot(None), qpc_now(), "desktop_invalidated", self.duplication.is_some());
        }
        self.cursor.clear();
        if self.duplication.is_some() { self.source_frames.retire(); }
        self.last = None;
        self.initial_hdr = None;
        self.staging = None;
        self.gdi_upload = None;
        self.capture_pool = None;
        self.duplication = None;
        self.retry_at = Instant::now() + Duration::from_millis(100);
    }
    fn resume(&mut self) -> Result<(), CaptureError> {
        if Instant::now() < self.retry_at {
            return Err(CaptureError::Suspended("等待桌面切换完成".into()));
        }
        self.retry_at = Instant::now() + Duration::from_millis(100);
        let selected = self.current_output()?;
        let hdr = self.hdr.is_some();
        self.display_hdr_active = unrotated_hdr_output(&selected).is_some();
        if self.allow_hdr && hdr != self.display_hdr_active {
            // The stream format is fixed for this media generation. Reuse the
            // display-mode renewal to negotiate HDR again after a desktop switch.
            return Err(CaptureError::DisplayModeChanged);
        }
        self.reopen(selected, hdr)
    }
    fn current_output(&self) -> Result<Output, CaptureError> {
        let mut matches=outputs().map_err(|e|CaptureError::Suspended(e.to_string()))?
            .into_iter().filter(|output|output_identity(output).is_ok_and(|identity|identity==self.identity));
        let selected=matches.next().ok_or_else(||CaptureError::Suspended("等待原显示输出身份恢复".into()))?;
        // DISPLAYn may be renamed or reused while Windows applies topology.
        // Match the OS interface and adapter across the entire inventory.
        if matches.next().is_some(){return Err(CaptureError::Suspended("selected monitor identity is ambiguous".into()));}
        // Position and primary status are desktop metadata, not an encoded
        // pixel-mode change. Update their physical input mapping after renewal.
        if selected.monitor.width!=self.source.width || selected.monitor.height!=self.source.height || selected.rotation!=self.rotation {
            return Err(CaptureError::DisplayModeChanged);
        }
        Ok(selected)
    }
    fn reopen(&mut self, selected: Output, hdr: bool) -> Result<(), CaptureError> {
        self.duplication = Some(duplicate(&selected.output, &self.device, hdr).map_err(|error| {
            if self.recovery.retry(error.code(), true) {
                CaptureError::Suspended(format!("等待当前桌面 DuplicateOutput 恢复（{}）：{error}", self.source.name))
            } else {
                backend(format!("DuplicateOutput while reopening {}: {error}", self.source.name))
            }
        })?);
        self.source=selected.monitor;
        self.mapping.update(Some(crate::DesktopRect{x:self.source.x,y:self.source.y,width:self.source.width,height:self.source.height}));
        Ok(())
    }
    fn prepare_hdr(&mut self) -> Result<(), CaptureError> {
        // The monitor may advertise HDR while its desktop has no image for
        // Desktop Duplication, including an idle virtual display or lock screen.
        // Negotiate HDR only after acquiring real scRGB pixels for this desktop.
        self.gpu = true;
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match self.acquire(None) {
                Ok(Some(frame)) if frame.format == PixelFormat::ScRgb16 => {
                    self.initial_hdr = Some(frame);
                    self.gpu = false;
                    return Ok(());
                }
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) => break,
                Err(CaptureError::Suspended(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => return Err(error),
            }
        }

        let selected = self.current_output()?;
        self.invalidate();
        self.hdr = None;
        self.gpu = false;
        self.reopen(selected, false)?;
        tracing::info!(source=%self.source.name, "HDR desktop yielded no scRGB startup frame; negotiated SDR capture");
        Ok(())
    }
    fn remember_image(&mut self, frame: &RawFrame) {
        self.source_frames.new_frame(self.present_info, self.accumulated_frames);
        self.last = Some(frame.clone());
    }
    fn observe_delivery(&mut self, frame: &RawFrame, repeated: bool) {
        if let Some(observer) = &mut self.diagnostics {
            observer.returned(self.source_frames.snapshot(None), frame.pts.0, repeated);
        }
    }
    fn acquire(&mut self, bounded_wait:Option<Duration>) -> Result<Option<RawFrame>, CaptureError> {
        // Includes desktop rebind/reopen and release on all exit paths; restore
        // the caller rather than changing process-wide DPI or user settings.
        let _coordinates = uu_input::windows_desktop::PhysicalCoordinates::enter().map_err(backend)?;
        let changed = match uu_input::windows_desktop::sync_input_desktop() {
            Ok(changed) => changed,
            Err(error) => {
                self.invalidate();
                return Err(CaptureError::Suspended(
                    uu_input::windows_desktop::access_error(&error),
                ));
            }
        };
        if changed {
            self.invalidate();
        }
        if self.duplication.is_none() {
            self.resume()?;
        }
        let duplication = self.duplication.as_ref().unwrap().clone();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // The producer already paces each frame. Once a cached desktop exists,
        // poll for updates without adding another blocking wait to that interval.
        // Initial acquisition keeps a short wait to avoid spinning on an idle desktop.
        // An owner deadline probe may explicitly request a nonblocking check.
        let wait_ms = bounded_wait.map(|v|v.as_millis().min(16) as u32).unwrap_or_else(||if self.last.is_some()||self.cpu_fallback {0}else{5});
        let before = self.diagnostics.as_ref().and_then(|_| qpc_now());
        let acquired = unsafe { duplication.AcquireNextFrame(wait_ms, &mut info, &mut resource) };
        let after = self.diagnostics.as_ref().and_then(|_| qpc_now());
        let retry = acquired.as_ref().err().is_some_and(|error|self.recovery.retry(error.code(), false));
        if let Some(observer) = &mut self.diagnostics {
            use crate::capture_diagnostics::{Acquisition, Outcome};
            let (hresult, outcome) = match &acquired {
                Ok(()) if info.LastPresentTime == 0 && info.AccumulatedFrames == 0 => (0, Outcome::PointerOnly),
                Ok(()) => (0, Outcome::AcquiredNotReturned),
                Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => (error.code().0, Outcome::WaitTimeout),
                Err(error) if retry => (error.code().0, Outcome::Retired),
                Err(error) => (error.code().0, Outcome::Error),
            };
            observer.acquired(Acquisition { thread_id: unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
                qpc_before: before, qpc_after: after, timeout_ms: wait_ms, hresult, frame_info_valid: acquired.is_ok(),
                last_present_qpc: info.LastPresentTime, last_mouse_update_qpc: info.LastMouseUpdateTime,
                accumulated_frames: info.AccumulatedFrames, gpu: self.gpu, overlap: self.overlap,
                separate_encode_device: self.encode_device.is_some() }, outcome);
        }
        match acquired {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if retry => {
                self.invalidate();
                return Err(CaptureError::Suspended(format!("等待 AcquireNextFrame 重建（{}）：{e}", self.source.name)));
            }
            Err(e) => return Err(backend(format!("AcquireNextFrame for {}: {e}", self.source.name))),
        }
        // Every successful acquisition releases its frame, including all error paths.
        let _lease = FrameLease(duplication.clone());
        self.update_cursor(&duplication,&info);
        // AcquireNextFrame also reports pointer-only changes. Their resource
        // is not a new desktop image (some drivers expose the display's native
        // RGB10 surface here). Keep the last real image instead of inspecting
        // or submitting this resource as a BGRA video frame.
        if info.LastPresentTime == 0 && info.AccumulatedFrames == 0 {
            return Ok(None);
        }
        self.recovery.frame_ready();
        self.present_info = u64::try_from(info.LastPresentTime).ok().filter(|ticks| *ticks > 0)
            .filter(|_| self.qpc_frequency > 0)
            .map(|qpc_ticks| crate::frame_info::SourceTime { qpc_ticks, frequency_hz: self.qpc_frequency });
        self.accumulated_frames = info.AccumulatedFrames;
        let texture: ID3D11Texture2D = resource
            .ok_or_else(|| backend("frame resource unavailable"))?
            .cast()
            .map_err(backend)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        if !matches!(desc.Format,DXGI_FORMAT_B8G8R8A8_UNORM|DXGI_FORMAT_R16G16B16A16_FLOAT) {
            return Err(backend(format!("unsupported desktop surface format: format={}, size={}x{}, accumulated={}, present={}",desc.Format.0,desc.Width,desc.Height,info.AccumulatedFrames,info.LastPresentTime)));
        }
        if self.gpu && self.rotation == Rotation::None {
            if (desc.Width, desc.Height) != (self.source.width, self.source.height) {
                return Err(backend(format!("desktop layout changed: expected {}x{}, acquired {}x{}; reopen capture",self.source.width,self.source.height,desc.Width,desc.Height)));
            }
            let pts = self.timestamp();
            return self.gpu_snapshot(&texture,desc.Width,desc.Height,pts);
        }
        if self.encode_device.is_some(){return Err(backend("separate encode device requested but GPU capture is inactive"));}
        let mut needs_staging = true;
        if let Some(staging) = &self.staging {
            let mut old = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                staging.GetDesc(&mut old);
            }
            needs_staging = old.Width != desc.Width || old.Height != desc.Height || old.Format!=desc.Format;
        }
        if needs_staging {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .map_err(backend)?;
            }
            self.staging = Some(staging.ok_or_else(|| backend("staging surface unavailable"))?);
        }
        let staging = self
            .staging
            .as_ref()
            .ok_or_else(|| backend("staging surface unavailable"))?;
        unsafe {
            self.context.CopyResource(staging, &texture);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(backend)?;
        }
        let _mapped = MappedSurface {
            context: self.context.clone(),
            surface: staging.clone(),
        };
        let len = (mapped.RowPitch as usize)
            .checked_mul(desc.Height as usize)
            .filter(|n| *n <= 256 * 1024 * 1024)
            .ok_or_else(|| backend("desktop frame too large"))?;
        if mapped.pData.is_null() {
            return Err(backend("mapped desktop surface has no pixels"));
        }
        // D3D11 Map guarantees RowPitch bytes per row for the mapped texture.
        let data = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len) };
        if desc.Format==DXGI_FORMAT_R16G16B16A16_FLOAT {
            if self.rotation!=Rotation::None || desc.Width!=self.source.width || desc.Height!=self.source.height || mapped.RowPitch<desc.Width*8 {return Err(backend("HDR desktop CPU layout changed"));}
            let row=desc.Width as usize*8;let mut pixels=vec![0u8;row*desc.Height as usize];
            for y in 0..desc.Height as usize {pixels[y*row..(y+1)*row].copy_from_slice(&data[y*mapped.RowPitch as usize..y*mapped.RowPitch as usize+row]);}
            let frame=RawFrame{width:desc.Width,height:desc.Height,format:PixelFormat::ScRgb16,stride:desc.Width*8,data:pixels.into(),pts:self.timestamp(),gpu:false,dma_buf:None,d3d11:None};
            let mut bgra=uu_media::convert::hdr_frame_to_rgba(&frame,uu_media::color::YuvColor::Limited2020Pq,self.hdr.map_or(203.,|m|m.sdr_white_nits));
            for pixel in bgra.chunks_exact_mut(4){pixel.swap(0,2);}
            return Ok(Some(RawFrame{format:PixelFormat::Bgra8,stride:desc.Width*4,data:bgra.into(),..frame}));
        }
        let (width, height, data) = bgra_rows(
            data,
            desc.Width as usize,
            desc.Height as usize,
            mapped.RowPitch as usize,
            self.rotation,
        )?;
        if width != self.source.width as usize || height != self.source.height as usize {
            return Err(backend(format!("desktop layout changed: expected {}x{}, acquired {}x{}; reopen capture",self.source.width,self.source.height,width,height)));
        }
        Ok(Some(RawFrame {
            width: width as u32,
            height: height as u32,
            format: PixelFormat::Bgra8,
            stride: width as u32 * 4,
            data: data.into(),
            pts: self.timestamp(),
            gpu: false,
            dma_buf: None,
            d3d11: None,
        }))
    }
}
impl Capture for DxgiCapture {
    fn cursor(&self)->Option<crate::cursor::Stream>{Some(self.cursor.clone())}
    fn pace_until(&mut self, deadline: Instant) {
        self.pointer.pace(deadline, &self.mapping, self.output_rect(), &self.cursor, observe_pointer);
    }
    fn enable_separate_encode_device(&mut self)->Result<(),CaptureError>{
        if self.rotation!=Rotation::None || self.adapter_vendor!=0x1002{return Err(backend("separate capture requires unrotated AMD DXGI / native AMF"));}
        if self.encode_device.is_some(){return Err(backend("separate capture already configured"));}
        let capture=uu_media::encoder::InputDevice::from_d3d11(self.device.clone()).map_err(backend)?;
        self.encode_device=Some(capture.separate_on_same_adapter().map_err(backend)?);Ok(())
    }

    fn enable_overlap(&mut self)->Result<(),CaptureError> {
        if !self.gpu || self.cpu_fallback || self.rotation!=Rotation::None {return Err(backend("overlap requires same-adapter GPU capture without rotation"));}
        if !self.overlap {
            if let Some(observer) = &mut self.diagnostics {
                observer.retired(self.source_frames.snapshot(None), qpc_now(), "overlap_cache_reset", false);
            }
            self.overlap=true;self.last=None;self.capture_pool=None;
        }Ok(())
    }
    fn wait_updated_frame(&mut self,wait:Duration)->Result<Option<RawFrame>,CaptureError> {
        if !self.overlap || !self.gpu{return Err(backend("overlap GPU capture was not enabled"));}
        if let Some(frame)=self.acquire(Some(wait))? {
            self.remember_image(&frame);
            self.observe_delivery(&frame, false);
            Ok(Some(frame))
        } else {Ok(None)}
    }

    fn frame_info(&self)->Option<crate::frame_info::FrameInfo> {
        if self.cpu_fallback {return None;}
        self.source_frames.snapshot(qpc_now())
    }
    fn hdr_metadata(&self)->Option<uu_media::hdr::Metadata>{self.hdr}
    fn display_hdr_active(&self) -> bool { self.display_hdr_active }
    fn encoder_input_device(&self)->Option<uu_media::encoder::InputDevice> {
        self.encode_device.clone().or_else(||uu_media::encoder::InputDevice::from_d3d11(self.device.clone()).ok())
    }
    fn prefer_gpu(&mut self, enabled: bool, vendor: Option<u16>) {
        let enabled = enabled
            && self.rotation == Rotation::None
            && vendor.is_none_or(|v| v == self.adapter_vendor);
        if let Some(frame) = self.initial_hdr.take() {
            if enabled {
                // Preparation can prove GPU pixels before an encoder is
                // selected. Publish that image only after the caller opts in.
                self.gpu = true;
                self.remember_image(&frame);
                return;
            }
            self.capture_pool = None;
        }
        if self.gpu != enabled {
            if let Some(observer) = &mut self.diagnostics {
                observer.retired(self.source_frames.snapshot(None), qpc_now(), "gpu_mode_cache_reset", false);
            }
            self.last = None;
            self.capture_pool = None;
            self.gpu = enabled;
        }
    }
    fn resolution(&self) -> (u32, u32) {
        (self.source.width, self.source.height)
    }
    fn desktop_mapping(&self)->Option<crate::DesktopMapping>{Some(self.mapping.clone())}
    fn desktop_rect(&self) -> Option<crate::DesktopRect> {
        Some(self.output_rect())
    }
    fn next_frame(&mut self) -> Result<RawFrame, CaptureError> {
        if self.initial_hdr.take().is_some() {
            self.capture_pool = None;
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            if let Some(frame) = self.acquire(None)? {
                if self.cpu_fallback {
                    tracing::info!(source=%self.source.name,"DXGI image delivery resumed after CPU desktop capture");
                    self.cpu_fallback=false;
                }
                self.remember_image(&frame);
                self.observe_delivery(&frame, false);
                return Ok(frame);
            }
            if self.cpu_fallback {
                return self.cpu_frame();
            }
            if let Some(last) = &self.last {
                self.source_frames.repeated();
                let mut frame = last.clone();
                frame.pts = self.timestamp();
                self.observe_delivery(&frame, true);
                return Ok(frame);
            }
            if Instant::now() >= deadline {
                return self.cpu_frame();
            }
        }
    }
}
impl DxgiCapture {
    fn gpu_snapshot(&mut self,texture:&ID3D11Texture2D,width:u32,height:u32,pts:Timestamp)->Result<Option<RawFrame>,CaptureError> {
        if self.capture_pool.is_none() {
            let device=uu_media::encoder::InputDevice::from_d3d11(self.device.clone()).map_err(backend)?;
            self.capture_pool=Some(if let Some(encode)=&self.encode_device {uu_media::encoder::CapturePool::separate(device,encode.clone(),width,height)}else{uu_media::encoder::CapturePool::with_limit(device,width,height,if self.overlap{3}else{2})}.map_err(backend)?);
        }
        let frame=self.capture_pool.as_mut().unwrap().capture(texture,pts).map_err(backend)?;
        if frame.is_none(){if let Some(observer)=&mut self.diagnostics {observer.pool_busy();}}
        Ok(frame)
    }
    fn cpu_frame(&mut self)->Result<RawFrame,CaptureError> {
        // A valid duplication can indefinitely time out on an idle virtual
        // desktop. Read current SDR pixels rather than requiring user input to
        // produce the first frame. Keep probing duplication on every read.
        if self.hdr.is_some()||self.overlap||self.encode_device.is_some() {
            return Err(CaptureError::Suspended("等待当前桌面首帧；当前 GPU/HDR 模式不能使用 CPU 兼容采集".into()));
        }
        self.pointer = Default::default();
        let frame=match gdi::snapshot(&self.source,&self.identity.monitor_interface,self.timestamp(),&self.cursor) {
            Ok(frame)=>frame,
            Err(error)=>{self.invalidate();return Err(error);},
        };
        if !self.cpu_fallback {
            tracing::warn!(source=%self.source.name,"DXGI has no initial image; reading fresh CPU desktop images until it recovers");
            self.source_frames.retire();
            self.cpu_fallback=true;
        }
        // GDI reads have no compositor presentation timestamp. Do not invent
        // source-frame identity or end-to-end latency evidence for these reads.
        self.present_info=None;self.accumulated_frames=0;self.last=None;
        if !self.gpu {return Ok(frame);}
        // Keep the encoder's negotiated GPU input. The upload texture is
        // mutable; the existing bounded snapshot pool owns every published
        // image, just as it does for duplication textures.
        if self.gdi_upload.is_none() {
            let desc=D3D11_TEXTURE2D_DESC{Width:frame.width,Height:frame.height,MipLevels:1,ArraySize:1,Format:DXGI_FORMAT_B8G8R8A8_UNORM,SampleDesc:DXGI_SAMPLE_DESC{Count:1,Quality:0},Usage:D3D11_USAGE_DEFAULT,..Default::default()};
            unsafe{self.device.CreateTexture2D(&desc,None,Some(&mut self.gdi_upload)).map_err(backend)?;}
        }
        let texture=self.gdi_upload.as_ref().ok_or_else(||backend("CPU capture upload texture unavailable"))?.clone();
        unsafe{self.context.UpdateSubresource(&texture,0,None,frame.data.as_ptr().cast(),frame.stride,0);}
        self.gpu_snapshot(&texture,frame.width,frame.height,frame.pts)?
            .ok_or_else(||CaptureError::Suspended("等待 CPU 桌面图像的 GPU 快照槽位".into()))
    }
}
impl Drop for DxgiCapture {
    fn drop(&mut self) {
        self.mapping.update(None);
        self.cursor.clear();
        if let Some(observer) = self.diagnostics.take() {
            let _ = observer.write(&mut std::io::stderr().lock(), std::process::id(),
                unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }, std::thread::panicking());
        }
    }
}
/// Observe only on the existing duplication thread. Never rebind or import
/// coordinates from a different input desktop during the inter-frame wait.
fn observe_pointer() -> Option<crate::cursor::motion::Observation> {
    use uu_input::windows_desktop::{capture_desktop_active, PhysicalCoordinates};
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO, CURSOR_SHOWING};
    if !capture_desktop_active() {
        return None;
    }
    let _coordinates = PhysicalCoordinates::enter().ok()?;
    let mut cursor = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    let qpc = qpc_now()?;
    unsafe { GetCursorInfo(&mut cursor).ok()?; }
    if cursor.flags != CURSOR_SHOWING || !capture_desktop_active() {
        return None;
    }
    Some(crate::cursor::motion::Observation {
        handle: cursor.hCursor.0 as usize,
        screen: [cursor.ptScreenPos.x, cursor.ptScreenPos.y],
        qpc,
    })
}

fn qpc_now() -> Option<u64> {
    let mut value = 0;
    unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut value).ok()?; }
    u64::try_from(value).ok()
}
fn qpc_frequency() -> u64 {
    let mut value = 0;
    unsafe { if windows::Win32::System::Performance::QueryPerformanceFrequency(&mut value).is_err() { return 0; } }
    u64::try_from(value).unwrap_or(0)
}
struct FrameLease(IDXGIOutputDuplication);
impl Drop for FrameLease {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}
struct MappedSurface {
    context: ID3D11DeviceContext,
    surface: ID3D11Texture2D,
}
impl Drop for MappedSurface {
    fn drop(&mut self) {
        unsafe {
            self.context.Unmap(&self.surface, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_recovery_rebuilds_invalid_ownership_and_resets_only_on_a_real_frame() {
        let mut recovery=DuplicationRecovery::default();
        for _ in 0..3 { assert!(recovery.retry(DXGI_ERROR_INVALID_CALL,false)); }
        assert!(!recovery.retry(DXGI_ERROR_INVALID_CALL,false),"persistent invalid ownership must surface as an error");
        // Permission/desktop waits do not replenish the invalid-state budget.
        for _ in 0..20 { assert!(recovery.retry(windows::Win32::Foundation::E_ACCESSDENIED,true)); }
        assert!(!recovery.retry(DXGI_ERROR_INVALID_CALL,false));
        recovery.frame_ready();
        assert!(recovery.retry(DXGI_ERROR_INVALID_CALL,false));
    }

    #[test]
    fn desktop_recovery_preserves_normal_transition_waits_and_rejects_device_loss() {
        let mut recovery=DuplicationRecovery::default();
        for _ in 0..10 {
            for error in [DXGI_ERROR_ACCESS_LOST,DXGI_ERROR_SESSION_DISCONNECTED,DXGI_ERROR_UNSUPPORTED,DXGI_ERROR_NOT_CURRENTLY_AVAILABLE] {
                assert!(recovery.retry(error,false));assert!(recovery.retry(error,true));
            }
        }
        for error in [DXGI_ERROR_DEVICE_REMOVED,DXGI_ERROR_DEVICE_RESET,windows::Win32::Foundation::E_FAIL] {
            assert!(!recovery.retry(error,false));assert!(!recovery.retry(error,true));
        }
    }

    #[test]
    fn desktop_recovery_invalid_arguments_are_limited_to_duplication_reopen() {
        let mut recovery=DuplicationRecovery::default();
        assert!(!recovery.retry(windows::Win32::Foundation::E_INVALIDARG,false));
        assert!(recovery.retry(windows::Win32::Foundation::E_INVALIDARG,true));
        assert!(recovery.retry(DXGI_ERROR_INVALID_CALL,false));
        assert!(recovery.retry(windows::Win32::Foundation::E_INVALIDARG,true));
        assert!(!recovery.retry(DXGI_ERROR_INVALID_CALL,false));
    }

    #[test]
    #[ignore = "requires an interactive output; checks duplication geometry without acquiring desktop pixels"]
    fn capture_inventory_and_duplication_use_same_physical_geometry() {
        std::thread::spawn(|| {
            let capture=DxgiCapture::open_hdr(&CaptureSource::Primary,true).unwrap();
            let duplication=capture.duplication.as_ref().expect("active duplication is required");
            let desc=unsafe {duplication.GetDesc()};
            let (width,height)=match capture.rotation {
                Rotation::Clockwise90|Rotation::Clockwise270=>(desc.ModeDesc.Height,desc.ModeDesc.Width),
                _=>(desc.ModeDesc.Width,desc.ModeDesc.Height),
            };
            println!("capture={}x{} duplication={}x{}",capture.source.width,capture.source.height,width,height);
            assert_eq!((capture.source.width,capture.source.height),(width,height));
        }).join().unwrap();
    }
}

fn unrotated_hdr_output(output: &Output) -> Option<DXGI_OUTPUT_DESC1> {
    if output.rotation != Rotation::None { return None; }
    let desc = unsafe { output.output.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok()? };
    (desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020).then_some(desc)
}
fn output_hdr_metadata(desc: &DXGI_OUTPUT_DESC1) -> Option<uu_media::hdr::Metadata> {
    let metadata = uu_media::hdr::Metadata {
        primaries:[desc.RedPrimary,desc.GreenPrimary,desc.BluePrimary],white:desc.WhitePoint,
        min_nits:desc.MinLuminance,max_nits:desc.MaxLuminance,max_full_frame_nits:desc.MaxFullFrameLuminance,
        sdr_white_nits:uu_media::hdr::desktop_sdr_white(&desc.DeviceName),
    }.with_display_defaults();
    metadata.valid().then_some(metadata)
}
fn duplicate(output:&IDXGIOutput,device:&ID3D11Device,hdr:bool)->windows::core::Result<IDXGIOutputDuplication> {
    unsafe {
        if hdr {output.cast::<IDXGIOutput5>()?.DuplicateOutput1(device,0,&[DXGI_FORMAT_R16G16B16A16_FLOAT,DXGI_FORMAT_B8G8R8A8_UNORM])}
        else{output.cast::<IDXGIOutput1>()?.DuplicateOutput(device)}
    }
}

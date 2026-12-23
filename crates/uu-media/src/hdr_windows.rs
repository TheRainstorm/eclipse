//! Native FP16 presentation surface. The caller owns the window and GL thread.
use std::{
    ffi::{c_char, c_void, CStr},
    ptr::NonNull,
};
unsafe extern "C" {
    fn eclipse_hdr_present_open(hwnd: *mut c_void, error: *mut c_char, len: usize) -> *mut c_void;
    fn eclipse_hdr_present_close(value: *mut c_void);
    fn eclipse_hdr_present_device(value: *mut c_void) -> *mut c_void;
    fn eclipse_hdr_present_texture(value: *mut c_void) -> *mut c_void;
    fn eclipse_hdr_present_resize(
        value: *mut c_void,
        w: u32,
        h: u32,
        error: *mut c_char,
        len: usize,
    ) -> i32;
    fn eclipse_hdr_present_info(value: *mut c_void, hdr: *mut i32, white: *mut f32);
    fn eclipse_hdr_present_deactivate(value: *mut c_void, error: *mut c_char, len: usize) -> i32;
    fn eclipse_hdr_present_admit(value: *mut c_void, vsync: i32, error: *mut c_char, len: usize) -> i32;
    fn eclipse_hdr_present_frame(
        value: *mut c_void,
        vsync: i32,
        error: *mut c_char,
        len: usize,
    ) -> i32;
    fn eclipse_hdr_desktop_white(name: *const u16) -> f32;
}
fn message(error: &[c_char]) -> String {
    unsafe { CStr::from_ptr(error.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}
pub struct Presentation(NonNull<c_void>);
impl Presentation {
    /// The HWND and its owning UI thread must outlive this surface.
    pub unsafe fn new(hwnd: *mut c_void) -> Result<Self, String> {
        let mut error = [0; 1024];
        let raw = unsafe { eclipse_hdr_present_open(hwnd, error.as_mut_ptr(), error.len()) };
        NonNull::new(raw).map(Self).ok_or_else(|| message(&error))
    }
    pub fn device_ptr(&self) -> *mut c_void {
        unsafe { eclipse_hdr_present_device(self.0.as_ptr()) }
    }
    pub fn texture_ptr(&self) -> *mut c_void {
        unsafe { eclipse_hdr_present_texture(self.0.as_ptr()) }
    }
    /// The previous texture must be unregistered from WGL before resizing.
    pub fn resize(&mut self, size: [u32; 2]) -> Result<(), String> {
        let mut error = [0; 1024];
        if unsafe {
            eclipse_hdr_present_resize(
                self.0.as_ptr(),
                size[0],
                size[1],
                error.as_mut_ptr(),
                error.len(),
            )
        } == 0
        {
            Ok(())
        } else {
            Err(message(&error))
        }
    }
    pub fn info(&self) -> (bool, f32) {
        let mut hdr = 0;
        let mut white = 80.;
        unsafe {
            eclipse_hdr_present_info(self.0.as_ptr(), &mut hdr, &mut white);
        }
        (hdr != 0, white)
    }
    pub fn deactivate(&mut self) -> Result<(), String> {
        let mut error = [0; 1024];
        if unsafe {
            eclipse_hdr_present_deactivate(self.0.as_ptr(), error.as_mut_ptr(), error.len())
        } == 0
        {
            Ok(())
        } else {
            Err(message(&error))
        }
    }
    /// Zero-wait admission before any GL/WGL frame work. A credit is retained
    /// for the existing Present call; this never submits or acknowledges video.
    pub fn prepare_frame(&mut self, vsync: bool) -> Result<bool, String> {
        let mut error = [0; 1024];
        match unsafe { eclipse_hdr_present_admit(self.0.as_ptr(), vsync.into(), error.as_mut_ptr(), error.len()) } {
            0 => Ok(true), 2 => Ok(false), _ => Err(message(&error)),
        }
    }
    pub fn present(&mut self, vsync: bool) -> Result<super::PresentOutcome, String> {
        let mut error = [0; 1024];
        match unsafe {
            eclipse_hdr_present_frame(
                self.0.as_ptr(),
                vsync.into(),
                error.as_mut_ptr(),
                error.len(),
            )
        } { 0 => Ok(super::PresentOutcome::Presented), 2 => Ok(super::PresentOutcome::Deferred), _ => Err(message(&error)) }
    }
}
impl Drop for Presentation {
    fn drop(&mut self) {
        unsafe {
            eclipse_hdr_present_close(self.0.as_ptr());
        }
    }
}
pub fn desktop_sdr_white(name: &[u16]) -> f32 {
    let mut value = name.to_vec();
    if value.last() != Some(&0) {
        value.push(0);
    }
    unsafe { eclipse_hdr_desktop_white(value.as_ptr()) }
}

unsafe extern "C" {
    fn eclipse_native_present_deactivate(value:*mut c_void,error:*mut c_char,len:usize)->i32;
    fn eclipse_native_present_info(value:*mut c_void,hdr:*mut i32,white:*mut f32);
    fn eclipse_native_present_open(hwnd:*mut c_void,error:*mut c_char,len:usize)->*mut c_void;
    fn eclipse_native_present_close(value:*mut c_void);
    fn eclipse_native_present_device(value:*mut c_void)->*mut c_void;
    fn eclipse_native_present_texture(value:*mut c_void,index:u32)->*mut c_void;
    fn eclipse_native_present_resize(value:*mut c_void,w:u32,h:u32,error:*mut c_char,len:usize)->i32;
    fn eclipse_native_present_admit(value:*mut c_void,vsync:i32,error:*mut c_char,len:usize)->i32;
    fn eclipse_native_present_begin(value:*mut c_void);
    fn eclipse_native_present_debug(value:*mut c_void,enabled:i32,hdr:i32,white:f32);
    fn eclipse_native_present_debug_pixels(value:*mut c_void,data:*mut u16,capacity:usize,w:*mut u32,h:*mut u32,serial:*mut u64)->usize;
    fn eclipse_native_present_image(value:*mut c_void,id:u64,handles:*const *mut c_void,ready:u64,consumed:u64,rect:*const f32,hdr:i32,white:f32,levels:*const f32,coeff:*const f32,bounds:*const f32,error:*mut c_char,len:usize)->i32;
    fn eclipse_native_present_cursor(value:*mut c_void,w:u32,h:u32,alpha:*const u8,xored:*const u8,error:*mut c_char,len:usize)->i32;
    fn eclipse_native_present_cursor_position(value:*mut c_void,rect:*const f32);
    fn eclipse_native_present_frame(value:*mut c_void,index:u32,vsync:i32,unchanged:i32,submitted:*mut u64,error:*mut c_char,len:usize)->i32;
    fn eclipse_native_present_observe(value:*mut c_void,enabled:i32);
    fn eclipse_native_present_observation(value:*mut c_void,observation:*mut super::RawPresentObservation,size:usize)->i32;
    fn eclipse_native_present_enhance(value:*mut c_void,params:*const crate::enhance::CppEnhanceParams);
    fn eclipse_native_present_enhance_status(value:*mut c_void,status:*mut crate::enhance::CppEnhanceStatus);
}
/// D3D video and GL UI share the final scRGB composition; no video WGL import.
/// All methods run on the owning native window's rendering thread.
pub struct NativePresentation(NonNull<c_void>);
impl NativePresentation {
    pub unsafe fn new(hwnd:*mut c_void)->Result<Self,String>{let mut e=[0;1024];NonNull::new(eclipse_native_present_open(hwnd,e.as_mut_ptr(),e.len())).map(Self).ok_or_else(||message(&e))}
    pub fn device_ptr(&self)->*mut c_void{unsafe{eclipse_native_present_device(self.0.as_ptr())}}
    pub fn texture_ptr(&self,index:u32)->*mut c_void{unsafe{eclipse_native_present_texture(self.0.as_ptr(),index)}}
    pub fn resize(&mut self,size:[u32;2])->Result<(),String>{let mut e=[0;1024];if unsafe{eclipse_native_present_resize(self.0.as_ptr(),size[0],size[1],e.as_mut_ptr(),e.len())}==0{Ok(())}else{Err(message(&e))}}
    pub fn prepare_frame(&mut self,vsync:bool)->Result<bool,String>{
        let mut error=[0;1024];
        match unsafe{eclipse_native_present_admit(self.0.as_ptr(),vsync.into(),error.as_mut_ptr(),error.len())}{0=>Ok(true),2=>Ok(false),_=>Err(message(&error))}
    }
    pub fn begin(&mut self){unsafe{eclipse_native_present_begin(self.0.as_ptr());}}
    pub fn info(&self)->(bool,f32){let mut hdr=0;let mut white=80.;unsafe{eclipse_native_present_info(self.0.as_ptr(),&mut hdr,&mut white);} (hdr!=0,white)}
    /// Existing callers offer preconverted RGB. Only the transfer function
    /// matters for RGB textures; the shader ignores YUV levels and matrix.
    pub fn image(&mut self,id:u64,handles:[usize;3],ready:u64,consumed:u64,rect:[f32;4],hdr:bool,white:f32)->Result<(),String>{
        use crate::color::YuvColor;
        let color = if hdr { YuvColor::Limited2020Pq } else { YuvColor::default() };
        self.image_with_color(id, handles, ready, consumed, rect, color, white, None)
    }

    /// Pass the color metadata from the same publication as the ready fence.
    /// Supply a physical [left, top, right, bottom] only if the rest of the
    /// overlay is known to be transparent. None samples the entire layer.
    pub fn image_with_color(
        &mut self, id: u64, handles: [usize; 3], ready: u64, consumed: u64,
        rect: [f32; 4], color: crate::color::YuvColor, white: f32,
        overlay_bounds: Option<[f32; 4]>,
    ) -> Result<(), String> {
        let (levels, coeff) = color.shader_conversion(false);
        let handles = handles.map(|h| h as *mut c_void);
        let mut error = [0; 1024];
        let status = unsafe {
            eclipse_native_present_image(
                self.0.as_ptr(), id, handles.as_ptr(), ready, consumed, rect.as_ptr(),
                i32::from(color.hdr()), white, levels.as_ptr(), coeff.as_ptr(),
                overlay_bounds.as_ref().map_or(std::ptr::null(), |b| b.as_ptr()),
                error.as_mut_ptr(), error.len(),
            )
        };
        if status == 0 { Ok(()) } else { Err(message(&error)) }
    }
    pub fn cursor(&mut self,size:[u32;2],alpha:&[u8],xored:&[u8])->Result<(),String>{
        if size.iter().any(|v|*v==0||*v>512)||alpha.len()!=size[0] as usize*size[1] as usize*4||xored.len()!=alpha.len(){return Err("invalid native cursor pixels".into());}
        let mut e=[0;1024];if unsafe{eclipse_native_present_cursor(self.0.as_ptr(),size[0],size[1],alpha.as_ptr(),xored.as_ptr(),e.as_mut_ptr(),e.len())}==0{Ok(())}else{Err(message(&e))}
    }
    pub fn cursor_position(&mut self,rect:Option<[f32;4]>){unsafe{eclipse_native_present_cursor_position(self.0.as_ptr(),rect.as_ref().map_or(std::ptr::null(),|r|r.as_ptr()));}}
    pub fn present(&mut self,index:u32,vsync:bool,submitted:&mut u64)->Result<super::PresentOutcome,String>{self.present_if_changed(index,vsync,submitted,false)}
    /// Unchanged reuses a successful composition without reading/signalling its
    /// image. Deferred has not presented; `submitted` still returns any GPU read
    /// already queued before a nonblocking Present reported a busy driver.
    pub fn present_if_changed(&mut self,index:u32,vsync:bool,submitted:&mut u64,unchanged:bool)->Result<super::PresentOutcome,String>{
        let mut e=[0;1024];
        match unsafe{eclipse_native_present_frame(self.0.as_ptr(),index,i32::from(vsync),i32::from(unchanged),submitted,e.as_mut_ptr(),e.len())}{0=>Ok(super::PresentOutcome::Presented),1=>Ok(super::PresentOutcome::Unchanged),2=>Ok(super::PresentOutcome::Deferred),_=>Err(message(&e))}
    }
    /// Negotiated E2E receipts or explicit raw profiling. Disabled means no
    /// QPC/statistics query calls; consumers share this single observation.
    pub fn observe_presents(&mut self,enabled:bool){unsafe{eclipse_native_present_observe(self.0.as_ptr(),i32::from(enabled));}}
    /// Raw submission/statistics evidence; never a display completion receipt.
    pub fn take_present_observation(&mut self)->Option<super::RawPresentObservation>{
        let mut raw=super::RawPresentObservation::default();
        let result=unsafe{eclipse_native_present_observation(self.0.as_ptr(),&mut raw,std::mem::size_of::<super::RawPresentObservation>())};
        (result==1&&raw.valid_layout()).then_some(raw)
    }
    /// Generated-pixel diagnostics; this does not change desktop HDR settings.
    pub fn inspect_pixels(&mut self,enabled:bool,color:Option<(bool,f32)>){unsafe{eclipse_native_present_debug(self.0.as_ptr(),i32::from(enabled),color.map_or(-1,|v|i32::from(v.0)),color.map_or(0.,|v|v.1));}}
    pub fn inspected_pixels(&self)->Option<([u32;2],u64,Vec<u16>)>{
        let(mut w,mut h,mut serial)=(0,0,0);let size=unsafe{eclipse_native_present_debug_pixels(self.0.as_ptr(),std::ptr::null_mut(),0,&mut w,&mut h,&mut serial)};
        if size==0||w>2048||h>2048||size!=w as usize*h as usize*4{return None;}
        let mut pixels=vec![0;size];unsafe{eclipse_native_present_debug_pixels(self.0.as_ptr(),pixels.as_mut_ptr(),size,&mut w,&mut h,&mut serial);}
        Some(([w,h],serial,pixels))
    }
    pub fn deactivate(&mut self)->Result<(),String>{let mut e=[0;1024];if unsafe{eclipse_native_present_deactivate(self.0.as_ptr(),e.as_mut_ptr(),e.len())}==0{Ok(())}else{Err(message(&e))}}
    pub fn set_enhance(&mut self, params: crate::enhance::CppEnhanceParams) {
        unsafe { eclipse_native_present_enhance(self.0.as_ptr(), &params); }
    }
    pub fn enhance_status(&self) -> crate::enhance::CppEnhanceStatus {
        let mut status = crate::enhance::CppEnhanceStatus::default();
        unsafe { eclipse_native_present_enhance_status(self.0.as_ptr(), &mut status); }
        status
    }
}
impl Drop for NativePresentation{fn drop(&mut self){unsafe{eclipse_native_present_close(self.0.as_ptr());}}}

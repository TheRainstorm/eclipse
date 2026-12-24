#[cfg(windows)]
#[path = "video_d3d11.rs"]
mod d3d11_renderer;
#[cfg(target_os = "linux")]
#[path = "video_dma_buf.rs"]
mod dma_buf_renderer;
#[path = "video_timing.rs"]
mod video_timing;
use uu_core::frame_continuity;
pub use frame_continuity::Snapshot as ContinuitySnapshot;
#[path = "video_cursor.rs"]
mod video_cursor;
#[path="video_frame_observation.rs"]
pub(crate) mod frame_observation;
#[path="video_present_trace.rs"]
#[cfg(any(windows,test))]
pub(crate) mod present_trace;
#[path="video_dxgi_receipt.rs"]
#[cfg(any(windows,test))]
pub(crate) mod dxgi_receipt;
use frame_observation::FrameObservation;

// Upload decoded planes directly. No per-pixel ColorImage or CPU YUV conversion.
// EGL-capable Linux clients may import leased DMA-BUF planes directly.
use eframe::{
    egui,
    glow::{self, HasContext},
};
use std::sync::{Arc, Mutex};
use uu_core::display_frames::{DisplayImage, PixelFormat, RawFrame, YuvColor};

#[cfg(windows)]
pub(crate) fn record_presenter_failure(ctx:&egui::Context,stats:&uu_core::media::MediaStats,error:&str){
    let epoch=stats.native_media_epoch.load(std::sync::atomic::Ordering::Acquire);
    let reason=error.chars().take(512).collect::<String>();let signature=(epoch,reason.clone());
    let key=egui::Id::new(("native-video-failure",ctx.viewport_id()));
    let changed=ctx.data_mut(|d|{let changed=d.get_temp::<(u64,String)>(key).as_ref()!=Some(&signature);if changed{d.insert_temp(key,signature);}changed});
    if changed{stats.diagnostics.record(serde_json::json!({"event":"native_video_fallback","phase":"presenter_create","kind":"backend_error","reason":reason,"actual_size":stats.res(),"media_epoch":epoch}));}
}

#[cfg(windows)]
#[path="video_native_source.rs"]
mod native_source;
#[cfg(any(windows,test))]
#[path="video_native_scale.rs"]
mod native_scale;
#[cfg(any(windows,test))]
#[path="video_native_capacity.rs"]
mod native_capacity;
#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct NativeImage {
    pub color: YuvColor,
    pub id:u64,pub handles:[usize;3],pub ready:u64,
    pub consumed:Arc<std::sync::atomic::AtomicU64>,pub valid:Arc<std::sync::atomic::AtomicBool>,
    pub rect:[f32;4],pub source_white:f32,pub cursor:Option<uu_core::native_cursor::Snapshot>,
    pub observation:Option<FrameObservation>,
    pub enhance: uu_core::video_enhance::CppEnhanceParams,
    pub enhance_status: Arc<Mutex<uu_core::video_enhance::CppEnhanceStatus>>,
    layout: native_scale::Layout,
}
/// Late-latch latest same-source decoded frame before native GPU conversion.
/// Set `ECLIPSE_EXPERIMENT_LATE_LATCH=0` to force the legacy early-take path.
pub(super) fn late_latch_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(windows)
        && *ENABLED
            .get_or_init(|| std::env::var("ECLIPSE_EXPERIMENT_LATE_LATCH").as_deref() != Ok("0"))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FgPhase {
    /// Immediately after new source frame F_N arrives: show F_{N-1} (`fg_blend = 0.0`).
    ShowPrev,
    /// Midpoint between F_{N-1} and F_N: show interpolated F_{N-0.5} (`fg_blend = 0.5`).
    ShowMid,
    /// No new source arrived after 1.15x interval (static desktop): settle on F_N (`fg_blend = 1.0`).
    ShowCurr,
}

struct FrameGenPacer {
    last_source_at: Option<std::time::Instant>,
    interval_ema: std::time::Duration,
    phase: FgPhase,
}
impl Default for FrameGenPacer {
    fn default() -> Self {
        Self {
            last_source_at: None,
            interval_ema: std::time::Duration::from_micros(16_667),
            phase: FgPhase::ShowCurr,
        }
    }
}
impl FrameGenPacer {
    fn on_source_frame(&mut self, now: std::time::Instant) {
        if let Some(prev) = self.last_source_at {
            let dt = now.saturating_duration_since(prev);
            if dt >= std::time::Duration::from_millis(4) && dt <= std::time::Duration::from_millis(120) {
                let ema_us = (self.interval_ema.as_micros() as f64 * 0.75
                    + dt.as_micros() as f64 * 0.25) as u64;
                self.interval_ema = std::time::Duration::from_micros(ema_us.clamp(4_000, 100_000));
            }
        }
        self.last_source_at = Some(now);
        // Strictly monotonic: new frame F_N enters history[curr], so we present F_{N-1} first,
        // then F_{N-0.5} at half-interval, then settle to F_N if the stream pauses.
        self.phase = FgPhase::ShowPrev;
    }

    /// Returns `(fg_blend, optional_repaint_delay)` for the current timestamp.
    fn step(
        &mut self,
        now: std::time::Instant,
        mode: uu_core::video_enhance::FrameGenMode,
        max_fps: u32,
    ) -> (f32, Option<std::time::Duration>) {
        let min_interval = std::time::Duration::from_secs_f64(1.0 / max_fps.clamp(60, 240) as f64);
        let adaptive_skip = mode == uu_core::video_enhance::FrameGenMode::Adaptive
            && self.interval_ema <= min_interval.mul_f32(1.1);
        if adaptive_skip {
            self.phase = FgPhase::ShowCurr;
            return (1.0, None);
        }
        let Some(last) = self.last_source_at else {
            return (1.0, None);
        };
        let half = (self.interval_ema / 2).max(min_interval);
        let settle = self.interval_ema.mul_f32(1.15).max(half + min_interval);
        let elapsed = now.saturating_duration_since(last);

        match self.phase {
            FgPhase::ShowPrev => {
                if elapsed >= settle {
                    self.phase = FgPhase::ShowCurr;
                    (1.0, None)
                } else if elapsed >= half.mul_f32(0.80) {
                    self.phase = FgPhase::ShowMid;
                    let wait = settle.saturating_sub(elapsed).max(std::time::Duration::from_millis(1));
                    (0.5, Some(wait))
                } else {
                    let wait = half.saturating_sub(elapsed).max(std::time::Duration::from_millis(1));
                    (0.0, Some(wait))
                }
            }
            FgPhase::ShowMid => {
                if elapsed >= settle {
                    self.phase = FgPhase::ShowCurr;
                    (1.0, None)
                } else {
                    let wait = settle.saturating_sub(elapsed).max(std::time::Duration::from_millis(1));
                    (0.5, Some(wait))
                }
            }
            FgPhase::ShowCurr => (1.0, None),
        }
    }
}

pub struct VideoTexture {
    continuity:Mutex<frame_continuity::Continuity>,
    cursor:Mutex<Option<uu_core::native_cursor::Snapshot>>,
    fallback_cursor:Mutex<video_cursor::Fallback>,
    fg_pacer: Mutex<FrameGenPacer>,
    enhance_status: Arc<Mutex<uu_core::video_enhance::CppEnhanceStatus>>,
    size: [usize; 2],
    gpu: Option<Arc<Mutex<Planes>>>,
    fallback: Option<egui::TextureHandle>,
    fallback_pixels:Option<Arc<egui::ColorImage>>,
    fallback_observation:Option<FrameObservation>,
    source_white_nits:f32,
}
pub fn enable_gpu_video(gl: &glow::Context) {
    #[cfg(target_os = "linux")]
    dma_buf_renderer::enable(gl);
    #[cfg(windows)]
    d3d11_renderer::enable(gl);
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = gl;
}
impl VideoTexture {
    pub fn new(ctx: &egui::Context, gl: Option<&Arc<glow::Context>>, image: DisplayImage) -> Self {
        Self::new_with_observation(ctx,gl,image,None,uu_core::display_frames::hdr::DEFAULT_SDR_WHITE_NITS)
    }
    pub fn new_observed(ctx:&egui::Context,gl:Option<&Arc<glow::Context>>,image:DisplayImage,stats:&Arc<uu_core::media::MediaStats>,frozen:Option<uu_core::display_frames::DecodedObservation>,source_white_nits:f32)->Self {
        let observation=FrameObservation::new(stats,&image,frozen);
        Self::new_with_observation(ctx,gl,image,observation,source_white_nits)
    }
    fn new_with_observation(ctx:&egui::Context,gl:Option<&Arc<glow::Context>>,image:DisplayImage,observation:Option<FrameObservation>,source_white_nits:f32)->Self {
        let enhance_status = Arc::new(Mutex::new(uu_core::video_enhance::CppEnhanceStatus::default()));
        let gpu = gl.and_then(|gl| match unsafe { Planes::new(gl.clone(), enhance_status.clone()) } {
            Ok(p) => Some(Arc::new(Mutex::new(p))),
            Err(e) => {
                eprintln!("planar video renderer unavailable, using RGBA: {e}");
                None
            }
        });
        let mut texture = Self {
            continuity:Mutex::new(Default::default()),
            cursor:Mutex::new(None),fallback_cursor:Mutex::new(Default::default()),
            fg_pacer: Mutex::new(FrameGenPacer::default()),
            enhance_status,
            size: [0, 0],
            gpu,
            fallback: None,
            fallback_pixels:None,
            fallback_observation:None,
            source_white_nits,
        };
        texture.set_with_observation(ctx, image,observation);
        texture
    }
    #[cfg(windows)]
    pub fn set_frame_latch(&self, latch: uu_core::display_frames::FrameLatch) {
        if let Some(gpu) = &self.gpu {
            gpu.lock().unwrap().latch = Some(latch);
        }
    }
    pub fn late_latch_diagnostics(&self) -> Option<serde_json::Value> {
        #[cfg(windows)]
        if let Some(gpu) = &self.gpu {
            let gpu = gpu.lock().unwrap();
            return Some(
                serde_json::json!({"enabled":late_latch_enabled(),"attempts":gpu.latch_counts[0],"replaced":gpu.latch_counts[1]}),
            );
        }
        None
    }
    pub fn set_continuity_active(&self,active:bool,fps:u32){self.continuity.lock().unwrap().set_active(active,fps);}
    pub fn clear_continuity(&self){self.continuity.lock().unwrap().clear();}
    pub fn record_new_image(&self){self.continuity.lock().unwrap().submit(std::time::Instant::now());}
    pub fn continuity(&self)->Option<ContinuitySnapshot>{self.continuity.lock().unwrap().snapshot(std::time::Instant::now())}
    pub fn continuity_window(&self,seconds:u64)->Option<ContinuitySnapshot>{self.continuity.lock().unwrap().snapshot_window(std::time::Instant::now(),seconds)}
    pub fn set(&mut self, ctx: &egui::Context, image: DisplayImage) {
        self.set_with_observation(ctx,image,None)
    }
    /// Call on the owner UI thread even for hidden views or stalled decoders.
    /// This queries a fence only; it does not require a current GL context.
    #[cfg(windows)]
    pub fn poll_decoder_leases(&self,ctx:&egui::Context,viewport:egui::ViewportId) {
        let Some(gpu)=&self.gpu else{return;};
        let mut state=gpu.lock().unwrap();
        let Some(source)=state.native.as_mut() else{return;};
        match source.poll_completion() {
            Ok(Some(retry))=>native_capacity::request_retry(ctx,viewport,retry),
            Ok(None)=>{},
            Err(error)=>Planes::record_native(state.native_last.as_ref().and_then(|frame|frame.2.as_ref()),serde_json::json!({
                "event":"native_video_completion_failed","phase":error.phase,"kind":error.kind,"leases":error.leases})),
        }
    }
    pub fn set_observed(&mut self,ctx:&egui::Context,image:DisplayImage,stats:&Arc<uu_core::media::MediaStats>,frozen:Option<uu_core::display_frames::DecodedObservation>,source_white_nits:f32) {
        self.source_white_nits = source_white_nits;
        let observation=FrameObservation::new(stats,&image,frozen);
        self.set_with_observation(ctx,image,observation)
    }
    fn set_with_observation(&mut self,ctx:&egui::Context,image:DisplayImage,observation:Option<FrameObservation>) {
        {
            let now = std::time::Instant::now();
            self.fg_pacer.lock().unwrap().on_source_frame(now);
        }
        if let DisplayImage::Decoded(_, frame, color) = &image {
            if let Some(gpu) = &self.gpu {
                if valid(frame) || (frame.gpu && frame.is_consistent()) {
                    let mut state=gpu.lock().unwrap();
                    // Normalized 16-bit planes require EXT_texture_norm16 on
                    // GLES. Desktop GL supports them; other GLES clients use
                    // explicit CPU tone mapping rather than an invalid upload.
                    let supported = frame.d3d11.is_some()
                        || frame.format != PixelFormat::P010
                        || !state.gl.version().is_embedded
                        || state.gl.supported_extensions().contains("GL_EXT_texture_norm16");
                    if supported {
                        self.size = [frame.width as usize, frame.height as usize];
                        state.pending = Some((frame.clone(), *color,observation));
                        return;
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        let image = match image {
            DisplayImage::Decoded(track, mut frame, color) if frame.gpu => {
                if let Err(error) = dma_buf_renderer::recover_frame(&mut frame) {
                    eprintln!("DMA-BUF download for CPU display failed: {error}");
                    return;
                }
                DisplayImage::Decoded(track, frame, color)
            }
            other => other,
        };
        if let DisplayImage::Decoded(_, frame, _) = &image {
            if frame.gpu {
                uu_core::display_frames::dma_buf::set_rendering(false);
                uu_core::display_frames::d3d11_frame::set_rendering(false);
                self.size = [frame.width as usize, frame.height as usize];
                return; // The next decoded frame uses CPU storage; never read a GPU handle as pixels.
            }
        }
        // An early legacy frame must not permanently disable planar rendering.
        if let Some(gpu) = &self.gpu {
            let mut gpu = gpu.lock().unwrap();
            gpu.size = [0, 0];
            gpu.layout = None;
            gpu.pending = None;
        }
        let (_, w, h, rgba) = image.into_rgba_with_white(self.source_white_nits);
        self.size = [w as usize, h as usize];
        let image = Arc::new(egui::ColorImage::from_rgba_unmultiplied(self.size, &rgba));
        self.fallback_pixels=Some(image.clone());
        self.fallback_observation=observation;
        match &mut self.fallback {
            Some(t) => t.set(egui::ImageData::Color(image), egui::TextureOptions::LINEAR),
            None => {
                self.fallback =
                    Some(ctx.load_texture("remote-fallback", egui::ImageData::Color(image), egui::TextureOptions::LINEAR))
            }
        }
    }
    /// Identity of these exact fallback pixels, retained for a future GL/UI
    /// submission observer. Absence never triggers a lookup of newer inputs.
    #[allow(dead_code)]
    pub(crate) fn fallback_frame_identity(&self)->Option<frame_observation::FrameIdentity> {
        self.fallback_observation.as_ref()?.current_identity()
    }
    #[allow(
        dead_code,
        reason = "Used by the separately built video_renderer_probe example"
    )]
    pub fn uses_planar_renderer(&self) -> bool {
        self.gpu.is_some()
    }
    pub fn render_path(&self) -> &'static str {
        #[cfg(windows)]
        if self.gpu.as_ref().is_some_and(|g|g.lock().unwrap().native_active){return "d3d11-native-gpu";}
        match &self.gpu {
            Some(gpu) if gpu.lock().unwrap().d3d_active => "d3d11-wgl-gpu",
            Some(gpu) if gpu.lock().unwrap().dma_active => "dma-buf-egl",
            Some(_) => "cpu-planar-upload",
            None => "cpu-rgba-upload",
        }
    }
    pub fn color_diagnostics(&self) -> Option<serde_json::Value> {
        let gpu=self.gpu.as_ref()?.lock().unwrap();
        #[cfg(windows)]
        let conversion=if gpu.native_active {gpu.native.as_ref().map(|source|source.backend())}
            else if gpu.d3d_active {gpu.d3d_importer.as_ref().and_then(|i|i.color_backend())}else{None};
        #[cfg(not(windows))]
        let conversion:Option<&str>=None;
        Some(serde_json::json!({"layout":format!("{:?}",gpu.layout),"yuv_color":format!("{:?}",gpu.color),"conversion":conversion}))
    }
    pub fn paint_diagnostics(&self) -> Option<serde_json::Value> {
        self.gpu.as_ref()?.lock().unwrap().paint_timings.report()
    }
    pub fn gpu_shared_export(&self) -> Option<bool> {
        #[cfg(windows)]
        if let Some(gpu) = &self.gpu {
            let state = gpu.lock().unwrap();
            if state.d3d_active {
                return state.d3d_importer.as_ref().and_then(|i| i.shared_export());
            }
        }
        None
    }
    /// Session means: GPU conversion submission, WGL acquire, WGL release.
    pub fn gpu_timings_ms(&self) -> Option<[f64; 3]> {
        #[cfg(windows)]
        if let Some(gpu) = &self.gpu {
            let state = gpu.lock().unwrap();
            if state.d3d_active {
                return state.d3d_importer.as_ref().map(|i| i.timings_ms());
            }
        }
        None
    }
    pub fn size(&self) -> [usize; 2] {
        self.size
    }
    pub fn size_vec2(&self) -> egui::Vec2 {
        egui::vec2(self.size[0] as f32, self.size[1] as f32)
    }
    /// Native composition is useful only for actual D3D images. Software
    /// frames and unsupported sharing keep the regular GL presentation path.
    #[cfg(windows)]
    pub fn native_gpu_source(&self)->bool {
        self.gpu.as_ref().is_some_and(|gpu|{
            let state=gpu.lock().unwrap();
            !state.native_disabled&&(state.native_active||state.d3d_active||state.pending.as_ref().is_some_and(|(frame,..)|frame.gpu&&frame.d3d11.is_some()))
        })
    }
    pub fn set_native_cursor(&self,state:Option<uu_core::native_cursor::Snapshot>) {
        if let Some(gpu)=&self.gpu {gpu.lock().unwrap().cursor.state=state.clone();}
        *self.cursor.lock().unwrap()=state;
    }
    pub fn set_enhance_plan(
        &self,
        ctx: &egui::Context,
        plan: uu_core::video_enhance::ClientPlan,
    ) {
        let mut params = plan.params;
        if plan.frame_gen_active {
            let now = std::time::Instant::now();
            let (blend, repaint_after) = self.fg_pacer.lock().unwrap().step(
                now,
                plan.frame_gen_mode,
                plan.frame_gen_max_fps,
            );
            params.fg_blend = blend;
            if let Some(wait) = repaint_after {
                ctx.request_repaint_after(wait);
            }
        }
        if let Some(gpu) = &self.gpu {
            gpu.lock().unwrap().enhance = params;
        }
    }
    pub fn enhance_status(&self) -> uu_core::video_enhance::CppEnhanceStatus {
        *self.enhance_status.lock().unwrap()
    }
    /// Non-destructive full-resolution capture of the current remote frame for
    /// user screenshots (clipboard or PNG save). Unlike `snapshot()`, this never
    /// tears down the active Windows native D3D11 composition pipeline.
    pub fn screenshot(&self) -> Result<egui::ColorImage, String> {
        if self.size.contains(&0) {
            return Err(uu_i18n::text("尚无串流画面").into());
        }
        if let Some(gpu) = &self.gpu {
            let mut state = gpu.lock().unwrap();
            #[cfg(windows)]
            if state.native_active {
                let (frame, color, _) = state
                    .pending
                    .as_ref()
                    .or(state.native_last.as_ref())
                    .ok_or_else(|| uu_i18n::text("没有可保存的远端画面").to_owned())?;
                if let Some(surface) = frame.d3d11.as_ref().filter(|_| frame.gpu) {
                    let converter = uu_core::display_frames::d3d11_frame::Converter::new(surface)?;
                    converter.convert(surface, *color)?;
                    converter.synchronize()?;
                    let mut pixels = converter.readback()?;
                    for pixel in pixels.chunks_exact_mut(4) {
                        pixel.swap(0, 2);
                    }
                    let [w, h] = converter.output_size();
                    return Ok(egui::ColorImage::from_rgba_unmultiplied(
                        [w as usize, h as usize],
                        &pixels,
                    ));
                }
                let (_, w, h, rgba) = uu_core::display_frames::DisplayImage::Decoded(
                    0,
                    frame.clone(),
                    *color,
                )
                .into_rgba_with_white(self.source_white_nits);
                return Ok(egui::ColorImage::from_rgba_unmultiplied(
                    [w as usize, h as usize],
                    &rgba,
                ));
            }
            if state.pending.is_some() || state.size != [0, 0] {
                return unsafe { state.snapshot(self.size, self.source_white_nits) };
            }
        }
        let image = self
            .fallback_pixels
            .as_ref()
            .ok_or(uu_i18n::text("没有可保存的远端画面"))?;
        Ok((**image).clone())
    }
    /// Call on the UI thread with the window's current GL context, once at disconnect.
    /// This draws only remote pixels, including imported hardware frames.
    pub fn snapshot(&self)->Result<egui::ColorImage,String> {
        if self.size.contains(&0){return Err(uu_i18n::text("尚无串流画面").into());}
        let ratio=(480.0/self.size[0] as f64).min(270.0/self.size[1] as f64).min(1.);
        let size=[(self.size[0] as f64*ratio).max(1.) as usize,(self.size[1] as f64*ratio).max(1.) as usize];
        if let Some(gpu)=&self.gpu {
            let mut state=gpu.lock().unwrap();
            #[cfg(windows)]
            state.restore_native_frame();
            if state.pending.is_some()||state.size!=[0,0] {return unsafe{state.snapshot(size,self.source_white_nits)};}
        }
        let image=self.fallback_pixels.as_ref().ok_or(uu_i18n::text("没有可保存的远端画面"))?;
        let mut output=egui::ColorImage::new(size,egui::Color32::BLACK);
        for y in 0..size[1] {for x in 0..size[0] {
            output.pixels[y*size[0]+x]=image.pixels[(y*image.size[1]/size[1])*image.size[0]+x*image.size[0]/size[0]];
        }}
        Ok(output)
    }
    pub fn paint(&self, ui: &egui::Ui, rect: egui::Rect) {
        #[cfg(windows)]
        self.poll_decoder_leases(ui.ctx(),ui.ctx().viewport_id());
        if let Some(gpu) = &self.gpu {
            // A legacy RGBA frame can occur before the receiver opts in.
            let ready = {
                let state = gpu.lock().unwrap();
                state.pending.is_some() || state.size != [0, 0]
            };
            if ready {
                let gpu = gpu.clone();
                let ctx=ui.ctx().clone();let viewport=ctx.viewport_id();let source_white=self.source_white_nits;
                ui.painter().add(egui::PaintCallback {
                    rect,
                    callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |info, _| unsafe {
                        let color=eframe::glow_presentation::color_target_for(&ctx,viewport);
                        let mut state=gpu.lock().unwrap();
                        let new_image=state.pending.is_some();
                        #[cfg(windows)]
                        if eframe::glow_presentation::native_video_available(&ctx,viewport) {
                            let started=std::time::Instant::now();let pixels=info.viewport_in_pixels();
                            let rect=[pixels.left_px as f32,pixels.top_px as f32,pixels.width_px as f32,pixels.height_px as f32];
                            let replaced = state.latch_pending();
                            if let Some(image)=state.native_image(&ctx,viewport,rect,source_white,replaced.as_ref()) {
                                let observation=image.observation.clone();
                                let layout = image.layout;
                                let mut offered = eframe::glow_presentation::native_video(&ctx, viewport, Arc::new(image));
                                if offered.is_err()
                                    && layout != native_scale::Layout::Original
                                    && state
                                        .native
                                        .as_mut()
                                        .is_some_and(|source| source.disable_alternate())
                                {
                                    let event = if layout == native_scale::Layout::Half {
                                        "native_video_half_scale_fallback"
                                    } else {
                                        "native_video_nv12_fallback"
                                    };
                                    Planes::record_native(
                                        observation.as_ref(),
                                        serde_json::json!({"event":event,"phase":"composition_offer","reason":offered.as_ref().err().map(|s|s.chars().take(512).collect::<String>())}),
                                    );
                                    // Re-convert the same retained decoded image once. A
                                    // failed import never changes its frozen identity.
                                    if let Some(original) = state.native_image(&ctx, viewport, rect, source_white,None) {
                                        if original.layout == native_scale::Layout::Original {
                                            offered =
                                                eframe::glow_presentation::native_video(&ctx, viewport, Arc::new(original));
                                        }
                                    }
                                }
                                match offered {
                                    Ok(true)=>{
                                        if !eframe::glow_presentation::ui_reused(&ctx,viewport) {
                                        let gl=&state.gl;let mut scissor=[0;4];gl.get_parameter_i32_slice(glow::SCISSOR_BOX,&mut scissor);
                                        gl.enable(glow::SCISSOR_TEST);gl.scissor(pixels.left_px,pixels.from_bottom_px,pixels.width_px,pixels.height_px);gl.clear_color(0.,0.,0.,0.);gl.clear(glow::COLOR_BUFFER_BIT);gl.scissor(scissor[0],scissor[1],scissor[2],scissor[3]);
                                        }
                                        let updated=new_image&&!state.native_deferred;
                                        state.paint_timings.record(updated,[started.elapsed().as_secs_f64()*1000.,0.,0.,0.,0.]);return;
                                    },
                                    Ok(false)=>{},Err(e)=>{
                                        Planes::record_native(observation.as_ref(),serde_json::json!({"event":"native_video_fallback","phase":"composition_offer","kind":"backend_error","reason":e.chars().take(512).collect::<String>(),"actual_size":state.size,"source":state.native.as_ref().map(|s|s.diagnostics())}));
                                        eprintln!("native video composition unavailable: {e}");state.native_disabled=true;
                                    },
                                }
                                state.restore_native_frame();
                            }
                        }
                        #[cfg(windows)]
                        {
                            if eframe::glow_presentation::ui_reused(&ctx,viewport){eframe::glow_presentation::invalidate_ui(&ctx,viewport);}
                            state.restore_native_frame();
                        }
                        if let Some(phases)=state.paint(color.is_some_and(|c|c.hdr),color.map_or(80.,|c|c.sdr_white_nits),source_white) {
                            state.paint_timings.record(new_image,phases);
                        }
                        #[cfg(target_os = "linux")]
                        if state.pending.is_some() {
                            // Retry a busy import or an exceptional same-frame CPU fallback,
                            // also when a static desktop supplies no further decoded picture.
                            ctx.request_repaint_after_for(std::time::Duration::from_millis(8), viewport);
                        }
                    })),
                });
                return;
            }
        }
        if let Some(t) = &self.fallback {
            ui.painter().image(
                t.id(),
                rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
            if let Some(observation)=self.fallback_observation.as_ref().filter(|o|o.tracing()).cloned() {
                ui.painter().add(egui::PaintCallback {
                    rect,
                    callback:Arc::new(eframe::egui_glow::CallbackFn::new(move |_,_| {
                        observation.trace(uu_core::pipeline_trace::Stage::Draw);
                    })),
                });
            }
            if let (Some(cursor),Some(background))=(&*self.cursor.lock().unwrap(),&self.fallback_pixels) {
                self.fallback_cursor.lock().unwrap().paint(ui,rect,cursor,background);
            }
        }
    }
}
fn valid(frame: &RawFrame) -> bool {
    let (w, h, s) = (
        frame.width as usize,
        frame.height as usize,
        frame.stride as usize,
    );
    if frame.gpu || w < 2 || h < 2 || w > 8192 || h > 8192 || w % 2 != 0 || h % 2 != 0 {
        return false;
    }
    let (row, len) = match frame.format {
        PixelFormat::P010=>(w*2,s*h*3/2),
        PixelFormat::ScRgb16=>(w*8,s*h),
        PixelFormat::Nv12 => (w, s * h + s * (h / 2)),
        PixelFormat::I420 => (w, s * h + w * h / 2),
        PixelFormat::Bgra8 => (w * 4, s * h),
    };
    s >= row
        && (frame.format != PixelFormat::Bgra8 || s % 4 == 0)
        && (frame.format != PixelFormat::Nv12 || s % 2 == 0)
        && (frame.format != PixelFormat::P010 || s % 4 == 0)
        && (frame.format != PixelFormat::ScRgb16 || s % 8 == 0)
        && frame.data.len() >= len
}
struct Planes {
    cursor:video_cursor::Textures,
    gl: Arc<glow::Context>,
    program: glow::Program,
    layout_uniform: Option<glow::UniformLocation>,
    coefficients_uniform: Option<glow::UniformLocation>,
    levels_uniform: Option<glow::UniformLocation>,
    hdr_input_uniform: Option<glow::UniformLocation>,
    hdr_output_uniform: Option<glow::UniformLocation>,
    sdr_white_uniform: Option<glow::UniformLocation>,
    source_white_uniform: Option<glow::UniformLocation>,
    enhance_sr_mode_uniform: Option<glow::UniformLocation>,
    enhance_sharpness_uniform: Option<glow::UniformLocation>,
    enhance_auto_hdr_uniform: Option<glow::UniformLocation>,
    enhance_peak_nits_uniform: Option<glow::UniformLocation>,
    enhance_saturation_uniform: Option<glow::UniformLocation>,
    enhance: uu_core::video_enhance::CppEnhanceParams,
    enhance_status: Arc<Mutex<uu_core::video_enhance::CppEnhanceStatus>>,
    vao: glow::VertexArray,
    textures: [glow::Texture; 3],
    size: [u32; 2],
    layout: Option<PixelFormat>,
    color: YuvColor,
    paint_timings: video_timing::Timings,
    pending: Option<(RawFrame, YuvColor,Option<FrameObservation>)>,
    #[cfg(windows)]
    latch: Option<uu_core::display_frames::FrameLatch>,
    #[cfg(windows)]
    latch_counts: [u64; 2],
    observation:Option<FrameObservation>,
    uv_scale_uniform: Option<glow::UniformLocation>,
    uv_origin_uniform: Option<glow::UniformLocation>,
    dma_active: bool,
    d3d_active: bool,
    #[cfg(windows)]
    d3d_importer: Option<d3d11_renderer::Importer>,
    #[cfg(windows)]
    native:Option<native_source::Source>,
    #[cfg(windows)]
    native_last:Option<(RawFrame,YuvColor,Option<FrameObservation>)>,
    #[cfg(windows)]
    native_active:bool,
    #[cfg(windows)]
    native_disabled:bool,
    #[cfg(windows)]
    native_deferred:bool,
    #[cfg(target_os = "linux")]
    importer: Option<dma_buf_renderer::Importer>,
}
impl Planes {
    unsafe fn new(
        gl: Arc<glow::Context>,
        enhance_status: Arc<Mutex<uu_core::video_enhance::CppEnhanceStatus>>,
    ) -> Result<Self, String> {
        let header = if gl.version().is_embedded {
            "#version 300 es\nprecision highp float;\n"
        } else {
            "#version 330\n"
        };
        let program = gl.create_program()?;
        for (kind, source) in [
            (glow::VERTEX_SHADER, include_str!("video.vert")),
            (glow::FRAGMENT_SHADER, include_str!("video.frag")),
        ] {
            let shader = match gl.create_shader(kind) {
                Ok(s) => s,
                Err(e) => {
                    gl.delete_program(program);
                    return Err(e);
                }
            };
            gl.shader_source(shader, &format!("{header}{source}"));
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let e = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                gl.delete_program(program);
                return Err(e);
            }
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            let e = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(e);
        }
        let vao = match gl.create_vertex_array() {
            Ok(v) => v,
            Err(e) => {
                gl.delete_program(program);
                return Err(e);
            }
        };
        let mut textures = Vec::new();
        for _ in 0..3 {
            match gl.create_texture() {
                Ok(t) => textures.push(t),
                Err(e) => {
                    for t in textures {
                        gl.delete_texture(t)
                    }
                    gl.delete_vertex_array(vao);
                    gl.delete_program(program);
                    return Err(e);
                }
            }
        }
        let layout_uniform = gl.get_uniform_location(program, "pixel_layout");
        let coefficients_uniform = gl.get_uniform_location(program, "coeff");
        let levels_uniform = gl.get_uniform_location(program, "levels");
        // Locations belong to the linked program, including when HDR is off.
        // Resolve them once, like the existing SDR shader uniforms.
        let hdr_input_uniform = gl.get_uniform_location(program, "hdr_input");
        let hdr_output_uniform = gl.get_uniform_location(program, "hdr_output");
        let sdr_white_uniform = gl.get_uniform_location(program, "sdr_white");
        let source_white_uniform = gl.get_uniform_location(program, "source_white");
        let enhance_sr_mode_uniform = gl.get_uniform_location(program, "enhance_sr_mode");
        let enhance_sharpness_uniform = gl.get_uniform_location(program, "enhance_sharpness");
        let enhance_auto_hdr_uniform = gl.get_uniform_location(program, "enhance_auto_hdr");
        let enhance_peak_nits_uniform = gl.get_uniform_location(program, "enhance_peak_nits");
        let enhance_saturation_uniform = gl.get_uniform_location(program, "enhance_saturation");
        let previous_program = gl.get_parameter_program(glow::CURRENT_PROGRAM);
        gl.use_program(Some(program));
        for (unit, name) in ["plane0", "plane1", "plane2"].iter().enumerate() {
            gl.uniform_1_i32(gl.get_uniform_location(program, name).as_ref(), unit as i32);
        }
        let cursor=video_cursor::Textures::new(&gl,program);
        gl.use_program(previous_program);
        #[cfg(target_os = "linux")]
        let importer = dma_buf_renderer::Importer::new(gl.clone());
        #[cfg(windows)]
        let d3d_importer = d3d11_renderer::Importer::new(gl.clone());
        let uv_origin_uniform = gl.get_uniform_location(program, "video_uv_origin");
        let uv_scale_uniform = gl.get_uniform_location(program, "video_uv_layout");
        Ok(Self {
            cursor,
            gl,
            program,
            layout_uniform,
            coefficients_uniform,
            levels_uniform,
            hdr_input_uniform,
            hdr_output_uniform,
            sdr_white_uniform,
            source_white_uniform,
            enhance_sr_mode_uniform,
            enhance_sharpness_uniform,
            enhance_auto_hdr_uniform,
            enhance_peak_nits_uniform,
            enhance_saturation_uniform,
            enhance: uu_core::video_enhance::CppEnhanceParams::default(),
            enhance_status,
            vao,
            textures: textures.try_into().unwrap(),
            size: [0, 0],
            layout: None,
            color: YuvColor::default(),
            paint_timings: Default::default(),
            pending: None,
            #[cfg(windows)]
            latch: None,
            #[cfg(windows)]
            latch_counts: [0; 2],
            observation:None,
            uv_scale_uniform,
            uv_origin_uniform,
            dma_active: false,
            d3d_active: false,
            #[cfg(windows)]
            d3d_importer,
            #[cfg(windows)]
            native:None,
            #[cfg(windows)]
            native_last:None,
            #[cfg(windows)]
            native_active:false,
            #[cfg(windows)]
            native_disabled:false,
            #[cfg(windows)]
            native_deferred:false,
            #[cfg(target_os = "linux")]
            importer,
        })
    }
    unsafe fn snapshot(&mut self,size:[usize;2],source_white:f32)->Result<egui::ColorImage,String> {
        let gl=self.gl.clone();
        let draw=gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING);
        let read=gl.get_parameter_framebuffer(glow::READ_FRAMEBUFFER_BINDING);
        let program=gl.get_parameter_program(glow::CURRENT_PROGRAM);
        let vao=gl.get_parameter_vertex_array(glow::VERTEX_ARRAY_BINDING);
        let active=gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32;
        let pack=gl.get_parameter_i32(glow::PACK_ALIGNMENT);
        let pack_row=gl.get_parameter_i32(glow::PACK_ROW_LENGTH);
        let pack_skip_x=gl.get_parameter_i32(glow::PACK_SKIP_PIXELS);
        let pack_skip_y=gl.get_parameter_i32(glow::PACK_SKIP_ROWS);
        let unpack_buffer=gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING);
        let unpack=gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
        let row=gl.get_parameter_i32(glow::UNPACK_ROW_LENGTH);
        let pack_buffer=gl.get_parameter_buffer(glow::PIXEL_PACK_BUFFER_BINDING);
        let mut viewport=[0;4];gl.get_parameter_i32_slice(glow::VIEWPORT,&mut viewport);
        let scissor=gl.is_enabled(glow::SCISSOR_TEST);let blend=gl.is_enabled(glow::BLEND);
        let mut textures=Vec::new();let mut samplers=Vec::new();
        for unit in 0..3 {gl.active_texture(glow::TEXTURE0+unit);textures.push(gl.get_parameter_texture(glow::TEXTURE_BINDING_2D));samplers.push(gl.get_parameter_sampler(glow::SAMPLER_BINDING));}
        gl.active_texture(active);
        let texture=gl.create_texture()?;
        let framebuffer=match gl.create_framebuffer(){Ok(f)=>f,Err(e)=>{gl.delete_texture(texture);return Err(e);}};
        let result=(|| {
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER,None);
            gl.active_texture(glow::TEXTURE0);gl.bind_texture(glow::TEXTURE_2D,Some(texture));
            gl.tex_image_2d(glow::TEXTURE_2D,0,glow::RGBA8 as i32,size[0] as i32,size[1] as i32,0,glow::RGBA,glow::UNSIGNED_BYTE,None);
            gl.bind_framebuffer(glow::FRAMEBUFFER,Some(framebuffer));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER,glow::COLOR_ATTACHMENT0,glow::TEXTURE_2D,Some(texture),0);
            if gl.check_framebuffer_status(glow::FRAMEBUFFER)!=glow::FRAMEBUFFER_COMPLETE {return Err(uu_i18n::text("无法建立远端预览缓冲").into());}
            gl.viewport(0,0,size[0] as i32,size[1] as i32);gl.disable(glow::SCISSOR_TEST);gl.disable(glow::BLEND);
            for unit in 0..3 {gl.bind_sampler(unit,None);}
            self.paint(false,80.,source_white);
            if self.size==[0,0]{return Err(uu_i18n::text("远端 GPU 画面暂不可用").into());}
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER,None);gl.pixel_store_i32(glow::PACK_ALIGNMENT,1);
            gl.pixel_store_i32(glow::PACK_ROW_LENGTH,0);gl.pixel_store_i32(glow::PACK_SKIP_PIXELS,0);gl.pixel_store_i32(glow::PACK_SKIP_ROWS,0);
            let mut rgba=vec![0;size[0]*size[1]*4];
            gl.read_pixels(0,0,size[0] as i32,size[1] as i32,glow::RGBA,glow::UNSIGNED_BYTE,glow::PixelPackData::Slice(&mut rgba));
            if gl.get_error()!=glow::NO_ERROR{return Err(uu_i18n::text("读取远端预览失败").into());}
            let row=size[0]*4;
            for y in 0..size[1]/2 {let (top,bottom)=rgba.split_at_mut((size[1]-1-y)*row);top[y*row..(y+1)*row].swap_with_slice(&mut bottom[..row]);}
            Ok(egui::ColorImage::from_rgba_unmultiplied(size,&rgba))
        })();
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER,draw);gl.bind_framebuffer(glow::READ_FRAMEBUFFER,read);
        gl.viewport(viewport[0],viewport[1],viewport[2],viewport[3]);
        if scissor{gl.enable(glow::SCISSOR_TEST);}else{gl.disable(glow::SCISSOR_TEST);}
        if blend{gl.enable(glow::BLEND);}else{gl.disable(glow::BLEND);}
        gl.use_program(program);gl.bind_vertex_array(vao);
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER,pack_buffer);gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER,unpack_buffer);
        gl.pixel_store_i32(glow::PACK_ROW_LENGTH,pack_row);gl.pixel_store_i32(glow::PACK_SKIP_PIXELS,pack_skip_x);gl.pixel_store_i32(glow::PACK_SKIP_ROWS,pack_skip_y);
        gl.pixel_store_i32(glow::PACK_ALIGNMENT,pack);gl.pixel_store_i32(glow::UNPACK_ALIGNMENT,unpack);gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH,row);
        for (unit,texture) in textures.into_iter().enumerate(){gl.active_texture(glow::TEXTURE0+unit as u32);gl.bind_texture(glow::TEXTURE_2D,texture);gl.bind_sampler(unit as u32,samplers[unit]);}
        gl.active_texture(active);gl.delete_framebuffer(framebuffer);gl.delete_texture(texture);
        result
    }
    unsafe fn upload(
        &self,
        unit: usize,
        w: u32,
        h: u32,
        channels: u32,
        row_bytes: u32,
        data: &[u8],
        reallocate: bool,
    ) {
        self.upload_pixels(unit,w,h,channels,1,false,row_bytes,data,reallocate);
    }
    unsafe fn upload_pixels(&self,unit:usize,w:u32,h:u32,channels:u32,sample_bytes:u32,floating:bool,row_bytes:u32,data:&[u8],reallocate:bool) {
        let gl = &self.gl;
        gl.active_texture(glow::TEXTURE0 + unit as u32);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[unit]));
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (row_bytes / (channels*sample_bytes)) as i32);
        let (internal,format)=match (channels,sample_bytes,floating) {
            (1,2,_) =>(glow::R16,glow::RED),
            (2,2,_) =>(glow::RG16,glow::RG),
            (4,2,true)=>(glow::RGBA16F,glow::RGBA),
            (1,_,_)=>(glow::R8,glow::RED),
            (2,_,_)=>(glow::RG8,glow::RG),
            _=>(glow::RGBA8,glow::RGBA),
        };
        let scalar=if floating{glow::HALF_FLOAT}else if sample_bytes==2{glow::UNSIGNED_SHORT}else{glow::UNSIGNED_BYTE};
        if reallocate {
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                internal as i32,
                w as i32,
                h as i32,
                0,
                format,
                scalar,
                Some(data),
            );
        } else {
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                w as i32,
                h as i32,
                format,
                scalar,
                glow::PixelUnpackData::Slice(data),
            );
        }
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
    }
    #[cfg(windows)]
    fn restore_native_frame(&mut self){
        if self.native_active {if self.pending.is_none(){self.pending=self.native_last.take();}else{self.native_last=None;}self.native_active=false;self.native.take();}
    }
    #[cfg(windows)]
    fn latch_pending(&mut self) -> Option<(RawFrame, YuvColor, Option<FrameObservation>)> {
        if !late_latch_enabled() || !self.native_active || self.native_disabled {
            return None;
        }
        let (frame, color, Some(observation)) = self.pending.as_ref()? else {
            return None;
        };
        let stats = observation.current_stats()?;
        let owner = observation.decoded_owner()?;
        let source = self.native.as_ref()?;
        let latch = self.latch.as_ref()?;
        self.latch_counts[0] += 1;
        // This is a single nonblocking mailbox take. The already converted old
        // image and all GPU leases remain owned by Source while capacity is busy.
        let delivery = latch.try_take_newer(frame, *color, owner, |next| {
            next.gpu
                && next
                    .d3d11
                    .as_ref()
                    .is_some_and(|surface| source.matches(surface))
        })?;
        let next_observation =
            FrameObservation::new(&stats, &delivery.image, Some(delivery.observation))?;
        if let Some(taken_at) = delivery.taken_at {
            next_observation.trace_at(uu_core::pipeline_trace::Stage::MailboxTake, taken_at);
        }
        let DisplayImage::Decoded(_, frame, color) = delivery.image else {
            return None;
        };
        let original = self.pending.replace((frame, color, Some(next_observation)));
        self.latch_counts[1] += 1;
        original
    }
    #[cfg(windows)]
    fn native_image(
        &mut self,
        ctx: &egui::Context,
        viewport: egui::ViewportId,
        rect: [f32; 4],
        source_white: f32,
        replaced: Option<&(RawFrame, YuvColor, Option<FrameObservation>)>,
    ) -> Option<NativeImage> {
        use native_source::Update;
        self.native_deferred = false;
        if self.native_disabled {
            return None;
        }
        let force_rgb = self.enhance.sr_method != 0
            || self.enhance.auto_hdr_method != 0
            || self.enhance.fg_quality != 0;
        let wanted = |frame: &RawFrame, color: YuvColor| {
            if force_rgb {
                native_scale::Layout::Original
            } else {
                native_scale::output(
                    frame.format == PixelFormat::Nv12 && !color.hdr(),
                    [frame.width, frame.height],
                    rect,
                )
            }
        };
        // A static stream may receive no new decoded frame during a resize.
        // Reuse its retained exact image and observation to change output, not
        // a newly guessed PTS or a cached RGB image of the wrong dimensions.
        let reselect = self.pending.is_none()
            && self.native_last.as_ref().is_some_and(|(frame, color, _)| {
                self.native
                    .as_ref()
                    .is_some_and(|source| source.needs_selection(wanted(frame, *color)))
            });
        let selected = self.pending.as_ref().or_else(|| {
            if reselect {
                self.native_last.as_ref()
            } else {
                None
            }
        });
        if let Some((frame, color, observation)) = selected {
            let layout = wanted(frame, *color);
            let Some(surface) = frame.d3d11.as_ref().filter(|_| frame.gpu) else {
                self.restore_native_frame();
                return None;
            };
            // Same boundary for baseline and candidate, before any GPU convert.
            // It records selection, not conversion success or an old ready frame.
            if let Some(observation) = observation.as_ref().filter(|o|o.tracing()) {
                let old = replaced.and_then(|(_, _, observation)| observation.as_ref())
                    .and_then(|o| o.current_identity()).and_then(|id| id.receive);
                observation.selected_at(old, std::time::Instant::now());
            }
            let prepared = (|| -> Result<Update, native_source::Failure> {
                if self.native.as_ref().is_none_or(|n| !n.matches(surface)) {
                    self.native.take();
                    self.native = Some(native_source::Source::new(surface, layout)?);
                }
                self.native.as_mut().unwrap().set(
                    surface.clone(),
                    *color,
                    observation.clone(),
                    layout,
                )
            })();
            match prepared {
                Ok(admission) => {
                    let (transition, retry, reason) = match admission {
                        Update::Updated { transition } => (transition, None, None),
                        Update::Deferred {
                            transition,
                            retry_after,
                            reason,
                        } => (transition, Some(retry_after), Some(reason)),
                    };
                    if let Some(transition) = transition {
                        Self::record_native(
                            observation.as_ref(),
                            serde_json::json!({"event":"native_video_capacity","transition":transition,"reason":reason,"actual_size":[frame.width,frame.height],"source":self.native.as_ref().map(|s|s.diagnostics())}),
                        );
                    }
                    if let Some(retry) = retry {
                        self.native_deferred = true;
                        native_capacity::request_retry(ctx, viewport, retry);
                        // Keep the pending latest decoded image and the old
                        // converted image's exact ready/observation together.
                        return self.native_active.then(|| {
                            let mut img = self.native.as_ref().unwrap().image(
                                rect,
                                source_white,
                                self.cursor.state.clone(),
                            );
                            img.enhance = self.enhance;
                            img.enhance_status = self.enhance_status.clone();
                            img
                        });
                    }
                    if let Some(event) = self
                        .native
                        .as_mut()
                        .and_then(|source| source.take_selection_event([frame.width, frame.height]))
                    {
                        Self::record_native(observation.as_ref(), event);
                    }
                }
                Err(e) => {
                    Self::record_native(
                        observation.as_ref(),
                        serde_json::json!({"event":"native_video_fallback","phase":e.phase,"kind":e.kind,"reason":e.reason.chars().take(512).collect::<String>(),"actual_size":[frame.width,frame.height],"leases":e.leases,"source":self.native.as_ref().map(|s|s.diagnostics())}),
                    );
                    eprintln!("native video image unavailable, using WGL: {e}");
                    // An experimental replacement failed conversion. Existing
                    // WGL fallback receives the original early image, not a
                    // failed candidate or an unrelated cached observation.
                    if let Some(original) = replaced { self.pending = Some(original.clone()); }
                    self.native_disabled = true;
                    self.native.take();
                    self.native_active = false;
                    return None;
                }
            }
            if let Some(frame) = self.pending.take() {
                self.size = [frame.0.width, frame.0.height];
                self.layout = Some(frame.0.format);
                self.color = frame.1;
                self.native_last = Some(frame);
            }
            self.native_active = true;
            self.d3d_active = false;
            if let Some(retry) = self
                .native
                .as_ref()
                .and_then(|source| source.completion_retry())
            {
                native_capacity::request_retry(ctx, viewport, retry);
            }
        }
        self.native_active.then(|| {
            let mut img = self.native.as_ref().unwrap().image(
                rect,
                source_white,
                self.cursor.state.clone(),
            );
            img.enhance = self.enhance;
            img.enhance_status = self.enhance_status.clone();
            img
        })
    }
    #[cfg(windows)]
    fn record_native(observation:Option<&FrameObservation>,event:serde_json::Value){
        if let Some(stats)=observation.and_then(|o|o.current_stats()){stats.diagnostics.record(event);}
    }
    unsafe fn paint(&mut self,hdr_output:bool,white_nits:f32,source_white:f32) -> Option<[f64;5]> {
        let started=std::time::Instant::now();
        let pending = self.pending.take();
        #[cfg(target_os = "linux")]
        let pending = match pending {
            Some((mut frame, color, observation)) if frame.gpu => {
                let imported = match self.importer.as_mut() {
                    Some(importer) => importer.set(frame.clone()),
                    None => Err("current GL context has no compatible EGL importer".into()),
                };
                match imported {
                    Ok(true) => {
                        self.size = [frame.width, frame.height];
                        self.layout = Some(frame.format);
                        self.color = color;
                        self.dma_active = true;
                        self.observation = observation;
                        None
                    }
                    Ok(false) => {
                        self.pending = Some((frame, color, observation));
                        None
                    }
                    Err(error) => {
                        if frame.dma_buf.as_ref().is_some_and(|dma| dma.import_enabled()) {
                            eprintln!("DMA-BUF import failed, using CPU upload for this pool: {error}");
                        }
                        match dma_buf_renderer::recover_frame(&mut frame) {
                            Ok(()) => Some((frame, color, observation)),
                            Err(error) => {
                                eprintln!("DMA-BUF download after import failure failed: {error}");
                                None // Keep the last displayed image and its own observation.
                            }
                        }
                    }
                }
            }
            other => other,
        };
        if let Some((f, color, observation)) = pending {
            if f.gpu {
                #[cfg(windows)]
                if let (Some(importer), Some(surface)) = (&mut self.d3d_importer, &f.d3d11) {
                    match importer.set(surface.clone(), color) {
                        Ok(()) => {
                            self.size = [f.width, f.height];
                            self.layout = Some(f.format);
                            self.color = color;
                            self.d3d_active = true;
                            self.observation=observation;
                        }
                        Err(error) => {
                            eprintln!("D3D11 GPU video unavailable, using readback: {error}");
                            uu_core::display_frames::d3d11_frame::set_rendering(false);
                            importer.clear();
                            self.d3d_active = false;
                            self.size = [0, 0];
                        }
                    }
                } else {
                    uu_core::display_frames::d3d11_frame::set_rendering(false);
                }
            } else {
                let changed = self.dma_active
                    || self.d3d_active
                    || self.size != [f.width, f.height]
                    || self.layout != Some(f.format);
                #[cfg(target_os = "linux")]
                if let Some(importer) = &mut self.importer {
                    importer.clear();
                }
                self.dma_active = false;
                #[cfg(windows)]
                if let Some(importer) = &mut self.d3d_importer {
                    importer.clear();
                }
                self.d3d_active = false;
                let y = f.stride as usize * f.height as usize;
                match f.format {
                    PixelFormat::P010=>{
                        self.upload_pixels(0,f.width,f.height,1,2,false,f.stride,&f.data[..y],changed);
                        self.upload_pixels(1,f.width/2,f.height/2,2,2,false,f.stride,&f.data[y..],changed);
                    },
                    PixelFormat::ScRgb16=>self.upload_pixels(0,f.width,f.height,4,2,true,f.stride,&f.data,changed),
                    PixelFormat::Nv12 => {
                        self.upload(0, f.width, f.height, 1, f.stride, &f.data[..y], changed);
                        self.upload(
                            1,
                            f.width / 2,
                            f.height / 2,
                            2,
                            f.stride,
                            &f.data[y..],
                            changed,
                        );
                    }
                    PixelFormat::I420 => {
                        let c = (f.width * f.height / 4) as usize;
                        self.upload(0, f.width, f.height, 1, f.stride, &f.data[..y], changed);
                        self.upload(
                            1,
                            f.width / 2,
                            f.height / 2,
                            1,
                            f.width / 2,
                            &f.data[y..y + c],
                            changed,
                        );
                        self.upload(
                            2,
                            f.width / 2,
                            f.height / 2,
                            1,
                            f.width / 2,
                            &f.data[y + c..],
                            changed,
                        );
                    }
                    PixelFormat::Bgra8 => {
                        self.upload(0, f.width, f.height, 4, f.stride, &f.data, changed)
                    }
                }
                self.size = [f.width, f.height];
                self.layout = Some(f.format);
                self.color = color;
                self.observation=observation;
            }
        }
        let uploaded=started.elapsed().as_secs_f64();
        let gl = &self.gl;
        gl.use_program(Some(self.program));
        gl.bind_vertex_array(Some(self.vao));
        for (i, t) in self.textures.iter().enumerate() {
            gl.active_texture(glow::TEXTURE0 + i as u32);
            gl.bind_texture(glow::TEXTURE_2D, Some(*t));
        }
        #[cfg(windows)]
        if self.d3d_active {
            if let Some(importer) = &mut self.d3d_importer {
                if let Err(error) = importer.bind() {
                    eprintln!("D3D11 GPU video lock failed, using readback: {error}");
                    uu_core::display_frames::d3d11_frame::set_rendering(false);
                    importer.clear();
                    self.d3d_active = false;
                    self.size = [0, 0];
                    return None;
                }
            }
        }
        if self.size == [0, 0] {
            return None;
        }
        let bound=started.elapsed().as_secs_f64();
        let uv_scale = [
            1.0,
            1.0,
            1.0 / self.size[0].max(1) as f32,
            1.0 / self.size[1].max(1) as f32,
        ];
        #[cfg(target_os = "linux")]
        let uv_scale = if self.dma_active {
            self.importer
                .as_ref()
                .map_or(uv_scale, |importer| importer.bind())
        } else {
            uv_scale
        };
        let origin = [0., 0.];
        #[cfg(target_os = "linux")]
        let origin = if self.dma_active {
            self.importer.as_ref().map_or(origin, |importer| importer.origin())
        } else {
            origin
        };
        gl.uniform_2_f32(self.uv_origin_uniform.as_ref(), origin[0], origin[1]);
        gl.uniform_4_f32(
            self.uv_scale_uniform.as_ref(),
            uv_scale[0],
            uv_scale[1],
            uv_scale[2],
            uv_scale[3],
        );
        gl.uniform_1_i32(
            self.layout_uniform.as_ref(),
            if self.d3d_active {
                3
            } else {
                match self.layout {
                    Some(PixelFormat::P010)=>5,
                    Some(PixelFormat::ScRgb16)=>4,
                    Some(PixelFormat::Nv12) => 0,
                    Some(PixelFormat::I420) => 1,
                    _ => 2,
                }
            },
        );
        let (levels,matrix)=self.color.shader_conversion(self.layout==Some(PixelFormat::P010)&&!self.d3d_active);
        gl.uniform_4_f32(self.coefficients_uniform.as_ref(),matrix[0],matrix[1],matrix[2],matrix[3]);
        gl.uniform_4_f32(self.levels_uniform.as_ref(),levels[0],levels[1],levels[2],levels[3]);
        gl.uniform_1_i32(self.hdr_input_uniform.as_ref(),i32::from(self.color.hdr() || self.layout==Some(PixelFormat::ScRgb16)));
        gl.uniform_1_i32(self.hdr_output_uniform.as_ref(),i32::from(hdr_output));
        gl.uniform_1_f32(self.sdr_white_uniform.as_ref(),white_nits/80.);
        gl.uniform_1_f32(self.source_white_uniform.as_ref(),source_white);
        let sr_gl_mode = match self.enhance.sr_method {
            0 => 0,
            5 => 1, // CAS
            _ => 2, // FSR1 / Auto edge-adaptive sharpen on OpenGL
        };
        let auto_hdr_gl = i32::from(
            self.enhance.auto_hdr_method != 0
                && !(self.color.hdr() || self.layout == Some(PixelFormat::ScRgb16))
                && hdr_output,
        );
        gl.uniform_1_i32(self.enhance_sr_mode_uniform.as_ref(), sr_gl_mode);
        gl.uniform_1_f32(self.enhance_sharpness_uniform.as_ref(), self.enhance.sr_sharpness);
        gl.uniform_1_i32(self.enhance_auto_hdr_uniform.as_ref(), auto_hdr_gl);
        gl.uniform_1_f32(self.enhance_peak_nits_uniform.as_ref(), self.enhance.auto_hdr_peak_nits.max(250.0));
        gl.uniform_1_f32(self.enhance_saturation_uniform.as_ref(), if self.enhance.auto_hdr_saturation > 0.0 { self.enhance.auto_hdr_saturation } else { 1.0 });
        {
            let mut st = self.enhance_status.lock().unwrap();
            st.active_sr = match sr_gl_mode {
                1 => 4, // CAS
                2 => 3, // FSR 1.0
                _ => 0,
            };
            st.active_auto_hdr = if auto_hdr_gl != 0 { 2 } else { 0 };
            st.active_fg = 0;
        }
        self.cursor.bind(gl);
        let configured=started.elapsed().as_secs_f64();
        gl.draw_arrays(glow::TRIANGLES, 0, 3);
        if let Some(observation)=&self.observation {observation.trace(uu_core::pipeline_trace::Stage::Draw);}
        let drawn=started.elapsed().as_secs_f64();
        #[cfg(target_os = "linux")]
        if self.dma_active {
            if let Some(importer) = &mut self.importer {
                if let Err(mut frame) = importer.sampled() {
                    self.dma_active = false;
                    self.size = [0, 0];
                    let observation = self.observation.take();
                    if self.pending.is_none() {
                        match dma_buf_renderer::recover_frame(&mut frame) {
                            Ok(()) => self.pending = Some((frame, self.color, observation)),
                            Err(error) => eprintln!("DMA-BUF download after fence failure failed: {error}"),
                        }
                    }
                }
            }
        }
        // egui restores its program, VAO and blend state after the callback.
        // Restore texture unit and pixel unpack state explicitly.
        gl.active_texture(glow::TEXTURE0);
        let finished=started.elapsed().as_secs_f64();
        Some([uploaded,bound-uploaded,configured-bound,drawn-configured,finished-drawn].map(|v|v*1000.))
    }
}
impl Drop for Planes {
    fn drop(&mut self) {
        unsafe {
            self.cursor.destroy(&self.gl);
            #[cfg(windows)]
            drop(self.d3d_importer.take());
            #[cfg(target_os = "linux")]
            drop(self.importer.take());
            for t in self.textures {
                self.gl.delete_texture(t)
            }
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_program(self.program)
        }
    }
}

#[cfg(test)]
mod fg_pacer_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use uu_core::video_enhance::FrameGenMode;

    #[test]
    fn frame_gen_pacer_is_strictly_monotonic_and_settles_on_static_desktop() {
        let mut pacer = FrameGenPacer::default();
        let t0 = Instant::now();
        // Establish 30fps (~33.3ms) source cadence.
        pacer.on_source_frame(t0);
        pacer.on_source_frame(t0 + Duration::from_millis(33));
        pacer.on_source_frame(t0 + Duration::from_millis(66));
        let f_arrived = t0 + Duration::from_millis(99);
        pacer.on_source_frame(f_arrived);

        // Immediately on new frame F_N arrival -> ShowPrev (blend = 0.0 -> shows F_{N-1}), NEVER jumps forward then back!
        let (b0, repaint0) = pacer.step(f_arrived + Duration::from_millis(2), FrameGenMode::Fixed2x, 120);
        assert_eq!(b0, 0.0);
        assert!(repaint0.is_some());

        // Halfway through interval (~16ms) -> ShowMid (blend = 0.5 -> shows interp(F_{N-1}, F_N))
        let (b1, repaint1) = pacer.step(f_arrived + Duration::from_millis(16), FrameGenMode::Fixed2x, 120);
        assert_eq!(b1, 0.5);
        assert!(repaint1.is_some());

        // Extra redraw while still in mid phase (e.g. mouse move at +20ms) stays at 0.5 (never reverts to 0.0!)
        let (b1b, _) = pacer.step(f_arrived + Duration::from_millis(20), FrameGenMode::Fixed2x, 120);
        assert_eq!(b1b, 0.5);

        // If desktop stops updating (> 1.15 * interval) -> settles cleanly to ShowCurr (blend = 1.0 -> shows F_N) with no more timers!
        let (b2, repaint2) = pacer.step(f_arrived + Duration::from_millis(50), FrameGenMode::Fixed2x, 120);
        assert_eq!(b2, 1.0);
        assert!(repaint2.is_none());
    }
}

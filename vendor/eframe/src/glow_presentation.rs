//! Optional per-viewport presentation targets for native Glow applications.
//! The owner renders egui and callbacks into one target, then presents it.
//! Installing a target never changes other windows or the default GL backend.
use egui::{Context, Id, ViewportId};
use std::sync::{Arc, Mutex};
#[derive(Clone, Copy, Debug)]
pub struct ColorTarget {
    /// Whether this window's current output is actually displaying HDR.
    pub hdr: bool,
    /// Absolute luminance used for SDR egui white in this target.
    pub sdr_white_nits: f32,
}
pub trait Presenter: Send {
    /// Whether this viewport's HDR output was presented. None means the native
    /// backend is still resolving the output; this must not wait for the server.
    fn verified_hdr_output(&mut self) -> Option<bool> { Some(false) }

    /// A cached presentation result for an active HDR target. Backends that
    /// render before the output is confirmed must withhold the positive result.
    fn hdr_target_presented(&self) -> bool { true }

    /// Optional native image metadata, scoped to this viewport and paint frame.
    fn native_video(&mut self,_:Arc<dyn std::any::Any+Send+Sync>)->Result<bool,String>{Ok(false)}
    fn supports_native_video(&self)->bool{false}
    /// Opt-in UI-layer reuse. Video callbacks still run for every frame.
    fn cache_ui(&self)->bool{false}
    fn prepare_ui(&mut self,_signature:Option<u64>){}
    /// Conservative physical-pixel bounds for the meshes following a single
    /// callback. Only usable when the callback clears the whole UI layer.
    fn set_overlay_bounds(&mut self, _bounds: Option<[f32; 4]>) {}
    fn ui_reused(&self)->bool{false}
    fn invalidate_ui(&mut self){}

    /// Probe queue readiness before locking a shared render target or running
    /// paint callbacks. False defers this paint while UI/input keep progressing.
    /// Implementations must not wait for the GPU or consume a decoded frame.
    fn prepare_frame(&mut self, _size: [u32; 2], _vsync: bool) -> Result<bool, String> { Ok(true) }

    /// Bind the render target before clear/egui painting. Called on the owning
    /// native GL thread with its context current. No UI lock is held.
    fn begin(&mut self, size: [u32; 2]) -> Result<ColorTarget, String>;
    /// Present the complete UI and restore the default framebuffer.
    fn present(&mut self, vsync: bool) -> Result<(), String>;
    /// The native queue was busy. Return to the input event loop before retrying
    /// the latest composition; this must never be reported as a target failure.
    fn present_deferred(&self) -> bool { false }
    /// Unbind the target, including hidden/minimized frames that do not present.
    fn finish(&mut self);
    /// Detach custom window content when returning to normal presentation.
    fn deactivate(&mut self) -> Result<(), String>;
}
struct State {
    presenter: Box<dyn Presenter>,
    vsync: bool,
    color: ColorTarget,
    active: bool,
    paint_ready: bool,
}
#[derive(Clone)]
pub(crate) struct Surface(Arc<Mutex<State>>);
fn key(viewport: ViewportId) -> Id {
    Id::new(("eframe-glow-presentation", viewport))
}
/// Install only after the target and its sharing API have been verified.
/// Remove it on the GL thread while the native context is still current.
pub fn install(ctx: &Context, presenter: Box<dyn Presenter>, vsync: bool, color: ColorTarget) {
    let id = key(ctx.viewport_id());
    ctx.data_mut(|data| {
        data.insert_temp(
            id,
            Surface(Arc::new(Mutex::new(State {
                presenter,
                vsync,
                color,
                active: false,
                paint_ready: false,
            }))),
        )
    });
    ctx.request_repaint();
}
pub(crate) fn remove_closed(ctx: &Context, viewport: ViewportId) {
    ctx.data_mut(|data| data.remove::<Surface>(key(viewport)));
}
pub fn remove(ctx: &Context, viewport: ViewportId) {
    let old = ctx.data(|data| data.get_temp::<Surface>(key(viewport)));
    remove_closed(ctx, viewport);
    if let Some(old) = old {
        crate::vsync::request_for(ctx, viewport, old.0.lock().unwrap().vsync);
    }
}
pub fn color_target_for(ctx: &Context, viewport: ViewportId) -> Option<ColorTarget> {
    let surface = ctx.data(|data| data.get_temp::<Surface>(key(viewport)))?;
    let state = surface.0.lock().unwrap();
    state.active.then_some(state.color)
}
/// What the active viewport is displaying. An HDR draw target whose actual
/// output is still awaiting confirmation has no known display color yet.
pub fn displayed_hdr_for(ctx: &Context, viewport: ViewportId) -> Option<bool> {
    let Some(surface) = ctx.data(|data| data.get_temp::<Surface>(key(viewport))) else {
        return Some(false);
    };
    let state = surface.0.lock().unwrap();
    if !state.active || !state.color.hdr { return Some(false); }
    state.presenter.hdr_target_presented().then_some(true)
}

/// Color capability of a verified, possibly inactive surface.
pub fn available_color_for(ctx: &Context, viewport: ViewportId) -> Option<ColorTarget> {
    let surface = ctx.data(|data| data.get_temp::<Surface>(key(viewport)))?;
    let color = surface.0.lock().unwrap().color;
    Some(color)
}
/// Ask the current native owner about this viewport's actual output.
pub fn verified_hdr_output(ctx: &Context, viewport: ViewportId) -> Option<bool> {
    let Some(surface) = ctx.data(|data| data.get_temp::<Surface>(key(viewport))) else {
        return Some(false);
    };
    let mut state = surface.0.lock().unwrap();
    if state.active {state.presenter.verified_hdr_output()} else {Some(false)}
}
pub fn native_video_available(ctx:&Context,viewport:ViewportId)->bool{
    ctx.data(|d|d.get_temp::<Surface>(key(viewport))).is_some_and(|s|s.0.lock().unwrap().presenter.supports_native_video())
}
pub fn native_video(ctx:&Context,viewport:ViewportId,image:Arc<dyn std::any::Any+Send+Sync>)->Result<bool,String>{
    let Some(surface)=ctx.data(|d|d.get_temp::<Surface>(key(viewport))) else{return Ok(false);};
    let mut state=surface.0.lock().unwrap();if !state.active{return Ok(false);}
    state.presenter.native_video(image)
}
/// Hash UI meshes only; callback payloads are live per-frame video metadata.
/// Effective texture changes force repaint, as do dimensions, DPI, clips and
/// clear color. Query the painter lazily so ordinary GL windows pay no atlas
/// comparison cost for a presentation cache they do not use.
pub(crate) fn prepare_ui(ctx:&Context,viewport:ViewportId,size:[u32;2],ppp:f32,primitives:&[egui::ClippedPrimitive],textures_unchanged:impl FnOnce()->bool,clear:[f32;4]) {
    let Some(surface)=ctx.data(|d|d.get_temp::<Surface>(key(viewport))) else{return;};
    let mut state=surface.0.lock().unwrap();if !state.active||!state.presenter.cache_ui(){return;}
    use std::hash::{Hash,Hasher};
    let mut hash=std::collections::hash_map::DefaultHasher::new();
    size.hash(&mut hash);ppp.to_bits().hash(&mut hash);clear.map(f32::to_bits).hash(&mut hash);
    let rect=|r:egui::Rect|[r.min.x.to_bits(),r.min.y.to_bits(),r.max.x.to_bits(),r.max.y.to_bits()];
    // The video callback can clear earlier primitives. Track only geometry
    // drawn after it, in the same pass that computes the UI signature.
    let mut callbacks = 0;
    let mut bounds = egui::Rect::NOTHING;
    let mut valid = ppp > 0. && ppp.is_finite();
    for p in primitives {
        rect(p.clip_rect).hash(&mut hash);
        match &p.primitive {
            egui::epaint::Primitive::Mesh(mesh)=>{
                0u8.hash(&mut hash);mesh.texture_id.hash(&mut hash);mesh.indices.hash(&mut hash);
                for v in &mesh.vertices {
                    if callbacks == 1 {
                        if v.pos.is_finite() { bounds.extend_with(v.pos); } else { valid = false; }
                    }
                    v.pos.x.to_bits().hash(&mut hash);v.pos.y.to_bits().hash(&mut hash);
                    v.uv.x.to_bits().hash(&mut hash);v.uv.y.to_bits().hash(&mut hash);
                    v.color.to_array().hash(&mut hash);
                }
            },
            egui::epaint::Primitive::Callback(c)=>{callbacks+=1;1u8.hash(&mut hash);rect(c.rect).hash(&mut hash);},
        }
    }
    let signature=textures_unchanged().then(||hash.finish());
    // Deltas may be uploaded even when admission defers the overlay paint.
    // Changed texture contents must invalidate the previously painted layer.
    // Admission alone must keep it reusable for static scenes.
    if signature.is_none() {state.presenter.invalidate_ui();}
    let coverage = (valid && callbacks == 1).then(|| {
        if bounds.is_negative() {
            [0.; 4]
        } else {
            // Allow for raster rounding and the bilinear filter footprint.
            let lo = bounds.min * ppp - egui::Vec2::splat(2.);
            let hi = bounds.max * ppp + egui::Vec2::splat(2.);
            [lo.x, lo.y, hi.x, hi.y]
        }
    });
    state.presenter.set_overlay_bounds(coverage);
    state.presenter.prepare_ui(signature);
}
pub fn ui_reused(ctx:&Context,viewport:ViewportId)->bool{
    ctx.data(|d|d.get_temp::<Surface>(key(viewport))).is_some_and(|s|{let state=s.0.lock().unwrap();state.active&&state.presenter.ui_reused()})
}
pub fn invalidate_ui(ctx:&Context,viewport:ViewportId){
    if let Some(surface)=ctx.data(|d|d.get_temp::<Surface>(key(viewport))){surface.0.lock().unwrap().presenter.invalidate_ui();ctx.request_repaint();}
}
/// The active stream owns whether this viewport needs the custom surface.
pub fn set_active(ctx: &Context, viewport: ViewportId, active: bool, vsync: bool) {
    let Some(surface) = ctx.data(|data| data.get_temp::<Surface>(key(viewport))) else {
        return;
    };
    let result = {
        let mut state = surface.0.lock().unwrap();
        state.vsync = vsync;
        if state.active == active {
            return;
        }
        state.active = active;
        if active {
            Ok(())
        } else {
            state.presenter.finish();
            state.presenter.deactivate()
        }
    };
    if let Err(error) = result {
        log::error!("custom Glow deactivation failed: {error}");
        remove(ctx, viewport);
    }
    crate::vsync::request_for(ctx, viewport, vsync);
}
pub(crate) fn begin(ctx: &Context, viewport: ViewportId, size: [u32; 2]) -> Option<Surface> {
    let surface = ctx.data(|data| data.get_temp::<Surface>(key(viewport)))?;
    // An inactive native surface must leave pending swap control for the
    // ordinary drawable; acknowledging it here would never set WGL's interval.
    if !surface.0.lock().unwrap().active {return None;}
    crate::vsync::apply(ctx, viewport, false, |enabled| {surface.set_vsync(enabled); Ok(())});
    let result = {
        let mut state = surface.0.lock().unwrap();
        if !state.active { return None; }
        let vsync = state.vsync;
        state.paint_ready = false;
        state.presenter.prepare_frame(size, vsync).and_then(|ready| {
            if ready {
                state.presenter.begin(size).map(|color| {state.color = color; state.paint_ready = true;})
            } else {Ok(())}
        })
    };
    match result {
        Ok(()) => Some(surface),
        Err(error) => {
            log::error!("custom Glow target failed: {error}");
            remove(ctx, viewport);
            None
        }
    }
}
impl Surface {
    pub fn paint_ready(&self) -> bool {self.0.lock().unwrap().paint_ready}
    pub fn finish(&self) {
        let mut state=self.0.lock().unwrap();
        if state.paint_ready {state.presenter.finish();}
    }
    pub fn set_vsync(&self, enabled: bool) {
        self.0.lock().unwrap().vsync = enabled;
    }
    pub fn present(&self, ctx: &Context, viewport: ViewportId) -> Result<(), String> {
        let deferred = {
            let mut state = self.0.lock().unwrap();
            let vsync = state.vsync;
            if state.paint_ready {
                state.presenter.present(vsync)?;
                state.presenter.present_deferred()
            } else {true}
        };
        if deferred {
            // egui subtracts predicted_dt from delayed repaint requests. This
            // call follows Present, so compensate it to leave a real idle gap
            // for the event pump rather than spinning immediate redraws.
            let prediction = ctx.input_for(viewport, |input|
                std::time::Duration::try_from_secs_f32(input.predicted_dt).unwrap_or_default());
            ctx.request_repaint_after_for(prediction.saturating_add(std::time::Duration::from_millis(2)), viewport);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admission_precedes_render_target_and_busy_never_becomes_gl_fallback() {
        use std::sync::atomic::{AtomicBool,Ordering};
        struct Gate {
            ready:Arc<AtomicBool>,
            calls:Arc<Mutex<Vec<&'static str>>>,
            intervals:Arc<Mutex<Vec<bool>>>,
        }
        impl Presenter for Gate {
            fn cache_ui(&self)->bool {true}
            fn prepare_frame(&mut self,_:[u32;2],vsync:bool)->Result<bool,String>{
                self.intervals.lock().unwrap().push(vsync);
                Ok(self.ready.load(Ordering::Acquire))
            }
            fn invalidate_ui(&mut self){self.calls.lock().unwrap().push("invalidate");}
            fn begin(&mut self,_:[u32;2])->Result<ColorTarget,String>{
                self.calls.lock().unwrap().push("lock-target");
                Ok(ColorTarget{hdr:false,sdr_white_nits:80.})
            }
            fn present(&mut self,_:bool)->Result<(),String>{self.calls.lock().unwrap().push("present");Ok(())}
            fn finish(&mut self){self.calls.lock().unwrap().push("unlock-target");}
            fn deactivate(&mut self)->Result<(),String>{Ok(())}
        }
        let ctx=Context::default();let viewport=ViewportId::ROOT;
        let ready=Arc::new(AtomicBool::new(false));
        let calls=Arc::new(Mutex::new(vec![]));let intervals=Arc::new(Mutex::new(vec![]));
        install(&ctx,Box::new(Gate{ready:ready.clone(),calls:calls.clone(),intervals:intervals.clone()}),true,
            ColorTarget{hdr:false,sdr_white_nits:80.});
        set_active(&ctx,viewport,true,true);
        for _ in 0..3 {let _=ctx.run(egui::RawInput::default(),|_|{});}
        prepare_ui(&ctx,viewport,[640,480],1.,&[],||true,[0.;4]);
        let deferred=begin(&ctx,viewport,[640,480]).expect("busy keeps custom surface; no SwapBuffers fallback");
        assert!(!deferred.paint_ready());
        deferred.present(&ctx,viewport).unwrap();deferred.finish();
        assert!(calls.lock().unwrap().is_empty(),"no target lock/unlock, Present or cache churn during admission deferral");
        prepare_ui(&ctx,viewport,[640,480],1.,&[],||false,[0.;4]);
        assert_eq!(*calls.lock().unwrap(),["invalidate"],"a texture delta invalidates cached overlay even while drawing is deferred");
        assert!(color_target_for(&ctx,viewport).is_some());
        let mut input=egui::RawInput::default();input.events.push(egui::Event::PointerMoved(egui::pos2(19.,27.)));
        let _=ctx.run(input,|ctx|assert_eq!(ctx.pointer_latest_pos(),Some(egui::pos2(19.,27.))));
        // A policy change is applied before the next admission, rather than
        // leaving it until Present after target locking and video conversion.
        crate::vsync::request_for(&ctx,viewport,false);
        ready.store(true,Ordering::Release);
        let admitted=begin(&ctx,viewport,[640,480]).unwrap();assert!(admitted.paint_ready());
        admitted.present(&ctx,viewport).unwrap();admitted.finish();
        assert_eq!(*intervals.lock().unwrap(),[true,false]);
        assert_eq!(*calls.lock().unwrap(),["invalidate","lock-target","present","unlock-target"]);
    }

    #[test]
    fn busy_native_queue_yields_and_retries_only_its_own_viewport() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Busy {
            busy: Arc<AtomicBool>,
            intervals: Arc<Mutex<Vec<bool>>>,
        }
        impl Presenter for Busy {
            fn begin(&mut self, _: [u32; 2]) -> Result<ColorTarget, String> {
                Ok(ColorTarget { hdr: false, sdr_white_nits: 80. })
            }
            fn present(&mut self, vsync: bool) -> Result<(), String> {
                self.intervals.lock().unwrap().push(vsync);
                Ok(())
            }
            fn present_deferred(&self) -> bool { self.busy.load(Ordering::Acquire) }
            fn finish(&mut self) {}
            fn deactivate(&mut self) -> Result<(), String> { Ok(()) }
        }
        let ctx = Context::default();
        let viewport = ViewportId::ROOT;
        let busy = Arc::new(AtomicBool::new(true));
        let intervals = Arc::new(Mutex::new(vec![]));
        install(&ctx, Box::new(Busy { busy: busy.clone(), intervals: intervals.clone() }), true,
            ColorTarget { hdr: false, sdr_white_nits: 80. });
        set_active(&ctx, viewport, true, true);
        let surface = begin(&ctx, viewport, [640, 480]).unwrap();
        for _ in 0..3 { let _ = ctx.run(egui::RawInput::default(), |_| {}); }
        let requests = Arc::new(Mutex::new(vec![]));
        let captured = requests.clone();
        ctx.set_request_repaint_callback(move |request| {
            captured.lock().unwrap().push((request.viewport_id, request.delay));
        });
        surface.present(&ctx, viewport).unwrap();
        assert_eq!(*requests.lock().unwrap(), [(viewport, std::time::Duration::from_millis(2))]);
        assert!(color_target_for(&ctx, viewport).is_some(), "busy must keep the native target active");
        // The event loop can run another UI/input pass while the native queue is
        // still busy, without disabling this viewport's VSync or affecting others.
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::PointerMoved(egui::pos2(42., 17.)));
        let _ = ctx.run(input, |ctx| assert_eq!(ctx.pointer_latest_pos(), Some(egui::pos2(42., 17.))));
        busy.store(false, Ordering::Release);
        requests.lock().unwrap().clear();
        surface.present(&ctx, viewport).unwrap();
        assert!(requests.lock().unwrap().is_empty(), "successful presentation must not start a repaint loop");
        assert_eq!(*intervals.lock().unwrap(), [true, true]);
    }
    #[derive(Default)]
    struct CacheProbe {
        enabled: bool,
        coverage: Arc<Mutex<Vec<Option<[f32; 4]>>>>,
        keys: Arc<Mutex<Vec<Option<u64>>>>,
    }
    impl Presenter for CacheProbe {
        fn cache_ui(&self) -> bool { self.enabled }
        fn set_overlay_bounds(&mut self, bounds: Option<[f32; 4]>) {
            self.coverage.lock().unwrap().push(bounds);
        }
        fn prepare_ui(&mut self, key: Option<u64>) { self.keys.lock().unwrap().push(key); }
        fn begin(&mut self, _: [u32; 2]) -> Result<ColorTarget, String> {
            Ok(ColorTarget { hdr: false, sdr_white_nits: 80. })
        }
        fn present(&mut self, _: bool) -> Result<(), String> { Ok(()) }
        fn finish(&mut self) {}
        fn deactivate(&mut self) -> Result<(), String> { Ok(()) }
    }

    #[test]
    fn coverage_requires_one_callback_and_bounds_only_its_following_meshes() {
        use egui::{epaint::Primitive, pos2, ClippedPrimitive, Mesh, PaintCallback, Rect};
        let ctx = Context::default();
        let probe = CacheProbe { enabled: true, ..Default::default() };
        let coverage = probe.coverage.clone();
        let color = ColorTarget { hdr: false, sdr_white_nits: 80. };
        install(&ctx, Box::new(probe), false, color);
        set_active(&ctx, ViewportId::ROOT, true, false);
        let screen = Rect::from_min_max(pos2(0., 0.), pos2(320., 240.));
        let mesh = |rect| {
            let mut mesh = Mesh::default();
            mesh.add_colored_rect(rect, egui::Color32::WHITE);
            ClippedPrimitive { clip_rect: screen, primitive: Primitive::Mesh(mesh) }
        };
        let callback = || ClippedPrimitive {
            clip_rect: screen,
            primitive: Primitive::Callback(PaintCallback { rect: screen, callback: Arc::new(()) }),
        };
        let paint = |ppp, primitives: &[ClippedPrimitive]| {
            prepare_ui(&ctx, ViewportId::ROOT, [640, 480], ppp, primitives, || true, [0.; 4]);
            coverage.lock().unwrap().pop().unwrap()
        };
        let hud = || mesh(Rect::from_min_max(pos2(10., 16.), pos2(40., 24.)));
        let menu = || mesh(Rect::from_min_max(pos2(25., 8.), pos2(90., 60.)));
        assert_eq!(paint(2., &[mesh(screen), callback(), hud(), menu()]), Some([18., 14., 182., 122.]));
        assert_eq!(paint(1.5, &[callback(), hud()]), Some([13., 22., 62., 38.]));
        assert_eq!(paint(2., &[mesh(screen), callback()]), Some([0.; 4]));
        assert_eq!(paint(2., &[hud()]), None);
        assert_eq!(paint(2., &[callback(), hud(), callback()]), None);
        assert_eq!(paint(f32::NAN, &[callback(), hud()]), None);
        let mut invalid = hud();
        if let Primitive::Mesh(mesh) = &mut invalid.primitive { mesh.vertices[0].pos.x = f32::NAN; }
        assert_eq!(paint(2., &[callback(), invalid]), None);
    }

    #[test]
    fn texture_content_proof_is_lazy_and_dpi_remains_part_of_ui_identity() {
        let ctx = Context::default();
        let viewport = ViewportId::ROOT;
        let keys = Arc::new(Mutex::new(vec![]));
        let color = ColorTarget { hdr: false, sdr_white_nits: 80. };
        prepare_ui(&ctx, viewport, [640, 480], 1., &[], || panic!("no surface"), [0.; 4]);
        install(&ctx, Box::new(CacheProbe { enabled: false, keys: keys.clone(), ..Default::default() }), false, color);
        set_active(&ctx, viewport, true, false);
        prepare_ui(&ctx, viewport, [640, 480], 1., &[], || panic!("cache disabled"), [0.; 4]);
        install(&ctx, Box::new(CacheProbe { enabled: true, keys: keys.clone(), ..Default::default() }), false, color);
        prepare_ui(&ctx, viewport, [640, 480], 1., &[], || panic!("inactive surface"), [0.; 4]);
        set_active(&ctx, viewport, true, false);
        prepare_ui(&ctx, viewport, [640, 480], 1., &[], || true, [0.; 4]);
        prepare_ui(&ctx, viewport, [640, 480], 1., &[], || false, [0.; 4]);
        prepare_ui(&ctx, viewport, [640, 480], 1., &[], || true, [0.; 4]);
        prepare_ui(&ctx, viewport, [640, 480], 1.5, &[], || true, [0.; 4]);
        let keys = keys.lock().unwrap();
        assert!(keys[0].is_some());
        assert!(keys[1].is_none());
        assert_eq!(keys[0], keys[2]);
        assert_ne!(keys[0], keys[3]);
    }

    struct Mock(Arc<Mutex<Vec<&'static str>>>);
    impl Presenter for Mock {
        fn begin(&mut self, _: [u32; 2]) -> Result<ColorTarget, String> {
            self.0.lock().unwrap().push("begin");
            Ok(ColorTarget {
                hdr: true,
                sdr_white_nits: 240.,
            })
        }
        fn present(&mut self, vsync: bool) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push(if vsync { "vsync" } else { "immediate" });
            Ok(())
        }
        fn finish(&mut self) {
            self.0.lock().unwrap().push("finish");
        }
        fn deactivate(&mut self) -> Result<(), String> {
            self.0.lock().unwrap().push("detach");
            Ok(())
        }
    }
    #[test]
    fn inactive_surface_never_presents_and_owner_changes_restore_swap_control() {
        let ctx = Context::default();
        let viewport = ViewportId::ROOT;
        let calls = Arc::new(Mutex::new(vec![]));
        install(
            &ctx,
            Box::new(Mock(calls.clone())),
            false,
            ColorTarget {
                hdr: true,
                sdr_white_nits: 80.,
            },
        );
        assert!(available_color_for(&ctx, viewport).is_some());
        assert!(color_target_for(&ctx, viewport).is_none());
        assert!(begin(&ctx, viewport, [640, 480]).is_none());
        assert!(calls.lock().unwrap().is_empty());
        set_active(&ctx, viewport, true, true);
        let surface = begin(&ctx, viewport, [640, 480]).unwrap();
        surface.present(&ctx, viewport).unwrap();
        surface.finish();
        assert_eq!(
            color_target_for(&ctx, viewport).unwrap().sdr_white_nits,
            240.
        );
        set_active(&ctx, viewport, false, false);
        set_active(&ctx, viewport, false, false);
        assert!(begin(&ctx, viewport, [640, 480]).is_none());
        assert_eq!(
            *calls.lock().unwrap(),
            ["begin", "vsync", "finish", "finish", "detach"]
        );
        let mut applied = None;
        crate::vsync::apply(&ctx, viewport, false, |v| {
            applied = Some(v);
            Ok(())
        });
        assert_eq!(applied, Some(false));
        remove_closed(&ctx, viewport);
        assert!(available_color_for(&ctx, viewport).is_none());
    }
}

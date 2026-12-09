//! Native resize gestures for our undecorated window.
use eframe::egui::{self, viewport::ResizeDirection as D, CursorIcon as C};

pub(crate) mod mirror;

use uu_core::client_settings::LocalDisplay;
use winit::monitor::MonitorHandle;

fn viewport_display(
    ctx: &egui::Context,
    viewport: egui::ViewportId,
    read: impl FnOnce(MonitorHandle) -> LocalDisplay,
) -> LocalDisplay {
    #[cfg(test)]
    if let Some(display) = ctx
        .data(|data| data.get_temp::<LocalDisplay>(egui::Id::new(("test-local-display", viewport))))
    {
        return display;
    }
    eframe::viewport_window_for(ctx, viewport)
        .and_then(|window| window.current_monitor())
        .map(read)
        .unwrap_or_default()
}

fn monitor_mode(monitor: MonitorHandle) -> LocalDisplay {
    let size = monitor.size();
    LocalDisplay {
        size: Some([size.width, size.height]),
        refresh_millihz: monitor.refresh_rate_millihertz(),
    }
}

pub fn local_display(ctx: &egui::Context, viewport: egui::ViewportId) -> LocalDisplay {
    viewport_display(ctx, viewport, monitor_mode)
}

/// Query the desktop mode when the user requests a virtual-display operation.
pub(super) fn virtual_display_local_mode(
    ctx: &egui::Context,
    viewport: egui::ViewportId,
) -> LocalDisplay {
    read_virtual_mode(ctx, viewport, false)
}

/// A menu can draw every video frame. Only its availability hint may reuse a
/// recent Windows CCD query, and only while this viewport stays on that monitor.
pub(super) fn virtual_display_local_mode_hint(
    ctx: &egui::Context,
    viewport: egui::ViewportId,
) -> LocalDisplay {
    read_virtual_mode(ctx, viewport, true)
}

fn read_virtual_mode(ctx: &egui::Context, viewport: egui::ViewportId, _hint: bool) -> LocalDisplay {
    viewport_display(ctx, viewport, |monitor| {
        #[cfg(windows)]
        {
            use winit::platform::windows::MonitorHandleExtWindows;
            let id = egui::Id::new(("virtual-display-mode", viewport));
            let handle = monitor.hmonitor();
            if _hint {
                if let Some(mode) = ctx.data(|data| {
                    data.get_temp::<MonitorModeHint>(id)
                        .and_then(|hint| hint.get(handle, std::time::Instant::now()))
                }) {
                    return mode;
                }
            }
            let mode = windows_monitor_mode(handle).unwrap_or_default();
            ctx.data_mut(|data| {
                data.insert_temp(
                    id,
                    MonitorModeHint {
                        handle,
                        measured: std::time::Instant::now(),
                        mode,
                    },
                )
            });
            mode
        }
        #[cfg(target_os = "linux")]
        {
            use winit::platform::wayland::MonitorHandleExtWayland;
            monitor
                .current_desktop_mode()
                .map(|(size, rate)| LocalDisplay {
                    size: Some([size.width, size.height]),
                    refresh_millihz: Some(rate),
                })
                .unwrap_or_default()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        monitor_mode(monitor)
    })
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
struct MonitorModeHint {
    handle: isize,
    measured: std::time::Instant,
    mode: LocalDisplay,
}

#[cfg(any(windows, test))]
impl MonitorModeHint {
    fn get(self, handle: isize, now: std::time::Instant) -> Option<LocalDisplay> {
        (self.handle == handle
            && now.saturating_duration_since(self.measured) < std::time::Duration::from_millis(250))
        .then_some(self.mode)
    }
}

#[cfg(any(windows, test))]
fn consistent_source_mode<T: Eq>(
    paths: impl IntoIterator<Item = (T, [u32; 2], u32, u32)>,
) -> Option<LocalDisplay> {
    let mut first = None;
    for (source, size, numerator, denominator) in paths {
        if size.contains(&0) || denominator == 0 || numerator == 0 {
            return None;
        }
        let rate =
            (u64::from(numerator) * 1000 + u64::from(denominator) / 2) / u64::from(denominator);
        let rate = u32::try_from(rate).ok().filter(|rate| *rate > 0)?;
        let value = (
            source,
            LocalDisplay {
                size: Some(size),
                refresh_millihz: Some(rate),
            },
        );
        if first.as_ref().is_some_and(|previous| previous != &value) {
            return None;
        }
        first = Some(value);
    }
    first.map(|(_, mode)| mode)
}

#[cfg(windows)]
mod ccd {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::{
        Devices::Display::*,
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        Graphics::Gdi::{GetMonitorInfoW, MONITORINFOEXW},
    };

    pub(super) fn monitor_info(handle: isize) -> Option<MONITORINFOEXW> {
        let mut info: MONITORINFOEXW = unsafe { zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        (unsafe { GetMonitorInfoW(handle as _, &mut info.monitorInfo) } != 0).then_some(info)
    }

    pub(super) fn source_name(source: DISPLAYCONFIG_PATH_SOURCE_INFO) -> Option<Vec<u16>> {
        let mut name: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { zeroed() };
        name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        name.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        name.header.adapterId = source.adapterId;
        name.header.id = source.id;
        (unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0)
            .then(|| wide(&name.viewGdiDeviceName).to_vec())
    }

    pub(super) fn wide(value: &[u16]) -> &[u16] {
        &value[..value.iter().position(|&c| c == 0).unwrap_or(value.len())]
    }

    pub(super) struct Configuration {
        pub(super) paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    impl Configuration {
        pub(super) fn active() -> Option<Self> {
            // With the non-virtual-mode-aware layout the entire modeInfoIdx
            // selects the source mode. Retry if paths changed during the read.
            for _ in 0..3 {
                let (mut path_count, mut mode_count) = (0, 0);
                if unsafe {
                    GetDisplayConfigBufferSizes(
                        QDC_ONLY_ACTIVE_PATHS,
                        &mut path_count,
                        &mut mode_count,
                    )
                } != ERROR_SUCCESS
                    || !(1..=4096).contains(&path_count)
                    || !(1..=16384).contains(&mode_count)
                {
                    return None;
                }
                let mut paths =
                    vec![unsafe { zeroed::<DISPLAYCONFIG_PATH_INFO>() }; path_count as usize];
                let mut modes =
                    vec![unsafe { zeroed::<DISPLAYCONFIG_MODE_INFO>() }; mode_count as usize];
                let status = unsafe {
                    QueryDisplayConfig(
                        QDC_ONLY_ACTIVE_PATHS,
                        &mut path_count,
                        paths.as_mut_ptr(),
                        &mut mode_count,
                        modes.as_mut_ptr(),
                        std::ptr::null_mut(),
                    )
                };
                if status == ERROR_INSUFFICIENT_BUFFER {
                    continue;
                }
                if status != ERROR_SUCCESS
                    || path_count as usize > paths.len()
                    || mode_count as usize > modes.len()
                {
                    return None;
                }
                paths.truncate(path_count as usize);
                modes.truncate(mode_count as usize);
                return Some(Self { paths, modes });
            }
            None
        }

        pub(super) fn mode(
            &self,
            source: DISPLAYCONFIG_PATH_SOURCE_INFO,
        ) -> Option<DISPLAYCONFIG_SOURCE_MODE> {
            let mode = self
                .modes
                .get(unsafe { source.Anonymous.modeInfoIdx } as usize)?;
            (mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && mode.id == source.id
                && mode.adapterId.HighPart == source.adapterId.HighPart
                && mode.adapterId.LowPart == source.adapterId.LowPart)
                .then(|| unsafe { mode.Anonymous.sourceMode })
        }
    }
}

#[cfg(windows)]
fn windows_monitor_mode(handle: isize) -> Option<LocalDisplay> {
    let monitor = ccd::monitor_info(handle)?;
    let config = ccd::Configuration::active()?;
    let mut matches = Vec::new();
    for path in &config.paths {
        let source = path.sourceInfo;
        if ccd::source_name(source)? != ccd::wide(&monitor.szDevice) {
            continue;
        }
        let geometry = config.mode(source)?;
        let refresh = path.targetInfo.refreshRate;
        matches.push((
            (
                source.adapterId.HighPart,
                source.adapterId.LowPart,
                source.id,
            ),
            [geometry.width, geometry.height],
            refresh.Numerator,
            refresh.Denominator,
        ));
    }
    consistent_source_mode(matches)
}

#[cfg(test)]
mod virtual_mode_tests {
    use super::*;

    #[test]
    fn current_mode_requires_consistent_clones_and_uses_fractional_refresh() {
        let path = (1, [1440, 2560], 60_000, 1001);
        let expected = LocalDisplay {
            size: Some([1440, 2560]),
            refresh_millihz: Some(59_940),
        };
        assert_eq!(
            consistent_source_mode([path, (1, path.1, 120_000, 2002)]),
            Some(expected)
        );
        assert_eq!(consistent_source_mode([path, (1, path.1, 60, 1)]), None);
        assert_eq!(
            consistent_source_mode([path, (2, path.1, path.2, path.3)]),
            None
        );
        for invalid in [
            (1, [0, 1080], 60, 1),
            (1, path.1, 60, 0),
            (1, path.1, 0, 1),
            (1, path.1, u32::MAX, 1),
        ] {
            assert_eq!(consistent_source_mode([invalid]), None);
        }
        assert_eq!(consistent_source_mode::<i32>([]), None);
    }

    #[test]
    fn menu_hint_expires_and_never_follows_a_window_onto_another_monitor() {
        let now = std::time::Instant::now();
        let hint = MonitorModeHint {
            handle: 1,
            measured: now,
            mode: LocalDisplay::default(),
        };
        assert_eq!(hint.get(1, now), Some(hint.mode));
        assert_eq!(hint.get(2, now), None);
        assert_eq!(
            hint.get(1, now + std::time::Duration::from_millis(250)),
            None
        );
    }
}

/// Floating windows receive native chrome; fullscreen and maximized windows
/// must retain their exact rectangular client geometry.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appearance {
    pub floating: bool,
    pub focused: bool,
}
#[cfg(any(windows, test))]
impl Appearance {
    pub fn new(fullscreen: bool, maximized: bool, focused: bool) -> Self {
        Self { floating: !fullscreen && !maximized, focused }
    }
}

pub fn border_color(focused: bool) -> egui::Color32 {
    if focused { egui::Color32::from_rgb(122, 143, 166) }
    else { egui::Color32::from_rgb(165, 177, 191) }
}

/// Opaque, one-physical-pixel fallback for compositors without custom-frame
/// shadows or corner support. It never changes layout or intercepts input.
pub fn paint_frame(ctx: &egui::Context) {
    let viewport = ctx.input(|i| i.viewport().clone());
    if viewport.fullscreen == Some(true) || viewport.maximized == Some(true) {
        return;
    }
    let pixel = 1.0 / ctx.pixels_per_point();
    ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("application-window-border")))
        .rect_stroke(ctx.screen_rect().shrink(pixel * 0.5), 0.0,
            egui::Stroke::new(pixel, border_color(ctx.input(|i| i.focused))));
}

const RESIZE_EDGE: f32 = 6.0;

pub fn exclude_resize_border(ctx: &egui::Context, fullscreen: bool, blocked: &mut Vec<egui::Rect>) {
    if fullscreen || ctx.input(|i| i.viewport().maximized.unwrap_or(false)) { return; }
    let r = ctx.screen_rect();
    let inner = r.shrink(RESIZE_EDGE);
    blocked.extend([
        egui::Rect::from_min_max(r.min, egui::pos2(inner.left(), r.bottom())),
        egui::Rect::from_min_max(egui::pos2(inner.right(), r.top()), r.max),
        egui::Rect::from_min_max(r.min, egui::pos2(r.right(), inner.top())),
        egui::Rect::from_min_max(egui::pos2(r.left(), inner.bottom()), r.max),
    ]);
}

pub fn resize_border(ctx: &egui::Context, fullscreen: bool) -> bool {
    if fullscreen || ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return false;
    }
    let press = ctx.input(|i| i.events.iter().find_map(|event| match event {
        egui::Event::PointerButton {pos, button: egui::PointerButton::Primary, pressed: true, ..} => Some(*pos),
        _ => None,
    }));
    let Some(p) = press.or_else(|| ctx.input(|i|i.pointer.hover_pos())) else {
        return false;
    };
    let r = ctx.screen_rect();
    if !r.contains(p) {
        return false;
    }
    let edge = RESIZE_EDGE;
    let corner = 16.0;
    let left = p.x < r.left() + edge;
    let right = p.x > r.right() - edge;
    let top = p.y < r.top() + edge;
    let bottom = p.y > r.bottom() - edge;
    let direction = if (left && p.y < r.top() + corner) || (top && p.x < r.left() + corner) {
        Some((D::NorthWest, C::ResizeNwSe))
    } else if (right && p.y < r.top() + corner) || (top && p.x > r.right() - corner) {
        Some((D::NorthEast, C::ResizeNeSw))
    } else if (left && p.y > r.bottom() - corner) || (bottom && p.x < r.left() + corner) {
        Some((D::SouthWest, C::ResizeNeSw))
    } else if (right && p.y > r.bottom() - corner) || (bottom && p.x > r.right() - corner) {
        Some((D::SouthEast, C::ResizeNwSe))
    } else if left {
        Some((D::West, C::ResizeHorizontal))
    } else if right {
        Some((D::East, C::ResizeHorizontal))
    } else if top {
        Some((D::North, C::ResizeVertical))
    } else if bottom {
        Some((D::South, C::ResizeVertical))
    } else {
        None
    };
    if let Some((direction, cursor)) = direction {
        ctx.set_cursor_icon(cursor);
        if press.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
        }
        return true;
    }
    false
}

pub const CONNECTION_BAR_HEIGHT: f32 = crate::theme::TOOLBAR_HEIGHT + 8.0;

// Native size requests can update the API's cached size before the compositor
// applies them. Keep ownership through a short stable observation interval,
// including a late configure that restores a smaller size. Never block input
// or keep fighting an uncooperative window manager indefinitely.
struct SizeTransition {
    target: egui::Vec2,
    position:Option<egui::Pos2>,
    started: std::time::Instant,
    stable_since: Option<std::time::Instant>,
}
#[derive(Debug,PartialEq,Eq)]
enum SizeProgress { Retry, Waiting, Complete }
impl SizeTransition {
    fn new(target:egui::Vec2,now:std::time::Instant)->Self {Self{target,position:None,started:now,stable_since:None}}
    fn observe(&mut self,actual:egui::Vec2,now:std::time::Instant)->SizeProgress {
        if now.duration_since(self.started)>=std::time::Duration::from_secs(2) {return SizeProgress::Complete;}
        let delta=(actual-self.target).abs();
        if delta.x>1.0 || delta.y>1.0 {
            self.stable_since=None;return SizeProgress::Retry;
        }
        let stable=*self.stable_since.get_or_insert(now);
        if now.duration_since(stable)>=std::time::Duration::from_millis(500) {SizeProgress::Complete}else{SizeProgress::Waiting}
    }
}

/// Fit the complete window inside 80% of the destination work area.
/// Preserve video aspect ratio, including when enlarging a small source.
fn stream_size(video_px: egui::Vec2, pixels_per_point: f32, available: egui::Vec2) -> egui::Vec2 {
    let available = available * 0.8;
    let video = video_px / pixels_per_point;
    let scale = (available.x / video.x)
        .min((available.y - CONNECTION_BAR_HEIGHT).max(1.0) / video.y);
    video * scale + egui::vec2(0.0, CONNECTION_BAR_HEIGHT)
}

#[derive(Default)]
pub struct WindowSizing {
    initialized: bool,
    stream_pending: bool,
    was_streaming: bool,
    settings_page: bool,
    settings_resize_pending:bool,
    canvas_px: Option<egui::Vec2>,
    home_points: Option<egui::Vec2>,
    resizing: bool,
    previous: Option<(f32, egui::Vec2, egui::Rect)>,
    transition: Option<SizeTransition>,
    geometry:Option<Geometry>,
}

impl WindowSizing {
    pub fn set_settings_page(&mut self, open: bool) {
        if open&&!self.settings_page {self.settings_resize_pending=true;}
        if !open {self.settings_resize_pending=false;}
        self.settings_page = open;
    }
    pub fn begin_stream(&mut self) {
        self.stream_pending = true;
    }
    /// A tab uses its container's existing canvas; only its first view sizes it.
    pub fn begin_view(&mut self) {
        if self.canvas_px.is_none() {self.begin_stream();}
    }

    pub fn update(
        &mut self,
        ctx: &egui::Context,
        streaming: bool,
        video_px: Option<egui::Vec2>,
        resize_started: bool,
        native: Option<Geometry>,
    ) {
        self.update_at(ctx,streaming,video_px,resize_started,native,std::time::Instant::now());
    }
    fn update_at(&mut self,ctx:&egui::Context,streaming:bool,video_px:Option<egui::Vec2>,
        resize_started:bool,native:Option<Geometry>,now:std::time::Instant) {
        let viewport = ctx.input(|i| i.viewport().clone());
        if viewport.minimized == Some(true) {
            return;
        }
        let video_layout = streaming && !self.settings_page;
        if video_layout != self.was_streaming {
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(if video_layout {
                egui::vec2(320.0, 200.0)
            } else {
                egui::vec2(560.0, 360.0)
            }));
            self.was_streaming = video_layout;
        }
        if !streaming {
            self.stream_pending = false;
        }
        if viewport.fullscreen == Some(true) || viewport.maximized == Some(true) {
            self.transition=None;
            return;
        }
        let Some(geometry) = native.or_else(|| Geometry::from_context(ctx)) else {
            return;
        };
        let Geometry {
            inner,
            outer,
            work,
            ppp,
        } = geometry;
        let previous_geometry=self.geometry.replace(geometry);
        let native_transfer=self.initialized&&previous_geometry.is_some_and(|old| {
            let monitor=(old.ppp-ppp).abs()>0.01||old.work!=work;
            let moved=(old.outer.min*old.ppp-outer.min*ppp).length()>1.;
            let acknowledged=self.transition.as_ref().and_then(|t|t.position)
                .is_some_and(|expected|(expected-outer.min*ppp).length()<=1.);
            monitor || (moved&&!acknowledged)
        });
        if native_transfer {
            self.transition=None;self.stream_pending=false;self.settings_resize_pending=false;
            self.resizing=false;self.home_points=Some(inner.size());
            if streaming {self.canvas_px=Some((inner.size()-egui::vec2(0.,CONNECTION_BAR_HEIGHT)).max(egui::Vec2::splat(1.))*ppp);}
        }
        // egui-winit converts viewport commands with the current frame's PPP.
        // Never send native geometry measured with the next monitor's DPI
        // through a frame still using the previous scale factor.
        if (ctx.pixels_per_point()-ppp).abs()>0.01 {
            self.transition=None;
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            return;
        }
        let chrome = (outer.size() - inner.size()).max(egui::Vec2::ZERO);
        let available = work.shrink(8.0);
        let capacity = available.size() - chrome;
        // eframe initially stores the primary monitor's minimum as physical
        // pixels. Refresh it after startup/DPI changes before requesting size.
        if !self.initialized
            || self.previous.is_some_and(|(old_ppp, _, old_work)| {
                (old_ppp - ppp).abs() > 0.01 || old_work != work
            })
        {
            let minimum = if video_layout {
                egui::vec2(320.0, 200.0)
            } else {
                egui::vec2(560.0, 360.0)
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(minimum.min(capacity)));
        }
        if native_transfer {
            self.previous=Some((ppp,inner.size(),work));
            self.initialized=true;return;
        }
        if resize_started {
            self.transition=None;self.stream_pending=false;
            self.resizing=true;
        }
        if self.settings_page {
            self.transition=None;
            // A settings page uses the application minimum, even in a live
            // stream process. Keep pending video sizing until the user returns.
            let size=inner.size().max(egui::vec2(560.0,360.0).min(capacity)).min(capacity);
            if std::mem::take(&mut self.settings_resize_pending)&&size!=inner.size() {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                let position=egui::pos2(
                    outer.left().clamp(available.left(),(available.right()-size.x-chrome.x).max(available.left())),
                    outer.top().clamp(available.top(),(available.bottom()-size.y-chrome.y).max(available.top())));
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(position));
            }
            self.previous=Some((ppp,size,work));
            self.initialized=true;
            return;
        }
        if self.resizing {
            if streaming {
                self.canvas_px =
                    Some((inner.size() - egui::vec2(0.0, CONNECTION_BAR_HEIGHT)) * ppp);
            } else {
                self.home_points = Some(inner.size());
            }
            if !ctx.input(|i| i.pointer.primary_down()) {
                self.resizing = false;
            }
        }
        let initial_stream = self.stream_pending && video_px.is_some();
        let mut desired = if initial_stream {
            self.stream_pending = false;
            self.canvas_px = video_px;
            Some(stream_size(video_px.unwrap(), ppp, capacity))
        } else if !self.initialized {
            self.home_points = Some(egui::vec2(1100.0, 760.0));
            Some(self.home_points.unwrap().min(capacity))
        } else {
            None
        };
        if let Some(size)=desired {
            self.transition=Some(SizeTransition::new(size,now));
        } else if let Some(transition)=self.transition.as_mut() {
            match transition.observe(inner.size(),now) {
                SizeProgress::Retry=>desired=Some(transition.target),
                SizeProgress::Complete=>self.transition=None,
                SizeProgress::Waiting=>{},
            }
        }
        if self.transition.is_some() {ctx.request_repaint_after(std::time::Duration::from_millis(50));}
        if let Some(size) = desired {
            let position = if initial_stream || !self.initialized || streaming {
                available.center() - (size + chrome) / 2.0
            } else {
                // Keep the user's placement while fitting the destination monitor.
                egui::pos2(
                    outer.left().clamp(
                        available.left(),
                        (available.right() - size.x - chrome.x).max(available.left()),
                    ),
                    outer.top().clamp(
                        available.top(),
                        (available.bottom() - size.y - chrome.y).max(available.top()),
                    ),
                )
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(position));
            if let Some(transition)=&mut self.transition {transition.position=Some(position*ppp);}
            self.previous = Some((ppp, size, work));
        } else {
            self.previous = Some((ppp, inner.size(), work));
        }
        self.initialized = true;
    }
}

/// Consistent geometry in current native DPI units. Never reconstruct physical
/// coordinates by multiplying an egui rect from a previous DPI event/pass.
#[derive(Clone, Copy, PartialEq)]
pub struct Geometry {
    pub inner: egui::Rect,
    pub outer: egui::Rect,
    pub work: egui::Rect,
    pub ppp: f32,
}

/// Observe geometry independently of the user's requested window mode.
/// This never changes focus, fullscreen, styles or the display configuration.
#[derive(Clone, Copy, PartialEq)]
pub struct Snapshot {
    native: Option<Geometry>,
    logical: egui::Rect,
    ppp: f32,
    focused: bool,
    fullscreen: Option<bool>,
    maximized: Option<bool>,
}
impl Snapshot {
    pub fn new(ctx:&egui::Context,native:Option<Geometry>)->Self {
        let ppp=ctx.pixels_per_point();
        ctx.input(|i|Self{native,logical:i.screen_rect(),ppp,
            focused:i.focused,fullscreen:i.viewport().fullscreen,maximized:i.viewport().maximized})
    }
    pub fn report(&self,ctx:&egui::Context)->serde_json::Value {
        let rect=|r:egui::Rect|[r.left(),r.top(),r.right(),r.bottom()];
        #[cfg(windows)]
        let style=eframe::viewport_window(ctx).and_then(|w|{
            use raw_window_handle::{HasWindowHandle,RawWindowHandle};
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW,GWL_STYLE};
            let RawWindowHandle::Win32(handle)=w.window_handle().ok()?.as_raw() else{return None;};
            Some(unsafe{GetWindowLongPtrW(handle.hwnd.get() as _,GWL_STYLE)} as u32)
        });
        #[cfg(not(windows))]
        let style:Option<u32>={let _=ctx;None};
        serde_json::json!({"event":"window_geometry","focused":self.focused,
            "fullscreen":self.fullscreen,"maximized":self.maximized,"pixels_per_point":self.ppp,
            "logical_screen_rect":rect(self.logical),"native_style":style,
            "native_geometry":self.native.map(|g|serde_json::json!({
                "inner":rect(g.inner),"outer":rect(g.outer),"work":rect(g.work),"pixels_per_point":g.ppp,
            }))})
    }
}
impl Geometry {
    fn from_context(ctx: &egui::Context) -> Option<Self> {
        let ppp = ctx.pixels_per_point();
        // Wayland deliberately does not expose global window positions.
        // Its local viewport still has a valid size; sizing must not depend
        // on an outer/inner position query succeeding.
        let local = ctx.screen_rect();
        ctx.input(|i| {
            let inner = i.viewport().inner_rect.unwrap_or(local);
            Some(Self {
                inner,
                outer: i.viewport().outer_rect.unwrap_or(inner),
                work: egui::Rect::from_min_size(egui::Pos2::ZERO, i.viewport().monitor_size?),
                ppp,
            })
        })
    }
}

pub fn native_geometry(_ctx: &egui::Context) -> Option<Geometry> {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let native=eframe::viewport_window(_ctx)?;
        let RawWindowHandle::Win32(handle) = native.window_handle().ok()?.as_raw() else {
            return None;
        };
        #[repr(C)]
        #[derive(Default)]
        struct NativeRect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }
        #[repr(C)]
        #[derive(Default)]
        struct Point {
            x: i32,
            y: i32,
        }
        #[repr(C)]
        struct MonitorInfo {
            size: u32,
            monitor: NativeRect,
            work: NativeRect,
            flags: u32,
        }
        #[link(name = "user32")]
        extern "system" {
            fn MonitorFromWindow(window: isize, flags: u32) -> isize;
            fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
            fn GetWindowRect(window: isize, rect: *mut NativeRect) -> i32;
            fn GetClientRect(window: isize, rect: *mut NativeRect) -> i32;
            fn ClientToScreen(window: isize, point: *mut Point) -> i32;
            fn GetDpiForWindow(window: isize) -> u32;
        }
        let window = handle.hwnd.get();
        let mut outer = NativeRect::default();
        let mut client = NativeRect::default();
        let mut origin = Point::default();
        let mut info = MonitorInfo {
            size: std::mem::size_of::<MonitorInfo>() as u32,
            monitor: NativeRect::default(),
            work: NativeRect::default(),
            flags: 0,
        };
        // All queries use this exact HWND and the same native DPI coordinate space.
        let dpi = unsafe {
            if GetWindowRect(window, &mut outer) == 0
                || GetClientRect(window, &mut client) == 0
                || ClientToScreen(window, &mut origin) == 0
                || GetMonitorInfoW(MonitorFromWindow(window, 2), &mut info) == 0
            {
                return None;
            }
            GetDpiForWindow(window)
        };
        if dpi == 0 {
            return None;
        }
        let ppp = dpi as f32 / 96.0 * _ctx.zoom_factor();
        let to_rect = |r: NativeRect| {
            egui::Rect::from_min_max(
                egui::pos2(r.left as f32, r.top as f32),
                egui::pos2(r.right as f32, r.bottom as f32),
            ) / ppp
        };
        Some(Geometry {
            inner: egui::Rect::from_min_size(
                egui::pos2(origin.x as f32, origin.y as f32) / ppp,
                egui::vec2(client.right as f32, client.bottom as f32) / ppp,
            ),
            outer: to_rect(outer),
            work: to_rect(info.work),
            ppp,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dpi_input(ppp:f32)->egui::RawInput {
        let mut input=egui::RawInput::default();
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point=Some(ppp);
        input
    }
    #[test]
    fn launcher_monitor_moves_keep_os_geometry_and_wait_for_matching_frame_dpi() {
        let ctx=egui::Context::default();let mut sizing=WindowSizing::default();
        let start=std::time::Instant::now();
        let mut run=|frame_ppp:f32,geometry:Geometry,ms:u64| {
            ctx.run(dpi_input(frame_ppp),|ctx|sizing.update_at(ctx,false,None,false,Some(geometry),start+std::time::Duration::from_millis(ms)))
                .viewport_output[&egui::ViewportId::ROOT].commands.clone()
        };
        let geometry=|ppp,origin:egui::Pos2,position:egui::Pos2,size:egui::Vec2| {
            let inner=egui::Rect::from_min_size(position,size);
            Geometry{inner,outer:inner,ppp,work:egui::Rect::from_min_size(origin,egui::vec2(1920.,1080.))}
        };
        let size=egui::vec2(1100.,760.);
        run(1.,geometry(1.,egui::Pos2::ZERO,egui::pos2(100.,80.),size),0);
        let assert_native=|commands:Vec<egui::ViewportCommand>|assert!(!commands.iter().any(|c|matches!(c,egui::ViewportCommand::InnerSize(_)|egui::ViewportCommand::OuterPosition(_))),"native transfer was overridden: {commands:?}");
        // Transfer during the initial sizing transaction also cancels it.
        assert_native(run(1.,geometry(1.,egui::pos2(-1920.,0.),egui::pos2(-1800.,80.),size),50));
        let next=geometry(1.5,egui::pos2(1280.,-200.),egui::pos2(1340.,-140.),egui::vec2(1000.,700.));
        assert_native(run(1.,next,100));
        assert_native(run(1.5,next,150));
        assert_native(run(1.5,next,250));
        // Returning to the original monitor accepts the OS's new size/position.
        assert_native(run(1.,geometry(1.,egui::Pos2::ZERO,egui::pos2(70.,40.),egui::vec2(1000.,700.)),300));
    }
    #[test]
    fn floating_chrome_is_restored_after_rectangular_modes_without_changing_layout() {
        let ctx = egui::Context::default();
        for (fullscreen, maximized, focused) in [
            (false, false, true), (true, false, true), (false, true, true),
            (false, false, false), (false, false, true),
        ] {
            let appearance = Appearance::new(fullscreen, maximized, focused);
            let mut input = egui::RawInput::default();
            input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 760.0)));
            let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
            viewport.fullscreen = Some(fullscreen);
            viewport.maximized = Some(maximized);
            let output = ctx.run(input, |ctx| {
                let before = ctx.available_rect();
                paint_frame(ctx);
                assert_eq!(ctx.available_rect(), before);
            });
            assert!(output.viewport_output[&egui::ViewportId::ROOT].commands.is_empty());
            assert_eq!(output.shapes.len(), usize::from(appearance.floating));
            assert_eq!(appearance.focused, focused);
        }
        assert_ne!(border_color(true), border_color(false));
    }

    #[test]
    fn settings_use_application_minimum_and_preserve_pending_stream_fit() {
        let ctx=egui::Context::default();
        let mut sizing=WindowSizing::default();
        sizing.begin_stream();
        sizing.set_settings_page(true);
        let run=|sizing:&mut WindowSizing,size,video|{
            let inner=egui::Rect::from_min_size(egui::pos2(40.0,40.0),size);
            let geometry=Geometry {inner,outer:inner,ppp:1.0,
                work:egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1920.0,1080.0))};
            ctx.run(Default::default(),|ctx|sizing.update(ctx,true,video,false,Some(geometry)))
                .viewport_output[&egui::ViewportId::ROOT].commands.clone()
        };
        let commands=run(&mut sizing,egui::vec2(320.0,200.0),None);
        assert!(commands.contains(&egui::ViewportCommand::MinInnerSize(egui::vec2(560.0,360.0))));
        assert!(commands.contains(&egui::ViewportCommand::InnerSize(egui::vec2(560.0,360.0))));
        assert!(sizing.stream_pending);
        sizing.set_settings_page(false);
        let commands=run(&mut sizing,egui::vec2(560.0,360.0),Some(egui::vec2(1280.0,720.0)));
        assert!(commands.contains(&egui::ViewportCommand::MinInnerSize(egui::vec2(320.0,200.0))));
        assert!(commands.iter().any(|command|matches!(command,egui::ViewportCommand::InnerSize(size) if size.x>1200.0)));
        assert!(!sizing.stream_pending);
    }
    #[test]
    fn wayland_sizing_does_not_require_global_window_position() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 760.0)));
        raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().monitor_size = Some(egui::vec2(1600.0, 1000.0));
        let mut sizing = WindowSizing::default();
        sizing.begin_stream();
        let output = ctx.run(raw, |ctx| {
            sizing.update(ctx, true, Some(egui::vec2(1920.0, 1080.0)), false, None);
        });
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(commands.iter().any(|command| matches!(command, egui::ViewportCommand::InnerSize(size) if size.x > 1200.0 && size.x < 1280.0 && size.y < 800.0)));
    }

    #[test]
    fn cached_views_preserve_the_canvas_after_user_resize() {
        let ctx=egui::Context::default();let mut sizing=WindowSizing::default();
        let now=std::time::Instant::now();
        let run=|sizing:&mut WindowSizing,size,video,manual,time| {
            let inner=egui::Rect::from_min_size(egui::pos2(40.0,40.0),size);
            let geometry=Geometry{inner,outer:inner,ppp:1.0,work:egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1920.0,1080.0))};
            ctx.run(Default::default(),|ctx|sizing.update_at(ctx,true,Some(video),manual,Some(geometry),time))
                .viewport_output[&egui::ViewportId::ROOT].commands.clone()
        };
        sizing.begin_view();
        let first=run(&mut sizing,egui::vec2(750.0,450.0),egui::vec2(1920.0,1080.0),false,now);
        assert!(first.iter().any(|c|matches!(c,egui::ViewportCommand::InnerSize(_))));
        let manual=egui::vec2(900.0,600.0);
        run(&mut sizing,manual,egui::vec2(1920.0,1080.0),true,now);
        for (step,video) in [egui::vec2(3840.0,2160.0),egui::vec2(1280.0,1024.0),egui::vec2(1920.0,1080.0)].into_iter().enumerate() {
            sizing.begin_view();
            let commands=run(&mut sizing,manual,video,false,now+std::time::Duration::from_millis(50*(step as u64+1)));
            assert!(!commands.iter().any(|c|matches!(c,egui::ViewportCommand::InnerSize(_)|egui::ViewportCommand::OuterPosition(_))),"a warm view cannot resize or move its container: {commands:?}");
        }
    }
    #[test]
    fn stream_fills_eighty_percent_with_aspect_ratio_at_every_dpi() {
        for ppp in [1.0, 1.25, 1.5, 2.0, 2.5] {
            for video in [egui::vec2(640.0,480.0),egui::vec2(3840.0,2160.0)] {
                let available = egui::vec2(1500.0,900.0);
                let size = stream_size(video,ppp,available);
                assert!(size.x <= 1200.01 && size.y <= 720.01);
                assert!((size.x - 1200.0).abs() < 0.01 || (size.y - 720.0).abs() < 0.01);
                assert!((size.x/(size.y-CONNECTION_BAR_HEIGHT)-video.x/video.y).abs() < 0.001);
            }
        }
    }
    #[test]
    fn stream_keeps_native_placement_on_new_monitor_and_manual_size_on_same_monitor() {
        let ctx = egui::Context::default();
        let mut sizing = WindowSizing::default();
        sizing.begin_stream();
        let mut run = |work: egui::Rect, ppp: f32, manual:bool| {
            let inner = egui::Rect::from_min_size(work.min,egui::vec2(750.0,450.0));
            ctx.run(dpi_input(ppp), |ctx| sizing.update(ctx,true,
                Some(egui::vec2(1920.0,1080.0)),manual,Some(Geometry {inner,outer:inner,work,ppp})))
                .viewport_output[&egui::ViewportId::ROOT].commands.clone()
        };
        let work = egui::Rect::from_min_size(egui::pos2(-1920.0,0.0),egui::vec2(1920.0,1040.0));
        let commands = run(work,1.0,false);
        let size = stream_size(egui::vec2(1920.0,1080.0),1.0,work.shrink(8.0).size());
        assert!(commands.contains(&egui::ViewportCommand::InnerSize(size)));
        assert!(commands.contains(&egui::ViewportCommand::OuterPosition(work.center()-size/2.0)));
        assert!(!run(work,1.0,true).iter().any(|c|matches!(c,egui::ViewportCommand::InnerSize(_))));
        let work = egui::Rect::from_min_size(egui::pos2(0.0,-1080.0),egui::vec2(1280.0,720.0));
        let commands = run(work,1.5,false);
        assert!(!commands.iter().any(|c|matches!(c,egui::ViewportCommand::InnerSize(_)|egui::ViewportCommand::OuterPosition(_))),"native monitor transfer must own its destination geometry: {commands:?}");
    }
    #[test]
    fn late_configures_retry_only_while_the_original_sizing_intent_is_owned() {
        use std::time::{Duration,Instant};
        let ctx=egui::Context::default();let mut sizing=WindowSizing::default();sizing.begin_stream();
        let started=Instant::now();
        let mut run=|size:egui::Vec2,ms:u64| {
            let inner=egui::Rect::from_min_size(egui::Pos2::ZERO,size);
            ctx.run(dpi_input(1.),|ctx|sizing.update_at(ctx,true,Some(egui::vec2(1280.,720.)),false,
                Some(Geometry{inner,outer:inner,work:egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1600.,1000.)),ppp:1.}),started+Duration::from_millis(ms)))
                .viewport_output[&egui::ViewportId::ROOT].commands.clone()
        };
        let requested=|commands:Vec<egui::ViewportCommand>|commands.into_iter().find_map(|c|if let egui::ViewportCommand::InnerSize(s)=c{Some(s)}else{None});
        let previous=egui::vec2(1100.,760.);let intended=requested(run(previous,0)).unwrap();
        assert!(requested(run(intended,100)).is_none());
        assert_eq!(requested(run(previous,200)),Some(intended));
        assert!(requested(run(intended,300)).is_none());assert!(requested(run(intended,850)).is_none());
        assert!(requested(run(previous,900)).is_none(),"a completed intent cannot reclaim a later native resize");
    }
    #[test]
    fn native_movement_retires_pending_fit_before_video_and_during_dpi_changes() {
        use std::time::{Duration,Instant};
        for streaming in [false,true] {
            let ctx=egui::Context::default();let mut sizing=WindowSizing::default();if streaming{sizing.begin_stream();}
            let started=Instant::now();
            let geometry=|ppp:f32,position:egui::Pos2,work:egui::Rect| {let inner=egui::Rect::from_min_size(position,egui::vec2(1000.,700.));Geometry{inner,outer:inner,ppp,work}};
            let work=egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1920.,1080.));
            let mut run=|frame_ppp:f32,g:Geometry,video,ms:u64|ctx.run(dpi_input(frame_ppp),|ctx|sizing.update_at(ctx,streaming,video,false,Some(g),started+Duration::from_millis(ms)))
                .viewport_output[&egui::ViewportId::ROOT].commands.clone();
            run(1.,geometry(1.,egui::pos2(60.,50.),work),None,0);
            let assert_native=|commands:Vec<egui::ViewportCommand>|assert!(!commands.iter().any(|c|matches!(c,egui::ViewportCommand::InnerSize(_)|egui::ViewportCommand::OuterPosition(_))),"OS move was overwritten: {commands:?}");
            // Moving inside the same monitor must also retire an initial retry.
            assert_native(run(1.,geometry(1.,egui::pos2(90.,70.),work),Some(egui::vec2(3840.,2160.)),50));
            let next=geometry(1.5,egui::pos2(-1200.,-50.),egui::Rect::from_min_size(egui::pos2(-1280.,-100.),egui::vec2(1280.,800.)));
            assert_native(run(1.,next,Some(egui::vec2(3840.,2160.)),100));
            assert_native(run(1.5,next,Some(egui::vec2(3840.,2160.)),150));
            assert_native(run(1.5,next,Some(egui::vec2(3840.,2160.)),300));
            assert!(sizing.transition.is_none());assert!(!sizing.stream_pending);
        }
    }
    #[test]
    fn an_uncooperative_compositor_cannot_hold_size_ownership_forever() {
        use std::time::{Duration,Instant};
        let now=Instant::now();let mut state=SizeTransition::new(egui::vec2(670.,413.),now);
        assert_eq!(state.observe(egui::vec2(1267.,749.),now),SizeProgress::Retry);
        assert_eq!(state.observe(egui::vec2(1267.,749.),now+Duration::from_secs(2)),SizeProgress::Complete);
    }
    #[test]
    fn launcher_keeps_native_dpi_and_position_on_negative_origin_monitor() {
        let ctx = egui::Context::default();
        let mut sizing = WindowSizing::default();
        let mut run = |geometry: Geometry| {
            let output = ctx.run(dpi_input(geometry.ppp), |ctx| {
                sizing.update(ctx, false, None, false, Some(geometry));
            });
            output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .clone()
        };
        let first = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 760.0));
        run(Geometry {
            inner: first,
            outer: first,
            ppp: 2.0,
            work: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1536.0, 912.0)),
        });
        // Native monitor/DPI have changed, while egui still has the old frame's
        // coordinates. Window size and placement must use the native snapshot.
        let displaced =
            egui::Rect::from_min_size(egui::pos2(2000.0, -1060.0), egui::vec2(2200.0, 1520.0));
        let commands = run(Geometry {
            inner: displaced,
            outer: displaced,
            ppp: 1.0,
            work: egui::Rect::from_min_size(egui::pos2(580.0, -1080.0), egui::vec2(1920.0, 1032.0)),
        });
        assert!(!commands.iter().any(|c|matches!(c,egui::ViewportCommand::InnerSize(_)|egui::ViewportCommand::OuterPosition(_))));
        assert!(
            commands.contains(&egui::ViewportCommand::MinInnerSize(egui::vec2(
                560.0, 360.0
            )))
        );

        let small =
            egui::Rect::from_min_size(egui::pos2(-300.0, -200.0), egui::vec2(1100.0, 760.0));
        let commands = run(Geometry {
            inner: small,
            outer: small,
            ppp: 1.0,
            work: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1920.0, 1032.0)),
        });
        assert!(!commands.iter().any(|c|matches!(c,egui::ViewportCommand::OuterPosition(_)|egui::ViewportCommand::InnerSize(_))),"a fitting OS placement must survive the monitor move");
    }
}

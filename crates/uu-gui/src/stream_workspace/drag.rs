//! Windows delivers a held drag to its original HWND even over another screen.
//! Use the destination's painted video geometry, leaving focus and button
//! ownership with the source until the physical release.
use super::{base_key, State, Window};
use crate::{
    input::{DragHit, DragPoint},
    platform::Platform,
    App,
};
use eframe::egui::{self, Pos2, Rect};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct DragPicture {
    draw: Rect,
    pixels_per_point: f32,
    blocked: Vec<Rect>,
    surface: Uuid,
}

impl DragPicture {
    pub(crate) fn new(draw: Rect, pixels_per_point: f32, blocked: &[Rect], surface: Uuid) -> Self {
        Self {
            draw,
            pixels_per_point,
            blocked: blocked.to_vec(),
            surface,
        }
    }

    fn point(&self, client: (i32, i32)) -> Option<DragPoint> {
        if !(self.pixels_per_point > 0.0
            && self.pixels_per_point.is_finite()
            && self.draw.is_positive()
            && self.draw.is_finite())
        {
            return None;
        }
        let pos = egui::pos2(client.0 as f32, client.1 as f32) / self.pixels_per_point;
        if !self.draw.contains(pos) || self.blocked.iter().any(|rect| rect.contains(pos)) {
            return None;
        }
        let uv = (pos - self.draw.min) / self.draw.size();
        Some(DragPoint {
            surface: self.surface,
            x: (uv.x * f32::from(u16::MAX)).round() as u16,
            y: (uv.y * f32::from(u16::MAX)).round() as u16,
        })
    }
}

struct Target {
    window: isize,
    client_size: (i32, i32),
    dpi: u32,
    picture: DragPicture,
}

#[derive(Default)]
pub(crate) struct DragRoute {
    pub(crate) picture: Option<DragPicture>,
    targets: Vec<Target>,
}

impl DragRoute {
    pub(crate) fn still_pressed(source: &Platform, button: egui::PointerButton) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::{
                Input::KeyboardAndMouse::{GetAsyncKeyState, GetCapture, VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2},
                WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON},
            };
            // WM_*BUTTONDOWN is logical. GetAsyncKeyState reports the
            // physical switch even when Windows has swapped left and right.
            let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
            let key = match button {
                egui::PointerButton::Primary if swapped => VK_RBUTTON,
                egui::PointerButton::Secondary if !swapped => VK_RBUTTON,
                egui::PointerButton::Primary | egui::PointerButton::Secondary => VK_LBUTTON,
                egui::PointerButton::Middle => VK_MBUTTON,
                egui::PointerButton::Extra1 => VK_XBUTTON1,
                egui::PointerButton::Extra2 => VK_XBUTTON2,
            };
            unsafe { GetCapture() as isize == source.window_id() && GetAsyncKeyState(i32::from(key)) < 0 }
        }
        #[cfg(not(windows))]
        { let _ = (source, button); false }
    }

    pub(crate) fn has_targets(&self) -> bool {
        !self.targets.is_empty()
    }

    pub(crate) fn target_at(&self, source: &Platform, ppp: f32, pos: Pos2) -> DragHit {
        if self.targets.is_empty() || !pos.is_finite() || !(ppp > 0.0 && ppp.is_finite()) {
            return DragHit::Outside;
        }
        #[cfg(windows)]
        let Ok(_dpi) = uu_input::windows_desktop::PhysicalCoordinates::enter() else {
            return DragHit::Outside;
        };
        let Some((window, client)) = window_at(source, ppp, pos) else {
            return DragHit::Outside;
        };
        if window == source.window_id() {
            return DragHit::Origin;
        }
        self.targets
            .iter()
            .find(|target| target.window == window && target.matches_painted_viewport())
            .and_then(|target| target.picture.point(client))
            .map_or(DragHit::Outside, DragHit::Surface)
    }
}

impl Target {
    // A WM_SIZE/WM_DPICHANGED can precede the next paint of an unfocused
    // window. Its old picture must not place a drag at stale coordinates.
    fn matches_painted_viewport(&self) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::{
                Foundation::RECT,
                UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::GetClientRect},
            };
            let window = self.window as _;
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe {
                GetClientRect(window, &mut client) != 0
                    && (client.right - client.left, client.bottom - client.top) == self.client_size
                    && GetDpiForWindow(window) == self.dpi
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (self.client_size, self.dpi);
            false
        }
    }
}

fn window_at(source: &Platform, ppp: f32, pos: Pos2) -> Option<(isize, (i32, i32))> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::POINT,
            Graphics::Gdi::{ClientToScreen, ScreenToClient},
            UI::WindowsAndMessaging::{GetAncestor, WindowFromPoint, GA_ROOT},
        };
        // Convert this event, not GetCursorPos(): several movements and the
        // final button release may have been queued for the same UI pass.
        let mut pixel = POINT {
            x: (pos.x * ppp).round() as i32,
            y: (pos.y * ppp).round() as i32,
        };
        if unsafe { ClientToScreen(source.window_id() as _, &mut pixel) } == 0 {
            return None;
        }
        let hit = unsafe { GetAncestor(WindowFromPoint(pixel), GA_ROOT) };
        if hit.is_null() || unsafe { ScreenToClient(hit, &mut pixel) } == 0 {
            return None;
        }
        Some((hit as isize, (pixel.x, pixel.y)))
    }
    #[cfg(not(windows))]
    {
        let _ = (source, ppp, pos);
        None
    }
}

impl State {
    /// Snapshot only visible siblings while dispatching this window's drag.
    /// The workspace owns all views on the UI thread throughout dispatch.
    pub(super) fn prepare_drag_targets(&mut self, id: u64, ctx: &egui::Context, focused: bool) {
        if !cfg!(windows) {
            return;
        }
        let active = |w: &Window| w.sessions.iter().position(|s| s.id == w.active);
        let Some(index) = self.windows.iter().position(|w| w.id == id) else {
            return;
        };
        let Some(session) = active(&self.windows[index]) else {
            return;
        };
        let origin = &self.windows[index].sessions[session].app;
        let mut targets = Vec::new();
        if focused
            && (origin.pointer.gesture_active()
                || ctx.input(|i| i.pointer.any_down() || i.pointer.any_released()))
            && origin.drag_surface().is_some()
        {
            let device = base_key(origin.stream_target.as_ref().unwrap());
            for window in &self.windows {
                if window.id == id || window.closing || window.modal.get() || window.local_ui.get()
                {
                    continue;
                }
                let Some(peer) = active(window).map(|i| &window.sessions[i].app) else {
                    continue;
                };
                let Some(picture) = &peer.drag_route.picture else {
                    continue;
                };
                if peer.context.viewport() != window.viewport()
                    || peer.drag_surface() != Some(picture.surface)
                    || peer.stream_target.as_ref().map(base_key).as_ref() != Some(&device)
                {
                    continue;
                }
                let pixels = ctx.input_for(window.viewport(), |input| {
                    input.screen_rect().size() * picture.pixels_per_point
                });
                targets.push(Target {
                    window: peer.platform.window_id(),
                    client_size: (pixels.x.round() as i32, pixels.y.round() as i32),
                    dpi: (96.0 * picture.pixels_per_point / ctx.zoom_factor()).round() as u32,
                    picture: picture.clone(),
                });
            }
        }
        self.windows[index].sessions[session].app.drag_route.targets = targets;
    }
}

/// A destination can be authorized while the origin has the exclusive input
/// grant. A local request to stop controlling either view still takes effect.
impl App {
    pub(crate) fn drag_surface(&self) -> Option<Uuid> {
        if !cfg!(windows)
            || !self.active_session
            || self.exit_requested
            || self.view_only
            || self.controller.closing()
            || self.preferences.relative_mouse
            || !self.input_capture.requested()
            || !self.displays.ready()
            || self.displays.menu_open
            || self.local_dialog_open()
            || self.stream_menu.owns_input(self.fullscreen)
            || self.hud && self.hud_cache.keyboard_owned()
            || !self.stream_target.as_ref()?.is_native()
            || !self.native_input_available()
        {
            return None;
        }
        self.controller.as_ref()?.stats.drag_surface()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_uses_destination_scale_and_excludes_bars_and_local_controls() {
        let surface = Uuid::new_v4();
        let draw = Rect::from_min_max(egui::pos2(40.0, 10.0), egui::pos2(440.0, 210.0));
        let control = Rect::from_min_size(egui::pos2(45.0, 12.0), egui::vec2(30.0, 25.0));
        let picture = DragPicture::new(draw, 1.5, &[control], surface);
        assert_eq!(
            picture.point((360, 165)),
            Some(DragPoint {
                surface,
                x: 32768,
                y: 32768
            })
        );
        assert_eq!(picture.point((59, 15)), None);
        assert_eq!(picture.point((75, 30)), None);
        assert_eq!(picture.point((-30, 120)), None);
        assert_eq!(
            DragPicture::new(Rect::NOTHING, 1.0, &[], surface).point((0, 0)),
            None
        );
    }
}

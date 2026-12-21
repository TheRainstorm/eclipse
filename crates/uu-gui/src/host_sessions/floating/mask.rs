//! A compositor may ignore alpha in an auxiliary GL window. Restrict the
//! native window to the same two shapes painted by the collapsed control.
use super::{Rect, Summary, BALL};
use eframe::egui::{self, pos2, vec2};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Face {
    pub body: Rect,
    pub badge: Option<Rect>,
}

impl Face {
    pub fn new(summary: Summary) -> Self {
        let center = pos2(BALL / 2., BALL / 2.);
        let body = Rect::from_center_size(center, egui::Vec2::splat(52.));
        let badge = (summary.devices > 0 || summary.paused).then(|| {
            let width = match summary.devices {
                0..=9 => 19.,
                10..=99 => 24.,
                _ => 30.,
            } + if summary.paused { 8. } else { 0. };
            Rect::from_min_size(pos2(62. - width, 41.), vec2(width, 19.))
        });
        Self { body, badge }
    }

    fn shapes(self, scale: f32) -> impl Iterator<Item = Rect> {
        std::iter::once(self.body)
            .chain(self.badge)
            .map(move |rect| Rect::from_min_max(rect.min * scale, rect.max * scale))
    }
}

#[derive(Default)]
pub(super) struct Mask(Option<(WindowId, f32, Face)>);

impl Mask {
    pub fn apply(&mut self, window: &Window, scale: f32, summary: Summary) {
        let face = Face::new(summary);
        let key = (window.id(), scale, face);
        if self.0 == Some(key) || !scale.is_finite() || scale <= 0. {
            return;
        }
        let Ok(handle) = window.window_handle() else {
            return;
        };
        match handle.as_raw() {
            #[cfg(windows)]
            RawWindowHandle::Win32(h) => {
                if !win32(h.hwnd.get() as _, face, scale) {
                    return;
                }
            }
            #[cfg(target_os = "linux")]
            RawWindowHandle::Xlib(h) => x11(h.window as _, face, scale),
            #[cfg(target_os = "linux")]
            RawWindowHandle::Xcb(h) => x11(h.window.get(), face, scale),
            _ => {} // Wayland composites the transparent surface itself.
        }
        self.0 = Some(key);
    }
}

#[cfg(windows)]
fn win32(window: windows_sys::Win32::Foundation::HWND, face: Face, scale: f32) -> bool {
    use windows_sys::Win32::Graphics::Gdi::*;
    unsafe {
        let region = CreateRectRgn(0, 0, 0, 0);
        if region.is_null() {
            return false;
        }
        for rect in face.shapes(scale) {
            let diameter = rect.height().round() as i32;
            let part = CreateRoundRectRgn(
                rect.left().round() as i32,
                rect.top().round() as i32,
                rect.right().round() as i32 + 1,
                rect.bottom().round() as i32 + 1,
                diameter,
                diameter,
            );
            if part.is_null() {
                DeleteObject(region);
                return false;
            }
            let result = CombineRgn(region, region, part, RGN_OR);
            DeleteObject(part);
            if result == ERROR {
                DeleteObject(region);
                return false;
            }
        }
        // Windows takes ownership only on success.
        if SetWindowRgn(window, region, 1) == 0 {
            DeleteObject(region);
            return false;
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn x11(window: u32, face: Face, scale: f32) {
    use x11rb::protocol::{
        shape::{ConnectionExt, SK, SO},
        xproto::{ClipOrdering, Rectangle},
    };
    let Ok((conn, _)) = x11rb::connect(None) else {
        return;
    };
    let mut lines = Vec::new();
    for rect in face.shapes(scale) {
        let radius = rect.height() * 0.5;
        for y in rect.top().floor() as i16..rect.bottom().ceil() as i16 {
            let dy = f32::from(y) + 0.5 - rect.center().y;
            if dy.abs() >= radius {
                continue;
            }
            let inset = radius - (radius * radius - dy * dy).sqrt();
            let x = (rect.left() + inset).round() as i16;
            let end = (rect.right() - inset).round() as i16;
            if end > x {
                lines.push(Rectangle {
                    x,
                    y,
                    width: (end - x) as u16,
                    height: 1,
                });
            }
        }
    }
    if let Ok(cookie) = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::UNSORTED,
        window,
        0,
        0,
        &lines,
    ) {
        let _ = cookie.check();
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mask_excludes_corners_and_keeps_the_badge_at_every_scale() {
        for scale in [1., 1.25, 1.5, 2., 3.] {
            let area = Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::splat(BALL * scale));
            for devices in [0, 1, 10, 100] {
                for paused in [true, false] {
                    let face = Face::new(Summary { devices, paused });
                    let shapes = face.shapes(scale).collect::<Vec<_>>();
                    assert_eq!(shapes.len(), 1 + usize::from(devices > 0 || paused));
                    assert!(shapes.iter().all(|rect| area.contains_rect(*rect)
                        && !rect.contains(area.min)
                        && !rect.contains(area.max)));
                    assert!(shapes[0].contains(area.center()));
                }
            }
        }
    }
}

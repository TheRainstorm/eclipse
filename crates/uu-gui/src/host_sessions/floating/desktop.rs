//! Placement uses physical desktop pixels, including negative monitor origins.
//! Wayland owns window placement and interactive moves through its compositor.
use super::{Pos2, Rect, Vec2};
use eframe::egui;
use winit::window::Window;

#[derive(Clone, Copy)]
pub(super) struct WorkArea {
    pub rect: Rect,
    pub scale: f32,
}

impl WorkArea {
    pub fn fit(self, origin: Pos2, size_points: Vec2) -> Rect {
        let size = (size_points * self.scale).min(self.rect.size());
        let bounds = Rect::from_min_max(self.rect.min, self.rect.max - size);
        Rect::from_min_size(bounds.clamp(origin), size)
    }
}

pub(super) fn outer(window: &Window) -> Option<Rect> {
    let pos = window.outer_position().ok()?;
    let size = window.outer_size();
    Some(Rect::from_min_size(
        egui::pos2(pos.x as f32, pos.y as f32),
        egui::vec2(size.width as f32, size.height as f32),
    ))
}

fn monitor_work(
    monitor: winit::monitor::MonitorHandle,
    zoom: f32,
    #[cfg(target_os = "linux")] x11_work: Option<Rect>,
) -> WorkArea {
    let pos = monitor.position();
    let size = monitor.size();
    let bounds = Rect::from_min_size(
        egui::pos2(pos.x as f32, pos.y as f32),
        egui::vec2(size.width as f32, size.height as f32),
    );
    #[cfg(windows)]
    let bounds = {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
        use winit::platform::windows::MonitorHandleExtWindows;
        let mut info: MONITORINFO = unsafe { zeroed() };
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &mut info) } != 0 {
            let r = info.rcWork;
            Rect::from_min_max(
                egui::pos2(r.left as f32, r.top as f32),
                egui::pos2(r.right as f32, r.bottom as f32),
            )
        } else {
            bounds
        }
    };
    #[cfg(target_os = "linux")]
    let bounds = x11_work
        .map(|desktop| desktop.intersect(bounds))
        .filter(Rect::is_positive)
        .unwrap_or(bounds);
    WorkArea {
        rect: bounds,
        scale: monitor.scale_factor() as f32 * zoom,
    }
}

pub(super) fn work_at(window: &Window, point: Pos2, zoom: f32) -> Option<WorkArea> {
    // Winit deliberately withholds desktop positions on Wayland.
    window.outer_position().ok()?;
    let (monitor, _) = window
        .available_monitors()
        .map(|monitor| {
            let pos = monitor.position();
            let size = monitor.size();
            let bounds = Rect::from_min_size(
                egui::pos2(pos.x as f32, pos.y as f32),
                egui::vec2(size.width as f32, size.height as f32),
            );
            (monitor, bounds)
        })
        .min_by(|(_, a), (_, b)| {
            a.distance_to_pos(point)
                .total_cmp(&b.distance_to_pos(point))
        })?;
    #[cfg(target_os = "linux")]
    let x11_work = x11::work();
    Some(monitor_work(
        monitor,
        zoom,
        #[cfg(target_os = "linux")]
        x11_work,
    ))
}

pub(super) fn fallback_work(window: &Window, zoom: f32) -> Option<WorkArea> {
    window.outer_position().ok()?;
    let monitor = window
        .current_monitor()
        .or_else(|| window.primary_monitor())
        .or_else(|| window.available_monitors().next())?;
    #[cfg(target_os = "linux")]
    let x11_work = x11::work();
    Some(monitor_work(
        monitor,
        zoom,
        #[cfg(target_os = "linux")]
        x11_work,
    ))
}

pub(super) fn pointer() -> Option<Pos2> {
    #[cfg(target_os = "linux")]
    {
        x11::pointer()
    }
    #[cfg(not(target_os = "linux"))]
    {
        crate::platform::Platform::pointer_screen_position()
            .map(|(x, y)| egui::pos2(x as f32, y as f32))
    }
}

pub(super) fn move_to(window: &Window, origin: Pos2) {
    let pos = winit::dpi::PhysicalPosition::new(origin.x.round() as i32, origin.y.round() as i32);
    if window.outer_position().is_ok_and(|current| current != pos) {
        window.set_outer_position(pos);
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use super::*;
    use x11rb::{
        connection::Connection,
        protocol::xproto::{AtomEnum, ConnectionExt},
        rust_connection::RustConnection,
    };

    x11rb::atom_manager! { Atoms: Cookies { _NET_CURRENT_DESKTOP, _NET_WORKAREA, } }
    struct Desktop {
        conn: RustConnection,
        root: u32,
        atoms: Atoms,
    }
    impl Desktop {
        fn connect() -> Option<Self> {
            let (conn, screen) = x11rb::connect(None).ok()?;
            let root = conn.setup().roots.get(screen)?.root;
            let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
            Some(Self { conn, root, atoms })
        }
        fn cardinals(&self, atom: u32, offset: u32, len: u32) -> Option<Vec<u32>> {
            Some(
                self.conn
                    .get_property(false, self.root, atom, AtomEnum::CARDINAL, offset, len)
                    .ok()?
                    .reply()
                    .ok()?
                    .value32()?
                    .collect(),
            )
        }
    }
    thread_local! { static DESKTOP: Option<Desktop> = Desktop::connect(); }
    pub(super) fn pointer() -> Option<Pos2> {
        DESKTOP.with(|d| {
            let desktop = d.as_ref()?;
            let p = desktop
                .conn
                .query_pointer(desktop.root)
                .ok()?
                .reply()
                .ok()?;
            p.same_screen
                .then(|| egui::pos2(p.root_x as f32, p.root_y as f32))
        })
    }
    pub(super) fn work() -> Option<Rect> {
        DESKTOP.with(|d| {
            let desktop = d.as_ref()?;
            let page = *desktop
                .cardinals(desktop.atoms._NET_CURRENT_DESKTOP, 0, 1)?
                .first()?;
            let area = desktop.cardinals(desktop.atoms._NET_WORKAREA, page.checked_mul(4)?, 4)?;
            let [x, y, w, h] = area.as_slice() else {
                return None;
            };
            Some(Rect::from_min_size(
                egui::pos2(*x as i32 as f32, *y as i32 as f32),
                egui::vec2(*w as f32, *h as f32),
            ))
        })
    }
}

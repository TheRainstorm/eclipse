//! Windows exposes one system mouse. In desktop collaboration mode keep the
//! second pointer in physical pixels and deliver standard client-area messages.
//! Never warp the physical cursor or redirect a missed click to the foreground.
mod marker;

use crate::{windows_desktop, InputError, InputEvent, MouseButton};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ScreenToClient,
    System::SystemServices::{
        MK_CONTROL, MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MK_SHIFT, MK_XBUTTON1, MK_XBUTTON2,
    },
    UI::{Input::KeyboardAndMouse as kbm, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, PartialEq)]
struct Target {
    window: isize,
    thread: u32,
    process: u32,
}

impl Target {
    fn identify(window: HWND) -> Option<Self> {
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, &mut process) };
        (thread != 0).then_some(Self {
            window: window as isize,
            thread,
            process,
        })
    }

    fn hit(screen: POINT) -> Option<Self> {
        let window = unsafe { WindowFromPoint(screen) };
        if window.is_null() || window == unsafe { GetDesktopWindow() } {
            return None;
        }
        let target = Self::identify(window)?;
        let point = target.client(screen)?;
        let mut bounds: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetClientRect(window, &mut bounds) } == 0
            || !(bounds.left..bounds.right).contains(&point.x)
            || !(bounds.top..bounds.bottom).contains(&point.y)
        {
            return None;
        }
        Some(target)
    }

    fn client(self, mut point: POINT) -> Option<POINT> {
        (unsafe { ScreenToClient(self.window as HWND, &mut point) } != 0).then_some(point)
    }

    fn post(self, message: u32, flags: u32, point: POINT) -> Result<(), InputError> {
        let window = self.window as HWND;
        if Self::identify(window) != Some(self) {
            // A destroyed drag target cannot own a press on another window.
            return Ok(());
        }
        let point = if matches!(message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
            point
        } else {
            self.client(point)
                .ok_or_else(|| InputError::Backend("mouse target unavailable".into()))?
        };
        let packed = coordinates(point).ok_or_else(|| {
            InputError::Backend("mouse coordinates outside Win32 message range".into())
        })?;
        if unsafe { PostMessageW(window, message, flags as usize, packed) } == 0
            && Self::identify(window) == Some(self)
        {
            return Err(InputError::Backend(format!(
                "desktop mouse message rejected: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn activate(self) {
        unsafe {
            let root = GetAncestor(self.window as HWND, GA_ROOT);
            if !root.is_null() && GetWindowLongW(root, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE == 0 {
                // Windows controls foreground permission. No thread attachment,
                // simulated modifier, or forced focus if activation is denied.
                SetForegroundWindow(root);
            }
        }
    }
}

fn coordinates(point: POINT) -> Option<isize> {
    let x = i16::try_from(point.x).ok()? as u16;
    let y = i16::try_from(point.y).ok()? as u16;
    Some((u32::from(x) | (u32::from(y) << 16)) as i32 as isize)
}

fn modifiers() -> u32 {
    let down = |key| unsafe { kbm::GetAsyncKeyState(i32::from(key)) < 0 };
    u32::from(down(kbm::VK_SHIFT)) * MK_SHIFT | u32::from(down(kbm::VK_CONTROL)) * MK_CONTROL
}

struct Click {
    target: Target,
    button: MouseButton,
    position: POINT,
    time: Instant,
}
impl Click {
    fn follows(&self, prev: &Click) -> bool {
        unsafe {
            self.target == prev.target
                && self.button == prev.button
                && self.time.duration_since(prev.time)
                    <= Duration::from_millis(kbm::GetDoubleClickTime().into())
                && self.position.x.abs_diff(prev.position.x)
                    <= GetSystemMetrics(SM_CXDOUBLECLK) as u32 / 2
                && self.position.y.abs_diff(prev.position.y)
                    <= GetSystemMetrics(SM_CYDOUBLECLK) as u32 / 2
                && GetClassLongW(self.target.window as HWND, GCL_STYLE) & CS_DBLCLKS != 0
        }
    }
}

pub(super) struct Pointer {
    marker: marker::Marker,
    position: Option<POINT>,
    capture: Option<Target>,
    buttons: u32,
    previous: Option<Click>,
}

impl Pointer {
    pub(super) fn new() -> Result<Self, InputError> {
        if !windows_desktop::ordinary_desktop() {
            return Err(InputError::Unavailable(
                "collaboration requires the ordinary desktop".into(),
            ));
        }
        Ok(Self {
            marker: marker::Marker::new()?,
            position: None,
            capture: None,
            buttons: 0,
            previous: None,
        })
    }

    pub(super) fn handle(&mut self, event: InputEvent) -> Result<(), InputError> {
        if let InputEvent::MouseMoveAbsolute { x, y } = event {
            let point = POINT { x, y };
            self.marker.move_to(point)?;
            self.position = Some(point);
        }
        let Some(point) = self.position else {
            return Ok(());
        };
        let Some(target) = self.capture.or_else(|| Target::hit(point)) else {
            return Ok(());
        };
        match event {
            InputEvent::MouseMoveAbsolute { .. } => {
                target.post(WM_MOUSEMOVE, self.buttons | modifiers(), point)?;
            }
            InputEvent::MouseButton { button, pressed } => {
                let (down, up, double, mask, extra) = match button {
                    MouseButton::Left => (
                        WM_LBUTTONDOWN,
                        WM_LBUTTONUP,
                        WM_LBUTTONDBLCLK,
                        MK_LBUTTON,
                        0,
                    ),
                    MouseButton::Right => (
                        WM_RBUTTONDOWN,
                        WM_RBUTTONUP,
                        WM_RBUTTONDBLCLK,
                        MK_RBUTTON,
                        0,
                    ),
                    MouseButton::Middle => (
                        WM_MBUTTONDOWN,
                        WM_MBUTTONUP,
                        WM_MBUTTONDBLCLK,
                        MK_MBUTTON,
                        0,
                    ),
                    MouseButton::Back => (
                        WM_XBUTTONDOWN,
                        WM_XBUTTONUP,
                        WM_XBUTTONDBLCLK,
                        MK_XBUTTON1,
                        1,
                    ),
                    MouseButton::Forward => (
                        WM_XBUTTONDOWN,
                        WM_XBUTTONUP,
                        WM_XBUTTONDBLCLK,
                        MK_XBUTTON2,
                        2,
                    ),
                };
                if (self.buttons & mask != 0) == pressed {
                    return Ok(());
                }
                let next = self.buttons ^ mask;
                let message = if pressed {
                    if self.capture.is_none() {
                        target.activate();
                    }
                    let click = Click {
                        target,
                        button,
                        position: point,
                        time: Instant::now(),
                    };
                    if self
                        .previous
                        .take()
                        .is_some_and(|prev| click.follows(&prev))
                    {
                        double
                    } else {
                        self.previous = Some(click);
                        down
                    }
                } else {
                    up
                };
                target.post(message, next | modifiers() | (extra << 16), point)?;
                self.buttons = next;
                self.capture = (next != 0).then_some(target);
            }
            InputEvent::MouseScroll { dx, dy } => {
                for (message, delta) in [(WM_MOUSEHWHEEL, dx), (WM_MOUSEWHEEL, dy)] {
                    if delta != 0 {
                        target.post(
                            message,
                            self.buttons | modifiers() | ((delta as u32) << 16),
                            point,
                        )?;
                    }
                }
            }
            // A relative packet left over from game mode cannot move this cursor.
            InputEvent::MouseMoveRelative { .. } | InputEvent::Key { .. } => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negative_coordinates_are_packed_without_wrapping_large_displays() {
        assert_eq!(
            coordinates(POINT { x: -34, y: -10 }).unwrap() as u32,
            0xfff6ffde
        );
        assert!(coordinates(POINT { x: 32768, y: 0 }).is_none());
    }
}

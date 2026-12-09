use anyhow::{ensure, Context, Result};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock, Weak,
    },
    thread::{self, JoinHandle},
};
use uu_input::windows_desktop::{input_desktop_changed, PhysicalCoordinates};
use windows::{
    core::w,
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::{
            Dwm::{DwmFlush, DwmIsCompositionEnabled},
            Gdi::{GetStockObject, UpdateWindow, BLACK_BRUSH, HBRUSH},
        },
        System::{
            LibraryLoader::GetModuleHandleW, SystemInformation::OSVERSIONINFOW,
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::*,
    },
};

pub(super) fn supported() -> bool {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as _,
        ..Default::default()
    };
    unsafe {
        RtlGetVersion(&mut version).is_ok()
            && version.dwBuildNumber >= 19041
            && DwmIsCompositionEnabled().is_ok_and(|state| state.as_bool())
            && input_desktop_changed().is_ok_and(|changed| !changed)
            && GetSystemMetrics(SM_CMONITORS) > 0
    }
}

pub(super) struct Surface {
    thread: Option<JoinHandle<()>>,
    id: u32,
    active: Arc<AtomicBool>,
    dismissed: Arc<AtomicBool>,
}

impl Surface {
    pub(super) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire) && !self.dismissed()
    }
    pub(super) fn dismissed(&self) -> bool {
        self.dismissed.load(Ordering::Acquire)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let was_active = self.active.swap(false, Ordering::AcqRel);
        // The periodic desktop check also wakes the worker if its queue has
        // already closed. Windows destroys thread-owned windows on process exit.
        if was_active {
            let _ = unsafe { PostThreadMessageW(self.id, WM_NULL, WPARAM(0), LPARAM(0)) };
        }
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn acquire() -> Result<Arc<Surface>> {
    static CURRENT: OnceLock<Mutex<Weak<Surface>>> = OnceLock::new();
    let mut current = CURRENT.get_or_init(Default::default).lock().unwrap();
    if let Some(surface) = current.upgrade().filter(|s| s.active()) {
        return Ok(surface);
    }
    let active = Arc::new(AtomicBool::new(false));
    let running = active.clone();
    let dismissed = Arc::new(AtomicBool::new(false));
    let escaped = dismissed.clone();
    let (ready, receive) = mpsc::sync_channel(1);
    let thread = thread::Builder::new().name("local display privacy".into()).spawn(move || {
        let run = || -> Result<()> {
            ensure!(supported(), "local display blanking requires a composited interactive Windows 10 2004 or newer desktop");
            let _pixels = PhysicalCoordinates::enter()?;
            let observer = uu_input::local_activity::start()?;
            let mut bounds = Bounds::desktop()?;
            let window = Window::create(bounds)?;
            let _escape = uu_input::local_activity::CurtainEscape::arm(observer, escaped.clone())?;
            unsafe { ensure!(SetTimer(Some(window.0),1,250,None)!=0, "cannot monitor privacy window"); }
            running.store(true, Ordering::Release);
            ready.send(Ok(unsafe {GetCurrentThreadId()})).map_err(|_| anyhow::anyhow!("privacy owner closed"))?;
            let mut message = MSG::default();
            while running.load(Ordering::Acquire) && !escaped.load(Ordering::Acquire) {
                let result = unsafe { GetMessageW(&mut message, None, 0, 0) }.0;
                if result == 0 || !running.load(Ordering::Acquire) || escaped.load(Ordering::Acquire) { break; }
                ensure!(result > 0, "privacy window message pump failed");
                unsafe { DispatchMessageW(&message); }
                if matches!(message.message, WM_TIMER | WM_DISPLAYCHANGE | WM_DPICHANGED) {
                    ensure!(!input_desktop_changed()?, "the input desktop changed");
                    ensure!(uu_input::local_activity::snapshot().available, "physical input observation ended");
                    let next = Bounds::desktop()?;
                    if next != bounds || window.obscured() {
                        window.show(next)?;
                        bounds = next;
                    }
                }
            }
            Ok(())
        };
        if let Err(error) = run() {
            if running.load(Ordering::Acquire) { tracing::warn!(%error, "display blanking ended"); }
            let _ = ready.try_send(Err(error));
        }
        running.store(false, Ordering::Release);
    })?;
    let id = match receive
        .recv()
        .context("privacy worker stopped before startup")?
    {
        Ok(id) => id,
        Err(error) => {
            let _ = thread.join();
            return Err(error);
        }
    };
    let surface = Arc::new(Surface {
        thread: Some(thread),
        id,
        active,
        dismissed,
    });
    *current = Arc::downgrade(&surface);
    Ok(surface)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Bounds {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}
impl Bounds {
    fn desktop() -> Result<Self> {
        let b = unsafe {
            Self {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
            }
        };
        ensure!(b.width > 0 && b.height > 0, "desktop has no active display");
        Ok(b)
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            let _ = unsafe { PostMessageW(Some(hwnd), WM_TIMER, WPARAM(0), LPARAM(0)) };
        }
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}
impl Window {
    fn create(bounds: Bounds) -> Result<Self> {
        use windows::Win32::Foundation::{GetLastError, ERROR_CLASS_ALREADY_EXISTS};
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = w!("EclipseLocalDisplayPrivacy");
            let descriptor = WNDCLASSW {
                lpszClassName: class,
                hInstance: instance,
                lpfnWndProc: Some(window_proc),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            ensure!(
                RegisterClassW(&descriptor) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
                "cannot register privacy window"
            );
            let window = Self(CreateWindowExW(
                WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_LAYERED
                    | WS_EX_TOPMOST,
                class,
                w!(""),
                WS_POPUP | WS_DISABLED,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                None,
                None,
                Some(instance),
                None,
            )?);
            SetLayeredWindowAttributes(window.0, COLORREF(0), 255, LWA_ALPHA)?;
            // Set exclusion before the first show: a creation failure never
            // replaces a viewer's desktop with an unexcluded opaque surface.
            SetWindowDisplayAffinity(window.0, WDA_EXCLUDEFROMCAPTURE)?;
            let mut applied = 0;
            GetWindowDisplayAffinity(window.0, &mut applied)?;
            ensure!(
                applied == WDA_EXCLUDEFROMCAPTURE.0,
                "capture exclusion not applied"
            );
            window.show(bounds)?;
            let _ = UpdateWindow(window.0);
            DwmFlush()?;
            Ok(window)
        }
    }
    fn show(&self, b: Bounds) -> Result<()> {
        unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                b.x,
                b.y,
                b.width,
                b.height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
        }
        Ok(())
    }
    fn obscured(&self) -> bool {
        // Windows can create a new topmost window while this lease is active.
        // Hidden helper windows don't obstruct this surface.
        let mut previous = unsafe { GetWindow(self.0, GW_HWNDPREV) };
        while let Ok(hwnd) = previous {
            if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                return true;
            }
            previous = unsafe { GetWindow(hwnd, GW_HWNDPREV) };
        }
        false
    }
}

#[cfg(test)]
#[path = "windows/tests.rs"]
mod tests;

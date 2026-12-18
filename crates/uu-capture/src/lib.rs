//! Screen capture.
//!
//! * Windows: DXGI Desktop Duplication for active whole monitors. Window
//!   capture is unavailable; separate cursor metadata follows the DXGI desktop.
//! * Linux: advertised native compositor capture or desktop portal / PipeWire
//!   on Wayland, authenticated X11 GetImage on X11.
//! * Everywhere: [`synthetic::SyntheticCapture`], used by tests and the
//!   headless self-loop so no display is required.

use std::{path::PathBuf, sync::RwLock};

pub mod backend;
pub mod cursor;
pub mod frame_info;
#[cfg(any(windows, test))]
mod capture_diagnostics;
mod pixels;
pub mod privacy;
pub mod scale;
#[cfg(target_os = "linux")]
pub mod portal;
pub mod synthetic;
#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod x11;
#[cfg(target_os = "linux")]
pub mod wayland;

pub use backend::{available_backends, Capture, CaptureError, CaptureTarget, DesktopRect, DesktopMapping, FrameTiming};
pub use synthetic::SyntheticCapture;

#[derive(Clone)]
pub struct OpenOptions {
    /// Permit a negotiated floating-point HDR capture path.
    pub hdr: bool,
    pub allow_input: bool,
    pub fps: u32,
    /// Cancels a pending compositor permission request as well as capture.
    pub cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            hdr:false,
            allow_input: false,
            fps: 60,
            cancelled: Default::default(),
        }
    }
}

static WAYLAND_SOCKET: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Point capture and input at an Eclipse-owned headless Wayland compositor.
/// Only Linux uses this; the process environment is never rewritten.
pub fn set_wayland_socket(path: Option<PathBuf>) {
    *WAYLAND_SOCKET.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

pub fn wayland_socket() -> Option<PathBuf> {
    WAYLAND_SOCKET.read().ok().and_then(|socket| socket.clone())
}

pub fn uses_desktop_portal() -> bool {
    #[cfg(target_os = "linux")]
    return wayland_socket().is_none() && uses_wayland() && !wayland::available();
    #[cfg(not(target_os = "linux"))]
    false
}
pub fn uses_wayland() -> bool {
    cfg!(target_os = "linux")
        && (wayland_socket().is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()))
}

#[cfg(target_os = "linux")]
fn overridden_wayland_source(source: &CaptureSource) -> bool {
    if wayland_socket().is_none() {
        return true;
    }
    match source {
        CaptureSource::Primary => true,
        CaptureSource::Desktop { initial_monitor } => initial_monitor
            .as_deref()
            .is_none_or(|name| name.starts_with("HEADLESS-") || name == "FALLBACK"),
        CaptureSource::Monitor(name) => name.starts_with("HEADLESS-") || name == "FALLBACK",
        _ => false,
    }
}

/// Which source to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureSource {
    /// A whole monitor identified by compositor output name.
    Monitor(String),
    /// A single window, identified by native handle.
    Window(u64),
    /// Let the backend pick the primary output.
    Primary,
    /// Explicit permission to select among desktop monitors during a session.
    Desktop { initial_monitor: Option<String> },
    /// Deterministic test pattern (no display required).
    Synthetic { width: u32, height: u32, fps: u32 },
}

/// Open the best available capture for `source`.
pub fn open(source: &CaptureSource) -> Result<Box<dyn Capture>, CaptureError> {
    open_with_options(source, OpenOptions::default())
}

pub fn open_with_options(
    source: &CaptureSource,
    options: OpenOptions,
) -> Result<Box<dyn Capture>, CaptureError> {
    match source {
        CaptureSource::Synthetic { width, height, fps } => {
            Ok(Box::new(SyntheticCapture::new(*width, *height, *fps)))
        }
        #[cfg(target_os = "linux")]
        other if uses_desktop_portal() => {
            Ok(Box::new(portal::PortalCapture::open(other, options)?))
        }
        #[cfg(target_os = "linux")]
        other if uses_wayland() && overridden_wayland_source(other) => {
            Ok(Box::new(wayland::WaylandCapture::open(other, options)?))
        }
        #[cfg(target_os = "linux")]
        other => Ok(Box::new(x11::X11Capture::open(None, other)?)),
        #[cfg(windows)]
        other => Ok(Box::new(windows::DxgiCapture::open_hdr(other,options.hdr)?)),
        #[cfg(not(any(target_os = "linux", windows)))]
        other => Err(CaptureError::TargetNotFound(match other {
            CaptureSource::Monitor(name) => CaptureTarget::Output(name.clone()),
            CaptureSource::Window(id) => CaptureTarget::Window(*id),
            _ => CaptureTarget::Primary,
        })),
    }
}

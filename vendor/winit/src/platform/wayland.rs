//! # Wayland
//!
//! **Note:** Windows don't appear on Wayland until you draw/present to them.
//!
//! By default, Winit loads system libraries using `dlopen`. This can be
//! disabled by disabling the `"wayland-dlopen"` cargo feature.
//!
//! ## Client-side decorations
//!
//! Winit provides client-side decorations by default, but the behaviour can
//! be controlled with the following feature flags:
//!
//! * `wayland-csd-adwaita` (default).
//! * `wayland-csd-adwaita-crossfont`.
//! * `wayland-csd-adwaita-notitle`.

use std::ffi::c_void;
use std::ptr::NonNull;

use crate::event_loop::{ActiveEventLoop, EventLoop, EventLoopBuilder};
use crate::monitor::MonitorHandle;
use crate::window::{Window, WindowAttributes};

pub use crate::window::Theme;

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

impl ActiveEventLoopExtWayland for ActiveEventLoop {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.p.is_wayland()
    }
}

/// Additional methods on [`EventLoop`] that are specific to Wayland.
pub trait EventLoopExtWayland {
    /// True if the [`EventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

impl<T: 'static> EventLoopExtWayland for EventLoop<T> {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.event_loop.is_wayland()
    }
}

/// Additional methods on [`EventLoopBuilder`] that are specific to Wayland.
pub trait EventLoopBuilderExtWayland {
    /// Force using Wayland.
    fn with_wayland(&mut self) -> &mut Self;

    /// Whether to allow the event loop to be created off of the main thread.
    ///
    /// By default, the window is only allowed to be created on the main
    /// thread, to make platform compatibility easier.
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self;
}

impl<T> EventLoopBuilderExtWayland for EventLoopBuilder<T> {
    #[inline]
    fn with_wayland(&mut self) -> &mut Self {
        self.platform_specific.forced_backend = Some(crate::platform_impl::Backend::Wayland);
        self
    }

    #[inline]
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self {
        self.platform_specific.any_thread = any_thread;
        self
    }
}

/// Additional methods on [`Window`] that are specific to Wayland.
///
/// [`Window`]: crate::window::Window
pub trait WindowExtWayland {
    /// Returns `xdg_toplevel` of the window or [`None`] if the window is X11 window.
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>>;
}

impl WindowExtWayland for Window {
    #[inline]
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>> {
        #[allow(clippy::single_match)]
        match &self.window {
            #[cfg(x11_platform)]
            crate::platform_impl::Window::X(_) => None,
            #[cfg(wayland_platform)]
            crate::platform_impl::Window::Wayland(window) => window.xdg_toplevel(),
        }
    }
}

/// Additional methods on [`WindowAttributes`] that are specific to Wayland.
pub trait WindowAttributesExtWayland {
    /// Build window with the given name.
    ///
    /// The `general` name sets an application ID, which should match the `.desktop`
    /// file distributed with your program. The `instance` is a `no-op`.
    ///
    /// For details about application ID conventions, see the
    /// [Desktop Entry Spec](https://specifications.freedesktop.org/desktop-entry-spec/desktop-entry-spec-latest.html#desktop-file-id)
    fn with_name(self, general: impl Into<String>, instance: impl Into<String>) -> Self;
}

impl WindowAttributesExtWayland for WindowAttributes {
    #[inline]
    fn with_name(mut self, general: impl Into<String>, instance: impl Into<String>) -> Self {
        self.platform_specific.name =
            Some(crate::platform_impl::ApplicationName::new(general.into(), instance.into()));
        self
    }
}

/// Additional methods on `MonitorHandle` that are specific to Wayland.
pub trait MonitorHandleExtWayland {
    /// Returns the inner identifier of the monitor.
    fn native_id(&self) -> u32;

    /// Active desktop size in physical pixels after the output transform, and the
    /// current refresh rate in mHz. X11 provides its already-oriented CRTC size.
    fn current_desktop_mode(&self) -> Option<(crate::dpi::PhysicalSize<u32>, u32)>;
}

impl MonitorHandleExtWayland for MonitorHandle {
    #[inline]
    fn native_id(&self) -> u32 {
        self.inner.native_identifier()
    }

    fn current_desktop_mode(&self) -> Option<(crate::dpi::PhysicalSize<u32>, u32)> {
        use sctk::output::OutputData;
        use sctk::reexports::client::Proxy;
        match &self.inner {
            #[cfg(x11_platform)]
            crate::platform_impl::MonitorHandle::X(monitor) => {
                Some((monitor.size(), monitor.refresh_rate_millihertz()?))
            },
            crate::platform_impl::MonitorHandle::Wayland(monitor) => {
                monitor.proxy.data::<OutputData>()?.with_output_info(|info| {
                    let mode = info.modes.iter().find(|mode| mode.current)?;
                    oriented_mode(mode.dimensions, mode.refresh_rate, info.transform)
                })
            },
        }
    }
}

fn oriented_mode(
    dimensions: (i32, i32),
    refresh: i32,
    transform: sctk::reexports::client::protocol::wl_output::Transform,
) -> Option<(crate::dpi::PhysicalSize<u32>, u32)> {
    use sctk::reexports::client::protocol::wl_output::Transform;
    let (width, height) = dimensions;
    if width <= 0 || height <= 0 || refresh <= 0 {
        return None;
    }
    let size = match transform {
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 => {
            (height, width)
        },
        Transform::Normal | Transform::_180 | Transform::Flipped | Transform::Flipped180 => {
            (width, height)
        },
        _ => return None,
    };
    Some(((size.0 as u32, size.1 as u32).into(), refresh as u32))
}

#[cfg(test)]
mod tests {
    use super::oriented_mode;
    use sctk::reexports::client::protocol::wl_output::Transform;

    #[test]
    fn transformed_output_preserves_physical_pixels_and_fractional_refresh() {
        for (transform, size) in [
            (Transform::Normal, (2560, 1440)),
            (Transform::_90, (1440, 2560)),
            (Transform::_180, (2560, 1440)),
            (Transform::_270, (1440, 2560)),
            (Transform::Flipped, (2560, 1440)),
            (Transform::Flipped90, (1440, 2560)),
            (Transform::Flipped180, (2560, 1440)),
            (Transform::Flipped270, (1440, 2560)),
        ] {
            assert_eq!(oriented_mode((2560, 1440), 59_940, transform), Some((size.into(), 59_940)));
        }
        assert!(oriented_mode((2560, 1440), 0, Transform::Normal).is_none());
        assert!(oriented_mode((0, 1440), 59_940, Transform::Normal).is_none());
    }
}

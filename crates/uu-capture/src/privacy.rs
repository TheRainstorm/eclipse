//! A lease on local display blanking. Capture continues on the original desktop.
#[cfg(windows)]
#[path = "privacy/windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "privacy/linux.rs"]
mod platform;

pub struct ScreenBlank {
    #[cfg(any(windows, target_os = "linux"))]
    window: std::sync::Arc<platform::Surface>,
    // Never construct an active lease on an unsupported platform.
    #[cfg(not(any(windows, target_os = "linux")))]
    _private: (),
}

impl ScreenBlank {
    pub fn supported() -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        {
            platform::supported()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            false
        }
    }

    pub fn acquire() -> anyhow::Result<Self> {
        #[cfg(any(windows, target_os = "linux"))]
        {
            Ok(Self {
                window: platform::acquire()?,
            })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            anyhow::bail!("local display blanking is unavailable on this desktop")
        }
    }

    pub fn active(&self) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.window.active()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            false
        }
    }
    /// The local Windows user dismissed this particular curtain instance.
    pub fn dismissed_locally(&self) -> bool {
        #[cfg(windows)]
        { self.window.dismissed() }
        #[cfg(not(windows))]
        { false }
    }
}

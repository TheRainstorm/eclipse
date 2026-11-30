//! A lease on local display blanking. Capture continues on the original desktop.
#[cfg(windows)]
#[path = "privacy/windows.rs"]
mod platform;

pub struct ScreenBlank {
    #[cfg(windows)]
    window: std::sync::Arc<platform::Surface>,
    // Never construct an active lease on an unsupported platform.
    #[cfg(not(windows))]
    _private: (),
}

impl ScreenBlank {
    pub fn supported() -> bool {
        #[cfg(windows)]
        {
            platform::supported()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub fn acquire() -> anyhow::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self {
                window: platform::acquire()?,
            })
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("local display blanking is unavailable on this desktop")
        }
    }

    pub fn active(&self) -> bool {
        #[cfg(windows)]
        {
            self.window.active()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

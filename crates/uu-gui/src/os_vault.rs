//! Desktop-only OS credential storage shared by TURN remembered logins and
//! per-device Windows auto-unlock passwords. Secrets are never serialized into
//! application configuration files or plaintext fallbacks.
use anyhow::{ensure, Result};
use zeroize::Zeroizing;

pub(crate) const MAX_PASSWORD: usize = 1024;

pub(crate) struct Entry<'a> {
    pub target: &'a str,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub username: &'a str,
    pub label: &'a str,
    pub purpose: &'a str,
}

pub(crate) trait Vault {
    fn load(&self, entry: &Entry<'_>) -> Result<Option<Zeroizing<String>>>;
    fn save(&self, entry: &Entry<'_>, password: &str) -> Result<()>;
    /// Success must mean the matching credential no longer exists.
    fn forget(&self, entry: &Entry<'_>) -> Result<()>;
}

pub(crate) struct System;

impl Vault for System {
    fn load(&self, entry: &Entry<'_>) -> Result<Option<Zeroizing<String>>> {
        let password = platform::load(entry)?;
        if let Some(value) = &password {
            ensure!(
                !value.is_empty() && value.len() <= MAX_PASSWORD,
                "invalid stored login credential"
            );
        }
        Ok(password)
    }

    fn save(&self, entry: &Entry<'_>, password: &str) -> Result<()> {
        ensure!(
            !password.is_empty() && password.len() <= MAX_PASSWORD,
            "invalid login credential length"
        );
        platform::save(entry, password)
    }

    fn forget(&self, entry: &Entry<'_>) -> Result<()> {
        platform::forget(entry)
    }
}

#[cfg(windows)]
#[path = "os_vault/windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "os_vault/linux.rs"]
mod platform;
#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::*;
    pub(super) fn load(_: &Entry<'_>) -> Result<Option<Zeroizing<String>>> {
        anyhow::bail!("system credential vault unavailable")
    }
    pub(super) fn save(_: &Entry<'_>, _: &str) -> Result<()> {
        anyhow::bail!("system credential vault unavailable")
    }
    pub(super) fn forget(_: &Entry<'_>) -> Result<()> {
        anyhow::bail!("system credential vault unavailable")
    }
}

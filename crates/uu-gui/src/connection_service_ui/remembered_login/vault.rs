//! Desktop-only credential storage. No account password is serialized into
//! a device book, a protected host profile, or a portable configuration.
use super::Key;
use anyhow::{ensure, Result};
use zeroize::Zeroizing;

pub(super) const MAX_PASSWORD: usize = 1024;

pub(super) trait Vault {
    fn load(&self, key: &Key) -> Result<Option<Zeroizing<String>>>;
    fn save(&self, key: &Key, password: &str) -> Result<()>;
    /// Success must mean the matching credential no longer exists.
    fn forget(&self, key: &Key) -> Result<()>;
}
pub(super) struct System;

impl Vault for System {
    fn load(&self, key: &Key) -> Result<Option<Zeroizing<String>>> {
        let password = platform::load(key)?;
        if let Some(value) = &password {
            ensure!(
                !value.is_empty() && value.len() <= MAX_PASSWORD,
                "invalid stored login credential"
            );
        }
        Ok(password)
    }
    fn save(&self, key: &Key, password: &str) -> Result<()> {
        ensure!(
            !password.is_empty() && password.len() <= MAX_PASSWORD,
            "invalid login credential length"
        );
        platform::save(key, password)
    }
    fn forget(&self, key: &Key) -> Result<()> {
        platform::forget(key)
    }
}

#[cfg(windows)]
#[path = "vault_windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "vault_linux.rs"]
mod platform;
#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::*;
    pub(super) fn load(_: &Key) -> Result<Option<Zeroizing<String>>> {
        anyhow::bail!("system credential vault unavailable")
    }
    pub(super) fn save(_: &Key, _: &str) -> Result<()> {
        anyhow::bail!("system credential vault unavailable")
    }
    pub(super) fn forget(_: &Key) -> Result<()> {
        anyhow::bail!("system credential vault unavailable")
    }
}

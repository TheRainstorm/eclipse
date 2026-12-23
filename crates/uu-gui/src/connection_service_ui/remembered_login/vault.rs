//! Desktop-only credential storage adapter for TURN account logins, backed by
//! the shared OS vault.
use super::Key;
use crate::os_vault::{self, Vault as OsVault};
use anyhow::Result;
use zeroize::Zeroizing;

pub(super) const MAX_PASSWORD: usize = os_vault::MAX_PASSWORD;

pub(super) trait Vault {
    fn load(&self, key: &Key) -> Result<Option<Zeroizing<String>>>;
    fn save(&self, key: &Key, password: &str) -> Result<()>;
    /// Success must mean the matching credential no longer exists.
    fn forget(&self, key: &Key) -> Result<()>;
}
pub(super) struct System;

fn with_entry<T>(key: &Key, f: impl FnOnce(&os_vault::Entry<'_>) -> T) -> T {
    let target = key.target();
    let label = key.label();
    let entry = os_vault::Entry {
        target: &target,
        username: key.email(),
        label: &label,
        purpose: "turn-account-login",
    };
    f(&entry)
}

impl Vault for System {
    fn load(&self, key: &Key) -> Result<Option<Zeroizing<String>>> {
        with_entry(key, |entry| os_vault::System.load(entry))
    }
    fn save(&self, key: &Key, password: &str) -> Result<()> {
        with_entry(key, |entry| os_vault::System.save(entry, password))
    }
    fn forget(&self, key: &Key) -> Result<()> {
        with_entry(key, |entry| os_vault::System.forget(entry))
    }
}

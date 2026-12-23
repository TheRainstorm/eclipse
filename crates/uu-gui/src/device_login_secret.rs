//! Per-device Windows login password storage backed exclusively by the OS
//! credential vault (Windows Credential Manager / Linux Secret Service).
//!
//! A tiny non-secret JSON marker stores only preferences (`auto_unlock`,
//! `press_enter`) and gates vault access so devices without a saved password
//! never touch the system keyring.
use crate::os_vault::{self, Entry, System, Vault};
use anyhow::{ensure, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::PathBuf};
use uu_core::Config;
use zeroize::Zeroizing;

pub(crate) const MAX_PASSWORD: usize = os_vault::MAX_PASSWORD;
const MAX_MARKER_BYTES: u64 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnlockPrefs {
    pub auto_unlock: bool,
    pub press_enter: bool,
}

impl Default for UnlockPrefs {
    fn default() -> Self {
        Self {
            auto_unlock: true,
            press_enter: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    device_id: String,
    device_name: String,
    identity: String,
    marker: PathBuf,
}

impl Key {
    fn new(config: &Config, device_id: &str, device_name: &str) -> Result<Self> {
        let device_id = device_id.trim();
        ensure!(!device_id.is_empty(), "empty device id");
        let profile = uu_core::service_profile::directory_key(&config.data_dir)?;
        let material = serde_json::to_vec(&(profile, device_id))?;
        let identity = format!("{:x}", Sha256::digest(material));
        let marker = config
            .state_dir
            .join("device-login-secrets")
            .join(format!("{identity}.json"));
        Ok(Self {
            device_id: device_id.to_owned(),
            device_name: device_name.to_owned(),
            identity,
            marker,
        })
    }

    fn target(&self) -> String {
        format!("Eclipse.Device.WindowsLogin.v1:{}", self.identity)
    }

    fn label(&self) -> String {
        let name = if self.device_name.trim().is_empty() {
            self.device_id.as_str()
        } else {
            self.device_name.trim()
        };
        format!("Eclipse Windows Login: {name}")
            .chars()
            .take(180)
            .collect()
    }

    fn with_entry<T>(&self, f: impl FnOnce(&Entry<'_>) -> T) -> T {
        let target = self.target();
        let label = self.label();
        let entry = Entry {
            target: &target,
            username: &self.device_id,
            label: &label,
            purpose: "device-windows-login",
        };
        f(&entry)
    }

    fn read_marker(&self) -> Result<Option<UnlockPrefs>> {
        match fs::symlink_metadata(&self.marker) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file()
                        && !metadata.file_type().is_symlink()
                        && metadata.len() <= MAX_MARKER_BYTES,
                    "invalid device login marker"
                );
                let bytes = fs::read(&self.marker)?;
                let prefs = serde_json::from_slice(&bytes)
                    .context("invalid device login marker contents")?;
                Ok(Some(prefs))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn lock(&self) -> Result<fs::File> {
        fs::create_dir_all(
            self.marker
                .parent()
                .context("invalid device login marker directory")?,
        )?;
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options.open(self.marker.with_extension("lock"))?;
        FileExt::lock_exclusive(&lock)?;
        Ok(lock)
    }

    fn write_marker(&self, prefs: UnlockPrefs) -> Result<()> {
        let dir = self
            .marker
            .parent()
            .context("invalid device login marker directory")?;
        fs::create_dir_all(dir)?;
        let bytes = serde_json::to_vec(&prefs)?;
        let tmp = dir.join(format!(".{}.{}.tmp", self.identity, uuid::Uuid::new_v4()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        if let Err(error) = fs::rename(&tmp, &self.marker) {
            let _ = fs::remove_file(&tmp);
            return Err(error.into());
        }
        Ok(())
    }

    fn remove_marker(&self) -> Result<()> {
        match fs::remove_file(&self.marker) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn load_with(&self, vault: &impl Vault) -> Result<Option<(Zeroizing<String>, UnlockPrefs)>> {
        if self.read_marker()?.is_none() {
            return Ok(None);
        }
        let _lock = self.lock()?;
        let Some(prefs) = self.read_marker()? else {
            return Ok(None);
        };
        let value = self.with_entry(|entry| vault.load(entry))?;
        match value {
            Some(secret) => Ok(Some((secret, prefs))),
            None => {
                self.remove_marker()?;
                Ok(None)
            }
        }
    }

    fn save_with(
        &self,
        vault: &impl Vault,
        password: Option<&str>,
        prefs: UnlockPrefs,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let existing = self.read_marker()?.is_some();
        match password {
            Some(secret) => {
                validate_password(secret)?;
                if let Err(error) = self.with_entry(|entry| vault.save(entry, secret)) {
                    if !existing {
                        let _ = self.with_entry(|entry| vault.forget(entry));
                        let _ = self.remove_marker();
                    }
                    return Err(error);
                }
                if let Err(error) = self.write_marker(prefs) {
                    if !existing {
                        let _ = self.with_entry(|entry| vault.forget(entry));
                    }
                    return Err(error);
                }
                Ok(())
            }
            None => {
                ensure!(
                    existing,
                    "{}",
                    uu_i18n::text("请先输入 Windows 登录密码")
                );
                self.write_marker(prefs)
            }
        }
    }

    fn forget_with(&self, vault: &impl Vault) -> Result<()> {
        if self.read_marker()?.is_none() {
            return Ok(());
        }
        let _lock = self.lock()?;
        if self.read_marker()?.is_some() {
            self.with_entry(|entry| vault.forget(entry))?;
            self.remove_marker()?;
        }
        Ok(())
    }
}

pub(crate) fn validate_password(password: &str) -> Result<()> {
    ensure!(
        !password.is_empty(),
        "{}",
        uu_i18n::text("请先输入 Windows 登录密码")
    );
    ensure!(
        password.len() <= MAX_PASSWORD,
        "{}",
        uu_i18n::text("Windows 登录密码长度超出限制")
    );
    ensure!(
        !password.chars().any(char::is_control),
        "{}",
        uu_i18n::text("Windows 登录密码不能包含控制字符")
    );
    Ok(())
}

/// Non-blocking marker lookup. Never contacts the OS credential vault.
pub(crate) fn prefs(config: &Config, device_id: &str) -> Option<UnlockPrefs> {
    Key::new(config, device_id, "").ok()?.read_marker().ok()?
}

/// Must be called off the UI render thread.
pub(crate) fn load(config: &Config, device_id: &str) -> Result<Option<(Zeroizing<String>, UnlockPrefs)>> {
    Key::new(config, device_id, "")?.load_with(&System)
}

/// Must be called off the UI render thread.
pub(crate) fn save(
    config: &Config,
    device_id: &str,
    device_name: &str,
    password: Option<&str>,
    prefs: UnlockPrefs,
) -> Result<()> {
    Key::new(config, device_id, device_name)?.save_with(&System, password, prefs)
}

/// Must be called off the UI render thread.
pub(crate) fn forget(config: &Config, device_id: &str) -> Result<()> {
    Key::new(config, device_id, "")?.forget_with(&System)
}

/// Best-effort background cleanup when devices are deleted from the book.
pub(crate) fn forget_in_background(config: Option<Config>, device_ids: Vec<String>) {
    let Some(config) = config else {
        return;
    };
    if device_ids.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for id in device_ids {
            let _ = forget(&config, &id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::HashMap,
    };

    #[derive(Default)]
    struct MemoryVault {
        secrets: RefCell<HashMap<String, Zeroizing<String>>>,
        reads: Cell<usize>,
        fail_save: Cell<bool>,
        fail_forget: Cell<bool>,
    }

    impl Vault for MemoryVault {
        fn load(&self, entry: &Entry<'_>) -> Result<Option<Zeroizing<String>>> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.secrets.borrow().get(entry.target).cloned())
        }
        fn save(&self, entry: &Entry<'_>, password: &str) -> Result<()> {
            ensure!(!self.fail_save.get(), "fixture save failed");
            self.secrets
                .borrow_mut()
                .insert(entry.target.to_owned(), Zeroizing::new(password.to_owned()));
            Ok(())
        }
        fn forget(&self, entry: &Entry<'_>) -> Result<()> {
            ensure!(!self.fail_forget.get(), "fixture forget failed");
            self.secrets.borrow_mut().remove(entry.target);
            Ok(())
        }
    }

    fn fixture() -> (PathBuf, Config) {
        let root = std::env::temp_dir().join(format!(
            "eclipse-device-login-secret-{}",
            uuid::Uuid::new_v4()
        ));
        let config = Config {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            signaling_host: String::new(),
        };
        (root, config)
    }

    #[test]
    fn marker_gates_vault_and_survives_device_rename() {
        let (root, config) = fixture();
        let vault = MemoryVault::default();
        let key_old = Key::new(&config, "dev-1", "Office PC").unwrap();
        let key_renamed = Key::new(&config, "dev-1", "Home PC").unwrap();
        assert_eq!(key_old.identity, key_renamed.identity);
        assert_eq!(key_old.target(), key_renamed.target());

        assert!(key_old.load_with(&vault).unwrap().is_none());
        assert_eq!(vault.reads.get(), 0, "missing marker must never query vault");
        assert!(prefs(&config, "dev-1").is_none());

        let initial_prefs = UnlockPrefs {
            auto_unlock: true,
            press_enter: false,
        };
        key_old
            .save_with(&vault, Some("WinP@ss!2026"), initial_prefs)
            .unwrap();
        assert_eq!(prefs(&config, "dev-1"), Some(initial_prefs));

        // Marker file never stores the secret password.
        let marker_text = fs::read_to_string(&key_old.marker).unwrap();
        assert!(!marker_text.contains("WinP@ss!2026"));

        let (loaded, loaded_prefs) = key_renamed.load_with(&vault).unwrap().unwrap();
        assert_eq!(loaded.as_str(), "WinP@ss!2026");
        assert_eq!(loaded_prefs, initial_prefs);

        // Preferences can be updated without re-entering the password.
        let updated = UnlockPrefs {
            auto_unlock: false,
            press_enter: true,
        };
        key_renamed.save_with(&vault, None, updated).unwrap();
        let (loaded, loaded_prefs) = key_old.load_with(&vault).unwrap().unwrap();
        assert_eq!(loaded.as_str(), "WinP@ss!2026");
        assert_eq!(loaded_prefs, updated);

        key_old.forget_with(&vault).unwrap();
        assert!(prefs(&config, "dev-1").is_none());
        assert!(key_old.load_with(&vault).unwrap().is_none());
        assert!(vault.secrets.borrow().is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_invalid_passwords_and_keeps_state_consistent_on_errors() {
        let (root, config) = fixture();
        let vault = MemoryVault::default();
        let key = Key::new(&config, "dev-2", "Workstation").unwrap();

        assert!(key.save_with(&vault, Some(""), UnlockPrefs::default()).is_err());
        assert!(key
            .save_with(&vault, Some("bad\npass"), UnlockPrefs::default())
            .is_err());
        assert!(key.save_with(&vault, None, UnlockPrefs::default()).is_err());

        vault.fail_save.set(true);
        assert!(key
            .save_with(&vault, Some("secret123"), UnlockPrefs::default())
            .is_err());
        assert!(key.read_marker().unwrap().is_none());

        vault.fail_save.set(false);
        key.save_with(&vault, Some("secret123"), UnlockPrefs::default())
            .unwrap();
        vault.fail_forget.set(true);
        assert!(key.forget_with(&vault).is_err());
        assert!(key.read_marker().unwrap().is_some());

        vault.fail_forget.set(false);
        key.forget_with(&vault).unwrap();
        assert!(key.read_marker().unwrap().is_none());

        fs::remove_dir_all(root).unwrap();
    }
}

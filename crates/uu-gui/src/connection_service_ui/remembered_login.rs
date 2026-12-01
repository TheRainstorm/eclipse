//! One explicit opt-in per local configuration, server origin and account.
//! A non-secret marker gates access to the operating system's password vault;
//! the password itself is never part of an application configuration file.
mod vault;

use anyhow::{ensure, Context, Result};
use eframe::egui;
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, sync::mpsc};
use uu_core::Config;
use uu_i18n::text;
use vault::{System, Vault};
use zeroize::Zeroizing;

pub(super) const REMEMBER_LOGIN: &str = "记住登录凭据";
const NOTE: &str = "仅在此电脑的当前配置中记住账号密码。取消勾选可忘记已保存的密码；退出登录不会自动忘记已勾选的凭据。";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    origin: String,
    email: String,
    identity: String,
    marker: PathBuf,
}

impl Key {
    fn new(config: &Config, address: &str, email: &str) -> Result<Self> {
        let (origin, email) = uu_core::internet::account_client::login_identity(address, email)?;
        let profile = uu_core::service_profile::directory_key(&config.data_dir)?;
        let material = serde_json::to_vec(&(profile, &origin, &email))?;
        let identity = format!("{:x}", Sha256::digest(material));
        let marker = config
            .state_dir
            .join("turn-account-logins")
            .join(format!("{identity}.remembered"));
        Ok(Self {
            origin,
            email,
            identity,
            marker,
        })
    }
    fn target(&self) -> String {
        format!("Eclipse.TURN.AccountLogin.v1:{}", self.identity)
    }
    fn label(&self) -> String {
        format!("Eclipse TURN: {} @ {}", self.email, self.origin)
            .chars()
            .take(180)
            .collect()
    }
    #[cfg(windows)]
    fn email(&self) -> &str {
        &self.email
    }

    fn marked(&self) -> Result<bool> {
        match fs::symlink_metadata(&self.marker) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink() && metadata.len() == 0,
                    "invalid remembered-login marker"
                );
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn lock(&self) -> Result<fs::File> {
        fs::create_dir_all(
            self.marker
                .parent()
                .context("invalid credential marker directory")?,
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

    fn mark(&self) -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&self.marker) {
            Ok(file) => file.sync_all()?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(self.marked()?, "invalid remembered-login marker");
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
    fn unmark(&self) -> Result<()> {
        match fs::remove_file(&self.marker) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn load_with(&self, vault: &impl Vault) -> Result<Option<Zeroizing<String>>> {
        // Default-off forms do not create state, contact a credential daemon,
        // or trigger a system unlock prompt.
        if !self.marked()? {
            return Ok(None);
        }
        let _lock = self.lock()?;
        if !self.marked()? {
            return Ok(None);
        }
        let value = vault.load(self)?;
        if value.is_none() {
            self.unmark()?;
        }
        Ok(value)
    }

    fn save_with(
        &self,
        vault: &impl Vault,
        password: &str,
        existing_only: bool,
        replacing: bool,
    ) -> Result<bool> {
        ensure!(
            !password.is_empty() && password.len() <= vault::MAX_PASSWORD,
            "invalid login credential"
        );
        let _lock = self.lock()?;
        let existing = self.marked()?;
        // A previously opened window may not recreate a credential that
        // another window explicitly forgot, unless the user opts in anew.
        if existing_only && !existing {
            return Ok(false);
        }
        if let Err(error) = vault.save(self, password) {
            // If a first save or confirmed password change failed, verify
            // that no new / now-invalid old credential remains. If this
            // cannot be confirmed, report that explicitly. A first failed
            // save never enables auto-fill in an otherwise unremembered
            // profile, even if the system vault is not available.
            if !existing || replacing {
                if let Err(cleanup) = vault.forget(self).and_then(|_| self.unmark()) {
                    return Err(error.context(format!("credential removal unconfirmed: {cleanup}")));
                }
            }
            return Err(error);
        }
        if !existing {
            // Never mark an unavailable or unsuccessful vault as remembered.
            if let Err(error) = self.mark() {
                if let Err(cleanup) = vault.forget(self) {
                    return Err(error.context(format!("credential removal unconfirmed: {cleanup}")));
                }
                return Err(error);
            }
        }
        Ok(true)
    }

    fn forget_with(&self, vault: &impl Vault) -> Result<()> {
        if !self.marked()? {
            return Ok(());
        }
        let _lock = self.lock()?;
        if self.marked()? {
            vault.forget(self)?;
            self.unmark()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct SaveRequest {
    key: Key,
    existing_only: bool,
}
impl SaveRequest {
    /// Call only after the account server accepted password authentication.
    pub(super) fn authenticated(&self, password: &str, replacing: bool) -> Result<bool, String> {
        self.key
            .save_with(&System, password, self.existing_only, replacing)
            .map_err(|error| format!("{error:#}"))
    }
}

#[derive(PartialEq, Eq)]
struct Input {
    data: PathBuf,
    state: PathBuf,
    origin: String,
    email: String,
}
enum Outcome {
    Loaded(Option<Zeroizing<String>>),
    Saved(bool),
    Forgotten,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Load,
    Save,
    Forget,
}
struct Job {
    serial: u64,
    kind: JobKind,
    result: mpsc::Receiver<Result<Outcome, String>>,
}

#[derive(Default)]
pub(super) struct Remembered {
    input: Option<Input>,
    key: Option<Key>,
    checked: bool,
    saved: bool,
    explicit: bool,
    typed: bool,
    autofilled: bool,
    load_needed: bool,
    serial: u64,
    job: Option<Job>,
    error: String,
}

impl Remembered {
    pub(super) fn mutating(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.kind != JobKind::Load)
    }
    pub(super) fn sync(
        &mut self,
        config: Option<&Config>,
        origin: &str,
        email: &str,
        guest: bool,
        password: &mut Zeroizing<String>,
        ctx: &egui::Context,
    ) {
        if guest {
            *password = Default::default();
        }
        let input = config.filter(|_| !guest).map(|config| Input {
            data: config.data_dir.clone(),
            state: config.state_dir.clone(),
            origin: origin.to_owned(),
            email: email.to_owned(),
        });
        if self.input != input {
            let next = input
                .as_ref()
                .and_then(|_| config)
                .and_then(|config| Key::new(config, origin, email).ok());
            self.input = input;
            if self.key != next {
                // No password (including an auto-filled one) crosses a
                // canonical server/account or guest-mode boundary.
                *password = Default::default();
                self.serial = self.serial.wrapping_add(1);
                self.key = next;
                self.checked = false;
                self.saved = false;
                self.explicit = false;
                self.typed = false;
                self.autofilled = false;
                self.error.clear();
                self.load_needed = false;
                if let Some(key) = &self.key {
                    match key.marked() {
                        Ok(true) => {
                            self.checked = true;
                            self.saved = true;
                            self.load_needed = true;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            self.error = uu_i18n::format!("无法读取记住登录凭据状态：{error:#}")
                        }
                    }
                }
            } else if guest {
                *password = Default::default();
            }
        }
        self.poll(password);
        if self.load_needed && self.job.is_none() {
            self.load_needed = false;
            if let Some(key) = self.key.clone() {
                self.start(JobKind::Load, ctx, move || {
                    key.load_with(&System).map(Outcome::Loaded)
                });
            }
        }
        if self.job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn start(
        &mut self,
        kind: JobKind,
        ctx: &egui::Context,
        work: impl FnOnce() -> Result<Outcome> + Send + 'static,
    ) {
        let (send, result) = mpsc::channel();
        let ctx = ctx.clone();
        let serial = self.serial;
        std::thread::spawn(move || {
            let _ = send.send(work().map_err(|error| format!("{error:#}")));
            ctx.request_repaint();
        });
        self.job = Some(Job {
            serial,
            kind,
            result,
        });
    }

    fn poll(&mut self, password: &mut Zeroizing<String>) {
        let Some(job) = self.job.as_ref() else {
            return;
        };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(text("后台操作未返回结果，请刷新确认状态。").into())
            }
        };
        let job = self.job.take().unwrap();
        if job.serial != self.serial {
            return;
        }
        match result {
            Ok(Outcome::Loaded(Some(value))) => {
                if !self.typed && self.checked {
                    *password = value;
                    self.autofilled = true;
                }
            }
            Ok(Outcome::Loaded(None)) => {
                self.saved = false;
                self.checked = false;
                self.explicit = false;
            }
            Ok(Outcome::Saved(value)) => self.finish_save(Ok(value)),
            Ok(Outcome::Forgotten) => {
                self.saved = false;
                self.checked = false;
                self.explicit = false;
                self.error.clear();
            }
            Err(error) if job.kind == JobKind::Load => {
                // The marker is still present. An unavailable/locked vault
                // must not be presented as if its password were forgotten.
                self.error = uu_i18n::format!("无法读取已记住的登录凭据：{error}");
            }
            Err(error) if job.kind == JobKind::Forget => {
                self.saved = true;
                self.checked = true;
                self.explicit = false;
                self.error = uu_i18n::format!("未能忘记登录凭据：{error}");
            }
            Err(error) => self.finish_save(Err(error)),
        }
    }

    pub(super) fn password_edited(&mut self) {
        self.typed = true;
        self.autofilled = false;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        authenticated: bool,
        password: &mut Zeroizing<String>,
    ) {
        let mut checked = self.checked;
        let enabled = self.key.is_some() && self.job.is_none();
        if ui
            .add_enabled_ui(enabled, |ui| {
                ui.checkbox(&mut checked, text(REMEMBER_LOGIN))
            })
            .inner
            .on_hover_text(text(NOTE))
            .changed()
        {
            self.checked = checked;
            self.explicit = checked;
            self.error.clear();
            let key = self.key.clone().unwrap();
            if !checked {
                if !authenticated && self.autofilled {
                    *password = Default::default();
                }
                self.autofilled = false;
                if self.saved {
                    self.start(JobKind::Forget, ui.ctx(), move || {
                        key.forget_with(&System)?;
                        Ok(Outcome::Forgotten)
                    });
                }
            } else if authenticated {
                let password = password.clone();
                self.start(JobKind::Save, ui.ctx(), move || {
                    Ok(Outcome::Saved(
                        key.save_with(&System, &password, false, false)?,
                    ))
                });
            }
        }
        if self.checked {
            ui.weak(text("记住的密码可用于本机再次登录管理网络。"));
        }
        if self.job.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak(text("正在处理系统登录凭据…"));
            });
        }
        if !self.error.is_empty() {
            ui.colored_label(crate::theme::palette(ui.visuals()).danger, &self.error);
        }
    }

    pub(super) fn save_request(&self) -> Option<SaveRequest> {
        self.checked.then_some(())?;
        Some(SaveRequest {
            key: self.key.clone()?,
            existing_only: !self.explicit,
        })
    }
    pub(super) fn finish_save(&mut self, result: Result<bool, String>) {
        self.explicit = false;
        match result {
            Ok(saved) => {
                self.saved = saved;
                self.checked = saved;
                self.error.clear();
            }
            Err(error) => {
                self.saved = self
                    .key
                    .as_ref()
                    .and_then(|key| key.marked().ok())
                    .unwrap_or(self.saved);
                self.checked = self.saved;
                self.error = uu_i18n::format!("未能记住登录凭据：{error}");
            }
        }
    }

    pub(super) fn logout(&mut self, password: &mut Zeroizing<String>) {
        *password = Default::default();
        // Reopening the login form may refill only a deliberately stored
        // credential. There is never an automatic management login.
        self.input = None;
        self.key = None;
        self.checked = false;
        self.saved = false;
        self.explicit = false;
        self.typed = false;
        self.autofilled = false;
        self.load_needed = false;
        self.error.clear();
        self.serial = self.serial.wrapping_add(1);
    }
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
        fn load(&self, key: &Key) -> Result<Option<Zeroizing<String>>> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.secrets.borrow().get(&key.target()).cloned())
        }
        fn save(&self, key: &Key, password: &str) -> Result<()> {
            ensure!(!self.fail_save.get(), "fixture save failed");
            self.secrets
                .borrow_mut()
                .insert(key.target(), Zeroizing::new(password.to_owned()));
            Ok(())
        }
        fn forget(&self, key: &Key) -> Result<()> {
            ensure!(!self.fail_forget.get(), "fixture forget failed");
            self.secrets.borrow_mut().remove(&key.target());
            Ok(())
        }
    }
    fn fixture() -> (PathBuf, Config) {
        let root =
            std::env::temp_dir().join(format!("eclipse-credential-test-{}", uuid::Uuid::new_v4()));
        let config = Config {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            signaling_host: String::new(),
        };
        (root, config)
    }
    #[test]
    fn opt_in_scopes_secrets_and_forgetting_cannot_be_undone_by_an_older_window() {
        let (root, config) = fixture();
        let a = Key::new(
            &config,
            "WSS://SIGNAL.EXAMPLE:9443/v1/account",
            " Owner@example.test ",
        )
        .unwrap();
        assert_eq!(
            a,
            Key::new(&config, "signal.example:9443", "owner@example.test").unwrap()
        );
        let b = Key::new(&config, "wss://other.example:9443", "owner@example.test").unwrap();
        let c = Key::new(&config, "wss://signal.example:9443", "other@example.test").unwrap();
        let other = Config {
            data_dir: root.join("different-profile"),
            ..config.clone()
        };
        assert_ne!(
            a,
            Key::new(&other, "signal.example:9443", "owner@example.test").unwrap()
        );
        let vault = MemoryVault::default();
        assert!(a.load_with(&vault).unwrap().is_none());
        assert_eq!(vault.reads.get(), 0);
        assert!(!root.exists());
        assert!(a
            .save_with(&vault, "generated fixture password", false, false)
            .unwrap());
        assert_eq!(fs::read(&a.marker).unwrap(), b"");
        assert_eq!(
            a.load_with(&vault).unwrap().unwrap().as_str(),
            "generated fixture password"
        );
        assert!(b.load_with(&vault).unwrap().is_none() && c.load_with(&vault).unwrap().is_none());
        a.forget_with(&vault).unwrap();
        assert!(a.load_with(&vault).unwrap().is_none());
        assert!(!a
            .save_with(&vault, "older window password", true, false)
            .unwrap());
        assert!(vault.secrets.borrow().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn storage_failure_or_locked_forget_never_claims_the_wrong_state() {
        let (root, config) = fixture();
        let key = Key::new(&config, "signal.example:9443", "owner@example.test").unwrap();
        let vault = MemoryVault::default();
        vault.fail_save.set(true);
        vault.fail_forget.set(true);
        assert!(key
            .save_with(&vault, "generated fixture", false, false)
            .is_err());
        assert!(!key.marked().unwrap());
        vault.fail_forget.set(false);
        vault.fail_save.set(false);
        key.save_with(&vault, "generated fixture", false, false)
            .unwrap();
        vault.fail_forget.set(true);
        assert!(key.forget_with(&vault).is_err());
        assert!(key.marked().unwrap());
        vault.fail_forget.set(false);
        key.forget_with(&vault).unwrap();
        assert!(!key.marked().unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn a_late_vault_read_never_replaces_a_manually_entered_password() {
        let ctx = egui::Context::default();
        let (_root, config) = fixture();
        let mut state = Remembered::default();
        let mut password = Zeroizing::new(String::new());
        state.sync(
            Some(&config),
            "signal.example:9443",
            "owner@example.test",
            false,
            &mut password,
            &ctx,
        );
        state.checked = true;
        let (send, result) = mpsc::channel();
        state.job = Some(Job {
            serial: state.serial,
            kind: JobKind::Load,
            result,
        });
        password = Zeroizing::new("entered manually".into());
        state.password_edited();
        send.send(Ok(Outcome::Loaded(Some(Zeroizing::new(
            "stored fixture".into(),
        )))))
        .ok()
        .unwrap();
        state.poll(&mut password);
        assert_eq!(password.as_str(), "entered manually");
        assert!(!state.autofilled);
        state.sync(
            Some(&config),
            "signal.example:9443",
            "owner@example.test",
            true,
            &mut password,
            &ctx,
        );
        assert!(password.is_empty() && state.save_request().is_none());
    }
    #[test]
    #[ignore = "requires an unlocked desktop credential vault; uses a generated isolated test identity"]
    fn system_vault_roundtrip() {
        let (root, config) = fixture();
        let key = Key::new(&config, "signal.example:9443", "owner@example.test").unwrap();
        // Exercise the actual platform ABI, including arbitrary UTF-8 and
        // control characters. Always attempt to delete our own credential.
        let first = Zeroizing::new(format!("fixture-{}-密码\n\0", uuid::Uuid::new_v4()));
        let second = Zeroizing::new(format!("replacement-{}", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            ensure!(
                key.load_with(&System)?.is_none(),
                "unexpected fixture credential"
            );
            ensure!(
                key.save_with(&System, &first, false, false)?,
                "fixture save not confirmed"
            );
            ensure!(
                key.load_with(&System)?
                    .is_some_and(|value| *value == *first),
                "fixture password mismatch"
            );
            ensure!(
                key.save_with(&System, &second, true, true)?,
                "fixture replacement not confirmed"
            );
            ensure!(
                key.load_with(&System)?
                    .is_some_and(|value| *value == *second),
                "fixture replacement mismatch"
            );
            key.forget_with(&System)?;
            ensure!(
                !key.marked()? && System.load(&key)?.is_none(),
                "fixture deletion not confirmed"
            );
            Ok(())
        })();
        let cleanup = System.forget(&key);
        let _ = fs::remove_dir_all(root);
        result.unwrap();
        cleanup.unwrap();
    }
    #[test]
    fn default_identity_changes_and_logout_do_not_reuse_admin_passwords() {
        let (_root, config) = fixture();
        let ctx = egui::Context::default();
        let mut state = Remembered::default();
        let mut password = Zeroizing::new(String::new());
        state.sync(
            Some(&config),
            "signal.example:9443",
            "owner@example.test",
            false,
            &mut password,
            &ctx,
        );
        assert!(!state.checked && state.save_request().is_none());
        *password = "manually entered".into();
        state.password_edited();
        state.sync(
            Some(&config),
            "wss://signal.example:9443",
            "OWNER@example.test",
            false,
            &mut password,
            &ctx,
        );
        assert_eq!(password.as_str(), "manually entered");
        state.sync(
            Some(&config),
            "different.example:9443",
            "owner@example.test",
            false,
            &mut password,
            &ctx,
        );
        assert!(password.is_empty() && !state.checked);
        *password = "manual login".into();
        state.logout(&mut password);
        assert!(password.is_empty() && state.save_request().is_none());
    }
}

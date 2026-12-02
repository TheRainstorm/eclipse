//! Persistent private signaling accounts. An account authenticates a person for
//! policy management and enrollment. A device token authenticates a single
//! device for signaling. The two types of credentials are never interchangeable.
mod model;
pub use model::*;
mod policy;

use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use rand::{rngs::OsRng, RngCore};
use ring::pbkdf2;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    num::NonZeroU32,
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;

const ITERATIONS: u32 = 600_000;
const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const PASSWORD_LENGTH_HELP: &str = "密码须为 12–1024 个 UTF-8 字节";
const MAX_PASSWORD_BYTES: usize = 1024;

pub fn valid_new_password(value: &str) -> bool {
    (12..=MAX_PASSWORD_BYTES).contains(&value.len())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Password {
    salt: [u8; 16],
    pbkdf2_sha256: [u8; 32],
}
impl Password {
    fn new(value: &str) -> Result<Self> {
        ensure!(valid_new_password(value), "account_password_length");
        let mut salt = [0; 16];
        OsRng.fill_bytes(&mut salt);
        let mut hash = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(ITERATIONS).unwrap(),
            &salt,
            value.as_bytes(),
            &mut hash,
        );
        Ok(Self {
            salt,
            pbkdf2_sha256: hash,
        })
    }
    fn matches(&self, value: &str) -> bool {
        pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(ITERATIONS).unwrap(),
            &self.salt,
            value.as_bytes(),
            &self.pbkdf2_sha256,
        )
        .is_ok()
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    password: Password,
    role: Role,
    permissions: Permissions,
    enabled: bool,
    zones: BTreeMap<String, bool>,
    permits: BTreeMap<String, Permit>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Permit {
    name: String,
    zone: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Device {
    email: String,
    name: String,
    zone: String,
    token_digest: Option<[u8; 32]>,
    guest: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Database {
    // Version 1 fixes the KDF and iteration count. Readers reject new versions.
    version: u32,
    accounts: BTreeMap<String, Account>,
    devices: BTreeMap<String, Device>,
    zone_rules: BTreeSet<ZoneRule>,
    grants: BTreeSet<DeviceGrant>,
    retired_tokens: BTreeSet<[u8; 32]>,
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}
impl Store {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    fn lock(&self, writing: bool) -> Result<File> {
        let mut lock_path = self.path.as_os_str().to_owned();
        lock_path.push(".lock");
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(Path::new(&lock_path))?;
        if writing {
            FileExt::lock_exclusive(&lock)?;
        } else {
            FileExt::lock_shared(&lock)?;
        }
        Ok(lock)
    }
    fn read(&self) -> Result<Database> {
        let file = File::open(&self.path)?;
        let mut bytes = Vec::new();
        file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= MAX_BYTES, "account store too large");
        let db: Database = serde_json::from_slice(&bytes).context("invalid account store")?;
        ensure!(db.version == 1, "unsupported account store version");
        Ok(db)
    }
    fn save(&self, db: &Database) -> Result<()> {
        let bytes = serde_json::to_vec(db)?;
        ensure!(bytes.len() <= MAX_BYTES, "account store too large");
        crate::private_file::write_atomic(&self.path, &bytes)?;
        #[cfg(unix)]
        File::open(
            self.path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?
        .sync_all()?;
        Ok(())
    }
    fn query<T>(&self, f: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
        let _guard = self.lock(false)?;
        f(&self.read()?)
    }
    fn update<T>(&self, f: impl FnOnce(&mut Database) -> Result<T>) -> Result<T> {
        let _guard = self.lock(true)?;
        let mut db = self.read()?;
        let result = f(&mut db)?;
        self.save(&db)?;
        Ok(result)
    }

    pub fn validate(&self) -> Result<()> {
        self.query(|_| Ok(()))
    }

    /// Local operator-only initialization. Existing or damaged files are never overwritten.
    pub fn bootstrap(&self, email: &str, password: &str) -> Result<()> {
        let email = normalize_email(email)?;
        let hash = Password::new(password)?;
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let _guard = self.lock(true)?;
        match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Ok(_) => bail!("account store already exists"),
            Err(e) => return Err(e.into()),
        }
        let mut db = Database {
            version: 1,
            accounts: BTreeMap::new(),
            devices: BTreeMap::new(),
            zone_rules: BTreeSet::new(),
            grants: BTreeSet::new(),
            retired_tokens: BTreeSet::new(),
        };
        db.create_account(email, hash, Role::Admin, Permissions::default())?;
        self.save(&db)
    }

    // The KDF runs outside file locks. Before using the result, callers recheck
    // the exact verifier and active status in the snapshot they act upon.
    fn login(&self, email: &str, password: &str) -> Result<(String, Password)> {
        ensure!(password.len() <= MAX_PASSWORD_BYTES, "account_credentials_invalid");
        let email = normalize_email(email).map_err(|_| anyhow::anyhow!("account_credentials_invalid"))?;
        let hash = self.query(|db| {
            Ok(db
                .accounts
                .get(&email)
                .filter(|a| a.enabled)
                .map(|a| a.password.clone()))
        })?;
        let dummy = Password {
            salt: [0; 16],
            pbkdf2_sha256: [0; 32],
        };
        let valid = hash.as_ref().unwrap_or(&dummy).matches(password);
        ensure!(valid && hash.is_some(), "account_credentials_invalid");
        Ok((email, hash.unwrap()))
    }

    pub fn manage(&self, email: &str, password: &str, action: Action) -> Result<View> {
        self.manage_inner(email, password, action, false)
    }

    pub(super) fn manage_admin(&self, email: &str, password: &str, action: Action) -> Result<View> {
        self.manage_inner(email, password, action, true)
    }

    fn manage_inner(&self, email: &str, password: &str, action: Action, require_admin: bool) -> Result<View> {
        let (email, verifier) = self.login(email, password)?;
        let authorize = |db: &Database| -> Result<()> {
            let account = db.check_login(&email, &verifier)?;
            ensure!(!require_admin || account.role == Role::Admin, "administrator_required");
            Ok(())
        };
        if matches!(action, Action::List) {
            return self.query(|db| {
                authorize(db)?;
                db.view(&email)
            });
        }
        let new_hash = match &action {
            Action::CreateAccount { password, .. } | Action::SetPassword { password, .. } => {
                Some(Password::new(password)?)
            }
            _ => None,
        };
        self.update(|db| {
            authorize(db)?;
            db.apply(&email, &action, new_hash)?;
            db.view(&email)
        })
    }

    /// The TLS endpoint must first verify this device's fresh signed challenge
    /// and pass the ID derived from its verified public key. Re-enrollment
    /// rotates an active device's token without changing its assigned policy.
    pub fn enroll(
        &self,
        email: &str,
        password: &str,
        device: &str,
        name: &str,
        bearer: &str,
    ) -> Result<String> {
        check_device(device, name, bearer)?;
        let name = name.trim();
        let (email, verifier) = self.login(email, password)?;
        self.update(|db| {
            let account = db.check_login(&email, &verifier)?;
            ensure!(account.permissions.enroll, "account_enrollment_not_allowed");
            let (zone, guest) = match db.devices.get(device) {
                Some(existing) => {
                    ensure!(existing.email == email, "device_enrolled_to_other_account");
                    ensure!(existing.token_digest.is_some(), "device_enrollment_inactive");
                    (existing.zone.clone(), existing.guest)
                }
                None => ("lan".to_owned(), false),
            };
            db.activate(&email, device, name, zone, guest, bearer)?;
            Ok(bearer.to_owned())
        })
    }
    /// The caller verifies the same fresh device proof as for enrollment. A
    /// permit names the exact account and device and is consumed on success.
    pub fn claim(&self, email: &str, device: &str, name: &str, bearer: &str) -> Result<String> {
        let email = normalize_email(email)?;
        check_device(device, name, bearer)?;
        self.update(|db| {
            let account = db
                .accounts
                .get_mut(&email)
                .filter(|a| a.enabled && a.permissions.enroll)
                .context("device admission denied")?;
            let existing = db.devices.get(device);
            let permit = if let Some(record) = existing.filter(|d| d.token_digest.is_some()) {
                // A lost response or failed local import can be retried with a
                // new signed bearer for this guest key. Owner logins and revoked
                // guests cannot take this path.
                ensure!(
                    record.email == email && record.guest,
                    "device admission denied"
                );
                Permit {
                    name: record.name.clone(),
                    zone: record.zone.clone(),
                }
            } else {
                ensure!(
                    existing.is_none_or(|d| d.email == email),
                    "device admission denied"
                );
                account
                    .permits
                    .remove(device)
                    .context("device admission denied")?
            };
            db.activate(&email, device, &permit.name, permit.zone, true, bearer)?;
            Ok(bearer.to_owned())
        })
    }

    /// Capture one committed policy revision for a batch of live-session checks.
    /// Callers release the snapshot after that batch so later changes take effect.
    pub fn access_snapshot(&self) -> Result<AccessSnapshot> {
        let _guard = self.lock(false)?;
        Ok(AccessSnapshot(self.read()?))
    }
    pub fn authenticate(&self, token: &str) -> Result<Principal> {
        self.access_snapshot()?.authenticate(token)
    }
    pub fn allowed(&self, source: &str, target: &str) -> Result<bool> {
        Ok(self.access_snapshot()?.allowed(source, target))
    }
    pub fn authorized_targets(&self, token: &str) -> Result<Vec<String>> {
        self.access_snapshot()?.authorized_targets(token)
    }
}

pub struct AccessSnapshot(Database);

/// Server-side identity binding. The digest is never a signaling credential.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BrowserIdentity {
    Unknown,
    Unavailable,
    Enrolled { digest: [u8; 32], can_host: bool },
}

impl AccessSnapshot {
    pub(super) fn browser_identity(&self, id: &str) -> BrowserIdentity {
        if let Some(device) = self.0.devices.get(id) {
            if let (Some(digest), Some(account)) = (device.token_digest, self.0.accounts.get(&device.email)) {
                if account.enabled {
                    return BrowserIdentity::Enrolled { digest, can_host: account.permissions.host };
                }
            }
            return BrowserIdentity::Unavailable;
        }
        if self.0.accounts.values().any(|account| account.permits.contains_key(id)) {
            BrowserIdentity::Unavailable
        } else {
            BrowserIdentity::Unknown
        }
    }
    pub fn authenticate(&self, token: &str) -> Result<Principal> {
        self.0.authenticate(token)
    }
    pub fn allowed(&self, source: &str, target: &str) -> bool {
        self.0.allowed(source, target)
    }
    pub fn authorized_targets(&self, token: &str) -> Result<Vec<String>> {
        let principal = self.authenticate(token)?;
        Ok(self
            .0
            .devices
            .keys()
            .filter(|t| self.allowed(&principal.device, t))
            .cloned()
            .collect())
    }
}
fn check_device(device: &str, name: &str, bearer: &str) -> Result<()> {
    ensure!(id_valid(bearer), "invalid device credential");
    validate_identity_name(device, name)
}
fn validate_identity_name(device: &str, name: &str) -> Result<()> {
    ensure!(id_valid(device), "invalid device identity");
    let name = name.trim();
    ensure!(
        !name.is_empty() && name.chars().count() <= 64 && !name.chars().any(char::is_control),
        "invalid device name"
    );
    Ok(())
}
fn id_valid(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub(super) fn normalize_email(input: &str) -> Result<String> {
    let value = input.trim().to_ascii_lowercase();
    let (local, domain) = value.split_once('@').context("invalid email")?;
    ensure!(
        value.len() <= 254
            && !local.is_empty()
            && local.len() <= 64
            && !domain.is_empty()
            && !local.starts_with('.')
            && !local.ends_with('.')
            && !local.contains("..")
            && local
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+-/=?^_`{|}~".contains(&b))
            && domain.split('.').all(|s| !s.is_empty()
                && s.len() <= 63
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "invalid email"
    );
    Ok(value)
}

impl Database {
    fn activate(
        &mut self,
        email: &str,
        id: &str,
        name: &str,
        zone: String,
        guest: bool,
        bearer: &str,
    ) -> Result<()> {
        let digest: [u8; 32] = Sha256::digest(bearer.as_bytes()).into();
        ensure!(
            !self.retired_tokens.contains(&digest)
                && !self
                    .devices
                    .iter()
                    .any(|(other, d)| other != id && d.token_digest == Some(digest)),
            "credential unavailable"
        );
        let device = Device {
            email: email.to_owned(),
            name: name.to_owned(),
            zone,
            token_digest: Some(digest),
            guest,
        };
        if let Some(previous) = self
            .devices
            .insert(id.to_owned(), device)
            .and_then(|d| d.token_digest)
        {
            if previous != digest {
                self.retired_tokens.insert(previous);
            }
        }
        for account in self.accounts.values_mut() {
            account.permits.remove(id);
        }
        Ok(())
    }
    fn check_login(&self, email: &str, verifier: &Password) -> Result<&Account> {
        self.accounts
            .get(email)
            .filter(|a| a.enabled && a.password == *verifier)
            .context("account_credentials_invalid")
    }
    fn authenticate(&self, token: &str) -> Result<Principal> {
        ensure!(id_valid(token), "invalid device credential");
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        for (id, device) in &self.devices {
            if device
                .token_digest
                .as_ref()
                .is_some_and(|d| bool::from(d.ct_eq(&digest)))
                && self.accounts.get(&device.email).is_some_and(|a| a.enabled)
            {
                return Ok(Principal {
                    email: device.email.clone(),
                    device: id.clone(),
                    permissions: self.accounts[&device.email].permissions,
                });
            }
        }
        bail!("invalid device credential")
    }
}
#[cfg(test)]
mod tests;

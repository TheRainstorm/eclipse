//! A configuration directory owns both its client state and its host profile.
//! Windows runs one selected host from protected storage and mirrors host data
//! back as the owning user; a different frontend never edits that profile.
use anyhow::{ensure, Context, Result};
use crate::{config_file, internet::community::bootstrap};
const BOOK_YAML: &str = "device-trust/connections.yaml";
const LEGACY_BOOK: &str = "device-trust/connections.json";
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

pub fn directory_key(directory: &Path) -> Result<String> {
    let absolute = if directory.is_absolute() {
        directory.to_path_buf()
    } else {
        std::env::current_dir()?.join(directory)
    };
    let mut normalized = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(part.as_os_str()),
        }
    }
    let mut ancestor = normalized.as_path();
    let mut tail = Vec::new();
    while !ancestor.try_exists()? {
        tail.push(
            ancestor
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("configuration directory unavailable"))?,
        );
        ancestor = ancestor
            .parent()
            .ok_or_else(|| anyhow::anyhow!("configuration directory unavailable"))?;
    }
    let mut path = ancestor.canonicalize()?;
    for part in tail.into_iter().rev() {
        path.push(part);
    }
    #[cfg(windows)]
    let bytes = path.to_string_lossy().to_lowercase().into_bytes();
    #[cfg(not(windows))]
    let bytes = path.as_os_str().as_encoded_bytes().to_vec();
    Ok(hex::encode(Sha256::digest(bytes)))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Info {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub version: u32,
    pub info: Info,
    pub user_data: PathBuf,
    pub revision: String,
    pub build: String,
    /// Protected runtime identity survives an explicit user-storage relocation.
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub storage_id: Option<String>,
}
impl Binding {
    pub fn new(user_data: PathBuf, revision: String, build: String) -> Result<Self> {
        let id = directory_key(&user_data)?;
        let label = if user_data.file_name().is_some_and(|s| s == "data") {
            user_data
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
        } else {
            user_data.file_name()
        };
        let name = label
            .map(|s| {
                s.to_string_lossy()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect()
            })
            .unwrap_or_else(|| "Eclipse".into());
        let value = Self {
            version: 1,
            info: Info { id, name },
            user_data,
            revision,
            build,
            storage_id: None,
        };
        value.validate()?;
        Ok(value)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && valid_id(&self.info.id) && self.user_data.is_absolute(),
            "Invalid Eclipse host profile"
        );
        ensure!(self.storage_id.as_deref().is_none_or(valid_id), "Invalid host runtime storage identity");
        ensure!(
            self.revision.len() == 40
                && self.revision.bytes().all(|c| c.is_ascii_hexdigit())
                && self.build.len() == 64
                && self.build.bytes().all(|c| c.is_ascii_hexdigit()),
            "Invalid host profile build binding"
        );
        ensure!(
            !self.info.name.is_empty()
                && self.info.name.chars().count() <= 64
                && !self.info.name.chars().any(char::is_control),
            "Invalid host profile name"
        );
        Ok(())
    }
    pub fn matches_build(&self, revision: &str, build: &str) -> bool {
        self.revision == revision && self.build == build
    }
    pub fn source(&self) -> PathBuf {
        self.user_data.join("server")
    }
    pub fn storage_id(&self) -> &str { self.storage_id.as_deref().unwrap_or(&self.info.id) }

    pub fn relocated(&self, user_data: PathBuf) -> Result<Self> {
        let mut moved = Self::new(user_data, self.revision.clone(), self.build.clone())?;
        moved.storage_id = Some(self.storage_id().to_owned());
        Ok(moved)
    }

    /// Reopening a migrated profile or updating its binaries must keep the
    /// same protected runtime directory and virtual-display ownership scope.
    pub fn restore_storage(&mut self, root: &Path) -> Result<()> {
        let profiles = root.join("profiles");
        if !profiles.try_exists()? { return Ok(()); }
        let mut found = None;
        for (count, entry) in std::fs::read_dir(&profiles)?.enumerate() {
            ensure!(count < 1024, "Too many protected host profiles");
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|id| valid_id(id)) else { continue; };
            let file = entry.path().join("profile-binding.json");
            if !file.try_exists()? { continue; }
            let bytes = crate::device_trust::read_private(&file)?;
            ensure!(bytes.len() <= 64 * 1024, "Host profile binding is too large");
            let stored: Binding = serde_json::from_slice(&bytes)?;
            stored.validate()?;
            ensure!(stored.storage_id() == id, "Protected host profile location differs");
            if stored.info.id == self.info.id {
                ensure!(found.is_none(), "Duplicate host profile storage mapping");
                found = Some(stored.storage_id().to_owned());
            } else if id == self.storage_id() {
                // A retained source-directory backup becomes a distinct profile
                // if explicitly activated after its storage was moved elsewhere.
                self.storage_id = Some(hex::encode(sha2::Sha256::digest(uuid::Uuid::new_v4().as_bytes())));
            }
        }
        if let Some(id) = found { self.storage_id = Some(id); }
        Ok(())
    }
    pub fn config(&self, root: &Path) -> crate::Config {
        let root = root.join("profiles").join(self.storage_id());
        crate::Config {
            data_dir: root.join("data/eclipse"),
            state_dir: root.join("state/eclipse"),
            signaling_host: String::new(),
        }
    }
}

/// Copying a profile must rebase credentials owned by that profile, including
/// the separate host subtree. External files remain external by design.
pub(crate) fn rebase_copied_connections(source: &Path, staging: &Path, destination: &Path) -> Result<()> {
    let file=staging.join(BOOK_YAML);
    let Some(mut book)=config_file::read_private_with(&file,1024*1024,|format,bytes|{
        crate::device_book::Store::decode_at(&source.join("device-trust"),format,bytes)
    })? else {return Ok(())};
    let trust = source.join("device-trust");
    for service in &mut book.services {
        for path in std::iter::once(&mut service.token_file).chain(service.certificate.iter_mut()) {
            if let Ok(relative) = path.strip_prefix(&trust) {
                // Keep store-owned files portable for a subsequent raw copy.
                *path = relative.to_path_buf();
            } else if let Ok(relative) = path.strip_prefix(source) {
                *path = destination.join(relative);
            }
        }
    }
    crate::private_file::write_atomic(&file, &config_file::encode(&book)?)?;
    Ok(())
}
pub fn valid_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Runs as the ordinary GUI user, before requesting installation authorization.
pub fn prepare_source(config: &crate::Config) -> Result<()> {
    let source = config.at("server");
    let points = bootstrap::load(config)?;
    let path = source.join(bootstrap::FILE);
    let saved = bootstrap::load_existing(&path)?;
    prepare_host_book(config,&source)?;
    // This runs as the profile owner. The privileged service receives validated
    // bootstrap contents, never a caller-supplied path to open itself.
    if saved.as_ref() != Some(&points) {
        crate::private_file::write_atomic(&path,&bootstrap::to_yaml(&points)?)?;
    }
    Ok(())
}

fn prepare_host_book(config:&crate::Config,source:&Path)->Result<()> {
    if source.join(BOOK_YAML).try_exists()? || source.join(LEGACY_BOOK).try_exists()? {
        let identity = source.join("device-trust/identity.pk8");
        let metadata = fs::metadata(&identity)
            .with_context(|| format!("检查服务端身份文件失败，原配置已保留：{}", identity.display()))?;
        ensure!(metadata.is_file(), "服务端身份必须是文件：{}", identity.display());
        crate::device_book::Store::open(source.join("device-trust"))?.read()?;
        crate::device_trust::TrustStore::open(source.join("device-trust"))?;
        return Ok(());
    }
    let client = crate::device_book::Store::open(config.at("device-trust"))?.read()?;
    let store = crate::device_book::Store::open(source.join("device-trust"))?;
    crate::device_trust::TrustStore::open(source.join("device-trust"))?;
    let mut book = crate::device_book::Book::default();
    book.legacy_imported = true;
    book.sharing = client.sharing;
    book.sharing.auto_start = false;
    for mut service in client.services.into_iter().filter(|s| s.host_enabled) {
        // Copy the endpoint-bound credential as an opaque private record.
        // A protected host may publish the enrolled account device even though
        // its desktop trust key is a separate identity.
        let endpoint = crate::internet::self_hosted::Config {
            url: service.address.clone(), token_file: service.token_file.clone(),
            ca_file: service.certificate.clone(), insecure_skip_verify: service.insecure_skip_verify,
        };
        endpoint.validate_local()?;
        let token = crate::device_trust::read_private(&service.token_file)?;
        let destination = source.join("device-trust").join(format!("account-device-{}-{}.json", service.id, uuid::Uuid::new_v4()));
        crate::private_file::write_atomic(&destination, &token)?;
        service.token_file = destination;
        if let Some(path) = &service.certificate {
            let bytes = crate::device_trust::read_private(path)?;
            let destination = source
                .join("device-trust")
                .join(format!("service-ca-{}.pem", service.id));
            crate::private_file::write_atomic(&destination, &bytes)?;
            service.certificate = Some(destination);
        }
        book.services.push(service);
    }
    store.edit(|value| {
        *value = book;
        Ok(())
    })?;
    Ok(())
}

/// Destination writes inherit the caller's token. Privileged callers stage
/// only under protected roots; exporting into user storage requires impersonation.
pub struct DataSnapshot {
    source: PathBuf,
    files: Vec<(PathBuf, zeroize::Zeroizing<Vec<u8>>)>,
}
impl DataSnapshot {
    pub fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        for (path, bytes) in &self.files {
            hash.update(path.as_os_str().as_encoded_bytes());
            hash.update(Sha256::digest(bytes.as_slice()));
        }
        hash.finalize().into()
    }
    pub fn capture(source: &Path) -> Result<Self> {
        let files = crate::profile_storage::snapshot(source)?;
        let mut captured = Vec::new();
        for (relative, expected) in &files {
            let path = source.join(relative);
            let is_book=relative==Path::new(BOOK_YAML) || relative==Path::new(LEGACY_BOOK);
            if relative==Path::new(LEGACY_BOOK) && files.contains_key(Path::new(BOOK_YAML)) {continue;}
            let bytes=if is_book {crate::device_trust::read_private(&path)?.to_vec()} else {fs::read(&path).with_context(||format!("读取服务配置快照失败：{}",path.display()))?};
            ensure!(
                <[u8; 32]>::from(Sha256::digest(&bytes)) == *expected,
                "Host profile changed during copy"
            );
            let (target,bytes)=if is_book {
                let format=if relative==Path::new(LEGACY_BOOK){config_file::Format::Json}else{config_file::Format::Yaml};
                let book=crate::device_book::Store::decode_at(&source.join("device-trust"),format,&bytes)?;
                (PathBuf::from(BOOK_YAML),config_file::encode(&book)?)
            } else if relative==Path::new(bootstrap::FILE) {
                let points=bootstrap::parse_yaml(std::str::from_utf8(&bytes)?)?;
                (relative.clone(),bootstrap::to_yaml(&points)?)
            } else {
                (relative.clone(),bytes)
            };
            captured.push((target,zeroize::Zeroizing::new(bytes)));
        }
        ensure!(
            crate::profile_storage::snapshot(source)? == files,
            "Host profile changed during copy; retry after the operation finishes"
        );
        Ok(Self {
            source: source.to_path_buf(),
            files: captured,
        })
    }
    pub fn publish(&self, destination: &Path) -> Result<()> {
        let marker = destination.join(".eclipse-snapshot.json");
        let previous: std::collections::BTreeMap<PathBuf, String> = match fs::read(&marker) {
            Ok(bytes) => {
                ensure!(
                    bytes.len() <= 2 * 1024 * 1024,
                    "Host snapshot inventory is too large"
                );
                serde_json::from_slice(&bytes)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e).with_context(|| format!("读取服务配置快照清单失败：{}", marker.display())),
        };
        for relative in previous.keys() {
            ensure!(
                !relative.as_os_str().is_empty()
                    && relative
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                "Invalid host snapshot inventory path"
            );
        }
        let mut published = std::collections::BTreeMap::new();
        for (relative, original) in &self.files {
            let mut bytes = zeroize::Zeroizing::new(original.to_vec());
            if relative == Path::new(BOOK_YAML) {
                let mut book: crate::device_book::Book = config_file::from_yaml(&bytes)?;
                book.sharing.validate()?;
                for service in &mut book.services {
                    for path in std::iter::once(&mut service.token_file)
                        .chain(service.certificate.iter_mut())
                    {
                        let suffix = path.strip_prefix(&self.source).map_err(|_| {
                            anyhow::anyhow!(
                                "服务凭据不在此配置内，请在原配置中重新保存连接服务后再迁移。"
                            )
                        })?;
                        ensure!(
                            self.files.iter().any(|(relative, _)| relative == suffix),
                            "服务凭据缺失，原配置已保留。"
                        );
                        if let Ok(inside_store) = suffix.strip_prefix("device-trust") {
                            // Persist store-relative paths: a raw directory copy
                            // must not keep references to its previous location.
                            *path = inside_store.to_path_buf();
                        } else {
                            // Historical hosts kept credentials beside the trust
                            // store. Materialize those inside it before persisting
                            // a relative reference; never use '..' escape paths.
                            let alias = PathBuf::from("host-credentials").join(hex::encode(
                                Sha256::digest(suffix.as_os_str().as_encoded_bytes()),
                            ));
                            let bytes = &self
                                .files
                                .iter()
                                .find(|(relative, _)| relative == suffix)
                                .expect("validated captured credential")
                                .1;
                            let relative = PathBuf::from("device-trust").join(&alias);
                            let target = destination.join(&relative);
                            crate::private_file::write_atomic(&target, bytes)
                                .with_context(|| format!("保存服务凭据文件失败：{}", target.display()))?;
                            published
                                .insert(relative, hex::encode(Sha256::digest(bytes.as_slice())));
                            *path = alias;
                        }
                    }
                }
                bytes = zeroize::Zeroizing::new(config_file::encode(&book)?);
            }
            let target = destination.join(relative);
            let changed = match fs::read(&target) {
                Ok(current) => current != bytes.as_slice(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                Err(error) => return Err(error).with_context(|| format!("读取已有服务配置文件失败：{}", target.display())),
            };
            if changed {
                crate::private_file::write_atomic(&target, &bytes)
                    .with_context(|| format!("写入服务配置快照失败：{}", target.display()))?;
            }
            published.insert(
                relative.clone(),
                hex::encode(Sha256::digest(bytes.as_slice())),
            );
        }
        // Deleted secrets (for example a cleared pairing password) must not reappear
        // when the application folder is copied to another computer.
        for (relative, expected) in previous
            .iter()
            .filter(|(relative, _)| !published.contains_key(*relative))
        {
            let target = destination.join(relative);
            match fs::read(&target) {
                Ok(bytes) => {
                    ensure!(
                        hex::encode(Sha256::digest(&bytes)) == *expected,
                        "Host backup was edited separately; its changed file was preserved"
                    );
                    fs::remove_file(&target).with_context(|| format!("移除已停用的服务配置文件失败：{}", target.display()))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("读取待移除的服务配置文件失败：{}", target.display())),
            }
        }
        crate::private_file::write_atomic(&marker, &serde_json::to_vec_pretty(&published)?)
            .with_context(|| format!("保存服务配置快照清单失败：{}", marker.display()))?;
        Ok(())
    }
}
pub fn copy_data(source: &Path, destination: &Path) -> Result<()> {
    DataSnapshot::capture(source)?.publish(destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relocated_yaml_keeps_store_owned_credentials_portable_across_another_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("old");
        let stage = dir.path().join("stage");
        let final_path = dir.path().join("final");
        let target_trust=stage.join("device-trust");
        fs::create_dir_all(&target_trust).unwrap();
        let store = crate::device_book::Store::open(source.join("device-trust")).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let address = format!("wss://signal.example:9443/v1/signal?account={}", "11".repeat(32));
        let token = store.store_account_credential(&id,&address,&"ab".repeat(32)).unwrap();
        let filename=token.file_name().unwrap().to_owned();
        store.save_service(crate::device_book::Service{id, name:"Fixture".into(),address:address.clone(),
            token_file:token.clone(),certificate:None,host_enabled:true,published_name:"11".repeat(32),insecure_skip_verify:false}).unwrap();
        fs::copy(source.join(BOOK_YAML),stage.join(BOOK_YAML)).unwrap();
        fs::copy(&token,target_trust.join(&filename)).unwrap();
        rebase_copied_connections(&source,&stage,&final_path).unwrap();
        let copied=dir.path().join("another-location");
        fs::rename(&stage,&copied).unwrap();
        let book=crate::device_book::Store::open(copied.join("device-trust")).unwrap().read().unwrap();
        assert_eq!(book.services[0].token_file,copied.join("device-trust").join(filename));
    }

    #[test]
    fn initial_host_profile_copies_the_enrolled_account_credential() {
        let root = tempfile::tempdir().unwrap();
        let config = crate::Config::in_profile(root.path());
        let client_trust = crate::device_trust::TrustStore::open(config.at("device-trust")).unwrap();
        let id = client_trust.card("Desktop").id();
        let enrollment = crate::internet::enrollment::Enrollment::new(
            "fixture@example.test".into(),
            format!("wss://signal.example/v1/signal?account={id}"),
            zeroize::Zeroizing::new("ab".repeat(32)), None,
        ).unwrap();
        let client = crate::internet::enrollment::import(&config.at("device-trust"), &enrollment, true).unwrap();
        prepare_host_book(&config, &config.at("server")).unwrap();
        let protected = crate::device_book::Store::open(config.at("server/device-trust")).unwrap().read().unwrap();
        let host = &protected.services[0];
        assert_eq!(host.published_name, id);
        assert_ne!(host.token_file, client.token_file);
        assert_eq!(std::fs::read(&host.token_file).unwrap(), std::fs::read(&client.token_file).unwrap());
        let identity = crate::device_trust::TrustStore::open(config.at("server/device-trust")).unwrap();
        assert_ne!(identity.card("Host").id(), id);
        crate::internet::self_hosted::Config {
            url: host.address.clone(), token_file: host.token_file.clone(),
            ca_file: host.certificate.clone(), insecure_skip_verify: host.insecure_skip_verify,
        }.validate_local().unwrap();
    }

    #[test]
    fn bootstrap_mirror_validates_source_and_copies_explicit_empty() {
        let dir=tempfile::tempdir().unwrap();
        let config=crate::Config::in_profile(dir.path());
        let user=config.at(bootstrap::FILE);
        let host=config.at("server");
        let protected=dir.path().join("protected");
        crate::private_file::write_atomic(&user,b"bootstrap: []\n").unwrap();
        prepare_source(&config).unwrap();
        copy_data(&host,&protected).unwrap();
        assert!(bootstrap::load_file(&protected.join(bootstrap::FILE)).unwrap().is_empty());
        let good=fs::read(host.join(bootstrap::FILE)).unwrap();
        crate::private_file::write_atomic(&user,b"bootstrap: [").unwrap();
        assert!(prepare_source(&config).is_err());
        assert_eq!(fs::read(host.join(bootstrap::FILE)).unwrap(),good);
        crate::private_file::write_atomic(&host.join(bootstrap::FILE),b"bootstrap: [").unwrap();
        assert!(DataSnapshot::capture(&host).is_err());
        assert!(bootstrap::load_file(&protected.join(bootstrap::FILE)).unwrap().is_empty());
    }
    #[test]
    fn moved_profile_keeps_runtime_and_survives_switching_profiles_and_package_updates() {
        let root=std::env::temp_dir().join(format!("eclipse-profile-binding-{}",uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let original=Binding::new(root.join("old/data"),"a".repeat(40),"b".repeat(64)).unwrap();
        let moved=original.relocated(root.join("new/data")).unwrap();
        assert_ne!(original.info.id,moved.info.id);
        assert_eq!(original.config(&root).data_dir,moved.config(&root).data_dir);
        let record=root.join("profiles").join(moved.storage_id()).join("profile-binding.json");
        crate::private_file::write_atomic(&record,&serde_json::to_vec(&moved).unwrap()).unwrap();
        let another=Binding::new(root.join("other/data"),"a".repeat(40),"b".repeat(64)).unwrap();
        crate::private_file::write_atomic(&root.join("profiles").join(another.storage_id()).join("profile-binding.json"),&serde_json::to_vec(&another).unwrap()).unwrap();
        let mut updated=Binding::new(moved.user_data.clone(),"c".repeat(40),"d".repeat(64)).unwrap();
        updated.restore_storage(&root).unwrap();
        assert_eq!(updated.config(&root).data_dir,moved.config(&root).data_dir);
        assert_eq!(updated.revision,"c".repeat(40));
        let mut retained_backup=Binding::new(original.user_data.clone(),"c".repeat(40),"d".repeat(64)).unwrap();
        retained_backup.restore_storage(&root).unwrap();
        assert_ne!(retained_backup.storage_id(),moved.storage_id(),"activating the retained old copy cannot take the moved runtime");
        let legacy:Binding=serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
        assert_eq!(legacy.storage_id(),original.info.id);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn host_profiles_separate_client_identity_and_preserve_copied_server_state() {
        let root =
            std::env::temp_dir().join(format!("eclipse-host-profiles-{}", uuid::Uuid::new_v4()));
        let first = crate::Config {
            data_dir: root.join("one/data"),
            state_dir: root.join("one/state"),
            signaling_host: String::new(),
        };
        let second = crate::Config {
            data_dir: root.join("two/data"),
            state_dir: root.join("two/state"),
            signaling_host: String::new(),
        };
        let client = crate::device_trust::TrustStore::open(first.at("device-trust")).unwrap();
        prepare_source(&first).unwrap();
        prepare_source(&second).unwrap();
        let host = crate::device_trust::TrustStore::open(first.at("server/device-trust")).unwrap();
        assert_ne!(client.card("Client").id(), host.card("Server").id());
        let a = Binding::new(first.data_dir.clone(), "a".repeat(40), "b".repeat(64)).unwrap();
        let b = Binding::new(second.data_dir.clone(), "a".repeat(40), "b".repeat(64)).unwrap();
        assert_ne!(a.info.id, b.info.id);
        assert_ne!(a.config(&root).data_dir, b.config(&root).data_dir);
        copy_data(&a.source(), &a.config(&root).data_dir).unwrap();
        let copied =
            crate::device_trust::TrustStore::open(a.config(&root).at("device-trust")).unwrap();
        assert_eq!(copied.card("Copied").id(), host.card("Server").id());
        let store = crate::device_book::Store::open(a.source().join("device-trust")).unwrap();
        let service_id = uuid::Uuid::new_v4().to_string();
        let address = format!("wss://signal.example:8443/v1/signal?account={}", "11".repeat(32));
        let credential = store
            .store_account_credential(&service_id, &address, &"ab".repeat(32))
            .unwrap();
        let mut service = crate::device_book::Service {
            insecure_skip_verify:false,
            id: service_id,
            name: "Fixture".into(),
            address: address.clone(),
            token_file: credential,
            certificate: None,
            host_enabled: true,
            published_name: "11".repeat(32),
        };
        store.save_service(service.clone()).unwrap();
        copy_data(&a.source(), &a.config(&root).data_dir).unwrap();
        let copied_book = crate::device_book::Store::open(a.config(&root).at("device-trust"))
            .unwrap()
            .read()
            .unwrap();
        assert!(copied_book.services[0]
            .token_file
            .starts_with(&a.config(&root).data_dir));
        let assert_movable = || {
            let destination = a.config(&root).data_dir;
            let moved = root.join("transported-server");
            fs::rename(&destination, &moved).unwrap();
            let moved_book = crate::device_book::Store::open(moved.join("device-trust"))
                .unwrap()
                .read()
                .unwrap();
            assert!(moved_book.services[0].token_file.starts_with(&moved));
            assert_eq!(
                fs::read(&moved_book.services[0].token_file).unwrap(),
                crate::internet::account_client::credential_record(&address, &"ab".repeat(32)).unwrap().as_slice()
            );
            fs::rename(&moved, &destination).unwrap();
        };
        assert_movable();
        let legacy_credential = a.source().join("service-credentials/legacy-token");
        crate::private_file::write_atomic(&legacy_credential, &crate::internet::account_client::credential_record(&address, &"ab".repeat(32)).unwrap()).unwrap();
        service.token_file = legacy_credential;
        store.save_service(service.clone()).unwrap();
        copy_data(&a.source(), &a.config(&root).data_dir).unwrap();
        assert_movable();
        service.token_file = root.join("outside-profile-secret");
        store.save_service(service.clone()).unwrap();
        assert!(
            copy_data(&a.source(), &a.config(&root).data_dir).is_err(),
            "a host must not inherit a privileged arbitrary credential pathname"
        );
        store
            .edit(|book| {
                book.services.clear();
                Ok(())
            })
            .unwrap();
        let secret = Path::new("device-trust/retired-secret");
        crate::private_file::write_atomic(&a.source().join(secret), b"temporary secret").unwrap();
        copy_data(&a.source(), &a.config(&root).data_dir).unwrap();
        assert!(a.config(&root).data_dir.join(secret).is_file());
        fs::remove_file(a.source().join(secret)).unwrap();
        copy_data(&a.source(), &a.config(&root).data_dir).unwrap();
        assert!(!a.config(&root).data_dir.join(secret).exists());
        fs::remove_file(first.at("server/device-trust/identity.pk8")).unwrap();
        assert!(prepare_source(&first).is_err());
        assert!(!first.at("server/device-trust/identity.pk8").exists());
        assert!(a.matches_build(&"a".repeat(40), &"b".repeat(64)));
        assert!(!a.matches_build(&"c".repeat(40), &"b".repeat(64)));
        fs::remove_dir_all(root).unwrap();
    }
}

//! Device identity and per-peer grants, shared by every rendezvous provider.
//! Private keys never leave this store. Grants are local, directional decisions.
use anyhow::{ensure, Context, Result};
use fs2::FileExt;
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
use zeroize::Zeroizing;

const MAX_FILE: u64 = 1024 * 1024;

pub(crate) fn read_private(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let location = || format!("{}：{}", uu_i18n::text("无法读取设备私有配置"), path.display());
    let meta = fs::symlink_metadata(path).with_context(location)?;
    ensure!(
        meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= MAX_FILE,
        "{}", uu_i18n::format!("设备配置必须是有界普通文件，原文件已保留"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "{}", uu_i18n::format!("设备私有配置权限必须为 600"));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    fs::File::open(path).with_context(location)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes).with_context(location)?;
    ensure!(bytes.len() <= MAX_FILE as usize, "{}", uu_i18n::format!("设备配置过大"));
    Ok(bytes)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicDevice {
    pub name: String,
    pub public_key: String,
}
impl PublicDevice {
    pub fn export_public_key(&self)->String {format!("eclipse-ed25519 {} {}",self.public_key,self.name)}
    pub fn from_public_key(text:&str,name:&str)->Result<Self> {
        ensure!(text.len()<=8192,"{}", uu_i18n::format!("公钥文本过长"));
        let mut parts=text.split_whitespace();
        let first=parts.next().context(uu_i18n::text("请输入控制端公钥"))?;
        let key=match first {
            "eclipse-ed25519"=>parts.next().context(uu_i18n::text("缺少公钥内容"))?.to_owned(),
            "ssh-ed25519"=>{
                use base64::Engine;
                let bytes=base64::engine::general_purpose::STANDARD.decode(parts.next().context(uu_i18n::text("缺少 SSH 公钥内容"))?)
                    .context(uu_i18n::text("SSH 公钥格式无效"))?;
                let mut remaining=bytes.as_slice();
                fn field<'a>(input:&mut &'a [u8])->Result<&'a [u8]> {
                    ensure!(input.len()>=4,"{}", uu_i18n::format!("SSH 公钥字段无效"));
                    let length=u32::from_be_bytes(input[..4].try_into().unwrap()) as usize;
                    *input=&input[4..];ensure!(length<=input.len(),"{}", uu_i18n::format!("SSH 公钥字段超出长度"));
                    let (value,rest)=input.split_at(length);*input=rest;Ok(value)
                }
                ensure!(field(&mut remaining)?==b"ssh-ed25519",uu_i18n::text("仅支持 Ed25519 公钥"));
                let key=field(&mut remaining)?;
                ensure!(key.len()==32 && remaining.is_empty(),"{}", uu_i18n::format!("SSH 公钥长度无效"));
                hex::encode(key)
            },
            raw if raw.len()==64=>raw.to_owned(),
            _=>anyhow::bail!("{}", uu_i18n::format!("请输入 Eclipse 或 SSH Ed25519 公钥")),
        };
        let comment=parts.collect::<Vec<_>>().join(" ");
        let value=Self {name:if name.trim().is_empty(){comment}else{name.trim().to_owned()},public_key:key.to_ascii_lowercase()};
        value.validate()?;
        Ok(value)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty()
                && self.name.chars().count() <= 64
                && !self.name.chars().any(char::is_control),
            "{}", uu_i18n::format!("设备名称无效"));
        ensure!(
            self.public_key.len() == 64
                && hex::decode(&self.public_key).is_ok_and(|k| k.len() == 32),
            "{}", uu_i18n::format!("设备公钥无效"));
        Ok(())
    }
    pub fn id(&self) -> String {
        // Validate before treating a card as an identity. A name is never an ID.
        hex::encode(Sha256::digest(
            hex::decode(&self.public_key).unwrap_or_default(),
        ))
    }
    pub fn verify(&self, data: &[u8], proof: &str) -> Result<()> {
        self.validate()?;
        let signature = hex::decode(proof).context(uu_i18n::text("设备身份凭据格式无效"))?;
        ensure!(signature.len() == 64, "{}", uu_i18n::format!("设备身份凭据长度无效"));
        signature::UnparsedPublicKey::new(&signature::ED25519, hex::decode(&self.public_key)?)
            .verify(data, &signature)
            .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("设备身份验证失败")))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    pub view: bool,
    pub control: bool,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub details: Option<PermissionDetails>,
}
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq,Serialize,Deserialize)]
#[serde(default,deny_unknown_fields)]
pub struct PermissionDetails {
    pub keyboard:bool,
    pub mouse:bool,
    pub gamepad:bool,
    pub clipboard:bool,
    pub manage_server:bool,
    pub file_transfer:bool,
    pub port_forward:bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputPermissions {
    pub keyboard: bool,
    pub mouse: bool,
    pub gamepad: bool,
}
impl InputPermissions {
    pub const NONE: Self = Self { keyboard: false, mouse: false, gamepad: false };
    pub const ALL: Self = Self { keyboard: true, mouse: true, gamepad: true };
    pub fn from_details(details: PermissionDetails) -> Self {
        Self { keyboard: details.keyboard, mouse: details.mouse, gamepad: details.gamepad }
    }
    pub fn from_mask(mask: u8) -> Self {
        Self { keyboard: mask & 1 != 0, mouse: mask & 2 != 0, gamepad: mask & 4 != 0 }
    }
    pub fn is_empty(self) -> bool { self.mask() == 0 }
    pub fn any(self) -> bool { !self.is_empty() }
    pub(crate) fn mask(self) -> u8 {
        u8::from(self.keyboard) | (u8::from(self.mouse) << 1) | (u8::from(self.gamepad) << 2)
    }
    pub fn intersection(self, other: Self) -> Self {
        Self { keyboard: self.keyboard && other.keyboard, mouse: self.mouse && other.mouse, gamepad: self.gamepad && other.gamepad }
    }
}
impl Permissions {
    pub const VIEW: Self = Self {
        view: true,
        control: false,
        details: None,
    };
    pub const CONTROL: Self = Self {
        view: true,
        control: true,
        details: None,
    };
    pub fn details(self)->PermissionDetails {
        self.details.unwrap_or(PermissionDetails {
            keyboard: self.control,
            mouse: self.control,
            gamepad: self.control,
            clipboard: self.control,
            manage_server: self.control,
            file_transfer: self.control,
            port_forward: self.control,
        })
    }
    pub fn input_permissions(self) -> InputPermissions {
        if !self.view || !self.control { return InputPermissions::NONE; }
        InputPermissions::from_details(self.details())
    }
    pub fn with_input_permissions(self, input: InputPermissions) -> Self {
        let mut details = self.details();
        details.keyboard = input.keyboard;
        details.mouse = input.mouse;
        details.gamepad = input.gamepad;
        self.with_details(details)
    }
    pub fn with_details(mut self,details:PermissionDetails)->Self {
        self.control=details.keyboard||details.mouse||details.gamepad;
        self.details=Some(details);
        self
    }
    pub(crate) fn input_mask(self)->u8 {
        self.input_permissions().mask()
    }
    pub fn validate(self) -> Result<()> {
        if let Some(d)=self.details {
            ensure!(self.control==(d.keyboard||d.mouse||d.gamepad),"{}", uu_i18n::format!("输入权限与控制状态不一致"));
        }
        ensure!(
            self.view && (!self.control || self.view),
            "{}", uu_i18n::format!("设备授权必须允许观看"));
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub device: PublicDevice,
    pub inbound: Option<Permissions>,
    #[serde(default)]
    pub revoked: bool,
    // Existing v2 files contain this field even when it is empty. Discard
    // it on read. There is no credential-based authorization path.
    #[serde(default, rename = "legacy_ids", skip_serializing)]
    _discarded: Option<serde::de::IgnoredAny>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    version: u32,
    peers: Vec<Peer>,
}
impl Default for Book {
    fn default() -> Self {
        Self {
            version: 2,
            peers: Vec::new(),
        }
    }
}
impl Book {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 2 && self.peers.len() <= 256,
            "{}", uu_i18n::format!("设备授权配置无效，原文件已保留"));
        let mut ids = std::collections::HashSet::new();
        for peer in &self.peers {
            peer.device.validate()?;
            ensure!(
                ids.insert(peer.device.id()),
                "{}", uu_i18n::format!("设备授权记录重复"));
            if let Some(grant) = peer.inbound {
                grant.validate()?;
            }
            ensure!(
                !peer.revoked || peer.inbound.is_none(),
                "{}", uu_i18n::format!("撤销的设备仍有访问权限"));
        }
        Ok(())
    }
}

pub(crate) struct FileLock(fs::File);
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// Clone shares the immutable identity; each update reloads under an OS lock,
/// so independent stream windows cannot overwrite another window's grants.
#[derive(Clone)]
pub struct TrustStore {
    directory: PathBuf,
    identity: Arc<Ed25519KeyPair>,
}
impl TrustStore {
    pub(crate) fn directory(&self)->&Path {&self.directory}
    pub fn open(directory: impl Into<PathBuf>) -> Result<Self> {
        let directory = directory.into();
        fs::create_dir_all(&directory).with_context(|| format!("创建设备信任目录失败：{}", directory.display()))?;
        let _lock = Self::lock_at(&directory)?;
        let path = directory.join("identity.pk8");
        if !path.try_exists().with_context(|| format!("检查设备身份文件失败：{}", path.display()))? {
            let generated = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("无法生成设备身份")))?;
            crate::private_file::write_atomic(&path, generated.as_ref())
                .with_context(|| format!("保存设备身份失败：{}", path.display()))?;
        }
        let bytes = read_private(&path)?;
        let identity = Ed25519KeyPair::from_pkcs8(&bytes)
            .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("设备私钥损坏，原文件已保留；不会自动更换身份")))?;
        let value = Self {
            directory: directory.clone(),
            identity: Arc::new(identity),
        };
        value.load()?.validate()?;
        Ok(value)
    }
    pub(crate) fn lock_at(directory: &Path) -> Result<FileLock> {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let path = directory.join("store.lock");
        let file = options.open(&path).with_context(|| format!("打开设备配置锁失败：{}", path.display()))?;
        FileExt::lock_exclusive(&file).with_context(|| format!("取得设备配置锁失败：{}", path.display()))?;
        Ok(FileLock(file))
    }
    fn load(&self) -> Result<Book> {
        let path = self.directory.join("peers.json");
        if !path.try_exists().with_context(|| format!("检查设备授权文件失败：{}", path.display()))? {
            return Ok(Book::default());
        }
        let mut book: Book = serde_json::from_slice(&read_private(&path)?)
            .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("设备授权配置损坏，原文件已保留")))?;
        book.validate()?;
        // Legacy v2 files may still contain `revoked: true` tombstones.
        // Revocation returns a device to unpaired stranger state; drop them
        // on load so they neither linger nor require manual cleanup.
        book.peers.retain(|peer| !peer.revoked);
        Ok(book)
    }
    fn update(&self, change: impl FnOnce(&mut Book) -> Result<()>) -> Result<()> {
        let _lock = Self::lock_at(&self.directory)?;
        let mut book = self.load()?;
        change(&mut book)?;
        book.validate()?;
        let bytes = Zeroizing::new(serde_json::to_vec_pretty(&book)?);
        crate::private_file::write_atomic(&self.directory.join("peers.json"), &bytes)?;
        Ok(())
    }
    pub fn card(&self, name: &str) -> PublicDevice {
        PublicDevice {
            name: name.into(),
            public_key: hex::encode(self.identity.public_key().as_ref()),
        }
    }
    pub fn sign(&self, data: &[u8]) -> String {
        hex::encode(self.identity.sign(data).as_ref())
    }
    pub fn peers(&self) -> Result<Vec<Peer>> {
        Ok(self.load()?.peers)
    }
    pub fn peer(&self, id: &str) -> Result<Option<Peer>> {
        Ok(self.load()?.peers.into_iter().find(|p| p.device.id() == id))
    }
    pub fn remember(&self, device: PublicDevice) -> Result<()> {
        device.validate()?;
        self.update(|b| {
            if let Some(peer) = b.peers.iter_mut().find(|p| p.device.id() == device.id()) {
                peer.device = device;
            } else {
                b.peers.push(Peer {
                    device,
                    inbound: None,
                    revoked: false,
                    _discarded: None,
                });
            }
            Ok(())
        })
    }
    pub fn authorize(&self, device: PublicDevice, permissions: Permissions) -> Result<()> {
        device.validate()?;
        permissions.validate()?;
        self.update(|book| {
            let id = device.id();
            let grant = Peer { device, inbound: Some(permissions), revoked: false, _discarded: None };
            if let Some(entry) = book.peers.iter_mut().find(|p| p.device.id() == id) {
                *entry = grant;
            } else {
                book.peers.push(grant);
            }
            Ok(())
        })
    }
    pub fn revoke(&self, id: &str) -> Result<()> {
        self.update(|b| {
            let before = b.peers.len();
            b.peers.retain(|p| p.device.id() != id);
            ensure!(b.peers.len() < before, "{}", uu_i18n::text("未找到设备授权"));
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opening_an_unusable_store_identifies_the_exact_lock_file() {
        let root = std::env::temp_dir().join(format!("eclipse-store-error-{}", uuid::Uuid::new_v4()));
        let path = root.join("store.lock");
        fs::create_dir_all(&path).unwrap();
        let error = TrustStore::open(&root).err().expect("a directory cannot be opened as the store lock");
        assert!(format!("{error:#}").contains(path.to_str().unwrap()));
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        assert!(!root.join("identity.pk8").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn public_key_import_checks_ssh_binary_fields_and_does_not_accept_private_keys() {
        use base64::Engine;
        let key=[19;32];let native=PublicDevice{name:"Generated".into(),public_key:hex::encode(key)};
        assert_eq!(PublicDevice::from_public_key(&native.export_public_key(),"Imported").unwrap().public_key,native.public_key);
        assert_eq!(PublicDevice::from_public_key(&native.export_public_key(),"").unwrap().name,native.name);
        let mut blob=Vec::new();blob.extend(11u32.to_be_bytes());blob.extend(b"ssh-ed25519");blob.extend(32u32.to_be_bytes());blob.extend(key);
        let ssh=format!("ssh-ed25519 {} generated fixture",base64::engine::general_purpose::STANDARD.encode(&blob));
        assert_eq!(PublicDevice::from_public_key(&ssh,"Imported").unwrap().public_key,native.public_key);
        assert_eq!(PublicDevice::from_public_key(&ssh,"").unwrap().name,"generated fixture");
        assert_eq!(PublicDevice::from_public_key(&ssh,"Custom name").unwrap().name,"Custom name");
        assert!(PublicDevice::from_public_key(&native.public_key,"").is_err());
        blob.push(1);
        assert!(PublicDevice::from_public_key(&format!("ssh-ed25519 {}",base64::engine::general_purpose::STANDARD.encode(&blob)),"Imported").is_err());
        assert!(PublicDevice::from_public_key("-----BEGIN OPENSSH PRIVATE KEY-----","Imported").is_err());
        assert!(PublicDevice::from_public_key("ssh-rsa fixture","Imported").is_err());
    }
    #[test]
    fn default_control_grants_management_without_changing_signed_wire_format() {
        for permission in [Permissions::VIEW,Permissions::CONTROL] {
            let wire=serde_json::to_string(&permission).unwrap();
            assert!(!wire.contains("details"));
            let restored:Permissions=serde_json::from_str(&wire).unwrap();
            assert_eq!(permission,restored);
            assert_eq!(restored.details().manage_server,permission.control);
        }
        let disabled=Permissions::CONTROL.with_details(PermissionDetails {
            manage_server:false,
            ..Permissions::CONTROL.details()
        });
        let restored:Permissions=serde_json::from_slice(&serde_json::to_vec(&disabled).unwrap()).unwrap();
        assert!(restored.control);
        assert!(!restored.details().manage_server);
        let permission=Permissions::VIEW.with_details(PermissionDetails{keyboard:true,gamepad:true,..Default::default()});
        permission.validate().unwrap();
        assert_eq!(permission.input_mask(),5);
        assert_eq!(serde_json::from_slice::<Permissions>(&serde_json::to_vec(&permission).unwrap()).unwrap(),permission);
        let keyboard=InputPermissions{keyboard:true,mouse:false,gamepad:false};
        let capped=Permissions::CONTROL.with_input_permissions(keyboard);
        assert_eq!(capped.input_permissions(),keyboard);
        assert_eq!(keyboard.intersection(InputPermissions::ALL),keyboard);
        assert_eq!(capped.with_input_permissions(InputPermissions::ALL).input_permissions(),InputPermissions::ALL,"the session value is stored separately and must be rechecked against the current device grant at runtime");
    }
    #[test]
    fn persistent_identity_and_independent_grants_survive_concurrent_windows_and_revocation() {
        let root = std::env::temp_dir().join(format!("eclipse-trust-{}", uuid::Uuid::new_v4()));
        let host = TrustStore::open(root.join("host")).unwrap();
        let a = TrustStore::open(root.join("a")).unwrap();
        let c = TrustStore::open(root.join("c")).unwrap();
        let public = host.card("Host");
        assert_eq!(
            public,
            TrustStore::open(root.join("host")).unwrap().card("Host")
        );
        let a_card = a.card("A");
        let c_card = c.card("C");
        let copy = TrustStore::open(root.join("host")).unwrap();
        let ac = a_card.clone();
        let cc = c_card.clone();
        std::thread::scope(|s| {
            s.spawn(|| {
                host.authorize(ac, Permissions::CONTROL)
                    .unwrap()
            });
            s.spawn(|| copy.authorize(cc, Permissions::VIEW).unwrap());
        });
        assert_eq!(host.peers().unwrap().len(), 2);
        let proof = a.sign(b"new session");
        a_card.verify(b"new session", &proof).unwrap();
        assert!(a_card.verify(b"another session", &proof).is_err());
        assert!(c_card.verify(b"new session", &proof).is_err());
        host.revoke(&a_card.id()).unwrap();
        assert!(host.peer(&a_card.id()).unwrap().is_none());
        assert_eq!(host.peers().unwrap().len(), 1);
        assert_eq!(
            host.peer(&c_card.id()).unwrap().unwrap().inbound,
            Some(Permissions::VIEW)
        );
        host.remember(a_card.clone()).unwrap();
        let record = host.peer(&a_card.id()).unwrap().unwrap();
        assert!(!record.revoked && record.inbound.is_none());
        assert!(!std::fs::read_to_string(host.directory().join("peers.json")).unwrap().contains("legacy_ids"));
        assert!(
            a.peer(&public.id()).unwrap().is_none(),
            "inbound grant is not reverse authorization"
        );
        // Legacy revoked tombstones on disk are treated as unpaired strangers
        // and cleaned up on the next update, while corrupt revoked+inbound
        // entries are still rejected.
        let legacy = serde_json::json!({
            "version": 2,
            "peers": [
                { "device": a_card, "inbound": null, "revoked": true },
                { "device": c_card, "inbound": Permissions::VIEW, "revoked": false }
            ]
        });
        fs::write(
            host.directory().join("peers.json"),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();
        assert!(host.peer(&a_card.id()).unwrap().is_none());
        assert_eq!(host.peers().unwrap().len(), 1);
        host.authorize(c_card.clone(), Permissions::CONTROL).unwrap();
        assert!(!fs::read_to_string(host.directory().join("peers.json")).unwrap().contains(&a_card.public_key));
        let corrupt = serde_json::json!({
            "version": 2,
            "peers": [{ "device": a_card, "inbound": Permissions::VIEW, "revoked": true }]
        });
        fs::write(
            host.directory().join("peers.json"),
            serde_json::to_vec_pretty(&corrupt).unwrap(),
        )
        .unwrap();
        assert!(host.peers().is_err());
        let identity = fs::read(root.join("host/identity.pk8")).unwrap();
        fs::write(root.join("host/identity.pk8"), b"corrupt").unwrap();
        assert!(TrustStore::open(root.join("host")).is_err());
        assert_eq!(
            fs::read(root.join("host/identity.pk8")).unwrap(),
            b"corrupt"
        );
        assert!(!identity.is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}

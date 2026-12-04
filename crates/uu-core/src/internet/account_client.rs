//! Account control on the private WSS service. The device keeps its root secret
//! locally. Only a separately derived bearer is disclosed to the VPS.
use super::{
    accounts::{Action, View},
    enrollment::Enrollment,
    self_hosted::{self, Config as Endpoint, Socket},
    server::account::{enrollment_proof_message, ControlEvent, ControlRequest},
};
use crate::{
    device_book::{Service, Store},
    device_trust::TrustStore,
    Config,
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use zeroize::Zeroizing;

pub fn device_id(address: &str) -> Option<String> {
    let url = url::Url::parse(address).ok()?;
    let id = url.query()?.strip_prefix("account=")?;
    (url.scheme() == "wss" && url.host_str().is_some() && url.port() != Some(0)
        && url.username().is_empty() && url.password().is_none() && url.fragment().is_none()
        && url.path() == "/v1/signal" && valid_device(id)).then(|| id.to_owned())
}

pub(crate) fn valid_device(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn endpoint(address: &str, path: &str) -> Result<url::Url> {
    let mut url = url::Url::parse(&super::enrollment::normalize_url(address)?)?;
    ensure!(
        matches!(url.path(), "/" | "/v1/account" | "/v1/signal")
            && (url.query().is_none() || device_id(url.as_str()).is_some()),
        "请填写 TURN 账号服务器地址"
    );
    url.set_path(path);
    url.set_query(None);
    Ok(url)
}

/// The credential-vault namespace must follow exactly the same address and
/// account normalization as authentication itself.
pub fn login_identity(address: &str, email: &str) -> Result<(String, String)> {
    Ok((
        endpoint(address, "/v1/account")?.origin().ascii_serialization(),
        super::accounts::normalize_email(email)?,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    pub card: crate::device_trust::PublicDevice,
    pub key: String,
    pub signature: String,
}
fn delegate_message(
    origin: &str,
    card: &crate::device_trust::PublicDevice,
    bearer: &str,
    key: &str,
) -> Vec<u8> {
    format!(
        "eclipse-account-signer-v1\n{origin}\n{}\n{bearer}\n{key}",
        card.id()
    )
    .into_bytes()
}
impl Delegation {
    pub(super) fn verify(&self, origin: &str, id: &str, bearer: &str) -> Result<()> {
        ensure!(
            self.card.id() == id && valid_device(&self.key),
            "invalid account signing delegation"
        );
        self.card.verify(
            &delegate_message(origin, &self.card, bearer, &self.key),
            &self.signature,
        )
    }
}
fn delegated_key(root: &[u8]) -> Result<ring::signature::Ed25519KeyPair> {
    let seed = mac(root, b"eclipse-account-delegate-ed25519-v1\0", b"")?;
    ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| anyhow::anyhow!("invalid delegated key"))
}
pub(super) fn registration_card(endpoint: &Endpoint) -> Result<crate::device_trust::PublicDevice> {
    let record = local_record(endpoint)?;
    match record.delegation {
        Some(cert) => {
            let origin = url::Url::parse(&endpoint.url)?
                .origin()
                .ascii_serialization();
            cert.verify(
                &origin,
                &device_id(&endpoint.url).context("invalid account device")?,
                &wire_token(endpoint)?,
            )?;
            Ok(cert.card)
        }
        None => Ok(self_hosted::identity(endpoint)?.card("Eclipse")),
    }
}
pub(super) fn sign_signal(
    endpoint: &Endpoint,
    nonce: &str,
    origin: &str,
    token: &str,
) -> Result<(
    crate::device_trust::PublicDevice,
    Option<Delegation>,
    String,
)> {
    use ring::signature::KeyPair;
    let id = device_id(&endpoint.url).context("invalid account device")?;
    let message = uu_proto::auth::signal_proof(nonce, origin, &id, token);
    let local = local_record(endpoint)?;
    if let Some(cert) = local.delegation {
        cert.verify(origin, &id, token)?;
        let root = Zeroizing::new(hex::decode(local.root.as_str())?);
        let key = delegated_key(&root)?;
        ensure!(
            hex::encode(key.public_key().as_ref()) == cert.key,
            "invalid delegated signer"
        );
        let proof = hex::encode(key.sign(&message).as_ref());
        return Ok((cert.card.clone(), Some(cert), proof));
    }
    let identity = self_hosted::identity(endpoint)?;
    Ok((identity.card("Eclipse"), None, identity.sign(&message)))
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delegation: Option<Delegation>,
    endpoint: String,
    root: Zeroizing<String>,
}
pub(crate) fn credential_record(address: &str, root: &str) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        device_id(address).is_some()
            && root.len() == 64
            && root.bytes().all(|b| b.is_ascii_hexdigit()),
        "无效的账号设备凭据"
    );
    credential_with_delegation(address, root, None)
}
pub(super) fn credential_with_delegation(
    address: &str,
    root: &str,
    delegation: Option<Delegation>,
) -> Result<Zeroizing<Vec<u8>>> {
    Ok(Zeroizing::new(serde_json::to_vec(&LocalCredential {
        delegation,
        endpoint: address.into(),
        root: root.to_owned().into(),
    })?))
}


fn local_record(config:&Endpoint)->Result<LocalCredential>{
    ensure!(device_id(&config.url).is_some(), "请填写 TURN 账号服务器地址");
    let bytes = crate::device_trust::read_private(&config.token_file)?;
    let local: LocalCredential = serde_json::from_slice(&bytes).context("账号凭据文件无效")?;
    ensure!(
        local.endpoint == config.url && local.root.len() == 64,
        "设备凭据与账号服务器不匹配"
    );
    Ok(local)
}
pub(super) fn local_root(config:&Endpoint)->Result<Zeroizing<Vec<u8>>>{
    Ok(Zeroizing::new(hex::decode(local_record(config)?.root.as_str())?))
}

fn mac(root: &[u8], domain: &[u8], value: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let mut h = Hmac::<Sha256>::new_from_slice(root)?;
    h.update(domain);
    h.update(value);
    Ok(Zeroizing::new(h.finalize().into_bytes().to_vec()))
}

fn bearer(root: &[u8]) -> Result<Zeroizing<String>> {
    Ok(Zeroizing::new(uu_proto::auth::bearer(root)?))
}

pub(super) fn wire_token(config: &Endpoint) -> Result<Zeroizing<String>> {
    bearer(&local_root(config)?)
}

async fn response(ws: &mut Socket) -> Result<ControlEvent> {
    timeout(Duration::from_secs(20), async {
        while let Some(frame) = ws.next().await {
            match frame? {
                Message::Text(text) => {
                    let event = serde_json::from_str(&text).context("账号服务器响应无效")?;
                    if let ControlEvent::Error { code } = event {
                        return Err(AccountDenial(code).into());
                    }
                    return Ok(event);
                }
                Message::Ping(data) => ws.send(Message::Pong(data)).await?,
                Message::Pong(_) => {}
                _ => break,
            }
        }
        bail!("账号服务连接已结束")
    })
    .await
    .context("账号服务器响应超时")?
}

#[derive(Debug)]
pub struct AccountDenial(String);

impl AccountDenial {
    pub fn code(&self) -> &str { &self.0 }
}

impl std::fmt::Display for AccountDenial {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self.code() {
            "account_credentials_invalid" => "账号验证失败。请核对服务器地址、邮箱和密码，并确认账号已启用。",
            "account_password_length" => super::accounts::PASSWORD_LENGTH_HELP,
            "account_already_exists" => "这个邮箱已在当前服务器注册。",
            "account_enrollment_not_allowed" => "账号已验证，但管理员未允许此账号登记设备。",
            "device_enrolled_to_other_account" => "账号已验证。这台设备已登记在当前服务器的另一个账号下。可以选择「登录管理网络」验证新账号，原设备仍保留现有归属。",
            "device_enrollment_inactive" => "账号已验证。此设备的登记已撤销或待授权，请联系网络管理员。",
            "administrator_required" => "此操作仅服务器管理员可用。",
            "device_ownership_changed" => "设备已不在该账号的已撤销列表中。请刷新后重试。",
            "device_transfer_target_unavailable" => "请选择另一个已启用且允许设备入网的账号。",
            "device_transfer_zone_unavailable" => "目标账号没有这个区域。请刷新后重试。",
            _ => return write!(fmt, "{}", uu_i18n::format!("账号服务器拒绝请求：{}", self.code())),
        };
        fmt.write_str(uu_i18n::text(text))
    }
}
impl std::error::Error for AccountDenial {}

async fn open(
    address: &str,
    ca: Option<&Path>,
    token: Option<&str>,
    verify_certificate: bool,
) -> Result<(Socket, String)> {
    let url = endpoint(address, "/v1/account")?;
    let mut ws =
        self_hosted::connect_with_verification(url.as_str(), ca, token, verify_certificate).await?;
    match response(&mut ws).await? {
        ControlEvent::Challenge { nonce } if nonce.len() <= 128 && nonce.len() >= 32 => {
            Ok((ws, nonce))
        }
        _ => bail!("服务器不支持设备账号协议"),
    }
}

async fn request(mut ws: Socket, body: ControlRequest) -> Result<ControlEvent> {
    ws.send(Message::Text(serde_json::to_string(&body)?.into()))
        .await?;
    let reply = response(&mut ws).await;
    let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
    reply
}

pub async fn manage(
    address: &str,
    ca: Option<&Path>,
    email: &str,
    password: &str,
    action: Action,
) -> Result<View> {
    manage_with_verification(address, ca, email, password, action, true).await
}

pub async fn manage_with_verification(
    address: &str,
    ca: Option<&Path>,
    email: &str,
    password: &str,
    action: Action,
    verify_certificate: bool,
) -> Result<View> {
    if let Action::CreateAccount { password, .. } | Action::SetPassword { password, .. } = &action {
        ensure!(super::accounts::valid_new_password(password), "{}",
            uu_i18n::text(super::accounts::PASSWORD_LENGTH_HELP));
    }
    let (socket, _) = open(address, ca, None, verify_certificate).await?;
    match request(
        socket,
        ControlRequest::Manage {
            email: email.into(),
            password: password.into(),
            action,
        },
    )
    .await?
    {
        ControlEvent::Managed { view } => Ok(view),
        _ => bail!("账号管理响应无效"),
    }
}

pub async fn enroll(
    config: &Config,
    address: &str,
    ca: Option<&Path>,
    email: &str,
    password: &str,
) -> Result<Enrollment> {
    enroll_with_verification(config, address, ca, email, password, true).await
}

pub async fn enroll_with_verification(
    config: &Config,
    address: &str,
    ca: Option<&Path>,
    email: &str,
    password: &str,
    verify_certificate: bool,
) -> Result<Enrollment> {
    register(
        config,
        address,
        ca,
        email,
        Some(password),
        verify_certificate,
    )
    .await
}

pub async fn claim(
    config: &Config,
    address: &str,
    ca: Option<&Path>,
    email: &str,
) -> Result<Enrollment> {
    claim_with_verification(config, address, ca, email, true).await
}

pub async fn claim_with_verification(
    config: &Config,
    address: &str,
    ca: Option<&Path>,
    email: &str,
    verify_certificate: bool,
) -> Result<Enrollment> {
    register(config, address, ca, email, None, verify_certificate).await
}

async fn register(
    config: &Config,
    address: &str,
    ca: Option<&Path>,
    email: &str,
    password: Option<&str>,
    verify_certificate: bool,
) -> Result<Enrollment> {
    let pem = ca
        .filter(|_| verify_certificate)
        .map(|path| {
            ensure!(path.metadata()?.len() <= 64 * 1024, "连接服务证书过大");
            Ok::<_, anyhow::Error>(std::fs::read_to_string(path)?)
        })
        .transpose()?;
    let dir = config.at("device-trust");
    let store = TrustStore::open(&dir)?;
    let card = store.card(&Store::open(&dir)?.read()?.sharing.name);
    let id = card.id();
    let (socket, nonce) = open(address, ca, None, verify_certificate).await?;
    let mut secret = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng.fill_bytes(&mut *secret);
    let wire = bearer(secret.as_ref())?;
    let proof = store.sign(&enrollment_proof_message(&nonce, email, &card, &wire));
    let email = email.trim().to_string();
    use ring::signature::KeyPair;
    let origin=endpoint(address,"/v1/signal")?.origin().ascii_serialization();
    let key=hex::encode(delegated_key(secret.as_ref())?.public_key().as_ref());
    let delegation=Delegation{card:card.clone(),signature:store.sign(&delegate_message(&origin,&card,&wire,&key)),key};
    let req = match password {
        Some(pw) => ControlRequest::Enroll {
            email: email.clone(),
            password: pw.into(),
            card,
            proof,
            bearer: wire.to_string(),
        },
        None => ControlRequest::Claim {
            email: email.clone(),
            card,
            proof,
            bearer: wire.to_string(),
        },
    };
    match request(socket, req).await? {
        ControlEvent::Enrolled { token } if token == *wire => {}
        _ => bail!("账号设备凭据登记失败"),
    }
    let mut url = endpoint(address, "/v1/signal")?;
    url.set_query(Some(&format!("account={id}")));
    Ok(Enrollment {
        delegation:Some(delegation),        insecure_skip_verify: !verify_certificate,
        name: email.chars().take(64).collect(),
        url: url.into(),
        token: Zeroizing::new(hex::encode(secret.as_ref())),
        ca: pem,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistanceLifetime {
    Once,
    Timed { seconds: u32 },
}

impl AssistanceLifetime {
    pub const DEFAULT: Self = Self::Timed { seconds: 15 * 60 };
}

pub struct Assistance {
    pub device: String,
    pub short_device: Option<String>,
    pub password: Option<String>,
    pub busy: bool,
    pub lifetime: Option<AssistanceLifetime>,
    pub remaining_seconds: Option<u32>,
}

fn assistance_material(root: &[u8], code: &str) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(valid_code(code), "远程协助口令格式无效");
    mac(root, b"eclipse-account-assistance-v1\0", code.as_bytes())
}

pub(super) fn derive_assistance(root: &[u8], code: &str) -> Result<Zeroizing<Vec<u8>>> {
    let mut key = assistance_material(root, code)?;
    if super::assistance_code::is_compact_code(code) {
        return Ok(super::assistance_code::key(&key[..super::assistance_code::SEED_BYTES]));
    }
    key.truncate(16);
    Ok(key)
}

fn format_assistance(root: &[u8], code: &str) -> Result<String> {
    if super::assistance_code::is_compact_code(code) {
        let material = assistance_material(root, code)?;
        return Ok(super::assistance_code::format(code, &material[..super::assistance_code::SEED_BYTES]));
    }
    let key = derive_assistance(root, code)?;
    Ok(format!("{code}.{}", URL_SAFE_NO_PAD.encode(key.as_slice())))
}
pub(super) fn browser_link_key(root: &[u8], id: uuid::Uuid) -> Result<Zeroizing<Vec<u8>>> {
    let mut key = mac(root, b"eclipse-browser-readonly-link-v1\0", id.as_bytes())?;
    key.truncate(16);
    Ok(key)
}

pub struct BrowserLink {
    pub url: Zeroizing<String>,
    pub id: uuid::Uuid,
    pub expires_unix: u64,
}
pub use super::browser_grants::{BrowserShareBitrate, BrowserShareProfile, MAX_BROWSER_SHARE_SECONDS};
fn service_endpoint(service: &Service) -> Endpoint {
    Endpoint {
        url: service.address.clone(),
        ca_file: service.certificate.clone(),
        insecure_skip_verify: service.insecure_skip_verify,
        token_file: service.token_file.clone(),
    }
}
pub async fn create_browser_link(
    service: &Service,
    web_url: &str,
    lifetime_seconds: u32,
) -> Result<BrowserLink> {
    create_link(service, web_url, lifetime_seconds, None).await
}

pub async fn create_browser_share(
    service: &Service,
    web_url: &str,
    lifetime_seconds: u32,
    profile: BrowserShareProfile,
) -> Result<BrowserLink> {
    profile.validate()?;
    create_link(service, web_url, lifetime_seconds, Some(profile)).await
}

async fn create_link(
    service: &Service,
    web_url: &str,
    lifetime_seconds: u32,
    profile: Option<BrowserShareProfile>,
) -> Result<BrowserLink> {
    use super::server::{Event, Request};
    let endpoint = service_endpoint(service);
    let identity = self_hosted::identity(&endpoint)?;
    let id = identity.card("Eclipse").id();
    let mut page = url::Url::parse(web_url)?;
    ensure!(
        page.scheme() == "https"
            && page.host().is_some()
            && page.username().is_empty()
            && page.password().is_none()
            && page.fragment().is_none()
            && page.query().is_none(),
        "expected an HTTPS viewer page URL"
    );
    let scoped = profile.is_some();
    let limit = if scoped { MAX_BROWSER_SHARE_SECONDS } else { 900 };
    ensure!((1..=limit).contains(&lifetime_seconds), "invalid invitation lifetime");
    let web_origin = page.origin().ascii_serialization();
    let root = local_root(&endpoint)?;
    let mut ws = self_hosted::authenticated(&endpoint).await?;
    let origin = url::Url::parse(&endpoint.url)?
        .origin()
        .ascii_serialization();
    self_hosted::send_request(
        &mut ws,
        &Request::CreateLink {
            version: if scoped { 2 } else { 1 },
            lifetime_seconds,
            web_origin: web_origin.clone(),
            profile: profile.clone(),
        },
    )
    .await?;
    let Event::HostApproval {
        message,
        media_host,
    } = self_hosted::receive(&mut ws).await?
    else {
        bail!("浏览器入口未获准或主机离线")
    };
    let bytes = URL_SAFE_NO_PAD.decode(message)?;
    let fields: serde_json::Value = serde_json::from_slice(&bytes)?;
    let f = fields.as_array().context("invalid host approval")?;
    let (domain, scope, length) = if scoped {
        ("eclipse-browser-issue-v2", "screen", 12)
    } else {
        ("eclipse-browser-issue-v1", "view", 10)
    };
    ensure!(
        f.len() == length && f[0] == domain
            && f[1] == origin
            && f[4] == id
            && f[5] == "first_browser"
            && f[6] == scope
            && f[7].as_u64() == Some(u64::from(lifetime_seconds) * 1_000_000_000)
            && f[8].as_str().is_some_and(valid_device)
            && [2, 3].iter().all(|&i: &usize| f[i]
                .as_str()
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())),
        "invalid host approval scope"
    );
    if let Some(profile) = &profile {
        ensure!(f[10] == serde_json::to_value(profile)? && f[11] == web_origin,
            "server changed the requested browser share");
    }
    let uuid = |i: usize| {
        uuid::Uuid::parse_str(f[i].as_str().context("invalid host approval")?)
            .map_err(anyhow::Error::from)
    };
    let instance = uuid(3)?;
    let issued = uuid(9)?;
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + u64::from(lifetime_seconds);
    ensure!(valid_device(&media_host), "invalid media host identity");
    let sig = identity.sign(&super::server::browser::permit_message(
        &origin,
        &id,
        &media_host,
        instance,
        issued,
        expires,
        profile.as_ref(),
    )?);
    let permit = super::server::browser::HostPermit {
        grant: issued,
        expires,
        signature: sig,
        media_host: media_host.clone(),
        profile,
    };
    self_hosted::send_request(
        &mut ws,
        &Request::ApproveLink {
            signature: identity.sign(&bytes),
            permit,
        },
    )
    .await?;
    let Event::LinkCreated {
        id: grant,
        target,
        secret,
    } = self_hosted::receive(&mut ws).await?
    else {
        bail!("浏览器链接未能创建")
    };
    ensure!(
        grant == issued && target == id && valid_device(&secret),
        "invalid issued browser link"
    );
    let key = browser_link_key(&root, grant)?;
    let mut fragment = url::form_urlencoded::Serializer::new(String::new());
    fragment
        .append_pair("server", &origin)
        .append_pair("target", &id)
        .append_pair("host", &media_host)
        .append_pair("id", &grant.to_string())
        .append_pair("secret", &secret)
        .append_pair("key", &URL_SAFE_NO_PAD.encode(key.as_slice()));
    if scoped {
        fragment.append_pair("v", "2").append_pair("expires", &expires.to_string());
    }
    page.set_fragment(Some(&fragment.finish()));
    Ok(BrowserLink {
        url: Zeroizing::new(page.into()),
        id: grant,
        expires_unix: expires,
    })
}
pub async fn revoke_browser_link(service: &Service, id: Option<uuid::Uuid>) -> Result<()> {
    use super::server::{Event, Request};
    let mut ws = self_hosted::authenticated(&service_endpoint(service)).await?;
    self_hosted::send_request(&mut ws, &Request::RevokeLink { id }).await?;
    ensure!(
        matches!(self_hosted::receive(&mut ws).await?, Event::LinkRevoked),
        "浏览器链接未能撤销"
    );
    Ok(())
}

fn valid_code(code: &str) -> bool {
    (6..=128).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
pub(super) fn split_password(password: &str) -> Result<(Zeroizing<String>, Zeroizing<Vec<u8>>)> {
    let password = password.trim();
    let Some((code, extra)) = password.split_once('.') else {
        return super::assistance_code::parse(password);
    };
    ensure!(
        valid_code(code) && extra.len() == 22,
        "远程协助密码格式无效"
    );
    let key = Zeroizing::new(URL_SAFE_NO_PAD.decode(extra)?);
    ensure!(key.len() == 16, "远程协助密码格式无效");
    Ok((Zeroizing::new(code.to_owned()), key))
}

pub async fn assist(service: &Service, rotate: bool) -> Result<Assistance> {
    assistance_request(service, super::server::Request::Assistance { rotate }).await
}

pub async fn assist_status(service: &Service, issue: Option<AssistanceLifetime>) -> Result<Assistance> {
    assistance_request(service, super::server::Request::AssistanceStatus { issue }).await
}

pub async fn assist_status_compact(service: &Service, issue: Option<AssistanceLifetime>) -> Result<Assistance> {
    assistance_request(service, super::server::Request::AssistanceStatusV3 { issue }).await
}

async fn assistance_request(service: &Service, request: super::server::Request) -> Result<Assistance> {
    use super::server::Event;
    let compact = matches!(&request, super::server::Request::AssistanceStatusV3 { .. });
    let endpoint = service_endpoint(service);
    let root = local_root(&endpoint)?;
    let mut socket = self_hosted::authenticated(&endpoint).await?;
    self_hosted::send_request(&mut socket, &request).await?;
    let (device, password, busy, lifetime, remaining_seconds) = match self_hosted::receive(&mut socket).await? {
        Event::Assistance { device, password, busy } => (device, password, busy, None, None),
        Event::AssistanceStatus { device, password, busy, lifetime, remaining_seconds } => {
            (device, password, busy, Some(lifetime), remaining_seconds)
        }
        Event::Error { code } => bail!("远程协助请求被拒绝：{code}"),
        _ => bail!("远程协助响应无效"),
    };
    ensure!(
        Some(&device) == device_id(&endpoint.url).as_ref(),
        "远程协助设备身份错误"
    );
    let password = password.map(|code| format_assistance(&root, &code)).transpose()?;
    let short_device = compact.then(|| super::assistance_code::short_id(&device)).flatten();
    Ok(Assistance {
        device,
        short_device,
        password,
        busy,
        lifetime,
        remaining_seconds,
    })
}

/// The launch handoff is consumed once. Reconnects may use the same password
/// from the owning stream window, but only while the server still accepts it.
#[derive(Clone)]
pub struct AssistanceCredential(std::sync::Arc<Zeroizing<String>>);

impl AssistanceCredential {
    pub(super) fn new(password: Zeroizing<String>) -> Self {
        Self(std::sync::Arc::new(password))
    }

    pub(super) fn password(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for AssistanceCredential {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("AssistanceCredential([redacted])")
    }
}

#[derive(Serialize, Deserialize)]
struct Ticket {
    address: String,
    device: String,
    password: Zeroizing<String>,
}

const TICKET_LIFETIME: Duration = Duration::from_secs(600);

/// A failed launcher owns only its private handoff, never a caller-supplied path.
pub fn discard_assist(config: &Config, profile: &Path) {
    let dir = config.at("turn-assist");
    let Some(id) = profile
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return;
    };
    if profile != dir.join(format!("{id}.json")) {
        return;
    }
    let _ = std::fs::remove_file(dir.join(format!("{id}.ticket")));
    let _ = std::fs::remove_file(profile);
}
fn expired(path: &Path) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age > TICKET_LIFETIME)
}

/// Pass only a configuration path to the stream window. Its private ticket is
/// bound to this service/device and consumed before connecting.
pub fn prepare_assist(
    config: &Config,
    service: &Service,
    device: &str,
    password: &str,
) -> Result<PathBuf> {
    prepare_assist_with_client(config, service, device, password, None)
}

pub fn prepare_assist_with_client(
    config: &Config,
    service: &Service,
    device: &str,
    password: &str,
    client: Option<crate::client_settings::ClientSettings>,
) -> Result<PathBuf> {
    prepare_assist_target(config, service, device, password, client, None)
}

/// A saved ordinary device may also have a temporary locator. Its existing
/// authenticated media key still constrains the target of that route.
pub fn prepare_assist_target(
    config: &Config,
    service: &Service,
    device: &str,
    password: &str,
    client: Option<crate::client_settings::ClientSettings>,
    expected_peer: Option<String>,
) -> Result<PathBuf> {
    let device = super::assistance_code::target(device).context("远程协助设备或服务器无效")?;
    ensure!(device_id(&service.address).is_some(), "远程协助设备或服务器无效");
    ensure!(expected_peer.as_deref().is_none_or(valid_device), "invalid expected assistance peer");
    split_password(password)?;
    if let Some(client) = &client { client.validate()?; }
    let id = Uuid::new_v4();
    let dir = config.at("turn-assist");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|e| e == "ticket" || e == "json")
                && expired(&path)
            {
                discard_assist(config, &path.with_extension("json"));
            }
        }
    }
    let settings = super::Settings {
        server: service.address.clone(),
        insecure_skip_verify: service.insecure_skip_verify,
        server_token: service.token_file.clone(),
        server_ca: service.certificate.clone(),
        device: device.clone(),
        device_auth: true,
        assist_ticket: Some(id),
        assistance_client: client,
        expected_peer,
        ..Default::default()
    };
    let ticket = Ticket {
        address: service.address.clone(),
        device,
        password: Zeroizing::new(password.trim().into()),
    };
    let profile = dir.join(format!("{id}.json"));
    let secret = dir.join(format!("{id}.ticket"));
    crate::private_file::write_atomic(&secret, &Zeroizing::new(serde_json::to_vec(&ticket)?))?;
    if let Err(e) = crate::private_file::write_atomic(&profile, &serde_json::to_vec(&settings)?) {
        let _ = std::fs::remove_file(&secret);
        return Err(e.into());
    }
    Ok(profile)
}

pub(super) fn take_ticket(
    config: &Config,
    id: Uuid,
    server: &Endpoint,
    device: &str,
) -> Result<Zeroizing<String>> {
    let dir = config.at("turn-assist");
    let path = dir.join(format!("{id}.ticket"));
    if expired(&path) {
        discard_assist(config, &dir.join(format!("{id}.json")));
        bail!("远程协助启动凭据已过期，请重新输入密码");
    }
    let bytes = crate::device_trust::read_private(&path).context("请重新输入本次协助密码")?;
    std::fs::remove_file(path)?;
    let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
    let ticket: Ticket = serde_json::from_slice(&bytes)?;
    ensure!(
        ticket.address == server.url && ticket.device == device,
        "协助凭据不匹配"
    );
    Ok(ticket.password)
}

#[cfg(test)]
mod tests;

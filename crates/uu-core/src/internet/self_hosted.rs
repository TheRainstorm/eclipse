//! Self-hosted account WSS provider for authenticated native sessions.
mod tls;

use super::{
    server::{ws_config, Event, Request},
    Connection, Transport,
};
use anyhow::{bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    time::{timeout, Instant},
};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    Connector, MaybeTlsStream, WebSocketStream,
};

#[derive(Clone, Debug)]
pub struct Config {
    pub url: String,
    pub token_file: PathBuf,
    /// Trust a private certificate for deployments without a domain. Public
    /// certificates use the normal system/webpki trust path when omitted.
    pub ca_file: Option<PathBuf>,
    /// Explicit opt-out for this endpoint only. WSS and TLS proof of key possession remain required.
    pub insecure_skip_verify: bool,
}
impl Config {
    /// Check local inputs before saving a service. This makes no connection.
    pub fn validate_local(&self)->Result<()> {
        let url=url::Url::parse(&self.url).context(uu_i18n::text("服务器地址格式无效"))?;
        ensure!(url.scheme()=="wss" && url.host_str().is_some() && url.username().is_empty() && url.password().is_none(),uu_i18n::text("服务器需要有效的 WSS 地址，访问凭据请单独填写"));
        let _=super::account_client::wire_token(self).context(uu_i18n::text("无法读取服务器访问凭据文件"))?;
        if let Some(path)=self.ca_file.as_ref().filter(|_| !self.insecure_skip_verify) {
            let mut roots=rustls::RootCertStore::empty();
            for cert in CertificateDer::pem_file_iter(path).context(uu_i18n::text("无法读取服务器证书"))? {roots.add(cert?)?;}
            ensure!(!roots.is_empty(),"{}", uu_i18n::format!("证书文件中没有有效的 PEM 证书"));
        }
        Ok(())
    }
}
pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub(super) async fn connect(url: &str, ca: Option<&std::path::Path>, token: Option<&str>) -> Result<Socket> {
    connect_with_verification(url, ca, token, true).await
}

pub(super) async fn connect_with_verification(
    url: &str, ca: Option<&std::path::Path>, token: Option<&str>, verify_certificate: bool,
) -> Result<Socket> {
    crate::install_crypto_provider();
    let endpoint = url::Url::parse(url)?;
    ensure!(endpoint.scheme() == "wss" && endpoint.username().is_empty() && endpoint.password().is_none()
        && endpoint.host_str().is_some() && endpoint.fragment().is_none(), "self-hosted signaling requires WSS");
    let mut http = url.into_client_request().context("invalid signaling URL")?;
    if let Some(token) = token {
        let mut bearer = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!("Bearer {token}"))?;
        bearer.set_sensitive(true);
        http.headers_mut().insert("authorization", bearer);
    }
    let connector = if !verify_certificate {
        Some(Connector::Rustls(Arc::new(tls::without_certificate_verification())))
    } else if let Some(ca) = ca {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_file_iter(ca)? {
            roots.add(cert?)?;
        }
        Some(Connector::Rustls(Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )))
    } else {
        let roots = tokio::task::spawn_blocking(tls::system_roots).await??;
        Some(Connector::Rustls(Arc::new(
            rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth(),
        )))
    };
    let (socket, _) = timeout(
        Duration::from_secs(15),
        // Signaling exchanges small request/response messages; do not defer
        // them behind TCP's small-packet coalescing and delayed ACKs.
        tokio_tungstenite::connect_async_tls_with_config(http, Some(ws_config()), true, connector),
    )
    .await
    .context("self-hosted signaling connection timed out")??;
    Ok(socket)
}
pub(super) fn identity(config: &Config) -> Result<crate::device_trust::TrustStore> {
    let dir = config
        .token_file
        .parent()
        .context("missing device trust directory")?;
    ensure!(
        dir.join("identity.pk8").is_file(),
        "registered device key not found"
    );
    let trust = crate::device_trust::TrustStore::open(dir)?;
    ensure!(
        super::account_client::device_id(&config.url).as_deref()
            == Some(&trust.card("Eclipse").id()),
        "credential belongs to a different device key"
    );
    Ok(trust)
}

pub(super) async fn authenticated(config: &Config) -> Result<Socket> {
    let token = super::account_client::wire_token(config)?;

    let mut url = url::Url::parse(&config.url)?;
    url.set_query(None);
    let mut socket = connect_with_verification(
        url.as_str(),
        config.ca_file.as_deref(),
        None,
        !config.insecure_skip_verify,
    )
    .await?;
    let Event::BrowserChallenge { nonce, service } = receive(&mut socket).await? else {
        bail!("missing device challenge")
    };
    ensure!(
        super::account_client::valid_device(&nonce)
            && service == url.origin().ascii_serialization(),
        "invalid service challenge"
    );
    let (card, delegate, proof) =
        super::account_client::sign_signal(config, &nonce, &service, &token)?;
    let id = card.id();
    send_request(
        &mut socket,
        &Request::Authenticate {
            version: 1,
            card,
            bearer: token.to_string(),
            proof,
            delegate,
        },
    )
    .await?;
    ensure!(
        matches!(receive(&mut socket).await?, Event::Authenticated{device} if device==id),
        "account device authentication rejected"
    );
    Ok(socket)
}
pub(super) async fn send_request(socket: &mut Socket, request: &Request) -> Result<()> {
    socket
        .send(Message::Text(serde_json::to_string(request)?))
        .await?;
    Ok(())
}

async fn open(config: &Config, request: Request) -> Result<Socket> {
    let mut socket=authenticated(config).await?;
    socket
        .send(Message::Text(serde_json::to_string(&request)?.into()))
        .await?;
    Ok(socket)
}
pub(super) async fn receive(socket: &mut Socket) -> Result<Event> {
    loop {
        match timeout(Duration::from_secs(35), socket.next())
            .await
            .context("self-hosted signaling heartbeat timed out")?
            .context("self-hosted signaling disconnected")??
        {
            Message::Text(text) => {
                return serde_json::from_str(&text)
                    .map_err(|_| anyhow::anyhow!("invalid signaling response"))
            }
            Message::Ping(payload) => socket.send(Message::Pong(payload)).await?,
            Message::Pong(_) => {}
            Message::Close(_) => bail!("self-hosted signaling session ended"),
            _ => bail!("unexpected signaling frame"),
        }
    }
}
pub struct Host {
    socket: Option<Socket>,
    grants: LocalPermits,
}
pub use super::server::Device;
/// The service credential reveals presence, never desktop authorization.
pub async fn directory(config:&Config)->Result<Vec<Device>> {
    let mut socket=open(config,Request::Directory{version:1}).await?;
    let result=match receive(&mut socket).await? {
        Event::Directory{devices}=>{
            ensure!(devices.len()<=128 && devices.iter().all(|d| super::account_client::valid_device(&d.device)
                && !d.name.trim().is_empty() && d.name.chars().count()<=64 && !d.name.chars().any(char::is_control)),"invalid device directory");
            Ok(devices)
        },
        _=>bail!("connection service does not support device discovery"),
    };
    let _=socket.close(None).await;result
}
async fn register(config:&Config,device:&str,name:&str,instance:uuid::Uuid,media_host:&str)->Result<Socket> {
    ensure!(super::account_client::device_id(&config.url).as_deref() == Some(device), "host identity does not match account credential");
    for version in [4, 3] {
        let mut socket = open(config, Request::Host { version, device: device.into(),instance,media_host:media_host.into() }).await?;
        match receive(&mut socket).await? {
            Event::Ready => {
                let label: String = name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
                let label = if label.is_empty() { device.to_owned() } else { label };
                socket.send(Message::Text(serde_json::to_string(&Request::Publish { name: label })?.into())).await?;
                return Ok(socket);
            }
            Event::Error { code } if version == 4 && code == "unsupported_version" => continue,
            Event::Error { code } => bail!("signaling registration rejected: {code}"),
            _ => bail!("unexpected signaling registration response"),
        }
    }
    unreachable!("legacy host registration returns a result")
}
fn session(event:Event)->Result<(String,crate::direct_ice::InternetIce)> {
    match event {
        Event::Session{session,stun,turn}=>Ok((session,crate::direct_ice::InternetIce::automatic(stun,turn)?)),
        Event::Error{code}=>bail!("signaling connection rejected: {code}"),
        _=>bail!("unexpected signaling session response"),
    }
}
struct BrowserProof {
    viewer: String,
    key: zeroize::Zeroizing<Vec<u8>>,
    deadline: Instant,
    profile: Option<super::account_client::BrowserShareProfile>,
}
impl BrowserProof {
    fn grant(&self) -> super::BrowserGrant<'_> {
        super::BrowserGrant { viewer: &self.viewer, key: &self.key, profile: self.profile.as_ref() }
    }
}
struct LocalPermits {
    root: zeroize::Zeroizing<Vec<u8>>,
    card: crate::device_trust::PublicDevice,
    service: String,
    media: String,
    instance: uuid::Uuid,
    used: std::collections::HashMap<uuid::Uuid, u64>,
}
impl LocalPermits {
    fn new(c: &Config) -> Result<Self> {
        Ok(Self {
            root: super::account_client::local_root(c)?,
            card: super::account_client::registration_card(c)?,
            media: crate::device_trust::TrustStore::open(
                c.token_file
                    .parent()
                    .context("invalid credential location")?,
            )?
            .card("Media host")
            .id(),
            service: url::Url::parse(&c.url)?.origin().ascii_serialization(),
            instance: uuid::Uuid::new_v4(),
            used: Default::default(),
        })
    }
    fn accept(
        &mut self,
        permit: super::server::browser::HostPermit,
        viewer: String,
    ) -> Result<BrowserProof> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let maximum = if permit.profile.is_some() {
            u64::from(super::account_client::MAX_BROWSER_SHARE_SECONDS)
        } else { 900 };
        ensure!(permit.expires > now && permit.expires - now <= maximum, "expired host permit");
        ensure!(permit.media_host == self.media, "wrong media host");
        self.card.verify(
            &super::server::browser::permit_message(
                &self.service,
                &self.card.id(),
                &self.media,
                self.instance,
                permit.grant,
                permit.expires,
                permit.profile.as_ref(),
            )?,
            &permit.signature,
        )?;
        self.used.retain(|_, until| *until > now);
        ensure!(
            self.used.len() < 1024 && !self.used.contains_key(&permit.grant),
            "used host permit"
        );
        self.used.insert(permit.grant, permit.expires);
        Ok(BrowserProof {
            viewer,
            key: super::account_client::browser_link_key(&self.root, permit.grant)?,
            deadline: Instant::now() + Duration::from_secs(permit.expires - now),
            profile: permit.profile,
        })
    }
}

type InboundSession = (
    String,
    crate::direct_ice::InternetIce,
    Option<zeroize::Zeroizing<Vec<u8>>>,
    Option<BrowserProof>,
);
fn incoming_session(event: Event, grants: &mut LocalPermits) -> Result<InboundSession> {
    match event {
        Event::BrowserSession {
            session,
            stun,
            turn,
            viewer,
            permit,
        } => {
            ensure!(
                super::account_client::valid_device(&viewer),
                "invalid guest identity"
            );
            Ok((
                session,
                crate::direct_ice::InternetIce::automatic(stun, turn)?,
                None,
                Some(grants.accept(permit, viewer)?),
            ))
        }
        Event::AssistSession {
            session,
            stun,
            turn,
            password,
        } => Ok((
            session,
            crate::direct_ice::InternetIce::automatic(stun, turn)?,
            Some(super::account_client::derive_assistance(
                &grants.root,
                &password,
            )?),
            None,
        )),
        event => {
            let (session, ice) = session(event)?;
            Ok((session, ice, None, None))
        }
    }
}

/// Read presence using the service credential, without creating a viewer or
/// asking the host to start a media/authentication session.
pub async fn presence(config:&Config,devices:&[String])->Result<Vec<String>> {
    ensure!(!devices.is_empty() && devices.len()<=128,"invalid presence query");
    let mut socket=open(config,Request::Probe{version:1,devices:devices.to_vec()}).await?;
    let result=match receive(&mut socket).await? {
        Event::Presence{online}=>{
            ensure!(online.len()<=devices.len() && online.iter().all(|id|devices.contains(id)),"invalid presence response");
            Ok(online)
        },
        _=>bail!("{}", uu_i18n::format!("连接服务尚不支持在线状态查询")),
    };
    let _=socket.close(None).await;
    result
}
impl Host {
    pub async fn online(config: &Config, device: &str) -> Result<Self> {
        let grants=LocalPermits::new(config)?;Ok(Self {socket:Some(register(config,device,device,grants.instance,&grants.media).await?),grants})
    }
    pub async fn accept(&mut self) -> Result<Connection> {
        let socket = self
            .socket
            .as_mut()
            .context("host session already consumed")?;
        loop {
            match receive(socket).await? {
                event @ (Event::Session{..}|Event::AssistSession{..}|Event::BrowserSession{..}) => {
                    let (session,ice,assistance,browser)=incoming_session(event,&mut self.grants)?;
                    return Ok(Connection {transport:Box::new(SelfTransport {assistance,browser,
                        socket:self.socket.take().unwrap(),session:session.clone(),seen:Instant::now()}),session,ice});
                }
                Event::Error { code } => bail!("signaling connection rejected: {code}"),
                _ => bail!("unexpected signaling host event"),
            }
        }
    }
    pub async fn close(&mut self) {
        if let Some(socket) = &mut self.socket {
            let _ = socket.close(None).await;
        }
    }
}
pub async fn join(config: &Config, device: &str) -> Result<Connection> {
    let mut socket = open(config, Request::Join { version: 2, device: device.to_owned() }).await?;
    let event = receive(&mut socket).await?;
    let (session,ice)=session(event)?;
    Ok(Connection {
                transport: Box::new(SelfTransport {
                    assistance: None, browser:None,
                    socket,
                    session: session.clone(),
                    seen: Instant::now(),
                }),
                session,
                ice,
    })
}
pub(super) async fn join_assist(config: &Config, device: &str, password: &str) -> Result<Connection> {
    let (code, key) = super::account_client::split_password(password)?;
    for attempt in 0..5 {
        let mut socket = open(config, Request::JoinAssist { version: 2, device: device.into(), password: code.to_string() }).await?;
        match receive(&mut socket).await? {
            Event::AssistSession { session, stun, turn, password } if password == code.as_str() => {
                let ice = crate::direct_ice::InternetIce::automatic(stun, turn)?;
                let transport = Box::new(SelfTransport {
                    assistance: Some(key), browser:None, socket, session: session.clone(), seen: Instant::now(),
                });
                return Ok(Connection { session, ice, transport });
            }
            // The previous authenticated connection may still be retiring on the server.
            Event::Error { code } if code == "assistance_busy" && attempt < 4 => {
                tokio::time::sleep(Duration::from_millis(160)).await;
            }
            Event::Error { code } if code == "assistance_denied" => {
                bail!("{}", uu_i18n::text("协助密码无效、已用或已到期，请向被控端获取新密码。"));
            }
            Event::Error { code } => bail!("远程协助请求被拒绝：{code}"),
            _ => bail!("远程协助授权响应无效"),
        }
    }
    unreachable!("last assistance attempt returns a result")
}
struct SelfTransport {
    assistance: Option<zeroize::Zeroizing<Vec<u8>>>,
    browser:Option<BrowserProof>,
    socket: Socket,
    session: String,
    seen: Instant,
}
#[async_trait::async_trait]
impl Transport for SelfTransport {
    fn browser_grant(&self) -> Option<super::BrowserGrant<'_>> { self.browser.as_ref().map(BrowserProof::grant) }
    fn assistance_key(&self) -> Option<&[u8]> { self.assistance.as_ref().map(|s| s.as_slice()) }
    async fn send(&mut self, body: Value) -> Result<()> {
        self.socket
            .send(Message::Text(
                serde_json::to_string(&Request::Signal {
                    session: self.session.clone(),
                    body,
                })?
                .into(),
            ))
            .await?;
        Ok(())
    }
    async fn receive(&mut self) -> Result<Value> {
        loop {
            let next=receive(&mut self.socket);
            let event=if let Some(guest)=&self.browser{tokio::time::timeout_at(guest.deadline,next).await.context("expired host permit")??}else{next.await?};
            self.seen = Instant::now();
            match event {
                Event::Signal { session, body } => {
                    ensure!(session == self.session, "signal belongs to another session");
                    return Ok(body);
                }
                Event::Ended { session } if session == self.session => {
                    bail!("native peer disconnected")
                }
                Event::Error { code } => bail!("signaling error: {code}"),
                _ => bail!("unexpected signaling session event"),
            }
        }
    }
    async fn close(&mut self) {
        let request = Request::Leave {
            session: self.session.clone(),
        };
        let _ = timeout(Duration::from_secs(1), async {
            self.socket
                .send(Message::Text(serde_json::to_string(&request)?.into()))
                .await?;
            self.socket.close(None).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
    }
}

/// One published device, with independently routed signaling for each viewer.
/// Only SDP/ICE and disconnect notifications traverse this socket.
pub struct Listener {
    incoming: tokio::sync::mpsc::Receiver<Connection>,
    task: tokio::task::JoinHandle<()>,
}
// Pending delivery only; authenticated sessions do not retain queue capacity.
const INCOMING_QUEUE_CAPACITY: usize = 4;
impl Listener {
    pub async fn online(config: &Config, device: &str) -> Result<Self> {
        Self::online_named(config,device,device).await
    }
    pub async fn online_named(config:&Config,device:&str,name:&str)->Result<Self> {
        let mut grants=LocalPermits::new(config)?;
        let mut socket=register(config,device,name,grants.instance,&grants.media).await?;
        let (outgoing, mut requests) = tokio::sync::mpsc::channel::<Request>(128);
        let (accepted, incoming) = tokio::sync::mpsc::channel(INCOMING_QUEUE_CAPACITY);
        let task = tokio::spawn(async move {
            let mut sessions = std::collections::HashMap::<String, tokio::sync::mpsc::Sender<Value>>::new();
            loop {
                tokio::select! {
                    request=requests.recv()=>{
                        let Some(request)=request else{break;};
                        if let Request::Leave{session}=&request {sessions.remove(session);}
                        let Ok(text)=serde_json::to_string(&request) else{break;};
                        if socket.send(Message::Text(text.into())).await.is_err(){break;}
                    },
                    event=receive(&mut socket)=>{
                        match event {
                            Ok(event @ (Event::Session{..}|Event::AssistSession{..}|Event::BrowserSession{..}))=>{
                                let routed_id = match &event {
                                    Event::Session{session,..}|Event::AssistSession{session,..}|Event::BrowserSession{session,..} => session.clone(),
                                    _=>unreachable!(),
                                };
                                let Ok((session,ice,assistance,browser))=incoming_session(event,&mut grants) else{
                                    if !sessions.contains_key(&routed_id) {
                                        let leave=Request::Leave{session:routed_id};
                                        if socket.send(Message::Text(serde_json::to_string(&leave).unwrap())).await.is_err(){break;}
                                    }
                                    continue;
                                };
                                if sessions.contains_key(&session) {break;}
                                let (send,receive)=tokio::sync::mpsc::channel(64);
                                sessions.insert(session.clone(),send);
                                let connection=Connection{transport:Box::new(RoutedTransport{assistance,browser,outgoing:outgoing.clone(),incoming:receive,session:session.clone(),closed:false}),session:session.clone(),ice};
                                if accepted.try_send(connection).is_err(){
                                    sessions.remove(&session);
                                    let request=Request::Leave{session};
                                    if socket.send(Message::Text(serde_json::to_string(&request).unwrap().into())).await.is_err(){break;}
                                }
                            },
                            Ok(Event::Signal{session,body})=>{
                                if let Some(target)=sessions.get(&session) {
                                    if target.try_send(body).is_err() {
                                        sessions.remove(&session);
                                        let request=Request::Leave{session};
                                        if socket.send(Message::Text(serde_json::to_string(&request).unwrap().into())).await.is_err(){break;}
                                    }
                                }
                            },
                            Ok(Event::Ended{session})=>{sessions.remove(&session);},
                            _=>break,
                        }
                    },
                }
            }
            let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
        });
        Ok(Self { incoming, task })
    }
    pub async fn accept(&mut self) -> Result<Connection> {
        self.incoming.recv().await.context("self-hosted signaling listener disconnected")
    }
    pub async fn close(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
        self.incoming.close();
    }
}
impl Drop for Listener { fn drop(&mut self) { self.task.abort(); } }
struct RoutedTransport {
    assistance: Option<zeroize::Zeroizing<Vec<u8>>>,
    browser:Option<BrowserProof>,
    outgoing: tokio::sync::mpsc::Sender<Request>,
    incoming: tokio::sync::mpsc::Receiver<Value>,
    session: String,
    closed: bool,
}
#[async_trait::async_trait]
impl Transport for RoutedTransport {
    fn browser_grant(&self) -> Option<super::BrowserGrant<'_>> { self.browser.as_ref().map(BrowserProof::grant) }
    fn assistance_key(&self) -> Option<&[u8]> { self.assistance.as_ref().map(|s| s.as_slice()) }
    async fn send(&mut self, body: Value) -> Result<()> {
        ensure!(!self.closed, "signaling session closed");
        timeout(Duration::from_secs(1), self.outgoing.send(Request::Signal{session:self.session.clone(),body})).await.context("signaling queue timed out")?.context("signaling listener closed")
    }
    async fn receive(&mut self) -> Result<Value> {
        let next=self.incoming.recv();
        if let Some(guest)=&self.browser{return tokio::time::timeout_at(guest.deadline,next).await.context("expired host permit")?.context("native peer disconnected");}
        next.await.context("native peer disconnected")
    }
    async fn close(&mut self) {
        if !self.closed {
            self.closed=true;
            let _=timeout(Duration::from_secs(1),self.outgoing.send(Request::Leave{session:self.session.clone()})).await;
            self.incoming.close();
        }
    }
}
impl Drop for RoutedTransport {
    fn drop(&mut self) {
        if !self.closed { let _=self.outgoing.try_send(Request::Leave{session:self.session.clone()}); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn two_outbound_hosts_discover_and_connect_in_both_directions() {
        crate::install_crypto_provider();
        let root=std::env::temp_dir().join(format!("eclipse-wss-bidirectional-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let lab = super::super::test_support::AccountLab::start(&root, None).await.unwrap();
        let ca = lab.enroll("Generated A").unwrap();
        let cb = lab.enroll("Generated B").unwrap();
        let id_a = super::super::account_client::device_id(&ca.url).unwrap();
        let id_b = super::super::account_client::device_id(&cb.url).unwrap();
        let mut a = Listener::online_named(&ca, &id_a, "Generated A").await.unwrap();
        let mut b = Listener::online_named(&cb, &id_b, "Generated B").await.unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                let av = directory(&ca).await.unwrap();
                let bv = directory(&cb).await.unwrap();
                if av.len() == 1 && av[0].device == id_b && av[0].name == "Generated B"
                    && bv.len() == 1 && bv[0].device == id_a && bv[0].name == "Generated A" { break; }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        let mut b_to_a=join(&cb,&id_a).await.unwrap();
        let mut at_a=a.accept().await.unwrap();
        let mut a_to_b=join(&ca,&id_b).await.unwrap();
        let mut at_b=b.accept().await.unwrap();
        for (viewer,host,marker) in [(&mut b_to_a,&mut at_a,1),(&mut a_to_b,&mut at_b,2)] {
            assert_eq!(viewer.session,host.session);
            viewer.transport.send(serde_json::json!({"from_viewer":marker})).await.unwrap();
            assert_eq!(host.transport.receive().await.unwrap()["from_viewer"],marker);
            host.transport.send(serde_json::json!({"from_host":marker})).await.unwrap();
            assert_eq!(viewer.transport.receive().await.unwrap()["from_host"],marker);
            viewer.transport.close().await;host.transport.close().await;
        }
        a.close().await;b.close().await;lab.close().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn six_wss_routes_survive_a_full_pending_delivery_queue() {
        six_wss_routes(4).await;
    }

    #[tokio::test]
    async fn six_wss_routes_survive_legacy_registration() {
        six_wss_routes(3).await;
    }

    async fn six_wss_routes(supported_version: u32) {
        crate::install_crypto_provider();
        let root=std::env::temp_dir().join(format!("eclipse-wss-routes-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let certificate=rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let ca_file=root.join("ca.pem");
        let token_file=root.join("token");
        std::fs::write(&ca_file,certificate.cert.pem()).unwrap();
        let tls=rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(
            vec![certificate.cert.der().clone()],
            rustls_pki_types::PrivatePkcs8KeyDer::from(certificate.key_pair.serialize_der()).into(),
        ).unwrap();
        let acceptor=tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let tcp=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address=tcp.local_addr().unwrap();
        let host_id = crate::device_trust::TrustStore::open(&root).unwrap().card("Test").id();
        let url = format!("wss://{address}/v1/signal?account={host_id}");
        crate::private_file::write_atomic(&token_file,
            &super::super::account_client::credential_record(&url, &"ab".repeat(32)).unwrap()).unwrap();
        let (commands,mut events)=tokio::sync::mpsc::channel::<Event>(16);
        let (observed,mut requests)=tokio::sync::mpsc::channel::<Request>(16);
        let server=tokio::spawn(async move {
            let mut expected = 4;
            let mut socket = loop {
                let (stream,_) = tcp.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(acceptor.accept(stream).await.unwrap()).await.unwrap();
                socket.send(Message::Text(serde_json::to_string(&Event::BrowserChallenge{nonce:"ba".repeat(32),service:format!("wss://{address}")}).unwrap())).await.unwrap();
                let proof=socket.next().await.unwrap().unwrap();
                let Request::Authenticate{card,..}=serde_json::from_str(proof.to_text().unwrap()).unwrap() else{panic!("missing device proof")};
                socket.send(Message::Text(serde_json::to_string(&Event::Authenticated{device:card.id()}).unwrap())).await.unwrap();
                let registration=socket.next().await.unwrap().unwrap();
                let Request::Host { version, .. } = serde_json::from_str(registration.to_text().unwrap()).unwrap() else { panic!("missing host registration") };
                assert_eq!(version, expected);
                if version == supported_version {
                    socket.send(Message::Text(serde_json::to_string(&Event::Ready).unwrap())).await.unwrap();
                    break socket;
                }
                socket.send(Message::Text(serde_json::to_string(&Event::Error{code:"unsupported_version".into()}).unwrap())).await.unwrap();
                expected = 3;
            };
            loop {tokio::select! {
                event=events.recv()=>{
                    let Some(event)=event else{break;};
                    if socket.send(Message::Text(serde_json::to_string(&event).unwrap().into())).await.is_err(){break;}
                },
                message=socket.next()=>match message {
                    Some(Ok(Message::Text(text)))=>{
                        if observed.send(serde_json::from_str(&text).unwrap()).await.is_err(){break;}
                    },
                    _=>break,
                },
            }}
        });
        let mut listener=Listener::online(&Config{url,token_file,ca_file:Some(ca_file),insecure_skip_verify:false},&host_id).await.unwrap();
        for n in 1..=5 {
            commands.send(Event::Session{session:format!("session-{n}"),stun:vec![],turn:vec![]}).await.unwrap();
        }
        timeout(Duration::from_secs(3),async {
            loop {if matches!(requests.recv().await,Some(Request::Leave{session}) if session=="session-5"){break;}}
        }).await.unwrap();
        let mut connections=Vec::new();
        for n in 1..=4 {
            let connection=timeout(Duration::from_secs(3),listener.accept()).await.unwrap().unwrap();
            assert_eq!(connection.session,format!("session-{n}"));
            connections.push(connection);
        }
        for n in 6..=7 {
            commands.send(Event::Session{session:format!("session-{n}"),stun:vec![],turn:vec![]}).await.unwrap();
            connections.push(timeout(Duration::from_secs(3),listener.accept()).await.unwrap().unwrap());
        }
        assert_eq!(connections.len(),6);
        for (n,connection) in connections.iter_mut().enumerate() {
            commands.send(Event::Signal{session:connection.session.clone(),body:serde_json::json!({"route":n})}).await.unwrap();
            assert_eq!(timeout(Duration::from_secs(3),connection.transport.receive()).await.unwrap().unwrap()["route"],n);
            connection.transport.close().await;
        }
        listener.close().await;
        drop(commands);
        timeout(Duration::from_secs(3),server).await.unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

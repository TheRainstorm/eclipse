//! Account-authenticated signaling and revocable TURN session grants.
use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
#[cfg(test)]
use rustls_pki_types::{pem::PemObject, CertificateDer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch, Semaphore},
    time::{interval, timeout},
};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        handshake::server::{Request as HttpRequest, Response},
        protocol::WebSocketConfig,
        Message,
    },
};
pub mod account;
mod admin_web;
pub(crate) mod browser;
mod tls_reload;
use super::relay;
use webrtc::ice_transport::ice_server::RTCIceServer;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub device: String,
    pub name: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Authenticate {version:u32, card:crate::device_trust::PublicDevice, bearer:String, proof:String, #[serde(default)] delegate:Option<super::account_client::Delegation>},
    RedeemLink {version:u32, target:String, id:uuid::Uuid, secret:String, card:crate::device_trust::PublicDevice},
    Proof {signature:String},
    ApproveLink {signature:String,permit:browser::HostPermit},
    CreateLink {version:u32, lifetime_seconds:u32, web_origin:String,
        #[serde(default,skip_serializing_if="Option::is_none")] profile:Option<super::browser_grants::BrowserShareProfile>},
    RevokeLink {id:Option<uuid::Uuid>},
    Assistance { rotate:bool },
    Probe { version: u32, devices: Vec<String> },
    AssistanceStatus { issue: Option<super::account_client::AssistanceLifetime> },
    AssistanceStatusV3 { issue: Option<super::account_client::AssistanceLifetime> },
    Directory { version: u32 },
    Host { version: u32, device: String, instance:uuid::Uuid, media_host:String },
    Join { version: u32, device: String },
    JoinAssist { version: u32, device: String, password: String },
    Signal { session: String, body: Value },
    Leave { session: String },
    Publish { name: String },
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Event {
    BrowserChallenge {nonce:String, service:String},
    Authenticated {device:String},
    BrowserProof {message:String},
    HostApproval {message:String,media_host:String},
    LinkCreated {id:uuid::Uuid, target:String, secret:String},
    LinkRevoked,
    Assistance {device:String,password:Option<String>,busy:bool},
    BrowserSession {session:String, stun:Vec<String>, turn:Vec<RTCIceServer>, viewer:String, permit:browser::HostPermit},
    AssistanceStatus {
        device: String,
        password: Option<String>,
        busy: bool,
        lifetime: super::account_client::AssistanceLifetime,
        remaining_seconds: Option<u32>,
    },
    Presence { online: Vec<String> },
    Directory { devices: Vec<Device> },
    Ready,
    Session { session: String, stun: Vec<String>, turn: Vec<RTCIceServer> },
    Signal { session: String, body: Value },
    Ended { session: String },
    AssistSession { session: String, stun: Vec<String>, turn: Vec<RTCIceServer>, password: String },
    Error { code: String },
}
type Sender = mpsc::Sender<Event>;

// Owned by the route itself. Every removal path, including a failed second
// credential issue, retires both roles and any live allocations.
struct RelayLease {
    relay: Arc<relay::Relay>,
    session: String,
}
impl Drop for RelayLease {
    fn drop(&mut self) { self.relay.revoke(&self.session); }
}

struct Viewer {
    id: uuid::Uuid,
    session: String,
    tx: Sender,
    _lease: Option<RelayLease>,
    access: ViewerAccess,
}
enum ViewerAccess {
    Account(account::Binding),
    Link {id:uuid::Uuid, view:super::browser_grants::ViewLease},
}
struct Host {
    id: uuid::Uuid,
    tx: Sender,
    viewers: HashMap<String, Viewer>,
    name: String,
    account: account::Binding,
    assist: account::Assist,
    links: Option<browser::Host>,
}
impl Host {
    fn remove_session(&mut self, session: &str) -> Option<Viewer> {
        let viewer = self.viewers.remove(session)?;
        self.assist.ended(session);
        Some(viewer)
    }
}
#[derive(Default)]
struct Rooms {
    hosts: HashMap<String, Host>,
}
#[derive(Clone)]
struct State {
    rooms: Arc<Mutex<Rooms>>,
    stun: Vec<String>,
    turn: Option<Arc<relay::Relay>>,
}
enum Membership {
    Host {
        device: String,
        id: uuid::Uuid,
    },
    Viewer {
        device: String,
        id: uuid::Uuid,
        session: String,
    },
}
impl State {
    fn contains_member(&self, member: &Membership) -> bool {
        let rooms = self.rooms.lock().unwrap();
        match member {
            Membership::Host {device, id} => rooms.hosts.get(device).is_some_and(|host| host.id == *id),
            Membership::Viewer {device, session, id} => rooms.hosts.get(device)
                .and_then(|host| host.viewers.get(session)).is_some_and(|viewer| viewer.id == *id),
        }
    }
    fn directory(&self, version:u32)->Result<Vec<Device>> {
        ensure!(version==1,"unsupported_version");
        let rooms=self.rooms.lock().unwrap();
        let mut devices:Vec<_>=rooms.hosts.iter().filter(|(_,h)|!h.tx.is_closed())
            .map(|(device,h)|Device{device:device.clone(),name:h.name.clone()}).collect();
        devices.sort_by(|a,b|a.name.cmp(&b.name).then_with(||a.device.cmp(&b.device)));
        Ok(devices)
    }
    fn connected(&self, session: &str, role: &str, assist: Option<&str>) -> Result<Event> {
        let session = session.to_owned();
        let stun = self.stun.clone();
        let turn = self.turn.as_ref().map(|provider| provider.issue(&session, role)).transpose()?.unwrap_or_default();
        Ok(match assist {
            Some(password) => Event::AssistSession { session, stun, turn, password: password.into() },
            None => Event::Session { session, stun, turn },
        })
    }
    fn presence(&self, version:u32,devices:&[String])->Result<Vec<String>> {
        ensure!(version==1 && !devices.is_empty() && devices.len()<=128,"invalid_probe");
        for device in devices {validate_identity(1,device,1)?;}
        let rooms=self.rooms.lock().unwrap();
        Ok(devices.iter().filter(|id|rooms.hosts.get(*id).is_some_and(|host|!host.tx.is_closed())).cloned().collect())
    }
    fn register(&self, request: Request, tx: Sender, account: &account::Binding, login:&browser::Login) -> Result<Membership> {
        let (request, password) = match request {
            Request::JoinAssist {version, device, password} => {
                ensure!(version == 2, "unsupported_version");
                (Request::Join {version, device}, Some(password))
            }
            request => (request, None),
        };
        let mut rooms = self.rooms.lock().unwrap();
        // Serialize registered grants with the active-route reconciliation after a policy write.
        account.authorize_registration(&request, password.is_some())?;
        match request {
            Request::Host { version, device,instance,media_host } => {
                let assists_compact = version == 4;
                validate_identity(version, &device, if assists_compact { 4 } else { 3 })?;
                ensure!(!rooms.hosts.contains_key(&device), "device_already_online");
                ensure!(rooms.hosts.len() < 128, "server_full");
                let id = uuid::Uuid::new_v4();
                tx.try_send(Event::Ready)?;
                rooms.hosts.insert(
                    device.clone(),
                    Host {
                        id,
                        tx,
                        viewers: HashMap::new(),
                        name: device.clone(),
                        account: account.clone(),
                        assist: account::Assist::new(assists_compact),
                        links:account.link_host(login,instance,media_host)?,
                    },
                );
                Ok(Membership::Host { device, id })
            }
            Request::Join { version, mut device } => {
                let unavailable = if password.is_some() {"assistance_denied"} else {"device_offline"};
                if password.is_some() && super::assistance_code::is_short_id(&device) {
                    let target = super::assistance_code::resolve_short(&device, rooms.hosts.keys().map(String::as_str))
                        .context(unavailable)?;
                    ensure!(target != account.device, "{unavailable}");
                    device = target.to_owned();
                }
                validate_identity(version, &device, 2)?;
                let host = rooms.hosts.get_mut(&device).context(unavailable)?;
                host.account.verify().map_err(|_| anyhow::anyhow!(unavailable))?;
                if let Some(pass) = &password {
                    host.assist.verify(pass, std::time::Instant::now())?;
                    account.assistance_verified();
                    ensure!(!host.assist.busy(), "assistance_busy");
                }
                self.join_room(host, device, tx, ViewerAccess::Account(account.clone()), password.as_deref())
            }
            _ => anyhow::bail!("registration_required"),
        }
    }
    fn join_room(&self,host:&mut Host,device:String,tx:Sender,access:ViewerAccess,password:Option<&str>)->Result<Membership>{
        let id=uuid::Uuid::new_v4();
        let session=uuid::Uuid::new_v4().to_string();
        let host_slot=host.tx.try_reserve()?;
        let viewer_slot=tx.try_reserve()?;
        let lease=self.turn.as_ref().map(|relay| RelayLease {relay:relay.clone(),session:session.clone()});
        let mut to_host=self.connected(&session,"host",password)?;
        if let ViewerAccess::Link{id,view}=&access {
            let Event::Session{session,stun,turn}=to_host else {anyhow::bail!("invalid guest grant")};
            let (_,permit)=host.links.as_ref().and_then(|h|h.invite.as_ref()).filter(|(_,permit)|permit.grant==*id).context("invalid host permit")?;
            ensure!(view.permissions() == permit.profile.as_ref().map_or(crate::device_trust::Permissions::VIEW, |profile| profile.permissions()),
                "browser permit permissions do not match the granted scope");
            to_host=Event::BrowserSession{session,stun,turn,viewer:view.browser().into(),permit:permit.clone()};
        }
        let to_viewer=self.connected(&session,"viewer",password)?;
        if password.is_some(){host.assist.claim(&session);}
        host_slot.send(to_host);viewer_slot.send(to_viewer);
        host.viewers.insert(session.clone(),Viewer{id,session:session.clone(),tx,access,_lease:lease});
        Ok(Membership::Viewer{device,id,session})
    }
    fn route(&self, member: &Membership, request: Request) -> Result<()> {
        let mut rooms = self.rooms.lock().unwrap();
        if let Request::Publish{name}=request {
            ensure!(!name.trim().is_empty() && name.chars().count()<=64 && !name.chars().any(char::is_control),"invalid_device_name");
            let Membership::Host{device,id}=member else {anyhow::bail!("host_required");};
            let host=rooms.hosts.get_mut(device).filter(|h|h.id==*id).context("stale_host")?;
            host.name=name.trim().into(); return Ok(());
        }
        let (session, body) = match request {
            Request::Signal { session, body } => (session, Some(body)),
            Request::Leave { session } => (session, None),
            _ => anyhow::bail!("already_registered"),
        };
        let target = match member {
            Membership::Host { device, id } => {
                let host = rooms
                    .hosts
                    .get(device)
                    .filter(|h| h.id == *id)
                    .context("stale_host")?;
                // The viewer may disconnect while an answer/release is queued.
                // Its retired route must not close the shared host socket.
                let Some(viewer) = host.viewers.get(&session) else { return Ok(()); };
                &viewer.tx
            }
            Membership::Viewer {
                device,
                id,
                session: owned,
            } => {
                ensure!(*owned == session, "stale_session");
                let host = rooms.hosts.get(device).context("device_offline")?;
                ensure!(
                    host.viewers.get(&session).is_some_and(|v| v.id == *id),
                    "stale_session"
                );
                &host.tx
            }
        };
        if let Some(body) = body {
            target.try_send(Event::Signal {session, body})?;
        } else {
            notify_ended(target, session.clone());
            let device = match member { Membership::Host{device,..}|Membership::Viewer{device,..}=>device };
            if let Some(host) = rooms.hosts.get_mut(device) { host.remove_session(&session); }
        }
        Ok(())
    }
    fn remove(&self, member: &Membership) {
        let mut rooms = self.rooms.lock().unwrap();
        match member {
            Membership::Host { device, id } => {
                if rooms.hosts.get(device).is_some_and(|h| h.id == *id) {
                    if let Some(host) = rooms.hosts.remove(device) {
                        for viewer in host.viewers.into_values() {
                            notify_ended(&viewer.tx, viewer.session);
                        }
                    }
                }
            }
            Membership::Viewer {
                device,
                id,
                session,
            } => {
                if let Some(host) = rooms.hosts.get_mut(device).filter(|h| {
                    h.viewers.get(session).is_some_and(|v| v.id == *id)
                }) {
                    host.remove_session(session);
                    notify_ended(&host.tx, session.clone());
                }
            }
        }
    }
}
// Revocation and disconnect must reach the peer even when negotiation has filled
// its outgoing queue. Admission already bounds how many sessions can be retired.
fn notify_ended(target: &Sender, session: String) {
    if let Err(mpsc::error::TrySendError::Full(event)) = target.try_send(Event::Ended { session }) {
        let target = target.clone();
        tokio::spawn(async move { let _ = target.send(event).await; });
    }
}
fn validate_identity(version: u32, device: &str, expected: u32) -> Result<()> {
    ensure!(version == expected, "unsupported_version");
    ensure!(super::account_client::valid_device(device), "invalid_device");
    Ok(())
}
struct MemberGuard {
    state: State,
    member: Membership,
}
impl Drop for MemberGuard {
    fn drop(&mut self) {
        self.state.remove(&self.member);
    }
}
pub(crate) fn ws_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(super::MAX_MESSAGE),
        max_frame_size: Some(super::MAX_MESSAGE),
        ..Default::default()
    }
}
pub struct ListenerConfig {
    pub bind: SocketAddr,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub stun: Vec<String>,
    pub trusted_web_origins: Vec<String>,
    pub admin_web_bind: Option<SocketAddr>,
}

enum Endpoint {
    Signal {origin:String, web: Option<String>},
    Control(bool),
}

pub async fn serve_accounts(
    mut config: ListenerConfig, accounts_file: PathBuf, relay_config: Option<relay::Config>, stop: watch::Receiver<bool>,
) -> Result<()> {
    let service = account::Service::new(accounts_file, &config.trusted_web_origins)?;
    let relay = match relay_config {
        Some(relay_config) => {
            let public_ip = relay_config.public_ip;
            let relay = relay::Relay::start(relay_config).await?;
            let url = format!("stun:{public_ip}:{}", relay.local_addr().port());
            if !config.stun.contains(&url) { config.stun.push(url); }
            Some(relay)
        }
        None => None,
    };
    let result = serve_listener(config, Arc::new(service), relay.clone(), stop).await;
    if let Some(relay) = relay { let closed = relay.close().await; result.and(closed) } else { result }
}

async fn serve_listener(
    config: ListenerConfig, access: Arc<account::Service>, turn: Option<Arc<relay::Relay>>, mut stop: watch::Receiver<bool>,
) -> Result<()> {
    crate::install_crypto_provider();
    let stun = crate::direct_ice::InternetIce::new(config.stun)?.urls().to_vec();
    let tls_files = tls_reload::Files::new(config.certificate, config.private_key);
    let mut tls = tls_files.initial().context("load signaling TLS credentials")?;
    let mut refresh_tls = Box::pin(tls_files.next(tls.digest));
    let listener = crate::listen_socket::tcp(config.bind)
        .context("cannot bind signaling service")?;
    let admin = config.admin_web_bind.map(admin_web::bind).transpose()?;
    tracing::info!(address=%listener.local_addr()?,turn_configured=turn.is_some(),"native connection signaling listening");
    let state = State { stun, turn, rooms: Arc::default() };
    let slots = Arc::new(Semaphore::new(256));
    let admin_slots = Arc::new(Semaphore::new(16));
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _=stop.changed()=>if *stop.borrow()||stop.has_changed().is_err(){break;},
            renewed = &mut refresh_tls => {
                tls = renewed;
                refresh_tls.set(tls_files.next(tls.digest));
                tracing::info!("signaling TLS certificate reloaded for new connections");
            },
            accepted = async {
                match &admin {
                    Some(local) => local.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                let (stream, peer) = accepted?;
                if let Ok(permit) = admin_slots.clone().try_acquire_owned() {
                    let access = access.clone();
                    let state = state.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        admin_web::serve(stream, peer.ip(), access, state).await;
                    });
                }
            },
            accepted=listener.accept()=>{
                let (tcp,peer)=accepted?;
                let Ok(permit)=slots.clone().try_acquire_owned() else {continue};
                let acceptor=tls.acceptor.clone();let access=access.clone();let state=state.clone();
                tasks.spawn(async move {
                    let _permit=permit;
                    let result=async {
                        tcp.set_nodelay(true)?;
                        let tls=timeout(Duration::from_secs(10),acceptor.accept(tcp)).await??;
                        let mut endpoint = None;
                        let ws=timeout(Duration::from_secs(10),accept_hdr_async_with_config(tls, |req:&HttpRequest,response:Response| {
                            endpoint = access.endpoint(req);
                            if endpoint.is_some() {Ok(response)} else {Err(tokio_tungstenite::tungstenite::http::Response::builder()
                                .status(401).body(Some("unauthorized".into())).unwrap())}
                        },Some(ws_config()))).await??;
                        match endpoint.context("missing authenticated endpoint")? {
                            Endpoint::Signal{origin, web} => browser::signal(ws,state,access,origin,web,peer.ip()).await,
                            Endpoint::Control(web) => access.control(ws, state, peer.ip(), web).await,
                        }
                    }.await;
                    if result.is_err(){tracing::debug!("signaling connection ended");}
                });
            },
            _=tasks.join_next(),if !tasks.is_empty()=>{},
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn handle<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut ws: tokio_tungstenite::WebSocketStream<S>,
    state: State,
    account: account::Binding,
    login: browser::Login,
) -> Result<()> {
    let first = timeout(Duration::from_secs(10), ws.next())
        .await?
        .context("closed before registration")??;
    let request = serde_json::from_str::<Request>(first.to_text()?)
        .map_err(|_| anyhow::anyhow!("invalid registration"))?;
    if login.web.is_some() && !matches!(&request,Request::Directory{..}|Request::Probe{..}|Request::Join{..}) {
        ws.send(Message::Text(serde_json::to_string(&Event::Error{code:"browser_viewer_required".into()})?)).await?;
        return Ok(());
    }
    let assistance = match &request {
        Request::Assistance { rotate } => Some(account::AssistanceRequest::Legacy { rotate: *rotate }),
        Request::AssistanceStatus { issue } => Some(account::AssistanceRequest::Status { issue: *issue, compact: false }),
        Request::AssistanceStatusV3 { issue } => Some(account::AssistanceRequest::Status { issue: *issue, compact: true }),
        _ => None,
    };
    if let Some(request) = assistance {
        let reply=account.assist(&state,request).unwrap_or_else(|e|Event::Error{code:account::public_error(&e)});
        ws.send(Message::Text(serde_json::to_string(&reply)?)).await?;
        return Ok(());
    }
    if matches!(request,Request::CreateLink{..}|Request::RevokeLink{..}){
        if let Err(e)=browser::share_control(&mut ws,&state,&account,request).await {
            ws.send(Message::Text(serde_json::to_string(&Event::Error{code:account::public_error(&e)})?)).await?;
        }
        let _=ws.close(None).await;return Ok(());
    }
    // Authenticated metadata only: a probe never joins a room, consumes a host
    // session or wakes its desktop/capture/pairing paths.
    if let Request::Probe{version,devices}=&request {
        let mut online=state.presence(*version,devices)?;
        let allowed = account.targets()?; online.retain(|id| allowed.contains(id));
        ws.send(Message::Text(serde_json::to_string(&Event::Presence{online})?.into())).await?;
        let _=ws.close(None).await;
        return Ok(());
    }
    if let Request::Directory{version}=request {
        let mut devices=state.directory(version)?;
        let allowed = account.targets()?; devices.retain(|item| allowed.contains(&item.device));
        ws.send(Message::Text(serde_json::to_string(&Event::Directory{devices})?.into())).await?;
        let _=ws.close(None).await;return Ok(());
    }
    let (tx, mut rx) = mpsc::channel(16);
    let assisted = matches!(request, Request::JoinAssist { .. });
    let member = match state.register(request, tx, &account,&login) {
        Ok(member) => member,
        Err(error) => {
            ws.send(Message::Text(
                serde_json::to_string(&Event::Error {
                    code: account::public_error(&error),
                })?
                .into(),
            ))
            .await?;
            return Ok(());
        }
    };
    pump(ws,state,member,rx,Some((account,assisted)),None).await
}

async fn pump<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut ws:tokio_tungstenite::WebSocketStream<S>,state:State,member:Membership,mut rx:mpsc::Receiver<Event>,
    account: Option<(account::Binding,bool)>,mut cancelled:Option<watch::Receiver<bool>>,
)->Result<()> {
    let guard = MemberGuard { state, member };
    let mut recheck = interval(Duration::from_secs(1));
    let mut heartbeat = interval(Duration::from_secs(10));
    let mut seen = tokio::time::Instant::now();
    let mut signals = 0usize;
    let mut signal_window = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _=async { if let Some(stop)=&mut cancelled{let _=stop.wait_for(|v|*v).await;}else{std::future::pending::<()>().await;} }=>break,
            _=recheck.tick()=>{
                ensure!(guard.state.contains_member(&guard.member), "retired account route");
                if let Some((binding,assisted))=&account {binding.check_member(&guard.member,*assisted)?;}
                ensure!(cancelled.as_ref().is_none_or(|stop| !*stop.borrow()),"guest grant ended");
            },
            _=heartbeat.tick()=>{
                ensure!(seen.elapsed()<Duration::from_secs(35),"signaling heartbeat timed out");
                timeout(Duration::from_secs(5), ws.send(Message::Ping(Vec::new()))).await??;
            },
            Some(event)=rx.recv()=>{
                if let Some((binding,assisted))=&account {binding.check_member(&guard.member,*assisted)?;}
                ensure!(cancelled.as_ref().is_none_or(|stop| !*stop.borrow()),"guest grant ended");
                timeout(Duration::from_secs(5), ws.send(Message::Text(serde_json::to_string(&event)?))).await??;
            },
            message=ws.next()=>{
                let message=message.context("signaling disconnected")??;seen=tokio::time::Instant::now();
                match message {
                    Message::Text(text)=>{
                        if signal_window.elapsed()>=Duration::from_secs(1){signals=0;signal_window=tokio::time::Instant::now();}
                        signals+=1;ensure!(signals<=32,"signaling negotiation limit exceeded");
                        let request=serde_json::from_str::<Request>(&text).map_err(|_|anyhow::anyhow!("invalid signal"))?;
                        let leave=matches!(request,Request::Leave{..});
                        if let Some((binding,assisted))=&account {binding.check_member(&guard.member,*assisted)?;}
                ensure!(cancelled.as_ref().is_none_or(|stop| !*stop.borrow()),"guest grant ended");
                        guard.state.route(&guard.member,request)?;
                        if leave && matches!(guard.member,Membership::Viewer{..}) {break;}
                    },
                    Message::Ping(payload)=>ws.send(Message::Pong(payload)).await?,
                    Message::Pong(_)=>{},Message::Close(_)=>break,
                    _=>anyhow::bail!("unsupported signaling message"),
                }
            }
        }
    }
    let _ = ws.close(None).await;
    Ok(())
}

#[cfg(test)]
mod account_tests;

#[cfg(test)]
mod web_tests;

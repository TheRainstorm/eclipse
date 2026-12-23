//! IP rendezvous targets one local device. Device proof, media grants
//! and cancellation use the same end-to-end bootstrap as account signaling.
mod client;
mod tls;
mod wire;
use crate::{
    native,
    native_discovery::ServerInfo,
    native_lan_store::{self as store, Identity},
};
use anyhow::{ensure, Context, Result};
pub use client::{
    connect, connect_device, connect_with_udp_range, inspect, pair, pair_with_udp_range,
    verify_address, DeviceConnection, Found, MediaSession,
};
pub(crate) use client::{connect_device_with_udp_range, connect_route, connect_tunnel_route};
use crate::stream_ports::UdpRange;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot, watch, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::handshake::server::{Request, Response},
};
const IO_WAIT: Duration = Duration::from_secs(5);
pub type PairingRequest = crate::device_auth::PairRequest;
pub struct ClientInfo {
    pub id: String,
    pub name: String,
}
pub enum Event {
    Pairing(PairingRequest),
    PairingEnded(String),
    Warning(String),
    SessionStarted {
        id: String,
        client: String,
    },
    SessionProgress {
        id: String,
        status: native::HostStatus,
    },
    SessionEnded(String),
}
#[derive(Clone, Debug)]
pub enum Status {
    Starting,
    Listening {
        address: SocketAddr,
        id: String,
        fingerprint: String,
    },
    Stopped,
}
#[derive(Clone)]
pub struct Config {
    pub video_policy: Option<crate::native_quality::Policy>,
    pub codec: native::VideoCodec,
    pub rate_control: uu_media::encoder::RateControl,
    pub name: String,
    pub bind: SocketAddr,
    pub discovery_bind: Option<SocketAddr>,
    pub data_dir: PathBuf,
    pub source: native::CaptureSource,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub encoder: native::EncoderPreference,
    pub encoder_tuning: uu_media::encoder::Tuning,
    pub allow_input: bool,
    pub audio: Option<native::AudioSource>,
    /// An explicitly permitted backend, created afresh for each session. The
    /// GUI dispatches OS initialization back to its authorized main thread.
    pub clipboard: Option<ClipboardFactory>,
}
pub type ClipboardFactory =
    Arc<dyn Fn(&str) -> Result<Arc<crate::clipboard::Clipboard>> + Send + Sync>;

struct State {
    tailnet: Option<crate::tailscale::Bridge>,
    access: Arc<crate::shared_host::Access>,
    config: Config,
    udp_range: UdpRange,
    info: ServerInfo,
    acceptor: TlsAcceptor,
    events: mpsc::UnboundedSender<Event>,
    active: Mutex<std::collections::HashMap<String, watch::Sender<bool>>>,
    stop: watch::Receiver<bool>,
    policy: Policy,
}
#[derive(Clone)]
pub struct Handle {
    state: Arc<State>,
}
impl Handle {
    pub fn server_id(&self) -> &str {
        &self.state.info.id
    }
    pub fn allow_pairing(&self) {
        self.state.access.pairing.open();
    }
    pub fn close_pairing(&self) {
        self.state.access.pairing.close();
    }
    pub fn clients(&self) -> Vec<ClientInfo> {
        self.state
            .access
            .store
            .peers()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.inbound.is_some() && !p.revoked)
            .map(|p| ClientInfo {
                id: p.device.id(),
                name: p.device.name,
            })
            .collect()
    }
    pub fn revoke(&self, id: &str) -> Result<()> {
        self.state.access.revoke(id)
    }
    pub fn stop_session(&self) {
        for stop in self.state.active.lock().unwrap().values() {
            stop.send_replace(true);
        }
    }
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    allowed_origins: Vec<String>,
    allow_lan_ws: bool,
}
fn web_policy(dir: &Path) -> Result<Policy> {
    let Some(bytes) = tls::configured_file(&dir.join("wss.yaml"), 16 * 1024, false)? else {
        return Ok(Policy::default());
    };
    let policy: Policy = crate::config_file::from_yaml(&bytes)?;
    ensure!(
        policy.allowed_origins.len() <= 16,
        "too many IP WSS origins"
    );
    for origin in &policy.allowed_origins {
        let url = url::Url::parse(origin)?;
        ensure!(
            url.scheme() == "https" && url.origin().ascii_serialization() == *origin,
            "use an exact HTTPS origin"
        );
    }
    ensure!(
        !policy.allow_lan_ws || !policy.allowed_origins.is_empty(),
        "LAN WS requires at least one exact HTTPS origin"
    );
    Ok(policy)
}
enum Network {
    System { dual_stack: bool },
    Embedded(crate::tailscale::Bridge),
}
enum Incoming {
    System(TcpListener, Option<TcpListener>),
    Embedded(crate::tailscale::Listener),
}
impl Incoming {
    fn address(&self) -> std::io::Result<SocketAddr> {
        match self {
            Self::System(listener, _) => listener.local_addr(),
            Self::Embedded(listener) => Ok(listener.local),
        }
    }
    async fn accept(&mut self) -> std::io::Result<(TcpStream,SocketAddr,SocketAddr)> {
        let (socket,peer) = match self {
            Self::Embedded(listener) => return listener.accept().await,
            Self::System(ipv4,Some(ipv6)) => tokio::select! {
                accepted=ipv4.accept()=>accepted?,
                accepted=ipv6.accept()=>accepted?,
            },
            Self::System(ipv4,None) => ipv4.accept().await?,
        };
        let local = socket.local_addr()?;
        Ok((socket,local,peer))
    }
}

pub struct Server {
    incoming: Incoming,
    discovery: Option<UdpSocket>,
    state: Arc<State>,
    requests: Option<mpsc::UnboundedReceiver<PairingRequest>>,
}
impl Server {
    pub async fn bind(
        config: Config,
        stop: watch::Receiver<bool>,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<(Self, Handle)> {
        Self::bind_with_udp_range(config, stop, events, UdpRange::default()).await
    }
    pub async fn bind_with_udp_range(
        config: Config,
        stop: watch::Receiver<bool>,
        events: mpsc::UnboundedSender<Event>,
        udp_range: UdpRange,
    ) -> Result<(Self, Handle)> {
        Self::bind_inner(config, stop, events, None, Network::System{dual_stack:false}, udp_range).await
    }
    pub async fn bind_with_access(
        config: Config,
        stop: watch::Receiver<bool>,
        events: mpsc::UnboundedSender<Event>,
        access: Arc<crate::shared_host::Access>,
    ) -> Result<(Self, Handle)> {
        Self::bind_inner(config, stop, events, Some(access), Network::System{dual_stack:false}, UdpRange::default()).await
    }
    /// The unified host always serves IPv4 and optionally IPv6 with one identity,
    /// grants, admission limits and session owner. Explicit CLI binds stay local
    /// to the requested interface and family.
    pub(crate) async fn bind_all_interfaces(
        config: Config,
        stop: watch::Receiver<bool>,
        events: mpsc::UnboundedSender<Event>,
        access: Arc<crate::shared_host::Access>,
        ipv6: bool,
        udp_range: UdpRange,
    ) -> Result<(Self, Handle)> {
        ensure!(
            config.bind.ip() == IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            "shared IP host requires the IPv4 wildcard address"
        );
        Self::bind_inner(config, stop, events, Some(access), Network::System{dual_stack:ipv6}, udp_range).await
    }
    pub(crate) async fn bind_tailnet(
        mut config: Config,
        stop: watch::Receiver<bool>,
        events: mpsc::UnboundedSender<Event>,
        access: Arc<crate::shared_host::Access>,
        bridge: crate::tailscale::Bridge,
        udp_range: UdpRange,
    ) -> Result<(Self,Handle)> {
        config.discovery_bind = None;
        Self::bind_inner(config,stop,events,Some(access),Network::Embedded(bridge),udp_range).await
    }
    async fn bind_inner(
        config: Config,
        stop: watch::Receiver<bool>,
        events: mpsc::UnboundedSender<Event>,
        access: Option<Arc<crate::shared_host::Access>>,
        network: Network,
        udp_range: UdpRange,
    ) -> Result<(Self, Handle)> {
        udp_range.validate()?;
        ensure!(
            !config.bind.ip().is_multicast(),
            "invalid LAN listen address"
        );
        native::SharingConfig {
            encoder_tuning: config.encoder_tuning,
            session: None,
            video_policy: config.video_policy.clone(),
            codec: config.codec,
            rate_control: config.rate_control,
            source: config.source.clone(),
            fps: config.fps,
            bitrate_kbps: config.bitrate_kbps,
            encoder: config.encoder,
            session_limit: None,
            allow_input: config.allow_input,
            audio: config.audio,
            clipboard: None,
        }
        .validate()?;
        let identity = Identity::open(&config.data_dir.join("server-identity.json"))?;
        let (acceptor, certificate) = tls::acceptor(&config.data_dir, &identity)?;
        let policy = web_policy(&config.data_dir)?;
        let (incoming,tailnet) = match network {
            Network::Embedded(bridge) => {
                let listener = crate::tailscale::Listener::bind(bridge.clone(),config.bind.port()).await?;
                (Incoming::Embedded(listener),Some(bridge))
            }
            Network::System { dual_stack } => {
                let listener = crate::listen_socket::tcp(config.bind).with_context(|| {
                    uu_i18n::format!(
                        "无法监听共享端口 TCP {}；端口可能已被占用或没有监听权限，请更换服务端口后重试",
                        config.bind.port()
                    )
                })?;
                let ipv6_listener = if dual_stack {
                    let port = listener.local_addr()?.port();
                    Some(
                        crate::listen_socket::tcp((std::net::Ipv6Addr::UNSPECIFIED, port).into())
                            .with_context(|| {
                                uu_i18n::format!(
                                    "无法监听 IPv6 共享端口 TCP {port}；请检查系统 IPv6 支持及端口占用"
                                )
                            })?,
                    )
                } else {
                    None
                };
                (Incoming::System(listener,ipv6_listener),None)
            }
        };
        let info = ServerInfo {
            id: identity.id.clone(),
            name: config.name.clone(),
            port: incoming.address()?.port(),
            fingerprint: hex::encode(Sha256::digest(&certificate)),
        };
        info.validate()?;
        let discovery = if let Some(address) = config.discovery_bind {
            match crate::listen_socket::udp(address) {
                Ok(socket) => Some(socket),
                Err(error) => {
                    let _ = events.send(Event::Warning(
                        uu_i18n::format!("局域网发现端口 UDP {} 不可用：{error}。自动发现已停用，仍可通过 IP:{} 连接；停止共享后可修改发现端口", address.port(), info.port),
                    ));
                    None
                }
            }
        } else {
            None
        };
        let mut requests = None;
        let access = match access {
            Some(access) => access,
            None => {
                let (tx, rx) = mpsc::unbounded_channel();
                requests = Some(rx);
                Arc::new(crate::shared_host::Access {
                    store: crate::device_trust::TrustStore::open(
                        config.data_dir.join("device-trust"),
                    )?,
                    name: config.name.clone(),
                    pairing: Arc::new(crate::device_auth::PairingControl::new(tx)),
                    sessions: Arc::default(),
                })
            }
        };
        let state = Arc::new(State {
            tailnet,
            access,
            config,
            udp_range,
            info,
            acceptor,
            events,
            active: Mutex::default(),
            stop,
            policy,
        });
        let handle = Handle {
            state: state.clone(),
        };
        Ok((
            Self {
                incoming,
                discovery,
                requests,
                state,
            },
            handle,
        ))
    }
    pub fn address(&self) -> Result<SocketAddr> {
        Ok(self.incoming.address()?)
    }
    pub fn status(&self) -> Result<Status> {
        Ok(Status::Listening {
            address: self.address()?,
            id: self.state.info.id.clone(),
            fingerprint: self.state.info.fingerprint.clone(),
        })
    }
    pub async fn run(mut self) -> Result<()> {
        let mut stop = self.state.stop.clone();
        let mut clients = JoinSet::new();
        let permits = Arc::new(Semaphore::new(8));
        let discovery = self.discovery.take().map(|socket| {
            tokio::spawn(crate::native_discovery::respond(
                socket,
                self.state.info.clone(),
                stop.clone(),
            ))
        });
        let mut attempts = std::collections::HashMap::<IpAddr, (Instant, u32)>::new();
        let mut requests = self.requests.take();
        let mut failure = None;
        loop {
            if *stop.borrow() {
                break;
            }
            tokio::select! {
                _=stop.changed()=>break,
                accepted=self.incoming.accept()=>{
                    let (socket,local,address)=match accepted {
                        Ok(accepted)=>accepted,
                        Err(error)=>{failure=Some(error);break;}
                    };
                    let Ok(permit)=permits.clone().try_acquire_owned()else{continue};
                    let now=Instant::now();attempts.retain(|_,(t,_)|t.elapsed()<Duration::from_secs(60));
                    if attempts.len()>=64&&!attempts.contains_key(&address.ip()){continue}
                    let entry=attempts.entry(address.ip()).or_insert((now,0));if entry.1>=64{continue}entry.1+=1;
                    let state=self.state.clone();clients.spawn(async move{
                        if let Err(error)=handle_socket(socket,local,address,state,permit).await{tracing::debug!(%error,"IP signaling client ended");}
                    });
                }
                request=async{requests.as_mut().unwrap().recv().await},if requests.is_some()=>if let Some(request)=request {
                    let mut status=request.status.clone();let id=request.id.clone();let events=self.state.events.clone();
                    if events.send(Event::Pairing(request)).is_ok(){clients.spawn(async move{
                        let _=status.wait_for(|s|matches!(s,crate::device_auth::PairStatus::Paired|crate::device_auth::PairStatus::Failed)).await;
                        let _=events.send(Event::PairingEnded(id));
                    });}
                }else{requests=None;},
                _=clients.join_next(),if !clients.is_empty()=>{},
            }
        }
        for s in self.state.active.lock().unwrap().values() {
            s.send_replace(true);
        }
        let _ = timeout(Duration::from_secs(8), async {
            while clients.join_next().await.is_some() {}
        })
        .await;
        clients.shutdown().await;
        if let Some(task) = discovery {
            task.abort();
            let _ = task.await;
        }
        if let Some(error)=failure {return Err(error.into());}
        Ok(())
    }
}
struct RouteGuard {
    state: Arc<State>,
    id: String,
    admitted: bool,
}
impl Drop for RouteGuard {
    fn drop(&mut self) {
        self.state.active.lock().unwrap().remove(&self.id);
        if self.admitted {
            let _ = self.state.events.send(Event::SessionEnded(self.id.clone()));
        }
    }
}
async fn handle_socket(
    socket: TcpStream,
    local: SocketAddr,
    peer: SocketAddr,
    state: Arc<State>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    socket.set_nodelay(true)?;
    if state.tailnet.is_none() && state.policy.allow_lan_ws && local_pair(local.ip(), peer.ip()) {
        // WebSocket handshakes start with GET. Peeking leaves the bytes for
        // the selected handshake and keeps TLS on the same listening port.
        let mut first = [0];
        ensure!(timeout(IO_WAIT, socket.peek(&mut first)).await?? == 1, "IP socket closed");
        if first[0] == b'G' {
            return serve_socket(socket, state, permit, local, peer, true).await;
        }
    }
    let tls = timeout(IO_WAIT, state.acceptor.accept(socket)).await??;
    serve_socket(tls, state, permit, local, peer, false).await
}

fn local_pair(local: IpAddr, peer: IpAddr) -> bool {
    let lan = |ip| match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => v6.is_unique_local(),
    };
    (local.is_loopback() && peer.is_loopback()) || (lan(local) && lan(peer))
}

async fn serve_socket<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
    stream: S,
    state: Arc<State>,
    permit: tokio::sync::OwnedSemaphorePermit,
    local: SocketAddr,
    peer: SocketAddr,
    cleartext: bool,
) -> Result<()> {
    let mut browser = false;
    let local_authority = local.to_string();
    let local_origin = format!("https://{local_authority}");
    let callback = |req: &Request, response: Response| {
        let origin = req.headers().get("origin");
        let host = req.headers().get("host").and_then(|v| v.to_str().ok());
        let allowed = if cleartext {
            let literal = host.and_then(|h| url::Url::parse(&format!("ws://{h}")).ok())
                .is_some_and(|u| {
                    u.username().is_empty() && u.password().is_none()
                        && u.path() == "/" && u.query().is_none() && u.fragment().is_none()
                        && u.port_or_known_default() == Some(local.port())
                        && match u.host() {
                            Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip) == local.ip(),
                            Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip) == local.ip(),
                            _ => false,
                        }
                });
            literal && origin.and_then(|o| o.to_str().ok())
                .is_some_and(|o| state.policy.allowed_origins.iter().any(|allowed| allowed == o))
        } else {
            origin.is_none() || origin.and_then(|o| o.to_str().ok()).is_some_and(|o| {
                (o == local_origin && host == Some(local_authority.as_str()))
                    || state.policy.allowed_origins.iter().any(|allowed| allowed == o)
            })
        };
        if req.uri().path_and_query().map(|p| p.as_str()) != Some(wire::PATH)
            || !allowed
            || host.is_none()
            || req.headers().get_all("origin").iter().count() > 1
            || req.headers().get_all("host").iter().count() != 1
        {
            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(403)
                .body(Some("forbidden".into()))
                .unwrap());
        }
        browser = origin.is_some();
        Ok(response)
    };
    let mut ws = timeout(
        IO_WAIT,
        accept_hdr_async_with_config(stream, callback, Some(wire::limits())),
    )
    .await??;
    let card = state.access.store.card(&state.access.name);
    let pair_only = match timeout(IO_WAIT, wire::receive::<_, wire::First>(&mut ws, 4096)).await?? {
        wire::First::Info { version: 1 } => {
            wire::send(
                &mut ws,
                &wire::Welcome::Info {
                    version: 1,
                    server: state.info.clone(),
                    device: card,
                    pairing_open: state.access.pairing.is_open(),
                },
            )
            .await?;
            let _ = timeout(IO_WAIT, ws.close(None)).await;
            return Ok(());
        }
        wire::First::Join {
            version: 2,
            device,
            pair_only,
        } if device == card.id() => pair_only,
        _ => {
            wire::send(
                &mut ws,
                &wire::Welcome::Error {
                    code: "invalid_request".into(),
                },
            )
            .await?;
            return Ok(());
        }
    };
    let id = uuid::Uuid::new_v4().to_string();
    wire::send(
        &mut ws,
        &wire::Welcome::Session {
            session: id.clone(),
            stun: vec![],
            turn: vec![],
        },
    )
    .await?;
    let route = crate::direct_ice::IpRoute {
        local: local.ip(),
        peer: peer.ip(),
        browser,
        pair_only,
        cleartext,
    };
    let mut connection = wire::connection(ws, id.clone(), route, state.udp_range, true);
    connection.ice.tailnet = state.tailnet.clone();
    let (cancel, rx) = watch::channel(false);
    state
        .active
        .lock()
        .unwrap()
        .insert(id.clone(), cancel.clone());
    let mut guard = RouteGuard {
        state: state.clone(),
        id: id.clone(),
        admitted: false,
    };
    let c = &state.config;
    let config = native::SharingConfig {
        encoder_tuning: c.encoder_tuning,
        session: None,
        video_policy: c.video_policy.clone(),
        codec: c.codec,
        rate_control: c.rate_control,
        source: c.source.clone(),
        fps: c.fps,
        bitrate_kbps: c.bitrate_kbps,
        encoder: c.encoder,
        session_limit: None,
        allow_input: c.allow_input,
        audio: c.audio,
        clipboard: None,
    };
    let (phase, mut status) = watch::channel(native::HostStatus::Starting);
    let (admitted, receipt) = oneshot::channel();
    let serve = crate::device_internet::serve_ip_connection(
        connection,
        config,
        &state.access,
        rx,
        Some(phase),
        c.clipboard.clone(),
        permit,
        admitted,
    );
    tokio::pin!(serve, receipt);
    let mut awaiting = true;
    let mut shutdown = state.stop.clone();
    loop {
        tokio::select! {
            result=&mut serve=>return result.map(|_|()),
            _=async{let _=shutdown.wait_for(|s|*s).await;}=>{cancel.send_replace(true);return serve.await.map(|_|());}
            result=&mut receipt,if awaiting=>{awaiting=false;if let Ok(client)=result{guard.admitted=true;let _=state.events.send(Event::SessionStarted{id:id.clone(),client});}},
            Ok(())=status.changed()=>{let _=state.events.send(Event::SessionProgress{id:id.clone(),status:status.borrow_and_update().clone()});},
        }
    }
}

pub(crate) fn browser_candidates(sdp: &str, peer: IpAddr) -> Result<String> {
    ensure!(sdp.len() <= 256 * 1024, "oversized IP SDP");
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.lines() {
        if let Some(value) = line.strip_prefix("a=candidate:") {
            let f: Vec<_> = value.split_whitespace().collect();
            ensure!(f.len() >= 8 && f[6] == "typ", "invalid ICE candidate");
            if f[1] != "1" || !f[2].eq_ignore_ascii_case("udp") || f[7] != "host" {
                continue;
            }
            if let Ok(ip) = f[4].parse::<IpAddr>() {
                if ip.is_ipv4() != peer.is_ipv4() {
                    continue;
                }
                ensure!(
                    !ip.is_unspecified() && !ip.is_multicast(),
                    "invalid ICE host address"
                );
            } else {
                ensure!(
                    f[4].len() <= 253
                        && f[4].to_ascii_lowercase().ends_with(".local")
                        && f[4]
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'),
                    "invalid ICE host name"
                );
            }
            out += &format!(
                "a=candidate:{} 1 udp {} {peer} {} typ host\r\n",
                f[0], f[3], f[5]
            );
        } else {
            out += line;
            out += "\r\n";
        }
    }
    Ok(out)
}
#[cfg(test)]
#[path = "native_lan_tests.rs"]
mod tests;

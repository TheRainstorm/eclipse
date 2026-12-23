use super::*;
use crate::{
    device_auth::{AuthIo, PairingDisplay},
    device_channel::Bootstrap,
    device_trust::{PublicDevice, TrustStore},
    direct_ice::{InternetIce, IpRoute},
    media::{FrameSender, MediaStats},
};
use tokio_tungstenite::{client_async_with_config, WebSocketStream};
type Client = WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;
pub struct Found {
    pub info: ServerInfo,
    pub address: SocketAddr,
    pub certificate: Vec<u8>,
    pub pairing_open: bool,
    pub device: PublicDevice,
}
async fn dial(endpoint: &str, tailnet: Option<&crate::tailscale::Authority>) -> Result<(TcpStream, SocketAddr, SocketAddr)> {
    if let Some(node) = tailnet {
        let (stream, endpoints) = node.connect().await?;
        Ok((stream, endpoints.local, endpoints.peer))
    } else {
        let stream = TcpStream::connect(endpoint).await?;
        let pair = (stream.local_addr()?, stream.peer_addr()?);
        Ok((stream, pair.0, pair.1))
    }
}

async fn open((socket, local, address): (TcpStream, SocketAddr, SocketAddr), certificate: &[u8]) -> Result<(Client, IpRoute)> {
    let stream = tls::pinned(socket, certificate).await?;
    let route = IpRoute {
        local: local.ip(),
        peer: address.ip(),
        browser: false,
        pair_only: false,
        cleartext: false,
    };
    let (ws, _) = client_async_with_config(
        format!("wss://{address}{}", wire::PATH),
        stream,
        Some(wire::limits()),
    )
    .await?;
    Ok((ws, route))
}
// Preserve the address and phase-specific advice through the WSS migration;
// GUI callers retain the error after the connection worker exits.
async fn bounded_endpoint<T>(
    endpoint: &str,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    timeout(IO_WAIT, operation)
        .await
        .with_context(|| uu_i18n::format!("检查设备 {endpoint} 超时（5 秒）；请确认目标已启用共享、TCP 服务端口与路由及防火墙允许连接"))?
        .map_err(|error| anyhow::anyhow!("{}: {error:#}", uu_i18n::format!("无法连接 {endpoint}；请确认目标已启用共享、服务端口正确，并允许防火墙 TCP 入站连接")))
}
async fn inspect_pinned(endpoint: &str, pin: Option<&[u8]>) -> Result<Found> {
    inspect_route(endpoint, pin, None).await
}
async fn inspect_route(endpoint: &str, pin: Option<&[u8]>, tailnet: Option<&crate::tailscale::Authority>) -> Result<Found> {
    let endpoint = crate::native_discovery::endpoint(endpoint)?;
    bounded_endpoint(&endpoint, async {
        let (socket, certificate) = match pin {
            Some(cert) => (dial(&endpoint,tailnet).await?, cert.to_vec()),
            None => {
                let (stream,_,address) = dial(&endpoint,tailnet).await?;
                let cert = tls::observe(stream).await?;
                (dial(&address.to_string(),tailnet).await?, cert)
            }
        };
        let address = socket.2;
        let (mut ws, _) = open(socket, &certificate).await?;
        wire::send(&mut ws, &wire::First::Info { version: 1 }).await?;
        let wire::Welcome::Info {
            version: 1,
            server,
            device,
            pairing_open,
        } = wire::receive(&mut ws, 16 * 1024).await?
        else {
            anyhow::bail!("unexpected IP host information")
        };
        server.validate()?;
        device.validate()?;
        ensure!(
            server.fingerprint == hex::encode(Sha256::digest(&certificate)),
            "IP server certificate does not match its reported fingerprint"
        );
        Ok(Found {
            info: server,
            address,
            certificate,
            pairing_open,
            device,
        })
    })
    .await
}
pub async fn inspect(endpoint: &str) -> Result<Found> {
    inspect_pinned(endpoint, None).await
}

fn remembered_pin(store: &TrustStore, id: &str, write: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
    ensure!(
        id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid pinned IP device ID"
    );
    let path = store.directory().join(format!("ip-cert-{id}.der"));
    let _lock = TrustStore::lock_at(store.directory())?;
    if path.try_exists()? {
        let bytes = crate::device_trust::read_private(&path)?;
        ensure!(
            bytes.len() <= 8192 && write.is_none_or(|new| new == bytes.as_slice()),
            "paired device IP certificate changed"
        );
        Ok(Some(bytes.to_vec()))
    } else {
        if let Some(cert) = write {
            crate::private_file::write_atomic(&path, cert)?;
        }
        Ok(None)
    }
}

pub struct MediaSession {
    tailscale: bool,
    peer: PublicDevice,
    bootstrap: Bootstrap,
    ice: InternetIce,
    address: SocketAddr,
}
impl MediaSession {
    pub fn address(&self) -> SocketAddr {
        self.address
    }
    pub async fn view(
        mut self,
        frames: FrameSender,
        stats: Arc<MediaStats>,
        stop: watch::Receiver<bool>,
        input: Option<crate::native_input::NativeInputReceiver>,
    ) -> Result<()> {
        stats.native_progress.authenticated_host(self.peer);
        stats.connection.set_service(if self.tailscale {"Tailscale"} else {uu_i18n::text("IP 直连")});
        let result =
            native::view_direct(&mut self.bootstrap, &self.ice, frames, stats, stop, input).await;
        self.bootstrap.close().await;
        result
    }
}
pub struct DeviceConnection {
    pub media: Option<MediaSession>,
    pub peer: PublicDevice,
    pub found: Found,
}
pub async fn connect_device(
    endpoint: &str,
    store: &TrustStore,
    name: &str,
    expected: Option<&str>,
    old: Option<&store::Device>,
    media: bool,
    display: &PairingDisplay,
) -> Result<DeviceConnection> {
    connect_device_with_udp_range(endpoint, store, name, expected, old, media, display, Default::default()).await
}

pub(crate) async fn connect_device_with_udp_range(
    endpoint: &str,
    store: &TrustStore,
    name: &str,
    expected: Option<&str>,
    old: Option<&store::Device>,
    media: bool,
    display: &PairingDisplay,
    udp_range: crate::stream_ports::UdpRange,
) -> Result<DeviceConnection> {
    connect_route(endpoint,store,name,expected,old,media,display,udp_range,None).await
}

pub(crate) async fn connect_route(
    endpoint:&str, store:&TrustStore, name:&str, expected:Option<&str>,
    old:Option<&store::Device>, media:bool, display:&PairingDisplay,
    udp_range:crate::stream_ports::UdpRange, tailnet:Option<&crate::tailscale::Authority>,
) -> Result<DeviceConnection> {
    udp_range.validate()?;
    let pin = expected
        .map(|id| remembered_pin(store, id, None))
        .transpose()?
        .flatten();
    let cert = old.map(|d| d.certificate.as_slice()).or(pin.as_deref());
    let found = inspect_route(endpoint, cert, tailnet).await?;
    let device = found.device.id();
    ensure!(
        expected.is_none_or(|id| device == id)
            && old.is_none_or(
                |d| d.id == found.info.id && d.peer_id.as_ref().is_none_or(|id| id == &device)
            ),
        "IP host identity changed"
    );
    if let Some(pin) = remembered_pin(store, &device, None)? {
        ensure!(
            pin == found.certificate,
            "paired device IP certificate changed"
        );
    }
    let (mut ws, mut route) = bounded_endpoint(endpoint, async {
        open(dial(&found.address.to_string(),tailnet).await?, &found.certificate).await
    })
    .await?;
    route.pair_only = !media;
    let reply = bounded_endpoint(endpoint, async {
        wire::send(
            &mut ws,
            &wire::First::Join {
                version: 2,
                device: device.clone(),
                pair_only: !media,
            },
        )
        .await?;
        wire::receive(&mut ws, 4096).await
    })
    .await?;
    let wire::Welcome::Session {
        session,
        stun,
        turn,
    } = reply
    else {
        anyhow::bail!("IP host refused rendezvous")
    };
    ensure!(
        uuid::Uuid::parse_str(&session).is_ok() && stun.is_empty() && turn.is_empty(),
        "invalid IP rendezvous response"
    );
    let mut connection = wire::connection(ws, session, route, udp_range, false);
    connection.ice.tailnet = tailnet.and_then(|node|node.bridge.clone());
    let ice = connection.ice.clone();
    let mut bootstrap = Bootstrap::viewer(connection).await?;
    let result = async {
        let authorized = crate::device_auth::client(
            &mut bootstrap.io,
            store,
            name,
            &bootstrap.binding,
            Some(&device),
            false,
            display,
        )
        .await?;
        remembered_pin(store, &authorized.device.id(), Some(&found.certificate))?;
        if media {
            bootstrap.ready(false).await?;
        } else {
            ensure!(
                AuthIo::receive(&mut bootstrap.io).await? == serde_json::json!({"stage":"paired"}),
                "missing IP pairing receipt"
            );
            AuthIo::send(&mut bootstrap.io, serde_json::json!({"stage":"paired-ack"})).await?;
        }
        Ok::<_, anyhow::Error>(authorized.device)
    }
    .await;
    let peer = match result {
        Ok(peer) => peer,
        Err(e) => {
            bootstrap.close().await;
            return Err(e);
        }
    };
    let session = if media {
        Some(MediaSession {
            tailscale: tailnet.is_some(),
            peer: peer.clone(),
            bootstrap,
            ice,
            address: found.address,
        })
    } else {
        bootstrap.close().await;
        None
    };
    Ok(DeviceConnection {
        media: session,
        peer,
        found,
    })
}
pub(crate) async fn connect_tunnel_route(
    endpoint: &str,
    store: &TrustStore,
    name: &str,
    expected: Option<&str>,
    legacy: Option<&store::Device>,
    udp_range: crate::stream_ports::UdpRange,
    tailnet: Option<&crate::tailscale::Authority>,
) -> Result<Bootstrap> {
    let found = inspect_route(endpoint, legacy.map(|d| d.certificate.as_slice()), tailnet).await?;
    let device = found.device.id();
    ensure!(
        expected.is_none_or(|id| id == device),
        "IP host identity does not match the saved device"
    );
    ensure!(
        store.peer(&device)?.is_some_and(|p| !p.revoked),
        "{}",
        uu_i18n::text("设备尚未完成配对，无法自动建立后台端口转发")
    );
    if let Some(pin) = remembered_pin(store, &device, None)? {
        ensure!(
            pin == found.certificate,
            "paired device IP certificate changed"
        );
    }
    let (mut ws, mut route) = bounded_endpoint(endpoint, async {
        open(dial(&found.address.to_string(), tailnet).await?, &found.certificate).await
    })
    .await?;
    route.pair_only = false;
    let reply = bounded_endpoint(endpoint, async {
        wire::send(
            &mut ws,
            &wire::First::Join {
                version: 2,
                device: device.clone(),
                pair_only: false,
            },
        )
        .await?;
        wire::receive(&mut ws, 4096).await
    })
    .await?;
    let wire::Welcome::Session {
        session,
        stun,
        turn,
    } = reply
    else {
        anyhow::bail!("IP host refused rendezvous")
    };
    ensure!(
        uuid::Uuid::parse_str(&session).is_ok() && stun.is_empty() && turn.is_empty(),
        "invalid IP rendezvous response"
    );
    let mut connection = wire::connection(ws, session, route, udp_range, false);
    connection.ice.tailnet = tailnet.and_then(|node| node.bridge.clone());
    let mut bootstrap = Bootstrap::viewer_with_tunnel(connection, true).await?;
    let display = PairingDisplay::default();
    let result = async {
        let authorized = crate::device_auth::client(
            &mut bootstrap.io,
            store,
            name,
            &bootstrap.binding,
            Some(&device),
            false,
            &display,
        )
        .await?;
        remembered_pin(store, &authorized.device.id(), Some(&found.certificate))?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(e) = result {
        bootstrap.close().await;
        return Err(e);
    }
    Ok(bootstrap)
}

pub async fn pair(
    endpoint: &str,
    trust_dir: &Path,
    name: &str,
    progress: mpsc::UnboundedSender<String>,
) -> Result<store::Device> {
    pair_with_udp_range(endpoint, trust_dir, name, progress, Default::default()).await
}

pub async fn pair_with_udp_range(
    endpoint: &str,
    trust_dir: &Path,
    name: &str,
    progress: mpsc::UnboundedSender<String>,
    udp_range: crate::stream_ports::UdpRange,
) -> Result<store::Device> {
    let store = TrustStore::open(trust_dir)?;
    let display = PairingDisplay::default();
    let run = connect_device_with_udp_range(endpoint, &store, name, None, None, false, &display, udp_range);
    tokio::pin!(run);
    let mut shown = None;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let connected = loop {
        tokio::select! {
            result=&mut run=>break result?,
            _=tick.tick()=>if let Some(code)=display.code(){if shown.as_ref()!=Some(&code){progress.send(code.clone()).map_err(|_|anyhow::anyhow!("pairing UI closed"))?;shown=Some(code);}}
        }
    };
    Ok(store::Device {
        id: connected.found.info.id,
        name: connected.found.info.name,
        endpoint: crate::native_discovery::endpoint(endpoint)?,
        certificate: connected.found.certificate,
        token: vec![],
        peer_id: Some(connected.peer.id()),
    })
}
pub async fn verify_address(device: &store::Device, endpoint: &str) -> Result<store::Device> {
    let found = inspect_pinned(endpoint, Some(&device.certificate)).await?;
    ensure!(
        found.info.id == device.id
            && device
                .peer_id
                .as_ref()
                .is_none_or(|id| id == &found.device.id()),
        "IP host identity changed"
    );
    let mut updated = device.clone();
    updated.endpoint = crate::native_discovery::endpoint(endpoint)?;
    Ok(updated)
}
pub async fn connect(device: &store::Device, trust_dir: &Path) -> Result<MediaSession> {
    connect_with_udp_range(device, trust_dir, Default::default()).await
}

pub async fn connect_with_udp_range(
    device: &store::Device,
    trust_dir: &Path,
    udp_range: crate::stream_ports::UdpRange,
) -> Result<MediaSession> {
    let store = TrustStore::open(trust_dir)?;
    let id = device
        .peer_id
        .as_ref()
        .context("this saved IP device requires a new device pairing")?;
    ensure!(
        store.peer(id)?.is_some_and(|p| !p.revoked),
        "IP device is not paired"
    );
    connect_device_with_udp_range(
        &device.endpoint,
        &store,
        "Eclipse",
        Some(id),
        Some(device),
        true,
        &Default::default(),
        udp_range,
    )
    .await?
    .media
    .context("IP media handshake not completed")
}

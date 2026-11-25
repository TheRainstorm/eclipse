//! Volunteer node. Device presence is a bounded, expiring table in memory.
use super::{
    random, signal, unhex, verify, Datagram, DatagramMode, Inbox, Proof, Token, ATTACH_DOMAIN,
    LEASE, MAX_DATAGRAM, REGISTER_DOMAIN, SIGNAL_PATH,
};
use anyhow::{bail, ensure, Context, Result};
use hmac::{Hmac, Mac};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use sha2::Sha256;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::{oneshot, watch, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{timeout, Instant},
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

const MAX_CONNECTIONS: usize = 128;
const MAX_CALLS: usize = 48;
const MAX_SOURCE_CONNECTIONS: u16 = 12;
const MAX_NEW_TLS_PER_SEC: usize = 96;
const MAX_SOURCE_TLS_PER_SEC: usize = 12;
const MAX_SOURCE_HOSTS: usize = 128;
const MAX_SOURCE_PACKETS: usize = 90;
const UDP_PACKET_BUDGET: usize = 4096;
const MAX_RATE_SOURCES: usize = 16_384;
const COOKIE_PERIOD: u64 = 15;
pub(super) const HANDSHAKE: Duration = Duration::from_secs(4);
const RING_WAIT: Duration = Duration::from_secs(6);
const EXCHANGE: Duration = Duration::from_secs(20);

pub const DEFAULT_ONLINE_LIMIT: usize = 12_000;
pub const DEFAULT_SIGNAL_KIB_PER_SEC: usize = 128;

pub struct Config {
    pub udp_bind: SocketAddr,
    pub signal_bind: SocketAddr,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub max_online: usize,
    pub signal_kib_per_sec: usize,
}

#[derive(Clone, Copy)]
struct Lease {
    endpoint: SocketAddr,
    token: Token,
    renewed: Instant,
}

struct CallEntry {
    inbox: Inbox,
    attach: Option<oneshot::Sender<Attached>>,
}

struct Bucket {
    epoch: Instant,
    used: usize,
}

impl Bucket {
    fn new(now: Instant) -> Self {
        Self {
            epoch: now,
            used: 0,
        }
    }

    fn take(&mut self, now: Instant, amount: usize, limit: usize) -> bool {
        if now.duration_since(self.epoch) >= Duration::from_secs(1) {
            *self = Self::new(now);
        }
        if self.used + amount > limit {
            return false;
        }
        self.used += amount;
        true
    }
}

struct Budget {
    total: Bucket,
    sources: HashMap<IpAddr, Bucket>,
    swept: Instant,
}

fn source(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return ip.into();
            }
            let prefix = u128::from(ip) & (!0_u128 << 64);
            std::net::Ipv6Addr::from(prefix).into()
        }
        _ => ip,
    }
}

impl Budget {
    fn new(now: Instant) -> Self {
        Self {
            total: Bucket::new(now),
            sources: HashMap::new(),
            swept: now,
        }
    }

    fn take(&mut self, ip: IpAddr, now: Instant, total: usize, per_source: usize) -> bool {
        if !self.total.take(now, 1, total) {
            return false;
        }
        if now.duration_since(self.swept) >= Duration::from_secs(1) {
            self.sources
                .retain(|_, bucket| now.duration_since(bucket.epoch) < Duration::from_secs(2));
            self.swept = now;
        }
        let ip = source(ip);
        if self.sources.len() >= MAX_RATE_SOURCES && !self.sources.contains_key(&ip) {
            return false;
        }
        self.sources
            .entry(ip)
            .or_insert_with(|| Bucket::new(now))
            .take(now, 1, per_source)
    }
}

pub(super) struct State {
    started: Instant,
    cookie_key: [u8; 32],
    max_online: usize,
    relay_budget: usize,
    online: Mutex<HashMap<Inbox, Lease>>,
    calls: Mutex<HashMap<Token, CallEntry>>,
    sources: Mutex<HashMap<IpAddr, u16>>,
    bytes: Mutex<Bucket>,
}

impl State {
    pub(super) fn new(max_online: usize, relay_budget: usize) -> Self {
        let now = Instant::now();
        Self {
            started: now,
            cookie_key: random(),
            max_online,
            relay_budget,
            online: Mutex::default(),
            calls: Mutex::default(),
            sources: Mutex::default(),
            bytes: Mutex::new(Bucket::new(now)),
        }
    }

    fn cookie(&self, endpoint: SocketAddr, inbox: Inbox, epoch: u64) -> Token {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.cookie_key).unwrap();
        mac.update(b"eclipse-community-cookie-v1\0");
        mac.update(endpoint.to_string().as_bytes());
        mac.update(&inbox);
        mac.update(&epoch.to_be_bytes());
        mac.finalize().into_bytes()[..16].try_into().unwrap()
    }

    fn registration(
        &self,
        endpoint: SocketAddr,
        request: Datagram,
        now: Instant,
    ) -> Option<Datagram> {
        let epoch = now.duration_since(self.started).as_secs() / COOKIE_PERIOD;
        match request {
            Datagram::Renew { inbox, lease } => {
                let mut online = self.online.lock().unwrap();
                if let Some(saved) = online.get_mut(&inbox).filter(|item| {
                    item.endpoint == endpoint
                        && now.duration_since(item.renewed) < LEASE
                        && bool::from(item.token.ct_eq(&lease))
                }) {
                    saved.renewed = now;
                    Some(Datagram::Registered(saved.token))
                } else {
                    Some(Datagram::Challenge(self.cookie(endpoint, inbox, epoch)))
                }
            }
            Datagram::Register {
                inbox,
                cookie,
                proof,
            } => {
                let current = self.cookie(endpoint, inbox, epoch);
                let previous = self.cookie(endpoint, inbox, epoch.saturating_sub(1));
                if !(bool::from(current.ct_eq(&cookie)) || bool::from(previous.ct_eq(&cookie)))
                    || !verify(&inbox, REGISTER_DOMAIN, &cookie, &proof)
                {
                    return None;
                }
                let mut online = self.online.lock().unwrap();
                let old = online.get(&inbox);
                let ip = source(endpoint.ip());
                if (old.is_none() && online.len() >= self.max_online)
                    || (old.is_none_or(|old| source(old.endpoint.ip()) != ip)
                        && online
                            .values()
                            .filter(|entry| source(entry.endpoint.ip()) == ip)
                            .count()
                            >= MAX_SOURCE_HOSTS)
                {
                    return None;
                }
                let token = old
                    .filter(|entry| {
                        entry.endpoint == endpoint && now.duration_since(entry.renewed) < LEASE
                    })
                    .map_or_else(random, |entry| entry.token);
                online.insert(
                    inbox,
                    Lease {
                        endpoint,
                        token,
                        renewed: now,
                    },
                );
                Some(Datagram::Registered(token))
            }
            _ => None,
        }
    }

    fn lease(&self, inbox: &Inbox) -> Option<Lease> {
        self.online
            .lock()
            .unwrap()
            .get(inbox)
            .copied()
            .filter(|lease| lease.renewed.elapsed() < LEASE)
    }

    fn start_call(self: &Arc<Self>, inbox: Inbox) -> std::result::Result<Call, signal::Reply> {
        self.lease(&inbox).ok_or(signal::Reply::Offline)?;
        let mut calls = self.calls.lock().unwrap();
        if calls.len() >= MAX_CALLS || calls.values().filter(|c| c.inbox == inbox).count() >= 2 {
            return Err(signal::Reply::Busy);
        }
        let mut ticket = random();
        while calls.contains_key(&ticket) {
            ticket = random();
        }
        let (send, receive) = oneshot::channel();
        calls.insert(
            ticket,
            CallEntry {
                inbox,
                attach: Some(send),
            },
        );
        Ok(Call {
            state: self.clone(),
            ticket,
            inbox,
            receive,
        })
    }

    fn attach(&self, ticket: Token, proof: Proof, attached: Attached) -> Result<()> {
        let mut calls = self.calls.lock().unwrap();
        let pending = calls
            .get_mut(&ticket)
            .context("community call has expired")?;
        ensure!(
            verify(&pending.inbox, ATTACH_DOMAIN, &ticket, &proof),
            "invalid community host proof"
        );
        let send = pending
            .attach
            .take()
            .context("community call already attached")?;
        send.send(attached)
            .map_err(|_| anyhow::anyhow!("community viewer left"))
    }

    fn limit_source(self: &Arc<Self>, ip: IpAddr) -> Option<SourceSlot> {
        let ip = source(ip);
        let mut sources = self.sources.lock().unwrap();
        let used = sources.entry(ip).or_default();
        if *used >= MAX_SOURCE_CONNECTIONS {
            return None;
        }
        *used += 1;
        Some(SourceSlot {
            state: self.clone(),
            ip,
        })
    }

    fn permit_payload(&self, bytes: usize) -> Result<()> {
        ensure!(
            self.bytes
                .lock()
                .unwrap()
                .take(Instant::now(), bytes, self.relay_budget),
            "community node signaling bandwidth limit reached"
        );
        Ok(())
    }
}

struct SourceSlot {
    state: Arc<State>,
    ip: IpAddr,
}
impl Drop for SourceSlot {
    fn drop(&mut self) {
        let mut sources = self.state.sources.lock().unwrap();
        if let Some(used) = sources.get_mut(&self.ip) {
            *used -= 1;
            if *used == 0 {
                sources.remove(&self.ip);
            }
        }
    }
}

pub(super) struct Admission {
    _global: OwnedSemaphorePermit,
    _source: SourceSlot,
}

pub(super) struct Connections {
    slots: Arc<Semaphore>,
    attempts: Budget,
    challenges: Budget,
}
impl Connections {
    pub(super) fn new() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            attempts: Budget::new(Instant::now()),
            challenges: Budget::new(Instant::now()),
        }
    }

    pub(super) fn challenge(&mut self, ip: IpAddr) -> bool {
        self.challenges.take(
            ip,
            Instant::now(),
            MAX_NEW_TLS_PER_SEC,
            MAX_SOURCE_TLS_PER_SEC,
        )
    }

    pub(super) fn admit(&mut self, ip: IpAddr, state: &Arc<State>) -> Option<Admission> {
        if !self.attempts.take(
            ip,
            Instant::now(),
            MAX_NEW_TLS_PER_SEC,
            MAX_SOURCE_TLS_PER_SEC,
        ) {
            return None;
        }
        Some(Admission {
            _global: self.slots.clone().try_acquire_owned().ok()?,
            _source: state.limit_source(ip)?,
        })
    }
}

struct Attached {
    socket: signal::Socket,
    _admission: Admission,
}

struct Call {
    state: Arc<State>,
    ticket: Token,
    inbox: Inbox,
    receive: oneshot::Receiver<Attached>,
}

impl Call {
    async fn notify(&mut self, udp: &UdpSocket, mode: DatagramMode) -> Result<Attached> {
        for _ in 0..3 {
            let lease = self
                .state
                .lease(&self.inbox)
                .context("community host went offline")?;
            let ring = Datagram::Ring {
                lease: lease.token,
                ticket: self.ticket,
            }
            .bytes(mode);
            udp.send_to(&ring, lease.endpoint).await?;
            if let Ok(result) = timeout(RING_WAIT / 3, &mut self.receive).await {
                return Ok(result.context("community host disconnected")?);
            }
        }
        bail!("community host did not answer")
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.state.calls.lock().unwrap().remove(&self.ticket);
    }
}

pub(super) async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() && stop.changed().await.is_ok() {}
}

pub(super) struct DatagramReplies {
    budget: Budget,
    mode: DatagramMode,
}
impl DatagramReplies {
    pub(super) fn new(mode: DatagramMode) -> Self {
        Self {
            budget: Budget::new(Instant::now()),
            mode,
        }
    }

    pub(super) fn expire(state: &State) {
        state
            .online
            .lock()
            .unwrap()
            .retain(|_, lease| lease.renewed.elapsed() < LEASE);
    }

    pub(super) fn reply(
        &mut self,
        state: &State,
        endpoint: SocketAddr,
        packet: &[u8],
    ) -> Option<Vec<u8>> {
        let now = Instant::now();
        if packet.len() > MAX_DATAGRAM
            || !self
                .budget
                .take(endpoint.ip(), now, UDP_PACKET_BUDGET, MAX_SOURCE_PACKETS)
        {
            return None;
        }
        if let Some(request) = Datagram::parse(packet, self.mode) {
            state
                .registration(endpoint, request, now)
                .map(|reply| reply.bytes(self.mode))
        } else {
            super::super::stun::binding_response(packet, endpoint)
        }
    }
}

async fn udp_loop(
    udp: Arc<UdpSocket>,
    state: Arc<State>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut buffer = [0; MAX_DATAGRAM + 1];
    let mut replies = DatagramReplies::new(DatagramMode::Legacy);
    let mut expire = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = stop_requested(&mut stop) => return Ok(()),
            _ = expire.tick() => DatagramReplies::expire(&state),
            packet = udp.recv_from(&mut buffer) => {
                let (size, endpoint) = packet?;
                if let Some(response) = replies.reply(&state, endpoint, &buffer[..size]) {
                    let _ = udp.send_to(&response, endpoint).await;
                }
            }
        }
    }
}

pub(super) async fn signaling(
    socket: signal::Socket,
    admission: Admission,
    request: signal::Request,
    udp: Arc<UdpSocket>,
    state: Arc<State>,
    mode: DatagramMode,
) -> Result<()> {
    let mut outer = Attached {
        socket,
        _admission: admission,
    };
    match request {
        signal::Request::Attach { ticket, proof } => {
            state.attach(unhex(&ticket)?, unhex(&proof)?, outer)
        }
        signal::Request::Call { inbox } => {
            let mut call = match state.start_call(unhex(&inbox)?) {
                Ok(call) => call,
                Err(reply) => {
                    return timeout(HANDSHAKE, finish_control(&mut *outer.socket, &reply)).await?
                }
            };
            let mut host = match call.notify(&udp, mode).await {
                Ok(host) => host,
                Err(_) => {
                    return timeout(
                        HANDSHAKE,
                        finish_control(&mut *outer.socket, &signal::Reply::Offline),
                    )
                    .await?
                }
            };
            let ready = signal::Reply::Ready {
                ticket: hex::encode(call.ticket),
            };
            timeout(EXCHANGE, async {
                tokio::try_join!(
                    signal::send_control(&mut *outer.socket, &ready),
                    signal::send_control(&mut *host.socket, &ready)
                )?;
                let offer = signal::payload(&mut *outer.socket, signal::MIN_OFFER).await?;
                state.permit_payload(offer.len())?;
                host.socket
                    .send_frame(signal::Frame::Payload(offer))
                    .await?;
                let answer = signal::payload(&mut *host.socket, signal::MIN_ANSWER).await?;
                state.permit_payload(answer.len())?;
                outer
                    .socket
                    .send_frame(signal::Frame::Payload(answer))
                    .await?;
                tokio::join!(outer.socket.finish(), host.socket.finish());
                Ok::<(), anyhow::Error>(())
            })
            .await
            .context("community signaling exchange timed out")??;
            Ok(())
        }
    }
}

pub(super) async fn finish_control(
    socket: &mut dyn signal::Wire,
    reply: &impl serde::Serialize,
) -> Result<()> {
    signal::send_control(socket, reply).await?;
    socket.finish().await;
    Ok(())
}

async fn tcp_loop(
    tcp: TcpListener,
    udp: Arc<UdpSocket>,
    tls: TlsAcceptor,
    state: Arc<State>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut connections = Connections::new();
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop_requested(&mut stop) => break,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            accepted = tcp.accept() => {
                let (tcp, remote) = accepted?;
                let Some(admission) = connections.admit(remote.ip(), &state) else { continue; };
                let (udp, tls, state) = (udp.clone(), tls.clone(), state.clone());
                tasks.spawn(async move {
                    let result = async {
                        tcp.set_nodelay(true)?;
                        let mut socket = timeout(HANDSHAKE, async {
                            let socket = tls.accept(tcp).await?;
                            Ok::<_, anyhow::Error>(tokio_tungstenite::accept_hdr_async_with_config(
                                socket,
                                |request: &Request, response: Response| {
                                    if request.uri().path() == SIGNAL_PATH && request.uri().query().is_none() { Ok(response) }
                                    else { Err(tokio_tungstenite::tungstenite::http::Response::builder()
                                        .status(404).body(None).unwrap()) }
                                },
                                Some(signal::config()),
                            ).await?)
                        }).await.context("community TLS handshake timed out")??;
                        let request = timeout(HANDSHAKE, signal::read_control(&mut socket, signal::MAX_CONTROL)).await??;
                        signaling(Box::new(socket), admission, request, udp, state, DatagramMode::Legacy).await
                    }.await;
                    if result.is_err() { tracing::debug!("community signaling connection ended"); }
                });
            },
        }
    }
    tasks.shutdown().await;
    Ok(())
}

pub(super) fn validate_limits(max_online: usize, signal_kib_per_sec: usize) -> Result<()> {
    ensure!(
        (1..=32_768).contains(&max_online),
        "community online capacity must be 1..32768"
    );
    ensure!(
        (32..=2048).contains(&signal_kib_per_sec),
        "community signaling bandwidth must be 32..2048 KiB/s"
    );
    Ok(())
}

pub async fn serve(config: Config, stop: watch::Receiver<bool>) -> Result<()> {
    validate_limits(config.max_online, config.signal_kib_per_sec)?;
    crate::install_crypto_provider();
    let chain = CertificateDer::pem_file_iter(&config.certificate)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(&config.private_key)?;
    let tls = TlsAcceptor::from(Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, key)?,
    ));
    let udp = Arc::new(crate::listen_socket::udp(config.udp_bind)?);
    let tcp = crate::listen_socket::tcp(config.signal_bind)?;
    tracing::info!(udp = %udp.local_addr()?, wss = %tcp.local_addr()?, "community direct rendezvous ready");
    let state = Arc::new(State::new(
        config.max_online,
        config.signal_kib_per_sec * 1024,
    ));
    tokio::try_join!(
        udp_loop(udp.clone(), state.clone(), stop.clone()),
        tcp_loop(tcp, udp, tls, state, stop)
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

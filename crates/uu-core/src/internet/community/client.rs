//! Receivers maintain an independent UDP lease at each configured node.
use super::{
    mesh, signal, unhex, validate_nodes, Contact, Datagram, DatagramMode, Identity, Node, Token,
    ATTACH_DOMAIN, LEASE, MAX_DATAGRAM, MAX_NODES, REGISTER_DOMAIN, RENEW,
};
use crate::{device_trust::TrustStore, internet::Connection};
use anyhow::{anyhow, bail, ensure, Context, Result};
mod routes;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch, Semaphore},
    task::JoinSet,
    time::{timeout, Instant},
};
use x25519_dalek::PublicKey;

const CALL_TIMEOUT: Duration = Duration::from_secs(8);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(3);
const PENDING: usize = 4;

#[derive(Clone)]
enum Target {
    Legacy(Node),
    Mesh(mesh::Point),
}

impl Target {
    fn mode(&self) -> DatagramMode {
        match self {
            Self::Legacy(_) => DatagramMode::Legacy,
            Self::Mesh(_) => DatagramMode::Mesh,
        }
    }
    async fn addresses(&self) -> Result<Vec<SocketAddr>> {
        match self {
            Self::Legacy(node) => Ok(tokio::net::lookup_host((
                node.host()?.as_str(),
                node.udp_port,
            ))
            .await?
            .take(4)
            .collect()),
            Self::Mesh(point) => Ok(vec![point.address]),
        }
    }

    async fn open(&self, request: &signal::Request) -> Result<signal::Socket> {
        match self {
            Self::Legacy(node) => signal::open(node, request).await,
            Self::Mesh(point) => mesh::open(point, request).await,
        }
    }

    fn ice(&self) -> Result<crate::direct_ice::InternetIce> {
        match self {
            Self::Legacy(node) => node.ice(),
            Self::Mesh(point) => point.ice(),
        }
    }
}

pub(crate) async fn join(
    contact: &Contact,
    directory: &Path,
    seeds: &[mesh::Point],
) -> Result<Connection> {
    contact.validate()?;
    if !contact.is_mesh() {
        return call(contact, contact.nodes.iter().cloned().map(Target::Legacy)).await;
    }
    let target = mesh::rendezvous_target(&unhex(&contact.inbox)?, &unhex(&contact.encryption_key)?);
    // The hint list in a v2 contact can change without re-signing the device.
    // Only locally authorized address scopes may supplement public entry points.
    let initial = mesh::merge(
        seeds.iter().cloned().chain(
            contact
                .mesh
                .iter()
                .filter(|point| mesh::admissible_hint(seeds, point))
                .cloned(),
        ),
        24,
    );
    let mut previous = routes::last(directory, &target, seeds);
    if let Some(point) = previous.as_ref() {
        if let Ok(Ok(connection)) = timeout(
            Duration::from_millis(1400),
            call_one(contact, &Target::Mesh(point.clone())),
        )
        .await
        {
            return Ok(connection);
        }
    }
    let points = mesh::find_nodes(initial.clone(), Some(directory), target).await;
    ensure!(
        !points.is_empty(),
        "{}",
        uu_i18n::text("没有可用的社区节点，请导入一个当前在线的节点码")
    );
    // Only one Ring at a time, even if the DHT returned several replicas.
    let attempt = async {
        let mut last = anyhow!(uu_i18n::text("社区节点未能联系到被控设备"));
        // A previous shortcut may have failed during a lease handover; give
        // the freshly verified candidate a final chance after the alternatives.
        let mut ranked = points;
        if let Some(pos) = previous
            .take()
            .and_then(|p| ranked.iter().position(|n| *n == p))
        {
            let p = ranked.remove(pos);
            ranked.push(p);
        }
        let mut tried = std::collections::HashSet::new();
        for pass in 0..2 {
            if pass == 1 {
                // RC1 hosts elected their lease holders using an inbox hash, not
                // XOR. An older host can therefore be outside the DHT shortlist.
                ranked = mesh::refresh(initial.clone(), Some(directory)).await;
                ranked.sort_by_cached_key(|p| {
                    Sha256::new()
                        .chain_update(contact.inbox.as_bytes())
                        .chain_update(p.id().as_bytes())
                        .finalize()
                });
            }
            for point in ranked.drain(..) {
                if !tried.insert((point.id().to_owned(), point.address)) {
                    continue;
                }
                match timeout(
                    CALL_TIMEOUT,
                    call_one(contact, &Target::Mesh(point.clone())),
                )
                .await
                {
                    Ok(Ok(connection)) => {
                        let dir = directory.to_owned();
                        if let Err(error) = tokio::task::spawn_blocking(move || {
                            routes::remember(&dir, target, point)
                        })
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r)
                        {
                            tracing::debug!(%error,"could not cache community rendezvous");
                        }
                        return Ok(connection);
                    }
                    Ok(Err(error)) => last = error,
                    Err(_) => last = anyhow!(uu_i18n::text("等待社区节点响应超时")),
                }
            }
        }
        Err(last)
    };
    timeout(3 * CALL_TIMEOUT, attempt)
        .await
        .context(uu_i18n::text("等待社区节点响应超时"))?
}

async fn call_one(contact: &Contact, node: &Target) -> Result<Connection> {
    let host = PublicKey::from(unhex::<32>(&contact.encryption_key)?);
    let mut socket = node
        .open(&signal::Request::Call {
            inbox: contact.inbox.clone(),
        })
        .await?;
    match signal::read_control(&mut *socket, signal::MAX_CONTROL).await? {
        signal::Reply::Ready { ticket } => Ok(Connection {
            transport: Box::new(signal::Link::viewer(socket, unhex(&ticket)?, host)?),
            session: ticket,
            ice: node.ice()?,
        }),
        signal::Reply::Offline => bail!("{}", uu_i18n::text("社区节点未能联系到被控设备")),
        signal::Reply::Busy => bail!("{}", uu_i18n::text("社区节点繁忙，请稍后重试")),
    }
}
async fn call(contact: &Contact, targets: impl IntoIterator<Item = Target>) -> Result<Connection> {
    let mut last = anyhow!("社区直连节点不可用");
    for node in targets {
        match timeout(CALL_TIMEOUT, call_one(contact, &node)).await {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error)) => last = error,
            Err(_) => last = anyhow!(uu_i18n::text("等待社区节点响应超时")),
        }
    }
    Err(last)
}

/// Prioritize the newly elected nodes. Fill spare slots with healthy existing
/// leases when a partial lookup times out, keeping each survivor in its slot.
fn reconcile_slots<T: Clone + PartialEq>(
    slots: &mut [Option<T>],
    mut desired: Vec<T>,
    healthy: &[bool],
) -> bool {
    for (slot, ready) in slots.iter().zip(healthy) {
        if desired.len() == slots.len() {
            break;
        }
        if let Some(peer) = slot.as_ref().filter(|p| *ready && !desired.contains(p)) {
            desired.push(peer.clone());
        }
    }
    let mut changed = false;
    for slot in slots.iter_mut() {
        if slot.as_ref().is_some_and(|p| !desired.contains(p)) {
            *slot = None;
            changed = true;
        }
    }
    for peer in desired {
        if !slots.contains(&Some(peer.clone())) {
            if let Some(slot) = slots.iter_mut().find(|p| p.is_none()) {
                *slot = Some(peer);
                changed = true;
            }
        }
    }
    changed
}

#[cfg(test)]
mod election_tests {
    use super::reconcile_slots;
    #[test]
    fn partial_lookup_admits_new_winner_without_disturbing_all_live_leases() {
        let mut slots = [Some(1), Some(2), Some(3)];
        assert!(reconcile_slots(&mut slots, vec![4], &[true, true, true]));
        assert_eq!(slots, [Some(1), Some(2), Some(4)]);
        assert!(!reconcile_slots(&mut slots, vec![], &[true, true, true]));
        assert!(reconcile_slots(
            &mut slots,
            vec![5, 2, 4],
            &[false, true, true]
        ));
        assert_eq!(slots, [Some(5), Some(2), Some(4)]);
    }
}
struct Availability {
    online: Mutex<Vec<bool>>,
    state: watch::Sender<bool>,
    lost: tokio::sync::Notify,
}

impl Availability {
    fn set(&self, index: usize, ready: bool) {
        let mut nodes = self.online.lock().unwrap();
        if nodes[index] && !ready {
            self.lost.notify_one();
        }
        nodes[index] = ready;
        let any = nodes.iter().any(|&ready| ready);
        self.state.send_if_modified(|state| {
            if *state == any {
                return false;
            }
            *state = any;
            true
        });
    }
}

pub(crate) struct Listener {
    workers: JoinSet<()>,
    incoming: mpsc::Receiver<Connection>,
    ready: watch::Receiver<bool>,
}

impl Listener {
    pub(crate) async fn online(nodes: &[Node], store: TrustStore) -> Result<Self> {
        validate_nodes(nodes)?;
        ensure!(!nodes.is_empty(), "请先配置社区节点");
        let identity =
            Arc::new(tokio::task::spawn_blocking(move || Identity::open(&store)).await??);
        let (accept, incoming) = mpsc::channel(PENDING);
        let (state, mut ready) = watch::channel(false);
        let available = Arc::new(Availability {
            online: Mutex::new(vec![false; nodes.len()]),
            state,
            lost: Default::default(),
        });
        let pending = Arc::new(Semaphore::new(PENDING));
        let mut workers = JoinSet::new();
        for (index, node) in nodes.iter().cloned().enumerate() {
            let node = Target::Legacy(node);
            let (identity, available, accept, pending) = (
                identity.clone(),
                available.clone(),
                accept.clone(),
                pending.clone(),
            );
            workers.spawn(async move {
                loop {
                    if let Err(error) =
                        worker(&node, &identity, &available, index, &accept, &pending).await
                    {
                        tracing::debug!(error=%error, "community UDP lease unavailable");
                    }
                    available.set(index, false);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
        }
        drop(accept);
        drop(available);
        ready
            .wait_for(|online| *online)
            .await
            .context("无法在社区节点上线")?;
        Ok(Self {
            workers,
            incoming,
            ready,
        })
    }

    pub(crate) async fn online_mesh(seeds: &[mesh::Point], store: TrustStore) -> Result<Self> {
        // Manual nodes and YAML bootstrap are each bounded independently.
        ensure!(seeds.len() <= MAX_NODES * 2, "社区网络入口过多");
        for point in seeds {
            point.validate()?;
        }
        ensure!(
            !seeds.is_empty() || !mesh::scoped_cache(store.directory(), seeds).is_empty(),
            "请先配置社区网络入口"
        );
        let directory = store.directory().to_owned();
        let identity =
            Arc::new(tokio::task::spawn_blocking(move || Identity::open(&store)).await??);
        let (accept, incoming) = mpsc::channel(PENDING);
        let (state, mut ready) = watch::channel(false);
        let available = Arc::new(Availability {
            online: Mutex::new(vec![false; MAX_NODES]),
            state,
            lost: Default::default(),
        });
        let (chosen, slots) = watch::channel(vec![None::<mesh::Point>; MAX_NODES]);
        let pending = Arc::new(Semaphore::new(PENDING));
        let mut workers = JoinSet::new();
        for index in 0..MAX_NODES {
            let (identity, accept, available, pending, mut slots) = (
                identity.clone(),
                accept.clone(),
                available.clone(),
                pending.clone(),
                slots.clone(),
            );
            workers.spawn(async move {
                while let Ok(next) = slots.wait_for(|nodes| nodes[index].is_some()).await.map(|nodes| nodes[index].clone().unwrap()) {
                    let node = Target::Mesh(next.clone());
                    tokio::select! {
                        _ = slots.wait_for(|nodes| nodes[index].as_ref() != Some(&next)) => {},
                        result = worker(&node, &identity, &available, index, &accept, &pending) => {
                            if let Err(error) = result { tracing::debug!(%error, "community mesh lease unavailable"); }
                        }
                    }
                    available.set(index, false);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            });
        }
        let seeds = seeds.to_vec();
        let target =
            mesh::rendezvous_target(&identity.inbox, PublicKey::from(&*identity.seal).as_bytes());
        let mut health = ready.clone();
        workers.spawn(async move {
            loop {
                let mut points = mesh::find_nodes(seeds.clone(), Some(&directory), target).await;
                points.truncate(MAX_NODES);
                let healthy = available.online.lock().unwrap().clone();
                chosen.send_if_modified(|current| reconcile_slots(current, points, &healthy));
                let jitter = u64::from(u16::from_be_bytes(super::random())) % 3;
                // Converge rapidly at startup and while offline. Avoid idle QUIC sessions.
                if *health.borrow() {
                    let stable_nodes = chosen.borrow().iter().flatten().count() > 1;
                    let period = if stable_nodes { 300 } else { 120 };
                    let spread = u64::from(u16::from_be_bytes(super::random())) % 45;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(period + spread)) => {},
                        _ = health.wait_for(|ready| !*ready) => {},
                        _ = available.lost.notified() => {},
                    }
                } else {
                    tokio::time::sleep(Duration::from_secs(4 + jitter)).await;
                }
            }
        });
        ready
            .wait_for(|online| *online)
            .await
            .context("无法在社区网络上线")?;
        Ok(Self {
            workers,
            incoming,
            ready,
        })
    }

    pub(crate) fn availability(&self) -> watch::Receiver<bool> {
        self.ready.clone()
    }

    pub(crate) async fn accept(&mut self) -> Result<Connection> {
        self.incoming.recv().await.context("社区直连监听已停止")
    }

    pub(crate) async fn close(&mut self) {
        self.incoming.close();
        self.workers.shutdown().await;
    }
}

async fn socket(endpoint: SocketAddr) -> Result<UdpSocket> {
    let bind = if endpoint.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).await?;
    socket.connect(endpoint).await?;
    Ok(socket)
}

async fn send(socket: &UdpSocket, datagram: Datagram, mode: DatagramMode) -> Result<()> {
    socket.send(&datagram.bytes(mode)).await?;
    Ok(())
}

async fn register(socket: &UdpSocket, identity: &Identity, mode: DatagramMode) -> Result<Token> {
    let mut retry = tokio::time::interval(Duration::from_millis(450));
    let mut request = Datagram::Renew {
        inbox: identity.inbox,
        lease: [0; 16],
    };
    let mut buffer = [0; MAX_DATAGRAM + 1];
    timeout(REGISTER_TIMEOUT, async {
        loop {
            tokio::select! {
                _ = retry.tick() => send(socket, request, mode).await?,
                packet = socket.recv(&mut buffer) => {
                    match Datagram::parse(&buffer[..packet?], mode) {
                        Some(Datagram::Registered(lease)) if lease != [0; 16] => return Ok(lease),
                        Some(Datagram::Challenge(cookie)) => {
                            request = Datagram::Register {
                                inbox: identity.inbox, cookie, proof: identity.proof(REGISTER_DOMAIN, &cookie),
                            };
                            send(socket, request, mode).await?;
                        }
                        _ => {}
                    }
                }
            }
        }
    }).await.context("社区节点 UDP 登记超时")?
}

async fn worker(
    node: &Target,
    identity: &Identity,
    available: &Availability,
    index: usize,
    accept: &mpsc::Sender<Connection>,
    pending: &Arc<Semaphore>,
) -> Result<()> {
    let addresses = node.addresses().await?;
    let mut last = anyhow!("社区节点没有可用 UDP 地址");
    for endpoint in addresses {
        let result = async {
            let socket = socket(endpoint).await?;
            let token = register(&socket, identity, node.mode()).await?;
            available.set(index, true);
            maintain(node, identity, &socket, token, accept, pending).await
        }
        .await;
        available.set(index, false);
        if let Err(error) = result {
            last = error;
        }
    }
    Err(last)
}

async fn maintain(
    node: &Target,
    identity: &Identity,
    socket: &UdpSocket,
    mut lease: Token,
    accept: &mpsc::Sender<Connection>,
    pending: &Arc<Semaphore>,
) -> Result<()> {
    let mut last_ack = Instant::now();
    let mode = node.mode();
    let jitter = Duration::from_millis(u64::from(u16::from_be_bytes(super::random())) % 4000);
    let mut renew = tokio::time::interval_at(last_ack + RENEW - jitter, RENEW);
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut jobs = JoinSet::new();
    let mut seen = VecDeque::new();
    let mut buffer = [0; MAX_DATAGRAM + 1];
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(last_ack + LEASE) => bail!("社区节点 UDP 租约已过期"),
            _ = renew.tick() => send(socket, Datagram::Renew { inbox: identity.inbox, lease }, mode).await?,
            _ = jobs.join_next(), if !jobs.is_empty() => {},
            packet = socket.recv(&mut buffer) => {
                match Datagram::parse(&buffer[..packet?], mode) {
                    Some(Datagram::Registered(token)) if token != [0; 16] => {
                        last_ack = Instant::now();
                        lease = token;
                    }
                    Some(Datagram::Challenge(cookie)) => send(socket, Datagram::Register {
                        inbox: identity.inbox, cookie, proof: identity.proof(REGISTER_DOMAIN, &cookie),
                    }, mode).await?,
                    Some(Datagram::Ring { lease: target, ticket }) if bool::from(lease.ct_eq(&target)) => {
                        if seen.contains(&ticket) { continue; }
                        let Ok(permit) = pending.clone().try_acquire_owned() else { continue; };
                        if seen.len() == 64 { seen.pop_front(); }
                        seen.push_back(ticket);
                        let (node, accept, secret) = (node.clone(), accept.clone(), identity.seal.clone());
                        let proof = identity.proof(ATTACH_DOMAIN, &ticket);
                        jobs.spawn(async move {
                            let _permit = permit;
                            if let Ok(Ok(connection)) = timeout(CALL_TIMEOUT, attach(&node, ticket, proof, secret)).await {
                                let _ = accept.try_send(connection);
                            }
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn attach(
    node: &Target,
    ticket: Token,
    proof: super::Proof,
    secret: Arc<x25519_dalek::StaticSecret>,
) -> Result<Connection> {
    let session = hex::encode(ticket);
    let mut socket = node
        .open(&signal::Request::Attach {
            ticket: session.clone(),
            proof: hex::encode(proof),
        })
        .await?;
    ensure!(
        matches!(signal::read_control(&mut *socket, signal::MAX_CONTROL).await?, signal::Reply::Ready { ticket: id } if id == session),
        "invalid community call receipt"
    );
    Ok(Connection {
        transport: Box::new(signal::Link::host(socket, ticket, secret)),
        session,
        ice: node.ice()?,
    })
}

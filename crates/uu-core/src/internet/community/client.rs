//! Receivers maintain an independent UDP lease at each configured node.
use super::{
    signal, unhex, validate_nodes, Contact, Datagram, Identity, Node, Token, ATTACH_DOMAIN, LEASE,
    MAX_DATAGRAM, REGISTER_DOMAIN, RENEW,
};
use crate::{device_trust::TrustStore, internet::Connection};
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{
    collections::VecDeque,
    net::SocketAddr,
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

pub(crate) async fn join(contact: &Contact) -> Result<Connection> {
    contact.validate()?;
    let host = PublicKey::from(unhex::<32>(&contact.encryption_key)?);
    let mut last = anyhow!("社区直连节点不可用");
    for node in &contact.nodes {
        let result = timeout(CALL_TIMEOUT, async {
            let mut socket = signal::open(
                node,
                &signal::Request::Call {
                    inbox: contact.inbox.clone(),
                },
            )
            .await?;
            match signal::read_control(&mut socket).await? {
                signal::Reply::Ready { ticket } => {
                    let transport = signal::Link::viewer(socket, unhex(&ticket)?, host)?;
                    Ok(Connection {
                        transport: Box::new(transport),
                        session: ticket,
                        ice: node.ice()?,
                    })
                }
                signal::Reply::Offline => bail!("{}", uu_i18n::text("社区节点未能联系到被控设备")),
                signal::Reply::Busy => bail!("{}", uu_i18n::text("社区节点繁忙，请稍后重试")),
            }
        })
        .await;
        last = match result {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error)) => error,
            Err(_) => anyhow!(uu_i18n::text("等待社区节点响应超时")),
        };
    }
    Err(last)
}

struct Availability {
    online: Mutex<Vec<bool>>,
    state: watch::Sender<bool>,
}

impl Availability {
    fn set(&self, index: usize, ready: bool) {
        let mut nodes = self.online.lock().unwrap();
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
        });
        let pending = Arc::new(Semaphore::new(PENDING));
        let mut workers = JoinSet::new();
        for (index, node) in nodes.iter().cloned().enumerate() {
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

async fn send(socket: &UdpSocket, datagram: Datagram) -> Result<()> {
    socket.send(&datagram.bytes()).await?;
    Ok(())
}

async fn register(socket: &UdpSocket, identity: &Identity) -> Result<Token> {
    let mut retry = tokio::time::interval(Duration::from_millis(450));
    let mut request = Datagram::Renew {
        inbox: identity.inbox,
        lease: [0; 16],
    };
    let mut buffer = [0; MAX_DATAGRAM + 1];
    timeout(REGISTER_TIMEOUT, async {
        loop {
            tokio::select! {
                _ = retry.tick() => send(socket, request).await?,
                packet = socket.recv(&mut buffer) => {
                    match Datagram::parse(&buffer[..packet?]) {
                        Some(Datagram::Registered(lease)) if lease != [0; 16] => return Ok(lease),
                        Some(Datagram::Challenge(cookie)) => {
                            request = Datagram::Register {
                                inbox: identity.inbox, cookie, proof: identity.proof(REGISTER_DOMAIN, &cookie),
                            };
                            send(socket, request).await?;
                        }
                        _ => {}
                    }
                }
            }
        }
    }).await.context("社区节点 UDP 登记超时")?
}

async fn worker(
    node: &Node,
    identity: &Identity,
    available: &Availability,
    index: usize,
    accept: &mpsc::Sender<Connection>,
    pending: &Arc<Semaphore>,
) -> Result<()> {
    let host = node.host()?;
    let addresses = tokio::net::lookup_host((host.as_str(), node.udp_port)).await?;
    let mut last = anyhow!("社区节点没有可用 UDP 地址");
    for endpoint in addresses.take(4) {
        let result = async {
            let socket = socket(endpoint).await?;
            let token = register(&socket, identity).await?;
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
    node: &Node,
    identity: &Identity,
    socket: &UdpSocket,
    mut lease: Token,
    accept: &mpsc::Sender<Connection>,
    pending: &Arc<Semaphore>,
) -> Result<()> {
    let mut last_ack = Instant::now();
    let jitter = Duration::from_millis(u64::from(u16::from_be_bytes(super::random())) % 4000);
    let mut renew = tokio::time::interval_at(last_ack + RENEW - jitter, RENEW);
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut jobs = JoinSet::new();
    let mut seen = VecDeque::new();
    let mut buffer = [0; MAX_DATAGRAM + 1];
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(last_ack + LEASE) => bail!("社区节点 UDP 租约已过期"),
            _ = renew.tick() => send(socket, Datagram::Renew { inbox: identity.inbox, lease }).await?,
            _ = jobs.join_next(), if !jobs.is_empty() => {},
            packet = socket.recv(&mut buffer) => {
                match Datagram::parse(&buffer[..packet?]) {
                    Some(Datagram::Registered(token)) if token != [0; 16] => {
                        last_ack = Instant::now();
                        lease = token;
                    }
                    Some(Datagram::Challenge(cookie)) => send(socket, Datagram::Register {
                        inbox: identity.inbox, cookie, proof: identity.proof(REGISTER_DOMAIN, &cookie),
                    }).await?,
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
    node: &Node,
    ticket: Token,
    proof: super::Proof,
    secret: Arc<x25519_dalek::StaticSecret>,
) -> Result<Connection> {
    let session = hex::encode(ticket);
    let mut socket = signal::open(
        node,
        &signal::Request::Attach {
            ticket: session.clone(),
            proof: hex::encode(proof),
        },
    )
    .await?;
    ensure!(
        matches!(signal::read_control(&mut socket).await?, signal::Reply::Ready { ticket: id } if id == session),
        "invalid community call receipt"
    );
    Ok(Connection {
        transport: Box::new(signal::Link::host(socket, ticket, secret)),
        session,
        ice: node.ice()?,
    })
}

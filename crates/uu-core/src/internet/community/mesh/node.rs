//! Volunteer server for the UDP-only community overlay. Rendezvous and
//! media limits are shared with the existing WebSocket volunteer protocol.
use super::{
    discovery::{self, FindNode, FindReply, Found, Lookup},
    quic,
    routing::{self, Key, Table},
    same_or_public, unix_now, validate_points, Identity, Point, Record, MAX_DISCOVERY, MAX_HINTS,
    MAX_PEERS,
};
use crate::internet::community::{server, signal, DatagramMode};
use anyhow::{ensure, Result};
use futures_util::{stream, StreamExt};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::timeout,
};

pub struct Config {
    pub bind: Option<SocketAddr>,
    /// The independently reachable address of this exact QUIC/UDP socket.
    pub advertise: SocketAddr,
    pub identity_dir: PathBuf,
    pub seeds: Vec<Point>,
    pub max_online: usize,
    pub signal_kib_per_sec: usize,
}

pub(super) fn bind_socket(
    bind: Option<SocketAddr>,
    advertise: SocketAddr,
) -> io::Result<tokio::net::UdpSocket> {
    if let Some(bind) = bind {
        return crate::listen_socket::udp(bind);
    }
    match crate::listen_socket::udp(advertise) {
        // Prefer the exact local address so raw STUN and ring datagrams
        // retain the advertised source even on a multihomed host.
        Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => {
            let any: IpAddr = if advertise.is_ipv4() {
                [0; 4].into()
            } else {
                [0; 16].into()
            };
            crate::listen_socket::udp(SocketAddr::new(any, advertise.port()))
        }
        socket => socket,
    }
}

struct Peers {
    candidates: VecDeque<Record>,
    table: Table,
}

fn replace(list: &mut VecDeque<Record>, record: Record) {
    list.retain(|old| old.point.id() != record.point.id());
    if list.len() == MAX_PEERS {
        list.pop_back();
    }
    list.push_front(record);
}

impl Peers {
    fn expire(&mut self, now: u64) {
        self.candidates.retain(|record| record.expires > now);
        self.table.expire(now);
    }

    fn hint(&mut self, record: Record, own: &Point) {
        if record.point.id() != own.id() && !self.table.contains(&record.point) {
            replace(&mut self.candidates, record);
        }
    }
}

struct Mesh {
    identity: Identity,
    public: Point,
    anchors: Vec<Point>,
    peers: Mutex<Peers>,
}
impl Mesh {
    fn advertisement(&self) -> Result<Record> {
        self.identity.record(self.public.clone())
    }

    fn describe(
        &self,
        caller: SocketAddr,
        record: Option<Record>,
        target: Option<Key>,
    ) -> Result<Found> {
        let now = unix_now()?;
        let mut peers = self.peers.lock().unwrap();
        peers.expire(now);
        // A caller can only propose its own authenticated source for a
        // reverse check. Never direct probes at arbitrary request addresses.
        if let Some(record) = record.filter(|r| {
            r.point.address == caller
                && super::admissible_hint(&self.anchors, &r.point)
                && r.verify(now).is_ok()
        }) {
            peers.hint(record, &self.public);
        }
        let target = target.unwrap_or_else(|| routing::node_key(&self.public));
        let neighbors = peers.table.nearest(&target, |p| {
            p.address != caller && same_or_public(caller, p.address)
        });
        Ok(Found {
            record: self.advertisement()?,
            neighbors,
        })
    }

    async fn maintain(
        &self,
        endpoint: &quinn::Endpoint,
        seeds: &[Point],
        identity_dir: &std::path::Path,
    ) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut saved: Vec<_> = discovery::remembered(identity_dir)
            .into_iter()
            .filter(|p| super::admissible_hint(&self.anchors, p))
            .collect();
        let mut bootstrap_cursor = 0usize;
        loop {
            tick.tick().await;
            let now = unix_now()?;
            let (candidates, target) = {
                let mut peers = self.peers.lock().unwrap();
                peers.expire(now);
                // Round-robin candidates and confirmed nodes so a backlog or
                // an unavailable seed cannot occupy all of the probe slots.
                let mut targets = Vec::new();
                for _ in 0..2.min(peers.candidates.len()) {
                    let next = peers.candidates.pop_front().unwrap();
                    targets.push(next.point.clone());
                    peers.candidates.push_back(next);
                }
                let bootstrap = discovery::merge(
                    seeds
                        .iter()
                        .chain(&saved)
                        .cloned()
                        .filter(|point| point.id() != self.public.id()),
                    MAX_PEERS,
                );
                if !bootstrap.is_empty() {
                    let count = bootstrap.len().min(2);
                    for n in 0..count {
                        targets.push(bootstrap[(bootstrap_cursor + n) % bootstrap.len()].clone());
                    }
                    bootstrap_cursor = (bootstrap_cursor + count) % bootstrap.len();
                }
                targets.extend(peers.table.oldest(MAX_HINTS - targets.len()));
                let target = peers.table.refresh_target();
                (discovery::merge(targets, MAX_HINTS), target)
            };
            let own = self.advertisement()?;
            let results = stream::iter(candidates.into_iter().map(|point| {
                let own = own.clone();
                async move {
                    let reply = discovery::find_at(&point, Some(endpoint), target, Some(own)).await;
                    (point, reply)
                }
            }))
            .buffer_unordered(3)
            .collect::<Vec<_>>()
            .await;
            let mut verified = Vec::new();
            {
                let mut peers = self.peers.lock().unwrap();
                let now = unix_now()?;
                peers.expire(now);
                for (point, reply) in results {
                    let Ok(reply) = reply else {
                        peers.table.missed(&point, now);
                        continue;
                    };
                    verified.push(reply.record.point.clone());
                    peers
                        .candidates
                        .retain(|candidate| candidate.point != reply.record.point);
                    peers.table.confirmed(reply.record);
                    for record in reply.neighbors {
                        peers.hint(record, &self.public);
                    }
                }
            }
            if verified.iter().any(|point| !saved.contains(point)) {
                let next =
                    discovery::merge(verified.into_iter().chain(saved.iter().cloned()), MAX_PEERS);
                let path = identity_dir.to_owned();
                let copy = next.clone();
                let result =
                    tokio::task::spawn_blocking(move || discovery::remember(&path, &copy)).await?;
                if let Err(error) = result {
                    tracing::debug!(%error, "community volunteer cache not saved");
                }
                saved = next;
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Query {
    FindNode(FindNode),
    Discover(Lookup),
    Rendezvous(signal::Request),
}

async fn accept(
    endpoint: quinn::Endpoint,
    udp: Arc<tokio::net::UdpSocket>,
    state: Arc<server::State>,
    mesh: Arc<Mesh>,
) -> Result<()> {
    let mut entries = server::Connections::new();
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { return Ok(()); };
                let source = incoming.remote_address();
                if !incoming.remote_address_validated() {
                    if incoming.may_retry() && entries.challenge(source.ip()) { let _ = incoming.retry(); }
                    else { incoming.ignore(); }
                    continue;
                }
                let Some(slot) = entries.admit(source.ip(), &state) else {
                    incoming.refuse();
                    continue;
                };
                let (endpoint, udp, state, mesh) = (endpoint.clone(), udp.clone(), state.clone(), mesh.clone());
                tasks.spawn(async move {
                    let result = async {
                        let (mut wire, query) = timeout(server::HANDSHAKE, async {
                            let mut wire = quic::Stream::accept(endpoint, incoming).await?;
                            let query = signal::read_control(&mut wire, MAX_DISCOVERY).await?;
                            Ok::<_, anyhow::Error>((wire, query))
                        }).await??;
                        match query {
                            Query::FindNode(lookup) => {
                                ensure!(lookup.find_node == 1, "unknown community FIND_NODE version");
                                let target = super::unhex::<32>(&lookup.target)?;
                                let reply = FindReply::new(target,mesh.describe(wire.remote(), lookup.record, Some(target))?);
                                timeout(server::HANDSHAKE, server::finish_control(&mut wire, &reply)).await?
                            }
                            Query::Discover(lookup) => {
                                ensure!(lookup.discover == 2, "unknown community discovery version");
                                let reply = mesh.describe(wire.remote(), lookup.record, None)?;
                                timeout(server::HANDSHAKE, server::finish_control(&mut wire, &reply)).await?
                            }
                            Query::Rendezvous(request) => server::signaling(Box::new(wire), slot, request, udp, state, DatagramMode::Mesh).await,
                        }
                    }.await;
                    if let Err(error) = result { tracing::trace!(%error, "community QUIC exchange ended"); }
                });
            }
        }
    }
}

async fn udp_loop(
    udp: &tokio::net::UdpSocket,
    mut incoming: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    state: &server::State,
) -> Result<()> {
    let mut limits = server::DatagramReplies::new(DatagramMode::Mesh);
    let mut expire = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = expire.tick() => server::DatagramReplies::expire(state),
            packet = incoming.recv() => {
                let Some((source, bytes)) = packet else { anyhow::bail!("community UDP receive socket closed"); };
                if let Some(reply) = limits.reply(state, source, &bytes) {
                    let _ = udp.send_to(&reply, source).await;
                }
            }
        }
    }
}

pub async fn serve(config: Config, mut stop: watch::Receiver<bool>) -> Result<()> {
    validate_points(&config.seeds)?;
    server::validate_limits(config.max_online, config.signal_kib_per_sec)?;
    ensure!(
        config
            .bind
            .is_none_or(|bind| bind.is_ipv4() == config.advertise.is_ipv4()),
        "bind and advertise must share an address family"
    );
    let identity = Identity::open(&config.identity_dir)?;
    let public = identity.point(config.advertise)?;
    let socket = bind_socket(config.bind, config.advertise)?;
    let (endpoint, udp, datagrams) = quic::listener(socket, identity.tls()?)?;
    let table = Table::new(routing::node_key(&public));
    let mut anchors = config.seeds.clone();
    anchors.push(public.clone());
    let mesh = Arc::new(Mesh {
        identity,
        public,
        anchors,
        peers: Mutex::new(Peers {
            table,
            candidates: VecDeque::new(),
        }),
    });
    let state = Arc::new(server::State::new(
        config.max_online,
        config.signal_kib_per_sec * 1024,
    ));
    tracing::info!(bound=%udp.local_addr()?, advertised=%config.advertise, "community peer node ready");
    let result = tokio::select! {
        r = udp_loop(&udp, datagrams, &state) => r,
        r = accept(endpoint.clone(), udp.clone(), state.clone(), mesh.clone()) => r,
        r = mesh.maintain(&endpoint, &config.seeds, &config.identity_dir) => r,
        _ = server::stop_requested(&mut stop) => Ok(()),
    };
    endpoint.close(0_u32.into(), b"node stopped");
    let _ = timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
    result
}

#[cfg(test)]
#[path = "lookup_tests.rs"]
mod lookup_tests;

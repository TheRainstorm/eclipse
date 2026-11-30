//! Peer exchange contains node hints only. Cache admission requires a real
//! handshake and a fresh self-signed advertisement from the pinned node.
use super::routing::{distance, node_key, Key, ALPHA, K};
use super::{quic, same_or_public, unix_now, Point, Record, MAX_DISCOVERY, MAX_HINTS, MAX_PEERS};
use crate::internet::community::signal;
use anyhow::{ensure, Result};
use futures_util::{
    stream::{self, FuturesUnordered},
    StreamExt,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::Path, time::Duration};
use tokio::time::{timeout, timeout_at, Instant};

const DISCOVER: Duration = Duration::from_millis(1400);
const CACHE_NAME: &str = "community-peers-v2.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lookup {
    pub(super) discover: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) record: Option<Record>,
}

/// FIND_NODE has no device presence, lookup history, or value storage. A v2-only
/// peer closes this unknown control stream; it can still provide signed hints.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FindNode {
    pub(super) find_node: u8,
    pub(super) target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) record: Option<Record>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Found {
    pub(super) record: Record,
    pub(super) neighbors: Vec<Record>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FindReply {
    find_node: u8,
    target: String,
    nodes: Found,
}

impl FindReply {
    pub(super) fn new(target: Key, nodes: Found) -> Self {
        Self {
            find_node: 1,
            target: hex::encode(target),
            nodes,
        }
    }
}

pub(super) async fn query(
    point: &Point,
    endpoint: Option<&quinn::Endpoint>,
    record: Option<Record>,
) -> Result<Found> {
    let reply: Found = timeout(DISCOVER, async {
        let mut stream = quic::Stream::dial(point, endpoint).await?;
        signal::send_control(
            &mut stream,
            &Lookup {
                discover: 2,
                record,
            },
        )
        .await?;
        signal::read_control(&mut stream, MAX_DISCOVERY).await
    })
    .await??;
    checked(point, reply)
}

fn checked(point: &Point, mut reply: Found) -> Result<Found> {
    let now = unix_now()?;
    reply.record.verify(now)?;
    ensure!(
        &reply.record.point == point,
        "community node endpoint identity changed"
    );
    ensure!(
        reply.neighbors.len() <= MAX_HINTS,
        "oversize community peer response"
    );
    reply.neighbors.retain(|hint| {
        hint.point.id() != point.id()
            && same_or_public(point.address, hint.point.address)
            && hint.verify(now).is_ok()
    });
    Ok(reply)
}

pub(super) async fn find_at(
    point: &Point,
    endpoint: Option<&quinn::Endpoint>,
    target: Key,
    record: Option<Record>,
) -> Result<Found> {
    find_exchange(point, endpoint, target, record)
        .await
        .map(|(found, _)| found)
}

async fn find_exchange(
    point: &Point,
    endpoint: Option<&quinn::Endpoint>,
    target: Key,
    record: Option<Record>,
) -> Result<(Found, bool)> {
    let request = FindNode {
        find_node: 1,
        target: hex::encode(target),
        record: record.clone(),
    };
    // A failed initial pin/handshake is not a protocol negotiation. Only try
    // the v2 request after reaching the configured QUIC peer.
    let mut wire = timeout(DISCOVER, quic::Stream::dial(point, endpoint)).await??;
    let exchange = timeout(DISCOVER, async {
        signal::send_control(&mut wire, &request).await?;
        signal::read_control::<FindReply>(&mut wire, MAX_DISCOVERY).await
    })
    .await;
    drop(wire);
    match exchange {
        Ok(Ok(reply)) => {
            ensure!(
                reply.find_node == 1 && reply.target == request.target,
                "mismatched community FIND_NODE response"
            );
            Ok((checked(point, reply.nodes)?, true))
        }
        _ => Ok((query(point, endpoint, record).await?, false)),
    }
}

/// Probe protocol support with a random key, then dial returned endpoints
/// independently so the result cannot confuse signed hearsay with liveness.
pub(super) async fn probe_routing(point: &Point) -> Result<Option<Vec<Point>>> {
    point.validate()?;
    let (found, targeted) = find_exchange(point, None, rand::random(), None).await?;
    if !targeted {
        return Ok(None);
    }
    let points = merge(found.neighbors.into_iter().map(|r| r.point), K);
    let mut replies = stream::iter(
        points
            .into_iter()
            .map(|point| async move { query(&point, None, None).await }),
    )
    .buffer_unordered(ALPHA);
    let deadline = Instant::now() + LOOKUP_DEADLINE;
    let mut verified = Vec::new();
    while let Ok(Some(reply)) = timeout_at(deadline, replies.next()).await {
        if let Ok(reply) = reply {
            verified.push(reply.record.point);
        }
    }
    verified.sort_by_cached_key(node_key);
    Ok(Some(verified))
}

const MAX_LOOKUP_QUERIES: usize = 24;
const MAX_SHORTLIST: usize = 48;
const LOOKUP_DEADLINE: Duration = Duration::from_millis(4500);

/// Walk a target-specific shortlist with at most three independent handshakes
/// outstanding. Third-party hints only enter the frontier, never the result.
pub(in crate::internet::community) async fn find_nodes(
    seeds: Vec<Point>,
    directory: Option<&Path>,
    target: Key,
) -> Vec<Point> {
    let mut candidates: Vec<_> = seeds
        .into_iter()
        .take(MAX_PEERS)
        .filter(|p| p.validate().is_ok())
        .collect();
    if let Some(dir) = directory {
        let cached = scoped_cache(dir, &candidates);
        candidates.extend(cached);
    }
    let mut frontier: Vec<_> = merge(candidates, MAX_SHORTLIST);
    let mut visited = HashSet::new();
    let mut verified: Vec<Point> = Vec::new();
    let mut work = FuturesUnordered::new();
    let deadline = Instant::now() + LOOKUP_DEADLINE;
    loop {
        // Give explicit seeds the first parallel wave, then select entirely by distance.
        if !visited.is_empty() {
            frontier.sort_by_cached_key(|p| distance(&target, &node_key(p)));
        }
        while work.len() < ALPHA && visited.len() < MAX_LOOKUP_QUERIES && !frontier.is_empty() {
            let point = frontier.remove(0);
            if verified.len() >= K
                && distance(&target, &node_key(&point))
                    >= distance(&target, &node_key(&verified[K - 1]))
            {
                break;
            }
            if !visited.insert(point.clone()) {
                continue;
            }
            work.push(async move { find_at(&point, None, target, None).await });
        }
        let Ok(Some(reply)) = timeout_at(deadline, work.next()).await else {
            break;
        };
        let Ok(reply) = reply else {
            continue;
        };
        verified.retain(|p| p.id() != reply.record.point.id());
        verified.push(reply.record.point);
        verified.sort_by_cached_key(|p| distance(&target, &node_key(p)));
        for hint in reply.neighbors {
            let point = hint.point;
            if !visited.contains(&point)
                && !frontier.contains(&point)
                && !verified.iter().any(|v| v.id() == point.id())
            {
                frontier.push(point);
            }
        }
        frontier.sort_by_cached_key(|p| distance(&target, &node_key(p)));
        frontier.truncate(MAX_SHORTLIST);
    }
    drop(work);
    // Persist only pinned, verified node endpoints, never the private target.
    if !verified.is_empty() {
        if let Some(path) = directory {
            let path = path.to_owned();
            let records = verified.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || remember(&path, &records))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
            {
                tracing::debug!(%error,"cannot update verified community route cache");
            }
        }
    }
    verified.truncate(K);
    verified
}

pub(in crate::internet::community) fn merge(
    points: impl IntoIterator<Item = Point>,
    limit: usize,
) -> Vec<Point> {
    let mut seen = HashSet::new();
    points
        .into_iter()
        .filter(|point| seen.insert(point.id().to_owned()))
        .take(limit)
        .collect()
}

fn read(directory: &Path) -> Result<Vec<Point>> {
    let path = directory.join(CACHE_NAME);
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    let bytes = crate::device_trust::read_private(&path)?;
    ensure!(
        bytes.len() <= 16 * 1024,
        "community node cache is too large"
    );
    let points: Vec<Point> = serde_json::from_slice(&bytes)?;
    ensure!(
        points.len() <= MAX_PEERS,
        "community node cache has too many entries"
    );
    for point in &points {
        point.validate()?;
    }
    Ok(merge(points, MAX_PEERS))
}

pub(in crate::internet::community) fn remembered(directory: &Path) -> Vec<Point> {
    read(directory).unwrap_or_else(|error| {
        tracing::debug!(%error, "ignoring unreadable community node cache");
        vec![]
    })
}

/// A successful past dial supplies a hint, not continued permission to
/// publish or contact an internal address after its bootstrap scope is removed.
pub(in crate::internet::community) fn scoped_cache(
    directory: &Path,
    configured: &[Point],
) -> Vec<Point> {
    remembered(directory)
        .into_iter()
        .filter(|point| super::admissible_hint(configured, point))
        .collect()
}

pub(super) fn remember(directory: &Path, verified: &[Point]) -> Result<()> {
    if verified.is_empty() {
        return Ok(());
    }
    let _lock = crate::device_trust::TrustStore::lock_at(directory)?;
    let old = read(directory)?;
    if verified.iter().all(|point| old.contains(point)) {
        return Ok(());
    }
    let next = merge(verified.iter().cloned().chain(old), MAX_PEERS);
    crate::private_file::write_atomic(&directory.join(CACHE_NAME), &serde_json::to_vec(&next)?)?;
    Ok(())
}

/// Two bounded rounds are enough for the peer-set stage. Do not allocate a
/// persistent connection for a cached hint or a recipient's UDP lease.
pub(in crate::internet::community) async fn refresh(
    seeds: Vec<Point>,
    directory: Option<&Path>,
) -> Vec<Point> {
    let mut found = Vec::new();
    let mut heard = Vec::new();
    let mut queried = HashSet::new();
    for round in 0..2 {
        let candidates = if round == 0 {
            seeds.clone()
        } else {
            std::mem::take(&mut heard)
        };
        let batch = merge(candidates, MAX_PEERS)
            .into_iter()
            .filter(|p| queried.insert((p.id().to_string(), p.address)))
            .collect::<Vec<_>>();
        let replies = stream::iter(
            batch
                .into_iter()
                .map(|point| async move { query(&point, None, None).await }),
        )
        .buffer_unordered(6)
        .collect::<Vec<_>>()
        .await;
        for reply in replies.into_iter().flatten() {
            found.push(reply.record.point);
            if round == 0 {
                heard.extend(reply.neighbors.into_iter().map(|r| r.point));
            }
        }
    }
    let found = merge(found, MAX_PEERS);
    if let Some(directory) = directory.filter(|_| !found.is_empty()) {
        let directory = directory.to_path_buf();
        let verified = found.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || remember(&directory, &verified))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
        {
            tracing::debug!(%error, "cannot update community node cache");
        }
    }
    found
}

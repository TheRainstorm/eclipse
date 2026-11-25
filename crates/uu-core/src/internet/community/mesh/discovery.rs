//! Peer exchange contains node hints only. Cache admission requires a real
//! handshake and a fresh self-signed advertisement from the pinned node.
use super::{quic, same_or_public, unix_now, Point, Record, MAX_DISCOVERY, MAX_HINTS, MAX_PEERS};
use crate::internet::community::signal;
use anyhow::{ensure, Result};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::Path, time::Duration};
use tokio::time::timeout;

const DISCOVER: Duration = Duration::from_millis(1400);
const CACHE_NAME: &str = "community-peers-v2.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lookup {
    pub(super) discover: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) record: Option<Record>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Found {
    pub(super) record: Record,
    pub(super) neighbors: Vec<Record>,
}

pub(super) async fn query(
    point: &Point,
    endpoint: Option<&quinn::Endpoint>,
    record: Option<Record>,
) -> Result<Found> {
    let mut reply: Found = timeout(DISCOVER, async {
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

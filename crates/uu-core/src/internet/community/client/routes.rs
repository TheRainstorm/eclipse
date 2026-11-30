//! Last rendezvous that answered a call for a private target. A shortcut only:
//! the normal pinned handshake, device authentication and ICE still run.
use super::mesh;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

const FILE: &str = "community-rendezvous-cache.json";
const LIMIT: usize = 32;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    target: [u8; 32],
    point: mesh::Point,
}

fn read(directory: &Path) -> Result<Vec<Entry>> {
    let path = directory.join(FILE);
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    let bytes = crate::device_trust::read_private(&path)?;
    ensure!(bytes.len() <= 32768, "community rendezvous cache too large");
    let entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
    ensure!(entries.len() <= LIMIT, "too many remembered rendezvous");
    Ok(entries)
}
pub(super) fn last(
    directory: &Path,
    target: &[u8; 32],
    configured: &[mesh::Point],
) -> Option<mesh::Point> {
    read(directory)
        .ok()?
        .into_iter()
        .find(|e| {
            &e.target == target
                && e.point.validate().is_ok()
                && mesh::admissible_hint(configured, &e.point)
        })
        .map(|e| e.point)
}
pub(super) fn remember(directory: &Path, target: [u8; 32], point: mesh::Point) -> Result<()> {
    let _guard = crate::device_trust::TrustStore::lock_at(directory)?;
    let mut entries = read(directory)?;
    if entries
        .first()
        .is_some_and(|e| e.target == target && e.point == point)
    {
        return Ok(());
    }
    entries.retain(|e| e.target != target);
    entries.truncate(LIMIT - 1);
    entries.insert(0, Entry { target, point });
    crate::private_file::write_atomic(&directory.join(FILE), &serde_json::to_vec(&entries)?)?;
    Ok(())
}

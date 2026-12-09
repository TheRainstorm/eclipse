//! The manifest contains only small summaries; reading the recent list never
//! decodes a timeline. A process lock covers publication and pruning.
use super::{Metric, Report, Role};
use anyhow::{ensure, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const PER_DEVICE: usize = 20;
const INDEX_LIMIT: u64 = 256 * 1024;
const REPORT_LIMIT: u64 = 3 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: Uuid,
    pub role: Role,
    #[serde(default)]
    pub device_name: String,
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub screen: Option<String>,
    pub resolution: Option<[u32; 2]>,
    pub samples_seen: u64,
    pub presented_fps: Option<f32>,
    pub rtt_ms: Option<f32>,
    owner: String,
}
impl Entry {
    fn from_report(device: &str, report: &Report) -> Self {
        let mean = |metric: Metric| {
            let summary = &report.summary[metric.index()];
            (summary.count > 0).then_some(summary.mean as f32)
        };
        Self {
            id: report.id,
            role: report.role,
            device_name: report.device_name.chars().take(96).collect(),
            started_at_ms: report.started_at_ms,
            duration_ms: report.duration_ms,
            screen: report.screen.clone(),
            resolution: report.resolution,
            samples_seen: report.samples_seen,
            presented_fps: mean(Metric::PresentedFps),
            rtt_ms: mean(Metric::RttMs),
            owner: device_hash(device),
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Index {
    version: u32,
    entries: Vec<Entry>,
}
impl Default for Index {
    fn default() -> Self {
        Self {
            version: 1,
            entries: Vec::new(),
        }
    }
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "stream report exceeds size limit"
    );
    Ok(bytes)
}
fn device_hash(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    aliases: HashSet<String>,
}
impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            aliases: Default::default(),
        }
    }
    /// Follow saved device redirects regardless of renames or changed routes.
    pub fn with_aliases(mut self, book: &crate::device_book::Book, selected: &str) -> Self {
        if let Ok(canonical) = book.device(selected) {
            if let Some(peer) = &canonical.peer {
                self.aliases.insert(device_hash(&super::peer_owner(peer)));
            }
            for p in &book.devices {
                if book
                    .device(&p.id)
                    .is_ok_and(|device| device.id == canonical.id)
                {
                    self.aliases.insert(device_hash(&p.id));
                }
            }
            for route in &canonical.routes {
                use crate::device_book::Destination;
                let key = match &route.destination {
                    Destination::Ip {
                        legacy_device: Some(id),
                        ..
                    } => format!("native:{id}"),
                    Destination::Plugin { plugin, device } => format!("plugin:{plugin}:{device}"),
                    _ => continue,
                };
                self.aliases.insert(device_hash(&key));
            }
        }
        self
    }
    fn visible(&self, owner: &str, selected: &str) -> bool {
        owner == selected || self.aliases.contains(selected) && self.aliases.contains(owner)
    }
    fn index(&self) -> Result<Index> {
        let path = self.root.join("index.json");
        let bytes = match read_bounded(&path, INDEX_LIMIT) {
            Ok(bytes) => bytes,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(Index::default())
            }
            Err(error) => return Err(error),
        };
        let index: Index = serde_json::from_slice(&bytes)?;
        ensure!(
            index.version == 1 && index.entries.len() <= crate::connection_history::LIMIT,
            "invalid stream report index"
        );
        Ok(index)
    }
    pub fn recent(&self, device: &str) -> Result<Vec<Entry>> {
        let key = device_hash(device);
        Ok(self
            .index()?
            .entries
            .into_iter()
            .filter(|e| e.role == Role::Viewer && self.visible(&e.owner, &key))
            .take(PER_DEVICE)
            .collect())
    }
    /// Entries for the global viewer history, including unsaved and ephemeral peers.
    pub fn recent_viewer(&self) -> Result<Vec<Entry>> {
        Ok(self
            .index()?
            .entries
            .into_iter()
            .filter(|entry| entry.role == Role::Viewer)
            .collect())
    }
    pub fn host_ids(&self) -> Result<Vec<Uuid>> {
        Ok(self
            .index()?
            .entries
            .into_iter()
            .filter(|e| e.role == Role::Host)
            .map(|e| e.id)
            .collect())
    }
    fn entry(&self, id: Uuid) -> Result<Option<Entry>> {
        Ok(self.index()?.entries.into_iter().find(|e| e.id == id))
    }
    fn lookup(&self, device: &str, id: Uuid) -> Result<Entry> {
        self.entry(id)?
            .filter(|e| e.role == Role::Viewer && self.visible(&e.owner, &device_hash(device)))
            .context("stream report is no longer available")
    }
    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(".lock"))?;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match lock.try_lock_exclusive() {
                Ok(()) => break,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < until =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(lock)
    }
    fn path(&self, id: Uuid, extension: &str) -> PathBuf {
        self.root.join(format!("{id}.{extension}"))
    }
    fn read_report(&self, id: Uuid) -> Result<Report> {
        let report: Report =
            serde_json::from_slice(&read_bounded(&self.path(id, "json"), REPORT_LIMIT)?)?;
        ensure!(
            report.id == id && report.samples.len() <= super::MAX_SAMPLES,
            "invalid stream report"
        );
        Ok(report)
    }
    pub fn load(&self, device: &str, id: Uuid) -> Result<Report> {
        self.lookup(device, id)?;
        let report = self.read_report(id)?;
        ensure!(report.role == Role::Viewer, "invalid viewer stream report");
        Ok(report)
    }
    pub fn load_host(&self, peer: &str, id: Uuid) -> Result<Report> {
        self.entry(id)?
            .filter(|e| e.role == Role::Host && e.owner == device_hash(peer))
            .context("host stream report is no longer available")?;
        let report = self.read_report(id)?;
        ensure!(report.role == Role::Host, "invalid host stream report");
        Ok(report)
    }
    pub fn load_viewer_by_id(&self, id: Uuid) -> Result<Report> {
        self.entry(id)?
            .filter(|entry| entry.role == Role::Viewer)
            .context("viewer stream report is no longer available")?;
        let report = self.read_report(id)?;
        ensure!(report.role == Role::Viewer, "invalid viewer stream report");
        Ok(report)
    }
    /// Publishing a report with the same lease ID again is idempotent.
    pub fn save(&self, device: &str, report: &Report) -> Result<()> {
        ensure!(
            !device.is_empty() && report.samples.len() <= super::MAX_SAMPLES,
            "invalid stream report"
        );
        let bytes = serde_json::to_vec(report)?;
        ensure!(
            bytes.len() as u64 <= REPORT_LIMIT,
            "stream report exceeds size limit"
        );
        let _guard = self.lock()?;
        let mut index = self.index()?;
        let item = Entry::from_report(device, report);
        if let Some(existing) = index.entries.iter().find(|e| e.id == item.id) {
            ensure!(
                existing.owner == item.owner && existing.role == item.role,
                "stream report belongs to another session"
            );
            return Ok(());
        }
        let owner = item.owner.clone();
        index.entries.push(item);
        index
            .entries
            .sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then(b.id.cmp(&a.id)));
        let mut seen = 0;
        index.entries.retain(|e| {
            if e.owner == owner && e.role == report.role {
                seen += 1;
                seen <= PER_DEVICE
            } else {
                true
            }
        });
        index.entries.truncate(crate::connection_history::LIMIT);
        if !index.entries.iter().any(|e| e.id == report.id) {
            return Ok(());
        }
        let manifest = serde_json::to_vec(&index)?;
        ensure!(
            manifest.len() as u64 <= INDEX_LIMIT,
            "stream report index exceeds size limit"
        );
        let json = self.path(report.id, "json");
        crate::private_file::write_atomic(&json, &bytes)?;
        if let Err(error) =
            crate::private_file::write_atomic(&self.root.join("index.json"), &manifest)
        {
            let _ = fs::remove_file(&json);
            return Err(error.into());
        }
        // Reconcile under the same writer lock. A process could have been
        // interrupted between publishing a trace and replacing its manifest
        // or after publishing the manifest but before deleting expired traces.
        let live: HashSet<_> = index.entries.into_iter().map(|entry| entry.id).collect();
        for file in fs::read_dir(&self.root)?.filter_map(Result::ok) {
            let path = file.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                if let Some(id) = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .and_then(|s| Uuid::parse_str(s).ok())
                {
                    if !live.contains(&id) {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_performance::Recording;
    #[test]
    fn viewer_history_filters_hosts_and_associates_verified_peers_when_later_saved() {
        use crate::device_book::{Book, Destination, Profile};
        let root = std::env::temp_dir().join(format!("eclipse-report-history-{}", Uuid::new_v4()));
        let store = Store::new(&root);
        let peer = "a".repeat(64);
        let viewer = Recording::new("Generated viewer".into(), 1).finish(1, 2);
        let host =
            Recording::with_id(Role::Host, Uuid::new_v4(), "Generated host".into(), 2).finish(1, 3);
        store
            .save(&super::super::peer_owner(&peer), &viewer)
            .unwrap();
        store.save("host", &host).unwrap();
        let mut later = Profile::new("Renamed", Destination::Unavailable("generated".into()));
        later.peer = Some(peer);
        let book = Book {
            devices: vec![later.clone()],
            ..Default::default()
        };
        let store = store.with_aliases(&book, &later.id);
        assert_eq!(
            store.recent_viewer().unwrap()[0].device_name,
            "Generated viewer"
        );
        assert_eq!(store.recent_viewer().unwrap().len(), 1);
        assert_eq!(store.recent(&later.id).unwrap()[0].id, viewer.id);
        assert_eq!(store.host_ids().unwrap(), [host.id]);
        assert_eq!(store.load_host("host", host.id).unwrap().id, host.id);
        assert!(store.load_host("foreign", host.id).is_err());
        assert!(store
            .load_host(&super::super::peer_owner(&"a".repeat(64)), viewer.id)
            .is_err());
        assert_eq!(store.load_viewer_by_id(viewer.id).unwrap().id, viewer.id);
        assert!(store.load_viewer_by_id(host.id).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn writes_only_numeric_data_and_small_manifest_then_prunes_and_resolves_old_profile() {
        use crate::device_book::{Book, Destination, Profile};
        let root = std::env::temp_dir().join(format!("eclipse-reports-{}", Uuid::new_v4()));
        let store = Store::new(&root);
        let mut a = Profile::new("Old", Destination::Unavailable("unused".into()));
        let b = Profile::new("Renamed", Destination::Unavailable("unused".into()));
        a.redirect = Some(b.id.clone());
        let book = Book {
            devices: vec![a.clone(), b.clone()],
            ..Default::default()
        };
        fs::create_dir_all(&root).unwrap();
        let orphan = store.path(Uuid::new_v4(), "json");
        fs::write(&orphan, b"interrupted publication").unwrap();
        let mut first = None;
        for i in 0..PER_DEVICE + 1 {
            let mut rec = Recording::new("Generated".into(), 1000 + i as u64);
            let mut values = [None; super::super::METRIC_COUNT];
            values[Metric::RttMs.index()] = Some(7.);
            rec.record(0, [0; 3], values);
            let report = rec.finish(5, 1005 + i as u64);
            first.get_or_insert(report.id);
            store.save(&a.id, &report).unwrap();
            store.save(&a.id, &report).unwrap();
        }
        let store = store.with_aliases(&book, &b.id);
        let recent = store.recent(&b.id).unwrap();
        assert_eq!(recent.len(), 20);
        assert_eq!(recent[0].rtt_ms, Some(7.));
        assert_eq!(recent[0].presented_fps, None);
        assert!(!store.path(first.unwrap(), "json").exists());
        assert!(!orphan.exists());
        assert!(!store.path(recent[0].id, "html").exists());
        assert!(store.load("unrelated", recent[0].id).is_err());
        assert_eq!(store.load(&b.id, recent[0].id).unwrap().id, recent[0].id);
        fs::remove_file(store.path(recent[0].id, "json")).unwrap();
        assert_eq!(store.recent(&a.id).unwrap().len(), 20);
        fs::remove_dir_all(root).unwrap();
    }
}

//! A location belongs to the receiver that committed the file. A sender can
//! ask to reveal that receipt, never supply a path for a shell to interpret.
use super::{Client, ControlMessage, TransferDirection, TransferStatus};
use anyhow::{ensure, Context, Result};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc;
use uuid::Uuid;

#[cfg(windows)]
pub(super) mod windows;

/// Store the identity of the file we actually wrote, without holding a file
/// open after completion (deleted files must not keep consuming disk space).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    volume: u64,
    index: u64,
    created: Option<SystemTime>,
}

impl Identity {
    pub(super) fn read(file: &std::fs::File) -> Result<Self> {
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "接收文件已失效");
        #[cfg(unix)]
        let (volume, index) = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(windows)]
        let (volume, index) = windows::identity(file)?;
        Ok(Self {
            volume,
            index,
            created: metadata.created().ok(),
        })
    }
}

#[derive(Clone)]
pub(super) struct Saved {
    pub path: PathBuf,
    pub identity: Identity,
}

impl Saved {
    fn verify(&self) -> Result<&Path> {
        let path = &self.path;
        ensure!(
            path.is_absolute() && path.parent().is_some(),
            "文件位置无效"
        );
        let meta = std::fs::symlink_metadata(path).context("文件已移动或删除")?;
        ensure!(meta.is_file(), "原文件已被替换");
        let current = std::fs::File::open(path).context("无法核对接收文件")?;
        ensure!(self.identity == Identity::read(&current)?, "原文件已被替换");
        Ok(path)
    }

    pub(super) fn reveal(&self) -> Result<()> {
        let path = self.verify()?;
        #[cfg(windows)]
        windows::reveal(self, path)?;
        #[cfg(target_os = "linux")]
        {
            let parent = path.parent().context("文件位置无效")?;
            let status = std::process::Command::new("xdg-open")
                .arg(parent)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .context("无法启动文件管理器")?;
            ensure!(status.success(), "文件管理器无法打开接收目录");
        }
        Ok(())
    }
}

const MAX_RECEIPTS: usize = 64;

#[derive(Default)]
pub(super) struct Received {
    entries: Mutex<VecDeque<(u64, Uuid, Saved)>>,
}

impl Received {
    pub(super) fn remember(
        &self,
        id: u64,
        path: &Path,
        identity: Option<Identity>,
    ) -> Option<Uuid> {
        let saved = Saved {
            path: path.to_owned(),
            identity: identity?,
        };
        let receipt = Uuid::new_v4();
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|(key, _, _)| *key != id);
        while entries.len() >= MAX_RECEIPTS {
            entries.pop_front();
        }
        entries.push_back((id, receipt, saved));
        Some(receipt)
    }

    pub(super) fn lookup(&self, id: u64, receipt: Uuid) -> Option<Saved> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find(|(key, token, _)| *key == id && *token == receipt)
            .map(|(_, _, saved)| saved.clone())
    }
}

#[derive(Clone)]
pub(super) enum Location {
    Local(Saved),
    Remote(Uuid),
}

#[derive(Default)]
pub(super) struct Viewer {
    pub sender: Option<mpsc::Sender<ControlMessage>>,
    request: Option<(u64, Uuid, Instant)>,
    error: Option<(u64, String)>,
}

impl Viewer {
    pub fn finish(&mut self, request: Uuid, error: Option<String>) {
        if let Some((id, expected, _)) = self.request {
            if request == expected {
                self.error = error.map(|message| (id, message.chars().take(256).collect()));
                self.request = None;
            }
        }
    }

    pub fn retire(&mut self) {
        self.sender = None;
        if let Some((id, _, _)) = self.request.take() {
            self.error = Some((id, "文件通道已关闭，无法确认是否已打开".into()));
        }
    }
}

impl Client {
    /// Status is separate from the transfer result. A shell error cannot
    /// change a successful upload into a failed transfer or cause a retry.
    pub fn location_status(&self, id: u64) -> (bool, Option<String>) {
        let mut viewer = self.locations.lock().unwrap();
        if let Some((_, request, started)) = viewer.request {
            if started.elapsed() > Duration::from_secs(10) {
                viewer.finish(request, Some("打开位置超时，请在接收端确认".into()));
            }
        }
        (
            viewer.request.is_some_and(|(key, _, _)| key == id),
            viewer
                .error
                .as_ref()
                .filter(|(key, _)| *key == id)
                .map(|(_, e)| e.clone()),
        )
    }

    pub fn open_location(&self, id: u64) {
        let location = self
            .transfers
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.transfer_id == id && matches!(t.status, TransferStatus::Completed { .. }))
            .map(|t| (t.direction, t.location.clone()));
        let Some((direction, location)) = location else {
            return;
        };
        let mut viewer = self.locations.lock().unwrap();
        if viewer.request.is_some() {
            return;
        }
        let request = Uuid::new_v4();
        viewer.error = None;
        viewer.request = Some((id, request, Instant::now()));
        let error = match (direction, location) {
            (TransferDirection::Upload, Some(Location::Remote(receipt))) => {
                let command = ControlMessage::Reveal {
                    transfer_id: id,
                    receipt,
                    request,
                };
                if self.available()
                    && viewer
                        .sender
                        .as_ref()
                        .is_some_and(|tx| tx.try_send(command).is_ok())
                {
                    return;
                }
                "文件通道已关闭，无法打开远端位置"
            }
            (TransferDirection::Upload, _) => "远端没有提供位置回执，请更新被控端",
            (TransferDirection::Download, Some(Location::Local(file))) => {
                let state = self.locations.clone();
                std::thread::spawn(move || {
                    let error = file.reveal().err().map(|e| e.to_string());
                    state.lock().unwrap().finish(request, error);
                });
                return;
            }
            _ => "无法核对本地接收文件",
        };
        viewer.finish(request, Some(error.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipts_are_channel_bound_and_verify_the_actual_renamed_file() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("report.txt");
        let renamed = root.path().join("report (1).txt");
        std::fs::write(&original, b"old").unwrap();
        std::fs::write(&renamed, b"new").unwrap();
        let book = Received::default();
        let identity = Identity::read(&std::fs::File::open(&renamed).unwrap()).unwrap();
        let token = book.remember(1, &renamed, Some(identity.clone())).unwrap();
        assert!(book.lookup(2, token).is_none());
        assert!(Received::default().lookup(1, token).is_none());
        let saved = book.lookup(1, token).unwrap();
        assert_eq!(saved.verify().unwrap(), renamed);
        std::fs::rename(&renamed, root.path().join("moved.txt")).unwrap();
        assert!(saved.verify().is_err());
        std::fs::rename(&original, &renamed).unwrap();
        assert!(saved.verify().is_err());
        for i in 2..=MAX_RECEIPTS as u64 + 1 {
            book.remember(i, &renamed, Some(identity.clone()));
        }
        assert!(book.lookup(1, token).is_none());
    }

    #[test]
    fn stale_replies_do_not_change_a_new_request() {
        let id = Uuid::new_v4();
        let mut state = Viewer {
            request: Some((7, id, Instant::now())),
            ..Default::default()
        };
        state.finish(Uuid::new_v4(), Some("stale".into()));
        assert!(state.request.is_some() && state.error.is_none());
        state.finish(id, None);
        assert!(state.request.is_none());
    }
}

//! High-throughput dual-mode file transfer (Direct P2P AES-256-GCM TCP stream + WebRTC DataChannel fallback).
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::Engine as _;
use bytes::Bytes;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;

pub(crate) const LABEL: &str = "eclipse-transfer-v1";
/// 512 KiB chunks over direct TCP+AES-GCM easily saturate 1 Gbps (100+ MB/s) with minimal syscall overhead.
pub const DIRECT_CHUNK_SIZE: usize = 512 * 1024;
/// 64 KiB chunks for WebRTC DataChannel fallback (SCTP-friendly).
pub const DC_CHUNK_SIZE: usize = 64 * 1024;
/// Sliding window for WebRTC DataChannel flow control.
const DC_WINDOW_BYTES: u64 = 2 * 1024 * 1024;
/// Batch ACK interval in bytes.
const ACK_INTERVAL_BYTES: u64 = 512 * 1024;
/// TCP socket send/recv buffer target (4 MiB).
const SOCKET_BUF_BYTES: usize = 4 * 1024 * 1024;
/// Max frame size on the wire (chunk + protocol overhead).
const MAX_WIRE_FRAME: usize = 2 * 1024 * 1024;
/// Timeout for attempting direct P2P TCP connection before falling back to DataChannel.
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

// Compact binary frame tags (1-byte tag avoids JSON/base64 bloat for chunks).
const TAG_CONTROL_JSON: u8 = 0x01;
const TAG_CHUNK: u8 = 0x02;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportMode {
    Pending,
    DirectP2p,
    DataChannel,
}

impl TransportMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "连接中",
            Self::DirectP2p => "P2P 直连高速",
            Self::DataChannel => "DataChannel 回退",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferStatus {
    Queued,
    Transferring,
    Verifying,
    Completed { saved_path: String },
    Cancelled { reason: String },
    Failed { reason: String },
}

impl TransferStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed { .. } | Self::Cancelled { .. } | Self::Failed { .. }
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
}

#[derive(Clone, Debug, Default)]
pub struct RemoteListing {
    pub request_id: u64,
    pub current_path: String,
    pub parent_path: Option<String>,
    pub entries: Vec<RemoteEntry>,
    pub error: Option<String>,
    pub loading: bool,
}

#[derive(Clone, Debug)]
pub struct TransferSnapshot {
    pub transfer_id: u64,
    pub direction: TransferDirection,
    pub file_name: String,
    pub local_path: PathBuf,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub speed_bytes_per_sec: f64,
    pub eta_secs: Option<f64>,
    pub mode: TransportMode,
    pub status: TransferStatus,
}

impl TransferSnapshot {
    pub fn progress(&self) -> f32 {
        if self.total_bytes == 0 {
            if matches!(self.status, TransferStatus::Completed { .. }) {
                1.0
            } else {
                0.0
            }
        } else {
            (self.transferred_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    DirectReady {
        port: u16,
        key_b64: String,
        token_b64: String,
    },
    Offer {
        transfer_id: u64,
        file_name: String,
        file_size: u64,
        sha256: String,
        mtime: u64,
    },
    Accept {
        transfer_id: u64,
        resume_offset: u64,
    },
    Ack {
        transfer_id: u64,
        acknowledged_offset: u64,
    },
    Finish {
        transfer_id: u64,
        sha256: String,
    },
    Complete {
        transfer_id: u64,
        saved_path: String,
    },
    Cancel {
        transfer_id: u64,
        reason: String,
    },
    ListDir {
        request_id: u64,
        path: String,
    },
    ListDirResult {
        request_id: u64,
        current_path: String,
        parent_path: Option<String>,
        entries: Vec<RemoteEntry>,
        error: Option<String>,
    },
    PullRequest {
        transfer_id: u64,
        remote_path: String,
    },
}

/// Encode a ControlMessage into our binary wire frame.
pub fn encode_control(msg: &ControlMessage) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(msg)?;
    let mut out = Vec::with_capacity(1 + json.len());
    out.push(TAG_CONTROL_JSON);
    out.extend_from_slice(&json);
    Ok(out)
}

/// Encode a raw chunk frame: `[TAG_CHUNK][transfer_id: u64 BE][offset: u64 BE][data...]`.
pub fn encode_chunk(transfer_id: u64, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 8 + 8 + data.len());
    out.push(TAG_CHUNK);
    out.extend_from_slice(&transfer_id.to_be_bytes());
    out.extend_from_slice(&offset.to_be_bytes());
    out.extend_from_slice(data);
    out
}

pub enum WireFrame<'a> {
    Control(ControlMessage),
    Chunk {
        transfer_id: u64,
        offset: u64,
        data: &'a [u8],
    },
}

pub fn decode_frame(raw: &[u8]) -> Result<WireFrame<'_>> {
    ensure!(!raw.is_empty(), "empty file transfer frame");
    match raw[0] {
        TAG_CONTROL_JSON => {
            let msg: ControlMessage = serde_json::from_slice(&raw[1..])
                .context("invalid file transfer control json")?;
            Ok(WireFrame::Control(msg))
        }
        TAG_CHUNK => {
            ensure!(raw.len() >= 17, "truncated chunk header");
            let transfer_id = u64::from_be_bytes(raw[1..9].try_into().unwrap());
            let offset = u64::from_be_bytes(raw[9..17].try_into().unwrap());
            Ok(WireFrame::Chunk {
                transfer_id,
                offset,
                data: &raw[17..],
            })
        }
        tag => bail!("unknown file transfer frame tag: 0x{tag:02x}"),
    }
}

/// Sanitize a remote-provided filename so it can never escape the target directory.
pub fn sanitize_file_name(raw: &str) -> Result<String> {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.');
    ensure!(
        !cleaned.is_empty() && cleaned != "." && cleaned != "..",
        "invalid or empty file name"
    );
    Ok(cleaned.chars().take(180).collect())
}

/// Resolve downloads directory from a Windows protected-service `user_data` path.
/// For portable installs (`<install>\eclipse-data\data`), maps to `<install>\downloads`.
/// Otherwise maps to `<user_data>\downloads`.
#[cfg(any(windows, test))]
fn downloads_dir_from_user_data(user_data: &Path) -> PathBuf {
    if user_data.file_name().is_some_and(|n| n == "data") {
        if let Some(parent) = user_data.parent() {
            if parent.file_name().is_some_and(|n| n == "eclipse-data") {
                if let Some(install_root) = parent.parent() {
                    return install_root.join("downloads");
                }
            }
        }
    }
    user_data.join("downloads")
}

/// Default receive directory: `<Eclipse install dir>/downloads` on Windows (resolving the
/// active user profile when running as the protected SYSTEM service so files never land in
/// `C:\Windows\System32\config\systemprofile\...`).
pub fn default_receive_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                let exe_lower = exe_dir.to_string_lossy().to_ascii_lowercase();
                let is_protected_service = exe_lower.contains("eclipseremotehost\\versions\\")
                    || exe_lower.contains("eclipseremotehost/versions/");
                if !is_protected_service {
                    return exe_dir.join("downloads");
                }
            }
        }
        if let Some(program_data) = std::env::var_os("ProgramData") {
            let active = PathBuf::from(program_data)
                .join("EclipseRemoteHost")
                .join("active-profile.json");
            if let Ok(raw) = std::fs::read_to_string(&active) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(user_data) = val.get("user_data").and_then(|v| v.as_str()) {
                        let path = PathBuf::from(user_data);
                        if path.is_absolute() {
                            return downloads_dir_from_user_data(&path);
                        }
                    }
                }
            }
        }
        if let Ok(cfg) = crate::Config::from_env() {
            return downloads_dir_from_user_data(&cfg.data_dir);
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let p = PathBuf::from(profile);
            if !p.to_string_lossy().to_ascii_lowercase().contains("systemprofile") {
                return p.join("Downloads").join("Eclipse");
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(cfg) = crate::Config::from_env() {
            return cfg.data_dir.join("downloads");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Downloads").join("Eclipse");
        }
    }
    std::env::temp_dir().join("Eclipse").join("downloads")
}

/// Choose a non-colliding destination path inside `dir`.
async fn unique_target_path(dir: &Path, sanitized_name: &str) -> PathBuf {
    let candidate = dir.join(sanitized_name);
    if !fs::try_exists(&candidate).await.unwrap_or(false) {
        return candidate;
    }
    let path = Path::new(sanitized_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(sanitized_name);
    let ext = path.extension().and_then(|e| e.to_str());
    for i in 1..=9999u32 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({i}).{e}"),
            _ => format!("{stem} ({i})"),
        };
        let next = dir.join(name);
        if !fs::try_exists(&next).await.unwrap_or(false) {
            return next;
        }
    }
    dir.join(format!("{sanitized_name}.{}", uuid::Uuid::new_v4()))
}

fn configure_high_speed_tcp(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = socket2::SockRef::from(stream);
    let _ = sock.set_send_buffer_size(SOCKET_BUF_BYTES);
    let _ = sock.set_recv_buffer_size(SOCKET_BUF_BYTES);
}

/// Encrypted length-prefixed framing over a raw TCP stream using AES-256-GCM.
/// Direction bit in nonce prevents cross-direction nonce reuse with the same session key.
struct EncryptedStream {
    key: LessSafeKey,
    tx_seq: u64,
    rx_seq: u64,
    dir_tx: u8,
    dir_rx: u8,
}

impl EncryptedStream {
    fn new(key_bytes: &[u8; 32], is_client: bool) -> Result<Self> {
        let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
            .map_err(|_| anyhow!("invalid AES-256-GCM key"))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
            tx_seq: 0,
            rx_seq: 0,
            dir_tx: if is_client { 1 } else { 2 },
            dir_rx: if is_client { 2 } else { 1 },
        })
    }

    fn make_nonce(dir: u8, seq: u64) -> Nonce {
        let mut raw = [0u8; 12];
        raw[0] = dir;
        raw[4..12].copy_from_slice(&seq.to_be_bytes());
        Nonce::assume_unique_for_key(raw)
    }

    async fn write_frame<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        plaintext: &[u8],
    ) -> Result<()> {
        ensure!(plaintext.len() <= MAX_WIRE_FRAME, "frame exceeds max size");
        let seq = self.tx_seq;
        self.tx_seq = self
            .tx_seq
            .checked_add(1)
            .ok_or_else(|| anyhow!("tx nonce counter exhausted"))?;
        let nonce = Self::make_nonce(self.dir_tx, seq);
        let mut buf = Vec::with_capacity(4 + plaintext.len() + AES_256_GCM.tag_len());
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(plaintext);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce, Aad::empty(), &mut buf[4..])
            .map_err(|_| anyhow!("AEAD seal failed"))?;
        buf.extend_from_slice(tag.as_ref());
        let wire_len = (buf.len() - 4) as u32;
        buf[0..4].copy_from_slice(&wire_len.to_be_bytes());
        writer.write_all(&buf).await?;
        Ok(())
    }

    /// Seal `buf[4..4+plain_len]` in place, write the 4-byte wire length and 16-byte AEAD tag,
    /// and flush to `writer` with zero heap allocations.
    async fn write_frame_in_place<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        buf: &mut [u8],
        plain_len: usize,
    ) -> Result<()> {
        let tag_len = AES_256_GCM.tag_len();
        ensure!(
            plain_len <= MAX_WIRE_FRAME && buf.len() >= 4 + plain_len + tag_len,
            "invalid in-place frame size"
        );
        let seq = self.tx_seq;
        self.tx_seq = self
            .tx_seq
            .checked_add(1)
            .ok_or_else(|| anyhow!("tx nonce counter exhausted"))?;
        let nonce = Self::make_nonce(self.dir_tx, seq);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce, Aad::empty(), &mut buf[4..4 + plain_len])
            .map_err(|_| anyhow!("AEAD seal failed"))?;
        buf[4 + plain_len..4 + plain_len + tag_len].copy_from_slice(tag.as_ref());
        let wire_len = (plain_len + tag_len) as u32;
        buf[0..4].copy_from_slice(&wire_len.to_be_bytes());
        writer.write_all(&buf[..4 + plain_len + tag_len]).await?;
        Ok(())
    }

    async fn read_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        scratch: &mut Vec<u8>,
    ) -> Result<Option<usize>> {
        let mut len_buf = [0u8; 4];
        match reader.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let wire_len = u32::from_be_bytes(len_buf) as usize;
        ensure!(
            wire_len >= AES_256_GCM.tag_len()
                && wire_len <= MAX_WIRE_FRAME + AES_256_GCM.tag_len(),
            "invalid encrypted frame length: {wire_len}"
        );
        scratch.resize(wire_len, 0);
        reader.read_exact(scratch).await?;
        let seq = self.rx_seq;
        self.rx_seq = self
            .rx_seq
            .checked_add(1)
            .ok_or_else(|| anyhow!("rx nonce counter exhausted"))?;
        let nonce = Self::make_nonce(self.dir_rx, seq);
        let plain_len = self
            .key
            .open_in_place(nonce, Aad::empty(), scratch)
            .map_err(|_| anyhow!("AEAD authentication failed"))?
            .len();
        Ok(Some(plain_len))
    }
}

enum PendingJob {
    Upload {
        transfer_id: u64,
        local_path: PathBuf,
    },
    Download {
        transfer_id: u64,
        remote_path: String,
    },
}

struct TransferEntry {
    transfer_id: u64,
    direction: TransferDirection,
    file_name: String,
    local_path: PathBuf,
    total_bytes: u64,
    transferred_bytes: u64,
    started_at: Option<Instant>,
    last_sample_at: Option<Instant>,
    last_sample_bytes: u64,
    speed_bytes_per_sec: f64,
    mode: TransportMode,
    status: TransferStatus,
    cancelled: Arc<AtomicBool>,
}

impl TransferEntry {
    fn snapshot(&self) -> TransferSnapshot {
        let eta_secs = if matches!(self.status, TransferStatus::Transferring)
            && self.speed_bytes_per_sec > 1.0
            && self.total_bytes > self.transferred_bytes
        {
            Some((self.total_bytes - self.transferred_bytes) as f64 / self.speed_bytes_per_sec)
        } else {
            None
        };
        TransferSnapshot {
            transfer_id: self.transfer_id,
            direction: self.direction,
            file_name: self.file_name.clone(),
            local_path: self.local_path.clone(),
            total_bytes: self.total_bytes,
            transferred_bytes: self.transferred_bytes,
            speed_bytes_per_sec: self.speed_bytes_per_sec,
            eta_secs,
            mode: self.mode,
            status: self.status.clone(),
        }
    }

    fn update_progress(&mut self, bytes: u64, mode: TransportMode) {
        self.mode = mode;
        self.transferred_bytes = bytes.min(self.total_bytes);
        let now = Instant::now();
        if self.started_at.is_none() {
            self.started_at = Some(now);
            self.last_sample_at = Some(now);
            self.last_sample_bytes = bytes;
            return;
        }
        if let Some(last) = self.last_sample_at {
            let dt = now.duration_since(last).as_secs_f64();
            if dt >= 0.25 {
                let delta = bytes.saturating_sub(self.last_sample_bytes) as f64;
                let instant_speed = delta / dt;
                self.speed_bytes_per_sec = if self.speed_bytes_per_sec <= 0.1 {
                    instant_speed
                } else {
                    self.speed_bytes_per_sec * 0.65 + instant_speed * 0.35
                };
                self.last_sample_at = Some(now);
                self.last_sample_bytes = bytes;
            }
        }
    }
}

/// Shared client-side file transfer state, attached to `MediaStats`.
pub struct Client {
    next_id: AtomicU64,
    next_list_id: AtomicU64,
    available: AtomicBool,
    direct_active: AtomicBool,
    stopped: AtomicBool,
    queue_notify: Notify,
    pending_queue: Mutex<VecDeque<PendingJob>>,
    pending_list_dir: Mutex<Option<(u64, String)>>,
    listing: Mutex<RemoteListing>,
    transfers: Mutex<Vec<TransferEntry>>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            next_list_id: AtomicU64::new(1),
            available: AtomicBool::new(false),
            direct_active: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            queue_notify: Notify::new(),
            pending_queue: Mutex::new(VecDeque::new()),
            pending_list_dir: Mutex::new(None),
            listing: Mutex::new(RemoteListing::default()),
            transfers: Mutex::new(Vec::new()),
        }
    }

    pub fn available(&self) -> bool {
        self.available.load(Ordering::Acquire) && !self.stopped.load(Ordering::Acquire)
    }

    pub fn direct_active(&self) -> bool {
        self.direct_active.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.available.store(false, Ordering::Release);
        self.direct_active.store(false, Ordering::Release);
        self.queue_notify.notify_waiters();
    }

    /// Request a directory listing from the remote host (empty path returns quick roots).
    pub fn list_remote_dir(&self, path: impl Into<String>) -> u64 {
        let req_id = self.next_list_id.fetch_add(1, Ordering::AcqRel);
        let path = path.into();
        {
            let mut listing = self.listing.lock().unwrap();
            listing.request_id = req_id;
            listing.loading = true;
            listing.error = None;
        }
        *self.pending_list_dir.lock().unwrap() = Some((req_id, path));
        self.queue_notify.notify_waiters();
        req_id
    }

    pub fn remote_listing(&self) -> RemoteListing {
        self.listing.lock().unwrap().clone()
    }

    fn apply_listing_result(
        &self,
        request_id: u64,
        current_path: String,
        parent_path: Option<String>,
        entries: Vec<RemoteEntry>,
        error: Option<String>,
    ) {
        let mut listing = self.listing.lock().unwrap();
        if request_id >= listing.request_id {
            listing.request_id = request_id;
            listing.current_path = current_path;
            listing.parent_path = parent_path;
            listing.entries = entries;
            listing.error = error;
            listing.loading = false;
        }
    }

    pub fn send_file(&self, path: PathBuf) -> Result<u64> {
        let meta = std::fs::metadata(&path)
            .with_context(|| format!("无法读取文件信息：{}", path.display()))?;
        ensure!(meta.is_file(), "目前仅支持发送单个普通文件");
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("无效文件名"))?
            .to_owned();
        let transfer_id = self.next_id.fetch_add(1, Ordering::AcqRel);
        let entry = TransferEntry {
            transfer_id,
            direction: TransferDirection::Upload,
            file_name,
            local_path: path.clone(),
            total_bytes: meta.len(),
            transferred_bytes: 0,
            started_at: None,
            last_sample_at: None,
            last_sample_bytes: 0,
            speed_bytes_per_sec: 0.0,
            mode: if self.direct_active() {
                TransportMode::DirectP2p
            } else {
                TransportMode::Pending
            },
            status: TransferStatus::Queued,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        self.transfers.lock().unwrap().push(entry);
        self.pending_queue
            .lock()
            .unwrap()
            .push_back(PendingJob::Upload {
                transfer_id,
                local_path: path,
            });
        self.queue_notify.notify_one();
        Ok(transfer_id)
    }

    /// Queue a Remote -> Local file download into the local `default_receive_dir()`.
    pub fn pull_file(
        &self,
        remote_path: String,
        file_name: String,
        file_size: u64,
    ) -> Result<u64> {
        ensure!(!remote_path.trim().is_empty(), "远端文件路径不能为空");
        let transfer_id = self.next_id.fetch_add(1, Ordering::AcqRel);
        let entry = TransferEntry {
            transfer_id,
            direction: TransferDirection::Download,
            file_name,
            local_path: default_receive_dir(),
            total_bytes: file_size,
            transferred_bytes: 0,
            started_at: None,
            last_sample_at: None,
            last_sample_bytes: 0,
            speed_bytes_per_sec: 0.0,
            mode: if self.direct_active() {
                TransportMode::DirectP2p
            } else {
                TransportMode::Pending
            },
            status: TransferStatus::Queued,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        self.transfers.lock().unwrap().push(entry);
        self.pending_queue
            .lock()
            .unwrap()
            .push_back(PendingJob::Download {
                transfer_id,
                remote_path,
            });
        self.queue_notify.notify_one();
        Ok(transfer_id)
    }

    fn set_total_bytes(&self, transfer_id: u64, total_bytes: u64, file_name: Option<&str>) {
        let mut guard = self.transfers.lock().unwrap();
        if let Some(t) = guard.iter_mut().find(|e| e.transfer_id == transfer_id) {
            t.total_bytes = total_bytes;
            if let Some(name) = file_name {
                t.file_name = name.to_owned();
            }
        }
    }

    pub fn cancel(&self, transfer_id: u64) {
        let mut guard = self.transfers.lock().unwrap();
        if let Some(entry) = guard.iter_mut().find(|e| e.transfer_id == transfer_id) {
            entry.cancelled.store(true, Ordering::Release);
            if !entry.status.is_terminal() {
                entry.status = TransferStatus::Cancelled {
                    reason: "已取消".into(),
                };
            }
        }
    }

    pub fn dismiss(&self, transfer_id: u64) {
        let mut guard = self.transfers.lock().unwrap();
        guard.retain(|e| e.transfer_id != transfer_id || !e.status.is_terminal());
    }

    pub fn snapshot(&self) -> Vec<TransferSnapshot> {
        self.transfers
            .lock()
            .unwrap()
            .iter()
            .map(TransferEntry::snapshot)
            .collect()
    }

    pub fn has_visible_transfers(&self) -> bool {
        !self.transfers.lock().unwrap().is_empty()
    }

    fn cancel_flag(&self, transfer_id: u64) -> Option<Arc<AtomicBool>> {
        self.transfers
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.transfer_id == transfer_id)
            .map(|e| e.cancelled.clone())
    }

    fn update_status(&self, transfer_id: u64, status: TransferStatus, mode: Option<TransportMode>) {
        let mut guard = self.transfers.lock().unwrap();
        if let Some(entry) = guard.iter_mut().find(|e| e.transfer_id == transfer_id) {
            if let Some(m) = mode {
                entry.mode = m;
            }
            if matches!(status, TransferStatus::Completed { .. }) {
                entry.transferred_bytes = entry.total_bytes;
                if let Some(started) = entry.started_at {
                    let elapsed = started.elapsed().as_secs_f64();
                    if elapsed > 0.001 && entry.total_bytes > 0 {
                        entry.speed_bytes_per_sec = entry.total_bytes as f64 / elapsed;
                    }
                }
            }
            entry.status = status;
        }
    }

    fn update_progress(&self, transfer_id: u64, bytes: u64, mode: TransportMode) {
        let mut guard = self.transfers.lock().unwrap();
        if let Some(entry) = guard.iter_mut().find(|e| e.transfer_id == transfer_id) {
            entry.update_progress(bytes, mode);
        }
    }
}

pub(crate) fn accepts(channel: &RTCDataChannel) -> bool {
    channel.label() == LABEL
        && channel.ordered()
        && channel.max_retransmits() == 0
        && channel.max_packet_lifetime() == 0
}

/// Host-side receiver state for an in-flight file transfer.
struct ActiveReceive {
    transfer_id: u64,
    sanitized_name: String,
    part_path: PathBuf,
    file: File,
    expected_size: u64,
    written: u64,
    last_acked: u64,
    expected_sha256: String,
    hasher: Sha256,
}

async fn build_dir_listing(receive_dir: &Path, path: &str) -> ControlMessage {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        let mut entries = Vec::new();
        let _ = fs::create_dir_all(receive_dir).await;
        entries.push(RemoteEntry {
            name: "Eclipse 下载目录".into(),
            path: receive_dir.display().to_string(),
            is_dir: true,
            size: 0,
            mtime: 0,
        });
        #[cfg(windows)]
        {
            for letter in b'A'..=b'Z' {
                let drive = format!("{}:\\", letter as char);
                if Path::new(&drive).exists() {
                    entries.push(RemoteEntry {
                        name: format!("本地磁盘 ({}:)", letter as char),
                        path: drive,
                        is_dir: true,
                        size: 0,
                        mtime: 0,
                    });
                }
            }
        }
        #[cfg(not(windows))]
        {
            if let Some(home) = std::env::var_os("HOME") {
                let hp = PathBuf::from(home);
                if hp.exists() {
                    entries.push(RemoteEntry {
                        name: "主目录 (~)".into(),
                        path: hp.display().to_string(),
                        is_dir: true,
                        size: 0,
                        mtime: 0,
                    });
                }
            }
            entries.push(RemoteEntry {
                name: "根目录 (/)".into(),
                path: "/".into(),
                is_dir: true,
                size: 0,
                mtime: 0,
            });
        }
        return ControlMessage::ListDirResult {
            request_id: 0,
            current_path: String::new(),
            parent_path: None,
            entries,
            error: None,
        };
    }

    let dir = PathBuf::from(trimmed);
    let mut rd = match fs::read_dir(&dir).await {
        Ok(rd) => rd,
        Err(e) => {
            return ControlMessage::ListDirResult {
                request_id: 0,
                current_path: trimmed.to_owned(),
                parent_path: dir
                    .parent()
                    .map(|p| p.display().to_string())
                    .or_else(|| Some(String::new())),
                entries: Vec::new(),
                error: Some(format!("无法读取目录：{e}")),
            };
        }
    };

    let mut entries = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        if entries.len() >= 500 {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path().display().to_string();
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(RemoteEntry {
            name,
            path: entry_path,
            is_dir,
            size,
            mtime,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let parent_path = dir
        .parent()
        .map(|p| p.display().to_string())
        .filter(|p| !p.is_empty() && p != trimmed)
        .or_else(|| Some(String::new()));

    ControlMessage::ListDirResult {
        request_id: 0,
        current_path: trimmed.to_owned(),
        parent_path,
        entries,
        error: None,
    }
}

async fn handle_host_frame(
    raw: &[u8],
    receive_dir: &Path,
    active: &mut HashMap<u64, ActiveReceive>,
    active_pulls: &mut HashMap<u64, tokio::sync::oneshot::Sender<Result<u64>>>,
    pull_cancels: &mut HashMap<u64, Arc<AtomicBool>>,
    reply_tx: &mpsc::Sender<Vec<u8>>,
    send_acks: bool,
    chunk_size: usize,
) -> Result<()> {
    match decode_frame(raw)? {
        WireFrame::Control(ControlMessage::Offer {
            transfer_id,
            file_name,
            file_size,
            sha256,
            mtime,
        }) => {
            let sanitized_name = match sanitize_file_name(&file_name) {
                Ok(n) => n,
                Err(e) => {
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: format!("非法文件名：{e}"),
                        })?)
                        .await;
                    return Ok(());
                }
            };
            fs::create_dir_all(receive_dir).await?;
            let part_tag = if !sha256.is_empty() {
                sha256.chars().take(16).collect::<String>()
            } else {
                format!("{file_size}-{mtime}")
            };
            let part_path = receive_dir.join(format!(".{sanitized_name}.{part_tag}.part"));
            let mut resume_offset = 0u64;
            let mut hasher = Sha256::new();
            if fs::try_exists(&part_path).await.unwrap_or(false) {
                if let Ok(meta) = fs::metadata(&part_path).await {
                    if meta.is_file() && meta.len() <= file_size {
                        resume_offset = meta.len();
                        // Hash existing partial bytes so Finish verification stays exact.
                        let mut existing = File::open(&part_path).await?;
                        let mut buf = vec![0u8; 256 * 1024];
                        let mut remaining = resume_offset;
                        while remaining > 0 {
                            let to_read = (remaining as usize).min(buf.len());
                            let n = existing.read(&mut buf[..to_read]).await?;
                            if n == 0 {
                                break;
                            }
                            hasher.update(&buf[..n]);
                            remaining -= n as u64;
                        }
                    }
                }
            }
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .open(&part_path)
                .await?;
            file.set_len(resume_offset).await?;
            file.seek(std::io::SeekFrom::Start(resume_offset)).await?;

            active.insert(
                transfer_id,
                ActiveReceive {
                    transfer_id,
                    sanitized_name,
                    part_path,
                    file,
                    expected_size: file_size,
                    written: resume_offset,
                    last_acked: resume_offset,
                    expected_sha256: sha256,
                    hasher,
                },
            );
            let _ = reply_tx
                .send(encode_control(&ControlMessage::Accept {
                    transfer_id,
                    resume_offset,
                })?)
                .await;
        }
        WireFrame::Chunk {
            transfer_id,
            offset,
            data,
        } => {
            if let Some(rx) = active.get_mut(&transfer_id) {
                if offset != rx.written {
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: format!(
                                "分块偏移不连续：期望 {}，收到 {}",
                                rx.written, offset
                            ),
                        })?)
                        .await;
                    active.remove(&transfer_id);
                    return Ok(());
                }
                rx.file.write_all(data).await?;
                rx.hasher.update(data);
                rx.written += data.len() as u64;
                if send_acks
                    && (rx.written - rx.last_acked >= ACK_INTERVAL_BYTES
                        || rx.written >= rx.expected_size)
                {
                    rx.last_acked = rx.written;
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Ack {
                            transfer_id,
                            acknowledged_offset: rx.written,
                        })?)
                        .await;
                }
            }
        }
        WireFrame::Control(ControlMessage::Finish {
            transfer_id,
            sha256,
        }) => {
            if let Some(mut rx) = active.remove(&transfer_id) {
                rx.file.flush().await?;
                drop(rx.file);
                let actual_sha = hex::encode(rx.hasher.finalize());
                let expected = if !sha256.is_empty() {
                    sha256
                } else {
                    rx.expected_sha256
                };
                if rx.written != rx.expected_size {
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: format!(
                                "文件大小不匹配：期望 {} 字节，实际 {} 字节",
                                rx.expected_size, rx.written
                            ),
                        })?)
                        .await;
                    return Ok(());
                }
                if !expected.is_empty() && actual_sha != expected {
                    let _ = fs::remove_file(&rx.part_path).await;
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: "SHA-256 校验失败".into(),
                        })?)
                        .await;
                    return Ok(());
                }
                let target = unique_target_path(receive_dir, &rx.sanitized_name).await;
                fs::rename(&rx.part_path, &target).await?;
                tracing::info!(
                    transfer_id = rx.transfer_id,
                    path = %target.display(),
                    bytes = rx.written,
                    "file transfer completed on host"
                );
                let _ = reply_tx
                    .send(encode_control(&ControlMessage::Complete {
                        transfer_id,
                        saved_path: target.display().to_string(),
                    })?)
                    .await;
            }
        }
        WireFrame::Control(ControlMessage::ListDir { request_id, path }) => {
            let mut result = build_dir_listing(receive_dir, &path).await;
            if let ControlMessage::ListDirResult {
                request_id: ref mut id,
                ..
            } = result
            {
                *id = request_id;
            }
            let _ = reply_tx.send(encode_control(&result)?).await;
        }
        WireFrame::Control(ControlMessage::PullRequest {
            transfer_id,
            remote_path,
        }) => {
            let path = PathBuf::from(&remote_path);
            let meta = match fs::metadata(&path).await {
                Ok(m) if m.is_file() => m,
                Ok(_) => {
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: "目标不是普通文件".into(),
                        })?)
                        .await;
                    return Ok(());
                }
                Err(e) => {
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: format!("无法读取远端文件：{e}"),
                        })?)
                        .await;
                    return Ok(());
                }
            };
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("download.bin")
                .to_owned();
            let file_size = meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);

            let (accept_tx, accept_rx) = tokio::sync::oneshot::channel::<Result<u64>>();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            active_pulls.insert(transfer_id, accept_tx);
            pull_cancels.insert(transfer_id, cancel_flag.clone());

            let _ = reply_tx
                .send(encode_control(&ControlMessage::Offer {
                    transfer_id,
                    file_name,
                    file_size,
                    sha256: String::new(),
                    mtime,
                })?)
                .await;

            let tx = reply_tx.clone();
            tokio::spawn(async move {
                let resume_offset = match tokio::time::timeout(Duration::from_secs(15), accept_rx)
                    .await
                {
                    Ok(Ok(Ok(off))) => off,
                    _ => return,
                };
                let Ok(mut file) = File::open(&path).await else {
                    if let Ok(frame) = encode_control(&ControlMessage::Cancel {
                        transfer_id,
                        reason: "无法打开远端文件".into(),
                    }) {
                        let _ = tx.send(frame).await;
                    }
                    return;
                };
                let mut hasher = Sha256::new();
                let mut buf = vec![0u8; chunk_size];
                if resume_offset > 0 {
                    let mut remaining = resume_offset;
                    while remaining > 0 {
                        let to_read = (remaining as usize).min(buf.len());
                        match file.read(&mut buf[..to_read]).await {
                            Ok(0) => break,
                            Ok(n) => {
                                hasher.update(&buf[..n]);
                                remaining -= n as u64;
                            }
                            Err(_) => return,
                        }
                    }
                }
                let mut offset = resume_offset;
                while offset < file_size {
                    if cancel_flag.load(Ordering::Acquire) {
                        return;
                    }
                    match file.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            hasher.update(&buf[..n]);
                            let chunk = encode_chunk(transfer_id, offset, &buf[..n]);
                            if tx.send(chunk).await.is_err() {
                                return;
                            }
                            offset += n as u64;
                        }
                        Err(e) => {
                            if let Ok(frame) = encode_control(&ControlMessage::Cancel {
                                transfer_id,
                                reason: format!("读取远端文件失败：{e}"),
                            }) {
                                let _ = tx.send(frame).await;
                            }
                            return;
                        }
                    }
                }
                let sha256 = hex::encode(hasher.finalize());
                if let Ok(finish) = encode_control(&ControlMessage::Finish {
                    transfer_id,
                    sha256,
                }) {
                    let _ = tx.send(finish).await;
                }
            });
        }
        WireFrame::Control(ControlMessage::Accept {
            transfer_id,
            resume_offset,
        }) => {
            if let Some(tx) = active_pulls.remove(&transfer_id) {
                let _ = tx.send(Ok(resume_offset));
            }
        }
        WireFrame::Control(ControlMessage::Cancel {
            transfer_id,
            reason,
        }) => {
            tracing::info!(transfer_id, %reason, "file transfer cancelled");
            if let Some(flag) = pull_cancels.remove(&transfer_id) {
                flag.store(true, Ordering::Release);
            }
            if let Some(tx) = active_pulls.remove(&transfer_id) {
                let _ = tx.send(Err(anyhow!("{reason}")));
            }
            active.remove(&transfer_id);
        }
        WireFrame::Control(ControlMessage::Complete { transfer_id, .. }) => {
            pull_cancels.remove(&transfer_id);
        }
        _ => {}
    }
    Ok(())
}

/// Host-side entry point when `eclipse-transfer-v1` DataChannel arrives.
pub(crate) fn host_channel(
    channel: Arc<RTCDataChannel>,
    receive_dir: PathBuf,
    tasks: Arc<crate::native_tasks::Tasks>,
) {
    let (dc_rx_tx, mut dc_rx_rx) = mpsc::channel::<Vec<u8>>(256);
    channel.on_message(Box::new(move |msg| {
        let tx = dc_rx_tx.clone();
        Box::pin(async move {
            let _ = tx.send(msg.data.to_vec()).await;
        })
    }));

    let open_notify = Arc::new(Notify::new());
    let opened = open_notify.clone();
    channel.on_open(Box::new(move || {
        opened.notify_one();
        Box::pin(async {})
    }));

    tasks.spawn("file_transfer_host", |mut stop| async move {
        if channel.ready_state() != RTCDataChannelState::Open {
            tokio::select! {
                _ = tokio::time::timeout(Duration::from_secs(15), open_notify.notified()) => {}
                _ = stop.changed() => return,
            }
        }
        if channel.ready_state() != RTCDataChannelState::Open {
            return;
        }

        // Bind an ephemeral direct TCP listener for high-speed P2P transfer.
        let mut session_key = [0u8; 32];
        let mut session_token = [0u8; 16];
        let rng = SystemRandom::new();
        let direct_listener = if rng.fill(&mut session_key).is_ok()
            && rng.fill(&mut session_token).is_ok()
        {
            match TcpListener::bind("0.0.0.0:0").await {
                Ok(listener) => {
                    if let Ok(addr) = listener.local_addr() {
                        let ready = ControlMessage::DirectReady {
                            port: addr.port(),
                            key_b64: base64::engine::general_purpose::STANDARD.encode(session_key),
                            token_b64: base64::engine::general_purpose::STANDARD
                                .encode(session_token),
                        };
                        if let Ok(frame) = encode_control(&ready) {
                            let _ = channel.send(&Bytes::from(frame)).await;
                        }
                        Some(listener)
                    } else {
                        None
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to bind direct file transfer listener; using DataChannel");
                    None
                }
            }
        } else {
            None
        };

        // Spawn direct listener task if bound.
        let direct_receive_dir = receive_dir.clone();
        let direct_handle = direct_listener.map(|listener| {
            tokio::spawn(async move {
                loop {
                    let Ok((stream, peer_addr)) = listener.accept().await else {
                        break;
                    };
                    configure_high_speed_tcp(&stream);
                    let dir = direct_receive_dir.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            run_direct_host_connection(stream, session_key, session_token, dir)
                                .await
                        {
                            tracing::debug!(%peer_addr, error = %e, "direct file transfer connection ended");
                        }
                    });
                }
            })
        });

        // Serve fallback DataChannel frames.
        let (reply_tx, mut reply_rx) = mpsc::channel::<Vec<u8>>(128);
        let reply_dc = channel.clone();
        let reply_task = tokio::spawn(async move {
            while let Some(frame) = reply_rx.recv().await {
                if reply_dc.send(&Bytes::from(frame)).await.is_err() {
                    break;
                }
            }
        });

        let mut active: HashMap<u64, ActiveReceive> = HashMap::new();
        let mut active_pulls: HashMap<u64, tokio::sync::oneshot::Sender<Result<u64>>> =
            HashMap::new();
        let mut pull_cancels: HashMap<u64, Arc<AtomicBool>> = HashMap::new();
        loop {
            let raw = tokio::select! {
                _ = stop.changed() => break,
                msg = dc_rx_rx.recv() => match msg {
                    Some(raw) => raw,
                    None => break,
                }
            };
            if let Err(e) = handle_host_frame(
                &raw,
                &receive_dir,
                &mut active,
                &mut active_pulls,
                &mut pull_cancels,
                &reply_tx,
                true,
                DC_CHUNK_SIZE,
            )
            .await
            {
                tracing::warn!(error = %e, "file transfer DataChannel frame error");
            }
        }

        drop(reply_tx);
        reply_task.abort();
        if let Some(h) = direct_handle {
            h.abort();
        }
    });
}

async fn run_direct_host_connection(
    stream: TcpStream,
    session_key: [u8; 32],
    expected_token: [u8; 16],
    receive_dir: PathBuf,
) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let mut token_buf = [0u8; 16];
    tokio::time::timeout(Duration::from_secs(5), reader.read_exact(&mut token_buf))
        .await
        .context("direct auth timeout")??;
    ensure!(
        bool::from(token_buf.ct_eq(&expected_token)),
        "invalid direct file transfer token"
    );
    // Acknowledge handshake.
    writer.write_all(b"OK").await?;

    let mut rx_crypto = EncryptedStream::new(&session_key, false)?;
    let mut tx_crypto = EncryptedStream::new(&session_key, false)?;

    let (reply_tx, mut reply_rx) = mpsc::channel::<Vec<u8>>(128);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = reply_rx.recv().await {
            if tx_crypto.write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    let mut active: HashMap<u64, ActiveReceive> = HashMap::new();
    let mut active_pulls: HashMap<u64, tokio::sync::oneshot::Sender<Result<u64>>> = HashMap::new();
    let mut pull_cancels: HashMap<u64, Arc<AtomicBool>> = HashMap::new();
    let mut scratch = Vec::with_capacity(DIRECT_CHUNK_SIZE + 64);
    while let Some(plain_len) = rx_crypto.read_frame(&mut reader, &mut scratch).await? {
        handle_host_frame(
            &scratch[..plain_len],
            &receive_dir,
            &mut active,
            &mut active_pulls,
            &mut pull_cancels,
            &reply_tx,
            false,
            DIRECT_CHUNK_SIZE,
        )
        .await?;
    }

    drop(reply_tx);
    let _ = writer_task.await;
    Ok(())
}

/// Compute SHA-256 of a local file asynchronously without blocking the executor.
async fn compute_file_sha256(path: &Path) -> Result<(u64, u64, String)> {
    let meta = fs::metadata(path).await?;
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut file = File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 512 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((size, mtime, hex::encode(hasher.finalize())))
}

/// Client-side entry point: creates `eclipse-transfer-v1` DataChannel, negotiates direct P2P TCP if possible,
/// and drives queued file transfers with live progress reporting.
pub(crate) async fn viewer_channel(
    pc: &Arc<RTCPeerConnection>,
    client: Arc<Client>,
    lan_peer: Option<IpAddr>,
    tasks: Arc<crate::native_tasks::Tasks>,
) -> Result<Arc<RTCDataChannel>> {
    let channel = pc.create_data_channel(LABEL, None).await?;
    let (dc_rx_tx, mut dc_rx_rx) = mpsc::channel::<Vec<u8>>(256);
    channel.on_message(Box::new(move |msg| {
        let tx = dc_rx_tx.clone();
        Box::pin(async move {
            let _ = tx.send(msg.data.to_vec()).await;
        })
    }));

    let open_notify = Arc::new(Notify::new());
    let opened = open_notify.clone();
    channel.on_open(Box::new(move || {
        opened.notify_one();
        Box::pin(async {})
    }));

    let close_client = client.clone();
    channel.on_close(Box::new(move || {
        close_client.available.store(false, Ordering::Release);
        close_client.direct_active.store(false, Ordering::Release);
        Box::pin(async {})
    }));

    let dc = channel.clone();
    let pc_weak = Arc::downgrade(pc);
    tasks.spawn("file_transfer_viewer", |mut stop| async move {
        if dc.ready_state() != RTCDataChannelState::Open {
            tokio::select! {
                _ = tokio::time::timeout(Duration::from_secs(15), open_notify.notified()) => {}
                _ = stop.changed() => return,
            }
        }
        if dc.ready_state() != RTCDataChannelState::Open {
            return;
        }
        client.available.store(true, Ordering::Release);
        client.queue_notify.notify_waiters();

        // Wait briefly for DirectReady from host so the first transfer can immediately use Direct P2P.
        let mut direct_info: Option<(u16, [u8; 32], [u8; 16])> = None;
        let mut buffered_ctrl: VecDeque<ControlMessage> = VecDeque::new();
        if let Ok(Some(raw)) = tokio::time::timeout(Duration::from_millis(600), dc_rx_rx.recv()).await
        {
            if let Ok(WireFrame::Control(msg)) = decode_frame(&raw) {
                if let ControlMessage::DirectReady {
                    port,
                    key_b64,
                    token_b64,
                } = msg
                {
                    if let (Ok(k), Ok(t)) = (
                        base64::engine::general_purpose::STANDARD.decode(key_b64),
                        base64::engine::general_purpose::STANDARD.decode(token_b64),
                    ) {
                        if k.len() == 32 && t.len() == 16 {
                            let mut key = [0u8; 32];
                            let mut token = [0u8; 16];
                            key.copy_from_slice(&k);
                            token.copy_from_slice(&t);
                            direct_info = Some((port, key, token));
                        }
                    }
                } else {
                    buffered_ctrl.push_back(msg);
                }
            }
        }

        // Try establishing Direct P2P TCP stream if host offered one.
        let mut direct_conn: Option<(
            tokio::net::tcp::OwnedReadHalf,
            tokio::net::tcp::OwnedWriteHalf,
            EncryptedStream,
            EncryptedStream,
        )> = None;

        if let Some((port, key, token)) = direct_info {
            let mut candidate_ips: Vec<IpAddr> = Vec::new();
            if let Some(ip) = lan_peer {
                candidate_ips.push(ip);
            }
            if let Some(pc_ref) = pc_weak.upgrade() {
                if let Some(path) = crate::connection_info::selected_path(&pc_ref).await {
                    if !path.relayed() {
                        let ip = path.remote.address.ip();
                        if !candidate_ips.contains(&ip) {
                            candidate_ips.push(ip);
                        }
                    }
                }
            }
            for ip in candidate_ips {
                let addr = SocketAddr::new(ip, port);
                if let Ok(conn) = connect_direct_client(addr, key, token).await {
                    tracing::info!(%addr, "direct P2P high-speed file transfer stream established");
                    client.direct_active.store(true, Ordering::Release);
                    direct_conn = Some(conn);
                    break;
                }
            }
        }

        // Main loop: process directory listing requests and queued Upload/Download jobs.
        loop {
            if client.stopped.load(Ordering::Acquire) {
                break;
            }
            // Dispatch any pending remote directory listing request via DataChannel.
            let pending_list = client.pending_list_dir.lock().unwrap().take();
            if let Some((request_id, path)) = pending_list {
                if let Ok(frame) = encode_control(&ControlMessage::ListDir { request_id, path }) {
                    let _ = dc.send(&Bytes::from(frame)).await;
                }
            }
            // Drain any buffered control messages (e.g. ListDirResult).
            while let Some(msg) = buffered_ctrl.pop_front() {
                if let ControlMessage::ListDirResult {
                    request_id,
                    current_path,
                    parent_path,
                    entries,
                    error,
                } = msg
                {
                    client.apply_listing_result(request_id, current_path, parent_path, entries, error);
                }
            }

            let next = client.pending_queue.lock().unwrap().pop_front();
            let Some(job) = next else {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = client.queue_notify.notified() => continue,
                    msg = dc_rx_rx.recv() => {
                        match msg {
                            Some(raw) => {
                                if let Ok(WireFrame::Control(ctrl)) = decode_frame(&raw) {
                                    match ctrl {
                                        ControlMessage::ListDirResult {
                                            request_id,
                                            current_path,
                                            parent_path,
                                            entries,
                                            error,
                                        } => {
                                            client.apply_listing_result(
                                                request_id,
                                                current_path,
                                                parent_path,
                                                entries,
                                                error,
                                            );
                                        }
                                        ControlMessage::DirectReady { port, key_b64, token_b64 }
                                            if direct_conn.is_none() =>
                                        {
                                            if let (Ok(k), Ok(t)) = (
                                                base64::engine::general_purpose::STANDARD.decode(key_b64),
                                                base64::engine::general_purpose::STANDARD.decode(token_b64),
                                            ) {
                                                if k.len() == 32 && t.len() == 16 {
                                                    let mut key = [0u8; 32];
                                                    let mut token = [0u8; 16];
                                                    key.copy_from_slice(&k);
                                                    token.copy_from_slice(&t);
                                                    let mut ips = Vec::new();
                                                    if let Some(ip) = lan_peer { ips.push(ip); }
                                                    if let Some(pc_ref) = pc_weak.upgrade() {
                                                        if let Some(p) = crate::connection_info::selected_path(&pc_ref).await {
                                                            if !p.relayed() && !ips.contains(&p.remote.address.ip()) {
                                                                ips.push(p.remote.address.ip());
                                                            }
                                                        }
                                                    }
                                                    for ip in ips {
                                                        if let Ok(conn) = connect_direct_client(SocketAddr::new(ip, port), key, token).await {
                                                            client.direct_active.store(true, Ordering::Release);
                                                            direct_conn = Some(conn);
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                }
                continue;
            };

            let (transfer_id, result) = match job {
                PendingJob::Upload {
                    transfer_id,
                    local_path,
                } => {
                    let res = if let Some((reader, writer, rx_crypto, tx_crypto)) = &mut direct_conn
                    {
                        send_file_over_direct(
                            &client,
                            transfer_id,
                            &local_path,
                            reader,
                            writer,
                            rx_crypto,
                            tx_crypto,
                        )
                        .await
                    } else {
                        send_file_over_datachannel(
                            &client,
                            transfer_id,
                            &local_path,
                            &dc,
                            &mut dc_rx_rx,
                            &mut buffered_ctrl,
                        )
                        .await
                    };
                    (transfer_id, res)
                }
                PendingJob::Download {
                    transfer_id,
                    remote_path,
                } => {
                    let local_dir = default_receive_dir();
                    let res = if let Some((reader, writer, rx_crypto, tx_crypto)) = &mut direct_conn
                    {
                        pull_file_over_direct(
                            &client,
                            transfer_id,
                            &remote_path,
                            &local_dir,
                            reader,
                            writer,
                            rx_crypto,
                            tx_crypto,
                        )
                        .await
                    } else {
                        pull_file_over_datachannel(
                            &client,
                            transfer_id,
                            &remote_path,
                            &local_dir,
                            &dc,
                            &mut dc_rx_rx,
                            &mut buffered_ctrl,
                        )
                        .await
                    };
                    (transfer_id, res)
                }
            };

            if let Err(e) = result {
                let cancelled = client
                    .cancel_flag(transfer_id)
                    .is_some_and(|f| f.load(Ordering::Acquire));
                if !cancelled {
                    client.update_status(
                        transfer_id,
                        TransferStatus::Failed {
                            reason: e.to_string(),
                        },
                        None,
                    );
                }
                // If direct stream failed, drop it so subsequent transfers can fall back to DataChannel.
                if direct_conn.is_some() && !cancelled {
                    direct_conn = None;
                    client.direct_active.store(false, Ordering::Release);
                }
            }
        }
    });

    Ok(channel)
}

async fn connect_direct_client(
    addr: SocketAddr,
    key: [u8; 32],
    token: [u8; 16],
) -> Result<(
    tokio::net::tcp::OwnedReadHalf,
    tokio::net::tcp::OwnedWriteHalf,
    EncryptedStream,
    EncryptedStream,
)> {
    let stream = tokio::time::timeout(DIRECT_CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .context("direct connect timeout")??;
    configure_high_speed_tcp(&stream);
    let (mut reader, mut writer) = stream.into_split();
    writer.write_all(&token).await?;
    let mut ack = [0u8; 2];
    tokio::time::timeout(DIRECT_CONNECT_TIMEOUT, reader.read_exact(&mut ack))
        .await
        .context("direct handshake timeout")??;
    ensure!(&ack == b"OK", "direct handshake rejected");
    let rx_crypto = EncryptedStream::new(&key, true)?;
    let tx_crypto = EncryptedStream::new(&key, true)?;
    Ok((reader, writer, rx_crypto, tx_crypto))
}

async fn send_file_over_direct(
    client: &Client,
    transfer_id: u64,
    path: &Path,
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    rx_crypto: &mut EncryptedStream,
    tx_crypto: &mut EncryptedStream,
) -> Result<()> {
    let cancel_flag = client
        .cancel_flag(transfer_id)
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    if cancel_flag.load(Ordering::Acquire) {
        return Ok(());
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("无效文件名"))?
        .to_owned();
    let meta = fs::metadata(path).await?;
    let file_size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    client.update_status(
        transfer_id,
        TransferStatus::Transferring,
        Some(TransportMode::DirectP2p),
    );
    let offer = encode_control(&ControlMessage::Offer {
        transfer_id,
        file_name,
        file_size,
        sha256: String::new(),
        mtime,
    })?;
    tx_crypto.write_frame(writer, &offer).await?;

    let mut scratch = Vec::with_capacity(4096);
    let resume_offset = loop {
        let Some(len) = rx_crypto.read_frame(reader, &mut scratch).await? else {
            bail!("直连通道在等待确认时关闭");
        };
        match decode_frame(&scratch[..len])? {
            WireFrame::Control(ControlMessage::Accept {
                transfer_id: id,
                resume_offset,
            }) if id == transfer_id => break resume_offset,
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("远端拒绝接收：{reason}"),
            _ => {}
        }
    };

    let mut file = File::open(path).await?;
    let mut hasher = Sha256::new();
    // Single reusable buffer: [4B wire_len][1B TAG_CHUNK][8B transfer_id][8B offset][chunk data][16B AEAD tag].
    let header_off = 4 + 17;
    let mut frame_buf = vec![0u8; header_off + DIRECT_CHUNK_SIZE + AES_256_GCM.tag_len()];
    if resume_offset > 0 {
        let mut remaining = resume_offset;
        while remaining > 0 {
            let to_read = (remaining as usize).min(DIRECT_CHUNK_SIZE);
            let n = file.read(&mut frame_buf[header_off..header_off + to_read]).await?;
            if n == 0 {
                break;
            }
            hasher.update(&frame_buf[header_off..header_off + n]);
            remaining -= n as u64;
        }
    }

    let mut offset = resume_offset;
    client.update_progress(transfer_id, offset, TransportMode::DirectP2p);

    // Stream chunks at full TCP speed with zero per-chunk heap allocation and on-the-fly SHA-256.
    while offset < file_size {
        if cancel_flag.load(Ordering::Acquire) {
            let cancel_frame = encode_control(&ControlMessage::Cancel {
                transfer_id,
                reason: "发送方已取消".into(),
            })?;
            let _ = tx_crypto.write_frame(writer, &cancel_frame).await;
            return Ok(());
        }
        let n = file
            .read(&mut frame_buf[header_off..header_off + DIRECT_CHUNK_SIZE])
            .await?;
        if n == 0 {
            break;
        }
        hasher.update(&frame_buf[header_off..header_off + n]);
        frame_buf[4] = TAG_CHUNK;
        frame_buf[5..13].copy_from_slice(&transfer_id.to_be_bytes());
        frame_buf[13..21].copy_from_slice(&offset.to_be_bytes());
        tx_crypto
            .write_frame_in_place(writer, &mut frame_buf, 17 + n)
            .await?;
        offset += n as u64;
        client.update_progress(transfer_id, offset, TransportMode::DirectP2p);
    }

    let sha256 = hex::encode(hasher.finalize());
    client.update_status(
        transfer_id,
        TransferStatus::Verifying,
        Some(TransportMode::DirectP2p),
    );
    let finish = encode_control(&ControlMessage::Finish {
        transfer_id,
        sha256,
    })?;
    tx_crypto.write_frame(writer, &finish).await?;

    loop {
        let Some(len) = rx_crypto.read_frame(reader, &mut scratch).await? else {
            bail!("直连通道在等待校验完成时关闭");
        };
        match decode_frame(&scratch[..len])? {
            WireFrame::Control(ControlMessage::Complete {
                transfer_id: id,
                saved_path,
            }) if id == transfer_id => {
                client.update_status(
                    transfer_id,
                    TransferStatus::Completed { saved_path },
                    Some(TransportMode::DirectP2p),
                );
                return Ok(());
            }
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("传输失败：{reason}"),
            WireFrame::Control(ControlMessage::Ack { .. }) => {}
            _ => {}
        }
    }
}

async fn send_file_over_datachannel(
    client: &Client,
    transfer_id: u64,
    path: &Path,
    dc: &Arc<RTCDataChannel>,
    dc_rx: &mut mpsc::Receiver<Vec<u8>>,
    buffered_ctrl: &mut VecDeque<ControlMessage>,
) -> Result<()> {
    let cancel_flag = client
        .cancel_flag(transfer_id)
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    if cancel_flag.load(Ordering::Acquire) {
        return Ok(());
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("无效文件名"))?
        .to_owned();
    let (file_size, mtime, sha256) = compute_file_sha256(path).await?;

    client.update_status(
        transfer_id,
        TransferStatus::Transferring,
        Some(TransportMode::DataChannel),
    );
    let offer = encode_control(&ControlMessage::Offer {
        transfer_id,
        file_name,
        file_size,
        sha256: sha256.clone(),
        mtime,
    })?;
    dc.send(&Bytes::from(offer)).await?;

    let resume_offset = loop {
        let msg = if let Some(m) = buffered_ctrl.pop_front() {
            m
        } else {
            let Some(raw) = dc_rx.recv().await else {
                bail!("DataChannel 已关闭");
            };
            match decode_frame(&raw)? {
                WireFrame::Control(m) => m,
                _ => continue,
            }
        };
        match msg {
            ControlMessage::Accept {
                transfer_id: id,
                resume_offset,
            } if id == transfer_id => break resume_offset,
            ControlMessage::Cancel {
                transfer_id: id,
                reason,
            } if id == transfer_id => bail!("远端拒绝接收：{reason}"),
            _ => {}
        }
    };

    let mut file = File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(resume_offset)).await?;
    let mut offset = resume_offset;
    let mut acked = resume_offset;
    client.update_progress(transfer_id, offset, TransportMode::DataChannel);

    let mut read_buf = vec![0u8; DC_CHUNK_SIZE];
    while offset < file_size {
        if cancel_flag.load(Ordering::Acquire) {
            let cancel_frame = encode_control(&ControlMessage::Cancel {
                transfer_id,
                reason: "发送方已取消".into(),
            })?;
            let _ = dc.send(&Bytes::from(cancel_frame)).await;
            return Ok(());
        }

        // Sliding window + SCTP buffered_amount backpressure.
        while offset.saturating_sub(acked) >= DC_WINDOW_BYTES
            || dc.buffered_amount().await >= DC_WINDOW_BYTES as usize
        {
            tokio::select! {
                msg = dc_rx.recv() => {
                    let Some(raw) = msg else { bail!("DataChannel 已关闭"); };
                    if let Ok(WireFrame::Control(ctrl)) = decode_frame(&raw) {
                        match ctrl {
                            ControlMessage::Ack { transfer_id: id, acknowledged_offset } if id == transfer_id => {
                                acked = acked.max(acknowledged_offset);
                            }
                            ControlMessage::Cancel { transfer_id: id, reason } if id == transfer_id => {
                                bail!("远端取消：{reason}");
                            }
                            _ => {}
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            if cancel_flag.load(Ordering::Acquire) {
                break;
            }
        }

        // Drain any non-blocking ACKs.
        while let Ok(raw) = dc_rx.try_recv() {
            if let Ok(WireFrame::Control(ControlMessage::Ack {
                transfer_id: id,
                acknowledged_offset,
            })) = decode_frame(&raw)
            {
                if id == transfer_id {
                    acked = acked.max(acknowledged_offset);
                }
            }
        }

        let n = file.read(&mut read_buf).await?;
        if n == 0 {
            break;
        }
        let chunk = encode_chunk(transfer_id, offset, &read_buf[..n]);
        dc.send(&Bytes::from(chunk)).await?;
        offset += n as u64;
        client.update_progress(transfer_id, offset, TransportMode::DataChannel);
    }

    client.update_status(
        transfer_id,
        TransferStatus::Verifying,
        Some(TransportMode::DataChannel),
    );
    let finish = encode_control(&ControlMessage::Finish {
        transfer_id,
        sha256,
    })?;
    dc.send(&Bytes::from(finish)).await?;

    loop {
        let Some(raw) = dc_rx.recv().await else {
            bail!("DataChannel 在等待校验完成时关闭");
        };
        if let Ok(WireFrame::Control(ctrl)) = decode_frame(&raw) {
            match ctrl {
                ControlMessage::Complete {
                    transfer_id: id,
                    saved_path,
                } if id == transfer_id => {
                    client.update_status(
                        transfer_id,
                        TransferStatus::Completed { saved_path },
                        Some(TransportMode::DataChannel),
                    );
                    return Ok(());
                }
                ControlMessage::Cancel {
                    transfer_id: id,
                    reason,
                } if id == transfer_id => bail!("传输失败：{reason}"),
                _ => {}
            }
        }
    }
}

/// Public helper for direct TCP+AES-256-GCM point-to-point throughput benchmarking (used in tests & CLI bench).
pub async fn benchmark_direct_transfer(
    payload_bytes: u64,
    receive_dir: &Path,
) -> Result<(f64, PathBuf)> {
    let src_path = receive_dir.join(format!("bench-src-{}.bin", uuid::Uuid::new_v4()));
    fs::create_dir_all(receive_dir).await?;
    {
        let mut f = File::create(&src_path).await?;
        let block = vec![0xA5u8; 1024 * 1024];
        let mut rem = payload_bytes;
        while rem > 0 {
            let n = (rem as usize).min(block.len());
            f.write_all(&block[..n]).await?;
            rem -= n as u64;
        }
        f.flush().await?;
    }

    let mut key = [0u8; 32];
    let mut token = [0u8; 16];
    let rng = SystemRandom::new();
    rng.fill(&mut key).map_err(|_| anyhow!("rng failed"))?;
    rng.fill(&mut token).map_err(|_| anyhow!("rng failed"))?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let recv_dir = receive_dir.join("received");
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        configure_high_speed_tcp(&stream);
        run_direct_host_connection(stream, key, token, recv_dir).await
    });

    let client = Arc::new(Client::new());
    let transfer_id = client.send_file(src_path.clone())?;
    let (mut r, mut w, mut rx_c, mut tx_c) = connect_direct_client(addr, key, token).await?;
    let start = Instant::now();
    send_file_over_direct(&client, transfer_id, &src_path, &mut r, &mut w, &mut rx_c, &mut tx_c)
        .await?;
    let elapsed = start.elapsed().as_secs_f64();
    drop(w);
    drop(r);
    let _ = server_task.await;
    let _ = fs::remove_file(&src_path).await;

    let snap = client
        .snapshot()
        .into_iter()
        .find(|s| s.transfer_id == transfer_id)
        .ok_or_else(|| anyhow!("missing benchmark snapshot"))?;
    let saved_path = match snap.status {
        TransferStatus::Completed { saved_path } => PathBuf::from(saved_path),
        other => bail!("benchmark transfer did not complete: {other:?}"),
    };
    let mb_per_sec = (payload_bytes as f64 / (1024.0 * 1024.0)) / elapsed.max(0.0001);
    Ok((mb_per_sec, saved_path))
}

async fn prepare_local_pull_part(
    local_dir: &Path,
    file_name: &str,
    file_size: u64,
    mtime: u64,
) -> Result<(String, PathBuf, File, u64, Sha256)> {
    let sanitized = sanitize_file_name(file_name)?;
    fs::create_dir_all(local_dir).await?;
    let part_path = local_dir.join(format!(".{sanitized}.{file_size}-{mtime}.part"));
    let mut resume_offset = 0u64;
    let mut hasher = Sha256::new();
    if fs::try_exists(&part_path).await.unwrap_or(false) {
        if let Ok(meta) = fs::metadata(&part_path).await {
            if meta.is_file() && meta.len() <= file_size {
                resume_offset = meta.len();
                let mut existing = File::open(&part_path).await?;
                let mut buf = vec![0u8; 256 * 1024];
                let mut remaining = resume_offset;
                while remaining > 0 {
                    let to_read = (remaining as usize).min(buf.len());
                    let n = existing.read(&mut buf[..to_read]).await?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    remaining -= n as u64;
                }
            }
        }
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .open(&part_path)
        .await?;
    file.set_len(resume_offset).await?;
    file.seek(std::io::SeekFrom::Start(resume_offset)).await?;
    Ok((sanitized, part_path, file, resume_offset, hasher))
}

#[allow(clippy::too_many_arguments)]
async fn pull_file_over_direct(
    client: &Client,
    transfer_id: u64,
    remote_path: &str,
    local_dir: &Path,
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    rx_crypto: &mut EncryptedStream,
    tx_crypto: &mut EncryptedStream,
) -> Result<()> {
    let cancel_flag = client
        .cancel_flag(transfer_id)
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    if cancel_flag.load(Ordering::Acquire) {
        return Ok(());
    }

    client.update_status(
        transfer_id,
        TransferStatus::Transferring,
        Some(TransportMode::DirectP2p),
    );
    let req = encode_control(&ControlMessage::PullRequest {
        transfer_id,
        remote_path: remote_path.to_owned(),
    })?;
    tx_crypto.write_frame(writer, &req).await?;

    let mut scratch = Vec::with_capacity(DIRECT_CHUNK_SIZE + 64);
    let (file_name, file_size, mtime) = loop {
        let Some(len) = rx_crypto.read_frame(reader, &mut scratch).await? else {
            bail!("直连通道在等待远端文件信息时关闭");
        };
        match decode_frame(&scratch[..len])? {
            WireFrame::Control(ControlMessage::Offer {
                transfer_id: id,
                file_name,
                file_size,
                mtime,
                ..
            }) if id == transfer_id => break (file_name, file_size, mtime),
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("远端拒绝下载：{reason}"),
            _ => {}
        }
    };

    client.set_total_bytes(transfer_id, file_size, Some(&file_name));
    let (sanitized, part_path, mut file, resume_offset, mut hasher) =
        prepare_local_pull_part(local_dir, &file_name, file_size, mtime).await?;
    let mut written = resume_offset;
    client.update_progress(transfer_id, written, TransportMode::DirectP2p);

    let accept = encode_control(&ControlMessage::Accept {
        transfer_id,
        resume_offset,
    })?;
    tx_crypto.write_frame(writer, &accept).await?;

    loop {
        if cancel_flag.load(Ordering::Acquire) {
            let cancel = encode_control(&ControlMessage::Cancel {
                transfer_id,
                reason: "下载已取消".into(),
            })?;
            let _ = tx_crypto.write_frame(writer, &cancel).await;
            return Ok(());
        }
        let Some(len) = rx_crypto.read_frame(reader, &mut scratch).await? else {
            bail!("直连下载连接意外中断");
        };
        match decode_frame(&scratch[..len])? {
            WireFrame::Chunk {
                transfer_id: id,
                offset,
                data,
            } if id == transfer_id => {
                ensure!(
                    offset == written,
                    "下载分块偏移不连续：期望 {written}，收到 {offset}"
                );
                file.write_all(data).await?;
                hasher.update(data);
                written += data.len() as u64;
                client.update_progress(transfer_id, written, TransportMode::DirectP2p);
            }
            WireFrame::Control(ControlMessage::Finish {
                transfer_id: id,
                sha256,
            }) if id == transfer_id => {
                client.update_status(
                    transfer_id,
                    TransferStatus::Verifying,
                    Some(TransportMode::DirectP2p),
                );
                file.flush().await?;
                drop(file);
                let actual = hex::encode(hasher.finalize());
                ensure!(actual == sha256, "下载文件 SHA-256 校验失败");
                let target = unique_target_path(local_dir, &sanitized).await;
                fs::rename(&part_path, &target).await?;
                let saved_path = target.display().to_string();
                let complete = encode_control(&ControlMessage::Complete {
                    transfer_id,
                    saved_path: saved_path.clone(),
                })?;
                let _ = tx_crypto.write_frame(writer, &complete).await;
                client.update_status(
                    transfer_id,
                    TransferStatus::Completed { saved_path },
                    Some(TransportMode::DirectP2p),
                );
                return Ok(());
            }
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("远端中止下载：{reason}"),
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pull_file_over_datachannel(
    client: &Client,
    transfer_id: u64,
    remote_path: &str,
    local_dir: &Path,
    dc: &Arc<RTCDataChannel>,
    dc_rx: &mut mpsc::Receiver<Vec<u8>>,
    _buffered_ctrl: &mut VecDeque<ControlMessage>,
) -> Result<()> {
    let cancel_flag = client
        .cancel_flag(transfer_id)
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    if cancel_flag.load(Ordering::Acquire) {
        return Ok(());
    }

    client.update_status(
        transfer_id,
        TransferStatus::Transferring,
        Some(TransportMode::DataChannel),
    );
    let req = encode_control(&ControlMessage::PullRequest {
        transfer_id,
        remote_path: remote_path.to_owned(),
    })?;
    dc.send(&Bytes::from(req)).await?;

    let (file_name, file_size, mtime) = loop {
        let Some(raw) = dc_rx.recv().await else {
            bail!("DataChannel 在等待远端文件信息时关闭");
        };
        match decode_frame(&raw)? {
            WireFrame::Control(ControlMessage::Offer {
                transfer_id: id,
                file_name,
                file_size,
                mtime,
                ..
            }) if id == transfer_id => break (file_name, file_size, mtime),
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("远端拒绝下载：{reason}"),
            WireFrame::Control(ControlMessage::ListDirResult {
                request_id,
                current_path,
                parent_path,
                entries,
                error,
            }) => {
                client.apply_listing_result(request_id, current_path, parent_path, entries, error);
            }
            _ => {}
        }
    };

    client.set_total_bytes(transfer_id, file_size, Some(&file_name));
    let (sanitized, part_path, mut file, resume_offset, mut hasher) =
        prepare_local_pull_part(local_dir, &file_name, file_size, mtime).await?;
    let mut written = resume_offset;
    client.update_progress(transfer_id, written, TransportMode::DataChannel);

    let accept = encode_control(&ControlMessage::Accept {
        transfer_id,
        resume_offset,
    })?;
    dc.send(&Bytes::from(accept)).await?;

    loop {
        if cancel_flag.load(Ordering::Acquire) {
            let cancel = encode_control(&ControlMessage::Cancel {
                transfer_id,
                reason: "下载已取消".into(),
            })?;
            let _ = dc.send(&Bytes::from(cancel)).await;
            return Ok(());
        }
        let Some(raw) = dc_rx.recv().await else {
            bail!("DataChannel 下载连接意外中断");
        };
        match decode_frame(&raw)? {
            WireFrame::Chunk {
                transfer_id: id,
                offset,
                data,
            } if id == transfer_id => {
                ensure!(
                    offset == written,
                    "下载分块偏移不连续：期望 {written}，收到 {offset}"
                );
                file.write_all(data).await?;
                hasher.update(data);
                written += data.len() as u64;
                client.update_progress(transfer_id, written, TransportMode::DataChannel);
            }
            WireFrame::Control(ControlMessage::Finish {
                transfer_id: id,
                sha256,
            }) if id == transfer_id => {
                client.update_status(
                    transfer_id,
                    TransferStatus::Verifying,
                    Some(TransportMode::DataChannel),
                );
                file.flush().await?;
                drop(file);
                let actual = hex::encode(hasher.finalize());
                ensure!(actual == sha256, "下载文件 SHA-256 校验失败");
                let target = unique_target_path(local_dir, &sanitized).await;
                fs::rename(&part_path, &target).await?;
                let saved_path = target.display().to_string();
                let complete = encode_control(&ControlMessage::Complete {
                    transfer_id,
                    saved_path: saved_path.clone(),
                })?;
                let _ = dc.send(&Bytes::from(complete)).await;
                client.update_status(
                    transfer_id,
                    TransferStatus::Completed { saved_path },
                    Some(TransportMode::DataChannel),
                );
                return Ok(());
            }
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("远端中止下载：{reason}"),
            WireFrame::Control(ControlMessage::ListDirResult {
                request_id,
                current_path,
                parent_path,
                entries,
                error,
            }) => {
                client.apply_listing_result(request_id, current_path, parent_path, entries, error);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_dir_from_portable_user_data_uses_install_dir() {
        let portable = Path::new("/opt/eclipse/eclipse-data/data");
        assert_eq!(
            downloads_dir_from_user_data(portable),
            PathBuf::from("/opt/eclipse/downloads")
        );
        let standard = Path::new("/home/user/.local/share/eclipse");
        assert_eq!(
            downloads_dir_from_user_data(standard),
            PathBuf::from("/home/user/.local/share/eclipse/downloads")
        );
    }

    #[tokio::test]
    async fn direct_p2p_pull_remote_to_local_transfers_with_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let remote_dir = dir.path().join("remote");
        let local_dir = dir.path().join("local");
        std::fs::create_dir_all(&remote_dir).unwrap();
        std::fs::create_dir_all(&local_dir).unwrap();

        let remote_file = remote_dir.join("from-host.bin");
        let payload: Vec<u8> = (0..(4 * 1024 * 1024)).map(|i| ((i * 31) % 253) as u8).collect();
        std::fs::write(&remote_file, &payload).unwrap();

        let key = [11u8; 32];
        let token = [22u8; 16];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let remote_dir_clone = remote_dir.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            run_direct_host_connection(stream, key, token, remote_dir_clone)
                .await
                .unwrap();
        });

        let client = Arc::new(Client::new());
        let id = client
            .pull_file(
                remote_file.display().to_string(),
                "from-host.bin".into(),
                payload.len() as u64,
            )
            .unwrap();
        let (mut r, mut w, mut rx_c, mut tx_c) =
            connect_direct_client(addr, key, token).await.unwrap();
        pull_file_over_direct(
            &client,
            id,
            &remote_file.display().to_string(),
            &local_dir,
            &mut r,
            &mut w,
            &mut rx_c,
            &mut tx_c,
        )
        .await
        .unwrap();
        drop(w);
        drop(r);
        server.await.unwrap();

        let downloaded = local_dir.join("from-host.bin");
        assert!(downloaded.exists());
        assert_eq!(std::fs::read(&downloaded).unwrap(), payload);
        let snap = client.snapshot().into_iter().find(|s| s.transfer_id == id).unwrap();
        assert_eq!(snap.direction, TransferDirection::Download);
        assert!(matches!(snap.status, TransferStatus::Completed { .. }));
    }

    #[test]
    fn sanitize_blocks_path_traversal_and_illegal_chars() {
        assert_eq!(sanitize_file_name("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(
            sanitize_file_name(r"C:\Windows\System32\cmd.exe").unwrap(),
            "cmd.exe"
        );
        assert_eq!(sanitize_file_name("a<b>c:d.txt").unwrap(), "a_b_c_d.txt");
        assert!(sanitize_file_name("..").is_err());
        assert!(sanitize_file_name("...").is_err());
        assert!(sanitize_file_name("").is_err());
    }

    #[test]
    fn wire_frame_roundtrip_control_and_chunk() {
        let ctrl = ControlMessage::Offer {
            transfer_id: 42,
            file_name: "demo.iso".into(),
            file_size: 1024 * 1024,
            sha256: "abc123".into(),
            mtime: 1700000000,
        };
        let encoded = encode_control(&ctrl).unwrap();
        match decode_frame(&encoded).unwrap() {
            WireFrame::Control(ControlMessage::Offer {
                transfer_id,
                file_name,
                file_size,
                ..
            }) => {
                assert_eq!(transfer_id, 42);
                assert_eq!(file_name, "demo.iso");
                assert_eq!(file_size, 1024 * 1024);
            }
            _ => panic!("unexpected frame"),
        }

        let chunk = encode_chunk(7, 65536, b"hello-world");
        match decode_frame(&chunk).unwrap() {
            WireFrame::Chunk {
                transfer_id,
                offset,
                data,
            } => {
                assert_eq!(transfer_id, 7);
                assert_eq!(offset, 65536);
                assert_eq!(data, b"hello-world");
            }
            _ => panic!("unexpected chunk frame"),
        }
    }

    #[tokio::test]
    async fn direct_p2p_stream_transfers_with_sha256_and_high_throughput() {
        let dir = tempfile::tempdir().unwrap();
        let size = 64 * 1024 * 1024; // 64 MiB loopback test
        let (mb_per_sec, saved_path) = benchmark_direct_transfer(size, dir.path()).await.unwrap();
        println!("direct_p2p_stream loopback throughput: {mb_per_sec:.1} MB/s");
        assert!(saved_path.exists());
        assert_eq!(std::fs::metadata(&saved_path).unwrap().len(), size);
        let min_mb_s = if cfg!(debug_assertions) { 10.0 } else { 150.0 };
        assert!(
            mb_per_sec > min_mb_s,
            "expected high direct throughput (> {min_mb_s} MB/s), got {mb_per_sec:.1} MB/s"
        );
    }

    #[tokio::test]
    async fn resume_from_existing_part_file_completes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("resume-test.bin");
        let payload: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src_path, &payload).unwrap();

        let meta = std::fs::metadata(&src_path).unwrap();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let recv_dir = dir.path().join("recv");
        std::fs::create_dir_all(&recv_dir).unwrap();
        let part_path = recv_dir.join(format!(".resume-test.bin.{}-{}.part", payload.len(), mtime));
        // Pre-populate first 1 MiB to simulate interrupted transfer.
        std::fs::write(&part_path, &payload[..1024 * 1024]).unwrap();

        let key = [7u8; 32];
        let token = [9u8; 16];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recv_dir_clone = recv_dir.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            run_direct_host_connection(stream, key, token, recv_dir_clone)
                .await
                .unwrap();
        });

        let client = Arc::new(Client::new());
        let id = client.send_file(src_path.clone()).unwrap();
        let (mut r, mut w, mut rx_c, mut tx_c) =
            connect_direct_client(addr, key, token).await.unwrap();
        send_file_over_direct(&client, id, &src_path, &mut r, &mut w, &mut rx_c, &mut tx_c)
            .await
            .unwrap();
        drop(w);
        drop(r);
        server.await.unwrap();

        let final_file = recv_dir.join("resume-test.bin");
        assert!(final_file.exists());
        assert_eq!(std::fs::read(&final_file).unwrap(), payload);
        assert!(!part_path.exists());
    }
}

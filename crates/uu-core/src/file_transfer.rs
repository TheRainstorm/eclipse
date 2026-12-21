//! High-throughput dual-mode file transfer (Direct P2P AES-256-GCM TCP stream + WebRTC DataChannel fallback).
use anyhow::{anyhow, bail, ensure, Context, Result};
mod location;
#[cfg(windows)]
pub use location::windows::{take_received_file, reveal_for_owner};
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
use std::sync::{Arc, Mutex, OnceLock, Weak};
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
/// SCTP DataChannel messages are capped at 65,535 bytes by the bundled
/// WebRTC stack. Leave room for the 17-byte chunk header so a full payload
/// frame never exceeds the receive buffer.
pub const DC_CHUNK_SIZE: usize = 60 * 1024;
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
const TRANSFER_IO_TIMEOUT: Duration = Duration::from_secs(30);
// A stream window can reconnect with a new Client under the same workspace
// session ID. A pending local control query must never identify a new job
// by reusing an ID from the retired client.
static NEXT_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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
    /// The receiver has attached its file worker but cannot offer TCP.
    DataChannelReady,
    Unavailable,
    DirectReady {
        port: u16,
        key_b64: String,
        token_b64: String,
        #[serde(default)]
        resumable_uploads: bool,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<uuid::Uuid>,
    },
    Reveal { transfer_id: u64, receipt: uuid::Uuid, request: uuid::Uuid },
    Revealed { request: uuid::Uuid, error: Option<String> },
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
    HostPush {
        remote_path: String,
        relative_path: String,
    },
    HostPushError {
        message: String,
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

/// Files queued by the controlled desktop and pushed to the viewing device.
#[derive(Clone, Debug)]
pub(crate) struct HostPushFile {
    pub path: PathBuf,
    pub relative_path: String,
}

#[derive(Clone, Debug)]
pub(crate) enum HostPushJob {
    Files(Vec<HostPushFile>),
    Error(String),
}

const MAX_HOST_PUSH_FILES: usize = 4096;
const MAX_HOST_PUSH_DEPTH: usize = 64;
const MAX_RELATIVE_PATH_BYTES: usize = 4096;

/// Validate one viewer-local destination path assembled from host metadata.
/// The host never gets to choose an absolute path or escape Downloads.
pub fn sanitize_relative_path(raw: &str) -> Result<PathBuf> {
    ensure!(!raw.trim().is_empty(), "empty relative file path");
    let mut out = PathBuf::new();
    let mut parts = 0usize;
    for part in raw.split(['/', '\\']) {
        let part = part.trim();
        if part.is_empty() || part == "." {
            continue;
        }
        ensure!(
            part != "..",
            "relative file path escapes the download directory"
        );
        ensure!(
            out.as_os_str().len() < MAX_RELATIVE_PATH_BYTES,
            "relative file path is too long"
        );
        let clean = sanitize_file_name(part)?;
        out.push(clean);
        parts += 1;
    }
    ensure!(parts > 0, "relative file path has no file name");
    Ok(out)
}

fn push_relative_component(name: &std::ffi::OsStr) -> Option<String> {
    let raw = name.to_string_lossy();
    let clean = sanitize_file_name(&raw).ok()?;
    (!clean.is_empty()).then_some(clean)
}

fn collect_host_push_dir(
    dir: &Path,
    relative: &mut PathBuf,
    depth: usize,
    out: &mut Vec<HostPushFile>,
) -> Result<()> {
    ensure!(depth <= MAX_HOST_PUSH_DEPTH, "文件夹层级过深，已停止发送");
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("无法读取文件夹：{}", dir.display()))?
    {
        let entry = entry.with_context(|| format!("无法读取文件夹项：{}", dir.display()))?;
        let file_type = entry.file_type()?;
        // Never follow directory symlinks: a selected folder must not expand
        // into an arbitrary tree or loop outside the host's explicit choice.
        if file_type.is_symlink() {
            continue;
        }
        let Some(name) = push_relative_component(&entry.file_name()) else {
            continue;
        };
        relative.push(name);
        let path = entry.path();
        if file_type.is_dir() {
            collect_host_push_dir(&path, relative, depth + 1, out)?;
        } else if file_type.is_file() {
            ensure!(
                out.len() < MAX_HOST_PUSH_FILES,
                "一次最多发送 {MAX_HOST_PUSH_FILES} 个文件"
            );
            let relative_path = relative.to_string_lossy().replace('\\', "/");
            ensure!(
                relative_path.len() <= MAX_RELATIVE_PATH_BYTES,
                "文件相对路径过长"
            );
            out.push(HostPushFile {
                path,
                relative_path,
            });
        }
        relative.pop();
    }
    Ok(())
}

/// Expand an explicit Explorer selection into bounded file entries. The
/// selected directory itself becomes the first component on the viewer.
pub(crate) fn collect_host_push_files(paths: &[PathBuf]) -> Result<Vec<HostPushFile>> {
    let mut out = Vec::new();
    for path in paths {
        let meta = std::fs::symlink_metadata(path)
            .with_context(|| format!("无法读取所选文件：{}", path.display()))?;
        let Some(name) = path.file_name().and_then(push_relative_component) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            ensure!(
                out.len() < MAX_HOST_PUSH_FILES,
                "一次最多发送 {MAX_HOST_PUSH_FILES} 个文件"
            );
            out.push(HostPushFile {
                path: path.clone(),
                relative_path: name,
            });
        } else if meta.is_dir() {
            let mut relative = PathBuf::from(name);
            collect_host_push_dir(path, &mut relative, 1, &mut out)?;
        }
    }
    Ok(out)
}

#[derive(Deserialize, Default)]
struct DownloadDirSetting {
    #[serde(default)]
    download_dir: Option<String>,
}

fn read_configured_download_dir_from(path: &Path) -> Option<PathBuf> {
    let setting: DownloadDirSetting =
        crate::config_file::read_with(path, 64 * 1024, |format, bytes| format.decode(bytes))
            .ok()
            .flatten()?;
    let raw = setting.download_dir?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dir = PathBuf::from(trimmed);
    dir.is_absolute().then_some(dir)
}

#[cfg(any(windows, test))]
fn expand_user_shell_folder_path(raw: &str, user_profile: Option<&str>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = if let Some(profile) = user_profile {
        let lower = trimmed.to_ascii_lowercase();
        if let Some(pos) = lower.find("%userprofile%") {
            let mut out = String::with_capacity(trimmed.len() + profile.len());
            out.push_str(&trimmed[..pos]);
            out.push_str(profile.trim_end_matches(['\\', '/']));
            out.push_str(&trimmed[pos + "%userprofile%".len()..]);
            out
        } else {
            trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    };
    if expanded.contains('%') {
        return None;
    }
    let path = PathBuf::from(expanded);
    if path
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains("systemprofile")
    {
        return None;
    }
    Some(path)
}

#[cfg(windows)]
fn is_protected_windows_service() -> bool {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let lower = exe_dir.to_string_lossy().to_ascii_lowercase();
            if lower.contains("eclipseremotehost\\versions\\")
                || lower.contains("eclipseremotehost/versions/")
            {
                return true;
            }
        }
    }
    std::env::var_os("USERPROFILE").is_some_and(|p| {
        p.to_string_lossy()
            .to_ascii_lowercase()
            .contains("systemprofile")
    })
}

#[cfg(windows)]
fn windows_reg_string(
    root: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
    value_name: &str,
    expand: bool,
) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };

    let subkey_w: Vec<u16> = OsStr::new(subkey)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let value_w: Vec<u16> = OsStr::new(value_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let flags = if expand {
        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ
    } else {
        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND
    };
    let mut bytes = 0u32;
    let status = unsafe {
        RegGetValueW(
            root,
            subkey_w.as_ptr(),
            value_w.as_ptr(),
            flags,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS || bytes == 0 || bytes > 65536 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize + 1) / 2];
    let status = unsafe {
        RegGetValueW(
            root,
            subkey_w.as_ptr(),
            value_w.as_ptr(),
            flags,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let text = String::from_utf16_lossy(&buf[..len]);
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(windows)]
fn windows_owner_downloads_dir() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, HKEY_USERS};

    let program_data = std::env::var_os("ProgramData")?;
    let service_json = PathBuf::from(program_data)
        .join("EclipseRemoteHost")
        .join("service.json");
    let raw = std::fs::read_to_string(&service_json).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let sid = val.get("owner_sid").and_then(|v| v.as_str())?.trim();
    if !sid.starts_with("S-1-") {
        return None;
    }
    let profile_key =
        format!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\{sid}");
    let profile_path =
        windows_reg_string(HKEY_LOCAL_MACHINE, &profile_key, "ProfileImagePath", true);
    let shell_key = format!(
        "{sid}\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders"
    );
    // {374DE290-123F-4565-9164-39C4925E467B} is the Windows Known Folder GUID for Downloads.
    if let Some(shell_raw) = windows_reg_string(
        HKEY_USERS,
        &shell_key,
        "{374DE290-123F-4565-9164-39C4925E467B}",
        false,
    ) {
        if let Some(dir) = expand_user_shell_folder_path(&shell_raw, profile_path.as_deref()) {
            if dir.is_absolute() {
                return Some(dir);
            }
        }
    }
    if let Some(profile) = profile_path {
        let dir = PathBuf::from(profile.trim()).join("Downloads");
        if dir.is_absolute()
            && !dir
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("systemprofile")
        {
            return Some(dir);
        }
    }
    None
}

#[cfg(windows)]
fn windows_known_downloads_dir() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};

    let mut value = std::ptr::null_mut();
    let hr =
        unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, 0, std::ptr::null_mut(), &mut value) };
    if hr < 0 || value.is_null() {
        return None;
    }
    let mut len = 0usize;
    unsafe {
        while *value.add(len) != 0 {
            len += 1;
        }
    }
    let path =
        unsafe { PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(value, len))) };
    unsafe {
        CoTaskMemFree(value.cast());
    }
    if path
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains("systemprofile")
    {
        return None;
    }
    Some(path)
}

/// System default Downloads directory (resolves the owning user's real Downloads folder
/// even when running inside the Windows protected SYSTEM background service).
pub fn system_downloads_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if is_protected_windows_service() {
            if let Some(dir) = windows_owner_downloads_dir() {
                return dir;
            }
        }
        if let Some(dir) = windows_known_downloads_dir() {
            return dir;
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let p = PathBuf::from(profile);
            if !p
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("systemprofile")
            {
                return p.join("Downloads");
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DOWNLOAD_DIR") {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return p;
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Downloads");
        }
    }
    std::env::temp_dir().join("Eclipse").join("Downloads")
}

/// Custom download directory configured by the user in Software Settings (`gui-settings.yaml`),
/// if set to a valid absolute path.
pub fn configured_download_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if is_protected_windows_service() {
            if let Some(program_data) = std::env::var_os("ProgramData") {
                let active = PathBuf::from(program_data)
                    .join("EclipseRemoteHost")
                    .join("active-profile.json");
                if let Ok(raw) = std::fs::read_to_string(&active) {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                        if let Some(user_data) = val.get("user_data").and_then(|v| v.as_str()) {
                            let settings = PathBuf::from(user_data).join("gui-settings.yaml");
                            if let Some(dir) = read_configured_download_dir_from(&settings) {
                                return Some(dir);
                            }
                        }
                    }
                }
            }
        }
    }
    let cfg = crate::Config::from_env().ok()?;
    read_configured_download_dir_from(&cfg.at("gui-settings.yaml"))
}

/// Effective receive/download directory: user-configured path from Software Settings if set,
/// otherwise the system Downloads directory.
pub fn default_receive_dir() -> PathBuf {
    configured_download_dir().unwrap_or_else(system_downloads_dir)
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
        relative_path: Option<String>,
    },
}

impl PendingJob {
    fn id(&self) -> u64 {
        match self {
            Self::Upload { transfer_id, .. } | Self::Download { transfer_id, .. } => *transfer_id,
        }
    }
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
    location: Option<location::Location>,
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
    next_list_id: AtomicU64,
    available: AtomicBool,
    direct_active: AtomicBool,
    stopped: AtomicBool,
    queue_notify: Notify,
    pending_queue: Mutex<VecDeque<PendingJob>>,
    pending_list_dir: Mutex<Option<(u64, String)>>,
    listing: Mutex<RemoteListing>,
    transfers: Mutex<Vec<TransferEntry>>,
    locations: Arc<Mutex<location::Viewer>>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        Self {
            next_list_id: AtomicU64::new(1),
            available: AtomicBool::new(false),
            direct_active: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            queue_notify: Notify::new(),
            pending_queue: Mutex::new(VecDeque::new()),
            pending_list_dir: Mutex::new(None),
            listing: Mutex::new(RemoteListing::default()),
            transfers: Mutex::new(Vec::new()),
            locations: Default::default(),
        }
    }

    pub fn available(&self) -> bool {
        self.available.load(Ordering::Acquire) && !self.stopped.load(Ordering::Acquire)
    }

    pub fn direct_active(&self) -> bool {
        self.direct_active.load(Ordering::Acquire)
    }

    fn unavailable(&self, reason: &str) {
        self.locations.lock().unwrap().retire();
        self.available.store(false, Ordering::Release);
        self.direct_active.store(false, Ordering::Release);
        self.pending_queue.lock().unwrap().clear();
        for transfer in self.transfers.lock().unwrap().iter_mut() {
            if !transfer.status.is_terminal() {
                transfer.status = TransferStatus::Failed { reason: reason.to_string() };
            }
        }
        self.queue_notify.notify_waiters();
    }

    pub fn stop(&self) {
        self.locations.lock().unwrap().retire();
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
        let transfer_id = NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed);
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
            location: None,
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
    pub fn pull_file(&self, remote_path: String, file_name: String, file_size: u64) -> Result<u64> {
        self.queue_download(remote_path, file_name, file_size, None)
    }

    fn queue_download(
        &self,
        remote_path: String,
        file_name: String,
        file_size: u64,
        relative_path: Option<String>,
    ) -> Result<u64> {
        ensure!(!remote_path.trim().is_empty(), "远端文件路径不能为空");
        let transfer_id = NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed);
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
            location: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        self.transfers.lock().unwrap().push(entry);
        self.pending_queue
            .lock()
            .unwrap()
            .push_back(PendingJob::Download {
                transfer_id,
                remote_path,
                relative_path,
            });
        self.queue_notify.notify_one();
        Ok(transfer_id)
    }

    /// A controlled host selected `remote_path` in its native file picker.
    /// Reuse the normal pull path so direct TCP, resume and SHA-256 remain the
    /// same as a viewer-requested download.
    fn queue_host_push(&self, remote_path: String, relative_path: String) -> Result<u64> {
        let file_name = relative_path
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("download.bin")
            .to_owned();
        self.queue_download(remote_path, file_name, 0, Some(relative_path))
    }

    fn queue_host_push_error(&self, message: String) {
        let transfer_id = NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed);
        self.transfers.lock().unwrap().push(TransferEntry {
            transfer_id,
            direction: TransferDirection::Download,
            file_name: uu_i18n::text("远端发送文件失败").into(),
            local_path: default_receive_dir(),
            total_bytes: 0,
            transferred_bytes: 0,
            started_at: None,
            last_sample_at: None,
            last_sample_bytes: 0,
            speed_bytes_per_sec: 0.0,
            mode: TransportMode::Pending,
            status: TransferStatus::Failed { reason: message },
            location: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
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

    /// Remove every completed, cancelled or failed transfer in one action.
    /// Active jobs remain visible and continue normally.
    pub fn dismiss_finished(&self) {
        self.transfers
            .lock()
            .unwrap()
            .retain(|entry| !entry.status.is_terminal());
    }

    pub fn snapshot(&self) -> Vec<TransferSnapshot> {
        self.transfers
            .lock()
            .unwrap()
            .iter()
            .map(TransferEntry::snapshot)
            .collect()
    }

    pub fn transfer(&self, id: u64) -> Option<TransferSnapshot> {
        self.transfers
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.transfer_id == id)
            .map(TransferEntry::snapshot)
    }

    pub fn transfer_count(&self) -> usize {
        self.transfers.lock().unwrap().len()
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
        self.update_with_location(transfer_id, status, mode, None)
    }

    fn update_with_location(&self, transfer_id: u64, status: TransferStatus, mode: Option<TransportMode>, location: Option<location::Location>) {
        let mut guard = self.transfers.lock().unwrap();
        if let Some(entry) = guard.iter_mut().find(|e| e.transfer_id == transfer_id) {
            if entry.status.is_terminal() {
                return;
            }
            if let Some(m) = mode {
                entry.mode = m;
            }
            if matches!(status, TransferStatus::Completed { .. }) {
                entry.location = location;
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
        if let Some(entry) = guard.iter_mut().find(|e| e.transfer_id == transfer_id && !e.status.is_terminal()) {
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
    _part_guard: tokio::sync::OwnedMutexGuard<()>,
}

// Direct TCP may still have buffered writes when the same upload arrives
// over SCTP. Keep one writer through flush/rename before resuming its part.
async fn lock_upload_part(path: &Path) -> Result<tokio::sync::OwnedMutexGuard<()>> {
    static PARTS: OnceLock<Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    let lock = {
        let mut parts = PARTS.get_or_init(Default::default).lock().unwrap();
        parts.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = parts.get(path).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            parts.insert(path.to_path_buf(), Arc::downgrade(&lock));
            lock
        }
    };
    tokio::time::timeout(TRANSFER_IO_TIMEOUT, lock.lock_owned())
        .await
        .context("等待上一条上传通道释放断点文件超时")
}

async fn build_dir_listing(receive_dir: &Path, path: &str) -> ControlMessage {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        let mut entries = Vec::new();
        let _ = fs::create_dir_all(receive_dir).await;
        entries.push(RemoteEntry {
            name: "下载目录 (Downloads)".into(),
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
    received: &location::Received,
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
            if !sha256.is_empty()
                && (sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()))
            {
                let _ = reply_tx
                    .send(encode_control(&ControlMessage::Cancel {
                        transfer_id,
                        reason: "无效的 SHA-256 摘要".into(),
                    })?)
                    .await;
                return Ok(());
            }
            fs::create_dir_all(receive_dir).await?;
            let part_tag = if !sha256.is_empty() {
                sha256.chars().take(16).collect::<String>()
            } else {
                format!("{file_size}-{mtime}")
            };
            let part_path = receive_dir.join(format!(".{sanitized_name}.{part_tag}.part"));
            if let Some(mut previous) = active.remove(&transfer_id) {
                previous.file.flush().await?;
            }
            let part_guard = match lock_upload_part(&part_path).await {
                Ok(guard) => guard,
                Err(error) => {
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: error.to_string(),
                        })?)
                        .await;
                    return Ok(());
                }
            };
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
                    _part_guard: part_guard,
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
                if offset != rx.written || data.len() as u64 > rx.expected_size - rx.written {
                    let _ = reply_tx
                        .send(encode_control(&ControlMessage::Cancel {
                            transfer_id,
                            reason: "分块偏移不连续或超出文件大小".into(),
                        })?)
                        .await;
                    if let Some(mut rx) = active.remove(&transfer_id) {
                        rx.file.flush().await?;
                    }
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
                let identity = location::Identity::read(&rx.file.into_std().await).ok();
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
                        receipt: received.remember(transfer_id, &target, identity),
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
            if let Some(mut rx) = active.remove(&transfer_id) {
                rx.file.flush().await?;
            }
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
    push_rx: mpsc::UnboundedReceiver<HostPushJob>,
    offer_tcp: bool,
) {
    serve_channel(channel, receive_dir, tasks, push_rx, offer_tcp);
}

// The WebRTC callback runs *before* handle_open. Closing a connecting
// channel here cannot reset its not-yet-attached SCTP stream.
pub(crate) fn reject_channel(channel: Arc<RTCDataChannel>) {
    let weak = Arc::downgrade(&channel);
    channel.on_open(Box::new(move || Box::pin(async move {
        if let Some(channel) = weak.upgrade() {
            if let Ok(frame) = encode_control(&ControlMessage::Unavailable) {
                let _ = channel.send(&Bytes::from(frame)).await;
            }
            let _ = channel.close().await;
        }
    })));
}

fn serve_channel(
    channel: Arc<RTCDataChannel>,
    receive_dir: PathBuf,
    tasks: Arc<crate::native_tasks::Tasks>,
    mut push_rx: mpsc::UnboundedReceiver<HostPushJob>,
    offer_tcp: bool,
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
        let direct_listener = if offer_tcp && rng.fill(&mut session_key).is_ok()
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
                            resumable_uploads: true,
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

        if direct_listener.is_none() {
            let Ok(frame) = encode_control(&ControlMessage::DataChannelReady) else { return; };
            if channel.send(&Bytes::from(frame)).await.is_err() { return; }
        }

        // Direct uploads and fallback uploads share this channel's receipts.
        let received = Arc::new(location::Received::default());
        let direct_received = received.clone();
        let direct_receive_dir = receive_dir.clone();
        let direct_handle = direct_listener.map(|listener| {
            tokio::spawn(async move {
                let claimed = Arc::new(AtomicBool::new(false));
                loop {
                    let Ok((stream, peer_addr)) = listener.accept().await else {
                        break;
                    };
                    configure_high_speed_tcp(&stream);
                    let dir = direct_receive_dir.clone();
                    let received = direct_received.clone();
                    let claimed = claimed.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            run_direct_host_connection(stream, session_key, session_token, dir, claimed, received)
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
                // File downloads must respect the same SCTP queue budget as uploads.
                while reply_dc.buffered_amount().await >= DC_WINDOW_BYTES as usize {
                    if reply_dc.ready_state() != RTCDataChannelState::Open { return; }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                if let Err(error) = reply_dc.send(&Bytes::from(frame)).await {
                    tracing::warn!(%error, "file transfer reply failed");
                    let _ = reply_dc.close().await;
                    break;
                }
            }
        });

        let mut active: HashMap<u64, ActiveReceive> = HashMap::new();
        let mut active_pulls: HashMap<u64, tokio::sync::oneshot::Sender<Result<u64>>> =
            HashMap::new();
        let mut pull_cancels: HashMap<u64, Arc<AtomicBool>> = HashMap::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                push = push_rx.recv() => {
                    let Some(push) = push else { break; };
                    match push {
                        HostPushJob::Files(files) => {
                            for file in files {
                                let Ok(frame) = encode_control(&ControlMessage::HostPush {
                                    remote_path: file.path.display().to_string(),
                                    relative_path: file.relative_path,
                                }) else { continue; };
                                if reply_tx.send(frame).await.is_err() { break; }
                            }
                        }
                        HostPushJob::Error(message) => {
                            if let Ok(frame) = encode_control(&ControlMessage::HostPushError {
                                message: message.chars().take(1024).collect(),
                            }) {
                                let _ = reply_tx.send(frame).await;
                            }
                        }
                    }
                }
                msg = dc_rx_rx.recv() => {
                    let Some(raw) = msg else { break; };
                    if raw.first() == Some(&TAG_CONTROL_JSON) && raw.len() < 512 {
                        if let Ok(WireFrame::Control(ControlMessage::Reveal { transfer_id, receipt, request })) = decode_frame(&raw) {
                            let file = received.lookup(transfer_id, receipt);
                            let result = tokio::task::spawn_blocking(move || {
                                file.context("位置回执已失效")?.reveal()
                            }).await.unwrap_or_else(|_| Err(anyhow!("文件管理器不可用")));
                            let reply = ControlMessage::Revealed { request, error: result.err().map(|e| e.to_string()) };
                            if let Ok(frame) = encode_control(&reply) {
                                if reply_tx.send(frame).await.is_err() { break; }
                            }
                            continue;
                        }
                    }
                    if let Err(e) = handle_host_frame(
                        &raw,
                        &receive_dir,
                        &received,
                        &mut active,
                        &mut active_pulls,
                        &mut pull_cancels,
                        &reply_tx,
                        true,
                        DC_CHUNK_SIZE,
                    ).await {
                        // A failed open, write, flush or rename must answer the outstanding
                        // request. Just logging it leaves the sender waiting at 0 bytes.
                        let id = match decode_frame(&raw) {
                            Ok(WireFrame::Control(ControlMessage::Offer { transfer_id, .. }
                                | ControlMessage::Finish { transfer_id, .. }
                                | ControlMessage::PullRequest { transfer_id, .. }))
                            | Ok(WireFrame::Chunk { transfer_id, .. }) => Some(transfer_id),
                            _ => None,
                        };
                        if let Some(transfer_id) = id {
                            if let Some(mut partial) = active.remove(&transfer_id) {
                                let _ = partial.file.flush().await;
                            }
                            let kind = e.downcast_ref::<std::io::Error>().map(|e| e.kind());
                            let reason = match kind {
                                Some(std::io::ErrorKind::PermissionDenied) => "远端没有接收目录的写入权限",
                                Some(std::io::ErrorKind::StorageFull) => "远端磁盘空间不足",
                                Some(std::io::ErrorKind::NotADirectory) => "远端接收路径不是目录",
                                _ => "远端文件读写失败，请检查接收目录、文件占用和磁盘空间",
                            };
                            if let Ok(frame) = encode_control(&ControlMessage::Cancel {
                                transfer_id, reason: reason.into(),
                            }) {
                                if reply_tx.send(frame).await.is_err() { break; }
                            }
                        }
                        tracing::warn!(error = %e, "file transfer DataChannel frame error");
                    }
                }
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
    claimed: Arc<AtomicBool>,
    received: Arc<location::Received>,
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
    // Frame sequences start at zero. This key owns one authenticated TCP
    // stream, reused for subsequent jobs without resetting those sequences.
    ensure!(!claimed.swap(true, Ordering::AcqRel), "direct stream already claimed");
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
    let result: Result<()> = async {
        loop {
            let read = rx_crypto.read_frame(&mut reader, &mut scratch);
            let len = if active.is_empty() {
                read.await?
            } else {
                tokio::time::timeout(TRANSFER_IO_TIMEOUT, read)
                    .await
                    .context("直连上传等待数据超时")??
            };
            let Some(len) = len else { break; };
            handle_host_frame(
                &scratch[..len], &receive_dir, &received, &mut active, &mut active_pulls,
                &mut pull_cancels, &reply_tx, false, DIRECT_CHUNK_SIZE,
            ).await?;
        }
        Ok(())
    }.await;

    // Release partial files before waiting for the writer. Tokio file writes
    // may still be buffered even after write_all completes.
    for (_, mut upload) in active.drain() {
        if let Err(error) = upload.file.flush().await {
            tracing::warn!(%error, "failed to flush interrupted upload");
        }
    }
    for flag in pull_cancels.values() {
        flag.store(true, Ordering::Release);
    }
    drop(active_pulls);
    drop(reply_tx);
    writer_task.abort();
    let _ = writer_task.await;
    result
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

fn apply_host_push_control(client: &Client, control: ControlMessage) -> bool {
    match control {
        ControlMessage::HostPush {
            remote_path,
            relative_path,
        } => {
            if let Err(error) = client.queue_host_push(remote_path, relative_path) {
                client.queue_host_push_error(error.to_string());
            }
            true
        }
        ControlMessage::HostPushError { message } => {
            client.queue_host_push_error(message);
            true
        }
        _ => false,
    }
}

/// Client-side entry point: creates `eclipse-transfer-v1` DataChannel, negotiates direct P2P TCP if possible,
/// and drives queued file transfers with live progress reporting.
pub(crate) async fn viewer_channel(
    pc: &Arc<RTCPeerConnection>,
    client: Arc<Client>,
    lan_peer: Option<IpAddr>,
    allow_tcp: bool,
    tasks: Arc<crate::native_tasks::Tasks>,
) -> Result<Arc<RTCDataChannel>> {
    let channel = pc.create_data_channel(LABEL, None).await?;
    let (dc_rx_tx, mut dc_rx_rx) = mpsc::channel::<Vec<u8>>(256);
    let (location_tx, mut location_rx) = mpsc::channel(1);
    let locations = client.locations.clone();
    locations.lock().unwrap().sender = Some(location_tx);
    let location_dc = channel.clone();
    let outgoing = locations.clone();
    tasks.spawn("transfer_locations", |mut stop| async move {
        loop {
            let command = tokio::select! {
                _ = stop.changed() => break,
                command = location_rx.recv() => command,
            };
            let Some(command @ ControlMessage::Reveal { request, .. }) = command else { break };
            let Ok(frame) = encode_control(&command) else { continue; };
            if location_dc.send(&Bytes::from(frame)).await.is_err() {
                outgoing.lock().unwrap().finish(request, Some("文件通道已关闭".into()));
            }
        }
    });
    channel.on_message(Box::new(move |msg| {
        if msg.data.first() == Some(&TAG_CONTROL_JSON) && msg.data.len() < 2048 {
            if let Ok(WireFrame::Control(ControlMessage::Revealed { request, error })) = decode_frame(&msg.data) {
                locations.lock().unwrap().finish(request, error);
                return Box::pin(async {});
            }
        }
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
    let closed = Arc::new(Notify::new());
    let on_close = closed.clone();
    channel.on_close(Box::new(move || {
        close_client.unavailable("文件传输通道已关闭，请确认远端版本和文件传输权限");
        on_close.notify_one();
        Box::pin(async {})
    }));

    let dc = channel.clone();
    // A userspace tailnet has no OS route for a separate TCP socket. Even
    // with a legacy host offering one, keep transfers on the paired channel.
    let pc_weak = if allow_tcp { Arc::downgrade(pc) } else { Weak::new() };
    let lan_peer = lan_peer.filter(|_| allow_tcp);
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
        // DCEP opening is local transport state, not proof that the peer
        // accepted this capability. Only a reply from its file worker is.
        let mut buffered_ctrl = VecDeque::new();
        let ready = tokio::select! {
            _ = stop.changed() => return,
            _ = closed.notified() => return,
            first = tokio::time::timeout(Duration::from_secs(10), dc_rx_rx.recv()) => first,
        };
        let mut direct = match ready {
            Ok(Some(raw)) => match decode_frame(&raw) {
                Ok(WireFrame::Control(offer @ ControlMessage::DirectReady { .. })) =>
                    connect_direct_offer(offer, lan_peer, &pc_weak).await,
                Ok(WireFrame::Control(ControlMessage::DataChannelReady)) => None,
                _ => {
                    client.unavailable("远端未授权文件传输，请在被控端检查文件传输权限");
                    return;
                }
            },
            _ => {
                client.unavailable("远端未确认文件传输，请检查后台服务版本和文件传输权限");
                let _ = dc.close().await;
                return;
            }
        };
        if dc.ready_state() != RTCDataChannelState::Open { return; }
        client.direct_active.store(direct.is_some(), Ordering::Release);
        client.available.store(true, Ordering::Release);
        client.queue_notify.notify_waiters();
        tracing::debug!("viewer file-transfer channel ready");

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
                match msg {
                    ControlMessage::ListDirResult { request_id, current_path, parent_path, entries, error } =>
                        client.apply_listing_result(request_id, current_path, parent_path, entries, error),
                    control => { apply_host_push_control(&client, control); }
                }
            }

            let next = client.pending_queue.lock().unwrap().pop_front();
            let Some(job) = next else {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = closed.notified() => break,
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
                                        control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. }) => {
                                            apply_host_push_control(&client, control);
                                            continue;
                                        }
                                        offer @ ControlMessage::DirectReady { .. } if direct.is_none() => {
                                            direct = connect_direct_offer(offer, lan_peer, &pc_weak).await;
                                            client.direct_active.store(direct.is_some(), Ordering::Release);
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

            let transfer_id = job.id();
            let Some(cancel) = client.cancel_flag(transfer_id) else { continue; };
            if cancel.load(Ordering::Acquire) {
                continue;
            }
            let direct_result = if let Some(conn) = &mut direct {
                let (reader, writer, rx, tx) = &mut conn.stream;
                let result = match &job {
                    PendingJob::Upload { local_path, .. } => {
                        send_file_over_direct(&client, transfer_id, local_path, reader, writer, rx, tx).await
                    }
                    PendingJob::Download { remote_path, relative_path, .. } => {
                        pull_file_over_direct(
                            &client, transfer_id, remote_path, relative_path.as_deref(),
                            &default_receive_dir(), reader, writer, rx, tx,
                        ).await
                    }
                };
                match result {
                    Ok(()) => continue,
                    Err(error) => Some((error, conn.resumable_uploads)),
                }
            } else {
                None
            };
            if direct_result.is_some() {
                direct = None;
                client.direct_active.store(false, Ordering::Release);
            }
            let result = match direct_result {
                Some((error, _)) if !error.is::<DirectLinkFailure>() => Err(error),
                fallback => {
                    if cancel.load(Ordering::Acquire) || client.stopped.load(Ordering::Acquire) {
                        continue;
                    }
                    let resume_upload = fallback.as_ref().is_some_and(|(_, resume)| *resume);
                    if let Some((error, _)) = &fallback {
                        tracing::debug!(%error, transfer_id, "retrying transfer over DataChannel");
                    }
                    let result = match job {
                        PendingJob::Upload { local_path, .. } => {
                            send_file_over_datachannel(
                                &client, transfer_id, &local_path, &dc, &mut dc_rx_rx,
                                &mut buffered_ctrl, resume_upload,
                            ).await
                        }
                        PendingJob::Download { remote_path, relative_path, .. } => {
                            pull_file_over_datachannel(
                                &client, transfer_id, &remote_path, relative_path.as_deref(),
                                &default_receive_dir(), &dc, &mut dc_rx_rx,
                            ).await
                        }
                    };
                    result.map_err(|fallback_error| match fallback {
                        Some((direct_error, _)) => anyhow!("直连通道失败：{direct_error}；DataChannel 回退失败：{fallback_error}"),
                        None => fallback_error,
                    })
                }
            };
            if let Err(error) = result {
                client.update_status(
                    transfer_id,
                    TransferStatus::Failed { reason: error.to_string() },
                    None,
                );
            }
        }
    });

    Ok(channel)
}

type DirectStream = (
    tokio::net::tcp::OwnedReadHalf,
    tokio::net::tcp::OwnedWriteHalf,
    EncryptedStream,
    EncryptedStream,
);

struct DirectConnection {
    stream: DirectStream,
    resumable_uploads: bool,
}

async fn connect_direct_offer(
    offer: ControlMessage,
    lan_peer: Option<IpAddr>,
    pc: &Weak<RTCPeerConnection>,
) -> Option<DirectConnection> {
    let ControlMessage::DirectReady { port, key_b64, token_b64, resumable_uploads } = offer else {
        return None;
    };
    let base64 = base64::engine::general_purpose::STANDARD;
    let key = base64.decode(key_b64).ok()?.try_into().ok()?;
    let token = base64.decode(token_b64).ok()?.try_into().ok()?;
    let mut ips: Vec<_> = lan_peer.into_iter().collect();
    if let Some(pc) = pc.upgrade() {
        if let Some(path) = crate::connection_info::selected_path(&pc).await.filter(|path| !path.relayed()) {
            let ip = path.remote.address.ip();
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    for ip in ips {
        let addr = SocketAddr::new(ip, port);
        match connect_direct_client(addr, key, token).await {
            Ok(stream) => {
                tracing::debug!("direct file transfer stream established");
                return Some(DirectConnection { stream, resumable_uploads });
            }
            Err(error) => tracing::debug!(%error, "direct file transfer connection failed"),
        }
    }
    None
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct DirectLinkFailure(String);

async fn direct_io<T>(operation: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(TRANSFER_IO_TIMEOUT, operation).await {
        Ok(result) => result.map_err(|error| {
            match error.downcast_ref::<std::io::Error>() {
                Some(_) => DirectLinkFailure(error.to_string()).into(),
                None => error,
            }
        }),
        Err(_) => Err(DirectLinkFailure("等待直连通道超时".into()).into()),
    }
}

async fn direct_read(
    crypto: &mut EncryptedStream,
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    scratch: &mut Vec<u8>,
) -> Result<usize> {
    direct_io(crypto.read_frame(reader, scratch)).await?
        .ok_or_else(|| DirectLinkFailure("直连文件传输通道已关闭".into()).into())
}

async fn connect_direct_client(
    addr: SocketAddr,
    key: [u8; 32],
    token: [u8; 16],
) -> Result<DirectStream> {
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
    let Some(cancel_flag) = client.cancel_flag(transfer_id) else { return Ok(()); };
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
    direct_io(tx_crypto.write_frame(writer, &offer)).await?;

    let mut scratch = Vec::with_capacity(4096);
    let resume_offset = loop {
        let len = direct_read(rx_crypto, reader, &mut scratch).await?;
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

    ensure!(resume_offset <= file_size, "无效的上传断点");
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
            return direct_io(tx_crypto.write_frame(writer, &cancel_frame)).await;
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
        direct_io(tx_crypto.write_frame_in_place(writer, &mut frame_buf, 17 + n)).await?;
        offset += n as u64;
        client.update_progress(transfer_id, offset, TransportMode::DirectP2p);
    }

    if cancel_flag.load(Ordering::Acquire) {
        let cancel = encode_control(&ControlMessage::Cancel {
            transfer_id,
            reason: "发送方已取消".into(),
        })?;
        return direct_io(tx_crypto.write_frame(writer, &cancel)).await;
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
    // Once Finish is attempted, the host may already have committed the file.
    // Without a completion receipt the outcome is unknown, not safe to replay.
    const UNCONFIRMED: &str = "远端可能已保存文件，但直连未收到完成回执；请先检查远端";
    direct_io(tx_crypto.write_frame(writer, &finish)).await.map_err(|error| anyhow!("{UNCONFIRMED}：{error}"))?;

    loop {
        let len = direct_read(rx_crypto, reader, &mut scratch).await.map_err(|error| anyhow!("{UNCONFIRMED}：{error}"))?;
        match decode_frame(&scratch[..len]).context(UNCONFIRMED)? {
            WireFrame::Control(ControlMessage::Complete {
                transfer_id: id,
                saved_path, receipt,
            }) if id == transfer_id => {
                client.update_with_location(
                    transfer_id,
                    TransferStatus::Completed { saved_path },
                    Some(TransportMode::DirectP2p),
                    receipt.map(location::Location::Remote),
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

async fn recv_transfer_frame(incoming: &mut mpsc::Receiver<Vec<u8>>) -> Result<Vec<u8>> {
    tokio::time::timeout(TRANSFER_IO_TIMEOUT, incoming.recv())
        .await
        .context("等待 DataChannel 文件传输响应超时")?
        .context("DataChannel 已关闭")
}

async fn send_file_over_datachannel(
    client: &Client,
    transfer_id: u64,
    path: &Path,
    dc: &Arc<RTCDataChannel>,
    dc_rx: &mut mpsc::Receiver<Vec<u8>>,
    buffered_ctrl: &mut VecDeque<ControlMessage>,
    resume_direct_offer: bool,
) -> Result<()> {
    let Some(cancel_flag) = client.cancel_flag(transfer_id) else { return Ok(()); };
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
        // A negotiated direct retry must address the same part file.
        // With older hosts keep the separate hash-addressed SCTP part.
        sha256: if resume_direct_offer { String::new() } else { sha256.clone() },
        mtime,
    })?;
    dc.send(&Bytes::from(offer)).await?;

    let resume_offset = loop {
        let msg = if let Some(m) = buffered_ctrl.pop_front() {
            m
        } else {
            let raw = recv_transfer_frame(dc_rx).await?;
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
            control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. }) =>
                { apply_host_push_control(client, control); }
            _ => {}
        }
    };

    ensure!(resume_offset <= file_size, "无效的上传断点");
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
        let deadline = tokio::time::Instant::now() + TRANSFER_IO_TIMEOUT;
        while offset.saturating_sub(acked) >= DC_WINDOW_BYTES
            || dc.buffered_amount().await >= DC_WINDOW_BYTES as usize
        {
            tokio::select! {
                msg = dc_rx.recv() => {
                    let Some(raw) = msg else { bail!("DataChannel 已关闭"); };
                    if let Ok(WireFrame::Control(ctrl)) = decode_frame(&raw) {
                        match ctrl {
                            ControlMessage::Ack { transfer_id: id, acknowledged_offset } if id == transfer_id => {
                                if acknowledged_offset <= offset {
                                    acked = acked.max(acknowledged_offset);
                                }
                            }
                            ControlMessage::Cancel { transfer_id: id, reason } if id == transfer_id => {
                                bail!("远端取消：{reason}");
                            }
                            control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. }) =>
                                { apply_host_push_control(client, control); }
                            _ => {}
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => bail!("等待 DataChannel 上传确认超时"),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            if cancel_flag.load(Ordering::Acquire) {
                let cancel = encode_control(&ControlMessage::Cancel {
                    transfer_id,
                    reason: "发送方已取消".into(),
                })?;
                let _ = dc.send(&Bytes::from(cancel)).await;
                return Ok(());
            }
        }

        // Drain any non-blocking ACKs and concurrent host pushes.
        while let Ok(raw) = dc_rx.try_recv() {
            if let Ok(WireFrame::Control(control)) = decode_frame(&raw) {
                match control {
                    ControlMessage::Ack { transfer_id: id, acknowledged_offset }
                        if id == transfer_id && acknowledged_offset <= offset =>
                        acked = acked.max(acknowledged_offset),
                    ControlMessage::Cancel { transfer_id: id, reason } if id == transfer_id =>
                        bail!("远端取消：{reason}"),
                    control => { apply_host_push_control(client, control); }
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

    if cancel_flag.load(Ordering::Acquire) {
        let cancel = encode_control(&ControlMessage::Cancel {
            transfer_id,
            reason: "发送方已取消".into(),
        })?;
        let _ = dc.send(&Bytes::from(cancel)).await;
        return Ok(());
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
        let raw = recv_transfer_frame(dc_rx).await?;
        if let Ok(WireFrame::Control(ctrl)) = decode_frame(&raw) {
            match ctrl {
                ControlMessage::Complete {
                    transfer_id: id,
                    saved_path, receipt,
                } if id == transfer_id => {
                    client.update_with_location(
                        transfer_id,
                        TransferStatus::Completed { saved_path },
                        Some(TransportMode::DataChannel),
                        receipt.map(location::Location::Remote),
                    );
                    return Ok(());
                }
                ControlMessage::Cancel {
                    transfer_id: id,
                    reason,
                } if id == transfer_id => bail!("传输失败：{reason}"),
                control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. }) =>
                    { apply_host_push_control(client, control); }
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
        run_direct_host_connection(stream, key, token, recv_dir, Arc::default(), Arc::default()).await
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
    relative_path: Option<&str>,
    file_size: u64,
    mtime: u64,
) -> Result<(String, PathBuf, String, PathBuf, File, u64, Sha256)> {
    let relative = match relative_path {
        Some(path) => sanitize_relative_path(path)?,
        None => PathBuf::from(sanitize_file_name(file_name)?),
    };
    let final_name = relative.file_name().and_then(|name| name.to_str())
        .filter(|name| !name.is_empty()).ok_or_else(|| anyhow!("无效目标文件名"))?.to_owned();
    let target_dir = relative.parent().filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| local_dir.to_path_buf(), |parent| local_dir.join(parent));
    let display_name = relative.to_string_lossy().replace('\\', "/");
    fs::create_dir_all(&target_dir).await?;
    let part_path = target_dir.join(format!(".{final_name}.{file_size}-{mtime}.part"));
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
    Ok((display_name, target_dir, final_name, part_path, file, resume_offset, hasher))
}

#[allow(clippy::too_many_arguments)]
async fn pull_file_over_direct(
    client: &Client,
    transfer_id: u64,
    remote_path: &str,
    relative_path: Option<&str>,
    local_dir: &Path,
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    rx_crypto: &mut EncryptedStream,
    tx_crypto: &mut EncryptedStream,
) -> Result<()> {
    let Some(cancel_flag) = client.cancel_flag(transfer_id) else { return Ok(()); };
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
    direct_io(tx_crypto.write_frame(writer, &req)).await?;

    let mut scratch = Vec::with_capacity(DIRECT_CHUNK_SIZE + 64);
    let (file_name, file_size, mtime) = loop {
        let len = direct_read(rx_crypto, reader, &mut scratch).await?;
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
            WireFrame::Control(control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. })) =>
                { apply_host_push_control(client, control); }
            _ => {}
        }
    };

    let (display_name, target_dir, final_name, part_path, mut file, resume_offset, mut hasher) =
        prepare_local_pull_part(local_dir, &file_name, relative_path, file_size, mtime).await?;
    client.set_total_bytes(transfer_id, file_size, Some(&display_name));
    let mut written = resume_offset;
    client.update_progress(transfer_id, written, TransportMode::DirectP2p);

    let accept = encode_control(&ControlMessage::Accept {
        transfer_id,
        resume_offset,
    })?;
    direct_io(tx_crypto.write_frame(writer, &accept)).await?;

    loop {
        if cancel_flag.load(Ordering::Acquire) {
            let cancel = encode_control(&ControlMessage::Cancel {
                transfer_id,
                reason: "下载已取消".into(),
            })?;
            return direct_io(tx_crypto.write_frame(writer, &cancel)).await;
        }
        let len = direct_read(rx_crypto, reader, &mut scratch).await?;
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
                let identity = location::Identity::read(&file.into_std().await).ok();
                let actual = hex::encode(hasher.finalize());
                ensure!(actual == sha256, "下载文件 SHA-256 校验失败");
                let target = unique_target_path(&target_dir, &final_name).await;
                fs::rename(&part_path, &target).await?;
                let saved_path = target.display().to_string();
                let complete = encode_control(&ControlMessage::Complete {
                    transfer_id,
                    saved_path: saved_path.clone(),
                    receipt: None,
                })?;
                client.update_with_location(
                    transfer_id,
                    TransferStatus::Completed { saved_path },
                    Some(TransportMode::DirectP2p),
                    identity.map(|identity| location::Location::Local(location::Saved { path: target, identity })),
                );
                // A local rename is already final. A failed receipt retires
                // the TCP stream, but must never replay this download.
                if let Err(error) = direct_io(tx_crypto.write_frame(writer, &complete)).await {
                    bail!("本地已保存文件，直连回执发送失败：{error}");
                }
                return Ok(());
            }
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("远端中止下载：{reason}"),
            WireFrame::Control(control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. })) =>
                { apply_host_push_control(client, control); }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pull_file_over_datachannel(
    client: &Client,
    transfer_id: u64,
    remote_path: &str,
    relative_path: Option<&str>,
    local_dir: &Path,
    dc: &Arc<RTCDataChannel>,
    dc_rx: &mut mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    let Some(cancel_flag) = client.cancel_flag(transfer_id) else { return Ok(()); };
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
        let raw = recv_transfer_frame(dc_rx).await?;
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
            WireFrame::Control(control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. })) =>
                { apply_host_push_control(client, control); }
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

    let (display_name, target_dir, final_name, part_path, mut file, resume_offset, mut hasher) =
        prepare_local_pull_part(local_dir, &file_name, relative_path, file_size, mtime).await?;
    client.set_total_bytes(transfer_id, file_size, Some(&display_name));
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
        let raw = recv_transfer_frame(dc_rx).await?;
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
                let identity = location::Identity::read(&file.into_std().await).ok();
                let actual = hex::encode(hasher.finalize());
                ensure!(actual == sha256, "下载文件 SHA-256 校验失败");
                let target = unique_target_path(&target_dir, &final_name).await;
                fs::rename(&part_path, &target).await?;
                let saved_path = target.display().to_string();
                let complete = encode_control(&ControlMessage::Complete {
                    transfer_id,
                    saved_path: saved_path.clone(),
                    receipt: None,
                })?;
                let _ = dc.send(&Bytes::from(complete)).await;
                client.update_with_location(
                    transfer_id,
                    TransferStatus::Completed { saved_path },
                    Some(TransportMode::DataChannel),
                    identity.map(|identity| location::Location::Local(location::Saved { path: target, identity })),
                );
                return Ok(());
            }
            WireFrame::Control(ControlMessage::Cancel {
                transfer_id: id,
                reason,
            }) if id == transfer_id => bail!("远端中止下载：{reason}"),
            WireFrame::Control(control @ (ControlMessage::HostPush { .. } | ControlMessage::HostPushError { .. })) =>
                { apply_host_push_control(client, control); }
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
    fn configured_download_dir_and_shell_folder_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("gui-settings.yaml");
        let target = dir.path().join("custom-downloads");

        std::fs::write(
            &settings_path,
            format!("download_dir: \"{}\"\nother_key: 123\n", target.display()),
        )
        .unwrap();
        assert_eq!(
            read_configured_download_dir_from(&settings_path),
            Some(target.clone())
        );

        // Relative or empty values are ignored so default_receive_dir falls back to system Downloads.
        std::fs::write(&settings_path, "download_dir: \"relative/path\"\n").unwrap();
        assert_eq!(read_configured_download_dir_from(&settings_path), None);
        std::fs::write(&settings_path, "download_dir: \"   \"\n").unwrap();
        assert_eq!(read_configured_download_dir_from(&settings_path), None);

        // Windows User Shell Folder %USERPROFILE% expansion and systemprofile rejection.
        assert_eq!(
            expand_user_shell_folder_path(r"%USERPROFILE%\Downloads", Some(r"C:\Users\alice")),
            Some(PathBuf::from(r"C:\Users\alice\Downloads"))
        );
        assert_eq!(
            expand_user_shell_folder_path(r"D:\MyDownloads", Some(r"C:\Users\alice")),
            Some(PathBuf::from(r"D:\MyDownloads"))
        );
        assert_eq!(
            expand_user_shell_folder_path(
                r"C:\Windows\System32\config\systemprofile\Downloads",
                None
            ),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datachannel_upload_transfers_multiple_max_sized_chunks() {
        datachannel_upload(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datachannel_upload_resumes_the_part_from_an_interrupted_direct_stream() {
        datachannel_upload(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sender_reveals_the_receivers_exact_collision_name_on_each_transport() {
        use crate::native_media::NativePeer;
        for direct in [false, true] {
            let ip = "127.0.0.1".parse().unwrap();
            let root = tempfile::tempdir().unwrap();
            let dest = root.path().join("custom downloads");
            std::fs::create_dir(&dest).unwrap();
            let source = root.path().join("文件, sample.txt");
            std::fs::write(&source, b"new").unwrap();
            let original = dest.join("文件, sample.txt");
            std::fs::write(&original, b"original").unwrap();
            let mut host = NativePeer::new(ip, None, true).await.unwrap();
            let mut viewer = NativePeer::new(ip, None, false).await.unwrap();
            let (_sender, push) = mpsc::unbounded_channel();
            let mut push = Some(push);
            let dir = dest.clone();
            let tasks = host.tasks.clone();
            host.pc.on_data_channel(Box::new(move |channel| {
                let push = push.take().unwrap();
                let dir = dir.clone();
                let tasks = tasks.clone();
                Box::pin(async move { serve_channel(channel, dir, tasks, push, direct) })
            }));
            let client = Arc::new(Client::new());
            let _channel = viewer_channel(&viewer.pc, client.clone(), Some(ip), true, viewer.tasks.clone()).await.unwrap();
            host.remote(viewer.description(true).await.unwrap(), ip).await.unwrap();
            viewer.remote(host.description(false).await.unwrap(), ip).await.unwrap();
            tokio::try_join!(host.connected(), viewer.connected()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !client.available() { tokio::time::sleep(Duration::from_millis(5)).await; }
                assert_eq!(client.direct_active(), direct);
                let id = client.send_file(source.clone()).unwrap();
                while !client.transfer(id).unwrap().status.is_terminal() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let target = dest.join("文件, sample (1).txt");
                assert_eq!(client.transfer(id).unwrap().status,
                    TransferStatus::Completed { saved_path: target.display().to_string() });
                assert_eq!(std::fs::read(&original).unwrap(), b"original");
                assert_eq!(std::fs::read(&target).unwrap(), b"new");
                // An isolated subprocess supplies a one-command file manager
                // fixture. Ordinary test runs never open the user's desktop.
                #[cfg(target_os = "linux")]
                if let Some(log) = std::env::var_os("ECLIPSE_OWNED_LOCATION_LOG") {
                    client.open_location(id);
                    while client.location_status(id).0 { tokio::time::sleep(Duration::from_millis(5)).await; }
                    assert!(client.location_status(id).1.is_none());
                    assert_eq!(std::fs::read_to_string(log).unwrap(), dest.to_str().unwrap());
                }
                // Leave both plausible wrong locations in place. A real
                // round trip must report that the specific new file moved.
                std::fs::rename(&target, dest.join("moved")).unwrap();
                client.open_location(id);
                while client.location_status(id).0 { tokio::time::sleep(Duration::from_millis(5)).await; }
                assert_eq!(client.location_status(id).1.as_deref(), Some("文件已移动或删除"));
                assert!(matches!(client.transfer(id).unwrap().status, TransferStatus::Completed { .. }));
            }).await.unwrap();
            host.close().await;
            viewer.close().await;
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reveal_calls_the_receiving_desktop_with_its_custom_folder() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let open = root.path().join("xdg-open");
        let log = root.path().join("opened");
        std::fs::write(&open, "#!/bin/sh\n[ \"$#\" = 1 ] || exit 2\nprintf %s \"$1\" > \"$ECLIPSE_OWNED_LOCATION_LOG\"\n").unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "file_transfer::tests::sender_reveals_the_receivers_exact_collision_name_on_each_transport"])
            .env("PATH",root.path())
            .env("ECLIPSE_OWNED_LOCATION_LOG",&log)
            .output().unwrap();
        assert!(result.status.success() && log.is_file(), "{}{}",String::from_utf8_lossy(&result.stdout),String::from_utf8_lossy(&result.stderr));
    }

    #[test]
    fn legacy_completion_displays_remote_text_without_authorizing_local_open() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let client = Client::new();
        let id = client.send_file(file.path().to_owned()).unwrap();
        let saved_path = file.path().display().to_string();
        let message: ControlMessage = serde_json::from_value(serde_json::json!({
            "type":"complete", "transfer_id":id, "saved_path":saved_path,
        })).unwrap();
        assert!(matches!(message, ControlMessage::Complete {receipt:None, ..}));
        client.update_status(id, TransferStatus::Completed {saved_path}, None);
        client.open_location(id);
        assert!(client.location_status(id).1.unwrap().contains("远端没有提供位置回执"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fallback_worker_reports_disk_failure_and_then_sends_past_two_windows() {
        use crate::native_media::NativePeer;
        let ip = "127.0.0.1".parse().unwrap();
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("receive");
        let source = root.path().join("generated.bin");
        std::fs::write(&dest, b"not a directory").unwrap();
        let bytes = (0..(DC_WINDOW_BYTES * 2 + 131_073)).map(|i| (i % 241) as u8).collect::<Vec<_>>();
        std::fs::write(&source, &bytes).unwrap();
        let mut host = NativePeer::new(ip, None, true).await.unwrap();
        let mut viewer = NativePeer::new(ip, None, false).await.unwrap();
        let (_hold, push) = mpsc::unbounded_channel();
        let mut push = Some(push);
        let receive = dest.clone();
        let tasks = host.tasks.clone();
        host.pc.on_data_channel(Box::new(move |channel| {
            let receive = receive.clone();
            let tasks = tasks.clone();
            let push = push.take().unwrap();
            Box::pin(async move { serve_channel(channel, receive, tasks, push, false); })
        }));
        let client = Arc::new(Client::new());
        let _channel = viewer_channel(&viewer.pc, client.clone(), None, true, viewer.tasks.clone()).await.unwrap();
        host.remote(viewer.description(true).await.unwrap(), ip).await.unwrap();
        viewer.remote(host.description(false).await.unwrap(), ip).await.unwrap();
        tokio::try_join!(host.connected(), viewer.connected()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !client.available() { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.unwrap();
        assert!(!client.direct_active());
        let send = || async {
            let id = client.send_file(source.clone()).unwrap();
            loop {
                let current = client.snapshot().into_iter().find(|r|r.transfer_id == id).unwrap();
                if current.status.is_terminal() { return current; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let rejected = tokio::time::timeout(Duration::from_secs(5), send()).await.unwrap();
        assert!(matches!(rejected.status, TransferStatus::Failed { reason } if reason.contains("远端") && !reason.contains("超时")));
        std::fs::remove_file(&dest).unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(18), send()).await.unwrap();
        assert_eq!(sent.mode, TransportMode::DataChannel);
        assert!(matches!(sent.status, TransferStatus::Completed { .. }), "{:?}",sent.status);
        assert_eq!(sent.transferred_bytes, bytes.len() as u64);
        assert_eq!(Sha256::digest(std::fs::read(dest.join("generated.bin")).unwrap()), Sha256::digest(&bytes));
        host.close().await;
        viewer.close().await;
    }

    async fn datachannel_upload(resume: bool) {
        use crate::native_media::NativePeer;

        let ip = "127.0.0.1".parse().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let receive_dir = dir.path().join("received");
        std::fs::create_dir_all(&receive_dir).unwrap();
        let source = dir.path().join("generated-datachannel.bin");
        let payload: Vec<u8> = (0..(DC_CHUNK_SIZE * 2 + 123))
            .map(|index| (index % 251) as u8)
            .collect();
        std::fs::write(&source, &payload).unwrap();

        let mut host = NativePeer::new(ip, None, true).await.unwrap();
        let mut viewer = NativePeer::new(ip, None, false).await.unwrap();
        let (_push_tx, push_rx) = mpsc::unbounded_channel();
        let mut push_rx = Some(push_rx);
        let host_dir = receive_dir.clone();
        let tasks = host.tasks.clone();
        host.pc.on_data_channel(Box::new(move |channel| {
            let host_dir = host_dir.clone();
            let tasks = tasks.clone();
            let push_rx = push_rx.take().expect("one generated file transfer channel");
            Box::pin(async move {
                host_channel(channel, host_dir, tasks, push_rx, true);
            })
        }));

        let channel = viewer.pc.create_data_channel(LABEL, None).await.unwrap();
        let (incoming, mut incoming_rx) = mpsc::channel(256);
        let resume_offset = Arc::new(AtomicU64::new(u64::MAX));
        let observed = resume_offset.clone();
        channel.on_message(Box::new(move |message| {
            let incoming = incoming.clone();
            let observed = observed.clone();
            Box::pin(async move {
                if let Ok(WireFrame::Control(ControlMessage::Accept { resume_offset, .. })) =
                    decode_frame(&message.data)
                {
                    observed.store(resume_offset, Ordering::Release);
                }
                let _ = incoming.send(message.data.to_vec()).await;
            })
        }));

        host.remote(viewer.description(true).await.unwrap(), ip)
            .await
            .unwrap();
        viewer
            .remote(host.description(false).await.unwrap(), ip)
            .await
            .unwrap();
        tokio::try_join!(host.connected(), viewer.connected()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while channel.ready_state() != RTCDataChannelState::Open {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("DataChannel did not open");

        let client = Client::new();
        let transfer_id = client.send_file(source.clone()).unwrap();
        let mut expected_offset = 0;
        if resume {
            let raw = tokio::time::timeout(Duration::from_secs(3), incoming_rx.recv())
                .await.unwrap().unwrap();
            let WireFrame::Control(offer) = decode_frame(&raw).unwrap() else {
                panic!("expected direct offer");
            };
            let conn = connect_direct_offer(offer, Some(ip), &Arc::downgrade(&viewer.pc))
                .await.unwrap();
            assert!(conn.resumable_uploads);
            let (mut reader, mut writer, mut rx, mut tx) = conn.stream;
            let (file_size, mtime, _) = compute_file_sha256(&source).await.unwrap();
            let offer = encode_control(&ControlMessage::Offer {
                transfer_id,
                file_name: "generated-datachannel.bin".into(),
                file_size,
                mtime,
                sha256: String::new(),
            }).unwrap();
            tx.write_frame(&mut writer, &offer).await.unwrap();
            let mut scratch = Vec::new();
            let n = direct_read(&mut rx, &mut reader, &mut scratch).await.unwrap();
            assert!(matches!(decode_frame(&scratch[..n]).unwrap(), WireFrame::Control(
                ControlMessage::Accept { resume_offset: 0, .. }
            )));
            let prefix = &payload[..DC_CHUNK_SIZE + 7];
            tx.write_frame(&mut writer, &encode_chunk(transfer_id, 0, prefix)).await.unwrap();
            // Close TCP and immediately send the fallback Offer. The host
            // must wait for the direct receiver to flush before resuming.
            writer.shutdown().await.unwrap();
            expected_offset = prefix.len() as u64;
        }
        let mut buffered = VecDeque::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            send_file_over_datachannel(
                &client,
                transfer_id,
                &source,
                &channel,
                &mut incoming_rx,
                &mut buffered,
                resume,
            ),
        )
        .await
        .expect("DataChannel upload timed out")
        .expect("DataChannel upload failed");

        let target = receive_dir.join("generated-datachannel.bin");
        assert_eq!(resume_offset.load(Ordering::Acquire), expected_offset);
        assert_eq!(std::fs::read(target).unwrap(), payload);
        assert_eq!(std::fs::read_dir(receive_dir).unwrap().count(), 1);
        assert!(matches!(
            client.snapshot()[0].status,
            TransferStatus::Completed { .. }
        ));
        host.close().await;
        viewer.close().await;
    }

    #[tokio::test]
    async fn direct_upload_does_not_retry_after_sending_finish_without_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("generated.bin");
        std::fs::write(&local, b"generated").unwrap();
        let client = Client::new();
        let id = client.send_file(local.clone()).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let key = [1; 32];
        let token = [2; 16];
        let host = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut auth = [0; 16];
            stream.read_exact(&mut auth).await.unwrap();
            assert_eq!(auth, token);
            stream.write_all(b"OK").await.unwrap();
            let mut rx = EncryptedStream::new(&key, false).unwrap();
            let mut tx = EncryptedStream::new(&key, false).unwrap();
            let mut scratch = Vec::new();
            let n = rx.read_frame(&mut stream, &mut scratch).await.unwrap().unwrap();
            assert!(matches!(decode_frame(&scratch[..n]).unwrap(), WireFrame::Control(
                ControlMessage::Offer { transfer_id, .. }
            ) if transfer_id == id));
            let accept = encode_control(&ControlMessage::Accept { transfer_id: id, resume_offset: 0 }).unwrap();
            tx.write_frame(&mut stream, &accept).await.unwrap();
            loop {
                let n = rx.read_frame(&mut stream, &mut scratch).await.unwrap().unwrap();
                if matches!(decode_frame(&scratch[..n]).unwrap(), WireFrame::Control(
                    ControlMessage::Finish { transfer_id, .. }
                ) if transfer_id == id) {
                    break;
                }
            }
            // The host can rename after Finish even if its receipt is lost.
        });
        let (mut reader, mut writer, mut rx, mut tx) =
            connect_direct_client(address, key, token).await.unwrap();
        let error = send_file_over_direct(&client, id, &local, &mut reader, &mut writer, &mut rx, &mut tx)
            .await.unwrap_err();
        host.await.unwrap();
        assert!(!error.is::<DirectLinkFailure>(), "{error:#}");
        assert!(error.to_string().contains("未收到完成回执"), "{error:#}");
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
            run_direct_host_connection(stream, key, token, remote_dir_clone, Arc::default(), Arc::default())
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
            None,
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

    #[tokio::test]
    async fn pulled_folder_entries_land_below_downloads_without_flattening() {
        let root = tempfile::tempdir().unwrap();
        let (display, target_dir, final_name, part_path, _file, offset, _hasher) =
            prepare_local_pull_part(
                root.path(),
                "report.txt",
                Some("Selected/2026/report.txt"),
                3,
                42,
            )
            .await
            .unwrap();
        assert_eq!(display, "Selected/2026/report.txt");
        assert_eq!(target_dir, root.path().join("Selected/2026"));
        assert_eq!(final_name, "report.txt");
        assert_eq!(offset, 0);
        assert_eq!(part_path, target_dir.join(".report.txt.3-42.part"));
    }

    #[test]
    fn host_push_paths_reject_escape_and_keep_folder_hierarchy() {
        assert!(sanitize_relative_path("../secret.txt").is_err());
        assert!(sanitize_relative_path("folder/../../secret.txt").is_err());
        assert_eq!(
            sanitize_relative_path("folder/sub/report.txt").unwrap(),
            PathBuf::from("folder/sub/report.txt")
        );
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Selected");
        std::fs::create_dir_all(folder.join("nested")).unwrap();
        std::fs::write(folder.join("a.txt"), b"a").unwrap();
        std::fs::write(folder.join("nested/b.txt"), b"b").unwrap();
        let files = collect_host_push_files(&[folder]).unwrap();
        let mut paths: Vec<_> = files.into_iter().map(|file| file.relative_path).collect();
        paths.sort();
        assert_eq!(paths, ["Selected/a.txt", "Selected/nested/b.txt"]);
    }

    #[test]
    fn host_push_offer_queues_a_download_named_by_its_relative_path() {
        let client = Client::new();
        assert!(apply_host_push_control(
            &client,
            ControlMessage::HostPush {
                remote_path: "/remote/Selected/a.txt".into(),
                relative_path: "Selected/a.txt".into(),
            }
        ));
        let snapshots = client.snapshot();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].direction, TransferDirection::Download);
        assert_eq!(snapshots[0].file_name, "a.txt");
        assert!(matches!(snapshots[0].status, TransferStatus::Queued));
    }

    #[test]
    fn a_reconnected_client_cannot_reuse_a_pending_control_transfer_id() {
        let prior = Client::new();
        let id = prior.pull_file("generated".into(), "generated".into(), 10).unwrap();
        let next = Client::new();
        let fresh = next.pull_file("generated".into(), "generated".into(), 10).unwrap();
        assert_ne!(id, fresh);
        assert!(next.transfer(id).is_none());
        assert_eq!(next.transfer(fresh).unwrap().transfer_id, fresh);
    }

    #[test]
    fn dismiss_finished_keeps_only_active_transfers() {
        let client = Client::new();
        let cancelled = Arc::new(AtomicBool::new(false));
        client.transfers.lock().unwrap().extend([
            TransferEntry {
                transfer_id: 1,
                direction: TransferDirection::Upload,
                file_name: "active.bin".into(),
                local_path: PathBuf::from("active.bin"),
                total_bytes: 10,
                transferred_bytes: 0,
                started_at: None,
                last_sample_at: None,
                last_sample_bytes: 0,
                speed_bytes_per_sec: 0.0,
                mode: TransportMode::Pending,
                status: TransferStatus::Queued,
                location: None,
                cancelled: cancelled.clone(),
            },
            TransferEntry {
                transfer_id: 2,
                direction: TransferDirection::Upload,
                file_name: "done.bin".into(),
                local_path: PathBuf::from("done.bin"),
                total_bytes: 10,
                transferred_bytes: 10,
                started_at: None,
                last_sample_at: None,
                last_sample_bytes: 0,
                speed_bytes_per_sec: 0.0,
                mode: TransportMode::DataChannel,
                status: TransferStatus::Completed { saved_path: "done.bin".into() },
                location: None,
                cancelled: cancelled.clone(),
            },
            TransferEntry {
                transfer_id: 3,
                direction: TransferDirection::Upload,
                file_name: "failed.bin".into(),
                local_path: PathBuf::from("failed.bin"),
                total_bytes: 10,
                transferred_bytes: 0,
                started_at: None,
                last_sample_at: None,
                last_sample_bytes: 0,
                speed_bytes_per_sec: 0.0,
                mode: TransportMode::Pending,
                status: TransferStatus::Failed { reason: "generated".into() },
                location: None,
                cancelled,
            },
        ]);
        client.dismiss_finished();
        let remaining = client.snapshot();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].transfer_id, 1);
        assert!(matches!(remaining[0].status, TransferStatus::Queued));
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
    fn datachannel_chunk_frame_fits_the_sctp_receive_buffer() {
        let payload = vec![0u8; DC_CHUNK_SIZE];
        let frame = encode_chunk(1, 0, &payload);
        assert!(
            frame.len() <= u16::MAX as usize,
            "DataChannel frame {} exceeds the 65535-byte SCTP receive buffer",
            frame.len()
        );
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
            run_direct_host_connection(stream, key, token, recv_dir_clone, Arc::default(), Arc::default())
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

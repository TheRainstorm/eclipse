//! Linux Sway/wlroots virtual displays.
//!
//! Sway exposes headless outputs through its IPC socket. Eclipse attaches to
//! the active Sway session when one exists, and on a machine without physical
//! displays starts an Eclipse-owned headless Sway compositor. The latter is
//! pointed at explicitly by `uu-capture`, so an X11 launcher process can keep
//! its own GUI while virtual displays live in the managed Wayland session.
//!
//! Sway 1.7 (wlroots 0.15) rejects `WLR_OUTPUT_STATE_ENABLED` on headless
//! outputs, so `output ... disable` and `unplug` cannot remove a display there.
//! On those compositors a disabled display is hidden as a 1x1 output with scale
//! 2 at an off-layout position; capture filters it out. Sway 1.8+ unplugs the
//! output instead.

use super::*;
use fs2::FileExt;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
use tempfile::TempDir;

const IPC_MAGIC: &[u8; 6] = b"i3-ipc";
const IPC_RUN_COMMAND: u32 = 0;
const IPC_GET_OUTPUTS: u32 = 3;
const IPC_GET_TREE: u32 = 4;
const IPC_GET_VERSION: u32 = 7;
const MAX_IPC_REPLY: usize = 16 * 1024 * 1024;
const HEADLESS_PREFIX: &str = "HEADLESS-";
const HIDDEN_POSITION: i32 = 16_384;
// At 1x1, 2 is the smallest integral scale that gives wlroots 0.15 a
// zero-sized logical rectangle. Scale is also sent to the windows on the
// output. A large sentinel makes them allocate giant fonts and surfaces.
const HIDDEN_SCALE: u32 = 2;
const HIDDEN_MODE: &str = "1x1@60Hz";
const SWAY_START_TIMEOUT: Duration = Duration::from_secs(8);
const OUTPUT_SETTLE_TIMEOUT: Duration = Duration::from_millis(750);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MIN_SPEC_WIDTH: u32 = 320;
const MIN_SPEC_HEIGHT: u32 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionMode {
    Attached,
    Owned,
}

struct OwnedSway {
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for OwnedSway {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct SwayProcess {
    child: Child,
    _runtime: TempDir,
    ipc: PathBuf,
    wayland: PathBuf,
    version: (u32, u32),
}

struct ActiveSession {
    mode: SessionMode,
    ipc: PathBuf,
    wayland: Option<PathBuf>,
    override_active: bool,
    version: (u32, u32),
    _owner: Option<OwnedSway>,
}

#[derive(Clone, Debug, PartialEq)]
struct SwOutput {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
    /// Present in the compositor layout with a usable size.
    active: bool,
    /// Only HEADLESS-N outputs are managed by Eclipse.
    headless: bool,
    actual: Option<Spec>,
}

impl SwOutput {
    fn key(&self) -> TargetKey {
        TargetKey {
            adapter: (0, 0),
            target: 0,
            monitor_path: self.name.clone(),
        }
    }

    fn target(&self) -> Target {
        Target {
            key: self.key(),
            name: self.name.clone(),
            source: self.name.clone(),
            active: self.active,
            available: true,
            actual: self.active.then_some(self.actual).flatten(),
        }
    }
}

#[derive(Clone, Debug)]
struct KnownDisplay {
    output: String,
    name: String,
    spec: Spec,
    position: Option<Position>,
}

#[derive(Clone, Debug)]
struct ReplacedPhysical {
    output_name: String,
    mode: String,
    scale: f64,
    position: Position,
    shifted_neighbors: Vec<(String, Position)>,
}

#[derive(Default)]
struct State {
    session: Option<ActiveSession>,
    known: BTreeMap<Uuid, KnownDisplay>,
    replaced: BTreeMap<String, ReplacedPhysical>,
    store: Option<PathBuf>,
}

pub(super) struct Linux {
    state: Mutex<State>,
}

impl Default for Linux {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }
}

impl Drop for Linux {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct SessionUnavailable {
    reason: String,
    /// A normal desktop is available, so automatic headless creation should
    /// fall back to ordinary monitor selection rather than failing the stream.
    fallback: bool,
}

enum EnsureError {
    Unavailable(SessionUnavailable),
    Failed(String),
}

struct FileClaim {
    _file: File,
}
impl Claim for FileClaim {}

fn platform(error: impl std::fmt::Display) -> Error {
    Error::Platform(error.to_string())
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn is_socket(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

fn runtime_base() -> PathBuf {
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if path.as_os_str().len() < 60 {
            return path;
        }
    }
    std::env::temp_dir().join(format!("eclipse-runtime-{}", current_uid()))
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a private directory", path.display()),
            ));
        }
    } else {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
            return Some(candidate);
        }
    }
    None
}

fn first_render_node() -> Option<PathBuf> {
    let mut nodes: Vec<_> = fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("renderD"))
                && File::open(path).is_ok()
        })
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

fn wayland_path(display: &std::ffi::OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(display);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(runtime_base().join(path))
    }
}

fn scan_sway_ipc(directory: &Path, uid: u32) -> Vec<PathBuf> {
    let prefix = format!("sway-ipc.{uid}.");
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut sockets: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".sock"))
                && is_socket(path)
        })
        .map(|path| {
            let modified = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path)
        })
        .collect();
    sockets.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    sockets.into_iter().map(|(_, path)| path).collect()
}

fn find_wayland_socket(directory: &Path) -> Option<PathBuf> {
    let mut sockets: Vec<(SystemTime, PathBuf)> = fs::read_dir(directory)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
                && is_socket(path)
        })
        .map(|path| {
            let modified = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path)
        })
        .collect();
    sockets.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    sockets.pop().map(|(_, path)| path)
}

fn discover_existing_sway() -> Option<ActiveSession> {
    let uid = current_uid();
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("SWAYSOCK") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        for path in scan_sway_ipc(&runtime, uid) {
            if !candidates.contains(&path) {
                candidates.push(path);
            }
        }
    }

    let env_wayland = std::env::var_os("WAYLAND_DISPLAY").filter(|value| !value.is_empty());
    let explicit_sway = std::env::var_os("SWAYSOCK").is_some();

    for ipc in candidates {
        if !is_socket(&ipc) {
            continue;
        }
        let Ok((major, minor, variant)) = sway_version(&ipc) else {
            continue;
        };
        if variant.as_deref().is_some_and(|value| value != "sway") {
            continue;
        }
        if let Some(display) = &env_wayland {
            let Some(socket) = wayland_path(display) else {
                continue;
            };
            if ipc.parent() != socket.parent() || !is_socket(&socket) || !uu_capture::wayland::available() {
                continue;
            }
            return Some(ActiveSession {
                mode: SessionMode::Attached,
                ipc,
                wayland: Some(socket),
                override_active: false,
                version: (major, minor),
                _owner: None,
            });
        }
        if explicit_sway {
            let Some(socket) = ipc.parent().and_then(find_wayland_socket) else {
                continue;
            };
            let previous = uu_capture::wayland_socket();
            uu_capture::set_wayland_socket(Some(socket.clone()));
            let available = uu_capture::wayland::available();
            if !available {
                uu_capture::set_wayland_socket(previous);
                continue;
            }
            return Some(ActiveSession {
                mode: SessionMode::Attached,
                ipc,
                wayland: Some(socket),
                override_active: true,
                version: (major, minor),
                _owner: None,
            });
        }
    }
    None
}

fn non_headless_reason() -> Option<SessionUnavailable> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()) {
        return Some(SessionUnavailable {
            reason: uu_i18n::text(
                "当前 Wayland 桌面不是 Sway，无法创建可采集的命名虚拟输出；请在 Sway 会话中运行 Eclipse。",
            )
            .into(),
            fallback: true,
        });
    }
    if std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty())
        && uu_capture::x11::has_connected_outputs(None).unwrap_or(false)
    {
        return Some(SessionUnavailable {
            reason: uu_i18n::text(
                "当前 X11 桌面存在物理显示器，无法在 X11 会话中动态添加输出；无物理显示的 Linux 主机或 Sway 会话可使用 Linux 虚拟显示器。",
            )
            .into(),
            fallback: true,
        });
    }
    None
}

fn ensure_session_locked(state: &mut State) -> std::result::Result<(), EnsureError> {
    if let Some(session) = state.session.as_ref() {
        let healthy = sway_version(&session.ipc).is_ok()
            && session.wayland.as_ref().is_none_or(|path| is_socket(path));
        if healthy {
            if session.override_active {
                if let Some(path) = &session.wayland {
                    if uu_capture::wayland_socket().as_deref() != Some(path.as_path()) {
                        uu_capture::set_wayland_socket(Some(path.clone()));
                    }
                }
            }
            return Ok(());
        }
        if let Some(old) = state.session.take() {
            if old.override_active {
                uu_capture::set_wayland_socket(None);
            }
        }
    }

    if let Some(session) = discover_existing_sway() {
        state.session = Some(session);
        return Ok(());
    }

    if let Some(unavailable) = non_headless_reason() {
        return Err(EnsureError::Unavailable(unavailable));
    }

    let Some(sway) = find_in_path("sway") else {
        return Err(EnsureError::Unavailable(SessionUnavailable {
            reason: uu_i18n::text(
                "未安装 Sway，无法创建 Linux 虚拟显示器。Ubuntu 22.04 可执行：sudo apt install --no-install-recommends sway foot",
            )
            .into(),
            fallback: false,
        }));
    };

    let session = start_owned_sway(&sway).map_err(EnsureError::Failed)?;
    if let Some(path) = &session.wayland {
        uu_capture::set_wayland_socket(Some(path.clone()));
    }
    state.session = Some(session);
    Ok(())
}

fn start_owned_sway(sway: &Path) -> std::result::Result<ActiveSession, String> {
    // Linux PR_SET_PDEATHSIG tracks the creating *thread*. A GUI task or a
    // blocking-pool worker can retire long before the display. Spawn and reap
    // the child on a thread held by the session, retaining crash cleanup.
    let executable = sway.to_owned();
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopping) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("eclipse-sway".into())
        .spawn(move || {
            let mut process = match spawn_sway(&executable) {
                Ok(process) => process,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let info = (process.ipc.clone(), process.wayland.clone(), process.version);
            if ready.send(Ok(info)).is_ok() {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stopping.recv_timeout(Duration::from_secs(1))
                {
                    match process.child.try_wait() {
                        Ok(None) => {}
                        Ok(Some(status)) => {
                            tracing::warn!(%status, "managed Sway exited");
                            return;
                        }
                        Err(_) => break,
                    }
                }
            }
            stop_owned(process);
        })
        .map_err(|error| format!("无法启动虚拟桌面管理线程：{error}"))?;
    let owner = OwnedSway { stop, worker: Some(worker) };
    let (ipc, wayland, version) = startup.recv()
        .map_err(|_| "虚拟桌面管理线程在启动时退出".to_owned())??;
    Ok(ActiveSession {
        mode: SessionMode::Owned,
        ipc,
        wayland: Some(wayland),
        override_active: true,
        version,
        _owner: Some(owner),
    })
}

fn spawn_sway(sway: &Path) -> std::result::Result<SwayProcess, String> {
    let base = runtime_base();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)
        .map_err(|error| format!("无法创建运行时目录 {}：{error}", base.display()))?;
    let runtime = tempfile::Builder::new()
        .prefix("eclipse-sway-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&base)
        .map_err(|error| format!("无法创建无头 Sway 运行时目录：{error}"))?;
    let config = runtime.path().join("sway.conf");
    let xwayland = if find_in_path("Xwayland").is_some() {
        "xwayland enable"
    } else {
        "xwayland disable"
    };
    let config_body = format!(
        "# Generated by Eclipse for its managed virtual displays.\n{xwayland}\nseat seat0 fallback true\ndefault_border pixel 1\nhide_edge_borders smart\n"
    );
    fs::write(&config, config_body).map_err(|error| format!("无法写入 Sway 配置：{error}"))?;
    let log = runtime.path().join("sway.log");

    let mut attempts: Vec<(&str, Option<PathBuf>)> = Vec::new();
    if let Some(node) = first_render_node() {
        attempts.push(("gles2", Some(node)));
    }
    attempts.push(("pixman", None));

    let mut last_error = String::new();
    for (renderer, render_node) in attempts {
        let _ = fs::remove_file(&log);
        for entry in fs::read_dir(runtime.path()).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
            if name.starts_with("wayland-")
                || (name.starts_with("sway-ipc.") && name.ends_with(".sock"))
            {
                let _ = fs::remove_file(path);
            }
        }
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|error| format!("无法创建 Sway 日志：{error}"))?;
        let stderr = stdout
            .try_clone()
            .map_err(|error| format!("无法复用 Sway 日志句柄：{error}"))?;
        let mut command = Command::new(sway);
        command
            .arg("-c")
            .arg(&config)
            .arg("--unsupported-gpu")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("SWAYSOCK")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "sway")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_HEADLESS_OUTPUTS", "0")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", renderer)
            .env("WLR_NO_HARDWARE_CURSORS", "1")
            .env_remove("WLR_RENDER_DRM_DEVICE")
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        if let Some(node) = &render_node {
            command.env("WLR_RENDER_DRM_DEVICE", node);
        }
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: only async-signal-safe libc calls run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                last_error = format!("无法启动 Sway（{renderer}）：{error}");
                continue;
            }
        };
        let deadline = Instant::now() + SWAY_START_TIMEOUT;
        let mut started = None;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                last_error = format!(
                    "Sway（{renderer}）在启动时退出（{status}）：{}",
                    read_log_tail(&log)
                );
                break;
            }
            let sockets = find_wayland_socket(runtime.path());
            let ipcs = scan_sway_ipc(runtime.path(), current_uid());
            if let (Some(wayland), Some(ipc)) = (sockets, ipcs.into_iter().next()) {
                if let Ok((major, minor, variant)) = sway_version(&ipc) {
                    if variant.as_deref().is_none_or(|value| value == "sway") {
                        started = Some((ipc, wayland, (major, minor)));
                        break;
                    }
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        if let Some((ipc, wayland, version)) = started {
            return Ok(SwayProcess {
                child,
                _runtime: runtime,
                ipc,
                wayland,
                version,
            });
        }
        let _ = child.kill();
        let _ = child.wait();
        if last_error.is_empty() {
            last_error = format!(
                "Sway（{renderer}）未在 {} 秒内创建 Wayland 与 IPC 套接字：{}",
                SWAY_START_TIMEOUT.as_secs(),
                read_log_tail(&log)
            );
        }
    }
    Err(last_error)
}

fn stop_owned(mut owned: SwayProcess) {
    let _ = sway_command(&owned.ipc, "exit");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if owned.child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    if owned.child.try_wait().ok().flatten().is_none() {
        let _ = owned.child.kill();
        let _ = owned.child.wait();
    }
    // The process owns its TempDir until after wait() releases the sockets.
}

fn read_log_tail(path: &Path) -> String {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut bytes = Vec::new();
    let _ = file.take(4096).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes)
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect::<String>()
        .trim()
        .to_owned()
}

fn ipc_call(path: &Path, kind: u32, payload: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut stream = UnixStream::connect(path)
        .map_err(|error| format!("无法连接 Sway IPC {}：{error}", path.display()))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(|error| error.to_string())?;
    let mut header = [0u8; 14];
    header[..6].copy_from_slice(IPC_MAGIC);
    header[6..10].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    header[10..14].copy_from_slice(&kind.to_le_bytes());
    stream
        .write_all(&header)
        .and_then(|_| stream.write_all(payload))
        .map_err(|error| format!("Sway IPC 写入失败：{error}"))?;
    let mut reply_header = [0u8; 14];
    stream
        .read_exact(&mut reply_header)
        .map_err(|error| format!("Sway IPC 读取失败：{error}"))?;
    if &reply_header[..6] != IPC_MAGIC {
        return Err("Sway IPC 响应头无效".into());
    }
    let length = u32::from_le_bytes(reply_header[6..10].try_into().unwrap()) as usize;
    if length > MAX_IPC_REPLY {
        return Err("Sway IPC 响应过大".into());
    }
    let mut reply = vec![0u8; length];
    stream
        .read_exact(&mut reply)
        .map_err(|error| format!("Sway IPC 响应不完整：{error}"))?;
    Ok(reply)
}

fn sway_command(path: &Path, command: &str) -> std::result::Result<(), String> {
    let reply = ipc_call(path, IPC_RUN_COMMAND, command.as_bytes())?;
    let values: Vec<Value> =
        serde_json::from_slice(&reply).map_err(|error| format!("Sway 命令响应无效：{error}"))?;
    if values.is_empty() {
        return Err(format!("Sway 命令没有返回结果：{command}"));
    }
    for value in values {
        if value.get("success").and_then(Value::as_bool) != Some(true) {
            let message = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Sway 命令执行失败");
            return Err(message.to_owned());
        }
    }
    Ok(())
}

fn sway_version(path: &Path) -> std::result::Result<(u32, u32, Option<String>), String> {
    let reply = ipc_call(path, IPC_GET_VERSION, b"")?;
    let value: Value =
        serde_json::from_slice(&reply).map_err(|error| format!("Sway 版本响应无效：{error}"))?;
    let variant = value
        .get("variant")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut major = value.get("major").and_then(Value::as_u64).unwrap_or(0) as u32;
    let mut minor = value.get("minor").and_then(Value::as_u64).unwrap_or(0) as u32;
    if major == 0 {
        let human = value
            .get("human_readable")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut parts = human
            .split(|ch: char| !ch.is_ascii_digit())
            .filter(|part| !part.is_empty());
        major = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        minor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    }
    if major == 0 {
        return Err("无法识别 Sway 版本".into());
    }
    Ok((major, minor, variant))
}

fn parse_output(value: &Value) -> Option<SwOutput> {
    let name = value.get("name")?.as_str()?.to_owned();
    let headless = name
        .strip_prefix(HEADLESS_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_digit()));
    let rect = value.get("rect")?;
    let x = rect.get("x")?.as_i64()?.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let y = rect.get("y")?.as_i64()?.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let width = rect
        .get("width")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .clamp(0, u32::MAX as i64) as u32;
    let height = rect
        .get("height")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .clamp(0, u32::MAX as i64) as u32;
    let raw_active = value.get("active").and_then(Value::as_bool).unwrap_or(false);
    let scale = value.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
    let active = raw_active && width > 0 && height > 0 && scale > 0.0;
    let actual = value
        .get("current_mode")
        .and_then(|mode| {
            let width = mode.get("width")?.as_u64()? as u32;
            let height = mode.get("height")?.as_u64()? as u32;
            let refresh = mode.get("refresh")?.as_u64()? as u32;
            let spec = Spec {
                width,
                height,
                refresh_millihz: refresh,
                hdr: false,
            };
            spec.validate().ok().map(|_| spec)
        })
        .filter(|_| active)
        .filter(|spec| spec.width >= MIN_SPEC_WIDTH && spec.height >= MIN_SPEC_HEIGHT);
    Some(SwOutput {
        name,
        x,
        y,
        width,
        height,
        scale,
        active,
        headless,
        actual,
    })
}

fn sway_outputs(path: &Path) -> std::result::Result<Vec<SwOutput>, String> {
    let reply = ipc_call(path, IPC_GET_OUTPUTS, b"")?;
    let values: Vec<Value> =
        serde_json::from_slice(&reply).map_err(|error| format!("Sway 输出列表无效：{error}"))?;
    let mut outputs: Vec<SwOutput> = values.iter().filter_map(parse_output).collect();
    outputs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(outputs)
}

fn tree_has_window(value: &Value) -> bool {
    let is_window = value.get("type").and_then(Value::as_str) == Some("con")
        && (value.get("pid").and_then(Value::as_u64).is_some_and(|pid| pid != 0)
            || value.get("app_id").and_then(Value::as_str).is_some_and(|id| !id.is_empty())
            || value.get("window").is_some_and(|window| !window.is_null()));
    if is_window {
        return true;
    }
    value
        .get("nodes")
        .and_then(Value::as_array)
        .is_some_and(|nodes| nodes.iter().any(tree_has_window))
        || value
            .get("floating_nodes")
            .and_then(Value::as_array)
            .is_some_and(|nodes| nodes.iter().any(tree_has_window))
}

fn sway_tree(path: &Path) -> std::result::Result<Value, String> {
    let reply = ipc_call(path, IPC_GET_TREE, b"")?;
    serde_json::from_slice(&reply).map_err(|error| format!("Sway 窗口树无效：{error}"))
}

/// Find the named Sway output node and report whether that output already
/// contains a window. `None` means the tree does not contain the output yet.
fn tree_output_has_window(value: &Value, output: &str) -> Option<bool> {
    if value.get("type").and_then(Value::as_str) == Some("output")
        && value.get("name").and_then(Value::as_str) == Some(output)
    {
        return Some(tree_has_window(value));
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(nodes) = value.get(key).and_then(Value::as_array) {
            for node in nodes {
                if let Some(result) = tree_output_has_window(node, output) {
                    return Some(result);
                }
            }
        }
    }
    None
}

fn sway_mode(spec: Spec) -> String {
    let mut hz = format!("{:.3}", spec.refresh_millihz as f64 / 1000.0);
    while hz.ends_with('0') {
        hz.pop();
    }
    if hz.ends_with('.') {
        hz.pop();
    }
    format!("{}x{}@{}Hz", spec.width, spec.height, hz)
}

fn choose_position(
    desired: Option<Position>,
    spec: Spec,
    outputs: &[SwOutput],
    skip: &str,
) -> Position {
    let visible: Vec<_> = outputs
        .iter()
        .filter(|output| output.active && output.name != skip)
        .collect();
    if let Some(position) = desired {
        let overlaps = visible.iter().any(|output| {
            let left = position.x as i64;
            let top = position.y as i64;
            let right = left + spec.width as i64;
            let bottom = top + spec.height as i64;
            let other_left = output.x as i64;
            let other_top = output.y as i64;
            let other_right = other_left + output.width as i64;
            let other_bottom = other_top + output.height as i64;
            left < other_right && right > other_left && top < other_bottom && bottom > other_top
        });
        if !overlaps {
            return position;
        }
    }
    let right = visible
        .iter()
        .map(|output| output.x as i64 + output.width as i64)
        .max()
        .unwrap_or(0);
    Position {
        x: right.clamp(0, i32::MAX as i64) as i32,
        y: 0,
    }
}

fn configure_output(
    ipc: &Path,
    name: &str,
    spec: Spec,
    position: Position,
) -> std::result::Result<SwOutput, ActivationFailure> {
    if spec.hdr {
        return Err(ActivationFailure {
            message: uu_i18n::text("Linux 虚拟显示器当前仅支持 SDR，请关闭 HDR。").into(),
            activated: false,
        });
    }
    let command = format!(
        "output {name} scale 1 mode {} position {} {}",
        sway_mode(spec),
        position.x,
        position.y
    );
    if let Err(error) = sway_command(ipc, &command) {
        return Err(ActivationFailure {
            message: format!("Sway 无法设置虚拟显示器 {name}：{error}"),
            activated: false,
        });
    }
    let deadline = Instant::now() + OUTPUT_SETTLE_TIMEOUT;
    let mut last = format!("虚拟显示器 {name} 未就绪");
    loop {
        match sway_outputs(ipc) {
            Ok(current) => {
                if let Some(output) = current
                    .iter()
                    .find(|output| output.name == name && output.active)
                {
                    if let Some(actual) = output.actual {
                        if actual.width == spec.width && actual.height == spec.height {
                            return Ok(output.clone());
                        }
                        last = format!(
                            "Sway 返回 {}×{}，与请求 {}×{} 不符",
                            actual.width, actual.height, spec.width, spec.height
                        );
                    } else {
                        last = format!("Sway 未报告 {name} 的当前模式");
                    }
                } else {
                    last = format!("Sway 未激活虚拟显示器 {name}");
                }
            }
            Err(error) => last = error,
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err(ActivationFailure {
        message: last,
        activated: true,
    })
}

fn hide_output(
    ipc: &Path,
    name: &str,
    outputs: &[SwOutput],
) -> std::result::Result<(), String> {
    if let Some(other) = outputs
        .iter()
        .find(|output| output.active && output.name != name)
    {
        let _ = sway_command(ipc, &format!("focus output {}", other.name));
    }
    let command = format!(
        "output {name} mode {HIDDEN_MODE} scale {HIDDEN_SCALE} position {HIDDEN_POSITION} {HIDDEN_POSITION}"
    );
    if let Err(error) = sway_command(ipc, &command) {
        // Older Sway builds occasionally reject subcommands combined in one
        // line. Reapply them separately only after the combined form fails.
        sway_command(ipc, &format!("output {name} mode {HIDDEN_MODE}"))?;
        sway_command(ipc, &format!("output {name} scale {HIDDEN_SCALE}"))?;
        sway_command(
            ipc,
            &format!("output {name} position {HIDDEN_POSITION} {HIDDEN_POSITION}"),
        )
        .map_err(|_| error)?;
    }
    let deadline = Instant::now() + OUTPUT_SETTLE_TIMEOUT;
    while Instant::now() < deadline {
        if sway_outputs(ipc)
            .ok()
            .and_then(|current| current.into_iter().find(|output| output.name == name))
            .is_none_or(|output| !output.active)
        {
            return Ok(());
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err(format!("Sway 无法隐藏虚拟显示器 {name}"))
}

fn launch_default_app(ipc: &Path, output: &str) {
    let has_window = match sway_tree(ipc) {
        Ok(tree) => tree_output_has_window(&tree, output).unwrap_or_else(|| tree_has_window(&tree)),
        Err(_) => return,
    };
    if has_window {
        return;
    }
    // The first output of an owned headless compositor otherwise has no
    // visible content at all. A Wayland-native terminal gives the remote
    // viewer an immediately usable and controllable desktop.
    let command = if find_in_path("foot").is_some() {
        Some("foot --app-id eclipse-headless")
    } else if find_in_path("xterm").is_some() {
        Some("xterm -title Eclipse")
    } else {
        None
    };
    let Some(command) = command else {
        return;
    };
    let _ = sway_command(ipc, &format!("focus output {output}"));
    let _ = sway_command(ipc, &format!("exec {command}"));
}

fn claim_root(state: &State) -> std::result::Result<PathBuf, Error> {
    let base = state
        .store
        .clone()
        .or_else(|| crate::Config::from_env().ok().map(|config| config.at("device-trust")))
        .unwrap_or_else(runtime_base);
    let directory = base.join("virtual-display-sway");
    ensure_private_dir(&directory).map_err(platform)?;
    Ok(directory)
}

fn claim_path(state: &State, key: &TargetKey) -> std::result::Result<PathBuf, Error> {
    Ok(claim_root(state)?.join(format!("{}.lock", key.slot_id())))
}

fn open_claim_file(path: &Path) -> std::result::Result<File, Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| platform(format!("无法打开虚拟显示器占用锁：{error}")))
}

fn claim_at(state: &State, key: &TargetKey) -> std::result::Result<Box<dyn Claim>, Error> {
    let path = claim_path(state, key)?;
    let file = open_claim_file(&path)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Box::new(FileClaim { _file: file })),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Err(Error::Claimed),
        Err(error) => Err(platform(format!("无法占用虚拟显示器：{error}"))),
    }
}

fn is_claimed_at(state: &State, key: &TargetKey) -> std::result::Result<bool, Error> {
    let path = claim_path(state, key)?;
    if !path.exists() {
        return Ok(false);
    }
    let file = open_claim_file(&path)?;
    match file.try_lock_exclusive() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(platform(format!("无法检查虚拟显示器占用状态：{error}"))),
    }
}

fn find_output<'a>(outputs: &'a [SwOutput], name: &str) -> Option<&'a SwOutput> {
    outputs.iter().find(|output| output.name == name)
}

fn target_for(output: &SwOutput) -> Target {
    output.target()
}

impl Linux {
    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| platform("Linux 虚拟显示器状态已损坏"))
    }

    fn allocate_locked(
        &self,
        state: &mut State,
        id: Uuid,
        display_name: &str,
        spec: Spec,
        desired: Option<Position>,
        existing: &[(TargetKey, Spec)],
        allow_fallback: bool,
    ) -> Result<Option<(Target, Box<dyn Claim>)>> {
        spec.validate()?;
        if spec.hdr {
            return Err(platform(uu_i18n::text(
                "Linux 虚拟显示器当前仅支持 SDR，请关闭 HDR。",
            )));
        }
        if let Err(error) = ensure_session_locked(state) {
            return match error {
                EnsureError::Unavailable(unavailable) if unavailable.fallback && allow_fallback => {
                    Ok(None)
                }
                EnsureError::Unavailable(unavailable) => Err(platform(unavailable.reason)),
                EnsureError::Failed(error) => Err(platform(format!(
                    "无法启动 Linux 无头 Sway 桌面：{error}"
                ))),
            };
        }
        let (ipc, mode) = {
            let session = state.session.as_ref().unwrap();
            (session.ipc.clone(), session.mode)
        };
        let mut outputs = sway_outputs(&ipc).map_err(platform)?;
        let existing_names: std::collections::BTreeSet<_> = existing
            .iter()
            .map(|(key, _)| key.monitor_path.as_str())
            .collect();

        let mut selected: Option<(SwOutput, Box<dyn Claim>)> = None;
        if let Some(known) = state.known.get(&id) {
            if let Some(output) = find_output(&outputs, &known.output) {
                if !existing_names.contains(output.name.as_str()) {
                    match claim_at(state, &output.key()) {
                        Ok(claim) => selected = Some((output.clone(), claim)),
                        Err(Error::Claimed) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        if selected.is_none() {
            for output in outputs.iter().filter(|output| output.headless && !output.active) {
                if existing_names.contains(output.name.as_str()) {
                    continue;
                }
                match claim_at(state, &output.key()) {
                    Ok(claim) => {
                        selected = Some((output.clone(), claim));
                        break;
                    }
                    Err(Error::Claimed) => continue,
                    Err(error) => return Err(error),
                }
            }
        }

        let mut created = false;
        if selected.is_none() {
            let before: std::collections::BTreeSet<_> =
                outputs.iter().map(|output| output.name.clone()).collect();
            sway_command(&ipc, "create_output")
                .map_err(|error| platform(format!("Sway 无法创建虚拟输出：{error}")))?;
            created = true;
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut created_output = None;
            while Instant::now() < deadline {
                outputs = sway_outputs(&ipc).map_err(platform)?;
                if let Some(output) = outputs
                    .iter()
                    .find(|output| output.headless && !before.contains(&output.name))
                {
                    created_output = Some(output.clone());
                    break;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            let output = created_output.ok_or_else(|| {
                platform("Sway 未在创建虚拟输出后报告新的 HEADLESS 显示器")
            })?;
            let claim = claim_at(state, &output.key())?;
            selected = Some((output, claim));
        }

        let (mut output, claim) = selected.expect("virtual display output selected");
        let position = choose_position(desired, spec, &outputs, &output.name);
        match configure_output(&ipc, &output.name, spec, position) {
            Ok(configured) => {
                output = configured;
            }
            Err(failure) => {
                if created {
                    let _ = hide_output(&ipc, &output.name, &outputs);
                }
                return Err(platform(failure.message));
            }
        }
        let target = target_for(&output);
        state.known.insert(
            id,
            KnownDisplay {
                output: output.name.clone(),
                name: display_name.to_owned(),
                spec,
                position: Some(position),
            },
        );
        if mode == SessionMode::Owned {
            launch_default_app(&ipc, &output.name);
        }
        Ok(Some((target, claim)))
    }
}

fn restore_replaced_output(ipc: &Path, replaced: &ReplacedPhysical) -> std::result::Result<(), String> {
    let command = format!(
        "output {} enable mode {} scale {} position {} {}",
        replaced.output_name, replaced.mode, replaced.scale, replaced.position.x, replaced.position.y
    );
    if sway_command(ipc, &command).is_err() {
        sway_command(
            ipc,
            &format!(
                "output {} enable position {} {}",
                replaced.output_name, replaced.position.x, replaced.position.y
            ),
        )?;
    }
    let deadline = Instant::now() + OUTPUT_SETTLE_TIMEOUT;
    while Instant::now() < deadline {
        if sway_outputs(ipc)
            .ok()
            .and_then(|current| current.into_iter().find(|o| o.name == replaced.output_name))
            .is_some_and(|o| o.active)
        {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    for (neighbor, pos) in &replaced.shifted_neighbors {
        let _ = sway_command(ipc, &format!("output {neighbor} position {} {}", pos.x, pos.y));
    }
    Ok(())
}

impl Backend for Linux {
    fn on_demand(&self) -> bool {
        true
    }

    fn supports_replace(&self) -> bool {
        true
    }

    fn allocate_replacing(
        &self,
        id: LeaseId,
        display_name: &str,
        spec: Spec,
        target_source: &str,
        existing: &[(TargetKey, Spec)],
    ) -> Result<ReplacedAllocation> {
        spec.validate()?;
        if spec.hdr {
            return Err(platform(uu_i18n::text(
                "Linux 虚拟显示器当前仅支持 SDR，请关闭 HDR。",
            )));
        }
        let mut state = self.lock()?;
        if let Err(error) = ensure_session_locked(&mut state) {
            return match error {
                EnsureError::Unavailable(unavailable) => Err(platform(unavailable.reason)),
                EnsureError::Failed(error) => {
                    Err(platform(format!("无法启动 Linux 无头 Sway 桌面：{error}")))
                }
            };
        }
        let ipc = state.session.as_ref().unwrap().ipc.clone();
        let mut outputs = sway_outputs(&ipc).map_err(platform)?;
        let phys = outputs
            .iter()
            .find(|o| o.name == target_source && o.active)
            .cloned()
            .ok_or_else(|| platform(uu_i18n::text("未找到要替换的活动物理显示器")))?;
        if phys.headless {
            return Err(platform(uu_i18n::text("当前画面已是虚拟显示器，无需再次替换")));
        }

        let other_outputs: Vec<SwOutput> = outputs
            .iter()
            .filter(|o| o.active && o.name != phys.name)
            .cloned()
            .collect();
        let other_rects: Vec<(Position, u32, u32)> = other_outputs
            .iter()
            .map(|o| (Position { x: o.x, y: o.y }, o.width, o.height))
            .collect();
        let plan = super::placement::plan_replacement(
            (Position { x: phys.x, y: phys.y }, phys.width, phys.height),
            spec,
            &other_rects,
        )?;
        let shifted_neighbors: Vec<(String, Position)> = plan
            .neighbor_shifts
            .iter()
            .map(|(idx, _)| {
                let o = &other_outputs[*idx];
                (o.name.clone(), Position { x: o.x, y: o.y })
            })
            .collect();

        let existing_names: std::collections::BTreeSet<_> = existing
            .iter()
            .map(|(key, _)| key.monitor_path.as_str())
            .collect();
        let mut selected: Option<(SwOutput, Box<dyn Claim>)> = None;
        for output in outputs.iter().filter(|output| output.headless && !output.active) {
            if existing_names.contains(output.name.as_str()) {
                continue;
            }
            match claim_at(&state, &output.key()) {
                Ok(claim) => {
                    selected = Some((output.clone(), claim));
                    break;
                }
                Err(Error::Claimed) => continue,
                Err(error) => return Err(error),
            }
        }
        let mut created = false;
        if selected.is_none() {
            let before: std::collections::BTreeSet<_> =
                outputs.iter().map(|output| output.name.clone()).collect();
            sway_command(&ipc, "create_output")
                .map_err(|error| platform(format!("Sway 无法创建虚拟输出：{error}")))?;
            created = true;
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut created_output = None;
            while Instant::now() < deadline {
                outputs = sway_outputs(&ipc).map_err(platform)?;
                if let Some(output) = outputs
                    .iter()
                    .find(|output| output.headless && !before.contains(&output.name))
                {
                    created_output = Some(output.clone());
                    break;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            let output = created_output.ok_or_else(|| {
                platform("Sway 未在创建虚拟输出后报告新的 HEADLESS 显示器")
            })?;
            let claim = claim_at(&state, &output.key())?;
            selected = Some((output, claim));
        }

        let (mut output, claim) = selected.expect("replacement output selected");
        match configure_output(&ipc, &output.name, spec, plan.virtual_pos) {
            Ok(configured) => output = configured,
            Err(failure) => {
                if created {
                    let _ = hide_output(&ipc, &output.name, &outputs);
                }
                return Err(platform(failure.message));
            }
        }
        for (idx, new_pos) in &plan.neighbor_shifts {
            let neighbor = &other_outputs[*idx].name;
            let _ = sway_command(&ipc, &format!("output {neighbor} position {} {}", new_pos.x, new_pos.y));
        }
        if let Err(error) = sway_command(&ipc, &format!("output {} disable", phys.name)) {
            for (neighbor, orig_pos) in &shifted_neighbors {
                let _ = sway_command(&ipc, &format!("output {neighbor} position {} {}", orig_pos.x, orig_pos.y));
            }
            let _ = hide_output(&ipc, &output.name, &outputs);
            return Err(platform(format!("Sway 无法暂时关闭物理显示器 {}：{error}", phys.name)));
        }
        let phys_mode = phys
            .actual
            .map(sway_mode)
            .unwrap_or_else(|| format!("{}x{}@60Hz", phys.width, phys.height));
        state.replaced.insert(
            output.name.clone(),
            ReplacedPhysical {
                output_name: phys.name.clone(),
                mode: phys_mode,
                scale: phys.scale,
                position: Position { x: phys.x, y: phys.y },
                shifted_neighbors,
            },
        );
        state.known.insert(
            id.0,
            KnownDisplay {
                output: output.name.clone(),
                name: display_name.to_owned(),
                spec,
                position: Some(plan.virtual_pos),
            },
        );
        Ok(ReplacedAllocation {
            target: target_for(&output),
            claim,
            replaced_label: phys.name.clone(),
            replaced_source: phys.name,
        })
    }

    fn deactivate_restoring(&self, key: &TargetKey) -> Result<Option<String>> {
        let restored = {
            let mut state = self.lock()?;
            let replaced = state.replaced.remove(&key.monitor_path);
            if let (Some(replaced), Some(session)) = (replaced, state.session.as_ref()) {
                let ipc = session.ipc.clone();
                if let Err(error) = restore_replaced_output(&ipc, &replaced) {
                    state.replaced.insert(key.monitor_path.clone(), replaced);
                    return Err(platform(format!("无法恢复物理显示器：{error}")));
                }
                Some(replaced.output_name)
            } else {
                None
            }
        };
        self.deactivate(key)?;
        Ok(restored)
    }

    fn configure_store(
        &self,
        directory: &Path,
        _saved: &[TargetKey],
        _retained: &[LeaseId],
    ) -> Result<()> {
        self.lock()?.store = Some(directory.to_path_buf());
        Ok(())
    }

    fn prepare_on_demand(&self, _package: Option<&[(String, Vec<u8>)]>) -> Result<()> {
        let mut state = self.lock()?;
        ensure_session_locked(&mut state).map_err(|error| match error {
            EnsureError::Unavailable(unavailable) => platform(unavailable.reason),
            EnsureError::Failed(error) => platform(format!("无法启动 Linux 无头 Sway 桌面：{error}")),
        })
    }

    fn adopt_existing(&self, id: LeaseId) -> Result<Option<(Target, Box<dyn Claim>)>> {
        let mut state = self.lock()?;
        let Some(known) = state.known.get(&id.0).cloned() else {
            return Ok(None);
        };
        if ensure_session_locked(&mut state).is_err() {
            return Ok(None);
        }
        let ipc = state.session.as_ref().unwrap().ipc.clone();
        let outputs = sway_outputs(&ipc).map_err(platform)?;
        let Some(output) = find_output(&outputs, &known.output).filter(|output| output.active)
        else {
            return Ok(None);
        };
        let claim = match claim_at(&state, &output.key()) {
            Ok(claim) => claim,
            Err(Error::Claimed) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut target = target_for(output);
        target.name = known.name;
        Ok(Some((target, claim)))
    }

    fn adopt_saved(
        &self,
        id: LeaseId,
        key: &TargetKey,
        requested: Spec,
        desired: Option<Position>,
    ) -> Result<Option<(Target, Box<dyn Claim>)>> {
        if !key.monitor_path.starts_with(HEADLESS_PREFIX) {
            return Ok(None);
        }
        requested.validate()?;
        if requested.hdr {
            return Err(platform(uu_i18n::text(
                "Linux 虚拟显示器当前仅支持 SDR，请关闭 HDR。",
            )));
        }
        let mut state = self.lock()?;
        if ensure_session_locked(&mut state).is_err() {
            return Ok(None);
        }
        let ipc = state.session.as_ref().unwrap().ipc.clone();
        let outputs = sway_outputs(&ipc).map_err(platform)?;
        let Some(output) = find_output(&outputs, &key.monitor_path) else {
            return Ok(None);
        };
        let claim = match claim_at(&state, &output.key()) {
            Ok(claim) => claim,
            Err(Error::Claimed) => return Err(Error::Claimed),
            Err(error) => return Err(error),
        };
        let (target, position) = if output.active {
            (
                target_for(output),
                Some(Position {
                    x: output.x,
                    y: output.y,
                }),
            )
        } else {
            // A hidden HEADLESS output remains in the Sway layout on 1.7.
            // Re-enable that exact output instead of allocating a duplicate.
            let position = choose_position(desired, requested, &outputs, &output.name);
            let configured = configure_output(&ipc, &output.name, requested, position)
                .map_err(|failure| platform(failure.message))?;
            (target_for(&configured), Some(position))
        };
        let actual = target.actual.unwrap_or(requested);
        state.known.insert(
            id.0,
            KnownDisplay {
                output: target.source.clone(),
                name: target.name.clone(),
                spec: actual,
                position,
            },
        );
        Ok(Some((target, claim)))
    }

    fn allocate(&self, id: LeaseId) -> Result<Option<(Target, Box<dyn Claim>)>> {
        self.allocate_configured(id, "Virtual Display", Spec::default(), None, &[])
    }

    fn allocate_configured(
        &self,
        id: LeaseId,
        name: &str,
        spec: Spec,
        position: Option<Position>,
        existing: &[(TargetKey, Spec)],
    ) -> Result<Option<(Target, Box<dyn Claim>)>> {
        let mut state = self.lock()?;
        self.allocate_locked(&mut state, id.0, name, spec, position, existing, false)
    }

    fn allocate_headless(
        &self,
        id: LeaseId,
        name: &str,
        spec: Spec,
    ) -> Result<Option<(Target, Box<dyn Claim>)>> {
        let mut state = self.lock()?;
        self.allocate_locked(&mut state, id.0, name, spec, None, &[], true)
    }

    fn allocation_configures_mode(&self) -> bool {
        true
    }

    fn check_missing_target(&self, _id: LeaseId, key: &TargetKey) -> Result<()> {
        let state = self.lock()?;
        let Some(session) = state.session.as_ref() else {
            return Ok(());
        };
        let outputs = sway_outputs(&session.ipc).map_err(platform)?;
        if find_output(&outputs, &key.monitor_path).is_some() {
            Err(Error::UnknownSlot)
        } else {
            Ok(())
        }
    }

    fn position(&self, key: &TargetKey) -> Result<Option<Position>> {
        let state = self.lock()?;
        let Some(session) = state.session.as_ref() else {
            return Ok(None);
        };
        let Ok(outputs) = sway_outputs(&session.ipc) else {
            return Ok(None);
        };
        Ok(find_output(&outputs, &key.monitor_path)
            .filter(|output| output.active)
            .map(|output| Position {
                x: output.x,
                y: output.y,
            }))
    }

    fn rename(&self, _key: &TargetKey, _name: &str) -> Result<()> {
        // Sway output names are compositor identities; the user-visible name
        // lives in the saved display policy owned by Manager.
        Ok(())
    }

    fn claim(&self, key: &TargetKey) -> Result<Box<dyn Claim>> {
        let state = self.lock()?;
        claim_at(&state, key)
    }

    fn is_claimed(&self, key: &TargetKey) -> Result<bool> {
        let state = self.lock()?;
        is_claimed_at(&state, key)
    }

    fn provision(&self) -> Result<()> {
        Ok(())
    }

    fn inventory(&self) -> Result<Inventory> {
        let mut state = self.lock()?;
        if let Err(error) = ensure_session_locked(&mut state) {
            let message = match error {
                EnsureError::Unavailable(unavailable) => unavailable.reason,
                EnsureError::Failed(error) => {
                    format!("无法启动 Linux 无头 Sway 桌面：{error}")
                }
            };
            return Ok(Inventory {
                supported: false,
                driver_present: false,
                targets: Vec::new(),
                explanation: Some(message),
            });
        }
        let session = state.session.as_ref().unwrap();
        let outputs = sway_outputs(&session.ipc).map_err(platform)?;
        let targets: Vec<_> = outputs
            .iter()
            .filter(|output| output.headless)
            .map(target_for)
            .collect();
        let explanation = if session.mode == SessionMode::Owned {
            uu_i18n::text(
                "Eclipse 已启动无头 Sway 桌面。启用虚拟显示器会创建可采集输出，并优先打开 foot 终端；禁用会保留配置并隐藏输出。最多保存 16 条配置。",
            )
            .into()
        } else if session.version < (1, 8) {
            uu_i18n::text(
                "当前使用 Sway 1.7 会话；禁用虚拟显示器会将其移出桌面与采集目录，但受 Sway 1.7 限制仍由合成器保留 1×1 隐藏槽位。最多保存 16 条配置。",
            )
            .into()
        } else {
            uu_i18n::text(
                "当前使用正在运行的 Sway 会话；启用会创建 HEADLESS 输出，禁用会将其从合成器移除。最多保存 16 条配置。",
            )
            .into()
        };
        Ok(Inventory {
            supported: true,
            driver_present: true,
            targets,
            explanation: Some(explanation),
        })
    }

    fn activate(
        &self,
        key: &TargetKey,
        spec: Spec,
    ) -> std::result::Result<Target, ActivationFailure> {
        let state = self.lock().map_err(|error| ActivationFailure {
            message: error.to_string(),
            activated: false,
        })?;
        let Some(session) = state.session.as_ref() else {
            return Err(ActivationFailure {
                message: "Linux 无头 Sway 会话尚未启动".into(),
                activated: false,
            });
        };
        let outputs = sway_outputs(&session.ipc).map_err(|error| ActivationFailure {
            message: error,
            activated: false,
        })?;
        let output = find_output(&outputs, &key.monitor_path).ok_or_else(|| ActivationFailure {
            message: format!("虚拟显示器 {} 不存在", key.monitor_path),
            activated: false,
        })?;
        let position = if output.active {
            Position {
                x: output.x,
                y: output.y,
            }
        } else {
            choose_position(None, spec, &outputs, &output.name)
        };
        let configured = configure_output(&session.ipc, &output.name, spec, position)?;
        Ok(target_for(&configured))
    }

    fn reconfigure(
        &self,
        key: &TargetKey,
        spec: Spec,
    ) -> std::result::Result<Target, ActivationFailure> {
        let mut state = self.lock().map_err(|error| ActivationFailure {
            message: error.to_string(),
            activated: false,
        })?;
        let Some(session) = state.session.as_ref() else {
            return Err(ActivationFailure {
                message: "Linux 无头 Sway 会话尚未启动".into(),
                activated: false,
            });
        };
        let ipc = session.ipc.clone();
        let outputs = sway_outputs(&ipc).map_err(|error| ActivationFailure {
            message: error,
            activated: false,
        })?;
        let output = find_output(&outputs, &key.monitor_path).ok_or_else(|| ActivationFailure {
            message: format!("虚拟显示器 {} 不存在", key.monitor_path),
            activated: false,
        })?;
        let position = if output.active {
            Position {
                x: output.x,
                y: output.y,
            }
        } else {
            choose_position(None, spec, &outputs, &output.name)
        };
        let configured = configure_output(&ipc, &output.name, spec, position)?;
        if let Some(known) = state
            .known
            .values_mut()
            .find(|known| known.output == configured.name)
        {
            known.spec = spec;
            known.position = Some(position);
        }
        Ok(target_for(&configured))
    }

    fn deactivate(&self, key: &TargetKey) -> Result<()> {
        let mut state = self.lock()?;
        let Some(session) = state.session.as_ref() else {
            return Ok(());
        };
        let ipc = session.ipc.clone();
        let version = session.version;
        let outputs = match sway_outputs(&ipc) {
            Ok(outputs) => outputs,
            Err(error) => {
                if sway_version(&ipc).is_err() {
                    let old = state.session.take();
                    if let Some(old) = old {
                        if old.override_active {
                            uu_capture::set_wayland_socket(None);
                        }
                    }
                    return Ok(());
                }
                return Err(platform(error));
            }
        };
        let Some(output) = find_output(&outputs, &key.monitor_path) else {
            state.known.retain(|_, known| known.output != key.monitor_path);
            return Ok(());
        };
        if version >= (1, 8)
            && sway_command(&ipc, &format!("output {} unplug", key.monitor_path)).is_ok()
        {
            let deadline = Instant::now() + OUTPUT_SETTLE_TIMEOUT;
            while Instant::now() < deadline {
                if sway_outputs(&ipc)
                    .ok()
                    .is_some_and(|current| find_output(&current, &key.monitor_path).is_none())
                {
                    state.known.retain(|_, known| known.output != key.monitor_path);
                    return Ok(());
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        if version < (1, 8) && !output.active {
            state.known.retain(|_, known| known.output != key.monitor_path);
            return Ok(());
        }
        hide_output(&ipc, &key.monitor_path, &outputs).map_err(platform)?;
        state.known.retain(|_, known| known.output != key.monitor_path);
        Ok(())
    }

    fn prepare(&self, _key: &TargetKey) -> Result<()> {
        Ok(())
    }

    fn shutdown(&self) {
        let (session, replaced) = match self.state.lock() {
            Ok(mut state) => {
                state.known.clear();
                let replaced = std::mem::take(&mut state.replaced);
                (state.session.take(), replaced)
            }
            Err(poisoned) => {
                let mut state = poisoned.into_inner();
                state.known.clear();
                let replaced = std::mem::take(&mut state.replaced);
                (state.session.take(), replaced)
            }
        };
        if let Some(session) = session {
            for item in replaced.values() {
                let _ = restore_replaced_output(&session.ipc, item);
            }
            if session.override_active {
                uu_capture::set_wayland_socket(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_output(
        name: &str,
        active: bool,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        mode: Option<(u32, u32, u32)>,
    ) -> Value {
        let mut value = serde_json::json!({
            "name": name,
            "active": active,
            "rect": {"x": x, "y": y, "width": width, "height": height},
            "scale": 1.0,
        });
        if let Some((width, height, refresh)) = mode {
            value["current_mode"] =
                serde_json::json!({"width": width, "height": height, "refresh": refresh});
        }
        value
    }

    #[test]
    fn parses_sway_active_and_scale_hidden_outputs() {
        let active = parse_output(&json_output(
            "HEADLESS-1",
            true,
            0,
            0,
            1600,
            900,
            Some((1600, 900, 75_000)),
        ))
        .unwrap();
        assert!(active.headless && active.active);
        assert_eq!(
            active.actual,
            Some(Spec {
                width: 1600,
                height: 900,
                refresh_millihz: 75_000,
                hdr: false
            })
        );

        let mut slot = json_output(
            "HEADLESS-1",
            true,
            HIDDEN_POSITION,
            HIDDEN_POSITION,
            1 / HIDDEN_SCALE as i32,
            1 / HIDDEN_SCALE as i32,
            Some((1, 1, 60_000)),
        );
        slot["scale"] = HIDDEN_SCALE.into();
        let hidden = parse_output(&slot).unwrap();
        assert!(hidden.headless && !hidden.active);
        assert_eq!(hidden.actual, None);

        let physical = parse_output(&json_output(
            "DP-1",
            true,
            0,
            0,
            1920,
            1080,
            Some((1920, 1080, 60_000)),
        ))
        .unwrap();
        assert!(!physical.headless);
    }

    #[test]
    fn identifies_windows_per_output() {
        let tree = serde_json::json!({
            "type": "root",
            "nodes": [
                {
                    "type": "output",
                    "name": "HEADLESS-1",
                    "nodes": [{
                        "type": "workspace",
                        "nodes": [{"type": "con", "pid": 7, "app_id": "foot"}]
                    }]
                },
                {"type": "output", "name": "HEADLESS-2", "nodes": []}
            ]
        });
        assert_eq!(tree_output_has_window(&tree, "HEADLESS-1"), Some(true));
        assert_eq!(tree_output_has_window(&tree, "HEADLESS-2"), Some(false));
        assert_eq!(tree_output_has_window(&tree, "HEADLESS-3"), None);
    }

    #[test]
    fn recognises_windows_and_ignores_empty_layout_nodes() {
        let mut child = serde_json::json!({
            "type": "con",
            "app_id": "eclipse-headless",
            "pid": 42,
        });
        let tree = serde_json::json!({
            "type": "root",
            "nodes": [{"type": "output", "nodes": [child]}],
        });
        assert!(tree_has_window(&tree));
        child["pid"] = serde_json::json!(0);
        child["app_id"] = serde_json::json!("");
        let empty = serde_json::json!({
            "type": "root",
            "nodes": [{"type": "output", "nodes": [child]}],
        });
        assert!(!tree_has_window(&empty));
    }

    #[test]
    fn position_prefers_recorded_free_layout_and_extends_right() {
        let outputs = vec![
            SwOutput {
                name: "HEADLESS-1".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                active: true,
                headless: true,
                actual: Some(Spec::default()),
            },
            SwOutput {
                name: "HEADLESS-2".into(),
                x: 1920,
                y: 0,
                width: 1280,
                height: 720,
                scale: 1.0,
                active: true,
                headless: true,
                actual: Some(Spec {
                    width: 1280,
                    height: 720,
                    ..Spec::default()
                }),
            },
        ];
        let spec = Spec {
            width: 1280,
            height: 720,
            ..Spec::default()
        };
        assert_eq!(
            choose_position(Some(Position { x: 3200, y: 0 }), spec, &outputs, "HEADLESS-3"),
            Position { x: 3200, y: 0 }
        );
        assert_eq!(
            choose_position(Some(Position { x: 100, y: 100 }), spec, &outputs, "HEADLESS-3"),
            Position { x: 3200, y: 0 }
        );
        assert_eq!(
            choose_position(None, spec, &outputs, "HEADLESS-2"),
            Position { x: 1920, y: 0 }
        );
    }

    #[test]
    fn sway_mode_preserves_fractional_refresh_rates() {
        assert_eq!(
            sway_mode(Spec {
                width: 1920,
                height: 1080,
                refresh_millihz: 59_940,
                hdr: false
            }),
            "1920x1080@59.94Hz"
        );
        assert_eq!(
            sway_mode(Spec {
                width: 3840,
                height: 2160,
                refresh_millihz: 165_000,
                hdr: false
            }),
            "3840x2160@165Hz"
        );
    }

    struct EnvRestore {
        values: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }
    impl EnvRestore {
        fn capture(keys: &[&'static str]) -> Self {
            Self {
                values: keys
                    .iter()
                    .map(|key| (*key, std::env::var_os(key)))
                    .collect(),
            }
        }
    }
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, value) in &self.values {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    #[ignore = "requires sway and a machine with no active Sway or physical X11 display"]
    fn attaches_to_existing_sway_and_creates_named_output() {
        let _env = EnvRestore::capture(&[
            "SWAYSOCK",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "DISPLAY",
        ]);
        assert!(find_in_path("sway").is_some(), "sway must be installed");
        let runtime = tempfile::Builder::new()
            .prefix("eclipse-sway-attach-")
            .tempdir_in(runtime_base())
            .expect("temporary runtime directory");
        let config = runtime.path().join("sway.conf");
        fs::write(&config, "xwayland disable\nseat seat0 fallback true\n").unwrap();
        let log = runtime.path().join("sway.log");
        let stdout = OpenOptions::new().create(true).append(true).open(&log).unwrap();
        let stderr = stdout.try_clone().unwrap();
        let mut child = Command::new(find_in_path("sway").unwrap())
            .arg("-c")
            .arg(&config)
            .arg("--unsupported-gpu")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("SWAYSOCK")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "sway")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_HEADLESS_OUTPUTS", "0")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_NO_HARDWARE_CURSORS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("spawn existing Sway");
        let deadline = Instant::now() + SWAY_START_TIMEOUT;
        let mut ipc = None;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("Sway exited early ({status}): {}", read_log_tail(&log));
            }
            ipc = scan_sway_ipc(runtime.path(), current_uid()).into_iter().next();
            if ipc.is_some() && find_wayland_socket(runtime.path()).is_some() {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        let ipc = ipc.expect("existing Sway IPC socket");
        std::env::set_var("SWAYSOCK", &ipc);
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("WAYLAND_SOCKET");
        std::env::remove_var("DISPLAY");
        let store = runtime.path().join("store");
        let backend = Linux::default();
        backend.configure_store(&store, &[], &[]).unwrap();
        backend.prepare_on_demand(None).unwrap();
        let state = backend.lock().unwrap();
        let session = state.session.as_ref().expect("attached session");
        assert_eq!(session.mode, SessionMode::Attached);
        assert_eq!(session.ipc, ipc);
        assert!(session.override_active);
        drop(state);
        let id = LeaseId(Uuid::new_v4());
        let spec = Spec {
            width: 1280,
            height: 720,
            ..Spec::default()
        };
        let (target, claim) = backend
            .allocate_headless(id, "Attached Headless", spec)
            .unwrap()
            .expect("headless output in existing Sway");
        assert_eq!(target.source, "HEADLESS-1");
        assert_eq!(target.actual.unwrap().width, 1280);
        {
            let capture = uu_capture::open_with_options(
                &uu_capture::CaptureSource::Monitor(target.source.clone()),
                uu_capture::OpenOptions::default(),
            )
            .expect("capture attached Sway output");
            assert_eq!(capture.resolution(), (1280, 720));
        }
        backend.deactivate(&target.key).unwrap();
        drop(claim);
        backend.shutdown();
        assert_eq!(uu_capture::wayland_socket(), None);
        let _ = sway_command(&ipc, "exit");
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < kill_deadline && child.try_wait().ok().flatten().is_none() {
            std::thread::sleep(POLL_INTERVAL);
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn test_manager(backend: Linux) -> Arc<Manager> {
        Arc::new(Manager {
            backend: Box::new(backend),
            entries: Mutex::new(BTreeMap::new()),
            sessions: Mutex::new(BTreeMap::new()),
            viewers: Mutex::default(),
            manual_closing: std::sync::atomic::AtomicBool::new(false),
            preparation: crate::virtual_display::preparation::Coordinator::default(),
            preparation_owner: std::sync::atomic::AtomicBool::new(false),
            editing_mode: std::sync::atomic::AtomicBool::new(false),
            hosts: Mutex::default(),
            policy: Mutex::default(),
            limit: std::sync::atomic::AtomicU16::new(
                crate::virtual_display::DEFAULT_DISPLAY_LIMIT,
            ),
        })
    }

    #[test]
    #[ignore = "requires sway with its own test runtime"]
    fn owned_sway_lives_until_the_session_ends_not_the_request_thread() {
        let sway = find_in_path("sway").expect("sway must be installed");
        let session = std::thread::spawn(move || start_owned_sway(&sway))
            .join()
            .unwrap()
            .unwrap();
        let ipc = session.ipc.clone();
        let directory = ipc.parent().unwrap().to_owned();
        // PR_SET_PDEATHSIG follows the creator thread. Allow time for Sway
        // to process a mistaken signal, then require a live IPC response.
        for _ in 0..10 {
            std::thread::sleep(POLL_INTERVAL);
            sway_version(&ipc).expect("the requesting thread has exited, the session is still live");
        }
        drop(session);
        assert!(!directory.exists(), "the owner must reap Sway and remove its sockets");
    }

    #[test]
    #[ignore = "requires sway, foot and a machine with no active Sway or physical X11 display"]
    fn manager_creates_streams_persists_and_restores_linux_display() {
        let _env = EnvRestore::capture(&[
            "SWAYSOCK",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "DISPLAY",
        ]);
        std::env::remove_var("SWAYSOCK");
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("WAYLAND_SOCKET");
        std::env::remove_var("DISPLAY");
        assert!(find_in_path("sway").is_some(), "sway must be installed");
        let runtime = tempfile::Builder::new()
            .prefix("eclipse-sway-manager-")
            .tempdir_in(runtime_base())
            .unwrap();
        let store = runtime.path().join("device-trust");
        fs::create_dir_all(&store).unwrap();
        let spec = Spec {
            width: 1280,
            height: 720,
            refresh_millihz: 60_000,
            hdr: false,
        };
        let manager = test_manager(Linux::default());
        manager.configure_saved_displays(&store).unwrap();
        let added = manager.add_display().unwrap();
        let configured = manager
            .configure_display(added.id, "Eclipse Desktop".into(), spec)
            .unwrap();
        let enabled = manager.set_enabled(configured.id, true).unwrap();
        assert_eq!(enabled.source, "HEADLESS-1");
        assert!(enabled.active);
        assert_eq!(enabled.actual.unwrap().width, 1280);
        let monitors = crate::native::monitors().unwrap();
        assert!(
            monitors
                .iter()
                .any(|monitor| monitor.name == "HEADLESS-1" && monitor.width == 1280),
            "managed Sway output must appear in native monitor catalog: {monitors:?}"
        );
        let host = crate::native_displays::Host::default();
        let source = host.prepare_initial_source("HEADLESS-1").unwrap();
        assert_eq!(source, uu_capture::CaptureSource::Monitor("HEADLESS-1".into()));
        {
            let mut capture = uu_capture::open_with_options(
                &source,
                uu_capture::OpenOptions {
                    allow_input: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(capture.resolution(), (1280, 720));
            let frame = capture.next_frame().unwrap();
            assert_eq!(frame.width, 1280);
            let mut input = capture.input_injector().expect("wlroots virtual input");
            input
                .inject(uu_input::InputEvent::MouseMoveAbsolute { x: 200, y: 120 })
                .unwrap();
            input
                .inject(uu_input::InputEvent::MouseButton {
                    button: uu_input::MouseButton::Left,
                    pressed: true,
                })
                .unwrap();
            input
                .inject(uu_input::InputEvent::MouseButton {
                    button: uu_input::MouseButton::Left,
                    pressed: false,
                })
                .unwrap();
            let a = uu_input::KeyCode::from_w3c_code("KeyA").expect("KeyA mapping");
            input
                .inject(uu_input::InputEvent::Key {
                    key: a,
                    pressed: true,
                })
                .unwrap();
            input
                .inject(uu_input::InputEvent::Key {
                    key: a,
                    pressed: false,
                })
                .unwrap();
            // Reuse the same shm screencopy buffer for a later frame. Sway
            // 1.7/wlroots 0.15 does not emit wl_buffer.release for screencopy.
            std::thread::sleep(Duration::from_millis(40));
            let frame = capture.next_frame().unwrap();
            assert_eq!((frame.width, frame.height), (1280, 720));
        }
        // Simulate the host exiting: the owned compositor stops, while the
        // enabled persistent definition remains in the private policy file.
        manager.shutdown_manual().unwrap();
        assert_eq!(uu_capture::wayland_socket(), None);
        let saved_before = fs::read_to_string(store.join("virtual-displays.json")).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&saved_before).unwrap();
        assert_eq!(saved["displays"][0]["enabled"], true);
        assert_eq!(saved["displays"][0]["spec"]["width"], 1280);

        // A fresh process restores the same logical display and its layout.
        let restored = test_manager(Linux::default());
        restored.configure_saved_displays(&store).unwrap();
        assert!(restored.saved_restore_pending());
        restored.restore_saved_displays().unwrap();
        let displays = restored.list().unwrap();
        let display = displays
            .iter()
            .find(|display| display.id == enabled.id)
            .expect("restored persistent display");
        assert_eq!(display.name, "Eclipse Desktop");
        assert_eq!(display.source, "HEADLESS-1");
        assert!(display.active);
        assert_eq!(display.actual.unwrap().width, 1280);
        restored.shutdown_manual().unwrap();
        assert_eq!(uu_capture::wayland_socket(), None);
    }

    #[test]
    #[ignore = "requires sway and a machine with no active Sway or physical X11 display"]
    fn owned_sway_creates_configures_hides_and_reuses_outputs() {
        assert!(
            discover_existing_sway().is_none(),
            "run with WAYLAND_DISPLAY/SWAYSOCK unset so Eclipse owns the compositor"
        );
        assert!(
            non_headless_reason().is_none(),
            "run with DISPLAY unset or no physical X11 outputs"
        );
        assert!(find_in_path("sway").is_some(), "sway must be installed");
        let backend = Linux::default();
        backend.prepare_on_demand(None).unwrap();
        let (ipc, wayland, version) = {
            let state = backend.lock().unwrap();
            let session = state.session.as_ref().expect("owned session");
            assert_eq!(session.mode, SessionMode::Owned);
            (session.ipc.clone(), session.wayland.clone().expect("Wayland socket"), session.version)
        };
        assert_eq!(uu_capture::wayland_socket(), Some(wayland));
        assert!(uu_capture::wayland::available());
        let id = LeaseId(Uuid::new_v4());
        let (target, claim) = backend
            .allocate_headless(id, "Eclipse Headless", Spec::default())
            .unwrap()
            .expect("headless output");
        assert_eq!(target.source, "HEADLESS-1");
        assert!(target.active);
        let outputs = sway_outputs(&ipc).unwrap();
        assert!(find_output(&outputs, "HEADLESS-1").is_some_and(|output| output.active));
        let check_terminal = version < (1, 8) && find_in_path("foot").is_some();
        if check_terminal {
            // Actually map a window before hiding the output. Empty outputs
            // cannot expose client failures during a scale transition.
            let until = Instant::now() + Duration::from_secs(5);
            while tree_output_has_window(&sway_tree(&ipc).unwrap(), "HEADLESS-1") != Some(true) {
                assert!(Instant::now() < until, "the initial terminal did not map");
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        {
            let capture = uu_capture::open_with_options(
                &uu_capture::CaptureSource::Monitor("HEADLESS-1".into()),
                uu_capture::OpenOptions {
                    allow_input: true,
                    ..Default::default()
                },
            )
            .expect("capture from the owned headless Sway output");
            assert_eq!(capture.resolution(), (1920, 1080));
            let mut input = capture.input_injector().expect("wlroots virtual input");
            input
                .inject(uu_input::InputEvent::MouseMoveAbsolute { x: 320, y: 180 })
                .expect("virtual pointer event");
        }
        backend.deactivate(&target.key).unwrap();
        let outputs = sway_outputs(&ipc).unwrap();
        if version >= (1, 8) {
            assert!(find_output(&outputs, "HEADLESS-1").is_none());
        } else {
            assert!(find_output(&outputs, "HEADLESS-1").is_some_and(|output| !output.active));
            let raw: Vec<Value> =
                serde_json::from_slice(&ipc_call(&ipc, IPC_GET_OUTPUTS, b"").unwrap()).unwrap();
            let hidden = raw.iter().find(|item| item["name"] == "HEADLESS-1").unwrap();
            assert_eq!(hidden["scale"].as_f64(), Some(2.0));
            assert_eq!(hidden["rect"]["width"], 0);
            assert_eq!(hidden["rect"]["height"], 0);
            assert!(!uu_capture::wayland::monitors().unwrap().iter().any(|o| o.name == "HEADLESS-1"));
        }
        drop(claim);
        let next = LeaseId(Uuid::new_v4());
        let reopened = backend
            .allocate_headless(
                next,
                "Eclipse Headless",
                Spec {
                    width: 1280,
                    height: 720,
                    ..Spec::default()
                },
            )
            .unwrap()
            .expect("reused output");
        assert!(reopened.0.source.starts_with(HEADLESS_PREFIX));
        if version < (1, 8) {
            assert_eq!(reopened.0.source, "HEADLESS-1");
            if check_terminal {
                for _ in 0..10 {
                    std::thread::sleep(POLL_INTERVAL);
                    assert_eq!(
                        tree_output_has_window(&sway_tree(&ipc).unwrap(), "HEADLESS-1"),
                        Some(true),
                        "terminal vanished after restoring the output"
                    );
                }
            }
        }
        assert_eq!(reopened.0.actual.unwrap().width, 1280);
        if version < (1, 8) {
            // Reclaim the exact hidden slot after losing in-memory knowledge,
            // as a restarted host would. Hidden Sway 1.7 outputs must be
            // re-enabled in place rather than duplicated.
            drop(reopened.1);
            backend.deactivate(&reopened.0.key).unwrap();
            backend.lock().unwrap().known.clear();
            let reclaimed = backend
                .adopt_saved(
                    next,
                    &reopened.0.key,
                    Spec {
                        width: 1280,
                        height: 720,
                        ..Spec::default()
                    },
                    Some(Position { x: 0, y: 0 }),
                )
                .unwrap()
                .expect("inactive saved output re-enabled");
            assert_eq!(reclaimed.0.source, reopened.0.source);
            assert!(reclaimed.0.active);
            assert_eq!(reclaimed.0.actual.unwrap().width, 1280);
            backend.deactivate(&reclaimed.0.key).unwrap();
            drop(reclaimed.1);
        } else {
            backend.deactivate(&reopened.0.key).unwrap();
            drop(reopened.1);
        }
        backend.shutdown();
        assert_eq!(uu_capture::wayland_socket(), None);
    }
}

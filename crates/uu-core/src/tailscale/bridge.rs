//! The launcher, stream workspace and foreground host may share a profile.
//! A separate service profile owns its own node. Only an authenticated local
//! connection can talk to a node, and all commands have bounded deadlines.
use super::{Operation, Snapshot};
use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    net::Ipv4Addr,
    path::Path,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    time::timeout,
};
use zeroize::Zeroizing;

pub(super) const MAX_RESPONSE: u64 = 4 * 1024 * 1024;

fn default_hostname(device_name: &str, fallback_seed: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in device_name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if matches!(ch, '-' | '_' | ' ' | '.') && !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    let suffix = if !slug.is_empty() {
        if let Some(stripped) = slug.strip_prefix("eclipse-") {
            if !stripped.is_empty() {
                stripped.to_owned()
            } else {
                slug
            }
        } else if slug == "eclipse" {
            let trimmed: String = fallback_seed
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(6)
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if trimmed.is_empty() {
                "node".into()
            } else {
                trimmed
            }
        } else {
            slug
        }
    } else if !device_name.trim().is_empty() {
        let digest = ring::digest::digest(&ring::digest::SHA256, device_name.trim().as_bytes());
        hex::encode(&digest.as_ref()[..3])
    } else {
        let trimmed: String = fallback_seed
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(8)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if trimmed.is_empty() {
            "node".into()
        } else {
            trimmed
        }
    };
    let mut full = format!("eclipse-{suffix}");
    if full.len() > 63 {
        full.truncate(63);
        while full.ends_with('-') {
            full.pop();
        }
    }
    full
}

fn is_legacy_random_hostname(name: &str) -> bool {
    name.len() == 16
        && name.starts_with("eclipse-")
        && name[8..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod hostname_tests {
    use super::*;

    #[test]
    fn default_hostname_formats_device_name_as_eclipse_slug() {
        assert_eq!(
            default_hostname("DESKTOP-ABC123", "deadbeef"),
            "eclipse-desktop-abc123"
        );
        assert_eq!(
            default_hostname("My_Work PC.01", "deadbeef"),
            "eclipse-my-work-pc-01"
        );
        assert_eq!(
            default_hostname("Eclipse-Studio", "deadbeef"),
            "eclipse-studio"
        );
        let cn = default_hostname("办公室电脑", "deadbeef");
        assert!(cn.starts_with("eclipse-") && cn.len() == 14);
        assert_eq!(cn, default_hostname("办公室电脑", "12345678"));
        let long = default_hostname(&"a".repeat(80), "deadbeef");
        assert!(long.len() <= 63 && !long.ends_with('-'));
    }

    #[test]
    fn detects_legacy_random_hostname_without_touching_custom_names() {
        assert!(is_legacy_random_hostname("eclipse-3a7f90c1"));
        assert!(!is_legacy_random_hostname("eclipse-work-pc"));
        assert!(!is_legacy_random_hostname("eclipse-desktop-abc123"));
        assert!(!is_legacy_random_hostname("custom-node"));
    }
}

pub(super) fn command() -> Result<Command> {
    let path = std::env::current_exe()?.with_file_name(if cfg!(windows) {
        "eclipse-tailnet.exe"
    } else {
        "eclipse-tailnet"
    });
    let meta =
        fs::symlink_metadata(&path).context("缺少内置 Tailscale 组件，请完整安装 Eclipse")?;
    ensure!(
        meta.is_file() && !meta.is_symlink(),
        "无效的 Tailscale 组件"
    );
    let mut cmd = Command::new(path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("TS_") || name.starts_with("TSNET_") {
            cmd.env_remove(key);
        }
    }
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    Ok(cmd)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientEndpoint {
    pub port: u16,
    pub key: Zeroizing<String>,
}

impl std::fmt::Debug for ClientEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientEndpoint")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    port: u16,
    key: Zeroizing<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_key: Option<Zeroizing<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StartupPorts {
    Split { port: u16, client_port: u16 },
    Single(u16),
}

#[derive(Clone)]
pub(crate) struct Bridge {
    port: u16,
    key: Arc<hmac::Key>,
}

impl Bridge {
    fn from_parts(port: u16, key_hex: &str) -> Result<Self> {
        ensure!(port != 0 && key_hex.len() == 64, "无效的 Tailscale 本地端点");
        let key = Zeroizing::new(hex::decode(key_hex.as_bytes())?);
        Ok(Self {
            port,
            key: Arc::new(hmac::Key::new(hmac::HMAC_SHA256, &key)),
        })
    }
    fn from_endpoint(endpoint: &Endpoint) -> Result<Self> {
        Self::from_parts(endpoint.port, endpoint.key.as_str())
    }
    #[cfg(windows)]
    pub(crate) fn from_client_endpoint(endpoint: &ClientEndpoint) -> Result<Self> {
        Self::from_parts(endpoint.port, endpoint.key.as_str())
    }
    pub(crate) async fn open(data: &Path) -> Result<Self> {
        Ok(Self::open_inner(data, false).await?.0)
    }
    pub(crate) async fn open_client_endpoint(data: &Path) -> Result<ClientEndpoint> {
        Self::open_inner(data, true)
            .await?
            .1
            .context("内置 Tailscale 缺少客户端共享端点")
    }
    async fn open_inner(data: &Path, require_client: bool) -> Result<(Self, Option<ClientEndpoint>)> {
        let dir = data.join("tailscale");
        crate::private_file::private_directory(&dir)?;
        let dir = dir.canonicalize()?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("startup.lock"))?;
        let until = Instant::now() + Duration::from_secs(10);
        while let Err(e) = FileExt::try_lock_exclusive(&lock) {
            if e.raw_os_error() != fs2::lock_contended_error().raw_os_error() {
                return Err(e.into());
            }
            ensure!(Instant::now() < until, "Tailscale 正在启动，请稍后重试");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let path = dir.join("endpoint.json");
        if path.try_exists()? {
            let endpoint: Endpoint =
                serde_json::from_slice(&crate::device_trust::read_private(&path)?)?;
            let old = Self::from_endpoint(&endpoint)?;
            let client = endpoint
                .client_port
                .zip(endpoint.client_key)
                .filter(|(port, key)| *port != 0 && key.len() == 64)
                .map(|(port, key)| ClientEndpoint { port, key });
            if let Ok(Ok((_, reply))) = timeout(
                Duration::from_secs(2),
                old.call::<Value>(json!({"op":"ping"})),
            )
            .await
            {
                if reply["ready"] == true {
                    if !require_client || client.is_some() {
                        return Ok((old, client));
                    }
                    bail!("内置 Tailscale 组件版本过旧，请重启后台服务");
                }
            }
        }
        for name in ["node", "node.lock"] {
            let item = dir.join(name);
            if let Ok(meta) = fs::symlink_metadata(item) {
                ensure!(
                    !meta.is_symlink() && meta.is_dir() == (name == "node"),
                    "Tailscale 配置位置无效"
                );
            }
        }
        let key = Zeroizing::new(hex::encode(nonce()?));
        let client_key = Zeroizing::new(hex::encode(nonce()?));
        let seed = uuid::Uuid::new_v4().simple().to_string();
        let desired = default_hostname(&crate::config::local_device_name(), &seed);
        // Stable across restarts, using `eclipse-<device>` by default.
        let label = dir.join("hostname");
        if !label.try_exists()? {
            crate::private_file::write_atomic(&label, desired.as_bytes())?;
        } else if let Ok(existing_bytes) = crate::device_trust::read_private(&label) {
            if let Ok(existing) = std::str::from_utf8(&existing_bytes) {
                if is_legacy_random_hostname(existing) && desired != existing {
                    let _ = crate::private_file::write_atomic(&label, desired.as_bytes());
                }
            }
        }
        let name = crate::device_trust::read_private(&label)?;
        let name = std::str::from_utf8(&name)?;
        ensure!(
            name.len() <= 63
                && !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "无效的 Tailscale 节点名称"
        );
        let mut child = command()?.stdin(Stdio::piped()).spawn()?;
        let mut stdin = child.stdin.take().context("missing component input")?;
        let config = Zeroizing::new(serde_json::to_vec(&json!({
            "directory": dir,
            "hostname": name,
            "key": key.as_str(),
            "client_key": client_key.as_str()
        }))?);
        stdin.write_all(&config).await?;
        drop(stdin);
        let mut stdout = child.stdout.take().context("missing component output")?;
        let mut line = Vec::new();
        let read = timeout(Duration::from_secs(10), async {
            loop {
                let b = stdout.read_u8().await?;
                if b == b'\n' {
                    break;
                }
                ensure!(line.len() < 256, "无效的 Tailscale 本地端口");
                line.push(b);
            }
            Ok::<_, anyhow::Error>(serde_json::from_slice::<StartupPorts>(&line)?)
        })
        .await;
        let (port, client_port) = match read {
            Ok(Ok(StartupPorts::Split { port, client_port })) if port != 0 && client_port != 0 => {
                (port, Some(client_port))
            }
            Ok(Ok(StartupPorts::Single(port))) if port != 0 => (port, None),
            _ => {
                let _ = child.kill().await;
                bail!("内置 Tailscale 启动失败，请检查配置目录和组件版本")
            }
        };
        // The node is shared across processes. Closing the launcher must not
        // close a live stream. The helper exits after its last lease is idle.
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let client = client_port.map(|port| ClientEndpoint {
            port,
            key: client_key.clone(),
        });
        let endpoint = Endpoint {
            port,
            key,
            client_port,
            client_key: client_port.map(|_| client_key),
        };
        let bridge = Self::from_endpoint(&endpoint)?;
        crate::private_file::write_atomic(&path, &Zeroizing::new(serde_json::to_vec(&endpoint)?))?;
        Ok((bridge, client))
    }

    pub(super) async fn query(&self, op: Operation) -> Result<Snapshot> {
        let (_, view) = self.call(json!({"op":op})).await?;
        Ok(view)
    }

    pub(super) async fn call<T: DeserializeOwned>(&self, request: Value) -> Result<(TcpStream, T)> {
        timeout(Duration::from_secs(10), async {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).await?;
            stream.set_nodelay(true)?;
            let client = nonce()?;
            stream.write_all(&client).await?;
            let mut reply = [0; 64];
            stream.read_exact(&mut reply).await?;
            let (server, tag) = reply.split_at(32);
            hmac::verify(&self.key, &transcript(1, &client, server, &[]), tag)
                .map_err(|_| anyhow::anyhow!("本地 Tailscale 组件身份不匹配"))?;
            let bytes = serde_json::to_vec(&request)?;
            ensure!(bytes.len() <= 4096, "Tailscale command too large");
            let proof = hmac::sign(&self.key, &transcript(2, &client, server, &bytes));
            stream.write_all(proof.as_ref()).await?;
            stream.write_u32(bytes.len() as u32).await?;
            stream.write_all(&bytes).await?;
            let response = read(&mut stream).await?;
            Ok((stream, response))
        })
        .await
        .context("内置 Tailscale 组件无响应")?
    }
}

fn nonce() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("local random source unavailable"))?;
    Ok(bytes)
}
fn transcript(side: u8, client: &[u8; 32], server: &[u8], data: &[u8]) -> Vec<u8> {
    [
        b"eclipse-tailnet-v1".as_slice(),
        &[side],
        client,
        server,
        data,
    ]
    .concat()
}

pub(super) async fn read<T: DeserializeOwned>(stream: &mut TcpStream) -> Result<T> {
    let len = stream.read_u32().await?;
    ensure!(
        len != 0 && u64::from(len) <= MAX_RESPONSE,
        "Tailscale 响应大小无效"
    );
    let mut data = vec![0; len as usize];
    stream.read_exact(&mut data).await?;
    let value: Value = serde_json::from_slice(&data)?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        bail!(
            "{}",
            match error {
                "unknown_node" => "设备不在当前 Tailscale 网络中",
                "offline" => "内置 Tailscale 尚未登录或连接",
                "listen" => "Tailscale 服务端口无法监听",
                "ports" => "Tailscale 媒体端口已被占用",
                "connect" => "无法连接 Tailscale 设备，请检查共享状态、端口和网络访问规则",
                _ => "Tailscale 连接请求失败",
            }
        );
    }
    Ok(serde_json::from_value(value)?)
}

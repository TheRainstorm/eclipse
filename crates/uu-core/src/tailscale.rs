//! Tailscale supplies network reachability. Eclipse still verifies the WSS
//! certificate, the paired device key and the host's normal session grants.
mod bridge;
mod transport;

pub use bridge::ClientEndpoint;
pub(crate) use bridge::Bridge;
pub(crate) use transport::{Authority, Listener};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    time::Duration,
};
use tokio::{io::AsyncReadExt, time::timeout};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    System,
    #[default]
    Embedded,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Status,
    Login,
    Logout,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub dns: String,
    pub ips: Vec<IpAddr>,
    pub online: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub state: String,
    #[serde(rename = "self")]
    pub node: Peer,
    pub peers: Vec<Peer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

// Status can cross the owner IPC boundary. Never print the login link,
// hostnames, peer IDs or the device list in logs.
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tailscale")
            .field("state", &self.state)
            .field("peers", &self.peers.len())
            .finish()
    }
}

impl Snapshot {
    pub fn running(&self) -> bool {
        self.state == "Running" && !self.node.ips.is_empty()
    }

    pub fn starting(&self) -> bool {
        matches!(self.state.as_str(), "NoState" | "Starting")
            || (self.state == "Running" && self.node.ips.is_empty())
    }

    fn signed_out() -> Self {
        Self {
            state: "NeedsLogin".into(),
            node: Peer {
                id: String::new(),
                name: String::new(),
                dns: String::new(),
                ips: Vec::new(),
                online: false,
            },
            peers: Vec::new(),
            url: None,
        }
    }

    /// Only official browser login links are opened by Eclipse. System
    /// installations with a custom control server can use their own client.
    pub fn login_url(&self) -> Option<&str> {
        let raw = self.url.as_deref()?;
        let url = url::Url::parse(raw).ok()?;
        (url.scheme() == "https"
            && url.host_str() == Some("login.tailscale.com")
            && url.port().is_none()
            && url.password().is_none()
            && url.username().is_empty()
            && raw.len() <= 4096
            && !raw.chars().any(char::is_control))
        .then_some(raw)
    }

    fn sanitize(&mut self, operation: Operation) {
        if operation != Operation::Login || self.running() || self.login_url().is_none() {
            self.url = None;
        }
        for node in std::iter::once(&mut self.node).chain(self.peers.iter_mut()) {
            node.name = node
                .name
                .chars()
                .filter(|c| !c.is_control())
                .take(128)
                .collect();
            node.dns = node
                .dns
                .chars()
                .filter(|c| !c.is_control())
                .take(253)
                .collect();
            node.ips.retain(|ip| tailnet_ip(*ip));
        }
        self.peers
            .retain(|p| !p.id.is_empty() && p.id != self.node.id && !p.ips.is_empty());
        self.peers
            .sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
    }

    fn resolve(&self, address: SocketAddr, id: Option<&str>) -> Result<SocketAddr> {
        ensure!(self.running(), "Tailscale 尚未连接，请先登录");
        ensure!(
            address.port() != 0 && tailnet_ip(address.ip()),
            "无效的 Tailscale 地址"
        );
        let mut matches = self
            .peers
            .iter()
            .filter(|node| id.map_or_else(|| node.ips.contains(&address.ip()), |id| node.id == id));
        let node = matches.next().context("设备不在当前 Tailscale 网络中")?;
        ensure!(matches.next().is_none(), "Tailscale 设备标识重复");
        // A saved stable ID may receive a new address. Never use its old
        // address for another node, even if that node is currently online.
        let ip = node
            .ips
            .iter()
            .copied()
            .find(|ip| *ip == address.ip())
            .or_else(|| {
                node.ips
                    .iter()
                    .copied()
                    .find(|ip| ip.is_ipv4() == address.is_ipv4())
            })
            .context("设备没有可用的 Tailscale 地址")?;
        Ok(SocketAddr::new(ip, address.port()))
    }
}

pub fn tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            u32::from(ip) >> 22 == u32::from(std::net::Ipv4Addr::new(100, 64, 0, 0)) >> 22
        }
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

pub fn embedded_initialized(data_dir: &Path) -> bool {
    let dir = data_dir.join("tailscale");
    dir.join("hostname").is_file()
        || dir.join("node").is_dir()
        || dir.join("endpoint.json").is_file()
}

pub async fn open_client_endpoint(data_dir: &Path) -> Result<ClientEndpoint> {
    Bridge::open_client_endpoint(data_dir).await
}

#[cfg(windows)]
fn same_state_dir(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| {
        crate::service_profile::directory_key(p)
            .ok()
            .unwrap_or_else(|| p.to_string_lossy().to_lowercase())
    };
    key(a) == key(b)
}

#[cfg(windows)]
async fn open_service_bridge(state_dir: &Path, allow_start: bool) -> Option<Result<Option<Bridge>>> {
    let current = crate::Config::from_env().ok()?;
    if !same_state_dir(&current.state_dir, state_dir) {
        return None;
    }
    use crate::service_admin::{windows::request_owner, Request, Response};
    match request_owner(Request::TailscaleBridge { allow_start }).await {
        Ok(Response::TailscaleBridge { endpoint }) => Some(
            endpoint
                .as_ref()
                .map(Bridge::from_client_endpoint)
                .transpose(),
        ),
        _ => None,
    }
}

pub(crate) async fn open_embedded(data_dir: &Path, allow_start: bool) -> Result<Option<Bridge>> {
    #[cfg(windows)]
    if let Some(result) = open_service_bridge(data_dir, allow_start).await {
        return result;
    }
    if !allow_start && !embedded_initialized(data_dir) {
        return Ok(None);
    }
    Ok(Some(Bridge::open(data_dir).await?))
}

pub async fn query_local(data_dir: &Path, mode: Mode, operation: Operation) -> Result<Snapshot> {
    query_inner(data_dir, mode, operation, false).await
}

pub async fn query(data_dir: &Path, mode: Mode, operation: Operation) -> Result<Snapshot> {
    query_inner(data_dir, mode, operation, true).await
}

async fn query_inner(
    data_dir: &Path,
    mode: Mode,
    operation: Operation,
    allow_service_bridge: bool,
) -> Result<Snapshot> {
    let mut view = match mode {
        Mode::Embedded => {
            let bridge = if allow_service_bridge {
                open_embedded(data_dir, operation == Operation::Login).await?
            } else if operation != Operation::Login && !embedded_initialized(data_dir) {
                None
            } else {
                Some(Bridge::open(data_dir).await?)
            };
            let Some(bridge) = bridge else {
                return Ok(Snapshot::signed_out());
            };
            bridge.query(operation).await?
        }
        Mode::System => {
            let arg = match operation {
                Operation::Status => "system-status",
                Operation::Login => "system-login",
                Operation::Logout => bail!("请使用系统 Tailscale 客户端退出登录"),
            };
            let mut child = bridge::command()?.arg(arg).kill_on_drop(true).spawn()?;
            let mut stdout = child
                .stdout
                .take()
                .context("missing status output")?
                .take(bridge::MAX_RESPONSE + 1);
            let mut bytes = Vec::new();
            timeout(Duration::from_secs(10), async {
                stdout.read_to_end(&mut bytes).await?;
                ensure!(
                    bytes.len() as u64 <= bridge::MAX_RESPONSE,
                    "Tailscale 设备列表过大"
                );
                ensure!(
                    child.wait().await?.success(),
                    "系统 Tailscale 不可用，请确认已安装并启动，或选择内置登录"
                );
                Ok::<_, anyhow::Error>(())
            })
            .await
            .context("系统 Tailscale 无响应")??;
            serde_json::from_slice(&bytes)?
        }
    };
    view.sanitize(operation);
    Ok(view)
}

#[cfg(test)]
mod tests;

/// A separately enabled entrance. An offline node must not prevent the host
/// from accepting paired users on other entrances or delay service shutdown.
pub(crate) async fn listen(
    state: std::path::PathBuf,
    config: crate::native_lan::Config,
    access: std::sync::Arc<crate::shared_host::Access>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    events: tokio::sync::mpsc::UnboundedSender<crate::native_lan::Event>,
    ports: crate::stream_ports::UdpRange,
    status: tokio::sync::watch::Sender<crate::device_internet::EndpointStatus>,
) {
    use crate::{device_internet::EndpointStatus, native_lan::Server};
    while !*stop.borrow() {
        let bind = async {
            let node = Bridge::open(&state).await?;
            Server::bind_tailnet(
                config.clone(),
                stop.clone(),
                events.clone(),
                access.clone(),
                node,
                ports,
            )
            .await
        };
        let mut cancel = stop.clone();
        let result = tokio::select! {
            _=cancel.changed()=>break,
            result=bind=>result,
        };
        let error = match result {
            Ok((server, _)) => {
                status.send_replace(EndpointStatus::Ready);
                match server.run().await {
                    Ok(()) => break,
                    Err(error) => error,
                }
            }
            Err(error) => error,
        };
        status.send_replace(EndpointStatus::Error(error.to_string()));
        tokio::select! {
            _=stop.changed()=>break,
            _=tokio::time::sleep(Duration::from_secs(5))=>{}
        }
    }
    status.send_replace(EndpointStatus::Stopped);
}

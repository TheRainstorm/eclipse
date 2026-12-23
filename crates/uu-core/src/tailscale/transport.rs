//! Network addresses come from the system adapter or the authenticated tsnet
//! connection. Local IPC endpoints must never appear as ICE candidates.
use super::{bridge, tailnet_ip, Bridge, Mode, Operation};
use crate::{direct_ice::IpRoute, stream_ports::UdpRange};
use anyhow::{ensure, Context, Result};
use bytes::{Buf, BufMut, BytesMut};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpSocket, TcpStream,
    },
    sync::{mpsc, Mutex},
};
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};

#[derive(Deserialize)]
pub(crate) struct Addresses {
    pub local: SocketAddr,
    pub peer: SocketAddr,
}

impl Addresses {
    fn valid(&self) -> bool {
        tailnet_ip(self.local.ip())
            && tailnet_ip(self.peer.ip())
            && self.local.is_ipv4() == self.peer.is_ipv4()
            && self.local.port() != 0
            && self.peer.port() != 0
    }
}

pub(crate) struct Authority {
    pub target: SocketAddr,
    local: IpAddr,
    pub bridge: Option<Bridge>,
}

impl Authority {
    pub async fn resolve(
        data: &Path,
        mode: Mode,
        address: SocketAddr,
        id: Option<&str>,
    ) -> Result<Self> {
        let bridge = if mode == Mode::Embedded {
            let Some(node) = super::open_embedded(data, false).await? else {
                anyhow::bail!("内置 Tailscale 尚未就绪，请登录或在管理台批准此节点");
            };
            Some(node)
        } else {
            None
        };
        let view = match &bridge {
            Some(node) => node.online().await?,
            None => super::query(data, mode, Operation::Status).await?,
        };
        let target = view.resolve(address, id)?;
        let local = view
            .node
            .ips
            .iter()
            .copied()
            .find(|ip| ip.is_ipv4() == target.is_ipv4())
            .context("Tailscale 地址族不匹配")?;
        ensure!(local != target.ip(), "不能连接自己的 Tailscale 节点");
        Ok(Self {
            target,
            local,
            bridge,
        })
    }

    pub async fn connect(&self) -> Result<(TcpStream, Addresses)> {
        let (stream, addresses) = if let Some(node) = &self.bridge {
            node.call::<Addresses>(json!({"op":"dial","target":self.target}))
                .await?
        } else {
            let socket = if self.local.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            socket
                .bind(SocketAddr::new(self.local, 0))
                .context("无法绑定系统 Tailscale 地址")?;
            let stream = socket.connect(self.target).await?;
            let addresses = Addresses {
                peer: stream.peer_addr()?,
                local: stream.local_addr()?,
            };
            (stream, addresses)
        };
        ensure!(
            addresses.valid()
                && addresses.peer == self.target
                && addresses.local.ip() == self.local,
            "Tailscale 连接地址已改变"
        );
        Ok((stream, addresses))
    }
}

pub(crate) struct Listener {
    pub local: SocketAddr,
    incoming: mpsc::Receiver<(TcpStream, Addresses)>,
    task: tokio::task::JoinHandle<()>,
}
impl Listener {
    pub async fn bind(bridge: Bridge, port: u16) -> Result<Self> {
        let status = bridge.online().await?;
        let ip = status
            .node
            .ips
            .first()
            .copied()
            .context("内置节点尚无 Tailscale 地址")?;
        let (mut lease, ready) = bridge
            .call::<serde_json::Value>(json!({"op":"listen","port":port}))
            .await?;
        ensure!(ready["ready"] == true, "Tailscale 监听尚未就绪");
        let (out, incoming) = mpsc::channel(8);
        let agent = bridge.clone();
        // Framed reads belong to one task. Cancelling a select in Server::run
        // must not discard half an incoming connection notification.
        let task = tokio::spawn(async move {
            #[derive(Deserialize)]
            struct Incoming {
                id: String,
            }
            while let Ok(ticket) = bridge::read::<Incoming>(&mut lease).await {
                if ticket.id.len() != 32 {
                    break;
                }
                if let Ok((stream, addresses)) = agent
                    .call::<Addresses>(json!({"op":"take","id":ticket.id}))
                    .await
                {
                    if addresses.valid()
                        && addresses.local.port() == port
                        && status.node.ips.contains(&addresses.local.ip())
                    {
                        if out.send((stream, addresses)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Self {
            local: SocketAddr::new(ip, port),
            incoming,
            task,
        })
    }
    pub async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr, SocketAddr)> {
        let (stream, addresses) = self.incoming.recv().await.ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "Tailscale listener closed")
        })?;
        Ok((stream, addresses.local, addresses.peer))
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort()
    }
}

impl Bridge {
    async fn online(&self) -> Result<super::Snapshot> {
        let start = Instant::now();
        loop {
            let mut view = self.query(Operation::Status).await?;
            view.sanitize(Operation::Status);
            if view.running() {
                return Ok(view);
            }
            if start.elapsed() >= Duration::from_secs(15)
                || matches!(
                    view.state.as_str(),
                    "NeedsLogin" | "NeedsMachineAuth" | "Stopped"
                )
            {
                anyhow::bail!("内置 Tailscale 尚未就绪，请登录或在管理台批准此节点");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    pub(crate) async fn udp(&self, route: IpRoute, range: UdpRange) -> Result<Datagrams> {
        #[derive(Deserialize)]
        struct Bound {
            local: SocketAddr,
        }
        range.validate()?;
        let (stream, bound) = self
            .call::<Bound>(json!({"op":"udp","local":route.local,"peer":route.peer,
            "first":range.first,"last":range.last}))
            .await?;
        ensure!(
            bound.local.ip() == route.local
                && (range.first..=range.last).contains(&bound.local.port()),
            "内置 Tailscale 绑定了错误的媒体端口"
        );
        let sock = socket2::SockRef::from(&stream);
        let _ = sock.set_recv_buffer_size(1 << 20);
        let _ = sock.set_send_buffer_size(1 << 20);
        let (read, write) = stream.into_split();
        let codec = || {
            LengthDelimitedCodec::builder()
                .length_field_length(2)
                .max_frame_length(65509)
                .new_codec()
        };
        Ok(Datagrams {
            local: bound.local,
            peer: route.peer,
            read: Mutex::new(FramedRead::new(read, codec())),
            write: Mutex::new(FramedWrite::new(write, codec())),
        })
    }
}

// One local, authenticated stream per bound UDP socket. Only a port varies
// across datagrams. ICE cannot cause this adapter to dial an unrelated IP.
pub(crate) struct Datagrams {
    local: SocketAddr,
    peer: IpAddr,
    read: Mutex<FramedRead<OwnedReadHalf, LengthDelimitedCodec>>,
    write: Mutex<FramedWrite<OwnedWriteHalf, LengthDelimitedCodec>>,
}
use webrtc::util::Result as NetResult;

#[async_trait::async_trait]
impl webrtc::util::conn::Conn for Datagrams {
    async fn connect(&self, _: SocketAddr) -> NetResult<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
    async fn send(&self, _: &[u8]) -> NetResult<usize> {
        Err(io::Error::from(io::ErrorKind::NotConnected).into())
    }
    async fn recv(&self, buf: &mut [u8]) -> NetResult<usize> {
        Ok(self.recv_from(buf).await?.0)
    }
    async fn recv_from(&self, buf: &mut [u8]) -> NetResult<(usize, SocketAddr)> {
        let mut read = self.read.lock().await;
        loop {
            let mut packet = read
                .next()
                .await
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))??;
            if packet.len() < 3 || packet.len() - 2 > buf.len() {
                continue;
            }
            let port = packet.get_u16();
            if port == 0 {
                continue;
            }
            buf[..packet.len()].copy_from_slice(&packet);
            return Ok((packet.len(), SocketAddr::new(self.peer, port)));
        }
    }
    async fn send_to(&self, buf: &[u8], dest: SocketAddr) -> NetResult<usize> {
        if dest.ip() != self.peer || dest.port() == 0 || buf.is_empty() || buf.len() > 65507 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let mut packet = BytesMut::with_capacity(buf.len() + 2);
        packet.put_u16(dest.port());
        packet.extend_from_slice(buf);
        self.write.lock().await.send(packet.freeze()).await?;
        Ok(buf.len())
    }
    fn local_addr(&self) -> NetResult<SocketAddr> {
        Ok(self.local)
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> NetResult<()> {
        SinkExt::<bytes::Bytes>::close(&mut *self.write.lock().await).await?;
        Ok(())
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

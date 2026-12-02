use super::*;
use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{
    tungstenite::{protocol::WebSocketConfig, Message},
    WebSocketStream,
};
pub(super) const PATH: &str = "/v1/signal";
pub(super) const LIMIT: usize = 384 * 1024;
pub(super) fn limits() -> WebSocketConfig {
    WebSocketConfig {
        max_frame_size: Some(LIMIT),
        max_message_size: Some(LIMIT),
        ..Default::default()
    }
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum First {
    Info {
        version: u8,
    },
    Join {
        version: u8,
        device: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pair_only: bool,
    },
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Welcome {
    Info {
        version: u8,
        server: ServerInfo,
        device: crate::device_trust::PublicDevice,
        pairing_open: bool,
    },
    Session {
        session: String,
        stun: Vec<String>,
        turn: Vec<serde_json::Value>,
    },
    Error {
        code: String,
    },
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Frame {
    Signal {
        session: String,
        body: serde_json::Value,
    },
    Leave {
        session: String,
    },
    Ended {
        session: String,
    },
}

pub(super) async fn send<S: AsyncRead + AsyncWrite + Unpin, T: Serialize>(
    ws: &mut WebSocketStream<S>,
    v: &T,
) -> Result<()> {
    let txt = serde_json::to_string(v)?;
    ensure!(txt.len() <= LIMIT, "IP signaling message too large");
    timeout(IO_WAIT, ws.send(Message::Text(txt.into()))).await??;
    Ok(())
}
pub(super) async fn receive<S: AsyncRead + AsyncWrite + Unpin, T: DeserializeOwned>(
    ws: &mut WebSocketStream<S>,
    max: usize,
) -> Result<T> {
    loop {
        match ws.next().await.context("IP WebSocket closed")?? {
            Message::Text(txt) if txt.len() <= max => {
                return serde_json::from_str(&txt).context("invalid IP WSS message")
            }
            Message::Ping(_) => ws.flush().await?,
            Message::Pong(_) => {}
            _ => anyhow::bail!("IP WebSocket closed or unexpected frame"),
        }
    }
}
pub(super) fn connection<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
    ws: WebSocketStream<S>,
    session: String,
    route: crate::direct_ice::IpRoute,
    udp_range: crate::stream_ports::UdpRange,
    host: bool,
) -> crate::internet::Connection {
    crate::internet::Connection {
        transport: Box::new(Signal {
            ws,
            session: session.clone(),
            host,
        }),
        session,
        ice: crate::direct_ice::InternetIce::for_ip(route).with_udp_range(udp_range),
    }
}
struct Signal<S> {
    ws: WebSocketStream<S>,
    session: String,
    host: bool,
}
#[async_trait::async_trait]
impl<S: AsyncRead + AsyncWrite + Send + Unpin> crate::internet::Transport for Signal<S> {
    async fn send(&mut self, body: serde_json::Value) -> Result<()> {
        send(
            &mut self.ws,
            &Frame::Signal {
                session: self.session.clone(),
                body,
            },
        )
        .await
    }
    async fn receive(&mut self) -> Result<serde_json::Value> {
        let mut last = Instant::now();
        let mut ping = tokio::time::interval(Duration::from_secs(12));
        ping.tick().await;
        loop {
            tokio::select! {
                frame=self.ws.next()=>match frame.context("IP signaling closed")??{
                    Message::Text(text)=>{
                        ensure!(text.len()<=LIMIT,"IP signaling message too large");
                        match serde_json::from_str(&text)? {
                            Frame::Signal{session,body} if session==self.session=>return Ok(body),
                            Frame::Leave{session}|Frame::Ended{session} if session==self.session=>anyhow::bail!("IP signaling ended"),
                            _=>anyhow::bail!("invalid IP signaling session"),
                        }
                    }
                    Message::Ping(_)=>{timeout(IO_WAIT,self.ws.flush()).await??;last=Instant::now();}
                    Message::Pong(_)=>last=Instant::now(),
                    _=>anyhow::bail!("IP signaling closed"),
                },
                _=ping.tick()=>{ensure!(last.elapsed()<Duration::from_secs(36),"IP signaling heartbeat timeout");timeout(IO_WAIT,self.ws.send(Message::Ping(Vec::new()))).await??;}
            }
        }
    }
    async fn close(&mut self) {
        let session = self.session.clone();
        let _ = send(
            &mut self.ws,
            &if self.host {
                Frame::Ended { session }
            } else {
                Frame::Leave { session }
            },
        )
        .await;
        let _ = timeout(IO_WAIT, self.ws.close(None)).await;
    }
}

use super::*;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::IpAddr;
use tokio::{net::TcpStream, sync::oneshot};
use tokio_rustls::server::TlsStream;
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

type Socket = WebSocketStream<TlsStream<TcpStream>>;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Auth {
    v: u8,
    #[serde(rename = "type")]
    kind: String,
    code: Zeroizing<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserOffer {
    v: u8,
    #[serde(rename = "type")]
    kind: String,
    sdp: Description,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Description {
    #[serde(rename = "type")]
    kind: String,
    sdp: String,
}

async fn read(ws: &mut Socket, max: usize) -> Result<String> {
    loop {
        match ws.next().await.context("WebSocket closed")?? {
            Message::Text(s) if s.len() <= max => return Ok(s.to_string()),
            Message::Ping(_) => ws.flush().await?,
            Message::Pong(_) => {}
            _ => anyhow::bail!("unexpected preview frame"),
        }
    }
}
async fn send(ws: &mut Socket, value: Value) -> Result<()> {
    timeout(
        Duration::from_secs(3),
        ws.send(Message::Text(value.to_string().into())),
    )
    .await??;
    Ok(())
}
async fn reject(ws: &mut Socket, code: &str) {
    let _ = send(ws, json!({"v":1,"type":"error","code":code})).await;
    let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
}
struct Signaling {
    offer: Option<RTCSessionDescription>,
    answer: Option<oneshot::Sender<Value>>,
    peer: IpAddr,
    stopped: watch::Receiver<bool>,
}
#[async_trait::async_trait]
impl crate::native_signaling::SessionSignaling for Signaling {
    async fn receive(&mut self) -> Result<Value> {
        Ok(json!({"version":1,"sdp":self.offer.take().context("preview does not renegotiate")?}))
    }
    async fn send(&mut self, msg: Value) -> Result<()> {
        let sdp = msg.get("sdp").context("preview preparation failed")?;
        ensure!(sdp["type"] == "answer", "unexpected native signaling reply");
        self.answer
            .take()
            .context("preview already answered")?
            .send(json!({"v":1,"type":"answer","sdp":sdp}))
            .map_err(|_| anyhow::anyhow!("browser disconnected"))
    }
    fn lan_peer(&self) -> Option<IpAddr> {
        Some(self.peer)
    }
    async fn disconnected(&mut self) -> Result<()> {
        let _ = self.stopped.wait_for(|stopped| *stopped).await;
        Ok(())
    }
}
async fn media(
    ws: &mut Socket,
    description: RTCSessionDescription,
    source: Source,
    local: IpAddr,
    peer: IpAddr,
    limit: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    source.validate()?;
    let (tx, rx) = oneshot::channel();
    let (stop, cancel) = watch::channel(false);
    let mut signaling = Signaling {
        offer: Some(description),
        peer,
        answer: Some(tx),
        stopped: cancel.clone(),
    };
    let running =
        crate::native::serve_browser_preview(&mut signaling, local, source, limit, cancel);
    tokio::pin!(running);
    let io = async {
        let mut pending = Some(rx);
        loop {
            tokio::select! {
                answer=async {pending.as_mut().unwrap().await},if pending.is_some()=>{
                    pending=None;
                    send(ws,answer.context("preview closed before answer")?).await?;
                }
                message=ws.next()=>match message {
                    Some(Ok(Message::Ping(_)))=>ws.flush().await?,
                    Some(Ok(Message::Pong(_)))=>{},
                    None | Some(Ok(Message::Close(_)))=>return Ok(()),
                    _=>anyhow::bail!("unexpected message during preview"),
                }
            }
        }
    };
    let availability = async {
        #[cfg(windows)]
        if source == Source::Desktop {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                source.validate()?;
            }
        }
        std::future::pending::<Result<()>>().await
    };
    let result = tokio::select! {
        result=&mut running=>return result,
        result=availability=>result,
        result=io=>result,
        _=tokio::time::sleep(limit)=>Ok(()),
        _=shutdown.wait_for(|v|*v)=>Ok(()),
    };
    stop.send_replace(true);
    running.await?;
    result
}
pub(super) async fn run(
    mut ws: Socket,
    local: IpAddr,
    peer: IpAddr,
    state: Arc<State>,
    stop: watch::Receiver<bool>,
) -> Result<bool> {
    let auth = timeout(Duration::from_secs(8), read(&mut ws, 256)).await;
    let accepted = match auth {
        Ok(Ok(text)) => serde_json::from_str::<Auth>(&text)
            .is_ok_and(|a| a.v == 1 && a.kind == "authenticate" && state.grant.consume(&a.code)),
        _ => false,
    };
    if !accepted {
        reject(&mut ws, "unauthorized").await;
        return Ok(false);
    }
    // Every exit after consuming the one-use code retires the server, including
    // a disconnect while flushing Ready or a malformed/abandoned first offer.
    let expires = Instant::now() + state.session_limit;
    let read_offer = async {
        send(
            &mut ws,
            json!({"v":1,"type":"ready","source":state.source.name()}),
        )
        .await?;
        let text = read(&mut ws, 72 * 1024).await?;
        let msg: BrowserOffer = serde_json::from_str(&text)?;
        ensure!(
            msg.v == 1 && msg.kind == "offer" && msg.sdp.kind == "offer",
            "invalid browser offer"
        );
        super::offer::normalize(msg.sdp.sdp, peer)
    };
    let mut stop = stop;
    let deadline = expires.min(Instant::now() + Duration::from_secs(15));
    let offer = tokio::select! {
        r=tokio::time::timeout_at(deadline,read_offer)=>r,
        _=stop.wait_for(|v|*v)=>return Ok(true),
    };
    match offer {
        Ok(Ok(description)) => {
            let remaining = expires.saturating_duration_since(Instant::now());
            if let Err(error) = media(
                &mut ws,
                description,
                state.source,
                local,
                peer,
                remaining,
                stop,
            )
            .await
            {
                tracing::debug!(%error,"browser media ended");
                reject(&mut ws, "preview_failed").await;
            } else {
                let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
            }
        }
        _ => reject(&mut ws, "invalid_offer").await,
    }
    Ok(true)
}

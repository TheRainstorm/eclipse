//! Multiplexed TCP port forwarding over an authenticated session channel (`eclipse-portfwd-v1`).
pub mod daemon;
use anyhow::{bail, ensure, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;

pub(crate) const LABEL: &str = "eclipse-portfwd-v1";
const DATA_CHUNK_SIZE: usize = 32 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

const TAG_CONNECT: u8 = 0x01;
const TAG_CONNECT_OK: u8 = 0x02;
const TAG_DATA: u8 = 0x03;
const TAG_CLOSE: u8 = 0x04;

/// Persisted port-forwarding rule stored per device profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardRule {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub local_port: u16,
    pub remote_port: u16,
    #[serde(default)]
    pub auto_start: bool,
}

impl ForwardRule {
    pub fn new(name: impl Into<String>, local_port: u16, remote_port: u16, auto_start: bool) -> Result<Self> {
        let rule = Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into().trim().to_owned(),
            local_port,
            remote_port,
            auto_start,
        };
        rule.validate()?;
        Ok(rule)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.local_port != 0, "本地监听端口不能为 0");
        ensure!(self.remote_port != 0, "远端目标端口不能为 0");
        Ok(())
    }

    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            format!("127.0.0.1:{} → 远端:{}", self.local_port, self.remote_port)
        } else {
            self.name.clone()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    Connect { stream_id: u32, target_port: u16 },
    ConnectOk { stream_id: u32 },
    Data { stream_id: u32, bytes: Vec<u8> },
    Close { stream_id: u32, reason: String },
}

pub fn encode_frame(frame: &Frame) -> Vec<u8> {
    match frame {
        Frame::Connect {
            stream_id,
            target_port,
        } => {
            let mut out = Vec::with_capacity(7);
            out.push(TAG_CONNECT);
            out.extend_from_slice(&stream_id.to_be_bytes());
            out.extend_from_slice(&target_port.to_be_bytes());
            out
        }
        Frame::ConnectOk { stream_id } => {
            let mut out = Vec::with_capacity(5);
            out.push(TAG_CONNECT_OK);
            out.extend_from_slice(&stream_id.to_be_bytes());
            out
        }
        Frame::Data { stream_id, bytes } => {
            let mut out = Vec::with_capacity(5 + bytes.len());
            out.push(TAG_DATA);
            out.extend_from_slice(&stream_id.to_be_bytes());
            out.extend_from_slice(bytes);
            out
        }
        Frame::Close { stream_id, reason } => {
            let raw = reason.as_bytes();
            let mut out = Vec::with_capacity(5 + raw.len());
            out.push(TAG_CLOSE);
            out.extend_from_slice(&stream_id.to_be_bytes());
            out.extend_from_slice(raw);
            out
        }
    }
}

pub fn decode_frame(raw: &[u8]) -> Result<Frame> {
    ensure!(raw.len() >= 5, "truncated port-forward frame");
    let tag = raw[0];
    let stream_id = u32::from_be_bytes(raw[1..5].try_into().unwrap());
    match tag {
        TAG_CONNECT => {
            ensure!(raw.len() == 7, "invalid Connect frame length");
            let target_port = u16::from_be_bytes(raw[5..7].try_into().unwrap());
            Ok(Frame::Connect {
                stream_id,
                target_port,
            })
        }
        TAG_CONNECT_OK => Ok(Frame::ConnectOk { stream_id }),
        TAG_DATA => Ok(Frame::Data {
            stream_id,
            bytes: raw[5..].to_vec(),
        }),
        TAG_CLOSE => Ok(Frame::Close {
            stream_id,
            reason: String::from_utf8_lossy(&raw[5..]).into_owned(),
        }),
        other => bail!("unknown port-forward frame tag: 0x{other:02x}"),
    }
}

#[derive(Clone, Debug)]
pub struct RuleStatus {
    pub rule: ForwardRule,
    pub active: bool,
    pub active_connections: u32,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub error: Option<String>,
}

struct RuleMetrics {
    active_connections: AtomicU32,
    bytes_tx: AtomicU64,
    bytes_rx: AtomicU64,
}

impl RuleMetrics {
    fn new() -> Self {
        Self {
            active_connections: AtomicU32::new(0),
            bytes_tx: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
        }
    }
}

struct RunningRule {
    rule: ForwardRule,
    metrics: Arc<RuleMetrics>,
    stop: Arc<Notify>,
    handle: JoinHandle<()>,
    error: Arc<Mutex<Option<String>>>,
}

enum ClientCmd {
    StartRule(ForwardRule),
    StopRule(String),
}

/// Client-side port-forwarding manager attached to `MediaStats`.
pub struct Client {
    available: AtomicBool,
    stopped: AtomicBool,
    next_stream_id: AtomicU32,
    pending_rules: Mutex<Vec<ForwardRule>>,
    cmd_tx: Mutex<Option<mpsc::UnboundedSender<ClientCmd>>>,
    running: Mutex<HashMap<String, RunningRule>>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        Self {
            available: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            next_stream_id: AtomicU32::new(1),
            pending_rules: Mutex::new(Vec::new()),
            cmd_tx: Mutex::new(None),
            running: Mutex::new(HashMap::new()),
        }
    }

    pub fn available(&self) -> bool {
        self.available.load(Ordering::Acquire) && !self.stopped.load(Ordering::Acquire)
    }

    /// Queue rules to auto-start as soon as the tunnel channel opens.
    /// Never hold the pending-rule lock while looking up the command sender.
    pub fn set_auto_start_rules(&self, rules: Vec<ForwardRule>) {
        let rules:Vec<_>=rules.into_iter().filter(|r|r.auto_start&&r.validate().is_ok()).collect();
        {let mut pending=self.pending_rules.lock().unwrap();pending.clear();pending.extend(rules);}
        let tx=self.cmd_tx.lock().unwrap().clone();
        if let Some(tx)=tx {
            let rules:Vec<_>=self.pending_rules.lock().unwrap().drain(..).collect();
            for rule in rules {let _=tx.send(ClientCmd::StartRule(rule));}
        }
    }

    pub fn start_rule(&self, rule: ForwardRule) -> Result<()> {
        rule.validate()?;
        let command=ClientCmd::StartRule(rule);
        let tx=self.cmd_tx.lock().unwrap().clone();
        if let Some(tx)=tx {
            if let Err(error)=tx.send(command) {
                let ClientCmd::StartRule(rule)=error.0 else{unreachable!("start_rule only sends StartRule")};
                let mut pending=self.pending_rules.lock().unwrap();
                pending.retain(|r|r.id!=rule.id);pending.push(rule);
            }
        } else {
            let ClientCmd::StartRule(rule)=command else{unreachable!("start_rule only builds StartRule")};
            let mut pending=self.pending_rules.lock().unwrap();
            pending.retain(|r|r.id!=rule.id);pending.push(rule);
        }
        Ok(())
    }

    pub fn stop_rule(&self, rule_id: &str) {
        self.pending_rules.lock().unwrap().retain(|r|r.id!=rule_id);
        let tx=self.cmd_tx.lock().unwrap().clone();
        if let Some(tx)=tx {let _=tx.send(ClientCmd::StopRule(rule_id.to_owned()));}
        else if let Some(entry)=self.running.lock().unwrap().remove(rule_id) {entry.stop.notify_waiters();entry.handle.abort();}
    }

    pub fn snapshots(&self) -> Vec<RuleStatus> {
        let guard = self.running.lock().unwrap();
        let mut out: Vec<RuleStatus> = guard
            .values()
            .map(|r| RuleStatus {
                rule: r.rule.clone(),
                active: r.error.lock().unwrap().is_none(),
                active_connections: r.metrics.active_connections.load(Ordering::Relaxed),
                bytes_tx: r.metrics.bytes_tx.load(Ordering::Relaxed),
                bytes_rx: r.metrics.bytes_rx.load(Ordering::Relaxed),
                error: r.error.lock().unwrap().clone(),
            })
            .collect();
        out.sort_by_key(|s| (s.rule.local_port, s.rule.remote_port));
        out
    }

    pub fn is_rule_running(&self, rule_id: &str) -> bool {
        self.running.lock().unwrap().contains_key(rule_id)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.available.store(false, Ordering::Release);
        self.cmd_tx.lock().unwrap().take();
        let entries: Vec<RunningRule> = self.running.lock().unwrap().drain().map(|(_, v)| v).collect();
        for entry in entries {
            entry.stop.notify_waiters();
            entry.handle.abort();
        }
    }
}

pub(crate) fn accepts(channel: &RTCDataChannel) -> bool {
    channel.label() == LABEL
        && channel.ordered()
        && channel.max_retransmits() == 0
        && channel.max_packet_lifetime() == 0
}

/// Host-side port-forwarding multiplexer: receives `Connect`/`Data`/`Close` frames
/// and proxies each stream to `127.0.0.1:<target_port>` on the host.
pub(crate) fn host_channel(
    channel: Arc<RTCDataChannel>,
    tasks: Arc<crate::native_tasks::Tasks>,
) {
    let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(512);
    channel.on_message(Box::new(move |msg| {
        let tx = in_tx.clone();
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

    tasks.spawn("port_forward_host", |mut stop| async move {
        if channel.ready_state() != RTCDataChannelState::Open {
            tokio::select! {
                _ = tokio::time::timeout(Duration::from_secs(15), open_notify.notified()) => {}
                _ = stop.changed() => return,
            }
        }
        if channel.ready_state() != RTCDataChannelState::Open {
            return;
        }

        let (out_tx, mut out_rx) = mpsc::channel::<Frame>(512);
        let send_dc = channel.clone();
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if send_dc
                    .send(&Bytes::from(encode_frame(&frame)))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        tokio::select! {
            _ = run_host_mux(&mut in_rx, out_tx) => {}
            _ = stop.changed() => {}
        }
        writer_task.abort();
    });
}

async fn run_host_mux(in_rx: &mut mpsc::Receiver<Vec<u8>>, out_tx: mpsc::Sender<Frame>) {
    let streams: Arc<Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    while let Some(raw) = in_rx.recv().await {
        let Ok(frame) = decode_frame(&raw) else {
            continue;
        };
        match frame {
            Frame::Connect {
                stream_id,
                target_port,
            } => {
                if target_port == 0 {
                    let _ = out_tx
                        .send(Frame::Close {
                            stream_id,
                            reason: "invalid port 0".into(),
                        })
                        .await;
                    continue;
                }
                let out_tx_clone = out_tx.clone();
                let streams_clone = streams.clone();
                tokio::spawn(async move {
                    let addr = SocketAddr::from(([127, 0, 0, 1], target_port));
                    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                        Ok(Ok(tcp)) => {
                            let _ = tcp.set_nodelay(true);
                            let (mut tcp_r, mut tcp_w) = tcp.into_split();
                            let (tx_to_tcp, mut rx_to_tcp) = mpsc::channel::<Vec<u8>>(128);
                            streams_clone.lock().unwrap().insert(stream_id, tx_to_tcp);
                            if out_tx_clone
                                .send(Frame::ConnectOk { stream_id })
                                .await
                                .is_err()
                            {
                                streams_clone.lock().unwrap().remove(&stream_id);
                                return;
                            }

                            let write_task = tokio::spawn(async move {
                                while let Some(data) = rx_to_tcp.recv().await {
                                    if tcp_w.write_all(&data).await.is_err() {
                                        break;
                                    }
                                }
                                let _ = tcp_w.shutdown().await;
                            });

                            let mut buf = vec![0u8; DATA_CHUNK_SIZE];
                            loop {
                                match tcp_r.read(&mut buf).await {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if out_tx_clone
                                            .send(Frame::Data {
                                                stream_id,
                                                bytes: buf[..n].to_vec(),
                                            })
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            streams_clone.lock().unwrap().remove(&stream_id);
                            write_task.abort();
                            let _ = out_tx_clone
                                .send(Frame::Close {
                                    stream_id,
                                    reason: String::new(),
                                })
                                .await;
                        }
                        Ok(Err(e)) => {
                            let _ = out_tx_clone
                                .send(Frame::Close {
                                    stream_id,
                                    reason: format!("connect failed: {e}"),
                                })
                                .await;
                        }
                        Err(_) => {
                            let _ = out_tx_clone
                                .send(Frame::Close {
                                    stream_id,
                                    reason: "connect timeout".into(),
                                })
                                .await;
                        }
                    }
                });
            }
            Frame::Data { stream_id, bytes } => {
                let sender = streams.lock().unwrap().get(&stream_id).cloned();
                if let Some(tx) = sender {
                    if tx.send(bytes).await.is_err() {
                        streams.lock().unwrap().remove(&stream_id);
                    }
                }
            }
            Frame::Close { stream_id, .. } => {
                streams.lock().unwrap().remove(&stream_id);
            }
            Frame::ConnectOk { .. } => {}
        }
    }
    streams.lock().unwrap().clear();
}

/// Client-side entry point: creates `eclipse-portfwd-v1` DataChannel and runs local TCP listeners.
pub(crate) async fn viewer_channel(
    pc: &Arc<RTCPeerConnection>,
    client: Arc<Client>,
    tasks: Arc<crate::native_tasks::Tasks>,
) -> Result<Arc<RTCDataChannel>> {
    let channel = pc.create_data_channel(LABEL, None).await?;
    let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(512);
    channel.on_message(Box::new(move |msg| {
        let tx = in_tx.clone();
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
        close_client.stop();
        Box::pin(async {})
    }));

    let dc = channel.clone();
    tasks.spawn("port_forward_viewer", |mut stop| async move {
        if dc.ready_state() != RTCDataChannelState::Open {
            tokio::select! {
                _ = tokio::time::timeout(Duration::from_secs(15), open_notify.notified()) => {}
                _ = stop.changed() => return,
            }
        }
        if dc.ready_state() != RTCDataChannelState::Open {
            return;
        }

        let (out_tx, mut out_rx) = mpsc::channel::<Frame>(512);
        let send_dc = dc.clone();
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if send_dc
                    .send(&Bytes::from(encode_frame(&frame)))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let stop_client = client.clone();
        tokio::select! {
            _ = run_client_mux(client, &mut in_rx, out_tx) => {}
            _ = stop.changed() => {
                stop_client.stop();
            }
        }
        writer_task.abort();
    });

    Ok(channel)
}

struct ClientStreamState {
    data_tx: mpsc::Sender<Vec<u8>>,
    ready_tx: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    metrics: Arc<RuleMetrics>,
}

async fn run_client_mux(
    client: Arc<Client>,
    in_rx: &mut mpsc::Receiver<Vec<u8>>,
    out_tx: mpsc::Sender<Frame>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ClientCmd>();
    *client.cmd_tx.lock().unwrap() = Some(cmd_tx.clone());
    client.available.store(true, Ordering::Release);

    // Enqueue any pending rules registered before the channel opened.
    let initial: Vec<ForwardRule> = client.pending_rules.lock().unwrap().drain(..).collect();
    for rule in initial {
        let _ = cmd_tx.send(ClientCmd::StartRule(rule));
    }

    let streams: Arc<Mutex<HashMap<u32, ClientStreamState>>> =
        Arc::new(Mutex::new(HashMap::new()));

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break; };
                match cmd {
                    ClientCmd::StartRule(rule) => {
                        start_rule_listener(&client, rule, &streams, &out_tx);
                    }
                    ClientCmd::StopRule(rule_id) => {
                        if let Some(entry) = client.running.lock().unwrap().remove(&rule_id) {
                            entry.stop.notify_waiters();
                            entry.handle.abort();
                        }
                    }
                }
            }
            msg = in_rx.recv() => {
                let Some(raw) = msg else { break; };
                let Ok(frame) = decode_frame(&raw) else { continue; };
                match frame {
                    Frame::ConnectOk { stream_id } => {
                        if let Some(st) = streams.lock().unwrap().get_mut(&stream_id) {
                            if let Some(ready) = st.ready_tx.take() {
                                let _ = ready.send(Ok(()));
                            }
                        }
                    }
                    Frame::Data { stream_id, bytes } => {
                        let target = {
                            let guard = streams.lock().unwrap();
                            guard.get(&stream_id).map(|s| (s.data_tx.clone(), s.metrics.clone()))
                        };
                        if let Some((tx, metrics)) = target {
                            metrics.bytes_rx.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                            if tx.send(bytes).await.is_err() {
                                streams.lock().unwrap().remove(&stream_id);
                            }
                        }
                    }
                    Frame::Close { stream_id, reason } => {
                        if let Some(mut st) = streams.lock().unwrap().remove(&stream_id) {
                            if let Some(ready) = st.ready_tx.take() {
                                let _ = ready.send(Err(anyhow::anyhow!("{reason}")));
                            }
                        }
                    }
                    Frame::Connect { .. } => {}
                }
            }
        }
    }

    streams.lock().unwrap().clear();
    client.stop();
}

fn start_rule_listener(
    client: &Arc<Client>,
    rule: ForwardRule,
    streams: &Arc<Mutex<HashMap<u32, ClientStreamState>>>,
    out_tx: &mpsc::Sender<Frame>,
) {
    // Stop any previous listener with the same rule id or same local_port.
    let to_remove: Vec<String> = {
        let guard = client.running.lock().unwrap();
        guard
            .iter()
            .filter(|(id, r)| *id == &rule.id || r.rule.local_port == rule.local_port)
            .map(|(id, _)| id.clone())
            .collect()
    };
    for id in to_remove {
        if let Some(prev) = client.running.lock().unwrap().remove(&id) {
            prev.stop.notify_waiters();
            prev.handle.abort();
        }
    }

    let metrics = Arc::new(RuleMetrics::new());
    let stop = Arc::new(Notify::new());
    let error = Arc::new(Mutex::new(None));

    let rule_clone = rule.clone();
    let metrics_clone = metrics.clone();
    let stop_clone = stop.clone();
    let error_clone = error.clone();
    let streams_clone = streams.clone();
    let out_tx_clone = out_tx.clone();
    let client_clone = client.clone();

    let handle = tokio::spawn(async move {
        let bind_addr = SocketAddr::from(([127, 0, 0, 1], rule_clone.local_port));
        let listener = match TcpListener::bind(bind_addr).await {
            Ok(l) => l,
            Err(e) => {
                *error_clone.lock().unwrap() = Some(format!("监听 127.0.0.1:{} 失败：{e}", rule_clone.local_port));
                return;
            }
        };
        tracing::info!(
            local_port = rule_clone.local_port,
            remote_port = rule_clone.remote_port,
            "port forwarding listener started"
        );

        loop {
            let accept_res = tokio::select! {
                _ = stop_clone.notified() => break,
                res = listener.accept() => res,
            };
            let Ok((tcp, _peer)) = accept_res else {
                break;
            };
            let _ = tcp.set_nodelay(true);
            let stream_id = client_clone.next_stream_id.fetch_add(1, Ordering::AcqRel);
            let remote_port = rule_clone.remote_port;
            let streams_map = streams_clone.clone();
            let out_tx = out_tx_clone.clone();
            let conn_metrics = metrics_clone.clone();

            tokio::spawn(async move {
                conn_metrics.active_connections.fetch_add(1, Ordering::Relaxed);
                let (data_tx, mut data_rx) = mpsc::channel::<Vec<u8>>(128);
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                streams_map.lock().unwrap().insert(
                    stream_id,
                    ClientStreamState {
                        data_tx,
                        ready_tx: Some(ready_tx),
                        metrics: conn_metrics.clone(),
                    },
                );

                if out_tx
                    .send(Frame::Connect {
                        stream_id,
                        target_port: remote_port,
                    })
                    .await
                    .is_err()
                {
                    streams_map.lock().unwrap().remove(&stream_id);
                    conn_metrics.active_connections.fetch_sub(1, Ordering::Relaxed);
                    return;
                }

                let ready_ok = tokio::time::timeout(CONNECT_TIMEOUT, ready_rx)
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .and_then(|r| r.ok())
                    .is_some();

                if !ready_ok {
                    streams_map.lock().unwrap().remove(&stream_id);
                    conn_metrics.active_connections.fetch_sub(1, Ordering::Relaxed);
                    return;
                }

                let (mut tcp_r, mut tcp_w) = tcp.into_split();
                let write_task = tokio::spawn(async move {
                    while let Some(bytes) = data_rx.recv().await {
                        if tcp_w.write_all(&bytes).await.is_err() {
                            break;
                        }
                    }
                    let _ = tcp_w.shutdown().await;
                });

                let mut buf = vec![0u8; DATA_CHUNK_SIZE];
                loop {
                    match tcp_r.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            conn_metrics
                                .bytes_tx
                                .fetch_add(n as u64, Ordering::Relaxed);
                            if out_tx
                                .send(Frame::Data {
                                    stream_id,
                                    bytes: buf[..n].to_vec(),
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                streams_map.lock().unwrap().remove(&stream_id);
                write_task.abort();
                let _ = out_tx
                    .send(Frame::Close {
                        stream_id,
                        reason: String::new(),
                    })
                    .await;
                conn_metrics.active_connections.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });

    client.running.lock().unwrap().insert(
        rule.id.clone(),
        RunningRule {
            rule,
            metrics,
            stop,
            handle,
            error,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_rule_updates_do_not_deadlock_with_auto_start_refresh() {
        use std::sync::mpsc;
        let client=Arc::new(Client::new());let worker=client.clone();
        let (done,finished)=mpsc::channel();let barrier=Arc::new(std::sync::Barrier::new(2));let start=barrier.clone();
        let ui=std::thread::spawn(move||{
            start.wait();
            for n in 1..=2000u16 {
                let rule=ForwardRule::new(format!("temporary-{n}"),n,n,false).unwrap();
                client.start_rule(rule).unwrap();
                client.stop_rule(&format!("{n:08x}-0000-4000-8000-000000000000"));
            }
            done.send(()).unwrap();
        });
        barrier.wait();
        for _ in 0..2000 {worker.set_auto_start_rules(vec![ForwardRule::new("auto",8080,80,true).unwrap()]);}
        finished.recv_timeout(Duration::from_secs(5)).expect("temporary forwarding must not deadlock with auto-start refresh");
        ui.join().unwrap();
    }

    #[test]
    fn frame_roundtrip_all_variants() {
        let frames = [
            Frame::Connect {
                stream_id: 1,
                target_port: 8080,
            },
            Frame::ConnectOk { stream_id: 1 },
            Frame::Data {
                stream_id: 1,
                bytes: b"GET / HTTP/1.1\r\n\r\n".to_vec(),
            },
            Frame::Close {
                stream_id: 1,
                reason: "eof".into(),
            },
        ];
        for f in frames {
            let encoded = encode_frame(&f);
            assert_eq!(decode_frame(&encoded).unwrap(), f);
        }
    }

    #[tokio::test]
    async fn multiplexed_port_forward_proxies_bidirectional_tcp() {
        // 1. Start a mock remote echo server on an ephemeral port.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote_port = echo_listener.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            let (mut sock, _) = echo_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                sock.write_all(&buf[..n]).await.unwrap();
            }
        });

        // 2. Wire client mux <-> host mux in memory via mpsc channels.
        let (c2h_tx, mut c2h_rx) = mpsc::channel::<Frame>(64);
        let (h2c_tx, mut h2c_rx) = mpsc::channel::<Frame>(64);

        let (host_in_tx, mut host_in_rx) = mpsc::channel::<Vec<u8>>(64);
        let (client_in_tx, mut client_in_rx) = mpsc::channel::<Vec<u8>>(64);

        let bridge1 = tokio::spawn(async move {
            while let Some(f) = c2h_rx.recv().await {
                if host_in_tx.send(encode_frame(&f)).await.is_err() {
                    break;
                }
            }
        });
        let bridge2 = tokio::spawn(async move {
            while let Some(f) = h2c_rx.recv().await {
                if client_in_tx.send(encode_frame(&f)).await.is_err() {
                    break;
                }
            }
        });

        let host_task = tokio::spawn(async move {
            run_host_mux(&mut host_in_rx, h2c_tx).await;
        });

        let client = Arc::new(Client::new());
        let client_for_mux = client.clone();
        let client_task = tokio::spawn(async move {
            run_client_mux(client_for_mux, &mut client_in_rx, c2h_tx).await;
        });

        // Pick a free local port.
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_port = probe.local_addr().unwrap().port();
        drop(probe);

        let rule = ForwardRule::new("Echo", local_port, remote_port, true).unwrap();
        client.start_rule(rule).unwrap();

        // Wait briefly for listener to bind.
        let mut conn = None;
        for _ in 0..50 {
            if let Ok(s) = TcpStream::connect(("127.0.0.1", local_port)).await {
                conn = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut stream = conn.expect("local port-forward listener should accept connection");
        let payload = b"hello eclipse multiplexed port forward!";
        stream.write_all(payload).await.unwrap();
        let mut reply = vec![0u8; payload.len()];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, payload);

        drop(stream);
        client.stop();
        bridge1.abort();
        bridge2.abort();
        host_task.abort();
        client_task.abort();
        echo_task.abort();
    }

    #[tokio::test]
    async fn headless_port_forward_tunnel_works_without_video_session() {
        use crate::{device_channel::Bootstrap, direct_ice::InternetIce, internet::{Connection, Transport}};
        struct MemTransport {
            tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
            rx: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        }
        #[async_trait::async_trait]
        impl Transport for MemTransport {
            async fn send(&mut self, value: serde_json::Value) -> Result<()> {
                self.tx.send(value).map_err(|_| anyhow::anyhow!("closed"))
            }
            async fn receive(&mut self) -> Result<serde_json::Value> {
                self.rx.recv().await.ok_or_else(|| anyhow::anyhow!("closed"))
            }
            async fn close(&mut self) {}
        }

        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = echo_listener.accept().await {
                let mut buf = [0u8; 64];
                if let Ok(n) = sock.read(&mut buf).await {
                    let _ = sock.write_all(&buf[..n]).await;
                }
            }
        });

        let (v2h_tx, v2h_rx) = tokio::sync::mpsc::unbounded_channel();
        let (h2v_tx, h2v_rx) = tokio::sync::mpsc::unbounded_channel();
        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let route = crate::direct_ice::IpRoute {
            local: ip,
            peer: ip,
            browser: false,
            pair_only: false,
            cleartext: false,
        };
        let viewer_conn = Connection {
            transport: Box::new(MemTransport { tx: v2h_tx, rx: h2v_rx }),
            session: "tunnel-test-session".into(),
            ice: InternetIce::for_ip(route),
        };
        let mut host_conn = Connection {
            transport: Box::new(MemTransport { tx: h2v_tx, rx: v2h_rx }),
            session: "tunnel-test-session".into(),
            ice: InternetIce::for_ip(route),
        };

        let host_task = tokio::spawn(async move {
            let offer = host_conn.transport.receive().await.unwrap();
            assert_eq!(offer["payload"]["tunnel_only"], true);
            Bootstrap::host(host_conn, offer).await.unwrap()
        });
        let mut viewer_boot = Bootstrap::viewer_with_tunnel(viewer_conn, true).await.unwrap();
        let mut host_boot = host_task.await.unwrap();

        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let host_stop = stop_rx.clone();
        let host_serve = tokio::spawn(async move {
            let res = host_boot.serve_port_forward(host_stop).await;
            host_boot.close().await;
            res
        });

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_port = probe.local_addr().unwrap().port();
        drop(probe);

        let client = Arc::new(Client::new());
        client.set_auto_start_rules(vec![ForwardRule::new("Echo", local_port, echo_port, true).unwrap()]);
        let viewer_client = client.clone();
        let viewer_stop = stop_rx.clone();
        let viewer_run = tokio::spawn(async move {
            let res = viewer_boot.run_port_forward(viewer_client, viewer_stop).await;
            viewer_boot.close().await;
            res
        });

        let mut stream = None;
        for _ in 0..80 {
            if let Ok(s) = TcpStream::connect(("127.0.0.1", local_port)).await {
                stream = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut stream = stream.expect("headless tunnel listener did not open");
        stream.write_all(b"headless-ok").await.unwrap();
        let mut reply = [0u8; 11];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"headless-ok");

        stop_tx.send_replace(true);
        let _ = host_serve.await;
        let _ = viewer_run.await;
    }
}

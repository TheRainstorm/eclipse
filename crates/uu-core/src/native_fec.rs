//! Bounded, optional native video FEC over an unreliable DTLS/SCTP channel.
//! Supports systematic Reed-Solomon (EFP2, configurable 1–50% redundancy for
//! multi-packet burst recovery) and legacy single-packet XOR (EFP1) fallback.
//! Source RTP never waits for parity delivery or a missing packet.
mod codec;
mod rs;
#[cfg(test)]
mod tests;
use anyhow::{ensure, Result};
use bytes::Bytes;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use tokio::sync::{mpsc, Notify};
use webrtc::{
    data_channel::{
        data_channel_init::RTCDataChannelInit, data_channel_state::RTCDataChannelState,
        RTCDataChannel,
    },
    peer_connection::{sdp::session_description::RTCSessionDescription, RTCPeerConnection},
    rtp::packet::Packet,
};

pub(crate) const PAYLOAD: usize = codec::PAYLOAD;
pub const MAX_FEC_PERCENT: u8 = 50;
pub const DEFAULT_FEC_PERCENT: u8 = 20;
// Explicitly negotiated, reserved by the native protocol. The automatically
// negotiated control/clipboard/gamepad channels must not use this stream id.
const STREAM: u16 = 62;
const ATTRIBUTE: &str = "a=x-eclipse-video-fec:xor1-8-20-s62";
const RS_PREFIX: &str = "a=x-eclipse-video-fec-rs:";

const SCHEME_DISABLED: u8 = 0;
const SCHEME_XOR: u8 = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    Disabled,
    Xor,
    Rs(u8),
}
impl Scheme {
    fn from_raw(raw: u8) -> Self {
        match raw {
            SCHEME_DISABLED => Self::Disabled,
            SCHEME_XOR => Self::Xor,
            pct if pct <= MAX_FEC_PERCENT => Self::Rs(pct),
            _ => Self::Disabled,
        }
    }
    fn to_raw(self) -> u8 {
        match self {
            Self::Disabled => SCHEME_DISABLED,
            Self::Xor => SCHEME_XOR,
            Self::Rs(pct) => pct.clamp(1, MAX_FEC_PERCENT),
        }
    }
    fn enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }
    fn percent(self) -> u8 {
        match self {
            Self::Disabled => 0,
            Self::Xor => 20,
            Self::Rs(pct) => pct,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Disabled => "off",
            Self::Xor => "xor1-8",
            Self::Rs(_) => "rs2",
        }
    }
}

fn supported(sdp: &str) -> bool {
    let mut attributes = sdp
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("a=x-eclipse-video-fec:"));
    attributes.next() == Some(ATTRIBUTE) && attributes.next().is_none()
}

fn parse_rs(sdp: &str) -> Option<u8> {
    let mut attributes = sdp
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with(RS_PREFIX));
    let line = attributes.next()?;
    if attributes.next().is_some() {
        return None;
    }
    let spec = line.strip_prefix(RS_PREFIX)?;
    let pct_str = spec.strip_prefix("rs2-p")?.strip_suffix("-s62")?;
    let pct: u8 = pct_str.parse().ok()?;
    (1..=MAX_FEC_PERCENT).contains(&pct).then_some(pct)
}

fn rs_attribute(percent: u8) -> String {
    format!("{RS_PREFIX}rs2-p{}-s62", percent.clamp(1, MAX_FEC_PERCENT))
}

fn advertise_lines(description: &mut RTCSessionDescription, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let at = description.sdp.find("m=").unwrap_or(description.sdp.len());
    let mut block = String::new();
    for line in lines {
        block.push_str(line);
        block.push_str("\r\n");
    }
    description.sdp.insert_str(at, &block);
}

#[derive(Default)]
struct ReceiveState {
    decoder: codec::Decoder,
    rs_decoder: rs::Decoder,
    ready: VecDeque<Packet>,
}
pub(crate) struct Receive {
    state: Mutex<ReceiveState>,
    notify: Notify,
    enabled: AtomicBool,
    scheme: AtomicU8,
    stopped: AtomicBool,
    stats: Option<Arc<crate::media::MediaStats>>,
}
impl Receive {
    fn new(stats: Option<Arc<crate::media::MediaStats>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ReceiveState::default()),
            notify: Notify::new(),
            enabled: AtomicBool::new(false),
            scheme: AtomicU8::new(SCHEME_DISABLED),
            stopped: AtomicBool::new(false),
            stats,
        })
    }
    pub fn source(&self, ssrc: u32, payload: u8) {
        let mut state = self.state.lock().unwrap();
        state.decoder.source(ssrc, payload);
        state.rs_decoder.source(ssrc, payload);
    }
    fn push(&self, state: &mut ReceiveState, packets: Vec<Packet>) {
        for packet in packets {
            if state.ready.len() < 128 {
                state.ready.push_back(packet);
            } else {
                self.dropped();
            }
        }
        if !state.ready.is_empty() {
            self.notify.notify_one();
        }
    }
    fn dropped(&self) {
        if let Some(s) = &self.stats {
            s.fec_drops.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn parity(&self, data: &[u8]) {
        if !self.enabled.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        if data.get(..4) == Some(b"EFP2") {
            let Some(parity) = rs::Parity::parse(data) else {
                self.dropped();
                return;
            };
            if let Some(s) = &self.stats {
                s.fec_packets.fetch_add(1, Ordering::Relaxed);
                s.fec_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            let mut state = self.state.lock().unwrap();
            let packets = state.rs_decoder.parity(parity, now);
            self.push(&mut state, packets);
            return;
        }
        let Some(parity) = codec::Parity::parse(data) else {
            self.dropped();
            return;
        };
        if let Some(s) = &self.stats {
            s.fec_packets.fetch_add(1, Ordering::Relaxed);
            s.fec_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        let mut state = self.state.lock().unwrap();
        let packets = state.decoder.parity(parity, now);
        self.push(&mut state, packets);
    }
    pub fn observe(&self, packet: &Packet) {
        if !self.enabled.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            return;
        }
        let scheme = Scheme::from_raw(self.scheme.load(Ordering::Acquire));
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        let packets = match scheme {
            Scheme::Rs(_) => state.rs_decoder.packet(packet, now),
            Scheme::Xor => state.decoder.packet(packet, now),
            Scheme::Disabled => Vec::new(),
        };
        self.push(&mut state, packets);
    }
    pub async fn next(&self) -> Packet {
        loop {
            let notified = self.notify.notified();
            if let Some(packet) = self.state.lock().unwrap().ready.pop_front() {
                if let Some(s) = &self.stats {
                    s.fec_recovered.fetch_add(1, Ordering::Relaxed);
                }
                return packet;
            }
            notified.await;
        }
    }
}
pub(crate) struct Transport {
    sender: bool,
    requested_percent: u8,
    channel: Mutex<Option<Arc<RTCDataChannel>>>,
    outgoing: Mutex<Option<mpsc::Sender<(Bytes, Instant)>>>,
    pub receive: Arc<Receive>,
    scheme: AtomicU8,
    opened: Arc<AtomicBool>,
}
impl Transport {
    pub fn new(sender: bool, stats: Option<Arc<crate::media::MediaStats>>) -> Arc<Self> {
        let requested_percent = stats
            .as_ref()
            .and_then(|s| s.fec_request.get().copied())
            .unwrap_or(DEFAULT_FEC_PERCENT)
            .min(MAX_FEC_PERCENT);
        Arc::new(Self {
            sender,
            requested_percent,
            channel: Mutex::new(None),
            outgoing: Mutex::new(None),
            receive: Receive::new(stats),
            scheme: AtomicU8::new(SCHEME_DISABLED),
            opened: Arc::new(AtomicBool::new(false)),
        })
    }
    pub async fn receiver(&self, pc: &RTCPeerConnection) -> Result<()> {
        ensure!(!self.sender, "FEC direction mismatch");
        if self.requested_percent == 0 {
            return Ok(());
        }
        self.open(pc).await
    }
    async fn open(&self, pc: &RTCPeerConnection) -> Result<()> {
        if self.channel.lock().unwrap().is_some() {
            return Ok(());
        }
        let channel = pc
            .create_data_channel(
                "eclipse-video-fec-v1",
                Some(RTCDataChannelInit {
                    ordered: Some(false),
                    // This webrtc-rs version collapses Some(0) retransmits to
                    // its reliable default. A positive, short PR-SCTP lifetime
                    // gives parity an actual expiry without changing video.
                    max_packet_life_time: Some(12),
                    negotiated: Some(STREAM),
                    ..Default::default()
                }),
            )
            .await?;
        let receive = self.receive.clone();
        let opened = self.opened.clone();
        channel.on_open(Box::new(move || {
            opened.store(true, Ordering::Release);
            Box::pin(async {})
        }));
        let opened = self.opened.clone();
        let closed = self.receive.clone();
        channel.on_close(Box::new(move || {
            opened.store(false, Ordering::Release);
            closed.enabled.store(false, Ordering::Release);
            closed.scheme.store(SCHEME_DISABLED, Ordering::Release);
            if let Some(stats) = &closed.stats {
                stats.fec_enabled.store(false, Ordering::Release);
                stats.fec_percent.store(0, Ordering::Release);
            }
            Box::pin(async {})
        }));
        channel.on_message(Box::new(move |message| {
            receive.parity(&message.data);
            Box::pin(async {})
        }));
        if self.sender {
            let (tx, mut rx) = mpsc::channel::<(Bytes, Instant)>(32);
            *self.outgoing.lock().unwrap() = Some(tx);
            let weak = Arc::downgrade(&channel);
            tokio::spawn(async move {
                while let Some((bytes, at)) = rx.recv().await {
                    let Some(channel) = weak.upgrade() else {
                        break;
                    };
                    if at.elapsed() > std::time::Duration::from_millis(15)
                        || channel.ready_state() != RTCDataChannelState::Open
                        || channel.buffered_amount().await > 16 * rs::MAX_WIRE
                    {
                        continue;
                    }
                    // Never put SCTP backpressure on capture/RTP. An obsolete
                    // parity send may be skipped; NACK/RTX remains available.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(5),
                        channel.send(&bytes),
                    )
                    .await;
                }
            });
        }
        *self.channel.lock().unwrap() = Some(channel);
        Ok(())
    }
    pub fn description(&self, description: &mut RTCSessionDescription) {
        if self.channel.lock().unwrap().is_none() {
            return;
        }
        if self.sender {
            let lines = match self.scheme() {
                Scheme::Rs(pct) => vec![rs_attribute(pct)],
                Scheme::Xor => vec![ATTRIBUTE.to_owned()],
                Scheme::Disabled => Vec::new(),
            };
            advertise_lines(description, &lines);
        } else if self.requested_percent > 0 {
            // Advertise RS v2 with requested redundancy and v1 XOR fallback for older hosts.
            advertise_lines(
                description,
                &[
                    ATTRIBUTE.to_owned(),
                    rs_attribute(self.requested_percent),
                ],
            );
        }
    }
    pub async fn remote(
        &self,
        pc: &RTCPeerConnection,
        description: &RTCSessionDescription,
    ) -> Result<()> {
        let negotiated = if !self.sender && self.requested_percent == 0 {
            Scheme::Disabled
        } else if let Some(pct) = parse_rs(&description.sdp) {
            Scheme::Rs(pct)
        } else if supported(&description.sdp) {
            Scheme::Xor
        } else {
            Scheme::Disabled
        };
        let enabled = negotiated.enabled();
        if self.sender && enabled {
            self.open(pc).await?;
        }
        let raw = negotiated.to_raw();
        self.scheme.store(raw, Ordering::Release);
        self.receive.scheme.store(raw, Ordering::Release);
        self.receive.enabled.store(enabled, Ordering::Release);
        if let Some(s) = &self.receive.stats {
            s.fec_enabled.store(enabled, Ordering::Release);
            s.fec_percent.store(negotiated.percent(), Ordering::Release);
            s.diagnostics.record(serde_json::json!({
                "event": "native_fec",
                "enabled": enabled,
                "scheme": negotiated.name(),
                "protection_budget_percent": negotiated.percent(),
            }));
        }
        Ok(())
    }
    fn scheme(&self) -> Scheme {
        Scheme::from_raw(self.scheme.load(Ordering::Acquire))
    }
    pub fn enabled(&self) -> bool {
        self.scheme().enabled()
    }
    pub fn ready(&self) -> bool {
        self.enabled() && self.opened.load(Ordering::Acquire)
    }
    pub fn send(&self, bytes: Bytes) {
        if self.ready() {
            if let Some(tx) = self.outgoing.lock().unwrap().as_ref() {
                let _ = tx.try_send((bytes, Instant::now()));
            }
        }
    }
    pub fn stop(&self) {
        self.scheme.store(SCHEME_DISABLED, Ordering::Release);
        self.receive.scheme.store(SCHEME_DISABLED, Ordering::Release);
        self.receive.enabled.store(false, Ordering::Release);
        self.receive.stopped.store(true, Ordering::Release);
        self.outgoing.lock().unwrap().take();
        *self.receive.state.lock().unwrap() = ReceiveState::default();
        if let Some(s) = &self.receive.stats {
            s.fec_enabled.store(false, Ordering::Release);
            s.fec_percent.store(0, Ordering::Release);
        }
    }
}
pub(crate) struct Encoder {
    transport: Arc<Transport>,
    codec: codec::Encoder,
    rs: rs::Encoder,
}
impl Encoder {
    pub fn new(transport: Arc<Transport>) -> Self {
        Self {
            transport,
            codec: codec::Encoder::default(),
            rs: rs::Encoder::default(),
        }
    }
    pub fn enabled(&self) -> bool {
        self.transport.ready()
    }
    pub fn packet(&mut self, packet: &Packet) {
        if !self.transport.ready() {
            return;
        }
        match self.transport.scheme() {
            Scheme::Rs(pct) => {
                for bytes in self.rs.push(packet, pct) {
                    self.transport.send(bytes);
                }
            }
            Scheme::Xor => {
                if let Some(bytes) = self.codec.push(packet) {
                    self.transport.send(bytes);
                }
            }
            Scheme::Disabled => {}
        }
    }
}

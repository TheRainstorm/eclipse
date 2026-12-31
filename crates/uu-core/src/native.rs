//! Native LAN viewing prototype: private TLS pairing, WebRTC DTLS-SRTP, one source.
//! No vendor signaling or production credential is used. Input needs an
//! explicit host permission and a separate authenticated control request.
use crate::{
    media::{FrameSender, MediaStats},
    native_media::NativePeer,
    native_pairing::{HostCredentials, Invitation},
    native_signaling::{self, SessionSignaling, TlsSignaling},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
    time::timeout,
};
use webrtc::{
    peer_connection::{
        peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription,
    },
};

const MAX_SIGNAL: usize = 256 * 1024;
pub use uu_capture::CaptureSource;
pub use uu_media::audio_capture::Source as AudioSource;
pub use uu_media::encoder::Preference as EncoderPreference;
pub use uu_proto::media::VideoCodec;
mod capture_worker;
pub(crate) mod host_performance;
use capture_worker::Worker as CaptureWorker;
mod encoded_capture;
mod encoder_startup;
pub use encoded_capture::{EncodedCapture, CapturedSample, CaptureOptions};

pub fn hardware_encoding_compiled() -> bool {
    uu_media::encoder::hardware_compiled()
}

pub fn uses_desktop_portal() -> bool { uu_capture::uses_desktop_portal() }

#[derive(Clone, Debug)]
pub struct CaptureMonitor {
    pub name: String,
    pub friendly_name:Option<String>,
    pub hdr_enabled:Option<bool>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub refresh_hz:Option<u32>,
    /// Opaque CCD monitor identity and observed refresh in mHz, independent of the encoder.
    pub exact_mode: Option<(String,u32)>,
}

impl CaptureMonitor {
    pub fn software_encodable(&self)->bool {
        uu_media::H264Encoder::validate_dimensions(self.width,self.height).is_ok()
    }
    pub fn encodable(&self, preference:EncoderPreference, fps:u32)->bool {
        let settings=uu_media::encoder::Settings {hdr:false,source_hdr:None,tuning:Default::default(),codec:uu_proto::media::VideoCodec::H264,rate_control:uu_media::encoder::RateControl::Cbr,width:self.width,height:self.height,fps,
            bitrate_kbps:64,preference};
        settings.validate().is_ok() && (preference!=EncoderPreference::Software || self.software_encodable())
    }
}

/// Enumerate the current authorized desktop without reading its pixels.
pub fn monitors() -> Result<Vec<CaptureMonitor>> {
    // Portal-only desktops expose a source after consent. Native Wayland
    // compositors advertise their actual outputs; never enumerate Xwayland.
    if uses_desktop_portal() { return Ok(Vec::new()); }
    #[cfg(windows)]
    return Ok(uu_capture::windows::diagnostic_monitors()?.into_iter().map(|m|CaptureMonitor {
        name:m.name,x:m.physical_bounds[0],y:m.physical_bounds[1],width:m.physical_bounds[2] as u32,height:m.physical_bounds[3] as u32,
        primary:m.primary,exact_mode:m.exact_mode.map(|(interface,rate)|(crate::native_displays::monitor_id(&interface),rate)),refresh_hz:m.refresh_hz,friendly_name:m.friendly_name,hdr_enabled:m.hdr_enabled,
    }).collect());
    #[cfg(target_os = "linux")]
    let sources = if uu_capture::wayland_socket().is_some() {
        // An Eclipse-owned headless Sway session can coexist with the host's
        // real X11 desktop. Keep physical X11 outputs and add Sway's outputs.
        let mut sources = Vec::new();
        if std::env::var_os("DISPLAY").is_some()
            && uu_capture::x11::has_connected_outputs(None).unwrap_or(false)
        {
            sources.extend(uu_capture::x11::monitors(None)?);
        }
        let mut wayland_listed = false;
        if let Ok(mut wayland) = uu_capture::wayland::monitors() {
            wayland_listed = true;
            if !sources.is_empty() {
                for monitor in &mut wayland {
                    monitor.primary = false;
                }
            }
            sources.extend(wayland);
        }
        // If the managed Sway is healthy and simply has no active outputs, do
        // not expose Xorg's 320x200 placeholder as a real remote monitor.
        if sources.is_empty() && !wayland_listed && std::env::var_os("DISPLAY").is_some() {
            sources.extend(uu_capture::x11::monitors(None)?);
        }
        sources
    } else if uu_capture::uses_wayland() {
        uu_capture::wayland::monitors()?
    } else {
        uu_capture::x11::monitors(None)?
    };
    #[cfg(target_os = "linux")]
    return Ok(sources.into_iter().map(|m| CaptureMonitor {
        name: m.name, x: m.x, y: m.y, width: m.width, height: m.height, primary: m.primary,exact_mode:None,refresh_hz:None,friendly_name:None,hdr_enabled:None,
    }).collect());
    #[cfg(not(any(windows, target_os = "linux")))]
    bail!("native desktop capture is unavailable on this platform")
}

/// Local host UI state. Capability contents never enter progress messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostStatus {
    Starting,
    Waiting { address: SocketAddr, expires_at: u64 },
    Preparing,
    Streaming { width: u32, height: u32, fps: u32, audio: String, encoder: String },
}
fn progress(status: &Option<watch::Sender<HostStatus>>, value: HostStatus) {
    if let Some(status) = status { status.send_replace(value); }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    version: u32,
    sdp: RTCSessionDescription,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    #[serde(default,skip_serializing_if="is_h264")]
    codec:VideoCodec,
    version: u32,
    sdp: RTCSessionDescription,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    view_only: bool,
}

fn is_h264(codec:&VideoCodec)->bool{*codec==VideoCodec::H264}

fn validate_video(width: u32, height: u32, fps: u32) -> Result<()> {
    ensure!(
        (2..=8192).contains(&width)
            && (2..=8192).contains(&height)
            && width % 2 == 0
            && height % 2 == 0
            && (1..=crate::native_quality::MAX_FPS).contains(&fps),
        "invalid native video dimensions or frame rate"
    );
    ensure!(
        u64::from(width)*u64::from(height)*3/2<=64*1024*1024,
        "native frame exceeds the capture and decoder buffer budget"
    );
    Ok(())
}

pub(crate) async fn read_message<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    read_message_wait(stream,Duration::from_secs(15)).await
}
pub(crate) async fn read_message_wait<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin),wait:Duration) -> Result<T> {
    timeout(wait, async {
        let len = stream.read_u32().await? as usize;
        ensure!(
            (1..=MAX_SIGNAL).contains(&len),
            "native signaling message exceeds size limit"
        );
        let mut data = vec![0; len];
        stream.read_exact(&mut data).await?;
        serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("invalid native signaling message"))
    })
    .await
    .context("native signaling timed out")?
}
pub(crate) async fn write_message<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    message: &T,
) -> Result<()> {
    let data = serde_json::to_vec(message)?;
    ensure!(
        data.len() <= MAX_SIGNAL,
        "native signaling message exceeds size limit"
    );
    timeout(Duration::from_secs(15), async {
        stream.write_u32(data.len() as u32).await?;
        stream.write_all(&data).await?;
        stream.flush().await
    })
    .await
    .context("native signaling write timed out")??;
    Ok(())
}

pub struct HostConfig {
    pub encoder_tuning:uu_media::encoder::Tuning,
    pub session:Option<crate::shared_host::SessionContext>,
    pub video_policy:Option<crate::native_quality::Policy>,
    pub codec:VideoCodec,
    pub rate_control:uu_media::encoder::RateControl,
    /// Concrete local interface, loopback by default. No firewall rules are changed.
    pub bind: SocketAddr,
    pub source: uu_capture::CaptureSource,
    pub invitation_file: PathBuf,
    pub invitation_lifetime: Duration,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Per-session choice; default callers should select Software.
    pub encoder: EncoderPreference,
    pub session_limit: Option<Duration>,
    pub allow_input: bool,
    pub audio: Option<uu_media::audio_capture::Source>,
    /// Caller-owned, opt-in OS backend; the core only transports bounded text.
    pub clipboard: Option<Arc<crate::clipboard::Clipboard>>,
}

/// Capture and permissions shared by LAN and internet sessions.
#[derive(Clone)]
pub struct SharingConfig {
    pub encoder_tuning:uu_media::encoder::Tuning,
    pub session:Option<crate::shared_host::SessionContext>,
    pub video_policy:Option<crate::native_quality::Policy>,
    pub codec:VideoCodec,
    pub rate_control:uu_media::encoder::RateControl,
    pub source: CaptureSource,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub encoder: EncoderPreference,
    pub session_limit: Option<Duration>,
    pub allow_input: bool,
    pub audio: Option<AudioSource>,
    pub clipboard: Option<Arc<crate::clipboard::Clipboard>>,
}
impl From<&HostConfig> for SharingConfig {
    fn from(c:&HostConfig)->Self {Self{encoder_tuning:c.encoder_tuning,session:c.session.clone(),video_policy:c.video_policy.clone(),codec:c.codec,rate_control:c.rate_control,source:c.source.clone(),fps:c.fps,bitrate_kbps:c.bitrate_kbps,encoder:c.encoder,
        session_limit:c.session_limit,allow_input:c.allow_input,audio:c.audio,clipboard:c.clipboard.clone()}}
}
impl From<HostConfig> for SharingConfig {fn from(c:HostConfig)->Self{Self::from(&c)}}
impl SharingConfig {
    pub fn validate(&self) -> Result<()> {
        self.encoder_tuning.validate()?;
        if let Some(policy)=&self.video_policy {policy.validate()?;}
        ensure!((1..=crate::native_quality::MAX_FPS).contains(&self.fps) && (64..=crate::native_quality::MAX_BITRATE_KBPS).contains(&self.bitrate_kbps),
            "native frame rate or bitrate exceeds the encoder interface range");
        let peak=self.rate_control.peak(self.bitrate_kbps);
        ensure!(peak>=self.bitrate_kbps && peak<=2_000_000,"{}", uu_i18n::format!("VBR 峰值超出编码接口范围"));
        ensure!(self.encoder!=EncoderPreference::Software || (self.codec==VideoCodec::H264 && self.rate_control==uu_media::encoder::RateControl::Cbr),"{}", uu_i18n::format!("所选编码格式或 VBR 需要硬件编码"));
        let monitor = matches!(self.source,CaptureSource::Primary|CaptureSource::Desktop { .. }|CaptureSource::Monitor(_));
        ensure!(!self.allow_input || monitor, "desktop input requires an explicitly shared monitor");
        ensure!(!matches!(self.audio,Some(AudioSource::System|AudioSource::SystemMuted)) || monitor, "system audio requires an explicitly shared monitor");
        Ok(())
    }
}

/// The provider must return authenticated, session-bound SDP. No capture is
/// opened until the authenticated offer and direct-only candidates are checked.
pub async fn serve_direct(signaling: &mut dyn SessionSignaling, ice: &crate::direct_ice::InternetIce,
    config: SharingConfig, stop: watch::Receiver<bool>, status: Option<watch::Sender<HostStatus>>) -> Result<HostReport> {
    serve_direct_with_authority(signaling, ice, config, stop, status, Arc::default()).await
}
pub(crate) async fn serve_direct_with_authority(signaling: &mut dyn SessionSignaling, ice: &crate::direct_ice::InternetIce,
    config: SharingConfig, stop: watch::Receiver<bool>, status: Option<watch::Sender<HostStatus>>, authority: Arc<crate::input_ownership::Authority>) -> Result<HostReport> {
    let _clipboard=ClipboardLifetime(config.clipboard.clone());
    config.validate()?;
    let displays=crate::native_displays::Host::for_source(&config.source);
    let virtuals=crate::native_virtual_display::Lifetime::new(config.session.clone(),displays.is_some());
    let mut report=HostReport::default();
    let started=Instant::now();
    let result=async {loop {
        let mut current=config.clone();
        if let Some(limit)=config.session_limit {if started.elapsed()>=limit{return Ok(report);}current.session_limit=Some(limit.saturating_sub(started.elapsed()));}
        let mut peer=NativePeer::new_direct(ice,None,true).await?;
        let result=serve_peer(&mut peer,signaling,current,stop.clone(),status.clone(),displays.clone(),authority.clone(),virtuals.host()).await;
        peer.close().await;
        report.merge(result?);
        if *stop.borrow() || !displays.as_ref().is_some_and(|d|d.switching()){return Ok(report);}
    }}.await;
    virtuals.shutdown().await;
    result
}

pub async fn view_direct(signaling: &mut dyn SessionSignaling, ice: &crate::direct_ice::InternetIce,
    frames: FrameSender, stats: Arc<MediaStats>, mut stop: watch::Receiver<bool>,
    mut input: Option<crate::native_input::NativeInputReceiver>) -> Result<()> {
    let _lifetime=ViewerLifetime(stats.clone());
    stats.capabilities.set(0);
    stats.native_input_available.store(false, Ordering::Release);
    tokio::select! {_=crate::native_media::receive_codecs(&stats)=>{},_=cancelled(&mut stop)=>return Ok(())}
    let result=loop {
        let frames=frames.renew();
        stats.native_media_epoch.store(frames.generation(),Ordering::Release);
        let mut peer = NativePeer::new_direct(ice, Some(stats.clone()), false).await?;
        let result = tokio::select! {
            result=receive_session(&mut peer,signaling,frames,stats.clone(),input)=>result,
            _=cancelled(&mut stop)=>{peer.diagnostics.exit("stop_requested");stats.desktop_lock.ending().await;Ok(ViewOutcome::Ended)},
        };
        peer.diagnostics.exit(match &result {Ok(ViewOutcome::Switch(_))=>"display_switch",Ok(_)=>"session_ended",Err(_)=>"session_error"});
        peer.close().await;
        match result {Ok(ViewOutcome::Switch(receiver))=>input=receiver,other=>break other.map(|_|())}
    };
    result
}
#[derive(Debug, Default)]
pub struct HostReport {
    pub encoder: String,
    pub captured: u64,
    pub sent: u64,
    pub bytes: u64,
    /// Local producer timings, independent of network/decoder latency.
    pub producer_ms: u64,
    pub capture_us: u64,
    pub encode_us: u64,
    pub backpressure_us: u64,
    /// Bounded final observations for the most recent media epoch.
    pub frame_trace: Option<crate::frame_trace::Report>,
    pub input_events: u64,
    pub input_errors: u64,
    pub audio_packets:u64,
    pub audio_bytes:u64,
    pub audio_errors:u64,
    pub audio_queue_drops:u64,
}

impl HostReport {
    fn update_producer(&mut self, stats: capture_worker::Statistics) {
        self.encoder = stats.encoder;
        self.captured = stats.captured;
        self.producer_ms = stats.producer_ms;
        self.capture_us = stats.capture_us;
        self.encode_us = stats.encode_us;
        self.backpressure_us = stats.backpressure_us;
    }

    fn merge(&mut self,other:Self){
        self.encoder=other.encoder;
        self.frame_trace=other.frame_trace;
        self.captured+=other.captured;self.sent+=other.sent;self.bytes+=other.bytes;
        self.producer_ms+=other.producer_ms;self.capture_us+=other.capture_us;self.encode_us+=other.encode_us;self.backpressure_us+=other.backpressure_us;
        self.input_events+=other.input_events;self.input_errors+=other.input_errors;
        self.audio_packets+=other.audio_packets;self.audio_bytes+=other.audio_bytes;self.audio_errors+=other.audio_errors;self.audio_queue_drops+=other.audio_queue_drops;
    }
}

struct ViewerLifetime(Arc<MediaStats>);
impl Drop for ViewerLifetime {
    fn drop(&mut self){
        self.0.native_cursor.reset(false);
        self.0.native_media_retired.store(true,Ordering::Release);
        self.0.video_e2e.begin(self.0.native_media_epoch.load(Ordering::Acquire),false);
        self.0.control_open.store(0,Ordering::Release);
        self.0.host_admin.disconnect();
        self.0.capabilities.enable(crate::capabilities::Capability::Input,false);
        self.0.native_input_available.store(false,Ordering::Release);
        self.0.native_text_supported.store(false,Ordering::Release);
        self.0.audio.stop();crate::native_clipboard::stop(&self.0.clipboard);
        self.0.capabilities.enable(crate::capabilities::Capability::Audio,false);
        self.0.capabilities.enable(crate::capabilities::Capability::Quality,false);
    }
}

pub(crate) struct ClipboardLifetime(pub(crate) Option<Arc<crate::clipboard::Clipboard>>);
impl Drop for ClipboardLifetime {fn drop(&mut self){if let Some(c)=&self.0{crate::native_clipboard::stop(c);}}}

async fn cancelled(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow_and_update() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// A blocking platform preparation cannot be aborted by dropping its handle.
/// Keep it inside the connection's lifetime until it releases capture/device
/// resources, including when the viewer disconnects during encoder startup.
async fn owned_preparation<T: Send + 'static>(
    mut task: tokio::task::JoinHandle<Result<T>>,
    cancelled: Arc<AtomicBool>,
    interrupted: impl std::future::Future<Output = ()>,
) -> Result<Option<T>> {
    tokio::select! {
        result=&mut task => Ok(Some(result??)),
        _=interrupted => {
            cancelled.store(true, Ordering::Release);
            // Do not release the host lease while an accepted open still owns
            // a DXGI output. Its result is discarded only after real cleanup.
            drop(task.await);
            Ok(None)
        }
    }
}

/// Serve one invited controller, then close. A fresh invocation makes a fresh invitation.
pub async fn serve(config: HostConfig, stop: watch::Receiver<bool>) -> Result<HostReport> {
    serve_with_status(config, stop, None).await
}

pub async fn serve_with_status(config: HostConfig, stop: watch::Receiver<bool>, status: Option<watch::Sender<HostStatus>>) -> Result<HostReport> {
    serve_with_authority(config, stop, status, Arc::default()).await
}
pub(crate) async fn serve_with_authority(config: HostConfig, mut stop: watch::Receiver<bool>, status: Option<watch::Sender<HostStatus>>, authority: Arc<crate::input_ownership::Authority>) -> Result<HostReport> {
    let _clipboard=ClipboardLifetime(config.clipboard.clone());
    ensure!(
        !config.bind.ip().is_unspecified() && !config.bind.ip().is_multicast(),
        "choose a concrete native host interface"
    );
    SharingConfig::from(&config).validate()?;
    let listener = if config.bind.port() == 0 {
        crate::stream_ports::tcp(config.bind.ip())
    } else {
        crate::listen_socket::tcp(config.bind)
    }
        .context("cannot bind native signaling listener")?;
    let address = listener.local_addr()?;
    let credentials = HostCredentials::new(address, config.invitation_lifetime)?;
    let _published = credentials.invitation().publish_new(&config.invitation_file)?;
    progress(&status, HostStatus::Waiting { address, expires_at: credentials.invitation().expires_at() });
    tracing::info!(%address,input_allowed=config.allow_input,"native host waiting for an invited controller");
    let socket = tokio::select! {
        _=cancelled(&mut stop)=>return Ok(HostReport::default()),
        result=timeout(config.invitation_lifetime,async{
            loop {
                let (socket,_)=listener.accept().await?;
                match credentials.accept(socket).await {Ok(socket)=>return Ok::<_,anyhow::Error>(socket),Err(_)=>tracing::debug!("native pairing attempt rejected")}
            }
        })=>result.context("native invitation expired before a controller paired")??,
    };
    drop(listener);
    progress(&status, HostStatus::Preparing);
    host_session(socket, config.into(), stop, status, authority).await
}

fn elapsed_us(started: Instant) -> u64 {
    started.elapsed().as_micros().min(u64::MAX as u128) as u64
}

pub(crate) async fn host_session(
    stream: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    config: SharingConfig,
    stop: watch::Receiver<bool>,
    status: Option<watch::Sender<HostStatus>>,
    authority: Arc<crate::input_ownership::Authority>,
) -> Result<HostReport> {
    let local_ip = stream.get_ref().0.local_addr()?.ip();
    let peer_ip = stream.get_ref().0.peer_addr()?.ip();
    let displays=crate::native_displays::Host::for_source(&config.source);
    let virtuals=crate::native_virtual_display::Lifetime::new(config.session.clone(),displays.is_some());
    let mut signaling = TlsSignaling { stream, peer: peer_ip };
    let mut report=HostReport::default();
    let started=Instant::now();
    let result=async {loop {
        let mut current=config.clone();
        if let Some(limit)=config.session_limit {if started.elapsed()>=limit{break Ok(report);}current.session_limit=Some(limit.saturating_sub(started.elapsed()));}
        let mut peer=NativePeer::new(local_ip,None,true).await?;
        let result=serve_peer(&mut peer,&mut signaling,current,stop.clone(),status.clone(),displays.clone(),authority.clone(),virtuals.host()).await;
        peer.close().await;
        match result {Ok(current)=>report.merge(current),Err(error)=>break Err(error)}
        if *stop.borrow() || !displays.as_ref().is_some_and(|d|d.switching()){break Ok(report);}
    }}.await;
    let _ = signaling.stream.shutdown().await;
    virtuals.shutdown().await;
    result
}

async fn serve_peer(peer: &mut NativePeer, signaling: &mut dyn SessionSignaling, config: SharingConfig,
    mut stop: watch::Receiver<bool>, status: Option<watch::Sender<HostStatus>>,displays:Option<Arc<crate::native_displays::Host>>,authority:Arc<crate::input_ownership::Authority>,virtuals:Option<Arc<crate::native_virtual_display::Host>>) -> Result<HostReport> {
    let message = tokio::select! {result=signaling.receive()=>result?,_=cancelled(&mut stop)=>return Ok(HostReport::default())};
    let offer: Offer = serde_json::from_value(message).map_err(|_| anyhow::anyhow!("invalid native offer"))?;
    ensure!(offer.version == 1, "unsupported native protocol version");
    progress(&status,HostStatus::Preparing);
    let mut answered=false;
    let result=send_video(peer,signaling,config,stop,offer,status,displays,&mut answered,authority,virtuals).await;
    if let Err(error)=&result {
        tracing::warn!(error=%format!("{error:#}"),answered,"native media session failed");
        if !answered {
            let reason=format!("{error:#}").chars().map(|c|if c.is_control(){' '}else{c}).take(512).collect::<String>();
            let mut reply = serde_json::json!({"version": 1, "preparation_error": reason});
            if let Some(alternative) = error.downcast_ref::<crate::virtual_display::RefreshAlternative>() {
                reply["display_refresh_alternative"] = serde_json::json!(alternative);
            }
            let _ = timeout(Duration::from_secs(1), signaling.send(reply)).await;
        }
    }
    peer.diagnostics.exit(if result.is_err() {"media_error"} else {"session_ended"});
    result
}

fn codec_rank(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::Av1 => 0,
        VideoCodec::Hevc => 1,
        VideoCodec::H264 => 2,
        VideoCodec::Pyrowave=>3,
    }
}

fn ordered_codecs(codecs: &[VideoCodec]) -> Vec<VideoCodec> {
    let mut values = codecs.to_vec();
    values.sort_by_key(|codec| codec_rank(*codec));
    values.dedup();
    values
}

fn codec_choices(allowed:&[VideoCodec],host:Option<VideoCodec>,client:Option<VideoCodec>,fallback:bool)->Result<Vec<VideoCodec>> {
    if let Some(codec)=client.or(host) {
        ensure!(allowed.contains(&codec),"{}", uu_i18n::format!("主机未允许 {:?} 编码，请选择允许的格式",codec));
        let mut choices=vec![codec];
        if fallback&&codec!=VideoCodec::Pyrowave {choices.extend(ordered_codecs(allowed).into_iter().filter(|c|*c!=codec&&*c!=VideoCodec::Pyrowave));}
        Ok(choices)
    } else {
        Ok(ordered_codecs(allowed).into_iter().filter(|c|*c!=VideoCodec::Pyrowave).collect())
    }
}

async fn send_video(
    peer: &mut NativePeer,
    stream: &mut dyn SessionSignaling,
    mut config: SharingConfig,
    mut stop: watch::Receiver<bool>,
    offer: Offer,
    status: Option<watch::Sender<HostStatus>>,
    displays:Option<Arc<crate::native_displays::Host>>,
    answered:&mut bool,
    authority: Arc<crate::input_ownership::Authority>,
    virtuals:Option<Arc<crate::native_virtual_display::Host>>,
) -> Result<HostReport> {
    let refresh = Arc::new(AtomicBool::new(false));
    let preparation_started=Instant::now();
    let share = config.session.as_ref().and_then(|session| session.browser_share.as_ref());
    let dynamic=share.is_none() && crate::native_quality::runtime_requested(&offer.sdp)?;
    let rate_request:Option<crate::native_quality::RateRequest>=if share.is_none() {
        crate::native_quality::get(&offer.sdp,crate::native_quality::RATE_ATTRIBUTE)?
    } else { None };
    let default_rate=crate::native_quality::RateMode::from_encoder(config.rate_control);
    if let Some(mode)=rate_request.and_then(|r|r.selection).filter(|_|config.video_policy.is_some()) {
        config.rate_control=mode.encoder(config.bitrate_kbps);
    }
    let request=if share.is_none() { crate::native_quality::Request::read(&offer.sdp)? } else { None };
    let fallback=config.video_policy.is_some()&&crate::native_quality::get::<bool>(&offer.sdp,crate::native_quality::FALLBACK_REQUEST)?.unwrap_or(false);
    let policy=config.video_policy.clone();
    let request=if policy.is_some(){request}else{None};
    if let Some(request)=&request {
        config.fps=if dynamic {request.fps}else{request.fps.min(60)};
        config.bitrate_kbps=request.bitrate_kbps.unwrap_or(config.bitrate_kbps);
        if let uu_media::encoder::RateControl::Vbr{peak_kbps}=config.rate_control {
            config.rate_control=uu_media::encoder::RateControl::Vbr{peak_kbps:peak_kbps.max(config.bitrate_kbps)};
        }
    }
    let allowed=policy.as_ref().map(|p|p.codecs.clone()).unwrap_or_else(||vec![config.codec]);
    let host_codec=policy.as_ref().map_or(Some(config.codec),|p|p.preferred_codec);
    let mut choices=codec_choices(&allowed,host_codec,request.as_ref().and_then(|r|r.codec),fallback)?;
    choices.retain(|codec|crate::native_media::offers_codec(&offer.sdp,*codec));
    ensure!(!choices.is_empty(),"{}", uu_i18n::format!("两端没有共同可用的视频编码，请检查主机编码设置和客户端解码支持"));
    let hdr_codecs=crate::native_color::capture_codecs(&offer.sdp,&choices)?;
    let enhance_offer=if share.is_none() { crate::video_enhance::Offer::read(&offer.sdp)? } else { None };
    let audio_mode=if config.audio.is_some(){crate::native_media::offered_audio(&offer.sdp)?}else{None};
    let clipboard_images=crate::native_clipboard::images_offered(&offer.sdp);
    let typed_gamepads=crate::native_gamepad::typed_offered(&offer.sdp);
    let frame_trace=crate::frame_trace::offered(&offer.sdp);
    let video_e2e=crate::video_e2e::offered(&offer.sdp);
    let web_text = crate::native_quality::get::<bool>(&offer.sdp, crate::native_control::WEB_TEXT_ATTRIBUTE)?.unwrap_or(false);
    let mut initial_request=crate::native_displays::InitialRequest::read(&offer.sdp)?;
    let exact = crate::native_displays::ExpectedMode::read(&offer.sdp, &mut initial_request)?;
    ensure!(exact.is_none() || (cfg!(windows) && displays.is_some() && share.is_none() && config.session.as_ref().is_some_and(|s|s.session_id.is_some())),
        "{}", uu_i18n::text("被控端当前共享范围不支持精确显示器模式"));
    ensure!(exact.is_none() || initial_request.is_some() || displays.as_ref().is_some_and(|host| !host.first_offer()),
        "{}", uu_i18n::text("精确显示模式与初选请求冲突"));
    let clone_temporary = matches!(&exact,Some(crate::native_displays::ExpectedMode::Temporary));
    let preferred_initial = if initial_request.is_none() && displays.is_some() {
        crate::native_displays::preferred_initial_source(&offer.sdp)?
    } else {
        None
    };
    let initial_supported=displays.is_some() && !uses_desktop_portal();
    let mode_renewal = initial_supported && crate::native_displays::mode_renewal_offered(&offer.sdp)?;
    let mut renewal = if initial_supported && share.is_none() && config.allow_input
        && crate::native_quality::get::<bool>(&offer.sdp, native_signaling::CONTROL_RENEWAL)? == Some(true) {
        stream.control_renewals().map(|rx| (uuid::Uuid::new_v4(), rx))
    } else { None };
    let display_lifetime=virtuals.clone();
    let virtuals=virtuals.filter(|_|crate::native_virtual_display::offered(&offer.sdp));
    let cursor_requested=crate::native_cursor::offered(&offer.sdp)?;
    match stream.lan_peer() {
        Some(ip) => peer.remote(offer.sdp, ip).await?,
        None => peer.remote_direct(offer.sdp).await?,
    }
    // Authentication and a valid media offer precede capture access.
    // A new virtual view cannot first duplicate the parent's physical output:
    // Windows permits one duplication of each output per host process.
    let initial_reply=if let Some(displays)=&displays {
        let displays=displays.clone();
        let virtuals=virtuals.clone();
        let lifetime=display_lifetime.clone();
        let allow_headless=displays.first_offer() && !*stop.borrow();
        let request=initial_request.filter(|request| initial_supported || request.virtual_spec().is_some());
        let (source,reply)=tokio::task::spawn_blocking(move||->Result<_> {
            crate::virtual_display::Manager::shared().wait_layout_change();
            let Some(request)=request else {
                let select = |headless: Option<&str>| match headless {
                    Some(source) => displays.prepare_initial_source(source),
                    None => displays.prepare(preferred_initial.as_deref()),
                };
                let source = match lifetime {
                    Some(host) => host.select_source(allow_headless, select)?,
                    None => select(None)?,
                };
                return Ok((source, None));
            };
            ensure!(initial_supported,"initial virtual displays require an enumerable desktop source");
            let (source,created)=match &request {
                crate::native_displays::InitialRequest::Existing{..} => {
                    let source = match lifetime {
                        Some(host) => host.select_source(false, |_| displays.prepare_initial(&request))?,
                        None => displays.prepare_initial(&request)?,
                    };
                    (source, None)
                }
                crate::native_displays::InitialRequest::Virtual{spec}|crate::native_displays::InitialRequest::VirtualPersistent{spec}=>{
                    let host=virtuals.context("initial virtual displays require management permission and an updated host")?;
                    use crate::virtual_display::SessionDisplayLifetime as Lifetime;
                    let lifetime = if clone_temporary {Lifetime::Transient} else if request.virtual_spec().unwrap().1 {Lifetime::Persistent} else {Lifetime::Temporary};
                    let display=host.prepare_initial_with_lifetime(*spec,lifetime)?;
                    (host.select_source(false, |_| displays.prepare_initial_source(&display.source))?,Some(display))
                },
            };
            let catalog=displays.catalog();
            let reply=crate::native_displays::InitialReply::from_catalog(request,&catalog,created)?;
            Ok((source,Some(reply)))
        }).await??;
        config.source=source;
        reply
    } else {
        ensure!(!initial_request.as_ref().is_some_and(|r|r.virtual_spec().is_some()),"initial virtual displays require a desktop host");
        None
    };
    // Accepted display mutations must finish before the outer connection
    // lifetime cleans up its leases, even if the viewer closes during setup.
    if *stop.borrow() {return Ok(HostReport::default());}
    let (fps,kbps,preference,rate_control)=(config.fps,config.bitrate_kbps,config.encoder,config.rate_control);
    let bounds=share.and_then(|profile| profile.bounds).or_else(|| request.as_ref().and_then(|r|r.bounds));
    let automatic=request.as_ref().is_some_and(|r|r.bitrate_kbps.is_none());
    let requested_codec=request.as_ref().and_then(|r|r.codec);
    struct CancelCaptureOpen(Arc<AtomicBool>);
    impl Drop for CancelCaptureOpen { fn drop(&mut self) { self.0.store(true, Ordering::Release); } }
    let capture_cancel = CancelCaptureOpen(Arc::new(AtomicBool::new(false)));
    let capture_options = uu_capture::OpenOptions { hdr:!hdr_codecs.is_empty(),allow_input: config.allow_input, fps, cancelled:capture_cancel.0.clone() };
    let cancel_open = capture_cancel.0.clone();
    let enhance_offer_bg = enhance_offer.clone();
    let preparation=tokio::task::spawn_blocking(move || -> Result<_> {
            let started=Instant::now();
            #[cfg(windows)]
            let mut capture=crate::shared_capture::open_with_options(&config.source,capture_options)?;
            #[cfg(not(windows))]
            let mut capture=uu_capture::open_with_options(&config.source,capture_options)?;
            ensure!(!cancel_open.load(Ordering::Acquire),"capture preparation cancelled");
            capture.set_frame_rate(fps)?;
            let mut capture=uu_capture::scale::bounded(capture,bounds);
            let separate=crate::capture_overlap::separate_from_env()?;
            crate::capture_overlap::prepare_device(capture.as_mut(),crate::capture_overlap::requested_from_env()?,separate)?;
            let (width,height)=capture.resolution();validate_video(width,height,fps)?;
            let source_metadata=capture.hdr_metadata();
            let host_vendor_id=uu_media::d3d11_frame::primary_gpu_vendor_id();
            let source_hdr=source_metadata.is_some();
            let host_plan=enhance_offer_bg.as_ref().map(|offer| {
                crate::video_enhance::resolve_host_plan(offer,host_vendor_id,source_hdr,!hdr_codecs.is_empty())
            }).unwrap_or_default();
            if host_plan.sr_active || host_plan.host_frame_gen.is_some() {
                let (sr_file, vfi_file) = enhance_offer_bg
                    .as_ref()
                    .map(|o| (o.config.super_resolution.sr_model_file.as_str(), o.config.frame_gen.vfi_model_file.as_str()))
                    .unwrap_or(("", ""));
                crate::ai_models::sync_to_native_engine(&crate::ai_models::ai_root(), sr_file, vfi_file);
            }
            let mut encoder_tuning=config.encoder_tuning;
            encoder_tuning.enhance=host_plan.enhance;
            let settings=|codec,hdr:bool| {
                // A fallback must use its own codec's target, not the first
                // candidate's lower bitrate. This also covers HDR/SDR retries.
                let bitrate_kbps=if automatic {crate::bitrate::recommended_kbps(width,height,fps,codec)}else{kbps};
                let rate_control=match rate_control {uu_media::encoder::RateControl::Cbr=>rate_control,_=>uu_media::encoder::RateControl::Vbr{peak_kbps:bitrate_kbps.saturating_mul(2)}};
                let mut tuning=encoder_tuning;
                if !hdr { tuning.enhance.auto_hdr_method=0; }
                let effective_source_hdr=source_metadata.or_else(|| {
                    (hdr && tuning.enhance.auto_hdr_method!=0).then(|| crate::video_enhance::synthesized_auto_hdr_metadata(tuning.enhance.auto_hdr_peak_nits))
                });
                uu_media::encoder::Settings {hdr,source_hdr:effective_source_hdr,tuning,codec,rate_control,width,height,fps,bitrate_kbps,preference}
            };
            let capture_us=elapsed_us(started);let started=Instant::now();
            let want_hdr=source_hdr || host_plan.request_hdr_encode;
            let attempts=choices.iter().copied().filter(|c|want_hdr&&hdr_codecs.contains(c)).map(|c|(c,true))
                .chain(choices.iter().copied().map(|c|(c,false))).collect::<Vec<_>>();
            let (encoder,encoder_settings)=encoder_startup::select(capture.as_mut(),&attempts,settings,fallback&&requested_codec!=Some(VideoCodec::Pyrowave),&cancel_open)
                .map_err(|error| {
                    if error.is::<uu_capture::CaptureError>() {
                        tracing::warn!(%error,"native desktop capture preparation failed");
                        return error;
                    }
                    tracing::warn!(%error,"requested host encoders are unavailable");
                    anyhow::anyhow!("{}",uu_i18n::format!("无法启动视频编码（{}）。可用格式均已尝试，请降低分辨率或帧率，或关闭一路串流后重试；详细原因见主机日志。",choices.iter().map(|c|format!("{c:?}")).collect::<Vec<_>>().join(" / ")))
                })?;
            let codec=encoder_settings.codec;
            anyhow::ensure!(!separate || encoder.backend_name().starts_with("amf"),"separate encode device requires native AMF; selected backend refused");
            let encoder_us=elapsed_us(started);
            // This reply describes the format initialized for this connection.
            // Probing unrelated encoders here delayed even explicit H.264
            // sessions by seconds. A later codec request performs its own
            // initialization against the same host allowlist.
            let available=vec![codec];
            let startup=crate::native_quality::Startup{capture_us,encoder_us,other_encoders_us:0,..Default::default()};
            Ok((capture,encoder,codec,available,encoder_settings,startup,host_vendor_id,host_plan))
        });
    let interrupted=async {tokio::select!{_=cancelled(&mut stop)=>{},_=stream.disconnected()=>{}}};
    let Some((capture,encoder,codec,available,encoder_settings,mut startup,host_vendor_id,host_plan))=
        owned_preparation(preparation,capture_cancel.0.clone(),interrupted).await?
        else{return Ok(HostReport::default());};
    config.codec=codec;
    config.bitrate_kbps=encoder_settings.bitrate_kbps;
    let mut permissions=config.session.as_ref().map_or(crate::device_trust::Permissions::CONTROL,|s|s.permissions);
    if config.session.as_ref().is_some_and(|session|session.session_id.as_ref().is_some_and(|id|session.access.sessions.guest(id))) {
        let mut details=permissions.details();details.clipboard=false;details.file_transfer=false;details.port_forward=false;
        permissions=permissions.with_details(details);
    }
    if !permissions.details().clipboard {config.clipboard=None;}
    let mut track=peer.sender_for_color(refresh.clone(),codec,encoder_settings.hdr).await?;
    let mut audio_sender=if let Some(red)=audio_mode {Some(peer.audio_sender(red).await?)}else{None};
    let (width,height)=capture.resolution();
    validate_video(width,height,config.fps)?;
    let exact_reply = if let Some(expected) = exact {
        let mapping = capture.desktop_mapping().context(uu_i18n::text("无法验证所采显示器的身份"))?;
        let catalog = displays.as_ref().context(uu_i18n::text("缺少已授权显示器目录"))?.catalog();
        let initial = initial_reply.clone();
        Some(tokio::task::spawn_blocking(move || expected.confirm_capture(&catalog,&mapping,initial.as_ref())).await??)
    } else {None};
    let controls=tokio::select! {
        controls=crate::native_control::HostControl::with_injector(config.allow_input,capture.desktop_rect(),config.clipboard.clone(),capture.input_injector(),authority)=>controls,
        _=cancelled(&mut stop)=>return Ok(HostReport::default()),
    };
    controls.follow_desktop_mapping(capture.desktop_mapping());
    peer.diagnostics.input_source(&controls);
    controls.set_permissions(permissions);
    controls.file_transfer_tcp(!peer.embedded_tailnet);
    controls.clipboard_images(clipboard_images);
    controls.gamepad_types(typed_gamepads);
    controls.frame_trace(frame_trace);
    controls.video_e2e(video_e2e);
    controls.set_session(config.session.clone());
    if let Some(session)=&config.session {
        if let Some(id)=&session.session_id {
            session.access.sessions.attach_control(id,controls.clone());
        }
    }
    let cursor=capture.cursor().filter(|_|cursor_requested);
    let cursor_available=cursor.is_some();
    controls.set_cursor(cursor);
    if let Some(displays)=&displays {displays.dimensions(width,height);}
    controls.set_displays(displays.clone());
    let web_text = controls.negotiate_web_text(web_text);
    let virtuals_available=virtuals.is_some()&&config.session.as_ref().is_some_and(crate::native_virtual_display::Host::permitted);
    controls.set_virtual_displays(virtuals.filter(|_|virtuals_available));
    controls.attach(&peer.pc,peer.tasks.clone());
    let ice_started=Instant::now();
    let mut description=peer.description(false).await?;
    if web_text { crate::native_quality::put(&mut description, crate::native_control::WEB_TEXT_ATTRIBUTE, &true)?; }
    if let Some(displays)=&displays {displays.add_names(&mut description)?;}
    if initial_supported {crate::native_displays::advertise_initial(&mut description)?;}
    if mode_renewal {crate::native_displays::advertise_mode_renewal(&mut description)?;}
    if let Some((id, _)) = &renewal {
        crate::native_quality::put(&mut description, native_signaling::CONTROL_RENEWAL, id)?;
    }
    if let Some(reply)=&initial_reply {reply.add(&mut description)?;}
    if let Some(mode) = exact_reply {mode.add(&mut description)?;}
    if cursor_available {crate::native_cursor::advertise(&mut description)?;}
    if frame_trace && controls.timing().trace.enabled() {crate::frame_trace::advertise(&mut description);}
    if video_e2e {crate::video_e2e::advertise(&mut description);}
    if virtuals_available {crate::native_virtual_display::advertise(&mut description);}
    crate::native_virtual_display::advertise_status(&mut description,display_lifetime.is_some(),virtuals_available);
    startup.ice_us=elapsed_us(ice_started);startup.total_us=elapsed_us(preparation_started);
    startup.add(&mut description)?;
    if encoder_settings.hdr {
        let metadata=capture.hdr_metadata().or(encoder_settings.source_hdr).context("HDR capture metadata disappeared")?;
        crate::native_color::Response{codec,metadata}.add(&mut description)?;
    }
    if enhance_offer.is_some() {
        let active_auto_hdr=encoder_settings.hdr && encoder_settings.tuning.enhance.auto_hdr_method!=0;
        let active_sr=encoder_settings.tuning.enhance.sr_method!=0;
        crate::video_enhance::Answer {
            host_vendor_id,
            host_sr_active: active_sr,
            host_auto_hdr_active: active_auto_hdr,
            host_frame_gen_active: host_plan.host_frame_gen.is_some(),
            host_sr_method: if active_sr { encoder_settings.tuning.enhance.sr_method } else { 0 },
            host_auto_hdr_method: if active_auto_hdr { encoder_settings.tuning.enhance.auto_hdr_method } else { 0 },
        }.add(&mut description)?;
    }
    if clipboard_images {crate::native_clipboard::advertise(&mut description);}
    if typed_gamepads {crate::native_gamepad::advertise(&mut description);}
    if config.video_policy.is_some() {
        crate::native_quality::Response{dynamic,codecs:available,max_fps:if dynamic{crate::native_quality::MAX_FPS}else{60},max_bitrate_kbps:if dynamic{crate::native_quality::MAX_BITRATE_KBPS}else{100_000}}.add(&mut description)?;
        if rate_request.is_some() {
            crate::native_quality::put(&mut description,crate::native_quality::RATE_ATTRIBUTE,&crate::native_quality::RateResponse{default:default_rate,applied:crate::native_quality::RateMode::from_encoder(encoder_settings.rate_control)})?;
        }
        let requested_rate=rate_request.and_then(|r|r.selection);
        let applied_rate=crate::native_quality::RateMode::from_encoder(encoder_settings.rate_control);
        if fallback&&(requested_codec.is_some_and(|requested|requested!=codec)||requested_rate.is_some_and(|requested|requested!=applied_rate)) {
            crate::native_quality::put(&mut description,crate::native_quality::FALLBACK_RESPONSE,&crate::native_quality::Fallback{requested_codec,applied_codec:codec,requested_rate,applied_rate})?;
        }
    }
    let answer = Answer {
        codec:config.codec,
        version: 1,
        sdp: description,
        width,
        height,
        fps: config.fps,
        bitrate_kbps: config.bitrate_kbps,
        view_only: true,
    };
    stream.send(serde_json::to_value(&answer)?).await?;
    *answered=true;
    let connected=tokio::select! {result=peer.connected()=>Some(result),_=cancelled(&mut stop)=>None};
    match connected {
        Some(Ok(()))=>{},
        Some(Err(error))=>{controls.stop().await;return Err(error);},
        None=>{controls.stop().await;return Ok(HostReport::default());},
    }
    use crate::stream_performance::MediaPath;
    let media_path = if stream.lan_peer().is_none() {
        match peer.direct_path().await {
            Ok(path) => path["direct"].as_bool().map(|direct| if direct { MediaPath::Direct } else { MediaPath::Relay }),
            Err(error) => { controls.stop().await; return Err(error); }
        }
    } else { Some(MediaPath::Direct) };
    if let Some(context) = &config.session {
        if let Some(id) = &context.session_id { context.access.sessions.connected(id); }
    }
    let mut producer = CaptureWorker::start_with_frame_gen(capture, encoder_settings, refresh, encoder, controls.timing(), host_plan.host_frame_gen);
    peer.diagnostics.capture_counter(&producer.captured,&producer.progress);
    let recording = config.session.as_ref()
        .and_then(|session| session.access.sessions.performance(session.session_id.as_deref()?));
    if let Some(recording) = recording {
        let screen = displays.as_ref().and_then(|displays| displays.catalog().selected()
            .map(|screen| screen.display_name.chars().take(128).collect()));
        let epoch = host_performance::Epoch::start(recording, controls.timing(), producer.captured.clone(),
            track.ssrc(), producer.encoder.clone(), producer.quality_state.clone(), media_path, screen);
        let _ = peer.diagnostics.performance.set(epoch);
    }
    peer.diagnostics.record(serde_json::json!({"event":"native_media_started","width":width,"height":height,"fps":config.fps,"codec":codec}));
    if dynamic || config.session.is_some() {controls.set_quality(producer.quality.clone());}
    controls.set_quality_state(producer.quality_state.clone());
    let mut encoder_label=producer.encoder.borrow().clone();
    let mut encoder_state=Some(producer.encoder.clone());
    let mut audio_label=if config.audio.is_none(){String::new()}else if audio_sender.is_none(){uu_i18n::text("控制端未接收声音").into()}else{uu_i18n::text("声音准备中").into()};
    let (mut audio_worker,mut audio_frames,mut audio_state)=if let Some(source)=config.audio.filter(|_|audio_sender.is_some()) {
        match crate::native_audio::Worker::start(source) {
            Ok((worker,frames,state))=>(Some(worker),Some(frames),Some(state)),
            Err(error)=>{audio_label=uu_i18n::format!("声音不可用：{error}");(None,None,None)},
        }
    }else{(None,None,None)};
    progress(&status, HostStatus::Streaming { width, height, fps: config.fps, audio:audio_label.clone(),encoder:encoder_label.clone() });
    let mut report = HostReport::default();
    let deadline = async {
        if let Some(limit) = config.session_limit {
            tokio::time::sleep(limit).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(deadline);
    let active = async {
        loop {
            tokio::select! {
                changed=producer.quality_state.changed()=>{
                    if changed.is_ok() {
                        let settings=*producer.quality_state.borrow_and_update();
                        config.fps=settings.fps;config.bitrate_kbps=settings.bitrate_kbps;
                        progress(&status,HostStatus::Streaming{width,height,fps:config.fps,audio:audio_label.clone(),encoder:encoder_label.clone()});
                    }
                },
                _ = cancelled(&mut stop) => {peer.diagnostics.exit("stop_requested");break;},
                _ = &mut deadline => {peer.diagnostics.exit("session_limit");break;},
                // A source renewal sends its next Offer on this same signaling
                // stream. Never race a disconnect read against that Offer.
                _ = stream.disconnected(), if displays.is_none() => {peer.diagnostics.exit("signaling_closed");break;},
                requested = native_signaling::wait_for_renewal(&mut renewal) => {
                    let Some(id) = requested else {peer.diagnostics.exit("signaling_closed");break;};
                    if *stop.borrow() {peer.diagnostics.exit("stop_requested");break;}
                    peer.diagnostics.record(serde_json::json!({"event":"native_control_renewal","input":controls.diagnostic_state()}));
                    controls.begin_control_renewal()?;
                    peer.diagnostics.exit("control_renewal");
                    timeout(Duration::from_secs(2), stream.send(serde_json::json!({"control_renewed":id})))
                        .await.context("control renewal confirmation timed out")??;
                    break;
                },
                _ = controls.closed.notified(), if displays.is_some() => {peer.diagnostics.exit("control_closed");break;},
                _ = async {match &displays {Some(d)=>d.changed.notified().await,None=>std::future::pending().await}} => {peer.diagnostics.exit("display_switch");break;},
                changed=async {match &mut encoder_state {Some(state)=>state.changed().await,None=>std::future::pending().await}}=>{
                    if changed.is_ok() {
                        encoder_label=encoder_state.as_mut().unwrap().borrow_and_update().clone();
                        progress(&status,HostStatus::Streaming {width,height,fps:config.fps,audio:audio_label.clone(),encoder:encoder_label.clone()});
                    }else{encoder_state=None;}
                },
                changed=async {match &mut audio_state {Some(state)=>state.changed().await,None=>std::future::pending().await}}=>{
                    if changed.is_ok() {
                        let state=audio_state.as_mut().unwrap().borrow_and_update().clone();
                        audio_label=state.label();
                        progress(&status,HostStatus::Streaming {width,height,fps:config.fps,audio:audio_label.clone(),encoder:encoder_label.clone()});
                    }else{audio_state=None;}
                },
                frame=async {match &mut audio_frames {Some(frames)=>frames.recv().await,None=>std::future::pending().await}}=>{
                    if let Some(frame)=frame {
                        if frame.created.elapsed()>Duration::from_millis(100){report.audio_queue_drops+=1;continue;}
                        if let Some(sender)=&mut audio_sender {let _sending=peer.diagnostics.audio_send();match sender.send(frame).await {
                            Ok(bytes)=>{report.audio_packets+=1;report.audio_bytes+=bytes as u64;},
                            Err(error)=>{
                                report.audio_errors+=1;audio_frames=None;audio_state=None;
                                if let Some(worker)=&audio_worker{worker.request_stop();}
                                audio_label=format!("声音传输停止：{error}");
                                progress(&status,HostStatus::Streaming {width,height,fps:config.fps,audio:audio_label.clone(),encoder:encoder_label.clone()});
                            },
                        }}
                    }else{audio_frames=None;}
                },
                state = peer.states.changed() => {
                    if state.is_err() || matches!(*peer.states.borrow(), RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {
                        peer.diagnostics.exit("peer_failed_or_closed");
                        bail!("native controller disconnected");
                    }
                },
                encoded = producer.frames.recv() => {
                    if let (Some(displays), Some(Err(error))) =
                        (displays.as_ref().filter(|_| mode_renewal), &encoded)
                    {
                        if matches!(error.downcast_ref::<uu_capture::CaptureError>(), Some(uu_capture::CaptureError::DisplayModeChanged)) {
                            // Wait for any in-flight host display mutation (HDR toggle,
                            // virtual-display replace/restore) to finish staging its
                            // target source and replying before timing client confirmation.
                            let mut aborted = false;
                            tokio::select! {
                                _ = cancelled(&mut stop) => {peer.diagnostics.exit("stop_requested"); aborted = true;},
                                _ = &mut deadline => {peer.diagnostics.exit("session_limit"); aborted = true;},
                                _ = controls.closed.notified() => {peer.diagnostics.exit("control_closed"); aborted = true;},
                                _ = controls.wait_display_operation() => {},
                            }
                            if aborted {
                                break;
                            }
                            let confirmation = async {
                                controls.request_mode_renewal(displays).await?;
                                if !displays.switching() {
                                    displays.changed.notified().await;
                                }
                                Ok::<_, anyhow::Error>(())
                            };
                            tokio::select! {
                                _ = cancelled(&mut stop) => {peer.diagnostics.exit("stop_requested");break;},
                                _ = &mut deadline => {peer.diagnostics.exit("session_limit");break;},
                                _ = controls.closed.notified() => {peer.diagnostics.exit("control_closed");break;},
                                result = timeout(Duration::from_secs(5), confirmation) => {
                                    result.context(uu_i18n::text("等待客户端确认显示模式变更超时"))??;
                                }
                            }
                            peer.diagnostics.exit("display_mode_changed");
                            break;
                        }
                    }
                    let encoded = encoded.context("native capture stopped unexpectedly").and_then(|frame|frame)
                        .inspect_err(|error|peer.diagnostics.producer_failed(error))?;
                    // A retired desktop/reference generation cannot leave the
                    // encoded queue, even if it paused while encoding was blocked.
                    if !encoded.current(){producer.retired_outputs.fetch_add(1,Ordering::Relaxed);continue;}
                    producer.trace.mark(encoded.trace,crate::frame_trace::Event::Dequeue,Instant::now());
                    let bytes = encoded.data.len() as u64;
                    let sending=peer.diagnostics.video_send();
                    if producer.trace.enabled() {
                        let sent=track.frame_timed(&encoded).await.inspect_err(|_|peer.diagnostics.exit("video_send_failed"))?;
                        producer.trace.sent(encoded.trace,sent.timestamp,sent.first,sent.last,sent.last_qpc);
                    }else{track.frame(&encoded).await.inspect_err(|_|peer.diagnostics.exit("video_send_failed"))?;}
                    if let Some(timestamp)=track.last_timestamp(){producer.video_e2e.sent(encoded.source_e2e,track.ssrc(),timestamp);}
                    sending.complete();
                    report.sent += 1; report.bytes += bytes;
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    }.await;
    peer.diagnostics.finish_performance();
    controls.stop().await;
    if let Some(worker)=&mut audio_worker {
        worker.stop().await;report.audio_errors+=worker.errors.load(Ordering::Relaxed);report.audio_queue_drops+=worker.dropped.load(Ordering::Relaxed);
    }
    (report.input_events,report.input_errors)=controls.counters();
    peer.close().await;
    let stopped = producer.stop().await;
    report.update_producer(producer.statistics());
    eprintln!("{}",serde_json::json!({"event":"capture_overlap_delivery","retired_encoded_aus":producer.retired_outputs.load(Ordering::Relaxed)}));
    producer.trace.write_local_report()?;
    report.frame_trace=producer.trace.report();
    if let Some(continuous)=producer.trace.continuous_report(){crate::diagnostic_writer::stderr_json(&serde_json::json!({"event":"host_continuous_trace","report":continuous}));}
    active?;
    stopped?;
    Ok(report)
}

/// Receive an authenticated native source into the same bounded render mailbox.
pub async fn view(
    invitation: &Invitation,
    frames: FrameSender,
    stats: Arc<MediaStats>,
    stop: watch::Receiver<bool>,
) -> Result<()> {
    view_session(invitation,frames,stats,stop,None).await
}

pub async fn view_with_input(invitation:&Invitation,frames:FrameSender,stats:Arc<MediaStats>,stop:watch::Receiver<bool>,input:crate::native_input::NativeInputReceiver)->Result<()> {
    view_session(invitation,frames,stats,stop,Some(input)).await
}

async fn view_session(invitation:&Invitation,frames:FrameSender,stats:Arc<MediaStats>,mut stop:watch::Receiver<bool>,mut input:Option<crate::native_input::NativeInputReceiver>)->Result<()> {
    let _lifetime=ViewerLifetime(stats.clone());
    stats.connection.set_service(uu_i18n::text("IP 直连"));
    stats.capabilities.set(0);
    stats.native_input_available.store(false,Ordering::Release);
    let stream = tokio::select! {
        (result, _) = async {
            tokio::join!(
                crate::native_pairing::connect(invitation),
                crate::native_media::receive_codecs(&stats),
            )
        } => result?,
        _=cancelled(&mut stop)=>return Ok(()),
    };
    let local_ip = stream.get_ref().0.local_addr()?.ip();
    let peer_ip = stream.get_ref().0.peer_addr()?.ip();
    let mut signaling = TlsSignaling { stream, peer: peer_ip };
    let result=loop {
        let frames=frames.renew();
        stats.native_media_epoch.store(frames.generation(),Ordering::Release);
        let mut peer=NativePeer::new(local_ip,Some(stats.clone()),false).await?;
        let result=tokio::select! {
            result=receive_session(&mut peer,&mut signaling,frames,stats.clone(),input)=>result,
            _=cancelled(&mut stop)=>{peer.diagnostics.exit("stop_requested");stats.desktop_lock.ending().await;Ok(ViewOutcome::Ended)},
        };
        peer.diagnostics.exit(match &result {Ok(ViewOutcome::Switch(_))=>"display_switch",Ok(_)=>"session_ended",Err(_)=>"session_error"});
        peer.close().await;
        match result {Ok(ViewOutcome::Switch(receiver))=>input=receiver,other=>break other.map(|_|())}
    };
    let _ = signaling.stream.shutdown().await;
    result
}

enum ViewOutcome {Ended,Switch(Option<crate::native_input::NativeInputReceiver>)}
enum Renewal { Display(u64), Control(uuid::Uuid) }

async fn receive_session(
    peer: &mut NativePeer,
    stream: &mut dyn SessionSignaling,
    frames: FrameSender,
    stats: Arc<MediaStats>,
    input:Option<crate::native_input::NativeInputReceiver>,
) -> Result<ViewOutcome> {
    use crate::native_controller::Stage;
    // All callers authenticate signaling before entering this shared path.
    stats.native_progress.set(Stage::PreparingHost);
    stats.native_cursor.reset(false);
    stats.native_media_retired.store(false,Ordering::Release);
    stats.video_e2e.begin(stats.native_media_epoch.load(Ordering::Acquire),false);
    let first_frame_baseline=stats.decoded_total.load(Ordering::Acquire);
    peer.receiver_deferred(frames, stats.clone()).await?;
    let channel = peer
        .pc
        .create_data_channel("eclipse-control-v1", None)
        .await?;
    let gamepad=input.as_ref().map(|input|(input.gamepads.clone(),input.requested.clone(),input.epoch.clone()));
    let request_renewal = input.is_some() && stream.control_renewals().is_some();
    let mut controls=crate::native_control::ViewerControl::new(channel.clone(),stats.clone(),input);
    let ice_started=Instant::now();
    let mut description=peer.description(true).await?;
    stats.native_displays.write_initial_offer(&mut description)?;
    crate::native_displays::advertise_mode_renewal(&mut description)?;
    if request_renewal {
        crate::native_quality::put(&mut description, native_signaling::CONTROL_RENEWAL, &true)?;
    }
    stats.native_frame_trace_supported.store(false,Ordering::Release);
    stats.native_text_supported.store(false,Ordering::Release);
    {let mut trace=stats.native_frame_trace.lock().unwrap();*stats.native_frame_trace_received.lock().unwrap()=None;*trace=None;}
    crate::frame_trace::advertise(&mut description);
    crate::video_e2e::advertise(&mut description);
    crate::native_virtual_display::advertise(&mut description);
    stats.diagnostics.record(serde_json::json!({"event":"native_local_ice_gather","elapsed_us":elapsed_us(ice_started)}));
    crate::native_clipboard::advertise(&mut description);
    crate::native_gamepad::advertise(&mut description);
    crate::native_cursor::advertise(&mut description)?;
    crate::native_quality::put(&mut description,crate::native_control::WEB_TEXT_ATTRIBUTE,&true)?;
    let mut quality_request=stats.native_quality_request.get().cloned();
    if let (Some(request),Some(current))=(quality_request.as_mut(),*stats.native_quality_current.lock().unwrap()) {
        // A source renewal keeps the latest applied live settings instead of
        // replaying the frame rate and bitrate from the original launch.
        request.fps=current.fps;request.bitrate_kbps=current.bitrate_kbps;
    }
    if let Some(request)=&quality_request {request.add(&mut description)?;}
    let rate_request=stats.native_rate_request.get().map(|request| {
        let mut request=*request;
        if let Some(current)=*stats.native_quality_current.lock().unwrap() {request.selection=current.rate_control.or(request.selection);}
        request
    });
    if let Some(request)=rate_request {crate::native_quality::put(&mut description,crate::native_quality::RATE_ATTRIBUTE,&request)?;}
    crate::native_quality::put(&mut description,crate::native_quality::FALLBACK_REQUEST,&true)?;
    if !peer.hdr_codecs.is_empty() {
        crate::native_color::Request{codecs:peer.hdr_codecs.clone()}.add(&mut description)?;
    }
    if let Some(enhance)=stats.native_enhance_request.get() {
        enhance.add(&mut description)?;
    }
    let mut initial = crate::native_displays::InitialRequest::read(&description)?;
    crate::native_displays::ExpectedMode::read(&description, &mut initial)?;
    let virtual_setup=initial.is_some_and(|r|r.virtual_spec().is_some());
    stream.send(serde_json::to_value(Offer {
        version: 1,
        sdp: description,
    })?).await?;
    let answer_started=Instant::now();
    let message=if virtual_setup {
        timeout(crate::native_signaling::VIRTUAL_PREPARATION_WAIT,stream.receive_virtual_answer()).await
    } else {
        timeout(crate::native_signaling::PREPARATION_WAIT,stream.receive_answer()).await
    }.context(uu_i18n::text("等待被控端屏幕共享授权或编码器准备超时"))??;
    stats.diagnostics.record(serde_json::json!({"event":"native_answer_wait","elapsed_us":elapsed_us(answer_started)}));
    if let Some(reason)=message.get("preparation_error").and_then(|v|v.as_str()) {
        let alternative = message.get("display_refresh_alternative").and_then(|value| serde_json::from_value(value.clone()).ok());
        stats.native_displays.receive_refresh_alternative(alternative);
        bail!("{}", uu_i18n::format!("被控端准备失败：{}",reason.chars().take(512).collect::<String>()));
    }
    let answer:Answer=serde_json::from_value(message).map_err(|_|anyhow::anyhow!("invalid native answer"))?;
    ensure!(
        answer.version == 1 && answer.view_only,
        "unsupported native session capabilities"
    );
    validate_video(answer.width, answer.height, answer.fps)?;
    if quality_request.as_ref().is_some_and(|r|r.codec==Some(VideoCodec::Pyrowave)) {
        ensure!(answer.codec==VideoCodec::Pyrowave&&crate::native_media::offers_codec(&answer.sdp,VideoCodec::Pyrowave),"{}", uu_i18n::format!("主机不支持所请求的 PyroWave v1 格式，请升级两端并启用此编码"));
    }
    stats.native_frame_trace_supported.store(crate::frame_trace::offered(&answer.sdp),Ordering::Release);
    stats.video_e2e.begin(stats.native_media_epoch.load(Ordering::Acquire),crate::video_e2e::offered(&answer.sdp));
    stats.native_progress.set(Stage::ConnectingMedia);
    match crate::native_quality::Startup::read(&answer.sdp) {
        Ok(Some(startup))=>stats.diagnostics.record(serde_json::json!({"event":"native_host_preparation","timing":startup})),
        Err(_)=>stats.diagnostics.record(serde_json::json!({"event":"native_host_preparation_invalid"})),
        Ok(None)=>{},
    }
    let quality=crate::native_quality::Response::read(&answer.sdp)?;
    stats.native_displays.read_initial_answer(&answer.sdp)?;
    stats.native_displays.allow_mode_renewal(crate::native_displays::mode_renewal_offered(&answer.sdp)?);
    let renewal = if request_renewal {
        crate::native_quality::get::<uuid::Uuid>(&answer.sdp, native_signaling::CONTROL_RENEWAL)?
    } else { None };
    if stats.native_displays.read_names(&answer.sdp).is_err() {
        stats.diagnostics.record(serde_json::json!({"event":"native_display_names_invalid"}));
    }
    let rate:Option<crate::native_quality::RateResponse>=crate::native_quality::get(&answer.sdp,crate::native_quality::RATE_ATTRIBUTE)?;
    let fallback:Option<crate::native_quality::Fallback>=crate::native_quality::get(&answer.sdp,crate::native_quality::FALLBACK_RESPONSE)?;
    if let Some(fallback)=fallback {
        ensure!(fallback.requested_codec==quality_request.as_ref().and_then(|r|r.codec)
            &&fallback.requested_rate==rate_request.and_then(|r|r.selection)
            &&fallback.applied_codec==answer.codec&&rate.is_none_or(|r|r.applied==fallback.applied_rate),"invalid encoder fallback result");
    }
    *stats.native_encoder_fallback.lock().unwrap()=fallback;
    ensure!(rate.is_none()||stats.native_rate_request.get().is_some(),"{}", uu_i18n::format!("主机返回未请求的码率模式"));
    if let Some(requested)=rate_request.and_then(|r|r.selection) {
        ensure!(rate.is_some(),"{}", uu_i18n::format!("此主机不支持客户端选择码率模式，请升级主机或选择跟随主机"));
        ensure!(rate.is_some_and(|r|r.applied==requested)||fallback.is_some(),"{}", uu_i18n::format!("主机未应用请求的码率模式"));
    }
    *stats.native_rate_response.lock().unwrap()=rate;
    let hdr=crate::native_color::Response::read(&answer.sdp)?;
    if let Some(response)=&hdr {
        ensure!(response.codec==answer.codec && crate::native_media::offers_hdr_codec(&answer.sdp,answer.codec) && peer.hdr_codecs.contains(&answer.codec),"{}", uu_i18n::format!("主机返回未协商的 HDR10 格式"));
    }
    *stats.native_hdr_response.lock().unwrap()=hdr;
    let enhance_answer=crate::video_enhance::Answer::read(&answer.sdp)?;
    *stats.native_enhance_response.lock().unwrap()=enhance_answer;
    stats.diagnostics.record(serde_json::json!({"event":"native_color_negotiated","hdr":hdr,"enhance":enhance_answer}));
    let clipboard_images=crate::native_clipboard::images_offered(&answer.sdp);
    let typed_gamepads=crate::native_gamepad::typed_offered(&answer.sdp);
    let cursor_available=crate::native_cursor::offered(&answer.sdp)?;
    let text_available=crate::native_quality::get::<bool>(&answer.sdp,crate::native_control::WEB_TEXT_ATTRIBUTE)?.unwrap_or(false);
    stats.native_text_supported.store(text_available,Ordering::Release);
    stats.native_cursor.reset(cursor_available);
    if let Some(response)=&quality {ensure!(response.codecs.contains(&answer.codec),"{}", uu_i18n::format!("主机实际编码与能力回报不一致"));}
    stats.capabilities.enable(crate::capabilities::Capability::Quality,quality.is_some());
    stats.diagnostics.record(serde_json::json!({"event":"native_video_negotiated","width":answer.width,"height":answer.height,"fps":answer.fps,"bitrate_kbps":answer.bitrate_kbps,"codec":answer.codec,"client_request":quality_request,"host_capabilities":quality,"rate_control":rate,"fallback":fallback}));
    *stats.native_quality_response.lock().unwrap()=quality;
    // Complete dimension-dependent driver work before setting remote SDP can
    // start ICE/DTLS and release the first burst of video into the AU queue.
    peer.prepare_video(answer.width, answer.height, answer.codec,&stats).await?;
    stats.configured_fps.store(answer.fps,Ordering::Release);
    *stats.native_quality_current.lock().unwrap()=quality_request.as_ref().map(|request|crate::native_quality::Update{fps:answer.fps,bitrate_kbps:request.bitrate_kbps,rate_control:rate.map(|r|r.applied)});
    let virtual_displays_available=stats.virtual_displays.negotiated(&answer.sdp);
    stats.diagnostics.record(serde_json::json!({"event":"virtual_display_management_negotiated","status":format!("{:?}",stats.virtual_displays.availability())}));
    match stream.lan_peer() {
        Some(ip) => peer.remote(answer.sdp, ip).await?,
        None => peer.remote_direct(answer.sdp).await?,
    }
    let _cursor_channel=if cursor_available {Some(crate::native_cursor::viewer_channel(&peer.pc,stats.clone()).await?)}else{None};
    let virtual_display_channel=if virtual_displays_available {Some(crate::native_virtual_display::viewer_channel(&peer.pc,stats.clone()).await?)}else{None};
    let _frame_telemetry=if stats.native_frame_trace_supported.load(Ordering::Acquire) {
        match crate::frame_trace::viewer_channel(&peer.pc,stats.clone()).await {
            Ok(channel)=>Some(channel),
            Err(error)=>{stats.diagnostics.record(serde_json::json!({"event":"frame_trace_unavailable","reason":error.to_string()}));None},
        }
    }else{None};
    let _video_e2e_telemetry=if stats.video_e2e.supported() {
        match crate::video_e2e::viewer_channel(&peer.pc,stats.clone()).await {
            Ok(channel)=>Some(channel),
            Err(error)=>{stats.video_e2e.begin(stats.native_media_epoch.load(Ordering::Acquire),false);stats.diagnostics.record(serde_json::json!({"event":"video_e2e_unavailable","reason":error.to_string()}));None},
        }
    }else{None};
    if let Some((samples,requested,epoch))=gamepad {
        let label=if typed_gamepads{crate::native_gamepad::LABEL_V2}else{crate::native_gamepad::LABEL};
        let options=webrtc::data_channel::data_channel_init::RTCDataChannelInit{ordered:Some(false),max_packet_life_time:Some(crate::native_gamepad::LIFETIME_MS),..Default::default()};
        let channel=peer.pc.create_data_channel(label,Some(options)).await?;
        controls.gamepads(Some(crate::native_gamepad::Viewer::start(channel,stats.clone(),samples,requested,epoch)));
    }
    // CONTROL already negotiated the SCTP association. Select one clipboard
    // version only after the authenticated answer, so old peers keep v1 and
    // text/images share a single ordered content stream on new peers.
    let label=if clipboard_images{crate::native_clipboard::LABEL_V2}else{crate::native_clipboard::LABEL};
    let clipboard=peer.pc.create_data_channel(label,None).await?;
    crate::native_clipboard::viewer(clipboard,stats.clone(),peer.tasks.clone());
    let _file_transfer_channel = match crate::file_transfer::viewer_channel(
        &peer.pc,
        stats.file_transfer.clone(),
        stream.lan_peer(),
        !peer.embedded_tailnet,
        peer.tasks.clone(),
    ).await {
        Ok(ch) => Some(ch),
        Err(error) => {
            tracing::warn!(%error, "file transfer channel unavailable");
            None
        }
    };
    let _port_forward_channel = match crate::port_forward::viewer_channel(
        &peer.pc,
        stats.port_forward.clone(),
        peer.tasks.clone(),
    ).await {
        Ok(ch) => Some(ch),
        Err(error) => {
            tracing::warn!(%error, "port forward channel unavailable");
            None
        }
    };
    peer.connected().await?;
    if stream.lan_peer().is_none() {stats.diagnostics.record(peer.direct_path().await?);}
    stats.native_progress.set(Stage::WaitingVideo);
    let first_frame=wait_first_frame(&stats,first_frame_baseline,Duration::from_secs(20));
    tokio::pin!(first_frame);
    let mut awaiting_first_frame=true;
    let switching={
    let mut control_active=true;
    let control=controls.run(renewal.is_some());tokio::pin!(control);
    loop {
        tokio::select! {
            result=&mut first_frame,if awaiting_first_frame=>{
                awaiting_first_frame=false;result?;
                stats.native_progress.set(Stage::Streaming);
            },
            _=stats.native_displays.changed.notified()=>{if let Some(request)=stats.native_displays.take_switch(){break Some(Renewal::Display(request));}},
            result=&mut control,if control_active=>{
                if result.is_ok() {
                    break Some(Renewal::Control(renewal.context("control renewal was not negotiated")?));
                }
                control_active=false;
                peer.diagnostics.record(serde_json::json!({"event":"native_control_task_ended","error":result.is_err()}));
                if let Err(error)=result {tracing::warn!(%error,"native control unavailable; video continues");}
                stats.capabilities.enable(crate::capabilities::Capability::Input,false);
                stats.native_input_available.store(false,Ordering::Release);
                let _=timeout(Duration::from_secs(1),channel.close()).await;
            },
            _=stream.disconnected()=>{
                peer.diagnostics.exit("signaling_closed");
                ensure!(stats.decoded_total.load(Ordering::Relaxed)>0,"native host ended before delivering video");
                break None;
            },
            state=peer.states.changed()=>{
                if state.is_err()||matches!(*peer.states.borrow(),RTCPeerConnectionState::Failed|RTCPeerConnectionState::Closed){
                    peer.diagnostics.exit("peer_failed_or_closed");
                    bail!("native host disconnected");
                }
            },
        }
    }
    };
    if let Some(channel)=virtual_display_channel {channel.close().await;}
    if let Some(reason) = switching {
        match reason {
            Renewal::Display(request) => {
                if request == crate::native_displays::MODE_RENEWAL_REQUEST {
                    stats.diagnostics.record(serde_json::json!({"event":"native_display_mode_renewal"}));
                }
                controls.apply_display(request).await?;
            }
            Renewal::Control(id) => {
                stats.native_displays.control_retired();
                peer.diagnostics.exit("control_renewal");
                native_signaling::renew_control(stream, id).await?;
            }
        }
        Ok(ViewOutcome::Switch(controls.take_input()))
    } else {
        Ok(ViewOutcome::Ended)
    }
}

/// Once transport is established a decoder failure must not leave an endless
/// connecting screen. A switch uses its own baseline, not earlier session frames.
async fn wait_first_frame(stats:&MediaStats,baseline:u64,limit:Duration)->Result<()> {
    timeout(limit,async {
        while stats.decoded_total.load(Ordering::Acquire)<=baseline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.context(uu_i18n::text("连接已建立，但 20 秒内未解码出首帧；请检查两端编码支持或改用其它编码，诊断日志已记录协商编码和解码错误"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use crate::media::frame_channel;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authenticated_host_preparation_is_visible_and_cancellable_before_answer() {
        struct PendingHost(tokio::sync::mpsc::UnboundedSender<()>);
        #[async_trait::async_trait]
        impl SessionSignaling for PendingHost {
            async fn send(&mut self, _: serde_json::Value) -> Result<()> {
                self.0.send(())?;
                Ok(())
            }
            async fn receive(&mut self) -> Result<serde_json::Value> {
                std::future::pending().await
            }
        }
        let stats = Arc::new(MediaStats::default());
        let phases = stats.native_progress.subscribe();
        let (offered, mut offers) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stopped) = watch::channel(false);
        let (frames, _) = frame_channel();
        let client = tokio::spawn(async move {
            view_direct(&mut PendingHost(offered), &Default::default(), frames, stats, stopped, None).await
        });
        timeout(Duration::from_secs(5), offers.recv()).await.unwrap().unwrap();
        assert_eq!(*phases.borrow(), Some(crate::native_controller::Stage::PreparingHost));
        stop.send(true).unwrap();
        timeout(Duration::from_secs(2), client).await.unwrap().unwrap().unwrap();
    }
    struct InvitationFile(PathBuf);
    impl Drop for InvitationFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    fn config() -> (HostConfig, InvitationFile) {
        let file = InvitationFile(std::env::temp_dir().join(format!(
            "uu-video-{}.eclipse-invite.json",
            uuid::Uuid::new_v4()
        )));
        let config = HostConfig {encoder_tuning:Default::default(),session:None,video_policy:None,codec:Default::default(),rate_control:Default::default(),
            bind: "127.0.0.1:0".parse().unwrap(),
            source: uu_capture::CaptureSource::Synthetic {
                width: 320,
                height: 180,
                fps: 60,
            },
            invitation_file: file.0.clone(),
            invitation_lifetime: Duration::from_secs(60),
            fps: 60,
            bitrate_kbps: 2000,
            encoder: EncoderPreference::Software,
            session_limit: Some(Duration::from_secs(10)),
            allow_input:false,
            audio:None, clipboard:None,
        };
        (config, file)
    }
    async fn invitation(file: &InvitationFile) -> Invitation {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(invite) = Invitation::load(&file.0) {
                    return invite;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn cancelled_preparation_is_joined_before_its_resources_are_released() {
        struct Resource(Arc<AtomicBool>);
        impl Drop for Resource {fn drop(&mut self){self.0.store(true,Ordering::Release);}}
        let cancelled=Arc::new(AtomicBool::new(false));
        let released=Arc::new(AtomicBool::new(false));
        let (started,started_rx)=tokio::sync::oneshot::channel();
        let (finish,finish_rx)=std::sync::mpsc::channel();
        let resource=Resource(released.clone());
        let task=tokio::task::spawn_blocking(move||{
            started.send(()).unwrap();
            finish_rx.recv().unwrap();
            Ok(resource)
        });
        started_rx.await.unwrap();
        let mut pending=Box::pin(owned_preparation(task,cancelled.clone(),std::future::ready(())));
        tokio::select! {
            biased;
            _=&mut pending=>panic!("cancellation cannot detach an accepted platform open"),
            _=tokio::task::yield_now()=>{},
        }
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!released.load(Ordering::Acquire));
        finish.send(()).unwrap();
        assert!(pending.await.unwrap().is_none());
        assert!(released.load(Ordering::Acquire));
        let ready=tokio::task::spawn_blocking(||Ok(42));
        assert_eq!(owned_preparation(ready,Default::default(),std::future::pending()).await.unwrap(),Some(42));
    }
    #[tokio::test]
    async fn first_frame_deadline_uses_new_frames_and_can_be_cancelled() {
        let stats=MediaStats::default();
        stats.decoded_total.store(3,Ordering::Release);
        assert!(wait_first_frame(&stats,3,Duration::from_millis(5)).await.is_err());
        assert!(wait_first_frame(&stats,2,Duration::from_secs(1)).await.is_ok());
        let pending=wait_first_frame(&stats,3,Duration::from_secs(20));
        tokio::select! { _=pending=>panic!("old frames cannot satisfy a new connection"), _=tokio::task::yield_now()=>{} }
    }
    #[test]
    fn automatic_codec_order_prefers_av1_then_hevc_then_h264() {
        assert_eq!(
            ordered_codecs(&[VideoCodec::H264, VideoCodec::Av1, VideoCodec::Hevc]),
            vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        );
    }
    #[test]
    fn codec_policy_prefers_explicit_client_then_host_default_and_enforces_allowlist() {
        use VideoCodec::*;
        let all=[H264,Hevc,Av1];
        assert_eq!(codec_choices(&all,None,None,false).unwrap(),vec![Av1,Hevc,H264]);
        assert_eq!(codec_choices(&[H264,Hevc,Av1,Pyrowave],None,None,false).unwrap(),vec![Av1,Hevc,H264]);
        assert_eq!(codec_choices(&[H264,Hevc,Av1,Pyrowave],None,Some(Pyrowave),false).unwrap(),vec![Pyrowave]);
        for codec in all {
            assert_eq!(codec_choices(&all,None,Some(codec),false).unwrap(),vec![codec]);
            assert_eq!(codec_choices(&all,Some(codec),None,false).unwrap(),vec![codec]);
            for client in all {
                assert_eq!(codec_choices(&all,Some(codec),Some(client),false).unwrap(),vec![client]);
            }
        }
        assert!(codec_choices(&[H264],None,Some(Hevc),false).is_err());
        assert!(codec_choices(&[H264],Some(Av1),None,false).is_err());
        assert_eq!(codec_choices(&[H264],Some(Av1),Some(H264),false).unwrap(),vec![H264]);
        assert!(codec_choices(&[H264],Some(H264),Some(Av1),false).is_err());
        assert_eq!(codec_choices(&all,Some(Av1),Some(Hevc),true).unwrap(),vec![Hevc,Av1,H264]);
        assert_eq!(codec_choices(&[Hevc,H264],None,Some(Hevc),true).unwrap(),vec![Hevc,H264]);
        assert_eq!(codec_choices(&[Hevc,H264,Pyrowave],None,Some(Pyrowave),true).unwrap(),vec![Pyrowave]);
        assert!(codec_choices(&[H264],None,Some(Hevc),true).is_err());
    }

    #[test]
    fn default_answer_preserves_the_legacy_strict_schema(){
        let legacy=serde_json::json!({"version":1,"sdp":{"type":"answer","sdp":"v=0\r\n"},"width":128,"height":128,"fps":60,"bitrate_kbps":2000,"view_only":true});
        let answer:Answer=serde_json::from_value(legacy.clone()).unwrap();assert_eq!(answer.codec,VideoCodec::H264);
        assert_eq!(serde_json::to_value(&answer).unwrap(),legacy);
        let mut extended=legacy;extended["codec"]=serde_json::json!("av1");let answer:Answer=serde_json::from_value(extended.clone()).unwrap();
        assert_eq!(answer.codec,VideoCodec::Av1);assert_eq!(serde_json::to_value(answer).unwrap(),extended);
    }
    #[tokio::test(flavor="multi_thread",worker_threads=2)]
    async fn client_quality_request_scales_encrypted_video_and_reports_real_host_limits() {
        let (mut config,file)=config();
        config.video_policy=Some(crate::native_quality::Policy{codecs:vec![VideoCodec::H264],preferred_codec:None});
        let (host_stop,rx)=watch::channel(false);let (phase,host_phase)=watch::channel(HostStatus::Starting);
        let host=tokio::spawn(serve_with_status(config,rx,Some(phase)));
        let invitation=invitation(&file).await;
        let stats=Arc::new(MediaStats::default());
        stats.native_codec_capabilities.set(vec![VideoCodec::H264]).unwrap();
        stats.native_quality_request.set(crate::native_quality::Request{fps:30,bounds:Some([160,90]),bitrate_kbps:Some(8000),codec:Some(VideoCodec::H264)}).unwrap();
        let observed=stats.clone();let (frames,mut receiver)=frame_channel();let (stop,rx)=watch::channel(false);
        let viewer=tokio::spawn(async move{view(&invitation,frames,observed,rx).await});
        let result=timeout(Duration::from_secs(8),async {
            while stats.decoded_total.load(Ordering::Acquire)<12 {
                while receiver.try_recv().is_ok(){}
                ensure!(!viewer.is_finished(),"negotiated viewer ended before frames");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            ensure!(stats.configured_fps.load(Ordering::Acquire)==30,"target FPS not negotiated");
            ensure!(stats.native_quality_response.lock().unwrap().as_ref().is_some_and(|r|r.codecs==vec![VideoCodec::H264]&&r.dynamic&&r.max_bitrate_kbps==crate::native_quality::MAX_BITRATE_KBPS&&r.max_fps==crate::native_quality::MAX_FPS),"missing real host capability response");
            ensure!(stats.capabilities.allows(crate::capabilities::Capability::Quality),"negotiated quality controls remain hidden");
            ensure!(matches!(*host_phase.borrow(),HostStatus::Streaming{width:160,height:90,fps:30,..}),"capture was not scaled");
            Ok::<_,anyhow::Error>(())
        }).await;
        stop.send_replace(true);host_stop.send_replace(true);
        let viewed=viewer.await.unwrap();let hosted=host.await.unwrap();
        result.unwrap_or_else(|e|panic!("{e}; viewer={viewed:?}; host={hosted:?}; phase={:?}; packets={}; decoded={}; errors={}",*host_phase.borrow(),stats.packets.load(Ordering::Relaxed),stats.decoded_total.load(Ordering::Relaxed),stats.errors.load(Ordering::Relaxed))).unwrap_or_else(|e|panic!("{e}; viewer={viewed:?}; host={hosted:?}"));viewed.unwrap();let report=hosted.unwrap();assert!(report.sent>=12);
        assert!(!stats.capabilities.allows(crate::capabilities::Capability::Quality));
    }
    #[tokio::test]
    async fn encrypted_control_is_read_only_and_local_manager_saves() {
        use crate::{device_auth::PairingControl,device_trust::{Permissions,TrustStore},host_admin::{Request,Response,Service},shared_host::{Access,SessionContext,SessionGate}};
        let root=std::env::temp_dir().join(format!("eclipse-admin-stream-{}",uuid::Uuid::new_v4()));
        let paths=crate::Config{data_dir:root.join("host"),state_dir:root.join("state"),signaling_host:String::new()};
        let trust=TrustStore::open(root.join("host")).unwrap();
        let client=TrustStore::open(root.join("client")).unwrap().card("Generated client");
        let mut details=Permissions::CONTROL.details();details.manage_server=true;
        let permissions=Permissions::CONTROL.with_details(details);
        trust.authorize(client.clone(),permissions).unwrap();
        let store=crate::device_book::Store::open(root.join("host")).unwrap();
        let (sender,_)=mpsc::unbounded_channel();
        let access=Arc::new(Access{store:trust,name:"Generated host".into(),pairing:Arc::new(PairingControl::new(sender)),sessions:Arc::new(SessionGate::with_host_reports(&paths,&paths.data_dir))});
        *access.sessions.administration.lock().unwrap()=Some(Arc::new(Service::new(store.clone(),Default::default(),||Ok(()))));
        let local_access=access.clone();
        let lease=access.claim(&client.id()).unwrap();
        let (mut config,file)=config();
        config.session=Some(SessionContext{access,peer:client.id(),permissions,session_id:Some(lease.id().into()),browser_share:None});
        let (host_stop,rx)=watch::channel(false);let host=tokio::spawn(serve(config,rx));
        let invite=invitation(&file).await;
        let stats=Arc::new(MediaStats::default());let observed=stats.clone();
        let (frames,_images)=frame_channel();let (stop,rx)=watch::channel(false);
        let viewer=tokio::spawn(async move{view(&invite,frames,observed,rx).await});
        let result=timeout(Duration::from_secs(12),async {
            while !stats.host_admin.available.load(Ordering::Acquire)||stats.decoded_total.load(Ordering::Acquire)<3 {tokio::time::sleep(Duration::from_millis(10)).await;}
            let id=stats.host_admin.request(Request::Inspect)?;
            while stats.host_admin.response.lock().unwrap().as_ref().is_none_or(|(received,_)|*received!=id) {tokio::time::sleep(Duration::from_millis(10)).await;}
            let snapshot=stats.host_admin.snapshot.lock().unwrap().clone().context("missing host snapshot")?;
            ensure!(snapshot.connections.len()==1,"missing active connection");
            let center = stats.host_admin.request_center(crate::host_admin::center::Command::Inspect)?
                .await?.map_err(anyhow::Error::msg)?;
            ensure!(center.center.sessions.len()==1 && center.center.sessions[0].id == lease.id(), "wrong session center");
            ensure!(center.center.picker.is_none() && center.center.desktop.is_none(), "private host state leaked");
            ensure!(stats.host_admin.response.lock().unwrap().as_ref().is_some_and(|(seen,_)| *seen == id),
                "center reply replaced the settings response");
            let server=snapshot.server.context("missing manager settings")?;
            let mut settings=server.saved;settings.audio=false;
            let id=stats.host_admin.request(Request::Save{revision:server.revision,settings,restart:true})?;
            while stats.host_admin.response.lock().unwrap().as_ref().is_none_or(|(received,_)|*received!=id) {tokio::time::sleep(Duration::from_millis(10)).await;}
            ensure!(matches!(stats.host_admin.response.lock().unwrap().as_ref(),Some((_,Response::Error{message})) if message.contains("客户端只能查看")),"remote save was not rejected");
            let service=local_access.sessions.administration.lock().unwrap().clone().context("missing local manager")?;
            let settings=service.execute_local_manager(&local_access,Request::Inspect)?;
            let Response::Snapshot{snapshot}=settings else{anyhow::bail!("missing local snapshot")};
            let server=snapshot.server.context("missing local manager settings")?;
            let mut settings=server.saved;settings.audio=false;
            ensure!(matches!(service.execute_local_manager(&local_access,Request::Save{revision:server.revision,settings,restart:false})?,Response::Saved{..}),"local save failed");
            ensure!(!store.read()?.sharing.audio,"settings were not saved");
            // Exercise the existing five-second WebRTC diagnostics pulse. The
            // end snapshot alone has no RTP payload measurement.
            tokio::time::sleep(Duration::from_millis(5400)).await;
            Ok::<_,anyhow::Error>(())
        }).await;
        stop.send_replace(true);host_stop.send_replace(true);
        let viewed=viewer.await.unwrap();let hosted=host.await.unwrap();
        result.unwrap().unwrap();viewed.unwrap();hosted.unwrap();
        let id=uuid::Uuid::parse_str(lease.id()).unwrap();
        assert!(local_access.sessions.history.performance(id).is_err(),"live reports are private until closed");
        drop(lease);
        local_access.sessions.history.close();
        let history=crate::connection_history::History::read(&paths.at("device-trust/connection-history.json")).unwrap();
        let store=crate::stream_performance::Store::new(paths.at("stream-reports"));
        assert_eq!(history.performance_ids(&store).unwrap(),vec![id]);
        let report=history.performance(&store,id).unwrap();
        use crate::stream_performance::{Metric,Role};
        assert_eq!(report.role,Role::Host);
        assert_eq!(report.id,id);
        assert_eq!(report.device_name,"Generated client");
        assert_eq!(report.resolution,Some([320,180]));
        assert_eq!(report.codec.as_deref(),Some("H264"));
        assert!(report.encoder.as_deref().is_some_and(|s|!s.is_empty()));
        assert!(report.samples_seen>=2);
        assert!(report.summary[Metric::SendBitrateMbps.index()].max>0.,"missing measured RTP video payload rate");
        assert!(report.summary[Metric::CapturedFps.index()].max>0.);
        assert!(report.summary[Metric::SentFps.index()].max>0.);
        assert_eq!(report.summary[Metric::DecodedFps.index()].count,0);
        assert!(report.decoder.is_none());
        assert!(store.load_host("another-device",id).is_err());
        assert!(std::fs::read_dir(paths.at("stream-reports")).unwrap()
            .all(|p|p.unwrap().path().extension().is_none_or(|ext|ext!="html")));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn workstation_policy_and_acknowledged_exit_use_the_authenticated_control_channel() {
        use crate::{device_auth::PairingControl,device_trust::{Permissions,TrustStore},shared_host::{Access,SessionContext,SessionGate}};
        struct Desktop;
        impl crate::host_lock::Backend for Desktop {
            fn desktop(&self)->Result<crate::host_lock::Desktop>{Ok(crate::host_lock::Desktop{session:1,logon:1,locked:true})}
            fn lock(&self,_:crate::host_lock::Desktop)->Result<()>{panic!("network viewing must never lock a real workstation in this fixture")}
        }
        let root=std::env::temp_dir().join(format!("eclipse-desktop-stream-{}",uuid::Uuid::new_v4()));
        let trust=TrustStore::open(root.join("host")).unwrap();
        let (sender,_)=mpsc::unbounded_channel();
        let access=Arc::new(Access{store:trust,name:"Generated host".into(),pairing:Arc::new(PairingControl::new(sender)),sessions:Arc::new(SessionGate::default())});
        access.sessions.desktop.enable(Arc::new(Desktop),crate::host_lock::Policy::Restore);
        let lease=access.sessions.claim("generated-client").unwrap();
        let (mut config,file)=config();config.session=Some(SessionContext{access:access.clone(),peer:"generated-client".into(),permissions:Permissions::VIEW,session_id:Some(lease.id().into()),browser_share:None});
        let (host_stop,rx)=watch::channel(false);let host=tokio::spawn(serve(config,rx));
        let invite=invitation(&file).await;let stats=Arc::new(MediaStats::default());let observed=stats.clone();
        let (frames,_images)=frame_channel();let (stop,rx)=watch::channel(false);
        let viewer=tokio::spawn(async move{view(&invite,frames,observed,rx).await});
        let result=timeout(Duration::from_secs(12),async {
            while stats.desktop_lock.status().is_none()||stats.decoded_total.load(Ordering::Acquire)<3 {tokio::time::sleep(Duration::from_millis(10)).await;}
            let status=stats.desktop_lock.status().unwrap();assert_eq!(status.originally_locked,Some(true));assert!(!status.can_lock);
            assert!(stats.desktop_lock.lock(true).is_err(),"view-only sessions cannot request a workstation lock");
        }).await;
        stop.send_replace(true);let viewed=viewer.await.unwrap();
        host_stop.send_replace(true);let hosted=host.await.unwrap();
        result.unwrap();viewed.unwrap();hosted.unwrap();
        // The first lease is still alive, so inspect intent without touching the
        // fake or real desktop. Dropping the lease later only schedules expiry.
        access.sessions.expire_desktop_lock(false);
        assert!(access.sessions.explicit_session_end(lease.id()),"normal client stop must arrive and be acknowledged before closing media");
        drop(lease);std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn client_changes_frame_rate_and_bitrate_on_one_encrypted_media_session() {
        let (mut config,file)=config();
        config.fps=10;config.bitrate_kbps=64;config.session_limit=Some(Duration::from_secs(20));
        config.video_policy=Some(crate::native_quality::Policy{codecs:vec![VideoCodec::H264],preferred_codec:None});
        let (host_stop,rx)=watch::channel(false);let (phase,host_phase)=watch::channel(HostStatus::Starting);
        let host=tokio::spawn(serve_with_status(config,rx,Some(phase)));
        let invite=invitation(&file).await;
        let stats=Arc::new(MediaStats::default());let observed=stats.clone();
        stats.native_codec_capabilities.set(vec![VideoCodec::H264]).unwrap();
        stats.native_quality_request.set(crate::native_quality::Request{fps:120,bounds:None,bitrate_kbps:Some(8000),codec:None}).unwrap();
        stats.native_rate_request.set(crate::native_quality::RateRequest{selection:None}).unwrap();
        let (frames,_images)=frame_channel();let (stop,rx)=watch::channel(false);
        let (input,receive)=crate::native_input::channel(false);
        let viewer=tokio::spawn(async move{view_with_input(&invite,frames,observed,rx,receive).await});
        let result=timeout(Duration::from_secs(16),async {
            while stats.decoded_total.load(Ordering::Acquire)<8 {tokio::time::sleep(Duration::from_millis(5)).await;}
            ensure!(stats.configured_fps.load(Ordering::Acquire)==120,"old host FPS still caps the client");
            ensure!(stats.native_rate_response.lock().unwrap().is_some_and(|r|r.default==crate::native_quality::RateMode::Cbr&&r.applied==r.default),"missing host rate default");
            let epoch=stats.native_media_epoch.load(Ordering::Acquire);
            for (index,settings) in [crate::native_quality::Update{fps:24,bitrate_kbps:Some(500),rate_control:None},crate::native_quality::Update{fps:120,bitrate_kbps:Some(150_000),rate_control:None},crate::native_quality::Update{fps:240,bitrate_kbps:None,rate_control:None}].into_iter().enumerate() {
                let request=index as u64+1;
                input.set_quality(request,settings)?;
                loop {
                    let reply=stats.native_quality_applied.lock().unwrap().clone();
                    if let Some(applied)=reply.filter(|a|a.request==request) {
                        ensure!(applied.error.is_none(),"runtime update failed: {:?}",applied.error);
                        ensure!(applied.bitrate_kbps==settings.bitrate(320,180),"wrong applied bitrate");break;
                    }
                    ensure!(!viewer.is_finished(),"viewer stopped during update");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let baseline=stats.decoded_total.load(Ordering::Acquire);
                while stats.decoded_total.load(Ordering::Acquire)<baseline+8 {tokio::time::sleep(Duration::from_millis(5)).await;}
                ensure!(stats.native_media_epoch.load(Ordering::Acquire)==epoch,"quality change reconnected media");
                ensure!(stats.configured_fps.load(Ordering::Acquire)==settings.fps,"target FPS not applied");
                ensure!(stats.native_quality_current.lock().unwrap().is_some_and(|s|s.rate_control==Some(crate::native_quality::RateMode::Cbr)),"frame-rate-only update lost the applied rate mode");
                ensure!(matches!(*host_phase.borrow(),HostStatus::Streaming{fps,..} if fps==settings.fps),"host status retains old FPS");
            }
            ensure!(stats.errors.load(Ordering::Acquire)==0,"decoder errors after reconfiguration");
            let previous=*stats.native_quality_current.lock().unwrap();
            input.set_quality(20,crate::native_quality::Update{fps:60,bitrate_kbps:Some(8000),rate_control:Some(crate::native_quality::RateMode::Vbr)})?;
            loop {
                if let Some(applied)=stats.native_quality_applied.lock().unwrap().as_ref().filter(|a|a.request==20) {
                    ensure!(applied.error.is_some(),"software VBR silently accepted");break;
                }
                ensure!(!viewer.is_finished(),"viewer stopped on unsupported rate mode");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            ensure!(*stats.native_quality_current.lock().unwrap()==previous,"failed replacement changed live settings");
            let baseline=stats.decoded_total.load(Ordering::Acquire);
            while stats.decoded_total.load(Ordering::Acquire)<baseline+8 {tokio::time::sleep(Duration::from_millis(5)).await;}
            ensure!(stats.native_media_epoch.load(Ordering::Acquire)==epoch,"failed replacement reconnected media");
            ensure!(input.set_quality(99,crate::native_quality::Update{fps:0,bitrate_kbps:None,rate_control:None}).is_err(),"invalid update entered control queue");
            Ok::<_,anyhow::Error>(())
        }).await;
        stop.send_replace(true);host_stop.send_replace(true);
        let viewed=viewer.await.unwrap();let hosted=host.await.unwrap();
        result.unwrap().unwrap();viewed.unwrap();let report=hosted.unwrap();assert!(report.sent>=32);
    }
    #[tokio::test]
    async fn synthetic_source_cannot_authorize_system_audio() {
        let (mut config,file)=config();config.audio=Some(AudioSource::System);
        let (_stop,rx)=watch::channel(false);
        assert!(serve(config,rx).await.is_err());assert!(!file.0.exists());
    }
    #[tokio::test(flavor="multi_thread",worker_threads=2)]
    async fn encrypted_audio_recovers_single_packet_losses_without_opening_an_output_device() {
        let (mut config,file)=config();config.audio=Some(AudioSource::Synthetic);
        let (host_stop,rx)=watch::channel(false);let (phase,host_phase)=watch::channel(HostStatus::Starting);let host=tokio::spawn(serve_with_status(config,rx,Some(phase)));
        let invitation=invitation(&file).await;
        let stats=Arc::new(MediaStats::default());stats.audio.output_enabled.store(false,Ordering::Release);
        stats.audio.test_loss_every.store(5,Ordering::Release);
        let (frames,mut receiver)=frame_channel();let (stop,rx)=watch::channel(false);
        let client_stats=stats.clone();let viewer=tokio::spawn(async move{view(&invitation,frames,client_stats,rx).await});
        let result=timeout(Duration::from_secs(10),async {
            loop {
                while receiver.try_recv().is_ok(){}
                if stats.decoded_total.load(Ordering::Relaxed)>=45 && stats.audio.recovered.load(Ordering::Relaxed)>=5
                    && stats.audio.decoded_samples.load(Ordering::Relaxed)>=24000 {break;}
                assert!(!viewer.is_finished(),"audio/video viewer ended unexpectedly");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await;
        let phase=host_phase.borrow().clone();
        stop.send_replace(true);let viewer_result=timeout(Duration::from_secs(3),viewer).await;
        host_stop.send_replace(true);let report=timeout(Duration::from_secs(3),host).await.unwrap().unwrap().unwrap();
        assert!(result.is_ok(),"video={} audio_packets={} samples={} recovered={} dropped={} level={} phase={phase:?} report={report:?}",stats.decoded_total.load(Ordering::Relaxed),stats.audio.packets.load(Ordering::Relaxed),stats.audio.decoded_samples.load(Ordering::Relaxed),stats.audio.recovered.load(Ordering::Relaxed),stats.audio.dropped.load(Ordering::Relaxed),stats.audio.level_x10000.load(Ordering::Relaxed));
        viewer_result.unwrap().unwrap().unwrap();
        assert!(stats.audio.level_x10000.load(Ordering::Relaxed)>100);
        assert!(stats.audio.injected_loss.load(Ordering::Relaxed)>=5);
        assert_eq!(stats.errors.load(Ordering::Relaxed),0);
        assert!(report.audio_packets>40);assert_eq!(report.audio_errors,0);
        assert!(!file.0.exists());
    }
    #[tokio::test]
    async fn stopped_waiting_host_removes_its_invitation_and_publishes_progress() {
        let (config, file) = config();
        let (stop, rx) = watch::channel(false);
        let (status, mut state) = watch::channel(HostStatus::Starting);
        let host = tokio::spawn(serve_with_status(config, rx, Some(status)));
        timeout(Duration::from_secs(5), state.changed()).await.unwrap().unwrap();
        assert!(matches!(*state.borrow_and_update(), HostStatus::Waiting { .. }));
        assert!(file.0.exists());
        stop.send_replace(true);
        let report = timeout(Duration::from_secs(2), host).await.unwrap().unwrap().unwrap();
        assert_eq!(report.captured, 0);
        assert!(!file.0.exists());
    }
    #[tokio::test]
    async fn synthetic_sources_cannot_grant_desktop_input_or_publish_an_invitation() {
        let (mut config,file)=config();config.allow_input=true;
        let (_keep_alive,stop)=watch::channel(false);
        assert!(serve(config,stop).await.is_err());
        assert!(!file.0.exists());
    }
    #[test]
    fn software_video_fits_its_advertised_h264_level() {
        assert!(validate_video(4096, 2160, 60).is_ok());
        assert!(validate_video(5120, 1440, 60).is_ok());
        assert!(validate_video(8100, 1164, 60).is_ok());
        assert!(validate_video(8192, 8192, 30).is_err());
        assert!(validate_video(1920, 1080, 120).is_ok());
        assert!(validate_video(1919, 1080, 60).is_err());
    }

    async fn wait_clipboard(mut condition: impl FnMut() -> bool) -> Result<()> {
        timeout(Duration::from_secs(3), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("clipboard state did not converge")?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_text_clipboard_requires_both_permissions_and_stops_without_stopping_video() {
        use crate::capabilities::Capability;
        let (mut config, file) = config();
        let source = Arc::new(crate::clipboard::Clipboard::default());
        source.available.store(true, Ordering::Release);
        source.enabled.store(true, Ordering::Release);
        config.clipboard = Some(source.clone());
        let (host_stop, rx) = watch::channel(false);
        let host = tokio::spawn(serve(config, rx));
        let invite = invitation(&file).await;
        let (frames, _images) = frame_channel();
        let stats = Arc::new(MediaStats::default());
        stats.clipboard.available.store(true, Ordering::Release);
        let (view_stop, rx) = watch::channel(false);
        let client_stats = stats.clone();
        let client = tokio::spawn(async move { view(&invite, frames, client_stats, rx).await });
        let validation = async {
            wait_clipboard(|| {
                stats.capabilities.allows(Capability::Clipboard)
                    && stats.decoded_total.load(Ordering::Relaxed) > 10
            })
            .await?;
            ensure!(
                !source.active.load(Ordering::Acquire) && source.received.load(Ordering::Relaxed) == 0,
                "clipboard activated without local consent"
            );
            stats.clipboard.enabled.store(true, Ordering::Release);
            stats.clipboard.active.store(true, Ordering::Release);
            wait_clipboard(|| source.active.load(Ordering::Acquire)).await?;
            wait_clipboard(|| {
                *stats.clipboard.local.lock().unwrap() = Some("generated local 中文🙂".into());
                source.remote.lock().unwrap().as_ref().and_then(crate::clipboard::Content::as_text) == Some("generated local 中文🙂")
            })
            .await?;
            wait_clipboard(|| {
                *source.local.lock().unwrap() = Some("generated remote text".into());
                stats.clipboard.remote.lock().unwrap().as_ref().and_then(crate::clipboard::Content::as_text) == Some("generated remote text")
            })
            .await?;
            stats.clipboard.active.store(false, Ordering::Release);
            wait_clipboard(|| !source.active.load(Ordering::Acquire)).await?;
            let received = stats.clipboard.received.load(Ordering::Relaxed);
            *source.local.lock().unwrap() = Some("inactive text must stay local".into());
            let decoded = stats.decoded_total.load(Ordering::Relaxed);
            wait_clipboard(|| stats.decoded_total.load(Ordering::Relaxed) > decoded + 15).await?;
            ensure!(
                stats.clipboard.received.load(Ordering::Relaxed) == received,
                "inactive controller received clipboard text"
            );
            ensure!(
                stats.errors.load(Ordering::Relaxed) == 0,
                "clipboard transport disturbed video"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        view_stop.send_replace(true);
        let viewed = timeout(Duration::from_secs(5), client).await;
        host_stop.send_replace(true);
        let hosted = timeout(Duration::from_secs(5), host).await;
        validation.unwrap();
        viewed.unwrap().unwrap().unwrap();
        hosted.unwrap().unwrap().unwrap();
        assert!(
            source.stopped.load(Ordering::Acquire) && stats.clipboard.stopped.load(Ordering::Acquire)
        );
        assert!(
            source.remote.lock().unwrap().is_none() && stats.clipboard.remote.lock().unwrap().is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn encrypted_native_video_decodes_moving_frames_and_closes_both_ends() {
        let (config, file) = config();
        let (host_stop, rx) = watch::channel(false);
        let host = tokio::spawn(serve(config, rx));
        let invite = invitation(&file).await;
        let (frames, mut images) = frame_channel();
        let stats = Arc::new(MediaStats::default());
        let view_stats = stats.clone();
        let (view_stop, rx) = watch::channel(false);
        let client = tokio::spawn(async move { view(&invite, frames, view_stats, rx).await });
        let mut first = None;
        let mut latest = None;
        let frame_trace = timeout(Duration::from_secs(12), async {
            loop {
                while let Ok(frame) = images.try_recv() {
                    assert_eq!((frame.1, frame.2), (320, 180));
                    if first.is_none() {
                        first = Some(frame.3.clone());
                    }
                    latest = Some(frame.3);
                }
                if stats.decoded_total.load(Ordering::Relaxed) >= 30
                    && stats.control_open.load(Ordering::Acquire) == 1
                    && stats.native_timing.snapshot().host.is_some_and(|host|host.video.is_some())
                {
                    // A snapshot may include dequeued frames before any of its sampled
                    // rows have finished sending. Keep a single qualifying snapshot.
                    let trace=stats.native_frame_trace.lock().unwrap();
                    if let Some(report)=trace.as_ref().filter(|report|
                        report.stages.contains_key("ready_to_dequeue")
                            && report.frames.iter().any(|frame|frame.rtp_timestamp.is_some())) {
                        return Ok::<_, anyhow::Error>(report.clone());
                    }
                }
                ensure!(
                    !client.is_finished(),
                    "native client ended before receiving video"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert!(stats.rtt_updated_ms.load(Ordering::Relaxed)>0,"native RTT must stay visible in the HUD");
        assert!(frame_trace.valid());
        assert!(frame_trace.counts.new_source>0);
        assert_eq!(*stats.native_progress.subscribe().borrow(), Some(crate::native_controller::Stage::Streaming));
        assert_ne!(
            first.unwrap(),
            latest.unwrap(),
            "native video must actually move"
        );
        assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
        assert!(stats.packets.load(Ordering::Relaxed) > 0);
        view_stop.send(true).unwrap();
        timeout(Duration::from_secs(5), client)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let report = timeout(Duration::from_secs(5), host)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(report.sent >= 30 && report.captured >= report.sent && report.bytes > 0);
        assert_eq!(stats.control_open.load(Ordering::Acquire), 0);
        drop(host_stop);
    }
    #[tokio::test]
    async fn unauthenticated_connections_do_not_open_the_capture_source() {
        let (mut config, file) = config();
        config.source = uu_capture::CaptureSource::Monitor("nonexistent-owned-test-output".into());
        let (stop, rx) = watch::channel(false);
        let host = tokio::spawn(serve(config, rx));
        let invite = invitation(&file).await;
        let socket = tokio::net::TcpStream::connect(invite.address())
            .await
            .unwrap();
        drop(socket);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !host.is_finished(),
            "capture was opened before authentication"
        );
        stop.send(true).unwrap();
        let report = timeout(Duration::from_secs(2), host)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(report.captured, 0);
    }
    #[tokio::test]
    async fn unscoped_listeners_are_rejected_without_creating_an_invitation() {
        let (mut config, file) = config();
        config.bind = "0.0.0.0:0".parse().unwrap();
        let (_stop, rx) = watch::channel(false);
        assert!(serve(config, rx).await.is_err());
        assert!(!file.0.exists());
    }
    #[tokio::test]
    async fn oversized_signaling_is_rejected_before_allocating_its_body() {
        let (mut writer, mut reader) = tokio::io::duplex(8);
        writer.write_u32(u32::MAX).await.unwrap();
        assert!(read_message::<Offer>(&mut reader).await.is_err());
    }
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires Sway/foot and a Linux host with no active Sway or physical X11 outputs"]
    async fn linux_host_creates_headless_display_streams_and_accepts_input() {
        use crate::capabilities::Capability;
        use crate::device_auth::PairingControl;
        use crate::device_trust::{Permissions, TrustStore};
        use crate::native_input::InputCommand;
        use crate::shared_host::{Access, SessionContext, SessionGate};
        use crate::virtual_display::Manager;
        let root = tempfile::tempdir().unwrap();
        // The process-global Manager resolves its private store once. Point it
        // at the isolated profile before the host touches any display settings.
        std::env::set_var("XDG_DATA_HOME", root.path().join("xdg-data"));
        std::env::set_var("XDG_STATE_HOME", root.path().join("xdg-state"));
        let paths = crate::Config {
            data_dir: root.path().join("host"),
            state_dir: root.path().join("state"),
            signaling_host: String::new(),
        };
        let trust = TrustStore::open(paths.at("device-trust")).unwrap();
        let client = TrustStore::open(root.path().join("client"))
            .unwrap()
            .card("Generated client");
        let mut details = Permissions::CONTROL.details();
        details.manage_server = true;
        let permissions = Permissions::CONTROL.with_details(details);
        trust.authorize(client.clone(), permissions).unwrap();
        let (sender, _) = mpsc::unbounded_channel();
        let access = Arc::new(Access {
            store: trust,
            name: "Generated host".into(),
            pairing: Arc::new(PairingControl::new(sender)),
            sessions: Arc::new(SessionGate::with_host_reports(&paths, &paths.data_dir)),
        });
        let lease = access.claim(&client.id()).unwrap();
        let (mut config, file) = config();
        config.session = Some(SessionContext {
            access,
            peer: client.id(),
            permissions,
            session_id: Some(lease.id().into()),
            browser_share: None,
        });
        config.source = CaptureSource::Desktop { initial_monitor: None };
        config.allow_input = true;
        config.fps = 10;
        config.bitrate_kbps = 1500;
        config.encoder = EncoderPreference::Software;
        config.session_limit = Some(Duration::from_secs(20));
        let (host_stop, rx) = watch::channel(false);
        let host = tokio::spawn(serve(config, rx));
        let invite = invitation(&file).await;
        let stats = Arc::new(MediaStats::default());
        let observed = stats.clone();
        let (frames, mut images) = frame_channel();
        let (view_stop, rx) = watch::channel(false);
        let (input, receive) = crate::native_input::channel(true);
        let viewer = tokio::spawn(async move {
            view_with_input(&invite, frames, observed, rx, receive).await
        });
        let validation = timeout(Duration::from_secs(20), async {
            while stats.decoded_total.load(Ordering::Acquire) < 3 {
                while let Ok(frame) = images.try_recv() {
                    ensure!((frame.1, frame.2) == (1920, 1080), "unexpected decoded frame size");
                }
                ensure!(!viewer.is_finished(), "viewer ended before decoding a headless desktop");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut catalog = None;
            while Instant::now() < deadline {
                if let Ok(id) = stats
                    .virtual_displays
                    .request(crate::native_virtual_display::Request::Inspect)
                {
                    let reply_deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < reply_deadline {
                        if let Some(reply) = stats.virtual_displays.take_response(id) {
                            catalog = Some(reply);
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    if catalog.is_some() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let Some(crate::native_virtual_display::Response::Snapshot {
                status,
                displays,
                ..
            }) = catalog
            else {
                bail!("virtual display management did not return a snapshot");
            };
            ensure!(
                status.supported,
                "Linux virtual display backend reported unsupported: {}",
                status.explanation
            );
            ensure!(
                displays
                    .iter()
                    .any(|display| display.source == "HEADLESS-1" && display.active),
                "headless display missing from virtual display catalog: {displays:?}"
            );
            let input_deadline = Instant::now() + Duration::from_secs(5);
            while !stats.capabilities.allows(Capability::Input) {
                ensure!(Instant::now() < input_deadline, "remote input was not granted");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            input.send(InputCommand::Absolute { x: 16_384, y: 16_384 })?;
            input.send(InputCommand::Button {
                button: uu_input::MouseButton::Left,
                pressed: true,
            })?;
            input.send(InputCommand::Button {
                button: uu_input::MouseButton::Left,
                pressed: false,
            })?;
            input.send(InputCommand::Key {
                usage: 0x04,
                pressed: true,
            })?;
            input.send(InputCommand::Key {
                usage: 0x04,
                pressed: false,
            })?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        view_stop.send_replace(true);
        host_stop.send_replace(true);
        let viewer_result = timeout(Duration::from_secs(5), viewer).await.unwrap().unwrap();
        let host_result = timeout(Duration::from_secs(15), host).await.unwrap().unwrap();
        let _ = Manager::shared().shutdown_manual();
        validation.unwrap().unwrap();
        viewer_result.unwrap();
        let report = host_result.unwrap();
        assert!(
            report.sent >= 3 && report.captured >= report.sent,
            "host did not stream desktop frames: {report:?}"
        );
        assert!(
            report.input_events >= 3,
            "host did not receive remote input: {report:?}"
        );
        assert!(
            report.input_errors == 0,
            "remote input failed: {report:?}"
        );
        assert_eq!(uu_capture::wayland_socket(), None);
        drop(lease);
    }
}

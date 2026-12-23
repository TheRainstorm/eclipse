//! Native single-track WebRTC. Shares the receive pipeline, not UU control channels.
use crate::{
    direct_ice::PathPolicy,
    media::{FrameSender, MediaStats},
    rtx::RepairBus,
};
use anyhow::{ensure, Context, Result};
use uu_proto::media::VideoCodec;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{net::UdpSocket, sync::watch, time::timeout};
use webrtc::{
    api::{
        interceptor_registry::register_default_interceptors, media_engine::MediaEngine,
        setting_engine::SettingEngine, APIBuilder,
    },
    ice::{
        network_type::NetworkType,
        udp_mux::{UDPMux, UDPMuxDefault},
        udp_network::UDPNetwork,
    },
    ice_transport::ice_candidate_type::RTCIceCandidateType,
    interceptor::registry::Registry,
    peer_connection::{
        configuration::RTCConfiguration, peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription, RTCPeerConnection,
    },
    rtp_transceiver::{
        rtp_codec::{RTCRtpCodecCapability, RTPCodecType},
        rtp_transceiver_direction::RTCRtpTransceiverDirection,
        RTCRtpTransceiverInit,
    },
    track::track_local::{track_local_static_rtp::TrackLocalStaticRTP,TrackLocalWriter, TrackLocal},
    util::vnet::{interface::Interface, net::Net},
};

mod codec_cache;

#[cfg(all(test,target_os="linux"))]
pub(crate) mod socket_lifetime_test;
#[cfg(all(test,target_os="linux"))]
mod forwarded_test;
#[cfg(all(test,target_os="linux"))]
mod turn_test;
#[cfg(test)]
mod ice_startup_test;

// ICMP port-unreachable replies during ICE probing are not a teardown of this
// connectionless socket. Otherwise Windows reports 10054 to the mux, whose
// reader exits before authenticated peer-reflexive checks can arrive.
#[cfg(windows)]
pub(crate) fn configure_udp_probing(socket: &UdpSocket) -> std::io::Result<()> {
    use std::{os::windows::io::AsRawSocket, ptr::{null_mut}, mem::size_of};
    use windows_sys::Win32::Networking::WinSock::{WSAIoctl, WSAGetLastError, SIO_UDP_CONNRESET, SOCKET_ERROR};
    let report_reset: u32 = 0;
    let mut returned = 0;
    let result = unsafe { WSAIoctl(socket.as_raw_socket() as _, SIO_UDP_CONNRESET,
        (&report_reset as *const u32).cast(), size_of::<u32>() as u32,
        null_mut(), 0, &mut returned, null_mut(), None) };
    if result == SOCKET_ERROR { return Err(std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() })); }
    Ok(())
}

fn opus_capability(red:bool)->RTCRtpCodecCapability {
    RTCRtpCodecCapability {mime_type:if red{"audio/red"}else{"audio/opus"}.into(),clock_rate:48_000,channels:2,
        sdp_fmtp_line:if red{"111/111"}else{"minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1"}.into(),..Default::default()}
}
/// Only an active receiving audio section can request system-output access.
pub(crate) fn offered_audio(description:&RTCSessionDescription)->Result<Option<bool>> {
    let sdp=description.unmarshal()?;
    for media in &sdp.media_descriptions {
        let direction=media.attributes.iter().chain(&sdp.attributes).find(|a|matches!(a.key.as_str(),"sendonly"|"recvonly"|"sendrecv"|"inactive"));
        if media.media_name.media!="audio" || media.media_name.port.value==0
            ||direction.is_some_and(|a|matches!(a.key.as_str(),"sendonly"|"inactive")){continue;}
        let codec=|pt:&str,name:&str|media.media_name.formats.iter().any(|f|f==pt)
            &&media.attributes.iter().any(|a|a.key=="rtpmap"&&a.value.as_ref().is_some_and(|v|v.eq_ignore_ascii_case(&format!("{pt} {name}/48000/2"))));
        if codec("111","opus") {return Ok(Some(codec("112","red")));}
        // A browser may assign a different dynamic payload type. The bound
        // RTP track rewrites the outgoing payload type for its negotiated
        // codec. RED's embedded payload mapping must still be exact.
        if media.media_name.formats.iter().any(|pt|codec(pt,"opus")) {return Ok(Some(false));}
    }
    Ok(None)
}
pub(crate) struct AudioSender {
    track:Arc<TrackLocalStaticRTP>,red:bool,sequence:u16,base:u32,previous:Option<(u32,bytes::Bytes)>,
}
impl AudioSender {
    pub(crate) fn new(track:Arc<TrackLocalStaticRTP>,red:bool)->Self {
        Self {track,red,sequence:rand::random(),base:rand::random(),previous:None}
    }
    pub async fn send(&mut self,frame:uu_media::audio_capture::EncodedAudio)->Result<usize> {
        let timestamp=self.base.wrapping_add(frame.sample_index as u32);
        let payload=if self.red {
            let previous=self.previous.as_ref().and_then(|(old,data)|{
                let offset=timestamp.wrapping_sub(*old);(offset>0&&offset<16384).then_some((offset as u16,data.as_ref()))
            });uu_media::audio_red::pack(111,&frame.data,previous)?
        }else{frame.data.clone()};
        ensure!(payload.len()<=uu_media::audio_red::MAX_PAYLOAD,"native audio exceeds datagram budget");
        let size=payload.len();
        let written=self.track.write_rtp(&webrtc::rtp::packet::Packet {header:webrtc::rtp::header::Header {
            version:2,payload_type:if self.red{112}else{111},sequence_number:self.sequence,timestamp,marker:self.previous.as_ref().map_or(true,|(old,_)|timestamp.wrapping_sub(*old)>frame.samples),..Default::default()
        },payload}).await?;
        ensure!(written>0,"audio track has no negotiated active binding");
        self.sequence=self.sequence.wrapping_add(1);self.previous=Some((timestamp,frame.data));Ok(size)
    }
}

/// IP connections use the authenticated TCP peer as their only media IP.
/// A host behind port forwarding cannot advertise its public interface itself;
/// retaining its private candidate would either fail or contact another LAN.
fn pin_candidates(sdp: &str, peer_ip: IpAddr) -> Result<String> {
    ensure!(!peer_ip.is_unspecified() && !peer_ip.is_multicast(), "invalid native signaling peer");
    let mut candidates = 0usize;
    let mut pinned = String::with_capacity(sdp.len());
    for line in sdp.lines() {
        let Some(raw) = line.strip_prefix("a=candidate:") else {
            pinned.push_str(line); pinned.push_str("\r\n"); continue;
        };
        let mut words: Vec<_> = line.split_whitespace().collect();
        ensure!(
            words.len() >= 8
                && words[2].eq_ignore_ascii_case("udp")
                && words[6] == "typ"
                && words[7] == "host",
            "native LAN mode accepts UDP host candidates only"
        );
        let address: IpAddr = words[4]
            .parse()
            .context("native LAN candidate needs a numeric address")?;
        ensure!(!address.is_unspecified() && !address.is_multicast()
            && address.is_ipv4() == peer_ip.is_ipv4(), "invalid native IP candidate address");
        // Let the existing ICE parser validate component/priority/port too.
        webrtc::ice::candidate::candidate_base::unmarshal_candidate(raw)
            .context("invalid native IP candidate")?;
        let peer = peer_ip.to_string();
        words[4] = &peer;
        pinned.push_str(&words.join(" ")); pinned.push_str("\r\n");
        candidates += 1;
    }
    ensure!(
        candidates > 0,
        "native LAN peer did not provide a media candidate"
    );
    Ok(pinned)
}

fn h264_capability() -> RTCRtpCodecCapability {
    use webrtc::rtp_transceiver::RTCPFeedback;
    RTCRtpCodecCapability {
        mime_type: "video/H264".into(),
        clock_rate: 90_000,
        // Baseline receive capability through level 5.2 (including 4K60).
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=420034"
            .into(),
        rtcp_feedback: vec![
            RTCPFeedback {
                typ: "nack".into(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".into(),
                parameter: "pli".into(),
            },
            RTCPFeedback {
                typ: "ccm".into(),
                parameter: "fir".into(),
            },
        ],
        ..Default::default()
    }
}

fn video_capability(codec:VideoCodec)->RTCRtpCodecCapability {
    let mut capability=h264_capability();
    match codec {
        VideoCodec::H264=>{},
        VideoCodec::Hevc=>{capability.mime_type="video/H265".into();capability.sdp_fmtp_line="profile-id=1;tier-flag=1;level-id=156;sprop-max-don-diff=0".into();},
        VideoCodec::Av1=>{capability.mime_type="video/AV1".into();capability.sdp_fmtp_line="profile=0;level-idx=14;tier=1".into();},
        VideoCodec::Pyrowave=>{capability.mime_type="video/PYROWAVE".into();capability.sdp_fmtp_line=uu_proto::media::PYROWAVE_FMTP.into();},
    }capability
}
fn video_color_capability(codec:VideoCodec,hdr:bool)->RTCRtpCodecCapability {
    let mut capability=video_capability(codec);
    if hdr && codec==VideoCodec::Hevc {capability.sdp_fmtp_line=capability.sdp_fmtp_line.replace("profile-id=1;","profile-id=2;");}
    capability
}
pub(crate) fn offers_codec(description:&RTCSessionDescription,codec:VideoCodec)->bool{
    if codec==VideoCodec::Pyrowave {
        let Ok(sdp)=description.unmarshal() else{return false};
        return sdp.media_descriptions.iter().filter(|m|m.media_name.media=="video"&&m.media_name.port.value!=0).any(|media|
            media.media_name.formats.iter().any(|pt|
                media.attributes.iter().any(|a|a.key=="rtpmap"&&a.value.as_ref().is_some_and(|v|v.split_once(' ').is_some_and(|(p,m)|p==pt&&m.eq_ignore_ascii_case("PYROWAVE/90000"))))
                &&media.attributes.iter().any(|a|a.key=="fmtp"&&a.value.as_ref().is_some_and(|v|v.split_once(' ').is_some_and(|(p,f)|p==pt&&pyrowave_format(f))))));
    }
    let name=match codec {VideoCodec::H264=>"H264/90000",VideoCodec::Hevc=>"H265/90000",VideoCodec::Av1=>"AV1/90000",VideoCodec::Pyrowave=>unreachable!()};
    let mut video=false;let mut payloads=Vec::new();
    for line in description.sdp.lines().map(str::trim){
        if let Some(media)=line.strip_prefix("m="){
            video=media.starts_with("video ");payloads.clear();
            if video {payloads.extend(media.split_whitespace().skip(3).filter_map(|v|v.parse::<u8>().ok()));}
        }
        if video {if let Some(value)=line.strip_prefix("a=rtpmap:"){
            if let Some((pt,format))=value.split_once(' ') {
                if format.eq_ignore_ascii_case(name)&&pt.parse::<u8>().ok().is_some_and(|pt|payloads.contains(&pt)){return true;}
            }
        }}
    }false
}
pub(crate) fn pyrowave_format(value:&str)->bool {
    let mut fields=value.split(';').map(str::trim).collect::<Vec<_>>();fields.sort_unstable();
    let mut required=uu_proto::media::PYROWAVE_FMTP.split(';').collect::<Vec<_>>();required.sort_unstable();fields==required
}
/// A 10-bit claim must also match the negotiated RTP profile.
pub(crate) fn offers_hdr_codec(description:&RTCSessionDescription,codec:VideoCodec)->bool {
    let (mime,name,profile)=match codec {VideoCodec::Hevc=>("H265/90000","profile-id","2"),VideoCodec::Av1=>("AV1/90000","profile","0"),VideoCodec::H264|VideoCodec::Pyrowave=>return false};
    let Ok(sdp)=description.unmarshal() else{return false};
    sdp.media_descriptions.iter().filter(|m|m.media_name.media=="video"&&m.media_name.port.value!=0).any(|media| {
        media.media_name.formats.iter().any(|pt| {
            let mapped=media.attributes.iter().any(|a|a.key=="rtpmap"&&a.value.as_ref().is_some_and(|v|v.split_once(' ').is_some_and(|(p,m)|p==pt&&m.eq_ignore_ascii_case(mime))));
            mapped&&media.attributes.iter().any(|a|a.key=="fmtp"&&a.value.as_ref().is_some_and(|v|v.split_once(' ').is_some_and(|(p,params)|p==pt&&params.split(';').any(|v|v.trim().split_once('=').is_some_and(|(n,v)|n.eq_ignore_ascii_case(name)&&v.trim()==profile)))))
        })
    })
}
pub(crate) async fn receive_codecs(stats:&MediaStats)->Vec<VideoCodec>{
    if let Some(codecs)=stats.native_codec_capabilities.get(){return codecs.clone();}
    let mut codecs=vec![VideoCodec::H264];
    let kind=stats.decoder_kind();
    // Each probe owns its decoder/device. Prepare the independent formats in
    // parallel so unavailable drivers cannot add two five-second waits before
    // the first offer. Only formats producing valid images are advertised.
    let probe=|codec|async move {
        let started=std::time::Instant::now();
        let result=timeout(Duration::from_secs(5),tokio::task::spawn_blocking(move||match codec {
            VideoCodec::Hevc=>uu_media::hevc::probe_decoder_with_kind(kind),VideoCodec::Av1=>uu_media::av1::probe_decoder_with_kind(kind),VideoCodec::Pyrowave=>{
                if kind==uu_media::DecoderKind::Software {Err(uu_media::CodecError::Unsupported(codec))}else{uu_media::pyrowave::probe_decoder()}
            },VideoCodec::H264=>unreachable!()
        })).await;
        let (available,reason)=match result {
            Ok(Ok(Ok(())))=>(true,String::new()),
            Ok(Ok(Err(error)))=>(false,error.to_string().chars().take(384).collect()),
            Ok(Err(_))=>(false,"decoder probe worker failed".into()),
            Err(_)=>(false,"decoder probe exceeded 5 seconds".into()),
        };
        stats.diagnostics.record(serde_json::json!({"event":"native_decoder_probe","codec":codec,"available":available,"reason":reason,"elapsed_us":started.elapsed().as_micros().min(u64::MAX as u128) as u64}));
        (codec,available)
    };
    if stats.native_quality_request.get().is_some_and(|r|r.codec==Some(VideoCodec::Pyrowave)) {
        let (codec,available)=probe(VideoCodec::Pyrowave).await;if available{codecs.push(codec);}
    }else if let Some(cached) = codec_cache::load_default(kind) {
        if cached.d3d11va_av1_validated {
            uu_media::mark_d3d11va_av1_validated(true);
        }
        if cached.hevc {
            codecs.push(VideoCodec::Hevc);
        }
        if cached.av1 {
            codecs.push(VideoCodec::Av1);
        }
        stats.diagnostics.record(serde_json::json!({
            "event": "native_decoder_probe",
            "cached": true,
            "hevc": cached.hevc,
            "av1": cached.av1,
            "elapsed_us": 0u64,
        }));
    }else{
        let (hevc,av1)=tokio::join!(probe(VideoCodec::Hevc),probe(VideoCodec::Av1));
        for (codec,available) in [hevc,av1] {if available {codecs.push(codec);}}
        codec_cache::save_default(
            kind,
            &codec_cache::CachedCodecs {
                hevc: hevc.1,
                av1: av1.1,
                d3d11va_av1_validated: uu_media::d3d11va_av1_validated(),
            },
        );
    }
    let _=stats.native_codec_capabilities.set(codecs.clone());codecs
}

pub(crate) struct NativePeer {
    ip_route: Option<crate::direct_ice::IpRoute>,
    pub(crate) embedded_tailnet: bool,
    /// Frozen for this offer, independently of later output changes or media epochs.
    pub hdr_codecs: Vec<VideoCodec>,
    pub diagnostics: Arc<crate::native_diagnostics::Diagnostics>,
    _diagnostic_monitor: crate::native_diagnostics::Monitor,
    pub tasks: Arc<crate::native_tasks::Tasks>,
    socket_trace:Option<Arc<crate::socket_trace::Observation>>,
    trace_receivers:Option<Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>>,
    _connection_monitor:Option<crate::connection_info::Monitor>,
    pub pc: Arc<RTCPeerConnection>,
    mux: Option<Arc<UDPMuxDefault>>,
    mux_worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    io: Option<crate::native_io::Owner>,
    pub repairs: Arc<RepairBus>,
    fec: Arc<crate::native_fec::Transport>,
    pub states: watch::Receiver<RTCPeerConnectionState>,
    closed: AtomicBool,
    development_relay: bool,
    path_policy: PathPolicy,
    omitted_remote_relays: Mutex<Vec<SocketAddr>>,
    pending_decoder: Arc<Mutex<Option<crate::media::PreparedVideoDecoder>>>,
    wlan: Mutex<Option<crate::wlan_streaming::Guard>>,
    #[cfg(windows)]
    qos_socket: Option<Arc<UdpSocket>>,
    #[cfg(windows)]
    qos: Mutex<Option<crate::native_qos::Guard>>,
    #[cfg(windows)]
    qos_started: AtomicBool,
    #[cfg(windows)]
    authenticated_ip: Mutex<Option<IpAddr>>,
}
impl NativePeer {
    pub async fn new(
        local_ip: IpAddr,
        stats: Option<Arc<MediaStats>>,
        sender: bool,
    ) -> Result<Self> {
        Self::new_with_advertised(local_ip, local_ip, stats, sender).await
    }
    /// The optional address comes from the authenticated broker's observation
    /// of this client's TCP connection. UDP stays bound to the local interface;
    /// remote candidate IPs are pinned to the authenticated signaling peer.
    pub async fn new_with_advertised(
        local_ip: IpAddr,
        advertised_ip: IpAddr,
        stats: Option<Arc<MediaStats>>,
        sender: bool,
    ) -> Result<Self> {
        Self::new_lan(local_ip, advertised_ip, Default::default(), stats, sender,
            crate::socket_trace::Observation::configured()?).await
    }
    async fn new_lan(local_ip: IpAddr, advertised_ip: IpAddr, ports: crate::stream_ports::UdpRange, stats: Option<Arc<MediaStats>>,
        sender: bool, observation: Option<Arc<crate::socket_trace::Observation>>) -> Result<Self> {
        let dedicated=crate::native_io::requested(sender)?;
        Self::new_lan_io(local_ip,advertised_ip,ports,stats,sender,observation,dedicated).await
    }
    async fn new_lan_io(local_ip: IpAddr,advertised_ip: IpAddr,ports: crate::stream_ports::UdpRange,stats: Option<Arc<MediaStats>>,sender: bool,observation: Option<Arc<crate::socket_trace::Observation>>,dedicated:bool)->Result<Self> {
        crate::install_crypto_provider();
        ensure!(
            !local_ip.is_unspecified() && !local_ip.is_multicast(),
            "native media requires a concrete local address"
        );
        ensure!(!advertised_ip.is_unspecified() && !advertised_ip.is_multicast()
            && local_ip.is_ipv4() == advertised_ip.is_ipv4(), "invalid native advertised address");
        // The old ICE enumerator unconditionally excludes loopback, even with
        // an explicit IP filter. Supply its public Net::Ifs API a documentation
        // address for enumeration only; the UDP mux is still a real OS socket
        // bound to local_ip and 1:1 mapping advertises the authenticated address.
        // This requires no physical adapter, STUN, virtual router or vendor patch.
        let enumeration = if local_ip.is_loopback() {
            let gather_ip = if local_ip.is_ipv4() {
                "192.0.2.1".parse::<IpAddr>()?
            } else {
                "2001:db8::1".parse::<IpAddr>()?
            };
            let mut interface = Interface::new("eclipse-loopback-enumeration".into(), Vec::new());
            interface.add_addr(Interface::convert(SocketAddr::new(gather_ip, 0), None)?);
            Some((gather_ip, Arc::new(Net::Ifs(vec![interface]))))
        } else { None };
        let gather_ip = enumeration.as_ref().map_or(local_ip, |(ip, _)| *ip);
        let diagnostics=crate::native_diagnostics::Diagnostics::new(stats.as_ref(),sender);
        eprintln!("{}",serde_json::json!({"event":"native_dedicated_io_policy","requested":dedicated,"actual":dedicated,"sender":sender}));
        #[cfg(windows)]
        crate::native_qos::event(serde_json::json!({"action":"policy","requested":crate::native_qos::requested(sender),"sender":sender}));
        #[cfg(all(test,target_os="linux"))]
        let mut original_socket = None;
        let (mux,io,qos_socket,mux_worker)=if dedicated {
            let (mux,io)=crate::native_io::Owner::start_diagnosed(local_ip,ports,observation.clone(),diagnostics.clone()).await?;
            (mux,Some(io),None::<Arc<UdpSocket>>,None)
        } else {
        let socket = crate::stream_ports::udp(local_ip, ports)?;
        #[cfg(all(test,target_os="linux"))]
        { original_socket = Some(socket_lifetime_test::capture(&socket)?); }
        #[cfg(windows)]
        configure_udp_probing(&socket).context("cannot configure native UDP probing")?;
        #[cfg(windows)]
        let (params,qos_socket)=if crate::native_qos::requested(sender) {
            let socket=Arc::new(socket);
            let params=crate::native_diagnostics::udp_params(crate::native_qos::SharedSocket(socket.clone()),observation.clone(),diagnostics.clone());
            (params,Some(socket))
        } else {
            let params=crate::native_diagnostics::udp_params(socket,observation.clone(),diagnostics.clone());
            (params,None)
        };
        #[cfg(not(windows))]
        let params=crate::native_diagnostics::udp_params(socket,observation.clone(),diagnostics.clone());
        #[cfg(not(windows))]
        let qos_socket=None::<Arc<UdpSocket>>;
        { let (mux, worker) = UDPMuxDefault::new_with_worker(params); (mux,None,qos_socket,Some(worker)) }
        };
        let mut settings = SettingEngine::default();
        crate::srtp_policy::configure(&mut settings);
        settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
        settings.set_network_types(vec![if local_ip.is_ipv4() {
            NetworkType::Udp4
        } else {
            NetworkType::Udp6
        }]);
        if let Some((_, interfaces)) = enumeration { settings.set_vnet(Some(interfaces)); }
        settings.set_ip_filter(Box::new(move |ip| ip == gather_ip));
        settings.set_nat_1to1_ips(vec![advertised_ip.to_string()], RTCIceCandidateType::Host);
        settings.set_udp_network(UDPNetwork::Muxed(mux.clone()));
        let mut peer=match Self::build_with_io(settings,mux,io,RTCConfiguration::default(),stats,sender,diagnostics).await {
            Ok(peer) => peer,
            Err(error) => { retire_mux_worker(mux_worker).await; return Err(error); }
        };
        peer.mux_worker = Mutex::new(mux_worker);
        #[cfg(not(windows))]
        let _=qos_socket;
        peer.socket_trace=observation;
        #[cfg(windows)]
        {peer.qos_socket=qos_socket;}
        #[cfg(all(test,target_os="linux"))]
        if let Some(original) = original_socket {
            socket_lifetime_test::record(original, peer.mux.as_ref().unwrap());
        }
        Ok(peer)
    }

    async fn build_with_io(settings:SettingEngine,mux:Arc<UDPMuxDefault>,io:Option<crate::native_io::Owner>,configuration:RTCConfiguration,stats:Option<Arc<MediaStats>>,sender:bool,diagnostics:Arc<crate::native_diagnostics::Diagnostics>)->Result<Self> {
        match Self::build(settings,Some(mux.clone()),configuration,stats,sender,diagnostics).await {
            Ok(mut peer)=>{peer.io=io;Ok(peer)},
            Err(e)=>{let _=mux.close().await;if let Some(io)=io {io.stop().await.context("failed PC build I/O cleanup")?;}Err(e)}
        }
    }

    async fn new_tailnet(
        node: &crate::tailscale::Bridge, route: crate::direct_ice::IpRoute,
        ports: crate::stream_ports::UdpRange, stats: Option<Arc<MediaStats>>, sender: bool,
    ) -> Result<Self> {
        crate::install_crypto_provider();
        let socket = node.udp(route, ports).await?;
        let diagnostics = crate::native_diagnostics::Diagnostics::new(stats.as_ref(), sender);
        let params = crate::native_diagnostics::udp_params(socket, None, diagnostics.clone());
        // Give ICE only the address actually assigned to this userspace node.
        // Neither the loopback IPC endpoint nor physical interfaces are routable here.
        let mut interface = Interface::new("eclipse-tailnet".into(), Vec::new());
        interface.add_addr(Interface::convert(SocketAddr::new(route.local, 0), None)?);
        let mut settings = SettingEngine::default();
        crate::srtp_policy::configure(&mut settings);
        settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
        settings.set_vnet(Some(Arc::new(Net::Ifs(vec![interface]))));
        settings.set_ip_filter(Box::new(move |ip| ip == route.local));
        settings.set_network_types(vec![if route.local.is_ipv4() { NetworkType::Udp4 } else { NetworkType::Udp6 }]);
        let (mux, worker) = UDPMuxDefault::new_with_worker(params);
        settings.set_udp_network(UDPNetwork::Muxed(mux.clone()));
        match Self::build_with_io(settings, mux, None, RTCConfiguration::default(), stats, sender, diagnostics).await {
            Ok(mut peer) => {
                peer.mux_worker = Mutex::new(Some(worker));
                peer.ip_route = Some(route);
                peer.embedded_tailnet = true;
                Ok(peer)
            }
            Err(error) => { retire_mux_worker(Some(worker)).await; Err(error) }
        }
    }

    /// Internet mode enumerates interfaces and obtains mapped addresses using
    /// STUN. Unlike LAN mode it does not pin media to a signaling server's IP.
    pub async fn new_direct(ice: &crate::direct_ice::InternetIce, stats: Option<Arc<MediaStats>>, sender: bool) -> Result<Self> {
        let ports = ice.udp_range;
        ports.validate()?;
        if let Some(node) = &ice.tailnet {
            let route = ice.ip_route.context("Tailscale requires a signaling route")?;
            return Self::new_tailnet(node, route, ports, stats, sender).await;
        }
        if let Some(route)=ice.ip_route {
            let mut peer=Self::new_lan(route.local, route.local, ports, stats, sender,
                crate::socket_trace::Observation::configured()?).await?;
            peer.ip_route=Some(route);
            return Ok(peer);
        }
        crate::install_crypto_provider();
        let mut settings = SettingEngine::default();
        crate::srtp_policy::configure(&mut settings);
        settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
        let public_ipv4_direct = ice.path() == PathPolicy::PublicIpv4Direct;
        settings.set_network_types(if public_ipv4_direct {vec![NetworkType::Udp4]} else {vec![NetworkType::Udp4, NetworkType::Udp6]});
        if ice.path() == PathPolicy::RelayOnly {
            settings.set_relay_acceptance_min_wait(Some(Duration::ZERO));
        }
        settings.set_udp_network(UDPNetwork::Ephemeral(webrtc::ice::udp_network::EphemeralUDP::new(ports.first, ports.last)?));
        let diagnostics=crate::native_diagnostics::Diagnostics::new(stats.as_ref(),sender);
        let mut peer=Self::build(settings, None, ice.configuration(), stats, sender,diagnostics).await?;
        peer.development_relay=ice.development_relay();
        peer.path_policy = ice.path();
        // Discovery uses network resources only. Start it before waiting for
        // the remote offer or opening capture/encoding; description() still
        // sends a complete candidate set after media preparation succeeds.
        if let Err(error) = peer.pc.gather_ice_candidates().await {
            peer.close().await;
            return Err(error.into());
        }
        Ok(peer)
    }

    async fn build(settings: SettingEngine, mux: Option<Arc<UDPMuxDefault>>, configuration: RTCConfiguration,
        stats: Option<Arc<MediaStats>>, sender: bool,diagnostics:Arc<crate::native_diagnostics::Diagnostics>) -> Result<Self> {
        let mut media = MediaEngine::default();
        let codecs=match &stats {Some(stats) if !sender=>receive_codecs(stats).await,_=>vec![VideoCodec::H264,VideoCodec::Hevc,VideoCodec::Av1,VideoCodec::Pyrowave]};
        for codec in codecs {
            let pt=match codec {VideoCodec::H264=>102,VideoCodec::Hevc=>104,VideoCodec::Av1=>106,VideoCodec::Pyrowave=>118};
            media.register_codec(webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters {
                capability:video_capability(codec),payload_type:pt,..Default::default()
            },RTPCodecType::Video)?;
            media.register_codec(webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters {
                capability:RTCRtpCodecCapability {mime_type:"video/rtx".into(),clock_rate:90_000,sdp_fmtp_line:format!("apt={pt}"),..Default::default()},payload_type:pt+1,..Default::default()
            },RTPCodecType::Video)?;
        }
        let hdr_codecs=if sender {vec![VideoCodec::Hevc,VideoCodec::Av1]}else if let Some(stats)=&stats {
            let output_available = match (stats.native_hdr_requested.get(),stats.native_hdr_output.get()) {
                (Some(false), _) => false,
                (_, Some(window)) => {
                    let status=window.supported().await;
                    stats.diagnostics.record(serde_json::json!({"event":"native_hdr_output_probe","status":status}));
                    status==crate::native_color::output::OutputStatus::PresentedHdr
                },
                (_, None) => stats.native_hdr_capable.load(Ordering::Acquire),
            };
            if output_available {
                if let Some(cached)=stats.native_hdr_codecs.get(){cached.clone()}else{
                    let probe=|codec|async move {
                        let kind=stats.decoder_kind();
                        let result=timeout(Duration::from_secs(5),tokio::task::spawn_blocking(move||uu_media::hdr::probe_decoder(codec,kind))).await;
                        let available=matches!(result,Ok(Ok(Ok(()))));
                        stats.diagnostics.record(serde_json::json!({"event":"native_hdr_decoder_probe","codec":codec,"available":available}));
                        (codec,available)
                    };
                    let (hevc,av1)=tokio::join!(probe(VideoCodec::Hevc),probe(VideoCodec::Av1));
                    let codecs=vec![hevc,av1].into_iter().filter_map(|(c,ok)|ok.then_some(c)).collect::<Vec<_>>();
                    let _=stats.native_hdr_codecs.set(codecs.clone());codecs
                }
            }else{Vec::new()}
        }else{Vec::new()};
        if hdr_codecs.contains(&VideoCodec::Hevc) {
            media.register_codec(webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters{capability:video_color_capability(VideoCodec::Hevc,true),payload_type:108,..Default::default()},RTPCodecType::Video)?;
            media.register_codec(webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters{capability:RTCRtpCodecCapability{mime_type:"video/rtx".into(),clock_rate:90_000,sdp_fmtp_line:"apt=108".into(),..Default::default()},payload_type:109,..Default::default()},RTPCodecType::Video)?;
        }
        media.register_codec(
            webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters {
                capability: opus_capability(false), payload_type: 111, ..Default::default()
            }, RTPCodecType::Audio,
        )?;
        media.register_codec(webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters {
            capability:opus_capability(true),payload_type:112,..Default::default()
        },RTPCodecType::Audio)?;
        let repairs = RepairBus::new(stats.clone());
        let mut registry = if sender {
            register_default_interceptors(Registry::new(), &mut media)?
        } else {
            let registry =
                webrtc::api::interceptor_registry::configure_rtcp_reports(Registry::new());
            webrtc::api::interceptor_registry::configure_twcc_receiver_only(registry, &mut media)?
        };
        registry.add(Box::new(crate::rtx::RepairTap(repairs.clone())));
        let api = APIBuilder::new()
            .with_media_engine(media)
            .with_setting_engine(settings)
            .with_interceptor_registry(registry)
            .build();
        // Each connection owns an independent request. Opening is a low-rate
        // blocking boundary; cancellation drops the unclaimed task result.
        let wlan=if let Some(requested)=crate::wlan_streaming::experiment_request() {
            tokio::task::spawn_blocking(move||crate::wlan_streaming::Guard::acquire(uuid::Uuid::new_v4().to_string(),requested)).await.ok()
        }else{None};
        let pc = match api.new_peer_connection(configuration).await {
            Ok(pc) => Arc::new(pc),
            Err(e) => {
                if let Some(mux) = &mux { let _ = mux.close().await; }
                return Err(e.into());
            }
        };
        let (tx, states) = watch::channel(RTCPeerConnectionState::New);
        let peer_log=diagnostics.clone();
        pc.on_peer_connection_state_change(Box::new(move |state| {
            peer_log.record(serde_json::json!({"event":"native_peer_state","state":state.to_string()}));
            let _ = tx.send(state);
            Box::pin(async {})
        }));
        let ice_log=diagnostics.clone();
        pc.on_ice_connection_state_change(Box::new(move |state| {
            ice_log.record(serde_json::json!({"event":"native_ice_state","state":state.to_string()}));
            Box::pin(async {})
        }));
        Ok(Self {
            ip_route:None,
            embedded_tailnet:false,
            hdr_codecs,
            _diagnostic_monitor:diagnostics.monitor(&pc),
            diagnostics,
            tasks: Arc::default(),
            io:None,
            socket_trace:None,
            trace_receivers:Some(Arc::new(Mutex::new(Vec::new()))),
            _connection_monitor:stats.as_ref().map(|stats|crate::connection_info::Monitor::start(&pc,stats)),
            pc,
            mux,
            mux_worker: Mutex::new(None),
            repairs,
            fec: crate::native_fec::Transport::new(sender, stats.clone()),
            states,
            closed: AtomicBool::new(false),
            development_relay:false,
            path_policy: PathPolicy::Automatic,
            omitted_remote_relays: Mutex::default(),
            pending_decoder: Arc::new(Mutex::new(None)),
            wlan: Mutex::new(wlan),
            #[cfg(windows)]
            qos_socket: None,
            #[cfg(windows)]
            qos: Mutex::new(None),
            #[cfg(windows)]
            qos_started: AtomicBool::new(false),
            #[cfg(windows)]
            authenticated_ip: Mutex::new(None),
        })
    }
    #[allow(dead_code)]
    pub async fn receiver(&self, frames: FrameSender, stats: Arc<MediaStats>) -> Result<()> {
        self.install_receiver(frames, stats, true).await
    }
    /// Defer decoder creation until `prepare_video` knows the host's negotiated
    /// codec, avoiding an unused H.264 hardware decoder open on HEVC/AV1 streams.
    pub async fn receiver_deferred(&self, frames: FrameSender, stats: Arc<MediaStats>) -> Result<()> {
        self.install_receiver(frames, stats, false).await
    }
    async fn install_receiver(&self, frames: FrameSender, stats: Arc<MediaStats>, eager_decoder: bool) -> Result<()> {
        self.fec.receiver(&self.pc).await?;
        if eager_decoder {
            // Driver startup must finish before the peer can send video, otherwise
            // the bounded AU queue can overflow while the first decoder boots.
            // Hardware handles keep their COM/VA-API state on their own OS worker;
            // moving this Send handle does not move any driver objects.
            let kind=stats.decoder_kind();
            let decoder = tokio::task::spawn_blocking(move ||uu_media::default_decoder_with_kind(kind))
                .await
                .context("native decoder initialization task failed")??;
            stats.set_backend(decoder.backend_name());
            *self.pending_decoder.lock().unwrap() = Some(crate::media::PreparedVideoDecoder{decoder,visible:None});
        }
        let prepared = self.pending_decoder.clone();
        let audio_claimed=Arc::new(AtomicBool::new(false));
        let weak = Arc::downgrade(&self.pc);
        let repairs = self.repairs.clone();
        let fec = self.fec.receive.clone();
        let trace_receivers=self.trace_receivers.clone();
        let socket_trace=self.socket_trace.clone();
        self.pc.on_track(Box::new(move |track, _, _| {
            let weak = weak.clone();
            let repairs = repairs.clone();
            let fec = fec.clone();
            let trace_receivers=trace_receivers.clone();
            let socket_trace=socket_trace.clone();
            let frames = frames.clone();
            let stats = stats.clone();
            let prepared = prepared.clone();
            let audio_claimed=audio_claimed.clone();
            Box::pin(async move {
                if track.kind() == RTPCodecType::Video {
                    if let Some(pc) = weak.upgrade() {
                        // Exactly one native video track owns the prepared
                        // decoder. Ignore duplicate/unexpected track callbacks.
                        let decoder = prepared.lock().unwrap().take();
                        let Some(decoder) = decoder else { return; };
                        let frames = match *stats.native_hdr_response.lock().unwrap() {
                            Some(hdr) => frames.with_source_white(hdr.metadata.sdr_white_nits),
                            None => frames,
                        };
                        let task=tokio::spawn(crate::media::receive_video(
                            pc,
                            track,
                            0,
                            Some(frames),
                            Some(stats),
                            repairs,
                            Some(decoder),
                            Some(fec),
                            socket_trace,
                        ));
                        if let Some(tasks)=trace_receivers{tasks.lock().unwrap().push(task);}
                    }
                } else if track.kind()==RTPCodecType::Audio && !audio_claimed.swap(true,Ordering::AcqRel) {
                    stats.capabilities.enable(crate::capabilities::Capability::Audio,true);
                    let task=tokio::spawn(crate::media::receive_audio(track,Some(stats)));
                    if let Some(tasks)=trace_receivers{tasks.lock().unwrap().push(task);}
                }
            })
        }));
        self.pc
            .add_transceiver_from_kind(
                RTPCodecType::Video,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: vec![],
                }),
            )
            .await?;
        self.pc.add_transceiver_from_kind(RTPCodecType::Audio,Some(RTCRtpTransceiverInit {
            direction:RTCRtpTransceiverDirection::Recvonly,send_encodings:vec![],
        })).await?;
        Ok(())
    }
    pub async fn prepare_video(&self, width: u32, height: u32, codec:VideoCodec,stats: &MediaStats) -> Result<()> {
        let started = std::time::Instant::now();
        let kind = stats.decoder_kind();
        let existing = self.pending_decoder.lock().unwrap().take();
        let result = tokio::task::spawn_blocking(move || {
            let mut decoder = match existing {
                Some(prepared) if prepared.decoder.codec() == codec => prepared.decoder,
                _ => uu_media::decoder_for_codec_with_kind(codec, kind)?,
            };
            decoder.prepare(width, height)?;
            Ok::<_, uu_media::CodecError>(decoder)
        }).await.context("native decoder preparation task failed")?;
        let decoder = match result {
            Ok(decoder) => decoder,
            Err(error) => {
                if codec != VideoCodec::H264 {
                    codec_cache::invalidate_default();
                }
                return Err(error.into());
            }
        };
        stats.diagnostics.record(serde_json::json!({
            "event": "native_decoder_prepare",
            "codec": codec,
            "elapsed_us": started.elapsed().as_micros().min(u64::MAX as u128) as u64,
        }));
        stats.set_backend(decoder.backend_name());
        *self.pending_decoder.lock().unwrap() = Some(crate::media::PreparedVideoDecoder{decoder,visible:Some([width,height])});
        Ok(())
    }
    /// Reuse the offered media section when encoder selection follows consent.
    /// webrtc-rs 0.11 add_track only reuses a sender with an identical generated
    /// track id; calling it here would append an unoffered m= section.
    async fn attach_sender(&self,track:Arc<dyn TrackLocal+Send+Sync>)->Result<Arc<webrtc::rtp_transceiver::rtp_sender::RTCRtpSender>> {
        if self.pc.remote_description().await.is_some() {
            for transceiver in self.pc.get_transceivers().await {
                if transceiver.kind()==track.kind() && transceiver.mid().is_some() {
                    let sender=transceiver.sender().await;
                    if sender.track().await.is_none() {
                        sender.replace_track(Some(track)).await?;
                        transceiver.set_direction(RTCRtpTransceiverDirection::Sendonly).await;
                        return Ok(sender);
                    }
                }
            }
            anyhow::bail!("{}", uu_i18n::format!("控制端没有可用的媒体接收通道"));
        }
        Ok(self.pc.add_track(track).await?)
    }
    pub async fn audio_sender(&self,red:bool)->Result<AudioSender> {
        let track=Arc::new(TrackLocalStaticRTP::new(opus_capability(red),"audio_0".into(),"eclipse-native".into()));
        let sender=self.attach_sender(track.clone() as Arc<dyn TrackLocal+Send+Sync>).await?;
        let task=tokio::spawn(async move{while sender.read_rtcp().await.is_ok(){}});
        if let Some(tasks)=&self.trace_receivers{tasks.lock().unwrap().push(task);}
        Ok(AudioSender::new(track,red))
    }
    pub async fn sender_for_color(&self,refresh:Arc<AtomicBool>,codec:VideoCodec,hdr:bool)->Result<crate::native_video::Sender>{
        let track=Arc::new(TrackLocalStaticRTP::new(video_color_capability(codec,hdr),"video_0".into(),"eclipse-native".into()));
        let sender = self.attach_sender(track.clone() as Arc<dyn TrackLocal + Send + Sync>).await?;
        let ssrc=sender.get_parameters().await.encodings.first().map_or(0,|encoding|encoding.ssrc);
        let task=tokio::spawn(async move {
            use webrtc::rtcp::payload_feedbacks::{
                full_intra_request::FullIntraRequest,
                picture_loss_indication::PictureLossIndication,
            };
            while let Ok((packets, _)) = sender.read_rtcp().await {
                if packets.iter().any(|p| {
                    p.as_any().is::<PictureLossIndication>() || p.as_any().is::<FullIntraRequest>()
                }) {
                    refresh.store(true, Ordering::Release);
                }
            }
        });
        if let Some(tasks)=&self.trace_receivers{tasks.lock().unwrap().push(task);}
        Ok(crate::native_video::Sender::with_fec(track,codec,self.fec.clone()).with_ssrc(ssrc))
    }
    pub async fn description(&self, offer: bool) -> Result<RTCSessionDescription> {
        let description = if offer {
            self.pc.create_offer(None).await?
        } else {
            self.pc.create_answer(None).await?
        };
        let mut gathered = self.pc.gathering_complete_promise().await;
        self.pc.set_local_description(description).await?;
        timeout(Duration::from_secs(10), gathered.recv())
            .await
            .context("native ICE gathering timed out")?;
        let mut description = self.pc
            .local_description()
            .await
            .context("native local SDP unavailable")?;
        self.fec.description(&mut description);
        if self.path_policy == PathPolicy::PublicIpv4Direct {
            description.sdp=crate::direct_ice::advertise_public_ipv4(&description.sdp)?;
        }
        if offer {self.diagnostics.offer(&description);}
        Ok(description)
    }
    pub async fn remote(&self, mut description: RTCSessionDescription, peer_ip: IpAddr) -> Result<()> {
        description.sdp = pin_candidates(&description.sdp, peer_ip)?;
        if description.sdp_type==webrtc::peer_connection::sdp::sdp_type::RTCSdpType::Offer {self.diagnostics.offer(&description);}
        self.repairs.configure(&description.sdp);
        self.fec.remote(&self.pc, &description).await?;
        self.pc.set_remote_description(description).await?;
        #[cfg(windows)]
        {*self.authenticated_ip.lock().unwrap()=Some(peer_ip);}
        Ok(())
    }
    pub async fn remote_direct(&self, mut description: RTCSessionDescription) -> Result<()> {
        if let Some(route)=self.ip_route {
            if route.browser {
                description.sdp=crate::native_lan::browser_candidates(&description.sdp,route.peer)?;
            }
            return self.remote(description,route.peer).await;
        }
        match self.path_policy {
            PathPolicy::PublicIpv4Direct => {
                description.sdp = crate::direct_ice::accept_public_ipv4(&description.sdp)?;
            }
            PathPolicy::DirectOnly => {
                let (direct, relays) = crate::direct_ice::without_relay(&description.sdp)?;
                description.sdp = direct;
                *self.omitted_remote_relays.lock().unwrap() = relays;
            }
            _ => crate::direct_ice::validate_sdp(&description.sdp, self.development_relay)?,
        }
        if description.sdp_type==webrtc::peer_connection::sdp::sdp_type::RTCSdpType::Offer {self.diagnostics.offer(&description);}
        self.repairs.configure(&description.sdp);
        self.fec.remote(&self.pc, &description).await?;
        self.pc.set_remote_description(description).await?;
        Ok(())
    }
    pub async fn connected(&mut self) -> Result<()> {
        let result = timeout(Duration::from_secs(15), async {
            loop {
                let state = *self.states.borrow_and_update();
                match state {
                    RTCPeerConnectionState::Connected => return Ok(()),
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        anyhow::bail!("native WebRTC connection failed")
                    }
                    _ => self
                        .states
                        .changed()
                        .await
                        .context("native connection state closed")?,
                }
            }
        })
        .await
        .context("native WebRTC connection timed out").and_then(|result| result);
        match self.path_policy {
            PathPolicy::DirectOnly => result.context(uu_i18n::text("未能建立直连。可以切换到自动或强制中转后重连。"))?,
            PathPolicy::RelayOnly => result.context(uu_i18n::text("未能建立 TURN 中转连接。"))?,
            _ => result?,
        }
        #[cfg(windows)]
        self.prepare_qos().await;
        Ok(())
    }
    #[cfg(windows)]
    async fn prepare_qos(&self) {
        use crate::native_qos::{event,Guard};
        let Some(socket)=self.qos_socket.clone() else{return};
        if self.qos_started.swap(true,Ordering::AcqRel){return;}
        let selected=async {
            use webrtc::ice_transport::ice_protocol::RTCIceProtocol;
            let pair=self.pc.sctp().transport().ice_transport().get_selected_candidate_pair().await
                .context("missing selected ICE pair")?;
            let local=pair.local();let remote=pair.remote();
            ensure!(local.protocol==RTCIceProtocol::Udp && remote.protocol==RTCIceProtocol::Udp
                && local.typ!=RTCIceCandidateType::Relay && remote.typ!=RTCIceCandidateType::Relay,"QoS requires selected direct UDP");
            let remote_ip:IpAddr=remote.address.parse()?;
            ensure!(*self.authenticated_ip.lock().unwrap()==Some(remote_ip),"QoS destination does not match authenticated LAN peer");
            let bound=socket.local_addr()?;
            ensure!(bound.is_ipv4() && !bound.ip().is_unspecified() && local.port==bound.port(),"QoS requires original bound IPv4 socket");
            let IpAddr::V4(ip)=remote_ip else{anyhow::bail!("QoS IPv6/mapped endpoints unsupported")};
            ensure!(remote.port!=0 && !ip.is_unspecified() && !ip.is_multicast(),"invalid selected destination");
            Ok::<_,anyhow::Error>(std::net::SocketAddrV4::new(ip,remote.port))
        }.await;
        let destination=match selected{Ok(d)=>d,Err(e)=>{event(serde_json::json!({"action":"unsupported","reason":e.to_string()}));return;}};
        // The blocking task and returned Guard both own the original socket.
        // Cancellation drops a late result on the worker, including its flow.
        let task=tokio::task::spawn_blocking(move||Guard::acquire(socket,destination));
        match timeout(Duration::from_secs(2),task).await {
            Ok(Ok(Ok(guard)))=>{*self.qos.lock().unwrap()=Some(guard);},
            Ok(Ok(Err(_)))=>{}, // acquire already records API error and cleanup
            Ok(Err(e))=>event(serde_json::json!({"action":"setup_incomplete","reason":e.to_string()})),
            Err(_)=>event(serde_json::json!({"action":"setup_incomplete","reason":"blocking API exceeded two-second setup budget; late result owns cleanup"})),
        }
    }
    pub async fn direct_path(&self) -> Result<serde_json::Value> {
        let path=crate::connection_info::selected_path(&self.pc).await
            .context("cannot confirm selected native ICE path")?;
        let local_type=path.local.kind.ice_name();
        let remote_type=path.remote.kind.ice_name();
        let relayed = path.relayed() || (self.path_policy == PathPolicy::DirectOnly
            && self.omitted_remote_relays.lock().unwrap().contains(&path.remote.address));
        ensure!(self.development_relay || !relayed, "{}", uu_i18n::text("未能建立直连。可以切换到自动或强制中转后重连。"));
        ensure!(self.path_policy != PathPolicy::RelayOnly
            || path.local.kind == crate::connection_info::Kind::Relay,
            "{}", uu_i18n::text("未能建立 TURN 中转连接。"));
        if self.path_policy == PathPolicy::PublicIpv4Direct {
            ensure!(matches!(path.remote.address.ip(), IpAddr::V4(ip) if crate::direct_ice::is_public_ipv4(ip)),
                "selected ICE peer is outside the public IPv4 path");
        }
        tracing::info!(local_type,remote_type,"native UDP path selected");
        Ok(serde_json::json!({"event":"native_path","direct":!relayed,
            "development_relay":self.development_relay,"local_type":local_type,"remote_type":remote_type,"transport":"udp"}))
    }
    pub async fn close(&self) {
        self.diagnostics.final_sample(&self.pc);
        self.diagnostics.closing();
        self.tasks.begin_close();
        #[cfg(windows)]
        {
            let qos=self.qos.lock().unwrap().take();
            if let Some(qos)=qos {
                if timeout(Duration::from_secs(2),tokio::task::spawn_blocking(move||drop(qos))).await.is_err(){
                    crate::native_qos::event(serde_json::json!({"action":"cleanup_pending","reason":"owned API worker exceeded two-second close budget"}));
                }
            }
        }
        self.fec.stop();
        self.pending_decoder.lock().unwrap().take();
        if !self.closed.load(Ordering::Acquire) {
            let _ = self.pc.close().await;
            if let Some(mux) = &self.mux { let _ = mux.close().await; }
            let worker = self.mux_worker.lock().unwrap().take();
            retire_mux_worker(worker).await;
            if let Some(io)=&self.io {if let Err(e)=io.stop().await {tracing::error!(error=%e,"dedicated I/O close incomplete");}}
            self.tasks.finish().await;
            finish_trace(self.trace_receivers.clone(),self.socket_trace.clone()).await;
            self.closed.store(true, Ordering::Release);
            self.diagnostics.record(serde_json::json!({"event":"native_transport_closed"}));
        }
        let wlan=self.wlan.lock().unwrap().take();
        if let Some(wlan)=wlan {let _=tokio::task::spawn_blocking(move||drop(wlan)).await;}
    }
}
// The default mux close only publishes a shutdown signal. Await its owned
// receive task before reporting peer cleanup complete, just as native_io does.
async fn retire_mux_worker(worker: Option<tokio::task::JoinHandle<()>>) {
    if let Some(mut worker) = worker {
        match timeout(Duration::from_secs(2), &mut worker).await {
            Ok(Ok(())) => {},
            Ok(Err(error)) => tracing::error!(%error, "native UDP receive task failed during shutdown"),
            Err(_) => {
                worker.abort();
                let _ = worker.await;
                tracing::error!("native UDP receive retirement exceeded two seconds (aborted)");
            }
        }
    }
}

async fn finish_trace(receivers:Option<Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>>,trace:Option<Arc<crate::socket_trace::Observation>>) {
    let tasks=receivers.map(|r|std::mem::take(&mut *r.lock().unwrap())).unwrap_or_default();
    let deadline=tokio::time::Instant::now()+Duration::from_secs(2);
    let (mut normal,mut aborted,mut failed)=(0,0,0);
    for mut task in tasks {
        match tokio::time::timeout_at(deadline,&mut task).await {
            Ok(Ok(()))=>normal+=1,
            Ok(Err(_))=>failed+=1,
            Err(_)=>{aborted+=1;task.abort();let _=tokio::time::timeout(Duration::from_millis(100),task).await;},
        }
    }
    eprintln!("{}",serde_json::json!({"event":"native_socket_receiver_shutdown","normal":normal,"aborted":aborted,"failed":failed}));
    if let Some(trace)=trace{trace.finish().await;}
}
impl Drop for NativePeer {
    fn drop(&mut self) {
        if !self.closed.load(Ordering::Relaxed) {
            self.diagnostics.exit("owner_dropped");
            self.diagnostics.final_sample(&self.pc);
            self.diagnostics.closing();
        }
        self.tasks.begin_close();
        #[cfg(windows)]
        if let Some(qos)=self.qos.get_mut().unwrap().take(){
            if let Ok(runtime)=tokio::runtime::Handle::try_current(){runtime.spawn_blocking(move||drop(qos));}
            else{std::thread::spawn(move||drop(qos));}
        }
        self.fec.stop();
        self.pending_decoder.lock().unwrap().take();
        if let Some(wlan)=self.wlan.get_mut().unwrap().take() {
            if let Ok(runtime)=tokio::runtime::Handle::try_current(){runtime.spawn_blocking(move||drop(wlan));}
            else {drop(wlan);}
        }
        if !self.closed.swap(true, Ordering::AcqRel) {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let io=self.io.take();
                let pc = self.pc.clone();
                let mux = self.mux.clone();
                let mux_worker = self.mux_worker.get_mut().unwrap().take();
                let trace=self.socket_trace.clone();
                let receivers=self.trace_receivers.clone();
                let tasks=self.tasks.clone();
                runtime.spawn(async move {
                    let _ = pc.close().await;
                    if let Some(mux) = mux { let _ = mux.close().await; }
                    retire_mux_worker(mux_worker).await;
                    if let Some(io)=io {let _=io.stop().await;}
                    tasks.finish().await;
                    finish_trace(receivers,trace).await;
                });
            } else if let Some(io)=self.io.take() {
                let pc=self.pc.clone();let mux=self.mux.clone();let tasks=self.tasks.clone();
                std::thread::spawn(move||{
                    if let Ok(runtime)=tokio::runtime::Builder::new_current_thread().enable_all().build(){runtime.block_on(async move{
                        let _=pc.close().await;if let Some(mux)=mux{let _=mux.close().await;}let _=io.stop().await;tasks.finish().await;
                    });}
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::ice::udp_mux::UDPMuxParams;
    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    async fn mux_concurrent_close_and_creation_retire_connections_and_release_the_socket() {
        use webrtc::ice::udp_mux::UDPMuxConn;
        // Exercise the public mux API with real OS sockets. Close races against
        // creators; every successful connection must already be closed when the
        // creators and close have joined, including callers retaining a handle.
        for _ in 0..32 {
            let socket=Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let address=socket.local_addr().unwrap();
            let (mux,worker)=UDPMuxDefault::new_with_worker(UDPMuxParams::new(crate::native_qos::SharedSocket(socket.clone())));
            let weak=Arc::downgrade(&mux);
            let ready=Arc::new(tokio::sync::Barrier::new(5));
            let mut creators=Vec::new();
            for index in 0..4 {
                let mux=mux.clone();let ready=ready.clone();
                creators.push(tokio::spawn(async move {
                    ready.wait().await;
                    mux.get_conn(&format!("owned-{index}")).await
                }));
            }
            ready.wait().await;
            mux.close().await.unwrap();
            let mut retained=Vec::new();
            for creator in creators {
                if let Ok(conn)=creator.await.unwrap() {
                    assert!(conn.as_any().downcast_ref::<UDPMuxConn>().unwrap().is_closed(),"connection inserted after close");
                    retained.push(conn);
                }
            }
            assert!(mux.clone().get_conn("after-close").await.is_err());
            timeout(Duration::from_secs(2),worker).await.unwrap().unwrap();
            drop(mux);
            // A notified weak observer may transiently upgrade while removing
            // its map entry. Wait only for that existing cleanup to retire;
            // retaining the mux while still waiting on a Conn would time out.
            timeout(Duration::from_secs(2),async {
                while weak.strong_count()!=0 {tokio::task::yield_now().await;}
            }).await.expect("closed connection observer retained the mux");
            // Arc publishes strong=0 before running the value's destructor.
            // Observe this actual socket's final external owner retiring, then
            // close our last owner on this thread before testing its OS port.
            timeout(Duration::from_secs(2),async {
                while Arc::strong_count(&socket)!=1 {tokio::task::yield_now().await;}
            }).await.expect("closed mux retained the original socket");
            drop(socket);
            let rebound=UdpSocket::bind(address).await.expect("closed mux retained the OS socket");
            drop(rebound);drop(retained);
        }
    }

    #[test]
    fn dropping_peer_outside_runtime_keeps_driver_until_cleanup_then_joins() {
        crate::install_crypto_provider();
        let runtime=tokio::runtime::Runtime::new().unwrap();
        let peer=runtime.block_on(NativePeer::new_lan_io("127.0.0.1".parse().unwrap(),"127.0.0.1".parse().unwrap(),Default::default(),None,false,None,true)).unwrap();
        let mut done=peer.io.as_ref().unwrap().join_observer();
        drop(runtime);drop(peer);
        let runtime=tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            timeout(Duration::from_secs(4),async {
                loop {if let Some(exit)=done.borrow_and_update().clone(){assert!(exit.error.is_none());break;}done.changed().await.unwrap();}
            }).await.expect("Drop outside runtime must confirm I/O join");
        });
    }

    #[tokio::test]
    async fn failed_connection_drop_joins_its_driver() {
        let ip="127.0.0.1".parse().unwrap();
        let mut peer=NativePeer::new_lan_io(ip,ip,Default::default(),None,false,None,true).await.unwrap();
        let mut done=peer.io.as_ref().unwrap().join_observer();
        peer.pc.close().await.unwrap();assert!(peer.connected().await.is_err());drop(peer);
        timeout(Duration::from_secs(3),async {
            loop {if let Some(exit)=done.borrow_and_update().clone(){assert!(exit.error.is_none());break;}done.changed().await.unwrap();}
        }).await.expect("failed connect must retire its driver");
    }

    #[tokio::test]
    async fn failed_peer_build_retires_dedicated_driver() {
        let (mux,io)=crate::native_io::Owner::start("127.0.0.1".parse().unwrap(),None).await.unwrap();
        let done=io.join_observer();
        let mut settings=SettingEngine::default();settings.set_udp_network(UDPNetwork::Muxed(mux.clone()));
        let config=RTCConfiguration{ice_servers:vec![webrtc::ice_transport::ice_server::RTCIceServer{urls:vec!["invalid://server".into()],..Default::default()}],..Default::default()};
        assert!(NativePeer::build_with_io(settings,mux,Some(io),config,None,false,crate::native_diagnostics::Diagnostics::new(None,false)).await.is_err());
        assert!(done.borrow().as_ref().is_some_and(|v|v.error.is_none()));
    }

    #[test]
    fn format_support_requires_a_video_payload_in_the_offer(){
        let description=|sdp:&str|serde_json::from_value(serde_json::json!({"type":"offer","sdp":sdp})).unwrap();
        let legacy=description("m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=rtpmap:102 H264/90000\r\na=rtpmap:106 AV1/90000\r\nm=audio 9 UDP/TLS/RTP/SAVPF 104\r\na=rtpmap:104 H265/90000\r\n");
        assert!(offers_codec(&legacy,VideoCodec::H264));assert!(!offers_codec(&legacy,VideoCodec::Av1));assert!(!offers_codec(&legacy,VideoCodec::Hevc));
        let extended=description("m=video 9 UDP/TLS/RTP/SAVPF 104 106\r\na=rtpmap:104 H265/90000\r\na=rtpmap:106 AV1/90000\r\n");
        assert!(offers_codec(&extended,VideoCodec::Hevc));assert!(offers_codec(&extended,VideoCodec::Av1));
    }
    #[test]
    fn hdr_profile_must_belong_to_an_active_video_payload() {
        let base="v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
        for (media,expected) in [
            ("m=video 9 UDP/TLS/RTP/SAVPF 108\r\na=rtpmap:108 H265/90000\r\na=fmtp:108 profile-id=2;tier-flag=1\r\n",true),
            ("m=video 9 UDP/TLS/RTP/SAVPF 104\r\na=rtpmap:104 H265/90000\r\na=fmtp:104 profile-id=1\r\n",false),
            ("m=video 0 UDP/TLS/RTP/SAVPF 108\r\na=rtpmap:108 H265/90000\r\na=fmtp:108 profile-id=2\r\n",false),
            ("m=video 9 UDP/TLS/RTP/SAVPF 104\r\na=rtpmap:108 H265/90000\r\na=fmtp:108 profile-id=2\r\n",false),
        ] {
            let sdp=RTCSessionDescription::offer(format!("{base}{media}")).unwrap();
            assert_eq!(offers_hdr_codec(&sdp,VideoCodec::Hevc),expected);
        }
    }
    #[tokio::test]
    async fn each_offer_rechecks_its_window_before_reusing_main10_decoder_evidence() {
        let local = "127.0.0.14".parse().unwrap();
        let stats = Arc::new(MediaStats::default());
        stats.native_codec_capabilities.set(vec![VideoCodec::Hevc]).unwrap();
        stats.native_hdr_codecs.set(vec![VideoCodec::Hevc]).unwrap();
        let wake = Arc::new(tokio::sync::Notify::new());
        let event = wake.clone();
        let (request, mut window) = crate::native_color::output::channel(move || event.notify_one());
        assert!(stats.native_hdr_output.set(request).is_ok());
        for accepted in [true, false] {
            let owner = async {
                wake.notified().await;
                assert!(window.pending());
                window.answer(accepted);
            };
            let (peer, ()) = tokio::join!(NativePeer::new(local,Some(stats.clone()),false),owner);
            let mut peer = peer.unwrap();
            let (frames, _receiver) = crate::media::frame_channel();
            peer.receiver(frames,stats.clone()).await.unwrap();
            let offer = peer.description(true).await.unwrap();
            assert_eq!(peer.hdr_codecs.contains(&VideoCodec::Hevc), accepted);
            assert_eq!(offers_hdr_codec(&offer, VideoCodec::Hevc), accepted);
            peer.close().await;
        }
    }
    #[tokio::test]
    async fn hdr_main10_profile_is_used_on_the_actual_encrypted_rtp_track() {
        let local="127.0.0.1".parse().unwrap();let stats=Arc::new(MediaStats::default());
        stats.native_codec_capabilities.set(vec![VideoCodec::Hevc]).unwrap();
        stats.native_hdr_capable.store(true,Ordering::Release);
        stats.native_hdr_codecs.set(vec![VideoCodec::Hevc]).unwrap();
        let mut viewer=NativePeer::new(local,Some(stats),false).await.unwrap();
        let mut host=NativePeer::new(local,None,true).await.unwrap();
        let(tx,mut rx)=tokio::sync::mpsc::channel(1);
        viewer.pc.on_track(Box::new(move|track,_,_|{let tx=tx.clone();Box::pin(async move{
            let codec=track.codec();let packet=track.read_rtp().await.unwrap().0;let _=tx.send((codec,packet)).await;
        })}));
        viewer.pc.add_transceiver_from_kind(RTPCodecType::Video,Some(RTCRtpTransceiverInit{direction:RTCRtpTransceiverDirection::Recvonly,send_encodings:vec![]})).await.unwrap();
        let offer=viewer.description(true).await.unwrap();assert!(offers_hdr_codec(&offer,VideoCodec::Hevc));
        host.remote(offer,local).await.unwrap();
        let mut sender=host.sender_for_color(Arc::new(AtomicBool::new(false)),VideoCodec::Hevc,true).await.unwrap();
        let answer=host.description(false).await.unwrap();assert!(offers_hdr_codec(&answer,VideoCodec::Hevc));
        viewer.remote(answer,local).await.unwrap();
        let (a,b)=tokio::join!(host.connected(),viewer.connected());a.unwrap();b.unwrap();
        let data=uu_media::hdr::HEVC_PROBE;let end=data.windows(5).enumerate().skip(1).find(|(_,v)|*v==[0,0,0,1,70]).map_or(data.len(),|(i,_)|i);
        sender.frame(&uu_media::EncodedFrame{data:bytes::Bytes::copy_from_slice(&data[..end]),pts:uu_media::Timestamp(0),is_keyframe:true}).await.unwrap();
        let (codec,packet)=timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap();
        assert_eq!(codec.payload_type,108);assert_eq!(packet.header.payload_type,108);assert!(codec.capability.sdp_fmtp_line.contains("profile-id=2"));assert!(!packet.payload.is_empty());
        host.close().await;viewer.close().await;
    }
    #[tokio::test]
    async fn authenticated_observed_address_changes_advertisement_and_pins_the_route() {
        let local = "127.0.0.1".parse().unwrap();
        let observed = "127.0.0.2".parse().unwrap();
        let peer = NativePeer::new_with_advertised(local, observed, None, false).await.unwrap();
        let (frames, _receiver) = crate::media::frame_channel();
        peer.receiver(frames, Arc::new(MediaStats::default())).await.unwrap();
        let offer = peer.description(true).await.unwrap();
        assert!(pin_candidates(&offer.sdp, observed).unwrap().contains("127.0.0.2"));
        let pinned = pin_candidates(&offer.sdp, local).unwrap();
        assert!(!pinned.contains("127.0.0.2"));
        peer.close().await;
        assert!(NativePeer::new_with_advertised(local, "0.0.0.0".parse().unwrap(), None, false).await.is_err());
        assert!(NativePeer::new_with_advertised(local, "224.0.0.1".parse().unwrap(), None, false).await.is_err());
        assert!(NativePeer::new_with_advertised(local, "::1".parse().unwrap(), None, false).await.is_err());
    }
    #[test]
    fn media_candidates_cannot_redirect_a_paired_session_to_another_host() {
        let peer = "127.0.0.1".parse().unwrap();
        let prefix = "a=candidate:1 1 udp 1 ";
        assert!(pin_candidates(&format!("{prefix}127.0.0.1 12345 typ host\r\n"), peer).is_ok());
        let redirected = pin_candidates(&format!("{prefix}127.0.0.2 12345 typ host\r\n"), peer).unwrap();
        assert_eq!(redirected, format!("{prefix}127.0.0.1 12345 typ host\r\n"));
        for candidate in [
            "localhost 12345 typ host",
            "127.0.0.1 12345 typ relay",
            "127.0.0.1 65536 typ host",
            "0.0.0.0 12345 typ host",
            "224.0.0.1 12345 typ host",
            "::1 12345 typ host",
        ] {
            assert!(pin_candidates(&format!("{prefix}{candidate}\r\n"), peer).is_err());
        }
        assert!(pin_candidates("v=0\r\n", peer).is_err());
        let v6 = pin_candidates("a=candidate:1 1 udp 1 fd00::2 49001 typ host\r\n", "2001:db8::1".parse().unwrap()).unwrap();
        assert_eq!(v6, "a=candidate:1 1 udp 1 2001:db8::1 49001 typ host\r\n");
    }

    #[tokio::test]
    async fn localhost_media_advertises_only_loopback_and_releases_its_udp_port() {
        let peer = NativePeer::new("127.0.0.1".parse().unwrap(), None, false)
            .await
            .unwrap();
        let (frames, _) = crate::media::frame_channel();
        let stats = Arc::new(MediaStats::default());
        peer.receiver(frames, stats.clone())
            .await
            .unwrap();
        assert!(!stats.backend().is_empty(),
            "decoder must be ready before producing the SDP offer");
        let offer = peer.description(true).await.unwrap();
        assert_eq!(
            offer
                .sdp
                .lines()
                .filter(|line| line.starts_with("m=video "))
                .count(),
            1
        );
        assert_eq!(offer.sdp.lines().filter(|line|line.starts_with("m=audio ")).count(),1);
        assert_eq!(offered_audio(&offer).unwrap(),Some(true));
        assert!(offer.sdp.contains("profile-level-id=420034"));
        let candidates: Vec<_> = offer
            .sdp
            .lines()
            .filter(|line| line.starts_with("a=candidate:"))
            .collect();
        assert!(!candidates.is_empty());
        assert!(
            candidates
                .iter()
                .all(|line| line.split_whitespace().nth(4) == Some("127.0.0.1")),
            "localhost media leaked a different interface"
        );
        let words: Vec<_> = candidates[0].split_whitespace().collect();
        assert!(
            words.get(4) == Some(&"127.0.0.1"),
            "localhost media leaked a different interface"
        );
        let port: u16 = words[5].parse().unwrap();
        peer.close().await;
        drop(peer);
        timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(socket) = UdpSocket::bind(("127.0.0.1", port)).await {
                    drop(socket);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("native UDP socket remained open after shutdown");
    }
}

#[cfg(test)]
mod srtp_rollover_regression {
    use webrtc::{
        rtp::{header::Header, packet::Packet},
        srtp::{
            context::Context, option::srtp_replay_protection, protection_profile::ProtectionProfile,
        },
        util::marshal::Marshal,
    };
    fn pair(profile: ProtectionProfile) -> (Context, Context) {
        let key = [0x17; 16];
        let salt = vec![
            0x2a;
            if matches!(profile, ProtectionProfile::Aes128CmHmacSha1_80) {
                14
            } else {
                12
            }
        ];
        (
            Context::new(&key, &salt, profile, None, None).unwrap(),
            Context::new(&key, &salt, profile, Some(srtp_replay_protection(64)), None).unwrap(),
        )
    }
    fn packet(seq: u16) -> bytes::Bytes {
        Packet {
            header: Header {
                version: 2,
                payload_type: 102,
                ssrc: 42,
                sequence_number: seq,
                ..Default::default()
            },
            payload: bytes::Bytes::from_static(b"generated SRTP regression"),
            ..Default::default()
        }
        .marshal()
        .unwrap()
    }
    #[test]
    fn late_retransmissions_keep_original_ciphertext_and_new_packets_decodable() {
        for profile in [
            ProtectionProfile::Aes128CmHmacSha1_80,
            ProtectionProfile::AeadAes128Gcm,
        ] {
            let (mut sender, mut receiver) = pair(profile);
            let mut cached = Vec::new();
            for seq in (65500..=65535).chain(0..=200) {
                let plain = packet(seq);
                let wire = sender.encrypt_rtp(&plain).unwrap();
                assert_eq!(receiver.decrypt_rtp(&wire).unwrap(), plain);
                if seq == 65530 || seq == 40 {
                    cached.push((seq, wire));
                }
            }
            for (seq, original) in cached {
                let wire = sender.encrypt_rtp(&packet(seq)).unwrap();
                assert_eq!(
                    wire, original,
                    "retransmission must retain its original packet index"
                );
                assert!(
                    receiver.decrypt_rtp(&wire).is_err(),
                    "replay protection must remain active"
                );
            }
            let plain = packet(201);
            let wire = sender.encrypt_rtp(&plain).unwrap();
            assert_eq!(receiver.decrypt_rtp(&wire).unwrap(), plain);
        }
    }
    #[test]
    fn loss_of_more_than_one_hundred_packets_across_rollover_recovers_with_authentication() {
        for profile in [
            ProtectionProfile::Aes128CmHmacSha1_80,
            ProtectionProfile::AeadAes128Gcm,
        ] {
            let (mut sender, mut receiver) = pair(profile);
            for seq in (65500..=65535).chain(0..=200) {
                let plain = packet(seq);
                let wire = sender.encrypt_rtp(&plain).unwrap();
                if seq >= 65500 {
                    assert_eq!(receiver.decrypt_rtp(&wire).unwrap(), plain);
                }
            }
            let plain = packet(201);
            let wire = sender.encrypt_rtp(&plain).unwrap();
            let mut tampered = wire.to_vec();
            *tampered.last_mut().unwrap() ^= 1;
            assert!(
                receiver.decrypt_rtp(&tampered).is_err(),
                "forged packets must not move receiver state"
            );
            assert_eq!(receiver.decrypt_rtp(&wire).unwrap(), plain);
            assert!(
                receiver.decrypt_rtp(&wire).is_err(),
                "duplicate packets must still be rejected"
            );
        }
    }
}

#[cfg(test)]
#[path="native_wire_tests.rs"]
mod wire_tests;

//! Authenticated, optional negotiation for real-time video enhancements
//! (Super Resolution, Automatic HDR, and Motion-Compensated Frame Generation)
//! across both Host (被控端) and Client (控制端).
//!
//! Absence of these SDP attributes preserves 100% compatibility with older hosts
//! and clients without changing any legacy video settings.
use crate::native_quality::{get, put};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
pub use uu_media::enhance::*;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

const OFFER_ATTR: &str = "x-eclipse-video-enhance-offer-v1";
const ANSWER_ATTR: &str = "x-eclipse-video-enhance-answer-v1";

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_INTEL: u32 = 0x8086;

/// Client-offered enhancement preferences and local HDR display capability.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Offer {
    pub config: VideoEnhanceConfig,
    pub client_hdr_output: bool,
}

impl Offer {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.config.valid(),
            "{}",
            uu_i18n::format!("画面增强参数超出有效范围")
        );
        Ok(())
    }

    pub fn add(&self, sdp: &mut RTCSessionDescription) -> Result<()> {
        self.validate()?;
        put(sdp, OFFER_ATTR, self)
    }

    pub fn read(sdp: &RTCSessionDescription) -> Result<Option<Self>> {
        let value: Option<Self> = get(sdp, OFFER_ATTR)?;
        if let Some(v) = &value {
            v.validate()?;
        }
        Ok(value)
    }
}

/// Host-reported GPU identity and which enhancement stages actually activated
/// on the Host side (so the Client knows whether to skip or take over in Auto).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answer {
    pub host_vendor_id: u32,
    pub host_sr_active: bool,
    pub host_auto_hdr_active: bool,
    pub host_frame_gen_active: bool,
    pub host_sr_method: u32,
    pub host_auto_hdr_method: u32,
}

impl Answer {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.host_sr_method <= 7 && self.host_auto_hdr_method <= 3,
            "{}",
            uu_i18n::format!("被控端画面增强回报状态无效")
        );
        Ok(())
    }

    pub fn add(&self, sdp: &mut RTCSessionDescription) -> Result<()> {
        self.validate()?;
        put(sdp, ANSWER_ATTR, self)
    }

    pub fn read(sdp: &RTCSessionDescription) -> Result<Option<Self>> {
        let value: Option<Self> = get(sdp, ANSWER_ATTR)?;
        if let Some(v) = &value {
            v.validate()?;
        }
        Ok(value)
    }
}

/// Concrete enhancement actions resolved for the Host capture & encode pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostPlan {
    pub enhance: HostEnhanceSettings,
    pub request_hdr_encode: bool,
    pub host_frame_gen: Option<FrameGenQuality>,
    pub sr_active: bool,
    pub auto_hdr_active: bool,
}

/// Concrete enhancement actions resolved for the Client render pipeline.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClientPlan {
    pub params: CppEnhanceParams,
    pub sr_active: bool,
    pub auto_hdr_active: bool,
    pub frame_gen_active: bool,
    pub frame_gen_mode: FrameGenMode,
    pub frame_gen_max_fps: u32,
    pub sr_model_file: String,
    pub vfi_model_file: String,
}

/// Decides which enhancements run on the Host given the Client offer, Host GPU
/// vendor, whether the captured monitor is already native HDR, and whether
/// 10-bit HDR10 transport (HEVC Main10 / AV1 10-bit) was mutually negotiated.
pub fn resolve_host_plan(
    offer: &Offer,
    host_vendor_id: u32,
    source_is_hdr: bool,
    hdr_transport_available: bool,
) -> HostPlan {
    let mut plan = HostPlan::default();
    let cfg = &offer.config;

    // 1) Super Resolution: Auto prefers Client (upscales directly to client
    // monitor without increasing stream bitrate); explicit Host runs on Host.
    if cfg.super_resolution.placement == EnhancePlacement::Host {
        plan.sr_active = true;
        plan.enhance.sr_method = cfg.super_resolution.method.to_c_id();
        plan.enhance.sr_sharpness_pct =
            (cfg.super_resolution.sharpness.clamp(0.0, 1.0) * 100.0).round() as u16;
        plan.enhance.sr_vsr_quality = cfg.super_resolution.vsr_quality.clamp(1, 4);
    }

    // 2) Auto HDR (SDR -> 10-bit HDR10): Only applies when the remote monitor
    // is currently SDR and the link supports 10-bit HEVC/AV1 HDR10.
    // - Explicit Host: always activates Host Auto HDR.
    // - Auto: activates on NVIDIA (RTX Video HDR TrueHDR on e.g. RTX 4090) and
    //   AMD (Perceptual ITM -> P010 on e.g. RX 7900 XTX) when 10-bit HDR10
    //   transport is available, giving the client a true 10-bit HDR10 stream.
    let host_auto_hdr_eligible = !source_is_hdr && hdr_transport_available;
    let host_prefers_auto_hdr = matches!(host_vendor_id, VENDOR_NVIDIA | VENDOR_AMD);
    let enable_host_auto_hdr = host_auto_hdr_eligible
        && match cfg.auto_hdr.placement {
            EnhancePlacement::Host => true,
            EnhancePlacement::Auto => host_prefers_auto_hdr,
            EnhancePlacement::Off | EnhancePlacement::Client => false,
        };
    if enable_host_auto_hdr {
        plan.auto_hdr_active = true;
        plan.request_hdr_encode = true;
        plan.enhance.auto_hdr_method = cfg.auto_hdr.method.to_c_id();
        plan.enhance.auto_hdr_peak_nits = cfg.auto_hdr.peak_nits.clamp(250, 2000) as u16;
        plan.enhance.auto_hdr_saturation_pct =
            (cfg.auto_hdr.saturation.clamp(0.8, 1.4) * 100.0).round() as u16;
    }

    // 3) Frame Generation: Auto prefers Client (zero extra network bandwidth
    // and native client display pacing); explicit Host runs on Host.
    if cfg.frame_gen.placement == EnhancePlacement::Host {
        plan.host_frame_gen = Some(cfg.frame_gen.quality);
    }

    plan
}

/// Decides which enhancements run on the Client, avoiding double-processing
/// when the Host has already activated a stage in `Auto` mode.
pub fn resolve_client_plan(
    config: &VideoEnhanceConfig,
    answer: Option<&Answer>,
    client_hdr_output: bool,
    stream_is_hdr: bool,
) -> ClientPlan {
    let mut plan = ClientPlan {
        params: CppEnhanceParams::default(),
        sr_active: false,
        auto_hdr_active: false,
        frame_gen_active: false,
        frame_gen_mode: config.frame_gen.mode,
        frame_gen_max_fps: config.frame_gen.max_output_fps.clamp(60, 240),
        sr_model_file: config.super_resolution.sr_model_file.clone(),
        vfi_model_file: config.frame_gen.vfi_model_file.clone(),
    };
    let host_sr = answer.is_some_and(|a| a.host_sr_active);
    let host_hdr = answer.is_some_and(|a| a.host_auto_hdr_active);
    let host_fg = answer.is_some_and(|a| a.host_frame_gen_active);

    // Super Resolution on Client: active for Client or Auto (unless Host took it).
    let run_sr = match config.super_resolution.placement {
        EnhancePlacement::Client => true,
        EnhancePlacement::Auto => !host_sr,
        EnhancePlacement::Off | EnhancePlacement::Host => false,
    };
    if run_sr {
        plan.sr_active = true;
        plan.params.sr_method = config.super_resolution.method.to_c_id();
        plan.params.sr_vsr_quality = u32::from(config.super_resolution.vsr_quality.clamp(1, 4));
        plan.params.sr_sharpness = config.super_resolution.sharpness.clamp(0.0, 1.0);
    }

    // Auto HDR on Client: only upgrades SDR streams when the local monitor
    // supports HDR output and Host didn't already upgrade the stream.
    let run_auto_hdr = !stream_is_hdr
        && client_hdr_output
        && match config.auto_hdr.placement {
            EnhancePlacement::Client => true,
            EnhancePlacement::Auto => !host_hdr,
            EnhancePlacement::Off | EnhancePlacement::Host => false,
        };
    if run_auto_hdr {
        plan.auto_hdr_active = true;
        plan.params.auto_hdr_method = config.auto_hdr.method.to_c_id();
        plan.params.auto_hdr_peak_nits = config.auto_hdr.peak_nits.clamp(250, 2000) as f32;
        plan.params.auto_hdr_saturation = config.auto_hdr.saturation.clamp(0.8, 1.4);
    }

    // Frame Gen on Client: active for Client or Auto (unless Host took it).
    let run_fg = match config.frame_gen.placement {
        EnhancePlacement::Client => true,
        EnhancePlacement::Auto => !host_fg,
        EnhancePlacement::Off | EnhancePlacement::Host => false,
    };
    if run_fg {
        plan.frame_gen_active = true;
        plan.params.fg_quality = config.frame_gen.quality.to_c_id();
    }

    plan
}

/// Returns synthesized HDR10 mastering metadata when Host Auto HDR upgrades an
/// SDR desktop into a 10-bit PQ BT.2020 HDR10 video stream.
pub fn synthesized_auto_hdr_metadata(peak_nits: u16) -> uu_media::hdr::Metadata {
    let peak = f32::from(peak_nits.clamp(250, 2000));
    uu_media::hdr::Metadata {
        max_nits: peak,
        max_full_frame_nits: 203.0_f32.min(peak),
        sdr_white_nits: 203.0,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sdp() -> RTCSessionDescription {
        RTCSessionDescription::offer(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 104\r\na=rtpmap:104 H265/90000\r\n"
                .into(),
        )
        .unwrap()
    }

    #[test]
    fn sdp_offer_and_answer_roundtrip_and_stay_optional_for_legacy_peers() {
        let mut sdp = sample_sdp();
        assert_eq!(Offer::read(&sdp).unwrap(), None);
        assert_eq!(Answer::read(&sdp).unwrap(), None);

        let mut cfg = VideoEnhanceConfig::default();
        cfg.super_resolution.placement = EnhancePlacement::Auto;
        cfg.auto_hdr.placement = EnhancePlacement::Auto;
        cfg.auto_hdr.peak_nits = 800;
        cfg.frame_gen.placement = EnhancePlacement::Client;

        let offer = Offer {
            config: cfg.clone(),
            client_hdr_output: true,
        };
        offer.add(&mut sdp).unwrap();
        assert_eq!(Offer::read(&sdp).unwrap(), Some(offer));

        let answer = Answer {
            host_vendor_id: VENDOR_NVIDIA,
            host_sr_active: false,
            host_auto_hdr_active: true,
            host_frame_gen_active: false,
            host_sr_method: 0,
            host_auto_hdr_method: AutoHdrMethod::Auto.to_c_id(),
        };
        answer.add(&mut sdp).unwrap();
        assert_eq!(Answer::read(&sdp).unwrap(), Some(answer));
        assert!(sdp.unmarshal().is_ok());
    }

    #[test]
    fn auto_placement_matrix_for_4090_7900xtx_and_x358h_avoids_double_work() {
        let mut cfg = VideoEnhanceConfig::default();
        cfg.super_resolution.placement = EnhancePlacement::Auto;
        cfg.auto_hdr.placement = EnhancePlacement::Auto;
        cfg.frame_gen.placement = EnhancePlacement::Auto;
        let offer = Offer {
            config: cfg.clone(),
            client_hdr_output: true,
        };

        // RTX 4090 host (SDR desktop + 10-bit HDR10 transport): Host takes AutoHDR,
        // Client (x358h) takes SR (Intel VSR / FSR1) and FrameGen (zero extra bandwidth).
        let host_4090 = resolve_host_plan(&offer, VENDOR_NVIDIA, false, true);
        assert!(!host_4090.sr_active);
        assert!(host_4090.auto_hdr_active && host_4090.request_hdr_encode);
        assert!(host_4090.host_frame_gen.is_none());

        let answer_4090 = Answer {
            host_vendor_id: VENDOR_NVIDIA,
            host_sr_active: host_4090.sr_active,
            host_auto_hdr_active: host_4090.auto_hdr_active,
            host_frame_gen_active: host_4090.host_frame_gen.is_some(),
            host_sr_method: host_4090.enhance.sr_method,
            host_auto_hdr_method: host_4090.enhance.auto_hdr_method,
        };
        let client_x358h = resolve_client_plan(&cfg, Some(&answer_4090), true, true);
        assert!(client_x358h.sr_active);
        assert!(!client_x358h.auto_hdr_active, "must not double-apply AutoHDR");
        assert!(client_x358h.frame_gen_active);

        // RX 7900 XTX host (SDR desktop + 10-bit HDR10 transport): Host takes AutoHDR (ITM -> P010).
        let host_7900 = resolve_host_plan(&offer, VENDOR_AMD, false, true);
        assert!(host_7900.auto_hdr_active && host_7900.request_hdr_encode);

        // If 10-bit HDR10 transport isn't available (e.g. H.264 8-bit), Host skips AutoHDR
        // and Client seamlessly takes over AutoHDR into its HDR swapchain!
        let host_8bit = resolve_host_plan(&offer, VENDOR_NVIDIA, false, false);
        assert!(!host_8bit.auto_hdr_active);
        let client_fallback = resolve_client_plan(&cfg, None, true, false);
        assert!(client_fallback.auto_hdr_active);
        assert!(client_fallback.sr_active);
        assert!(client_fallback.frame_gen_active);

        // Native HDR desktop never triggers AutoHDR on either side.
        let host_native_hdr = resolve_host_plan(&offer, VENDOR_NVIDIA, true, true);
        assert!(!host_native_hdr.auto_hdr_active);
        let client_native_hdr = resolve_client_plan(&cfg, None, true, true);
        assert!(!client_native_hdr.auto_hdr_active);

        // Explicit Host placement activates SR + AutoHDR + FrameGen on Host and skips Client.
        let mut host_only = cfg.clone();
        host_only.super_resolution.placement = EnhancePlacement::Host;
        host_only.auto_hdr.placement = EnhancePlacement::Host;
        host_only.frame_gen.placement = EnhancePlacement::Host;
        let host_explicit = resolve_host_plan(
            &Offer {
                config: host_only.clone(),
                client_hdr_output: true,
            },
            0,
            false,
            true,
        );
        assert!(host_explicit.sr_active);
        assert!(host_explicit.auto_hdr_active);
        assert!(host_explicit.host_frame_gen.is_some());
        let client_none = resolve_client_plan(&host_only, None, true, false);
        assert!(!client_none.sr_active && !client_none.auto_hdr_active && !client_none.frame_gen_active);
    }

    #[test]
    fn synthesized_auto_hdr_metadata_is_always_valid() {
        for nits in [250, 400, 600, 1000, 2000] {
            let meta = synthesized_auto_hdr_metadata(nits);
            assert!(meta.valid(), "metadata invalid for {nits} nits");
        }
    }
}

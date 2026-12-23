//! Video enhancement configuration, C-ABI descriptors, perceptual Inverse Tone
//! Mapping math, and cross-platform motion-compensated frame interpolation.
use serde::{Deserialize, Serialize};

/// Where an enhancement runs in the streaming pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnhancePlacement {
    #[default]
    Off,
    /// Let Eclipse pick the optimal side based on negotiated GPU capabilities
    /// and transport bandwidth (SR & FrameGen prefer Client; AutoHDR uses Host
    /// RTX TrueHDR / ITM when 10-bit HDR10 stream is negotiated, else Client).
    Auto,
    Client,
    Host,
}

impl EnhancePlacement {
    pub const ALL: [Self; 4] = [Self::Off, Self::Auto, Self::Client, Self::Host];
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => uu_i18n::text("关闭"),
            Self::Auto => uu_i18n::text("自动选择"),
            Self::Client => uu_i18n::text("控制端（本机）"),
            Self::Host => uu_i18n::text("被控端（远端）"),
        }
    }
}

/// Real-time super-resolution / upscaling & sharpening algorithm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuperResolutionMethod {
    /// NVIDIA VSR (RTX) -> Intel VSR (Arc/Core Ultra) -> AMD FSR 1.0 (all GPUs).
    #[default]
    Auto,
    /// NVIDIA RTX Video Super Resolution via D3D11 VideoProcessor extension.
    NvidiaVsr,
    /// Intel Video Super Resolution via D3D11 VPE extension.
    IntelVsr,
    /// AMD FidelityFX Super Resolution 1.0 (EASU + RCAS) GPU shaders.
    Fsr1,
    /// AMD Contrast Adaptive Sharpening (single-pass ultra-low latency).
    Cas,
}

impl SuperResolutionMethod {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::NvidiaVsr,
        Self::IntelVsr,
        Self::Fsr1,
        Self::Cas,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => uu_i18n::text("自动（VSR 优先，回退 FSR 1.0）"),
            Self::NvidiaVsr => "NVIDIA RTX VSR",
            Self::IntelVsr => "Intel VSR",
            Self::Fsr1 => uu_i18n::text("AMD FSR 1.0（全显卡通用）"),
            Self::Cas => uu_i18n::text("CAS 锐化（极低延迟）"),
        }
    }
    pub fn to_c_id(self) -> u32 {
        match self {
            Self::Auto => 1,
            Self::NvidiaVsr => 2,
            Self::IntelVsr => 3,
            Self::Fsr1 => 4,
            Self::Cas => 5,
        }
    }
}

/// SDR-to-HDR automatic upgrade algorithm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoHdrMethod {
    /// NVIDIA RTX Video HDR (TrueHDR) when available, else Perceptual ITM shader.
    #[default]
    Auto,
    /// NVIDIA RTX Video HDR (TrueHDR) via D3D11 VideoProcessor extension.
    NvidiaTrueHdr,
    /// Cross-vendor GPU Perceptual Inverse Tone Mapping (RTX / Radeon / Intel).
    InverseToneMap,
}

impl AutoHdrMethod {
    pub const ALL: [Self; 3] = [Self::Auto, Self::NvidiaTrueHdr, Self::InverseToneMap];
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => uu_i18n::text("自动（RTX Video HDR 优先，回退通用）"),
            Self::NvidiaTrueHdr => "NVIDIA RTX Video HDR",
            Self::InverseToneMap => uu_i18n::text("通用逆色调映射（全显卡）"),
        }
    }
    pub fn to_c_id(self) -> u32 {
        match self {
            Self::Auto => 1,
            Self::NvidiaTrueHdr => 2,
            Self::InverseToneMap => 3,
        }
    }
}

/// Optical-flow motion-compensated frame interpolation mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameGenMode {
    #[default]
    Fixed2x,
    Adaptive,
}

impl FrameGenMode {
    pub const ALL: [Self; 2] = [Self::Fixed2x, Self::Adaptive];
    pub fn label(self) -> &'static str {
        match self {
            Self::Fixed2x => uu_i18n::text("2× 倍帧（如 60→120 FPS）"),
            Self::Adaptive => uu_i18n::text("自适应补帧（贴合目标帧率）"),
        }
    }
}

/// Search radius / motion estimation quality for real-time frame interpolation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameGenQuality {
    Fast,
    #[default]
    Balanced,
    Quality,
}

impl FrameGenQuality {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Balanced, Self::Quality];
    pub fn label(self) -> &'static str {
        match self {
            Self::Fast => uu_i18n::text("快速（低占用）"),
            Self::Balanced => uu_i18n::text("均衡（推荐）"),
            Self::Quality => uu_i18n::text("高画质（更少重影）"),
        }
    }
    pub fn to_c_id(self) -> u32 {
        match self {
            Self::Fast => 1,
            Self::Balanced => 2,
            Self::Quality => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SuperResolutionConfig {
    pub placement: EnhancePlacement,
    pub method: SuperResolutionMethod,
    /// RCAS/CAS sharpening strength in 0.0..=1.0.
    pub sharpness: f32,
    /// NVIDIA VSR quality tier 1..=4 (1 = Low .. 4 = Ultra).
    pub vsr_quality: u8,
}

impl Default for SuperResolutionConfig {
    fn default() -> Self {
        Self {
            placement: EnhancePlacement::Off,
            method: SuperResolutionMethod::Auto,
            sharpness: 0.5,
            vsr_quality: 2,
        }
    }
}

impl SuperResolutionConfig {
    pub fn valid(self) -> bool {
        self.sharpness.is_finite()
            && (0.0..=1.0).contains(&self.sharpness)
            && (1..=4).contains(&self.vsr_quality)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoHdrConfig {
    pub placement: EnhancePlacement,
    pub method: AutoHdrMethod,
    /// Target peak HDR luminance in nits (250..=2000).
    pub peak_nits: u32,
    /// Subtle linear-space saturation boost (0.8..=1.4).
    pub saturation: f32,
}

impl Default for AutoHdrConfig {
    fn default() -> Self {
        Self {
            placement: EnhancePlacement::Off,
            method: AutoHdrMethod::Auto,
            peak_nits: 600,
            saturation: 1.08,
        }
    }
}

impl AutoHdrConfig {
    pub fn valid(self) -> bool {
        (250..=2000).contains(&self.peak_nits)
            && self.saturation.is_finite()
            && (0.8..=1.4).contains(&self.saturation)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FrameGenConfig {
    pub placement: EnhancePlacement,
    pub mode: FrameGenMode,
    pub quality: FrameGenQuality,
    /// Maximum output framerate cap (60..=240).
    pub max_output_fps: u32,
}

impl Default for FrameGenConfig {
    fn default() -> Self {
        Self {
            placement: EnhancePlacement::Off,
            mode: FrameGenMode::Fixed2x,
            quality: FrameGenQuality::Balanced,
            max_output_fps: 120,
        }
    }
}

impl FrameGenConfig {
    pub fn valid(self) -> bool {
        (60..=240).contains(&self.max_output_fps)
    }
}

/// Complete client/host enhancement settings saved inside `ClientSettings`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoEnhanceConfig {
    pub super_resolution: SuperResolutionConfig,
    pub auto_hdr: AutoHdrConfig,
    pub frame_gen: FrameGenConfig,
}

impl VideoEnhanceConfig {
    pub fn valid(self) -> bool {
        self.super_resolution.valid() && self.auto_hdr.valid() && self.frame_gen.valid()
    }
    pub fn any_enabled(self) -> bool {
        self.super_resolution.placement.is_enabled()
            || self.auto_hdr.placement.is_enabled()
            || self.frame_gen.placement.is_enabled()
    }
}

/// Host-side active enhancement directives attached to `encoder::Tuning` (non-serialized).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostEnhanceSettings {
    /// 0 = off, 1..5 = SuperResolutionMethod::to_c_id
    pub sr_method: u32,
    /// 0..=100 percentage
    pub sr_sharpness_pct: u16,
    /// 1..=4
    pub sr_vsr_quality: u8,
    /// 0 = off, 1..3 = AutoHdrMethod::to_c_id (converts SDR BGRA capture to HDR10)
    pub auto_hdr_method: u32,
    /// 250..=2000 nits
    pub auto_hdr_peak_nits: u16,
    /// 80..=140 percentage (100 = 1.0)
    pub auto_hdr_saturation_pct: u16,
}

impl HostEnhanceSettings {
    pub fn any_gpu_enhance(self) -> bool {
        self.sr_method != 0 || self.auto_hdr_method != 0
    }
    pub fn to_c_params(self) -> CppEnhanceParams {
        CppEnhanceParams {
            sr_method: self.sr_method,
            sr_vsr_quality: u32::from(self.sr_vsr_quality.clamp(1, 4)),
            sr_sharpness: f32::from(self.sr_sharpness_pct.min(100)) / 100.0,
            auto_hdr_method: self.auto_hdr_method,
            auto_hdr_peak_nits: f32::from(self.auto_hdr_peak_nits.clamp(250, 2000)),
            auto_hdr_saturation: f32::from(self.auto_hdr_saturation_pct.clamp(80, 140)) / 100.0,
            fg_quality: 0,
            fg_blend: 0.0,
        }
    }
}

/// C ABI struct shared verbatim with `d3d11_enhance.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CppEnhanceParams {
    pub sr_method: u32,
    pub sr_vsr_quality: u32,
    pub sr_sharpness: f32,
    pub auto_hdr_method: u32,
    pub auto_hdr_peak_nits: f32,
    pub auto_hdr_saturation: f32,
    pub fg_quality: u32,
    pub fg_blend: f32,
}

/// C ABI status snapshot reported back by the Windows D3D11 enhancement engine.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CppEnhanceStatus {
    /// PCI vendor ID: 0x10DE (NVIDIA), 0x1002 (AMD), 0x8086 (Intel), 0 = unknown.
    pub vendor_id: u32,
    /// Active SR backend: 0=off, 1=NV VSR, 2=Intel VSR, 3=FSR 1.0, 4=CAS.
    pub active_sr: u32,
    /// Active AutoHDR backend: 0=off, 1=NV TrueHDR, 2=Perceptual ITM.
    pub active_auto_hdr: u32,
    /// Active FrameGen backend: 0=off, 1=GPU Optical Flow 2x.
    pub active_fg: u32,
}

impl CppEnhanceStatus {
    pub fn vendor_name(self) -> &'static str {
        match self.vendor_id {
            0x10DE => "NVIDIA",
            0x1002 => "AMD",
            0x8086 => "Intel",
            _ => "GPU",
        }
    }
    pub fn sr_label(self) -> Option<&'static str> {
        match self.active_sr {
            1 => Some("NVIDIA VSR"),
            2 => Some("Intel VSR"),
            3 => Some("FSR 1.0"),
            4 => Some("CAS"),
            _ => None,
        }
    }
    pub fn auto_hdr_label(self) -> Option<&'static str> {
        match self.active_auto_hdr {
            1 => Some("RTX Video HDR"),
            2 => Some("Auto HDR (ITM)"),
            _ => None,
        }
    }
    pub fn fg_label(self) -> Option<&'static str> {
        match self.active_fg {
            1 => Some("2× Optical Flow"),
            _ => None,
        }
    }
}

/// Perceptual SDR-to-HDR Inverse Tone Mapping (CPU reference matching our
/// HLSL/GLSL shaders). Maps sRGB [0, 1] into linear scRGB where 1.0 = 80 nits.
///
/// Preserves dark/mid-tone UI and skin tones calibrated to `sdr_white_nits`
/// while smoothly expanding upper highlights toward `peak_nits` with subtle
/// wide-gamut saturation recovery.
pub fn sdr_to_scrgb_itm(
    srgb: [f32; 3],
    sdr_white_nits: f32,
    peak_nits: f32,
    saturation: f32,
) -> [f32; 3] {
    let linear = srgb.map(|c| {
        let c = c.clamp(0.0, 1.0);
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    let sdr_white = sdr_white_nits.clamp(80.0, 500.0);
    let peak = peak_nits.clamp(sdr_white, 2000.0);
    let headroom = (peak / sdr_white).max(1.0);
    let luma = (0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]).max(0.0);
    let knee = 0.55_f32;
    let expanded_luma = if luma <= knee {
        luma
    } else {
        let t = ((luma - knee) / (1.0 - knee)).clamp(0.0, 1.0);
        // Smooth C1 Hermite-like highlight roll-off toward peak headroom.
        let boost = 1.0 + (headroom - 1.0) * t * t * (2.0 - t);
        luma * boost
    };
    let scale = if luma > 1e-5 { expanded_luma / luma } else { 1.0 };
    let sat = saturation.clamp(0.8, 1.4);
    let mut out = [0.0_f32; 3];
    for i in 0..3 {
        let boosted = linear[i] * scale;
        let saturated = expanded_luma + (boosted - expanded_luma) * sat;
        out[i] = saturated.max(0.0) * (sdr_white / 80.0);
    }
    out
}

/// Pure-Rust block-matching motion-compensated frame interpolator for CPU/Linux
/// host frame generation and deterministic unit verification.
pub struct CpuFrameInterpolator {
    search_radius: i32,
    block_size: usize,
    scene_cut_mad: f32,
}

impl CpuFrameInterpolator {
    pub fn new(quality: FrameGenQuality) -> Self {
        let search_radius = match quality {
            FrameGenQuality::Fast => 4,
            FrameGenQuality::Balanced => 8,
            FrameGenQuality::Quality => 12,
        };
        Self {
            search_radius,
            block_size: 8,
            scene_cut_mad: 42.0,
        }
    }

    /// Synthesizes an intermediate frame at `alpha` (typically `0.5`) between
    /// two same-sized CPU `RawFrame`s (`I420`, `Nv12`, or `Bgra8`).
    pub fn interpolate(
        &self,
        prev: &crate::RawFrame,
        curr: &crate::RawFrame,
        alpha: f32,
    ) -> Option<crate::RawFrame> {
        if prev.gpu
            || curr.gpu
            || prev.format != curr.format
            || prev.width != curr.width
            || prev.height != curr.height
            || !prev.is_consistent()
            || !curr.is_consistent()
        {
            return None;
        }
        let alpha = alpha.clamp(0.05, 0.95);
        let w = prev.width as usize;
        let h = prev.height as usize;
        let pts = crate::Timestamp(
            prev.pts
                .0
                .saturating_add(curr.pts.0.saturating_sub(prev.pts.0) / 2),
        );
        match prev.format {
            crate::PixelFormat::I420 | crate::PixelFormat::Nv12 => {
                let (mvs, scene_cut) = self.estimate_luma_mvs(
                    &prev.data,
                    prev.stride as usize,
                    &curr.data,
                    curr.stride as usize,
                    w,
                    h,
                );
                let out_stride = w;
                let mut out = vec![0u8; w * h * 3 / 2];
                if scene_cut {
                    // Clean cut: avoid ghosting by copying the newer frame.
                    for y in 0..h {
                        out[y * w..(y + 1) * w]
                            .copy_from_slice(&curr.data[y * curr.stride as usize..y * curr.stride as usize + w]);
                    }
                    let chroma_src = &curr.data[curr.stride as usize * h..];
                    let copy_len = (w * h / 2).min(chroma_src.len());
                    out[w * h..w * h + copy_len].copy_from_slice(&chroma_src[..copy_len]);
                } else {
                    self.warp_plane(
                        &prev.data,
                        prev.stride as usize,
                        &curr.data,
                        curr.stride as usize,
                        &mut out[..w * h],
                        out_stride,
                        w,
                        h,
                        &mvs,
                        1,
                        alpha,
                    );
                    if prev.format == crate::PixelFormat::Nv12 {
                        let ps = prev.stride as usize;
                        let cs = curr.stride as usize;
                        self.warp_uv_nv12(
                            &prev.data[ps * h..],
                            ps,
                            &curr.data[cs * h..],
                            cs,
                            &mut out[w * h..],
                            w,
                            w / 2,
                            h / 2,
                            &mvs,
                            alpha,
                        );
                    } else {
                        let p_base = prev.stride as usize * h;
                        let c_base = curr.stride as usize * h;
                        let cw = w / 2;
                        let ch = h / 2;
                        let c_len = cw * ch;
                        for plane in 0..2 {
                            self.warp_plane(
                                &prev.data[p_base + plane * c_len..],
                                cw,
                                &curr.data[c_base + plane * c_len..],
                                cw,
                                &mut out[w * h + plane * c_len..w * h + (plane + 1) * c_len],
                                cw,
                                cw,
                                ch,
                                &mvs,
                                2,
                                alpha,
                            );
                        }
                    }
                }
                Some(crate::RawFrame {
                    width: prev.width,
                    height: prev.height,
                    stride: out_stride as u32,
                    format: prev.format,
                    data: out.into(),
                    pts,
                    gpu: false,
                    dma_buf: None,
                    d3d11: None,
                })
            }
            crate::PixelFormat::Bgra8 => {
                // Extract fast luma for motion estimation, then warp BGRA8.
                let mut ly0 = vec![0u8; w * h];
                let mut ly1 = vec![0u8; w * h];
                for y in 0..h {
                    let pr = &prev.data[y * prev.stride as usize..];
                    let cr = &curr.data[y * curr.stride as usize..];
                    for x in 0..w {
                        let i = x * 4;
                        ly0[y * w + x] =
                            ((pr[i] as u32 * 29 + pr[i + 1] as u32 * 150 + pr[i + 2] as u32 * 77) >> 8) as u8;
                        ly1[y * w + x] =
                            ((cr[i] as u32 * 29 + cr[i + 1] as u32 * 150 + cr[i + 2] as u32 * 77) >> 8) as u8;
                    }
                }
                let (mvs, scene_cut) = self.estimate_luma_mvs(&ly0, w, &ly1, w, w, h);
                let out_stride = w * 4;
                let mut out = vec![0u8; out_stride * h];
                if scene_cut {
                    for y in 0..h {
                        out[y * out_stride..(y + 1) * out_stride].copy_from_slice(
                            &curr.data[y * curr.stride as usize..y * curr.stride as usize + out_stride],
                        );
                    }
                } else {
                    let bw = (w + self.block_size - 1) / self.block_size;
                    let bh = (h + self.block_size - 1) / self.block_size;
                    for y in 0..h {
                        let by = (y / self.block_size).min(bh - 1);
                        for x in 0..w {
                            let bx = (x / self.block_size).min(bw - 1);
                            let (dx, dy) = mvs[by * bw + bx];
                            let sx0 = (x as f32 - alpha * dx as f32).round().clamp(0.0, (w - 1) as f32) as usize;
                            let sy0 = (y as f32 - alpha * dy as f32).round().clamp(0.0, (h - 1) as f32) as usize;
                            let sx1 = (x as f32 + (1.0 - alpha) * dx as f32).round().clamp(0.0, (w - 1) as f32) as usize;
                            let sy1 = (y as f32 + (1.0 - alpha) * dy as f32).round().clamp(0.0, (h - 1) as f32) as usize;
                            let p0 = sy0 * prev.stride as usize + sx0 * 4;
                            let p1 = sy1 * curr.stride as usize + sx1 * 4;
                            let dst = y * out_stride + x * 4;
                            for c in 0..4 {
                                out[dst + c] = (prev.data[p0 + c] as f32 * (1.0 - alpha)
                                    + curr.data[p1 + c] as f32 * alpha)
                                    .round() as u8;
                            }
                        }
                    }
                }
                Some(crate::RawFrame {
                    width: prev.width,
                    height: prev.height,
                    stride: out_stride as u32,
                    format: crate::PixelFormat::Bgra8,
                    data: out.into(),
                    pts,
                    gpu: false,
                    dma_buf: None,
                    d3d11: None,
                })
            }
            _ => None,
        }
    }

    fn estimate_luma_mvs(
        &self,
        prev: &[u8],
        p_stride: usize,
        curr: &[u8],
        c_stride: usize,
        w: usize,
        h: usize,
    ) -> (Vec<(i16, i16)>, bool) {
        let bs = self.block_size;
        let bw = (w + bs - 1) / bs;
        let bh = (h + bs - 1) / bs;
        let mut mvs = vec![(0i16, 0i16); bw * bh];
        let mut total_best_sad = 0u64;
        let mut total_samples = 0u64;
        let r = self.search_radius;

        for by in 0..bh {
            let y0 = by * bs;
            let y1 = (y0 + bs).min(h);
            for bx in 0..bw {
                let x0 = bx * bs;
                let x1 = (x0 + bs).min(w);
                let mut best_mv = (0i16, 0i16);
                // Check zero motion first with a slight bias against noise.
                let zero_sad = block_sad(prev, p_stride, curr, c_stride, x0, y0, x1, y1, w, h, 0, 0);
                let mut best_sad = zero_sad;
                if zero_sad > 16 {
                    // Coarse step 2, then fine +/-1 refinement.
                    for dy in (-r..=r).step_by(2) {
                        for dx in (-r..=r).step_by(2) {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let sad = block_sad(prev, p_stride, curr, c_stride, x0, y0, x1, y1, w, h, dx, dy)
                                + (dx.abs() + dy.abs()) as u32;
                            if sad < best_sad {
                                best_sad = sad;
                                best_mv = (dx as i16, dy as i16);
                            }
                        }
                    }
                    let (cx, cy) = (best_mv.0 as i32, best_mv.1 as i32);
                    for dy in (cy - 1).max(-r)..=(cy + 1).min(r) {
                        for dx in (cx - 1).max(-r)..=(cx + 1).min(r) {
                            let sad = block_sad(prev, p_stride, curr, c_stride, x0, y0, x1, y1, w, h, dx, dy)
                                + (dx.abs() + dy.abs()) as u32;
                            if sad < best_sad {
                                best_sad = sad;
                                best_mv = (dx as i16, dy as i16);
                            }
                        }
                    }
                }
                mvs[by * bw + bx] = best_mv;
                total_best_sad += u64::from(best_sad);
                total_samples += ((x1 - x0) * (y1 - y0)) as u64;
            }
        }
        let mean_mad = if total_samples > 0 {
            total_best_sad as f32 / total_samples as f32
        } else {
            0.0
        };
        (mvs, mean_mad > self.scene_cut_mad)
    }

    #[allow(clippy::too_many_arguments)]
    fn warp_plane(
        &self,
        prev: &[u8],
        p_stride: usize,
        curr: &[u8],
        c_stride: usize,
        out: &mut [u8],
        o_stride: usize,
        w: usize,
        h: usize,
        mvs: &[(i16, i16)],
        mv_div: usize,
        alpha: f32,
    ) {
        let bs = (self.block_size / mv_div).max(1);
        let bw = (w * mv_div + self.block_size - 1) / self.block_size;
        let bh = (h * mv_div + self.block_size - 1) / self.block_size;
        for y in 0..h {
            let by = (y / bs).min(bh - 1);
            for x in 0..w {
                let bx = (x / bs).min(bw - 1);
                let (dx, dy) = mvs[by * bw + bx];
                let dxf = dx as f32 / mv_div as f32;
                let dyf = dy as f32 / mv_div as f32;
                let sx0 = (x as f32 - alpha * dxf).round().clamp(0.0, (w - 1) as f32) as usize;
                let sy0 = (y as f32 - alpha * dyf).round().clamp(0.0, (h - 1) as f32) as usize;
                let sx1 = (x as f32 + (1.0 - alpha) * dxf).round().clamp(0.0, (w - 1) as f32) as usize;
                let sy1 = (y as f32 + (1.0 - alpha) * dyf).round().clamp(0.0, (h - 1) as f32) as usize;
                let v0 = prev[sy0 * p_stride + sx0] as f32;
                let v1 = curr[sy1 * c_stride + sx1] as f32;
                out[y * o_stride + x] = (v0 * (1.0 - alpha) + v1 * alpha).round() as u8;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn warp_uv_nv12(
        &self,
        prev: &[u8],
        p_stride: usize,
        curr: &[u8],
        c_stride: usize,
        out: &mut [u8],
        o_stride: usize,
        cw: usize,
        ch: usize,
        mvs: &[(i16, i16)],
        alpha: f32,
    ) {
        let bs = (self.block_size / 2).max(1);
        let bw = (cw * 2 + self.block_size - 1) / self.block_size;
        let bh = (ch * 2 + self.block_size - 1) / self.block_size;
        for y in 0..ch {
            let by = (y / bs).min(bh - 1);
            for x in 0..cw {
                let bx = (x / bs).min(bw - 1);
                let (dx, dy) = mvs[by * bw + bx];
                let dxf = dx as f32 * 0.5;
                let dyf = dy as f32 * 0.5;
                let sx0 = (x as f32 - alpha * dxf).round().clamp(0.0, (cw - 1) as f32) as usize;
                let sy0 = (y as f32 - alpha * dyf).round().clamp(0.0, (ch - 1) as f32) as usize;
                let sx1 = (x as f32 + (1.0 - alpha) * dxf).round().clamp(0.0, (cw - 1) as f32) as usize;
                let sy1 = (y as f32 + (1.0 - alpha) * dyf).round().clamp(0.0, (ch - 1) as f32) as usize;
                for c in 0..2 {
                    let v0 = prev[sy0 * p_stride + sx0 * 2 + c] as f32;
                    let v1 = curr[sy1 * c_stride + sx1 * 2 + c] as f32;
                    out[y * o_stride + x * 2 + c] = (v0 * (1.0 - alpha) + v1 * alpha).round() as u8;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn block_sad(
    prev: &[u8],
    p_stride: usize,
    curr: &[u8],
    c_stride: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    w: usize,
    h: usize,
    dx: i32,
    dy: i32,
) -> u32 {
    let mut sad = 0u32;
    let max_x = (w - 1) as i32;
    let max_y = (h - 1) as i32;
    for y in (y0..y1).step_by(2) {
        let cy = (y as i32 + dy).clamp(0, max_y) as usize;
        let py = y * p_stride;
        let cy_row = cy * c_stride;
        for x in (x0..x1).step_by(2) {
            let cx = (x as i32 + dx).clamp(0, max_x) as usize;
            sad += (prev[py + x] as i32 - curr[cy_row + cx] as i32).unsigned_abs();
        }
    }
    sad * 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_tone_mapping_is_monotonic_and_expands_highlights_to_peak_nits() {
        let mut prev_luma = -1.0_f32;
        for step in 0..=100 {
            let v = step as f32 / 100.0;
            let scrgb = sdr_to_scrgb_itm([v, v, v], 203.0, 800.0, 1.08);
            assert!(scrgb[0] >= prev_luma - 1e-4, "must stay monotonic at {v}");
            prev_luma = scrgb[0];
        }
        // Full white sRGB (1.0) should map closely to peak_nits / 80.0 in scRGB.
        let peak = sdr_to_scrgb_itm([1.0, 1.0, 1.0], 203.0, 800.0, 1.08);
        assert!((peak[0] * 80.0 - 800.0).abs() < 1.0, "expected ~800 nits, got {}", peak[0] * 80.0);
        // Dark UI/text (below knee) keeps calibrated SDR paper white brightness.
        let mid = sdr_to_scrgb_itm([0.5, 0.5, 0.5], 203.0, 800.0, 1.08);
        let expected_linear = ((0.5_f32 + 0.055) / 1.055).powf(2.4) * (203.0 / 80.0);
        assert!((mid[0] - expected_linear).abs() < 1e-3);
    }

    #[test]
    fn cpu_motion_compensated_interpolator_tracks_moving_square_and_detects_cuts() {
        let (w, h) = (64usize, 64usize);
        let make_frame = |box_x: usize, pts: u64| {
            let mut data = vec![16u8; w * h * 3 / 2];
            for y in 20..36 {
                for x in box_x..box_x + 16 {
                    data[y * w + x] = 220;
                }
            }
            for v in &mut data[w * h..] {
                *v = 128;
            }
            crate::RawFrame::new_i420(w as u32, h as u32, data, crate::Timestamp(pts))
        };
        let prev = make_frame(16, 10_000);
        let curr = make_frame(24, 26_666); // +8px rightward shift
        let interp = CpuFrameInterpolator::new(FrameGenQuality::Balanced);
        let mid = interp.interpolate(&prev, &curr, 0.5).unwrap();
        assert_eq!(mid.pts.0, 18_333);
        // Center of the interpolated square should land at x = 20..36 (midpoint between 16 and 24).
        let center_luma = mid.data[28 * w + 28];
        assert!(center_luma > 200, "expected bright moving box center, got {center_luma}");
        // Outside the midpoint square at old left edge (x=17) should be background, not ghosted!
        let old_edge = mid.data[28 * w + 17];
        assert!(old_edge < 60, "expected clean motion compensation without ghosting, got {old_edge}");

        // Scene cut (all black -> all white) should cleanly select newer frame without grey mud.
        let black = crate::RawFrame::new_i420(w as u32, h as u32, vec![16; w * h * 3 / 2], crate::Timestamp(0));
        let white = crate::RawFrame::new_i420(w as u32, h as u32, vec![235; w * h * 3 / 2], crate::Timestamp(16_666));
        let cut = interp.interpolate(&black, &white, 0.5).unwrap();
        assert_eq!(cut.data[20 * w + 20], 235);
    }
}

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
    /// Auto: NVIDIA VSR (RTX) -> ONNX AI SR -> ArtCNN (D3D11 CNN) -> Intel VSR -> FSR 1.0.
    #[default]
    Auto,
    /// Native D3D11 HLSL ArtCNN-C4F16 neural shader (51 KB model, zero ONNX Runtime DLL).
    NeuralArtCnn,
    /// ONNX Runtime AI super-resolution (DirectML / TensorRT / OpenVINO, any `.onnx` in `ai/models/sr/`).
    OnnxModel,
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
    pub const ALL: [Self; 7] = [
        Self::Auto,
        Self::NeuralArtCnn,
        Self::OnnxModel,
        Self::NvidiaVsr,
        Self::IntelVsr,
        Self::Fsr1,
        Self::Cas,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => uu_i18n::text("自动（优先 AI 神经超分 / VSR，回退 FSR 1.0）"),
            Self::NeuralArtCnn => uu_i18n::text("ArtCNN 神经着色器（51 KB 免引擎直跑）"),
            Self::OnnxModel => uu_i18n::text("ONNX AI 超分模型（DirectML / TensorRT）"),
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
            Self::NeuralArtCnn => 6,
            Self::OnnxModel => 7,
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

fn valid_optional_model_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || (trimmed.len() <= 255
            && !trimmed.contains('/')
            && !trimmed.contains('\\')
            && !trimmed.contains(".."))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SuperResolutionConfig {
    pub placement: EnhancePlacement,
    pub method: SuperResolutionMethod,
    /// RCAS/CAS sharpening strength in 0.0..=1.0.
    pub sharpness: f32,
    /// NVIDIA VSR quality tier 1..=4 (1 = Low .. 4 = Ultra).
    pub vsr_quality: u8,
    /// Optional `.onnx` model filename inside `<app_dir>/ai/models/sr/` (empty = auto-select best installed).
    pub sr_model_file: String,
}

impl Default for SuperResolutionConfig {
    fn default() -> Self {
        Self {
            placement: EnhancePlacement::Off,
            method: SuperResolutionMethod::Auto,
            sharpness: 0.5,
            vsr_quality: 2,
            sr_model_file: String::new(),
        }
    }
}

impl SuperResolutionConfig {
    pub fn valid(&self) -> bool {
        self.sharpness.is_finite()
            && (0.0..=1.0).contains(&self.sharpness)
            && (1..=4).contains(&self.vsr_quality)
            && valid_optional_model_name(&self.sr_model_file)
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FrameGenConfig {
    pub placement: EnhancePlacement,
    pub mode: FrameGenMode,
    pub quality: FrameGenQuality,
    /// Maximum output framerate cap (60..=240).
    pub max_output_fps: u32,
    /// Optional `.onnx` VFI model filename inside `<app_dir>/ai/models/vfi/` (empty = auto-select RIFE if installed).
    pub vfi_model_file: String,
}

impl Default for FrameGenConfig {
    fn default() -> Self {
        Self {
            placement: EnhancePlacement::Off,
            mode: FrameGenMode::Fixed2x,
            quality: FrameGenQuality::Balanced,
            max_output_fps: 120,
            vfi_model_file: String::new(),
        }
    }
}

impl FrameGenConfig {
    pub fn valid(&self) -> bool {
        (60..=240).contains(&self.max_output_fps)
            && valid_optional_model_name(&self.vfi_model_file)
    }
}

/// Complete client/host enhancement settings saved inside `ClientSettings`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoEnhanceConfig {
    pub super_resolution: SuperResolutionConfig,
    pub auto_hdr: AutoHdrConfig,
    pub frame_gen: FrameGenConfig,
}

impl VideoEnhanceConfig {
    pub fn valid(&self) -> bool {
        self.super_resolution.valid() && self.auto_hdr.valid() && self.frame_gen.valid()
    }
    pub fn any_enabled(&self) -> bool {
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
            5 => Some("ArtCNN (GPU CNN)"),
            6 => Some("ONNX AI SR"),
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
            1 => Some("2× Pyramid Flow"),
            2 => Some("2× RIFE AI"),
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

/// Total packed `f32` count for `ArtCNN_C4F16_DN` (3,085 `float4` vectors = 12,340 floats).
pub const ARTCNN_C4F16_PACKED_FLOATS: usize = 12_340;

/// Extracts and SIMD-packs the 7 Conv kernels & biases directly from an
/// `ArtCNN_C4F16_DN.onnx` protobuf file for native D3D11 HLSL execution
/// (zero ONNX Runtime dependency).
///
/// Packed `float4` layout (total 3,085 `float4`s = 12,340 floats):
/// - `0..36`:     Conv_0 weights `[ky][kx][o_group]` (9 * 4 float4s)
/// - `36..40`:    Conv_0 bias `[4 float4s]`
/// - For `L` in `1..=5` (`base = 40 + (L-1)*580`):
///   - `base..base+576`:   Conv_L weights `[o][ky*3 + kx][in_group]` (16 * 9 * 4 float4s)
///   - `base+576..base+580`: Conv_L bias `[4 float4s]`
/// - `2940..3084`: Conv_6 weights `[o][ky*3 + kx][in_group]` (4 * 9 * 4 float4s)
/// - `3084..3085`: Conv_6 bias `[1 float4]`
pub fn parse_artcnn_c4f16_weights(onnx_bytes: &[u8]) -> Result<Vec<f32>, String> {
    fn read_varint(buf: &[u8], i: &mut usize) -> Result<u64, String> {
        let mut val = 0u64;
        let mut shift = 0u32;
        while *i < buf.len() {
            let b = buf[*i];
            *i += 1;
            val |= u64::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return Ok(val);
            }
            shift += 7;
            if shift >= 64 {
                return Err("varint overflow in ONNX protobuf".into());
            }
        }
        Err("unexpected EOF in ONNX varint".into())
    }

    fn parse_fields(buf: &[u8]) -> Result<Vec<(u32, u8, &[u8], u64)>, String> {
        let mut i = 0usize;
        let mut out: Vec<(u32, u8, &[u8], u64)> = Vec::new();
        while i < buf.len() {
            let tag = read_varint(buf, &mut i)?;
            let field_num = (tag >> 3) as u32;
            let wire_type = (tag & 7) as u8;
            match wire_type {
                0 => {
                    let v = read_varint(buf, &mut i)?;
                    out.push((field_num, wire_type, &[], v));
                }
                1 => {
                    if i + 8 > buf.len() {
                        return Err("truncated fixed64 in ONNX".into());
                    }
                    let slice = &buf[i..i + 8];
                    i += 8;
                    out.push((field_num, wire_type, slice, 0));
                }
                2 => {
                    let len = read_varint(buf, &mut i)? as usize;
                    if i + len > buf.len() {
                        return Err("truncated length-delimited field in ONNX".into());
                    }
                    let slice = &buf[i..i + len];
                    i += len;
                    out.push((field_num, wire_type, slice, 0));
                }
                5 => {
                    if i + 4 > buf.len() {
                        return Err("truncated fixed32 in ONNX".into());
                    }
                    let slice = &buf[i..i + 4];
                    i += 4;
                    out.push((field_num, wire_type, slice, 0));
                }
                _ => return Err(format!("unsupported ONNX wire type {wire_type}")),
            }
        }
        Ok(out)
    }

    let model_fields = parse_fields(onnx_bytes)?;
    let graph_bytes = model_fields
        .iter()
        .find(|(f, wt, _, _)| *f == 7 && *wt == 2)
        .map(|(_, _, b, _)| *b)
        .ok_or_else(|| "ONNX ModelProto missing graph".to_string())?;
    let graph_fields = parse_fields(graph_bytes)?;

    // Parse initializers (field 5 in GraphProto).
    let mut tensors = std::collections::HashMap::<String, (Vec<i64>, Vec<f32>)>::new();
    for (f, wt, bytes, _) in &graph_fields {
        if *f != 5 || *wt != 2 {
            continue;
        }
        let tf = parse_fields(bytes)?;
        let mut name = String::new();
        let mut dims = Vec::new();
        let mut dtype = 0u64;
        let mut floats = Vec::new();
        let mut raw_bytes: Option<&[u8]> = None;
        for (k, kwt, kb, kv) in tf {
            match (k, kwt) {
                (1, 0) => dims.push(kv as i64),
                (1, 2) => {
                    // Packed repeated int64 dims
                    let mut p = 0;
                    while p < kb.len() {
                        dims.push(read_varint(kb, &mut p)? as i64);
                    }
                }
                (2, 0) => dtype = kv,
                (4, 5) => floats.push(f32::from_le_bytes([kb[0], kb[1], kb[2], kb[3]])),
                (4, 2) => {
                    for chunk in kb.chunks_exact(4) {
                        floats.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                    }
                }
                (8, 2) => name = String::from_utf8_lossy(kb).into_owned(),
                (9, 2) => raw_bytes = Some(kb),
                _ => {}
            }
        }
        if let Some(raw) = raw_bytes {
            if dtype == 1 {
                // FLOAT32
                floats.clear();
                floats.reserve(raw.len() / 4);
                for chunk in raw.chunks_exact(4) {
                    floats.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
        }
        if !name.is_empty() && !floats.is_empty() {
            tensors.insert(name, (dims, floats));
        }
    }

    // Collect Conv nodes in graph topological order (field 1 in GraphProto).
    let mut conv_nodes: Vec<(String, String)> = Vec::new();
    for (f, wt, bytes, _) in &graph_fields {
        if *f != 1 || *wt != 2 {
            continue;
        }
        let nf = parse_fields(bytes)?;
        let mut op = String::new();
        let mut inputs = Vec::new();
        for (k, kwt, kb, _) in nf {
            if k == 4 && kwt == 2 {
                op = String::from_utf8_lossy(kb).into_owned();
            } else if k == 1 && kwt == 2 {
                inputs.push(String::from_utf8_lossy(kb).into_owned());
            }
        }
        if op == "Conv" {
            if inputs.len() < 3 {
                return Err("ArtCNN Conv node missing weight/bias inputs".into());
            }
            conv_nodes.push((inputs[1].clone(), inputs[2].clone()));
        }
    }

    if conv_nodes.len() != 7 {
        return Err(format!(
            "expected 7 Conv layers for ArtCNN_C4F16_DN, found {}",
            conv_nodes.len()
        ));
    }

    let expected_shapes: [(&[i64], &[i64]); 7] = [
        (&[16, 1, 3, 3], &[16]),
        (&[16, 16, 3, 3], &[16]),
        (&[16, 16, 3, 3], &[16]),
        (&[16, 16, 3, 3], &[16]),
        (&[16, 16, 3, 3], &[16]),
        (&[16, 16, 3, 3], &[16]),
        (&[4, 16, 3, 3], &[4]),
    ];

    let mut packed = Vec::with_capacity(ARTCNN_C4F16_PACKED_FLOATS);

    // Layer 0: [16, 1, 3, 3] -> pack as [ky][kx][o] (9 * 16 = 144 floats = 36 float4s) + bias (16)
    {
        let (w_name, b_name) = &conv_nodes[0];
        let (wd, w) = tensors.get(w_name).ok_or_else(|| format!("missing weight {w_name}"))?;
        let (bd, b) = tensors.get(b_name).ok_or_else(|| format!("missing bias {b_name}"))?;
        if wd.as_slice() != expected_shapes[0].0 || bd.as_slice() != expected_shapes[0].1 || w.len() != 144 || b.len() != 16 {
            return Err(format!("Conv_0 shape mismatch: got {:?} / {:?}", wd, bd));
        }
        for ky in 0..3 {
            for kx in 0..3 {
                for o in 0..16 {
                    packed.push(w[o * 9 + ky * 3 + kx]);
                }
            }
        }
        packed.extend_from_slice(b);
    }

    // Layers 1..=5: [16, 16, 3, 3] -> pack as [o][ky*3 + kx][i] + bias (16)
    for layer in 1..=5 {
        let (w_name, b_name) = &conv_nodes[layer];
        let (wd, w) = tensors.get(w_name).ok_or_else(|| format!("missing weight {w_name}"))?;
        let (bd, b) = tensors.get(b_name).ok_or_else(|| format!("missing bias {b_name}"))?;
        if wd.as_slice() != expected_shapes[layer].0 || bd.as_slice() != expected_shapes[layer].1 || w.len() != 2304 || b.len() != 16 {
            return Err(format!("Conv_{layer} shape mismatch: got {:?} / {:?}", wd, bd));
        }
        for o in 0..16 {
            for k in 0..9 {
                for i in 0..16 {
                    packed.push(w[(o * 16 + i) * 9 + k]);
                }
            }
        }
        packed.extend_from_slice(b);
    }

    // Layer 6: [4, 16, 3, 3] -> pack as [o][ky*3 + kx][i] + bias (4)
    {
        let (w_name, b_name) = &conv_nodes[6];
        let (wd, w) = tensors.get(w_name).ok_or_else(|| format!("missing weight {w_name}"))?;
        let (bd, b) = tensors.get(b_name).ok_or_else(|| format!("missing bias {b_name}"))?;
        if wd.as_slice() != expected_shapes[6].0 || bd.as_slice() != expected_shapes[6].1 || w.len() != 576 || b.len() != 4 {
            return Err(format!("Conv_6 shape mismatch: got {:?} / {:?}", wd, bd));
        }
        for o in 0..4 {
            for k in 0..9 {
                for i in 0..16 {
                    packed.push(w[(o * 16 + i) * 9 + k]);
                }
            }
        }
        packed.extend_from_slice(b);
    }

    if packed.len() != ARTCNN_C4F16_PACKED_FLOATS {
        return Err(format!("unexpected packed weight length {}", packed.len()));
    }
    Ok(packed)
}

/// Cross-platform helper that pushes resolved `<app_dir>/ai/` paths and packed
/// ArtCNN_C4F16_DN weights into the native GPU enhancement engine (hot-reloaded
/// on Windows D3D11; no-op on non-Windows).
pub fn sync_native_ai_assets(
    runtime_path: Option<&str>,
    sr_model_path: Option<&str>,
    vfi_model_path: Option<&str>,
    cache_dir: Option<&str>,
    artcnn_weights: Option<&[f32]>,
) {
    #[cfg(all(windows, any(feature = "mf-encode", feature = "d3d11va")))]
    {
        crate::d3d11_frame::configure_native_ai_paths(
            runtime_path,
            sr_model_path,
            vfi_model_path,
            cache_dir,
        );
        crate::d3d11_frame::set_native_artcnn_weights(artcnn_weights);
    }
    #[cfg(not(all(windows, any(feature = "mf-encode", feature = "d3d11va"))))]
    {
        let _ = (runtime_path, sr_model_path, vfi_model_path, cache_dir, artcnn_weights);
    }
}

/// Returns primary GPU PCI vendor ID (`0x10DE` NVIDIA, `0x1002` AMD, `0x8086` Intel, or `0`).
pub fn primary_gpu_vendor_id() -> u32 {
    #[cfg(all(windows, any(feature = "mf-encode", feature = "d3d11va")))]
    {
        return crate::d3d11_frame::primary_gpu_vendor_id();
    }
    #[cfg(not(all(windows, any(feature = "mf-encode", feature = "d3d11va"))))]
    {
        0
    }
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

    #[test]
    fn parse_artcnn_c4f16_weights_unpacks_synthetic_onnx_protobuf() {
        fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                buf.push(b);
                if v == 0 {
                    break;
                }
            }
        }
        fn push_bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
            push_varint(buf, u64::from(field << 3 | 2));
            push_varint(buf, data.len() as u64);
            buf.extend_from_slice(data);
        }
        fn encode_tensor(name: &str, dims: &[i64], values: &[f32]) -> Vec<u8> {
            let mut t = Vec::new();
            for &d in dims {
                push_varint(&mut t, 1 << 3);
                push_varint(&mut t, d as u64);
            }
            push_varint(&mut t, 2 << 3);
            push_varint(&mut t, 1); // FLOAT
            push_bytes(&mut t, 8, name.as_bytes());
            let mut raw = Vec::with_capacity(values.len() * 4);
            for &v in values {
                raw.extend_from_slice(&v.to_le_bytes());
            }
            push_bytes(&mut t, 9, &raw);
            t
        }
        fn encode_conv(in0: &str, w: &str, b: &str, out0: &str) -> Vec<u8> {
            let mut n = Vec::new();
            push_bytes(&mut n, 1, in0.as_bytes());
            push_bytes(&mut n, 1, w.as_bytes());
            push_bytes(&mut n, 1, b.as_bytes());
            push_bytes(&mut n, 2, out0.as_bytes());
            push_bytes(&mut n, 4, b"Conv");
            n
        }

        let mut graph = Vec::new();
        let shapes: [(&[i64], &[i64]); 7] = [
            (&[16, 1, 3, 3], &[16]),
            (&[16, 16, 3, 3], &[16]),
            (&[16, 16, 3, 3], &[16]),
            (&[16, 16, 3, 3], &[16]),
            (&[16, 16, 3, 3], &[16]),
            (&[16, 16, 3, 3], &[16]),
            (&[4, 16, 3, 3], &[4]),
        ];
        for (idx, (wd, bd)) in shapes.iter().enumerate() {
            let wn = format!("w_{idx}");
            let bn = format!("b_{idx}");
            let node = encode_conv("x", &wn, &bn, "y");
            push_bytes(&mut graph, 1, &node);
            let w_len: usize = wd.iter().map(|&d| d as usize).product();
            let b_len: usize = bd.iter().map(|&d| d as usize).product();
            let w_vals: Vec<f32> = (0..w_len).map(|i| (idx as f32) + (i as f32) * 0.001).collect();
            let b_vals: Vec<f32> = (0..b_len).map(|i| (idx as f32) * 10.0 + i as f32).collect();
            push_bytes(&mut graph, 5, &encode_tensor(&wn, wd, &w_vals));
            push_bytes(&mut graph, 5, &encode_tensor(&bn, bd, &b_vals));
        }
        let mut model = Vec::new();
        push_bytes(&mut model, 7, &graph);

        let packed = parse_artcnn_c4f16_weights(&model).unwrap();
        assert_eq!(packed.len(), ARTCNN_C4F16_PACKED_FLOATS);
        // Conv_0 bias starts at offset 144 (36 float4s).
        assert!((packed[144] - 0.0).abs() < 1e-6);
        assert!((packed[145] - 1.0).abs() < 1e-6);
        // Conv_6 bias is the last 4 floats.
        assert!((packed[ARTCNN_C4F16_PACKED_FLOATS - 4] - 60.0).abs() < 1e-6);
        assert!((packed[ARTCNN_C4F16_PACKED_FLOATS - 1] - 63.0).abs() < 1e-6);
    }
}
